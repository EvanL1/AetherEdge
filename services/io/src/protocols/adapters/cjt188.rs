//! CJ/T 188 household meter protocol adapter.
//!
//! Supports the request/response data-read path over a serial bus or a TCP
//! serial gateway. Point mappings select a two-byte data identifier and a
//! typed slice within that identifier's response payload. Valve and meter
//! configuration commands are intentionally not exposed by this read-only
//! adapter.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use aether_core::PointType;
use async_trait::async_trait;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::time::timeout;

use super::serial_gateway::{self, Gateway, Transport, checksum};
use crate::protocols::core::data::{DataBatch, DataPoint, Value};
use crate::protocols::core::diagnostics::AtomicDiagnostics;
use crate::protocols::core::error::{GatewayError, Result};
use crate::protocols::core::logging::{ChannelLogConfig, ChannelLogHandler, LogContext};
use crate::protocols::core::metadata::{
    DriverMetadata, HasMetadata, ParameterMetadata, ParameterType,
};
use crate::protocols::core::point::PointConfig;
use crate::protocols::core::traits::{ConnectionState, Diagnostics, PointFailure, PollResult};
use crate::protocols::runtime::ChannelRuntime;

const FRAME_START: u8 = 0x68;
const FRAME_END: u8 = 0x16;
const CONTROL_READ_DATA: u8 = 0x01;
const CONTROL_READ_DATA_RESPONSE: u8 = 0x81;
const MAX_DATA_LENGTH: usize = 255;
const MAX_WAKE_BYTES: usize = 16;

const fn default_port() -> u16 {
    8_899
}

const fn default_baud_rate() -> u32 {
    2_400
}

const fn default_timeout_ms() -> u64 {
    2_000
}

/// CJ/T 188 channel parameters. Exactly one of `host` and `device` is required.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cjt188ParamsConfig {
    pub(crate) host: Option<String>,
    #[serde(default = "default_port")]
    pub(crate) port: u16,
    pub(crate) device: Option<String>,
    #[serde(default = "default_baud_rate")]
    pub(crate) baud_rate: u32,
    #[serde(default = "serial_gateway::default_parity")]
    pub(crate) parity: String,
    #[serde(default = "default_timeout_ms")]
    pub(crate) timeout_ms: u64,
    pub(crate) meter_type: u8,
    pub(crate) meter_address: String,
}

