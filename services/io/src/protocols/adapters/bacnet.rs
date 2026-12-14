//! BACnet/IP protocol adapter.
//!
//! The adapter speaks direct BACnet/IP over UDP and deliberately implements a
//! small, interoperable client surface: confirmed `ReadProperty` and
//! `WriteProperty`. Device discovery, BBMD management, BACnet/SC, COV
//! subscriptions, and protocol model catalogs remain outside this adapter.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use aether_core::PointType;
use async_trait::async_trait;
use serde::Deserialize;
use tokio::net::{UdpSocket, lookup_host};
use tokio::time::timeout;

use crate::protocols::core::data::{DataBatch, DataPoint, Value};
use crate::protocols::core::diagnostics::AtomicDiagnostics;
use crate::protocols::core::error::{GatewayError, Result};
use crate::protocols::core::logging::{ChannelLogConfig, ChannelLogHandler, LogContext};
use crate::protocols::core::metadata::{
    DriverMetadata, HasMetadata, ParameterMetadata, ParameterType,
};
use crate::protocols::core::point::TransformConfig;
use crate::protocols::core::traits::{ConnectionState, Diagnostics, PointFailure, PollResult};
use crate::protocols::runtime::ChannelRuntime;

const BACNET_IP_TYPE: u8 = 0x81;
const BVLC_ORIGINAL_UNICAST_NPDU: u8 = 0x0a;
const SERVICE_CONFIRMED_READ_PROPERTY: u8 = 0x0c;
const SERVICE_CONFIRMED_WRITE_PROPERTY: u8 = 0x0f;
const DEFAULT_PORT: u16 = 47_808;
const DEFAULT_TIMEOUT_MS: u64 = 2_000;
const MAX_DATAGRAM: usize = 1_476;

fn default_port() -> u16 {
    DEFAULT_PORT
}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

/// BACnet/IP channel parameters.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BacnetParamsConfig {
    pub(crate) host: String,
    #[serde(default = "default_port")]
    pub(crate) port: u16,
    #[serde(default = "default_timeout_ms")]
    pub(crate) timeout_ms: u64,
    #[serde(default)]
    pub(crate) local_port: u16,
}

impl BacnetParamsConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.host.trim().is_empty() {
            return Err(GatewayError::Config(
                "BACnet/IP host must not be blank".to_owned(),
            ));
        }
        if self.port == 0 {
            return Err(GatewayError::Config(
                "BACnet/IP port must be greater than zero".to_owned(),
            ));
        }
        if self.timeout_ms == 0 || self.timeout_ms > aether_config::io::MAX_CHANNEL_TIMING_MS {
            return Err(GatewayError::Config(format!(
                "BACnet/IP timeout_ms must be between 1 and {}",
                aether_config::io::MAX_CHANNEL_TIMING_MS
            )));
        }
        Ok(())
    }
}

/// Per-point BACnet object/property address.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct BacnetPointMapping {
    pub(crate) object_type: u16,
    pub(crate) object_instance: u32,
    pub(crate) property_id: u32,
    #[serde(default)]
    pub(crate) array_index: Option<u32>,
    #[serde(default)]
    pub(crate) priority: Option<u8>,
}

impl BacnetPointMapping {
    fn validate(&self) -> Result<()> {
        if self.object_type > 0x03ff {
            return Err(GatewayError::Config(
                "BACnet object_type must fit the 10-bit object type field".to_owned(),
            ));
        }
        if self.object_instance > 0x003f_ffff {
            return Err(GatewayError::Config(
                "BACnet object_instance must fit the 22-bit instance field".to_owned(),
            ));
        }
        if self
            .priority
            .is_some_and(|priority| !(1..=16).contains(&priority))
        {
            return Err(GatewayError::Config(
                "BACnet command priority must be between 1 and 16".to_owned(),
            ));
        }
        Ok(())
    }
}

pub(crate) fn parse_point_mapping(
    mapping: &serde_json::Value,
    _point_type: PointType,
) -> Result<BacnetPointMapping> {
    let mapping = BacnetPointMapping::deserialize(mapping)
        .map_err(|error| GatewayError::Config(format!("invalid BACnet mapping: {error}")))?;
    mapping.validate()?;
    Ok(mapping)
}

