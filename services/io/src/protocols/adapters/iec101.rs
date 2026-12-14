//! IEC 60870-5-101 unbalanced-master protocol adapter.
//!
//! Supports general interrogation over a native serial port or a transparent
//! TCP/serial gateway. The parser accepts the common single-point,
//! double-point, step-position, bit-string, normalized, scaled, floating-point,
//! and integrated-total ASDUs, with or without CP56Time2a timestamps.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use aether_core::PointType;
use aether_domain::PointQuality;
use async_trait::async_trait;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::time::timeout;

use super::serial_gateway::{self, Gateway, Transport, checksum};
use crate::protocols::core::data::{DataBatch, DataPoint};
use crate::protocols::core::diagnostics::AtomicDiagnostics;
use crate::protocols::core::error::{GatewayError, Result};
use crate::protocols::core::logging::{ChannelLogConfig, ChannelLogHandler, LogContext};
use crate::protocols::core::metadata::{
    DriverMetadata, HasMetadata, ParameterMetadata, ParameterType,
};
use crate::protocols::core::point::PointConfig;
use crate::protocols::core::traits::{ConnectionState, Diagnostics, PointFailure, PollResult};
use crate::protocols::runtime::ChannelRuntime;

const START_FIXED: u8 = 0x10;
const START_VARIABLE: u8 = 0x68;
const SINGLE_ACK: u8 = 0xe5;
const FRAME_END: u8 = 0x16;
const TYPE_GENERAL_INTERROGATION: u8 = 100;
const CAUSE_ACTIVATION: u8 = 6;
const CAUSE_ACTIVATION_CONFIRMATION: u8 = 7;
const CAUSE_ACTIVATION_TERMINATION: u8 = 10;
const MAX_INTERROGATION_FRAMES: usize = 256;

const fn default_port() -> u16 {
    2_404
}

const fn default_baud_rate() -> u32 {
    9_600
}

const fn default_timeout_ms() -> u64 {
    3_000
}

fn default_link_address_size() -> u8 {
    1
}

fn default_common_address_size() -> u8 {
    2
}

fn default_cause_size() -> u8 {
    2
}

fn default_ioa_size() -> u8 {
    3
}

/// IEC 101 channel parameters. Exactly one of `host` and `device` is required.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Iec101ParamsConfig {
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
    pub(crate) link_address: u16,
    #[serde(default = "default_link_address_size")]
    pub(crate) link_address_size: u8,
    pub(crate) common_address: u16,
    #[serde(default = "default_common_address_size")]
    pub(crate) common_address_size: u8,
    #[serde(default = "default_cause_size")]
    pub(crate) cause_size: u8,
    #[serde(default = "default_ioa_size")]
    pub(crate) ioa_size: u8,
}