impl Cjt188ParamsConfig {
    fn gateway(&self) -> Gateway<'_> {
        Gateway {
            protocol: "CJ/T 188",
            host: self.host.as_deref(),
            port: self.port,
            device: self.device.as_deref(),
            baud_rate: self.baud_rate,
            parity: &self.parity,
            timeout_ms: self.timeout_ms,
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        self.gateway().validate()?;
        parse_meter_address(&self.meter_address)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Cjt188DataType {
    BcdLe,
    U8,
    U16Le,
    U32Le,
    I16Le,
    I32Le,
    F32Le,
}

/// Per-point mapping into one CJ/T 188 data response.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cjt188PointMapping {
    pub(crate) data_id: u16,
    #[serde(default)]
    pub(crate) byte_offset: usize,
    pub(crate) data_type: Cjt188DataType,
    #[serde(default)]
    pub(crate) byte_length: Option<usize>,
}

impl Cjt188PointMapping {
    fn byte_len(&self) -> Result<usize> {
        use Cjt188DataType::*;
        match (self.data_type, self.byte_length) {
            (BcdLe, Some(length @ 1..=8)) => Ok(length),
            (BcdLe, _) => Err(GatewayError::Config(
                "CJ/T 188 bcd_le mappings require byte_length between 1 and 8".to_owned(),
            )),
            (_, Some(_)) => Err(GatewayError::Config(
                "CJ/T 188 byte_length is valid only for bcd_le mappings".to_owned(),
            )),
            (U8, None) => Ok(1),
            (U16Le | I16Le, None) => Ok(2),
            (U32Le | I32Le | F32Le, None) => Ok(4),
        }
    }
}

pub(crate) fn parse_point_mapping(
    mapping: &serde_json::Value,
    point_type: PointType,
) -> Result<Cjt188PointMapping> {
    if !matches!(point_type, PointType::Telemetry | PointType::Signal) {
        return Err(GatewayError::Config(
            "CJ/T 188 adapter is read-only and supports telemetry and signal mappings".to_owned(),
        ));
    }
    let mapping = Cjt188PointMapping::deserialize(mapping)
        .map_err(|error| GatewayError::Config(format!("invalid CJ/T 188 mapping: {error}")))?;
    let length = mapping.byte_len()?;
    mapping
        .byte_offset
        .checked_add(length)
        .filter(|end| *end <= MAX_DATA_LENGTH)
        .ok_or_else(|| {
            GatewayError::Config("CJ/T 188 mapping exceeds maximum payload length".to_owned())
        })?;
    Ok(mapping)
}

type Cjt188PointConfig = PointConfig<Cjt188PointMapping>;

/// CJ/T 188 polling channel.
pub struct Cjt188Channel {
    channel_id: u32,
    params: Cjt188ParamsConfig,
    meter_address: [u8; 7],
    points: Vec<Cjt188PointConfig>,
    groups: BTreeMap<u16, Vec<usize>>,
    transport: Option<Transport>,
    sequence: u8,
    state: ConnectionState,
    diagnostics: AtomicDiagnostics,
    log_context: LogContext,
}

impl Cjt188Channel {
    pub(crate) fn new(
        params: Cjt188ParamsConfig,
        channel_id: u32,
        points: Vec<Cjt188PointConfig>,
    ) -> Result<Self> {
        params.validate()?;
        let meter_address = parse_meter_address(&params.meter_address)?;
        // Poll by data identifier, preserving configured order within each group.
        let mut groups = BTreeMap::<u16, Vec<usize>>::new();
        for (index, point) in points.iter().enumerate() {
            groups.entry(point.address.data_id).or_default().push(index);
        }
        Ok(Self {
            groups,
            channel_id,
            params,
            meter_address,
            points,
            transport: None,
            sequence: 0,
            state: ConnectionState::Disconnected,
            diagnostics: AtomicDiagnostics::new(),
            log_context: LogContext::new(channel_id),
        })
    }
}

async fn read_identifier(
    transport: &mut Transport,
    params: &Cjt188ParamsConfig,
    address: [u8; 7],
    data_id: u16,
    sequence: u8,
) -> Result<Vec<u8>> {
    let request = encode_read_request(params.meter_type, address, data_id, sequence)?;
    let duration = Duration::from_millis(params.timeout_ms);
    serial_gateway::write_frame(transport, &request, duration).await?;
    let response = read_frame(transport, duration).await?;
    decode_read_response(&response, params.meter_type, address, data_id, sequence)
}

impl HasMetadata for Cjt188Channel {
    fn metadata() -> DriverMetadata {
        let mut parameters = serial_gateway::parameters(
            default_port(),
            default_baud_rate(),
            default_timeout_ms(),
            "Serial gateway hostname or IP; mutually exclusive with device",
            "Serial gateway TCP port",
            "Frame timeout in milliseconds",
        );
        parameters.extend([
            ParameterMetadata::required(
                "meter_type",
                "Meter type",
                "CJ/T 188 meter type byte",
                ParameterType::Integer,
            )
            .with_integer_range(0, u64::from(u8::MAX)),
            ParameterMetadata::required(
                "meter_address",
                "Meter address",
                "Fourteen-digit BCD meter address",
                ParameterType::String,
            )
            .with_min_length(14),
        ]);
        DriverMetadata {
            name: "cjt188",
            display_name: "CJ/T 188",
            description: "CJ/T 188 household water, gas, and heat meter reader over serial or TCP",
            is_recommended: true,
            example_config: serde_json::json!({
                "device": "/dev/ttyUSB0",
                "baud_rate": default_baud_rate(),
                "parity": "even",
                "timeout_ms": default_timeout_ms(),
                "meter_type": 16,
                "meter_address": "00000000000001"
            }),
            parameters,
        }
    }
}

#[async_trait]
impl ChannelRuntime for Cjt188Channel {
    async fn connect(&mut self) -> Result<()> {
        self.state = ConnectionState::Connecting;
        self.transport = Some(self.params.gateway().connect().await?);
        self.state = ConnectionState::Connected;
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<()> {
        self.transport = None;
        self.state = ConnectionState::Disconnected;
        Ok(())
    }

    async fn poll_once(&mut self) -> PollResult {
        let Some(transport) = self.transport.as_mut() else {
            return serial_gateway::not_connected(&self.points);
        };
        let mut data = DataBatch::with_capacity(self.points.len());
        let mut failures = Vec::new();
        for (&id, indices) in &self.groups {
            self.sequence = self.sequence.wrapping_add(1);
            let points = indices.iter().map(|&i| &self.points[i]);
            let payload = match read_identifier(
                transport,
                &self.params,
                self.meter_address,
                id,
                self.sequence,
            )
            .await
            {
                Ok(payload) => payload,
                Err(error) => {
                    let message = error.to_string();
                    self.diagnostics.record_error(&message);
                    failures.extend(
                        points.map(|point| PointFailure::with_error(point.id, message.clone())),
                    );
                    continue;
                },
            };
            for point in points {
                match decode_point(&payload, point) {
                    Ok(value) => {
                        data.add(DataPoint::new(point.id, point.point_type, value));
                        self.diagnostics.inc_read();
                    },
                    Err(error) => {
                        let message = error.to_string();
                        self.diagnostics.record_error(&message);
                        failures.push(PointFailure::with_error(point.id, message));
                    },
                }
            }
        }
        PollResult { data, failures }
    }

    async fn diagnostics(&self) -> Result<Diagnostics> {
        let snapshot = self.diagnostics.snapshot();
        Ok(Diagnostics {
            protocol: "cjt188".to_owned(),
            connection_state: self.state,
            read_count: snapshot.read_count,
            write_count: snapshot.write_count,
            error_count: snapshot.error_count,
            last_error: snapshot.last_error,
            extra: serde_json::json!({
                "channel_id": self.channel_id,
                "meter_type": self.params.meter_type,
                "meter_address": self.params.meter_address,
                "point_count": self.points.len()
            }),
        })
    }

    fn connection_state(&self) -> ConnectionState {
        self.state
    }

    fn set_log_handler(&mut self, handler: Arc<dyn ChannelLogHandler>) {
        self.log_context.set_handler(handler);
    }

    fn set_log_config(&mut self, config: ChannelLogConfig) {
        self.log_context.set_config(config);
    }
}

async fn read_frame(stream: &mut (impl AsyncRead + Unpin), duration: Duration) -> Result<Vec<u8>> {
    timeout(duration, read_frame_inner(stream))
        .await
        .map_err(|_| GatewayError::ReadTimeout)?
}

async fn read_frame_inner(stream: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>> {
    let mut wake_count = 0;
    loop {
        match stream.read_u8().await? {
            FRAME_START => break,
            0xfe if wake_count < MAX_WAKE_BYTES => wake_count += 1,
            _ => {
                return Err(GatewayError::InvalidResponse(
                    "CJ/T 188 frame does not start with 0x68".to_owned(),
                ));
            },
        }
    }
    let mut header = [0_u8; 11];
    header[0] = FRAME_START;
    stream.read_exact(&mut header[1..]).await?;
    let mut frame = vec![0; 13 + usize::from(header[10])];
    frame[..11].copy_from_slice(&header);
    stream.read_exact(&mut frame[11..]).await?;
    Ok(frame)
}

fn parse_meter_address(value: &str) -> Result<[u8; 7]> {
    if value.len() != 14 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(GatewayError::Config(
            "CJ/T 188 meter_address must contain exactly fourteen decimal digits".to_owned(),
        ));
    }
    let mut address = [0_u8; 7];
    for (target, digits) in address.iter_mut().zip(value.as_bytes().rchunks_exact(2)) {
        *target = ((digits[0] - b'0') << 4) | (digits[1] - b'0');
    }
    Ok(address)
}

fn encode_read_request(
    meter_type: u8,
    address: [u8; 7],
    data_id: u16,
    sequence: u8,
) -> Result<Vec<u8>> {
    let [low, high] = data_id.to_le_bytes();
    encode_frame(
        meter_type,
        address,
        CONTROL_READ_DATA,
        &[low, high, sequence],
    )
}

fn encode_frame(meter_type: u8, address: [u8; 7], control: u8, data: &[u8]) -> Result<Vec<u8>> {
    let data_length = u8::try_from(data.len())
        .map_err(|_| GatewayError::InvalidData("CJ/T 188 data exceeds 255 bytes".to_owned()))?;
    let mut frame = Vec::with_capacity(13 + data.len());
    frame.push(FRAME_START);
    frame.push(meter_type);
    frame.extend_from_slice(&address);
    frame.push(control);
    frame.push(data_length);
    frame.extend_from_slice(data);
    frame.push(checksum(&frame));
    frame.push(FRAME_END);
    Ok(frame)
}

fn decode_read_response(
    frame: &[u8],
    expected_type: u8,
    expected_address: [u8; 7],
    expected_data_id: u16,
    expected_sequence: u8,
) -> Result<Vec<u8>> {
    if frame.len() < 16 || frame[0] != FRAME_START || frame.last() != Some(&FRAME_END) {
        return Err(GatewayError::InvalidResponse(
            "invalid CJ/T 188 frame markers or length".to_owned(),
        ));
    }
    let data_length = usize::from(frame[10]);
    if frame.len() != 13 + data_length {
        return Err(GatewayError::InvalidResponse(
            "CJ/T 188 frame length mismatch".to_owned(),
        ));
    }
    let checksum_index = frame.len() - 2;
    if checksum(&frame[..checksum_index]) != frame[checksum_index] {
        return Err(GatewayError::InvalidResponse(
            "CJ/T 188 checksum mismatch".to_owned(),
        ));
    }
    if frame[1] != expected_type || frame[2..9] != expected_address {
        return Err(GatewayError::InvalidResponse(
            "CJ/T 188 response meter identity mismatch".to_owned(),
        ));
    }
    if frame[9] & 0x40 != 0 {
        return Err(GatewayError::Protocol(format!(
            "CJ/T 188 meter returned an exception: {:02x?}",
            &frame[11..checksum_index]
        )));
    }
    if frame[9] != CONTROL_READ_DATA_RESPONSE {
        return Err(GatewayError::InvalidResponse(format!(
            "unexpected CJ/T 188 response control code {:#04x}",
            frame[9]
        )));
    }
    let data = &frame[11..checksum_index];
    if data.len() < 3 {
        return Err(GatewayError::InvalidResponse(
            "truncated CJ/T 188 read response".to_owned(),
        ));
    }
    let data_id = u16::from_le_bytes([data[0], data[1]]);
    if data_id != expected_data_id || data[2] != expected_sequence {
        return Err(GatewayError::InvalidResponse(
            "CJ/T 188 response does not match request".to_owned(),
        ));
    }
    Ok(data[3..].to_vec())
}

fn decode_point(payload: &[u8], point: &Cjt188PointConfig) -> Result<Value> {
    use Cjt188DataType::*;
    let length = point.address.byte_len()?;
    let data = payload
        .get(point.address.byte_offset..)
        .and_then(|tail| tail.get(..length));
    let raw = match (point.address.data_type, data) {
        (BcdLe, Some(bytes)) => decode_bcd_le(bytes)?,
        (U8, Some(&[v])) => f64::from(v),
        (U16Le, Some(&[a, b])) => f64::from(u16::from_le_bytes([a, b])),
        (U32Le, Some(&[a, b, c, d])) => f64::from(u32::from_le_bytes([a, b, c, d])),
        (I16Le, Some(&[a, b])) => f64::from(i16::from_le_bytes([a, b])),
        (I32Le, Some(&[a, b, c, d])) => f64::from(i32::from_le_bytes([a, b, c, d])),
        (F32Le, Some(&[a, b, c, d])) => f64::from(f32::from_le_bytes([a, b, c, d])),
        _ => {
            return Err(GatewayError::InvalidResponse(format!(
                "CJ/T 188 payload is too short for point {}",
                point.id
            )));
        },
    };
    if !raw.is_finite() {
        return Err(GatewayError::DataConversion(
            "CJ/T 188 value is not finite".to_owned(),
        ));
    }
    serial_gateway::transform(point, raw).ok_or_else(|| {
        GatewayError::DataConversion("CJ/T 188 transformed value is not finite".to_owned())
    })
}

fn decode_bcd_le(data: &[u8]) -> Result<f64> {
    let mut value = 0_u64;
    for byte in data.iter().rev() {
        let low = byte & 0x0f;
        let high = byte >> 4;
        if low > 9 || high > 9 {
            return Err(GatewayError::DataConversion(
                "invalid CJ/T 188 BCD digit".to_owned(),
            ));
        }
        value = value
            .checked_mul(100)
            .and_then(|n| n.checked_add(u64::from(high * 10 + low)))
            .ok_or_else(|| GatewayError::DataConversion("BCD value overflow".to_owned()))?;
    }
    Ok(value as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocols::core::point::TransformConfig;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn polls_once_per_identifier_and_isolates_point_and_group_errors() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let params = Cjt188ParamsConfig::deserialize(&serde_json::json!({
            "host": "127.0.0.1", "port": listener.local_addr()?.port(),
            "meter_type": 16, "meter_address": "00000000000001",
        }))
        .map_err(|e| GatewayError::Config(e.to_string()))?;
        let points =
            [(4, 2, 0), (3, 1, 0), (2, 2, 1), (1, 1, 1)].map(|(id, data_id, byte_offset)| {
                PointConfig::telemetry(
                    id,
                    Cjt188PointMapping {
                        data_id,
                        byte_offset,
                        data_type: Cjt188DataType::U8,
                        byte_length: None,
                    },
                )
            });
        let mut channel = Cjt188Channel::new(params, 1, points.into())?;
        let failed_ids =
            |poll: &PollResult| poll.failures.iter().map(|f| f.point_id).collect::<Vec<_>>();
        assert_eq!(failed_ids(&channel.poll_once().await), [4, 3, 2, 1]);
        channel.connect().await?;
        let (mut peer, _) = listener.accept().await?;
        for seq in [1, 3] {
            // A short first payload fails one point. A stale sequence fails the whole second group.
            for data_id in [1, 2] {
                let response = encode_frame(
                    16,
                    channel.meter_address,
                    CONTROL_READ_DATA_RESPONSE,
                    &[data_id, 0, seq, 42],
                )?;
                peer.write_all(&response).await?;
            }
            let poll = channel.poll_once().await;
            assert_eq!(poll.success_count(), 1);
            assert_eq!(
                poll.data.iter().next().map(|p| (p.id, p.value)),
                Some((3, Value::Float(42.0)))
            );
            assert_eq!(failed_ids(&poll), [1, 4, 2]);
            for (id, expected) in [(1, seq), (2, seq + 1)] {
                let request = read_frame(&mut peer, Duration::from_secs(2)).await?;
                assert_eq!(&request[11..14], &[id, 0, expected]);
            }
        }
        let d = channel.diagnostics().await?;
        assert_eq!((d.read_count, d.error_count), (2, 4));
        channel.disconnect().await
    }

    #[test]
    fn address_is_bcd_encoded_low_byte_first() -> Result<()> {
        assert_eq!(
            parse_meter_address("12345678901234")?,
            [0x34, 0x12, 0x90, 0x78, 0x56, 0x34, 0x12]
        );
        Ok(())
    }

    #[test]
    fn request_and_response_frames_validate_identity_and_checksum() -> Result<()> {
        let address = parse_meter_address("00000000000001")?;
        let request = encode_read_request(0x10, address, 0x901f, 7)?;
        assert_eq!(&request[..11], &[0x68, 0x10, 1, 0, 0, 0, 0, 0, 0, 1, 3]);

        let response = encode_frame(
            0x10,
            address,
            CONTROL_READ_DATA_RESPONSE,
            &[0x1f, 0x90, 7, 0x78, 0x56, 0x34, 0x12],
        )?;
        assert_eq!(
            decode_read_response(&response, 0x10, address, 0x901f, 7)?,
            [0x78, 0x56, 0x34, 0x12]
        );
        Ok(())
    }

    #[test]
    fn bcd_and_numeric_mappings_decode_with_point_transform() -> Result<()> {
        let bcd = Cjt188PointMapping {
            data_id: 1,
            byte_offset: 0,
            data_type: Cjt188DataType::BcdLe,
            byte_length: Some(1),
        };
        let raw = Cjt188PointMapping {
            data_type: Cjt188DataType::U8,
            byte_length: None,
            ..bcd
        };
        let bcd_point =
            PointConfig::telemetry(1, bcd).with_transform(TransformConfig::linear(0.01, 0.0));
        assert_eq!(decode_point(&[0x78], &bcd_point)?, Value::Float(0.78));

        let signal = PointConfig::signal(2, raw).with_transform(TransformConfig {
            reverse: true,
            ..Default::default()
        });
        assert_eq!(decode_point(&[1], &signal)?, Value::Bool(false));
        Ok(())
    }

    #[test]
    fn mapping_is_read_only_and_strict() -> Result<()> {
        use serde_json::json;
        let mapping = json!({"data_id": 36895, "byte_offset": 1, "data_type": "u32_le"});
        assert!(parse_point_mapping(&mapping, PointType::Telemetry).is_ok());
        assert!(parse_point_mapping(&mapping, PointType::Control).is_err());
        for invalid in [
            json!({"data_id": 1, "byte_offset": 254, "data_type": "u32_le"}),
            json!({"data_id": 1, "data_type": "bcd_le"}),
            json!({"data_id": 1, "data_type": "u8", "byte_length": 1}),
            json!({"data_id": 1, "data_type": "u8", "unknown": true}),
        ] {
            assert!(parse_point_mapping(&invalid, PointType::Telemetry).is_err());
        }
        let bcd = parse_point_mapping(
            &json!({"data_id": 1, "data_type": "bcd_le", "byte_length": 4}),
            PointType::Telemetry,
        )?;
        assert_eq!(bcd.byte_len()?, 4);
        assert_eq!(decode_bcd_le(&[0x78, 0x56, 0x34, 0x12])?, 12_345_678.0);
        assert!(decode_bcd_le(&[0xfa]).is_err());
        Ok(())
    }
}