#[derive(Debug)]
pub(crate) struct BacnetPointConfig {
    pub(crate) point_id: u32,
    pub(crate) point_type: PointType,
    pub(crate) mapping: BacnetPointMapping,
    pub(crate) scale: f64,
    pub(crate) offset: f64,
    pub(crate) reverse: bool,
}

/// One BACnet/IP channel targeting a known device address.
pub struct BacnetChannel {
    channel_id: u32,
    params: BacnetParamsConfig,
    points: Vec<BacnetPointConfig>,
    socket: Option<UdpSocket>,
    state: ConnectionState,
    invoke_id: u8,
    diagnostics: AtomicDiagnostics,
    log_context: LogContext,
}

impl BacnetChannel {
    pub(crate) fn new(
        params: BacnetParamsConfig,
        channel_id: u32,
        points: Vec<BacnetPointConfig>,
    ) -> Result<Self> {
        params.validate()?;
        Ok(Self {
            channel_id,
            params,
            points,
            socket: None,
            state: ConnectionState::Disconnected,
            invoke_id: 0,
            diagnostics: AtomicDiagnostics::new(),
            log_context: LogContext::new(channel_id),
        })
    }

    /// Discard late UDP replies without extending this request's deadline.
    async fn transact<T>(
        &self,
        invoke_id: u8,
        apdu: &[u8],
        decode: fn(&[u8], u8) -> Result<T>,
    ) -> Result<T> {
        let socket = self.socket.as_ref().ok_or(GatewayError::NotConnected)?;
        let packet = encode_bvlc(apdu)?;
        let timeout_duration = Duration::from_millis(self.params.timeout_ms);
        timeout(timeout_duration, socket.send(&packet))
            .await
            .map_err(|_| GatewayError::WriteTimeout)??;

        let deadline = tokio::time::Instant::now() + timeout_duration;
        let mut response = [0_u8; MAX_DATAGRAM];
        loop {
            let length = tokio::time::timeout_at(deadline, socket.recv(&mut response))
                .await
                .map_err(|_| GatewayError::ReadTimeout)??;
            // Every confirmed-service reply carries its invoke ID in the byte
            // after the PDU type, whichever reply kind it is.
            if let Ok(reply) = decode_bvlc_apdu(&response[..length])
                && reply.get(1) == Some(&invoke_id)
            {
                return decode(reply, invoke_id);
            }
            self.diagnostics
                .record_error("discarded a BACnet datagram that answers no pending request");
        }
    }

    async fn read_point(&self, invoke_id: u8, point: &BacnetPointConfig) -> Result<Value> {
        let request = property_request(invoke_id, SERVICE_CONFIRMED_READ_PROPERTY, &point.mapping)?;
        let raw = self
            .transact(invoke_id, &request, decode_read_property_ack)
            .await?;
        transform_value(raw, point)
    }

    async fn write_points(&mut self, kind: PointType, commands: &[(u32, f64)]) -> Result<usize> {
        for &(id, value) in commands {
            self.write_point(kind, id, value).await?;
            self.diagnostics.inc_write();
        }
        Ok(commands.len())
    }

    async fn write_point(
        &mut self,
        point_type: PointType,
        point_id: u32,
        value: f64,
    ) -> Result<()> {
        let point = self
            .points
            .iter()
            .find(|point| point.point_id == point_id && point.point_type == point_type)
            .ok_or_else(|| GatewayError::PointNotFound(point_id.to_string()))?;
        let invoke_id = next_invoke_id(&mut self.invoke_id);
        let wire_value = match point_type {
            PointType::Control if point.reverse => f64::from(value == 0.0),
            PointType::Adjustment => {
                if point.scale == 0.0 {
                    return Err(GatewayError::Config(
                        "BACnet adjustment scale must not be zero".to_owned(),
                    ));
                }
                (value - point.offset) / point.scale
            },
            _ => value,
        };
        let request = encode_write_property(invoke_id, &point.mapping, wire_value)?;
        self.transact(invoke_id, &request, decode_simple_ack).await
    }
}