impl Iec101ParamsConfig {
    fn gateway(&self) -> Gateway<'_> {
        Gateway {
            protocol: "IEC 101",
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
        for (name, width, address) in [
            ("link_address", self.link_address_size, self.link_address),
            (
                "common_address",
                self.common_address_size,
                self.common_address,
            ),
        ] {
            if !(1..=2).contains(&width) {
                return Err(GatewayError::Config(format!(
                    "IEC 101 {name}_size must be 1 or 2"
                )));
            }
            if width == 1 && address > u16::from(u8::MAX) {
                return Err(GatewayError::Config(format!(
                    "IEC 101 {name} exceeds configured one-byte field"
                )));
            }
        }
        if !(1..=2).contains(&self.cause_size) {
            return Err(GatewayError::Config(
                "IEC 101 cause_size must be 1 or 2".to_owned(),
            ));
        }
        if !(1..=3).contains(&self.ioa_size) {
            return Err(GatewayError::Config(
                "IEC 101 ioa_size must be between 1 and 3".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Per-point IEC 101 information object mapping.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Iec101PointMapping {
    pub(crate) ioa: u32,
    #[serde(default)]
    pub(crate) type_id: u8,
}

pub(crate) fn parse_point_mapping(
    mapping: &serde_json::Value,
    point_type: PointType,
) -> Result<Iec101PointMapping> {
    if !matches!(point_type, PointType::Telemetry | PointType::Signal) {
        return Err(GatewayError::Config(
            "IEC 101 command mappings are not enabled by this polling adapter".to_owned(),
        ));
    }
    let mapping = Iec101PointMapping::deserialize(mapping)
        .map_err(|error| GatewayError::Config(format!("invalid IEC 101 mapping: {error}")))?;
    if mapping.ioa > 0x00ff_ffff {
        return Err(GatewayError::Config(
            "IEC 101 IOA must fit the maximum three-byte field".to_owned(),
        ));
    }
    if mapping.type_id != 0 && !is_measurement_type(mapping.type_id) {
        return Err(GatewayError::Config(format!(
            "IEC 101 type_id {} is not a supported measurement type",
            mapping.type_id
        )));
    }
    Ok(mapping)
}

type Iec101PointConfig = PointConfig<Iec101PointMapping>;

/// IEC 101 general-interrogation polling channel.
pub struct Iec101Channel {
    channel_id: u32,
    params: Iec101ParamsConfig,
    points: Vec<Iec101PointConfig>,
    wildcard_ioas: BTreeSet<u32>,
    transport: Option<Transport>,
    frame_count_bit: bool,
    state: ConnectionState,
    diagnostics: AtomicDiagnostics,
    log_context: LogContext,
}

impl Iec101Channel {
    pub(crate) fn new(
        params: Iec101ParamsConfig,
        channel_id: u32,
        points: Vec<Iec101PointConfig>,
    ) -> Result<Self> {
        params.validate()?;
        let max_ioa = match params.ioa_size {
            1 => u32::from(u8::MAX),
            2 => u32::from(u16::MAX),
            _ => 0x00ff_ffff,
        };
        let mut wildcard_ioas = BTreeSet::new();
        for point in &points {
            if point.address.type_id == 0 {
                wildcard_ioas.insert(point.address.ioa);
            }
            if point.address.ioa > max_ioa {
                return Err(GatewayError::Config(format!(
                    "IEC 101 point {} IOA exceeds configured field width",
                    point.id
                )));
            }
        }
        Ok(Self {
            channel_id,
            params,
            points,
            wildcard_ioas,
            transport: None,
            frame_count_bit: false,
            state: ConnectionState::Disconnected,
            diagnostics: AtomicDiagnostics::new(),
            log_context: LogContext::new(channel_id),
        })
    }

    async fn general_interrogation(&mut self) -> Result<PollResult> {
        let asdu = encode_general_interrogation_asdu(&self.params);
        let control = 0x53 | if self.frame_count_bit { 0x20 } else { 0 };
        self.frame_count_bit = !self.frame_count_bit;
        let request = encode_variable_frame(
            control,
            self.params.link_address,
            self.params.link_address_size,
            &asdu,
        )?;
        let duration = Duration::from_millis(self.params.timeout_ms);
        let transport = self.transport.as_mut().ok_or(GatewayError::NotConnected)?;
        serial_gateway::write_frame(transport, &request, duration).await?;
        let mut values = BTreeMap::new();
        let mut confirmed = false;
        for _ in 0..MAX_INTERROGATION_FRAMES {
            let frame = read_frame(transport, duration, self.params.link_address_size).await?;
            if frame == [SINGLE_ACK] || frame.first() == Some(&START_FIXED) {
                continue;
            }
            let asdu = decode_variable_frame(
                &frame,
                self.params.link_address,
                self.params.link_address_size,
            )?;
            let header = parse_asdu_header(asdu, &self.params)?;
            match (header.type_id, header.cause) {
                (TYPE_GENERAL_INTERROGATION, CAUSE_ACTIVATION_CONFIRMATION) => confirmed = true,
                (TYPE_GENERAL_INTERROGATION, CAUSE_ACTIVATION_TERMINATION) if confirmed => {
                    return Ok(self.project_points(&values));
                },
                (TYPE_GENERAL_INTERROGATION, CAUSE_ACTIVATION_TERMINATION) => break,
                (kind, _) if is_measurement_type(kind) => {
                    decode_measurement_asdu(asdu, &self.params, &header, &mut values)?;
                },
                _ => {},
            }
        }
        Err(GatewayError::InvalidResponse(
            "IEC 101 general interrogation did not complete".to_owned(),
        ))
    }

    fn project_points(&self, values: &BTreeMap<(u32, u8), (f64, PointQuality)>) -> PollResult {
        let mut data = DataBatch::with_capacity(self.points.len());
        let mut failures = Vec::new();
        for point in &self.points {
            let Iec101PointMapping { ioa, type_id } = point.address;
            // A wildcard applies to every mapping at this IOA. Prefer an exact
            // match, then the lowest returned type at this address only.
            let value = values.get(&(ioa, type_id)).or_else(|| {
                self.wildcard_ioas.get(&ioa)?;
                values
                    .range((ioa, 0)..=(ioa, u8::MAX))
                    .next()
                    .map(|(_, v)| v)
            });
            let Some(&(raw, quality)) = value else {
                failures.push(PointFailure::new(
                    point.id,
                    "IEC 101 interrogation returned no mapped value",
                ));
                continue;
            };
            let Some(value) = serial_gateway::transform(point, raw) else {
                failures.push(PointFailure::new(
                    point.id,
                    "IEC 101 transformed value is not finite",
                ));
                continue;
            };
            let mut data_point = DataPoint::new(point.id, point.point_type, value);
            data_point.quality = quality;
            data.add(data_point);
        }
        PollResult { data, failures }
    }
}

impl HasMetadata for Iec101Channel {
    fn metadata() -> DriverMetadata {
        let mut parameters = serial_gateway::parameters(
            default_port(),
            default_baud_rate(),
            default_timeout_ms(),
            "Transparent serial gateway host; mutually exclusive with device",
            "Transparent serial gateway port",
            "Interrogation frame timeout in milliseconds",
        );
        parameters.extend([
            integer_parameter("link_address", "Link address", 0, u64::from(u16::MAX)),
            integer_parameter("link_address_size", "Link address size", 1, 2),
            integer_parameter("common_address", "Common address", 0, u64::from(u16::MAX)),
            integer_parameter("common_address_size", "Common address size", 1, 2),
            integer_parameter("cause_size", "Cause size", 1, 2),
            integer_parameter("ioa_size", "IOA size", 1, 3),
        ]);
        DriverMetadata {
            name: "iec101",
            display_name: "IEC 60870-5-101",
            description: "IEC 101 unbalanced master over serial or transparent TCP gateway",
            is_recommended: true,
            example_config: serde_json::json!({
                "device": "/dev/ttyUSB0",
                "baud_rate": default_baud_rate(),
                "parity": "even",
                "timeout_ms": default_timeout_ms(),
                "link_address": 1,
                "link_address_size": 1,
                "common_address": 1,
                "common_address_size": 2,
                "cause_size": 2,
                "ioa_size": 3
            }),
            parameters,
        }
    }
}

fn integer_parameter(
    name: &'static str,
    display_name: &'static str,
    minimum: u64,
    maximum: u64,
) -> ParameterMetadata {
    ParameterMetadata::required(
        name,
        display_name,
        "IEC 101 link-layer or ASDU field",
        ParameterType::Integer,
    )
    .with_integer_range(minimum, maximum)
}

#[async_trait]
impl ChannelRuntime for Iec101Channel {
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
        if self.transport.is_none() {
            return serial_gateway::not_connected(&self.points);
        }
        match self.general_interrogation().await {
            Ok(poll) => {
                self.diagnostics.add_read(poll.success_count() as u64);
                self.diagnostics.add_error(poll.failure_count() as u64);
                poll
            },
            Err(error) => {
                let message = error.to_string();
                self.diagnostics.record_error(&message);
                PollResult::failed(
                    self.points
                        .iter()
                        .map(|point| PointFailure::with_error(point.id, message.clone()))
                        .collect(),
                )
            },
        }
    }

    async fn diagnostics(&self) -> Result<Diagnostics> {
        let snapshot = self.diagnostics.snapshot();
        Ok(Diagnostics {
            protocol: "iec101".to_owned(),
            connection_state: self.state,
            read_count: snapshot.read_count,
            write_count: snapshot.write_count,
            error_count: snapshot.error_count,
            last_error: snapshot.last_error,
            extra: serde_json::json!({
                "channel_id": self.channel_id,
                "link_address": self.params.link_address,
                "common_address": self.params.common_address,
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

async fn read_frame(
    stream: &mut (impl AsyncRead + Unpin),
    duration: Duration,
    link_address_size: u8,
) -> Result<Vec<u8>> {
    timeout(duration, read_frame_inner(stream, link_address_size))
        .await
        .map_err(|_| GatewayError::ReadTimeout)?
}

async fn read_frame_inner(
    stream: &mut (impl AsyncRead + Unpin),
    link_address_size: u8,
) -> Result<Vec<u8>> {
    match stream.read_u8().await? {
        SINGLE_ACK => Ok(vec![SINGLE_ACK]),
        START_FIXED => {
            let mut frame = vec![0; usize::from(link_address_size) + 4];
            frame[0] = START_FIXED;
            stream.read_exact(&mut frame[1..]).await?;
            Ok(frame)
        },
        START_VARIABLE => {
            let mut length_header = [0_u8; 3];
            stream.read_exact(&mut length_header).await?;
            if length_header[0] != length_header[1] || length_header[2] != START_VARIABLE {
                return Err(GatewayError::InvalidResponse(
                    "invalid IEC 101 variable frame header".to_owned(),
                ));
            }
            let length = usize::from(length_header[0]);
            if length == 0 {
                return Err(GatewayError::InvalidResponse(
                    "invalid IEC 101 variable frame length".to_owned(),
                ));
            }
            let mut frame = vec![0; length + 6];
            frame[0] = START_VARIABLE;
            frame[1..4].copy_from_slice(&length_header);
            stream.read_exact(&mut frame[4..]).await?;
            Ok(frame)
        },
        value => Err(GatewayError::InvalidResponse(format!(
            "unexpected IEC 101 frame start {value:#04x}"
        ))),
    }
}

fn encode_variable_frame(
    control: u8,
    link_address: u16,
    link_address_size: u8,
    asdu: &[u8],
) -> Result<Vec<u8>> {
    let payload_length = 1_usize + usize::from(link_address_size) + asdu.len();
    let length = u8::try_from(payload_length).map_err(|_| {
        GatewayError::InvalidData("IEC 101 link payload exceeds 255 bytes".to_owned())
    })?;
    let mut frame = vec![START_VARIABLE, length, length, START_VARIABLE, control];
    encode_le(link_address.into(), link_address_size, &mut frame);
    frame.extend_from_slice(asdu);
    frame.push(checksum(&frame[4..]));
    frame.push(FRAME_END);
    Ok(frame)
}

fn decode_variable_frame(
    frame: &[u8],
    expected_link_address: u16,
    link_address_size: u8,
) -> Result<&[u8]> {
    if frame.len() < 8
        || frame[0] != START_VARIABLE
        || frame[1] != frame[2]
        || frame[3] != START_VARIABLE
        || frame.last() != Some(&FRAME_END)
    {
        return Err(GatewayError::InvalidResponse(
            "invalid IEC 101 variable frame".to_owned(),
        ));
    }
    let length = usize::from(frame[1]);
    if frame.len() != length + 6 {
        return Err(GatewayError::InvalidResponse(
            "IEC 101 variable frame length mismatch".to_owned(),
        ));
    }
    // Link user data is one control byte plus the link address. A shorter
    // declared length leaves the ASDU slice below inverted, so a garbled serial
    // line or a hostile transparent-TCP gateway would panic the channel task.
    if length < 1 + usize::from(link_address_size) {
        return Err(GatewayError::InvalidResponse(
            "IEC 101 variable frame is shorter than its link address".to_owned(),
        ));
    }
    let checksum_index = frame.len() - 2;
    if checksum(&frame[4..checksum_index]) != frame[checksum_index] {
        return Err(GatewayError::InvalidResponse(
            "IEC 101 checksum mismatch".to_owned(),
        ));
    }
    let address_start = 5;
    let address_end = address_start + usize::from(link_address_size);
    let address = decode_le(&frame[address_start..address_end]);
    if address != u32::from(expected_link_address) {
        return Err(GatewayError::InvalidResponse(
            "IEC 101 link address mismatch".to_owned(),
        ));
    }
    Ok(&frame[address_end..checksum_index])
}

fn encode_general_interrogation_asdu(params: &Iec101ParamsConfig) -> Vec<u8> {
    let mut asdu = vec![TYPE_GENERAL_INTERROGATION, 1, CAUSE_ACTIVATION];
    if params.cause_size == 2 {
        asdu.push(0);
    }
    encode_le(
        params.common_address.into(),
        params.common_address_size,
        &mut asdu,
    );
    encode_le(0, params.ioa_size, &mut asdu);
    asdu.push(20);
    asdu
}

#[derive(Debug, Clone, Copy)]
struct AsduHeader {
    type_id: u8,
    count: usize,
    sequence: bool,
    cause: u8,
    objects_start: usize,
}

fn parse_asdu_header(asdu: &[u8], params: &Iec101ParamsConfig) -> Result<AsduHeader> {
    let common_start = 2 + usize::from(params.cause_size);
    let common_end = common_start + usize::from(params.common_address_size);
    if asdu.len() < common_end {
        return Err(GatewayError::InvalidResponse(
            "truncated IEC 101 ASDU header".to_owned(),
        ));
    }
    if decode_le(&asdu[common_start..common_end]) != u32::from(params.common_address) {
        return Err(GatewayError::InvalidResponse(
            "IEC 101 common address mismatch".to_owned(),
        ));
    }
    Ok(AsduHeader {
        type_id: asdu[0],
        count: usize::from(asdu[1] & 0x7f),
        sequence: asdu[1] & 0x80 != 0,
        cause: asdu[2] & 0x3f,
        objects_start: common_end,
    })
}

fn decode_measurement_asdu(
    asdu: &[u8],
    params: &Iec101ParamsConfig,
    header: &AsduHeader,
    output: &mut BTreeMap<(u32, u8), (f64, PointQuality)>,
) -> Result<()> {
    let value_length = measurement_value_length(header.type_id).ok_or_else(|| {
        GatewayError::Unsupported(format!("unsupported IEC 101 ASDU type {}", header.type_id))
    })?;
    let mut cursor = header.objects_start;
    let mut base_ioa = None;
    for index in 0..header.count {
        let ioa = if header.sequence && index > 0 {
            base_ioa
                .and_then(|base: u32| base.checked_add(index as u32))
                .ok_or_else(|| GatewayError::InvalidResponse("IEC 101 IOA overflow".to_owned()))?
        } else {
            let end = cursor + usize::from(params.ioa_size);
            let ioa = decode_le(asdu.get(cursor..end).ok_or_else(|| {
                GatewayError::InvalidResponse("truncated IEC 101 IOA".to_owned())
            })?);
            cursor = end;
            base_ioa.get_or_insert(ioa);
            ioa
        };
        let end = cursor + value_length;
        let value = asdu.get(cursor..end).ok_or_else(|| {
            GatewayError::InvalidResponse("truncated IEC 101 information object".to_owned())
        })?;
        cursor = end;
        output.insert(
            (ioa, header.type_id),
            decode_measurement(header.type_id, value)?,
        );
    }
    Ok(())
}

fn measurement_value_length(type_id: u8) -> Option<usize> {
    match type_id {
        1 | 3 => Some(1),
        5 => Some(2),
        7 | 13 | 15 => Some(5),
        9 | 11 => Some(3),
        30 | 31 => Some(8),
        32 => Some(9),
        33 | 36 | 37 => Some(12),
        34 | 35 => Some(10),
        _ => None,
    }
}

fn is_measurement_type(type_id: u8) -> bool {
    measurement_value_length(type_id).is_some()
}

fn decode_measurement(type_id: u8, value: &[u8]) -> Result<(f64, PointQuality)> {
    // CP56Time2a variants append seven bytes after the same value and quality.
    let (numeric, quality_byte) = match (type_id, value) {
        (1 | 30, &[v, ..]) => (f64::from(v & 1), v),
        (3 | 31, &[v, ..]) => (f64::from(v & 3), v),
        (5 | 32, &[v, q, ..]) => {
            let raw = v & 0x7f;
            let signed = if raw & 0x40 == 0 { raw } else { raw | 0x80 };
            (f64::from(i8::from_ne_bytes([signed])), q)
        },
        (7 | 33, &[a, b, c, d, q, ..]) => (f64::from(u32::from_le_bytes([a, b, c, d])), q),
        (9 | 34, &[a, b, q, ..]) => (f64::from(i16::from_le_bytes([a, b])) / 32_768.0, q),
        (11 | 35, &[a, b, q, ..]) => (f64::from(i16::from_le_bytes([a, b])), q),
        (13 | 36, &[a, b, c, d, q, ..]) => (f64::from(f32::from_le_bytes([a, b, c, d])), q),
        (15 | 37, &[a, b, c, d, q, ..]) => (f64::from(i32::from_le_bytes([a, b, c, d])), q),
        _ if is_measurement_type(type_id) => {
            return Err(GatewayError::InvalidResponse(
                "truncated IEC 101 quality descriptor".to_owned(),
            ));
        },
        _ => {
            return Err(GatewayError::Unsupported(format!(
                "unsupported IEC 101 measurement type {type_id}"
            )));
        },
    };
    // Integrated totals use BCR: bit 4 belongs to the sequence number, not quality.
    let uncertain_mask = if matches!(type_id, 15 | 37) {
        0x60
    } else {
        0x70
    };
    let quality = if quality_byte & 0x80 != 0 {
        PointQuality::Bad
    } else if quality_byte & uncertain_mask != 0 {
        PointQuality::Uncertain
    } else {
        PointQuality::Good
    };
    if !numeric.is_finite() {
        return Err(GatewayError::DataConversion(
            "IEC 101 measurement is not finite".to_owned(),
        ));
    }
    Ok((numeric, quality))
}

fn encode_le(value: u32, width: u8, output: &mut Vec<u8>) {
    output.extend_from_slice(&value.to_le_bytes()[..usize::from(width)]);
}

fn decode_le(bytes: &[u8]) -> u32 {
    let mut value = [0_u8; 4];
    value[..bytes.len()].copy_from_slice(bytes);
    u32::from_le_bytes(value)
}

#[cfg(test)]
mod tests;