impl HasMetadata for BacnetChannel {
    fn metadata() -> DriverMetadata {
        DriverMetadata {
            name: "bacnet_ip",
            display_name: "BACnet/IP",
            description: "BACnet/IP direct UDP client with ReadProperty and WriteProperty",
            is_recommended: true,
            example_config: serde_json::json!({
                "host": "192.168.1.20",
                "port": DEFAULT_PORT,
                "timeout_ms": DEFAULT_TIMEOUT_MS,
                "local_port": 0
            }),
            parameters: vec![
                ParameterMetadata::required(
                    "host",
                    "Device host",
                    "BACnet/IP device hostname or IP address",
                    ParameterType::String,
                )
                .with_min_length(1),
                ParameterMetadata::optional(
                    "port",
                    "UDP port",
                    "BACnet/IP UDP port",
                    ParameterType::Integer,
                    serde_json::json!(DEFAULT_PORT),
                )
                .with_integer_range(1, u64::from(u16::MAX)),
                ParameterMetadata::optional(
                    "timeout_ms",
                    "Timeout",
                    "Read and write timeout in milliseconds",
                    ParameterType::Integer,
                    serde_json::json!(DEFAULT_TIMEOUT_MS),
                )
                .with_integer_range(1, aether_config::io::MAX_CHANNEL_TIMING_MS),
                ParameterMetadata::optional(
                    "local_port",
                    "Local UDP port",
                    "Local UDP port; zero selects an ephemeral port",
                    ParameterType::Integer,
                    serde_json::json!(0),
                )
                .with_integer_range(0, u64::from(u16::MAX)),
            ],
        }
    }
}

#[async_trait]
impl ChannelRuntime for BacnetChannel {
    async fn connect(&mut self) -> Result<()> {
        self.state = ConnectionState::Connecting;
        let connection_error = |error: std::io::Error| GatewayError::Connection(error.to_string());
        let mut addresses = lookup_host((self.params.host.as_str(), self.params.port))
            .await
            .map_err(connection_error)?;
        let remote = addresses.next().ok_or_else(|| {
            GatewayError::Connection("BACnet/IP host resolved to no addresses".to_owned())
        })?;
        let local_ip = match remote.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            IpAddr::V6(_) => IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED),
        };
        let socket = UdpSocket::bind(SocketAddr::new(local_ip, self.params.local_port))
            .await
            .map_err(connection_error)?;
        socket.connect(remote).await.map_err(connection_error)?;
        self.socket = Some(socket);
        self.state = ConnectionState::Connected;
        Ok(())
    }

    async fn disconnect(&mut self) -> Result<()> {
        self.socket = None;
        self.state = ConnectionState::Disconnected;
        Ok(())
    }

    async fn poll_once(&mut self) -> PollResult {
        if self.socket.is_none() {
            return PollResult::failed(
                self.points
                    .iter()
                    .map(|point| PointFailure::new(point.point_id, "Not connected"))
                    .collect(),
            );
        }

        let mut data = DataBatch::with_capacity(self.points.len());
        let mut failures = Vec::new();
        for point in self
            .points
            .iter()
            .filter(|point| matches!(point.point_type, PointType::Telemetry | PointType::Signal))
        {
            let invoke_id = next_invoke_id(&mut self.invoke_id);
            match self.read_point(invoke_id, point).await {
                Ok(value) => {
                    data.add(DataPoint::new(point.point_id, point.point_type, value));
                    self.diagnostics.inc_read();
                },
                Err(error) => {
                    let message = error.to_string();
                    self.diagnostics.record_error(&message);
                    failures.push(PointFailure::with_error(point.point_id, message));
                },
            }
        }
        PollResult { data, failures }
    }

    async fn write_control(&mut self, commands: &[(u32, f64)]) -> Result<usize> {
        self.write_points(PointType::Control, commands).await
    }

    async fn write_adjustment(&mut self, adjustments: &[(u32, f64)]) -> Result<usize> {
        self.write_points(PointType::Adjustment, adjustments).await
    }

    async fn diagnostics(&self) -> Result<Diagnostics> {
        let snapshot = self.diagnostics.snapshot();
        Ok(Diagnostics {
            protocol: "bacnet_ip".to_owned(),
            connection_state: self.state,
            read_count: snapshot.read_count,
            write_count: snapshot.write_count,
            error_count: snapshot.error_count,
            last_error: snapshot.last_error,
            extra: serde_json::json!({
                "channel_id": self.channel_id,
                "host": self.params.host,
                "port": self.params.port,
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

fn next_invoke_id(last: &mut u8) -> u8 {
    *last = last.wrapping_add(1);
    *last
}

fn encode_bvlc(apdu: &[u8]) -> Result<Vec<u8>> {
    let length = 6_usize
        .checked_add(apdu.len())
        .ok_or_else(|| GatewayError::Protocol("BACnet packet length overflow".to_owned()))?;
    let length = u16::try_from(length)
        .map_err(|_| GatewayError::Protocol("BACnet packet exceeds u16 length".to_owned()))?;
    let mut packet = Vec::with_capacity(usize::from(length));
    packet.extend_from_slice(&[
        BACNET_IP_TYPE,
        BVLC_ORIGINAL_UNICAST_NPDU,
        (length >> 8) as u8,
        length as u8,
        0x01,
        0x04,
    ]);
    packet.extend_from_slice(apdu);
    Ok(packet)
}

fn decode_bvlc_apdu(packet: &[u8]) -> Result<&[u8]> {
    if packet.len() < 6 || packet[0] != BACNET_IP_TYPE {
        return Err(GatewayError::InvalidResponse(
            "invalid BACnet/IP BVLC header".to_owned(),
        ));
    }
    let declared = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
    if declared != packet.len() {
        return Err(GatewayError::InvalidResponse(format!(
            "BACnet/IP length mismatch: declared {declared}, received {}",
            packet.len()
        )));
    }
    if packet[4] != 0x01 {
        return Err(GatewayError::InvalidResponse(
            "unsupported BACnet NPDU version".to_owned(),
        ));
    }

    let control = packet[5];
    let mut rest = &packet[6..];
    if control & 0x20 != 0 {
        rest = skip_npdu_address(rest)?;
        // Destination address is followed by the hop count.
        rest = rest.get(1..).unwrap_or_default();
    }
    if control & 0x08 != 0 {
        rest = skip_npdu_address(rest)?;
    }
    if control & 0x80 != 0 {
        return Err(GatewayError::InvalidResponse(
            "BACnet network-layer message is not an application response".to_owned(),
        ));
    }
    if rest.is_empty() {
        return Err(GatewayError::InvalidResponse(
            "missing BACnet APDU".to_owned(),
        ));
    }
    Ok(rest)
}

fn skip_npdu_address(input: &[u8]) -> Result<&[u8]> {
    let truncated = || GatewayError::InvalidResponse("truncated BACnet NPDU address".to_owned());
    let length = *input.get(2).ok_or_else(truncated)?;
    input.get(3 + usize::from(length)..).ok_or_else(truncated)
}

fn property_request(invoke_id: u8, service: u8, mapping: &BacnetPointMapping) -> Result<Vec<u8>> {
    let mut apdu = vec![0x00, 0x05, invoke_id, service, 0x0c];
    let object = (u32::from(mapping.object_type) << 22) | mapping.object_instance;
    apdu.extend_from_slice(&object.to_be_bytes());
    encode_context_unsigned(1, mapping.property_id, &mut apdu)?;
    if let Some(array_index) = mapping.array_index {
        encode_context_unsigned(2, array_index, &mut apdu)?;
    }
    Ok(apdu)
}

fn encode_write_property(
    invoke_id: u8,
    mapping: &BacnetPointMapping,
    value: f64,
) -> Result<Vec<u8>> {
    if !value.is_finite() {
        return Err(GatewayError::InvalidData(
            "BACnet write value must be finite".to_owned(),
        ));
    }
    let mut apdu = property_request(invoke_id, SERVICE_CONFIRMED_WRITE_PROPERTY, mapping)?;
    apdu.push(0x3e);
    if matches!(mapping.object_type, 4 | 5) {
        apdu.extend_from_slice(&[0x91, u8::from(value != 0.0)]);
    } else {
        // A finite f64 can still narrow to an infinite BACnet Real.
        let real = value as f32;
        if !real.is_finite() {
            return Err(GatewayError::DataConversion(format!(
                "BACnet write value {value} does not fit a 32-bit BACnet Real"
            )));
        }
        apdu.push(0x44);
        apdu.extend_from_slice(&real.to_be_bytes());
    }
    apdu.push(0x3f);
    if let Some(priority) = mapping.priority {
        encode_context_unsigned(4, u32::from(priority), &mut apdu)?;
    }
    Ok(apdu)
}

fn encode_context_unsigned(tag: u8, value: u32, output: &mut Vec<u8>) -> Result<()> {
    if tag > 14 {
        return Err(GatewayError::Internal(
            "extended BACnet context tags are unsupported".to_owned(),
        ));
    }
    // Context integers use the shortest big-endian representation, including one byte for zero.
    let width = 4 - (value.leading_zeros() / 8).min(3) as u8;
    let bytes = &value.to_be_bytes()[4 - usize::from(width)..];
    output.push((tag << 4) | 0x08 | width);
    output.extend_from_slice(bytes);
    Ok(())
}

/// Skips one primitive context-tagged element and returns the remaining bytes.
///
/// A ReadProperty ACK precedes its opening tag with an object identifier and a
/// property identifier, optionally followed by an array index. All three are
/// primitive context tags, so their length lives in the low three tag bits.
fn skip_context_element(body: &[u8], expected_tag: u8) -> Result<&[u8]> {
    let &tag = body.first().ok_or_else(|| {
        GatewayError::InvalidResponse("truncated BACnet ReadProperty ACK".to_owned())
    })?;
    if tag & 0x08 == 0 || tag >> 4 != expected_tag {
        return Err(GatewayError::InvalidResponse(format!(
            "unexpected BACnet ACK element, wanted context tag {expected_tag}"
        )));
    }
    let length = usize::from(tag & 0x07);
    if length == 5 {
        return Err(GatewayError::InvalidResponse(
            "extended-length BACnet context tags are not supported".to_owned(),
        ));
    }
    body.get(1 + length..).ok_or_else(|| {
        GatewayError::InvalidResponse("truncated BACnet ReadProperty ACK".to_owned())
    })
}

fn decode_read_property_ack(apdu: &[u8], invoke_id: u8) -> Result<Value> {
    let body = parse_ack_header(apdu, invoke_id, SERVICE_CONFIRMED_READ_PROPERTY)?;
    // The opening tag byte can occur inside an object ID. Walk the tags in order.
    let after_object = skip_context_element(body, 0)?;
    let after_property = skip_context_element(after_object, 1)?;
    let after_index = match after_property.first() {
        Some(tag) if tag >> 4 == 2 && tag & 0x08 != 0 => skip_context_element(after_property, 2)?,
        _ => after_property,
    };
    match after_index.split_first() {
        Some((&0x3e, value)) => decode_application_value(value),
        _ => Err(GatewayError::InvalidResponse(
            "missing BACnet property value".to_owned(),
        )),
    }
}

fn decode_simple_ack(apdu: &[u8], invoke_id: u8) -> Result<()> {
    match apdu {
        [pdu, id, SERVICE_CONFIRMED_WRITE_PROPERTY, ..] if pdu >> 4 == 2 && *id == invoke_id => {
            Ok(())
        },
        _ => Err(decode_apdu_error(apdu, invoke_id)),
    }
}

fn parse_ack_header(apdu: &[u8], invoke_id: u8, service: u8) -> Result<&[u8]> {
    let &[pdu, id, _, ..] = apdu else {
        return Err(GatewayError::InvalidResponse(
            "truncated BACnet APDU".to_owned(),
        ));
    };
    if pdu >> 4 != 3 {
        return Err(decode_apdu_error(apdu, invoke_id));
    }
    let service_index = if pdu & 0x08 == 0 { 2 } else { 4 };
    let Some(&reply_service) = apdu.get(service_index) else {
        return Err(GatewayError::InvalidResponse(
            "truncated segmented BACnet ComplexACK".to_owned(),
        ));
    };
    if id != invoke_id || reply_service != service {
        return Err(GatewayError::InvalidResponse(
            "BACnet response does not match request".to_owned(),
        ));
    }
    Ok(&apdu[service_index + 1..])
}

fn decode_apdu_error(apdu: &[u8], invoke_id: u8) -> GatewayError {
    let pdu_type = apdu.first().map_or(0xff, |byte| byte >> 4);
    let response_invoke = apdu.get(1).copied();
    GatewayError::Protocol(format!(
        "BACnet APDU type {pdu_type:#x} for invoke {response_invoke:?}, expected acknowledgement for {invoke_id}"
    ))
}

fn decode_application_value(input: &[u8]) -> Result<Value> {
    let header = *input
        .first()
        .ok_or_else(|| GatewayError::InvalidResponse("missing BACnet value tag".to_owned()))?;
    if header & 0x08 != 0 {
        return Err(GatewayError::InvalidResponse(
            "BACnet property value is not an application tag".to_owned(),
        ));
    }
    let tag = header >> 4;
    let lvt = usize::from(header & 0x07);
    if tag == 1 {
        return Ok(Value::Bool(lvt != 0));
    }
    if lvt == 5 {
        return Err(GatewayError::Unsupported(
            "extended-length BACnet application values are unsupported".to_owned(),
        ));
    }
    let data = input.get(1..1 + lvt).ok_or_else(|| {
        GatewayError::InvalidResponse("truncated BACnet application value".to_owned())
    })?;
    match (tag, data) {
        (2 | 9, _) => decode_unsigned(data).map(Value::Integer),
        (3, _) => decode_signed(data).map(Value::Integer),
        (4, &[a, b, c, d]) => Ok(Value::Float(f64::from(f32::from_be_bytes([a, b, c, d])))),
        (5, &[a, b, c, d, e, f, g, h]) => {
            Ok(Value::Float(f64::from_be_bytes([a, b, c, d, e, f, g, h])))
        },
        _ => Err(GatewayError::Unsupported(format!(
            "BACnet application tag {tag} with length {} is not numeric",
            data.len()
        ))),
    }
}

fn decode_unsigned(data: &[u8]) -> Result<i64> {
    if data.is_empty() || data.len() > 8 {
        return Err(GatewayError::InvalidResponse(
            "invalid BACnet unsigned length".to_owned(),
        ));
    }
    let value = data
        .iter()
        .fold(0_u64, |value, byte| (value << 8) | u64::from(*byte));
    i64::try_from(value)
        .map_err(|_| GatewayError::DataConversion("BACnet unsigned exceeds i64".to_owned()))
}

fn decode_signed(data: &[u8]) -> Result<i64> {
    if data.is_empty() || data.len() > 8 {
        return Err(GatewayError::InvalidResponse(
            "invalid BACnet signed length".to_owned(),
        ));
    }
    let mut bytes = if data[0] & 0x80 == 0 {
        [0_u8; 8]
    } else {
        [0xff; 8]
    };
    bytes[8 - data.len()..].copy_from_slice(data);
    Ok(i64::from_be_bytes(bytes))
}

fn transform_value(value: Value, point: &BacnetPointConfig) -> Result<Value> {
    match point.point_type {
        PointType::Signal => {
            let value = value.as_bool().ok_or_else(|| {
                GatewayError::DataConversion("BACnet signal is not boolean".to_owned())
            })?;
            Ok(Value::Bool(if point.reverse { !value } else { value }))
        },
        _ => {
            let value = value.as_f64().ok_or_else(|| {
                GatewayError::DataConversion("BACnet value is not numeric".to_owned())
            })?;
            let transformed = TransformConfig::linear(point.scale, point.offset).apply(value);
            if !transformed.is_finite() {
                return Err(GatewayError::DataConversion(
                    "BACnet transformed value is not finite".to_owned(),
                ));
            }
            Ok(Value::Float(transformed))
        },
    }
}

#[cfg(test)]
mod tests;
