//! JT/T 808 authenticated vehicle terminal server adapter.
//!
//! Supports the 2013-style six-byte terminal identity and the 2019 versioned
//! ten-byte identity header. Each connection must register or authenticate
//! with a configured terminal token before location reports are accepted.

use std::collections::HashMap;
use std::sync::Arc;

use aether_core::PointType;
use async_trait::async_trait;
use bytes::{Buf, BytesMut};
use serde::Deserialize;
use tokio::net::TcpStream;

use crate::protocols::core::data::DataBatch;
use crate::protocols::core::diagnostics::AtomicDiagnostics;
use crate::protocols::core::error::{GatewayError, Result};
use crate::protocols::core::metadata::{
    DriverMetadata, HasMetadata, ParameterMetadata, ParameterType,
};
use crate::protocols::core::point::PointConfig;
use crate::protocols::core::traits::{ConnectionState, DataEventReceiver, Diagnostics, PollResult};
use crate::protocols::runtime::ChannelRuntime;

use super::tcp_terminal_server::{self, ServerContext, TerminalServer};

const DELIMITER: u8 = 0x7e;
const ESCAPE: u8 = 0x7d;
const MSG_TERMINAL_GENERAL_RESPONSE: u16 = 0x0001;
const MSG_HEARTBEAT: u16 = 0x0002;
const MSG_REGISTER: u16 = 0x0100;
const MSG_AUTHENTICATE: u16 = 0x0102;
const MSG_LOCATION: u16 = 0x0200;
const MSG_PLATFORM_GENERAL_RESPONSE: u16 = 0x8001;
const MSG_REGISTER_RESPONSE: u16 = 0x8100;
const RESULT_SUCCESS: u8 = 0;
const RESULT_FAILURE: u8 = 1;
const DEFAULT_BIND: &str = "127.0.0.1:6808";
const MAX_FRAME_BYTES: usize = 8_192;

fn default_bind() -> String {
    DEFAULT_BIND.to_owned()
}

/// JT/T 808 server parameters. Map keys are 12- or 20-digit terminal IDs.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Jt808ParamsConfig {
    #[serde(default = "default_bind")]
    pub(crate) bind: String,
    pub(crate) auth_tokens: HashMap<String, String>,
}

impl Jt808ParamsConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        self.bind.parse::<std::net::SocketAddr>().map_err(|error| {
            GatewayError::Config(format!("invalid JT/T 808 bind address: {error}"))
        })?;
        // A channel carries one device connection, and a point on this channel
        // names a location field with no terminal beside it. Two configured
        // terminals would therefore write the same points, and the later report
        // would silently overwrite the earlier one with another vehicle's
        // readings. The field stays a map so per-point terminal selection can
        // relax this later without breaking configurations written today.
        if self.auth_tokens.len() != 1 {
            return Err(GatewayError::Config(format!(
                "JT/T 808 auth_tokens must name exactly one terminal, found {}; \
                 points on a channel carry no terminal selector, so give each \
                 terminal its own channel",
                self.auth_tokens.len()
            )));
        }
        for (terminal, token) in &self.auth_tokens {
            if !matches!(terminal.len(), 12 | 20)
                || !terminal.bytes().all(|byte| byte.is_ascii_digit())
            {
                return Err(GatewayError::Config(format!(
                    "JT/T 808 terminal '{terminal}' must contain 12 or 20 decimal digits"
                )));
            }
            if token.is_empty() || token.len() > 128 || !token.is_ascii() {
                return Err(GatewayError::Config(format!(
                    "JT/T 808 terminal '{terminal}' token must contain 1..=128 ASCII bytes"
                )));
            }
        }
        Ok(())
    }
}

/// Supported location-report field selectors.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Jt808Field {
    AlarmFlags,
    StatusFlags,
    Latitude,
    Longitude,
    AltitudeM,
    SpeedKmh,
    DirectionDeg,
    AccOn,
    Positioned,
    LatitudeSouth,
    LongitudeWest,
    OutOfService,
    OilCut,
    CircuitCut,
    DoorLocked,
    MileageKm,
    FuelLiters,
    RecorderSpeedKmh,
    AlarmEventId,
    TemperatureC,
    SignalStatus,
    IoStatus,
    AnalogAd0,
    AnalogAd1,
    WirelessSignal,
    GnssSatellites,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub(crate) struct Jt808PointMapping {
    pub(crate) field: Jt808Field,
}

pub(crate) fn parse_point_mapping(
    mapping: &serde_json::Value,
    point_type: PointType,
) -> Result<Jt808PointMapping> {
    if !matches!(point_type, PointType::Telemetry | PointType::Signal) {
        return Err(GatewayError::Config(
            "JT/T 808 location reports only map telemetry and signal points".to_owned(),
        ));
    }
    Jt808PointMapping::deserialize(mapping)
        .map_err(|error| GatewayError::Config(format!("invalid JT/T 808 mapping: {error}")))
}

type Jt808PointConfig = PointConfig<Jt808PointMapping>;

#[derive(Debug, Clone)]
struct Jt808Header {
    message_id: u16,
    terminal_id: String,
    sequence: u16,
    version: Option<u8>,
    encrypted: u8,
    subpackaged: bool,
}

#[derive(Debug)]
struct Jt808Message {
    header: Jt808Header,
    body: Vec<u8>,
}

/// Event-driven authenticated JT/T 808 server.
pub struct Jt808Channel {
    channel_id: u32,
    params: Arc<Jt808ParamsConfig>,
    points: Arc<Vec<Jt808PointConfig>>,
    server: TerminalServer,
}

impl Jt808Channel {
    pub(crate) fn new(
        params: Jt808ParamsConfig,
        channel_id: u32,
        points: Vec<Jt808PointConfig>,
    ) -> Result<Self> {
        params.validate()?;
        Ok(Self {
            channel_id,
            params: Arc::new(params),
            points: Arc::new(points),
            server: TerminalServer::new(),
        })
    }
}

impl HasMetadata for Jt808Channel {
    fn metadata() -> DriverMetadata {
        DriverMetadata {
            name: "jt808",
            display_name: "JT/T 808",
            description: "Authenticated JT/T 808 vehicle positioning terminal TCP server",
            is_recommended: true,
            example_config: serde_json::json!({
                "bind": DEFAULT_BIND,
                "auth_tokens": {"013800138000": "replace-with-device-token"}
            }),
            parameters: vec![
                ParameterMetadata::optional(
                    "bind",
                    "Listen address",
                    "TCP listen socket; defaults to loopback",
                    ParameterType::String,
                    serde_json::json!(DEFAULT_BIND),
                )
                .with_min_length(1),
                ParameterMetadata::required(
                    "auth_tokens",
                    "Terminal token",
                    "The one terminal ID this channel accepts, mapped to its \
                     pre-provisioned token; give each terminal its own channel",
                    ParameterType::Object,
                ),
            ],
        }
    }
}

#[async_trait]
impl ChannelRuntime for Jt808Channel {
    fn is_event_driven(&self) -> bool {
        true
    }

    async fn connect(&mut self) -> Result<()> {
        self.server.connect(&self.params.bind).await
    }

    async fn disconnect(&mut self) -> Result<()> {
        self.server.disconnect().await;
        Ok(())
    }

    async fn poll_once(&mut self) -> PollResult {
        PollResult::success(DataBatch::new())
    }

    fn take_event_receiver(&mut self) -> Option<DataEventReceiver> {
        self.server.take_event_receiver()
    }

    async fn start_events(&mut self) -> Result<()> {
        let params = Arc::clone(&self.params);
        let points = Arc::clone(&self.points);
        self.server.start_events(move |stream, context| {
            handle_connection(stream, Arc::clone(&params), Arc::clone(&points), context)
        })
    }

    async fn stop_events(&mut self) -> Result<()> {
        self.server.stop_events().await;
        Ok(())
    }

    async fn diagnostics(&self) -> Result<Diagnostics> {
        Ok(self.server.diagnostics(
            "jt808",
            serde_json::json!({
                "channel_id":self.channel_id,
                "bind":self.params.bind,
                "terminal_count": self.params.auth_tokens.len(),
                "point_count":self.points.len()
            }),
        ))
    }

    fn connection_state(&self) -> ConnectionState {
        self.server.connection_state()
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    params: Arc<Jt808ParamsConfig>,
    points: Arc<Vec<Jt808PointConfig>>,
    context: Arc<ServerContext>,
) -> Result<()> {
    let mut buffer = BytesMut::with_capacity(4_096);
    let mut authenticated_terminal: Option<String> = None;
    let mut platform_sequence = 0_u16;
    while context
        .read(
            &mut stream,
            &mut buffer,
            authenticated_terminal.is_some(),
            "JT/T 808 terminal held a connection without authenticating",
        )
        .await?
    {
        while let Some(message) = decode_next_message(&mut buffer)? {
            if message.header.encrypted != 0 {
                return Err(GatewayError::Unsupported(format!(
                    "JT/T 808 encryption mode {} is not configured",
                    message.header.encrypted
                )));
            }
            if message.header.subpackaged {
                return Err(GatewayError::Unsupported(
                    "JT/T 808 subpackage reassembly is not configured".to_owned(),
                ));
            }
            let Some(token) = params.auth_tokens.get(&message.header.terminal_id) else {
                return Err(GatewayError::Protocol(format!(
                    "JT/T 808 terminal {} is not configured",
                    message.header.terminal_id
                )));
            };
            platform_sequence = platform_sequence.wrapping_add(1);
            let response = match message.header.message_id {
                // Registration acknowledges the terminal but never returns the
                // token. A terminal id is BCD-decoded straight off the wire and
                // is a printed, often sequential SIM-style number, so echoing
                // the configured secret here would hand it to any peer that
                // names a configured id, and the authentication gate below
                // would then admit that peer. Provision the token out of band.
                MSG_REGISTER => {
                    encode_register_response(&message.header, platform_sequence, RESULT_SUCCESS)?
                },
                MSG_AUTHENTICATE => {
                    if !tokens_match(&message.body, token.as_bytes()) {
                        // Answer once, then close. An unconfigured terminal id
                        // is already dropped on sight, so leaving the socket
                        // open after a bad token would make a known id the one
                        // thing on this server that answers guesses forever.
                        let response = encode_general_response(
                            &message.header,
                            platform_sequence,
                            RESULT_FAILURE,
                        )?;
                        context.reply(&mut stream, &response).await?;
                        return Err(GatewayError::Protocol(format!(
                            "JT/T 808 terminal {} supplied an incorrect token",
                            message.header.terminal_id
                        )));
                    }
                    authenticated_terminal = Some(message.header.terminal_id.clone());
                    encode_general_response(&message.header, platform_sequence, RESULT_SUCCESS)?
                },
                MSG_HEARTBEAT | MSG_LOCATION => {
                    if authenticated_terminal.as_deref()
                        != Some(message.header.terminal_id.as_str())
                    {
                        return Err(GatewayError::Protocol(
                            "JT/T 808 terminal sent data before authentication".to_owned(),
                        ));
                    }
                    if message.header.message_id == MSG_LOCATION {
                        let values = decode_location(&message.body)?;
                        context.publish(project_points(&points, &values, &context.diagnostics));
                    }
                    encode_general_response(&message.header, platform_sequence, RESULT_SUCCESS)?
                },
                MSG_TERMINAL_GENERAL_RESPONSE => continue,
                _ => encode_general_response(&message.header, platform_sequence, RESULT_FAILURE)?,
            };
            context.reply(&mut stream, &response).await?;
        }
    }
    Ok(())
}

fn decode_next_message(buffer: &mut BytesMut) -> Result<Option<Jt808Message>> {
    let Some(start) = buffer.iter().position(|byte| *byte == DELIMITER) else {
        buffer.clear();
        return Ok(None);
    };
    if start > 0 {
        buffer.advance(start);
    }
    let Some(relative_end) = buffer[1..].iter().position(|byte| *byte == DELIMITER) else {
        if buffer.len() > MAX_FRAME_BYTES {
            return Err(GatewayError::InvalidResponse(
                "JT/T 808 frame exceeds configured maximum".to_owned(),
            ));
        }
        return Ok(None);
    };
    let end = relative_end + 1;
    let escaped = buffer[1..end].to_vec();
    buffer.advance(end + 1);
    let decoded = unescape(&escaped)?;
    decode_message(&decoded).map(Some)
}

fn decode_message(bytes: &[u8]) -> Result<Jt808Message> {
    if bytes.len() < 13 {
        return Err(GatewayError::InvalidResponse(
            "JT/T 808 message is too short".to_owned(),
        ));
    }
    let checksum_index = bytes.len() - 1;
    let checksum = bytes[..checksum_index]
        .iter()
        .fold(0_u8, |checksum, byte| checksum ^ *byte);
    if checksum != bytes[checksum_index] {
        return Err(GatewayError::InvalidResponse(
            "JT/T 808 checksum mismatch".to_owned(),
        ));
    }
    let message_id = u16::from_be_bytes([bytes[0], bytes[1]]);
    let properties = u16::from_be_bytes([bytes[2], bytes[3]]);
    let body_length = usize::from(properties & 0x03ff);
    let encrypted = ((properties >> 10) & 0x07) as u8;
    let subpackaged = properties & 0x2000 != 0;
    let versioned = properties & 0x4000 != 0;
    let (version, terminal_start, terminal_length) = if versioned {
        (Some(bytes[4]), 5, 10)
    } else {
        (None, 4, 6)
    };
    let sequence_start = terminal_start + terminal_length;
    let base_header_length = sequence_start + 2;
    let header_length = base_header_length + if subpackaged { 4 } else { 0 };
    if bytes.len() != header_length + body_length + 1 {
        return Err(GatewayError::InvalidResponse(
            "JT/T 808 body length mismatch".to_owned(),
        ));
    }
    let terminal_id = decode_bcd(&bytes[terminal_start..sequence_start])?;
    let sequence = u16::from_be_bytes([bytes[sequence_start], bytes[sequence_start + 1]]);
    Ok(Jt808Message {
        header: Jt808Header {
            message_id,
            terminal_id,
            sequence,
            version,
            encrypted,
            subpackaged,
        },
        body: bytes[header_length..checksum_index].to_vec(),
    })
}

fn unescape(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut output = Vec::with_capacity(bytes.len());
    let mut cursor = 0;
    while cursor < bytes.len() {
        if bytes[cursor] != ESCAPE {
            output.push(bytes[cursor]);
            cursor += 1;
            continue;
        }
        let escaped = *bytes
            .get(cursor + 1)
            .ok_or_else(|| GatewayError::InvalidResponse("truncated JT/T 808 escape".to_owned()))?;
        output.push(match escaped {
            0x01 => ESCAPE,
            0x02 => DELIMITER,
            _ => {
                return Err(GatewayError::InvalidResponse(
                    "invalid JT/T 808 escape sequence".to_owned(),
                ));
            },
        });
        cursor += 2;
    }
    Ok(output)
}

fn escape_and_frame(bytes: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(bytes.len() + 2);
    output.push(DELIMITER);
    for byte in bytes {
        match *byte {
            DELIMITER => output.extend_from_slice(&[ESCAPE, 0x02]),
            ESCAPE => output.extend_from_slice(&[ESCAPE, 0x01]),
            value => output.push(value),
        }
    }
    output.push(DELIMITER);
    output
}

fn encode_message(
    message_id: u16,
    terminal: &Jt808Header,
    sequence: u16,
    body: &[u8],
) -> Result<Vec<u8>> {
    let body_length = u16::try_from(body.len())
        .map_err(|_| GatewayError::InvalidData("JT/T 808 body exceeds u16 length".to_owned()))?;
    if body_length > 0x03ff {
        return Err(GatewayError::InvalidData(
            "JT/T 808 body exceeds non-subpackaged limit".to_owned(),
        ));
    }
    let mut message = Vec::new();
    message.extend_from_slice(&message_id.to_be_bytes());
    let properties = body_length
        | if terminal.version.is_some() {
            0x4000
        } else {
            0
        };
    message.extend_from_slice(&properties.to_be_bytes());
    if let Some(version) = terminal.version {
        message.push(version);
    }
    message.extend_from_slice(&encode_bcd(&terminal.terminal_id)?);
    message.extend_from_slice(&sequence.to_be_bytes());
    message.extend_from_slice(body);
    let checksum = message.iter().fold(0_u8, |checksum, byte| checksum ^ *byte);
    message.push(checksum);
    Ok(escape_and_frame(&message))
}

fn encode_general_response(
    terminal: &Jt808Header,
    platform_sequence: u16,
    result: u8,
) -> Result<Vec<u8>> {
    let mut body = Vec::with_capacity(5);
    body.extend_from_slice(&terminal.sequence.to_be_bytes());
    body.extend_from_slice(&terminal.message_id.to_be_bytes());
    body.push(result);
    encode_message(
        MSG_PLATFORM_GENERAL_RESPONSE,
        terminal,
        platform_sequence,
        &body,
    )
}

/// Encodes a registration response that carries no credential.
///
/// The parameter that used to append the configured token is gone on purpose:
/// keeping it would leave a callable path that discloses an edge-local secret
/// to an unauthenticated peer.
fn encode_register_response(
    terminal: &Jt808Header,
    platform_sequence: u16,
    result: u8,
) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    body.extend_from_slice(&terminal.sequence.to_be_bytes());
    body.push(result);
    encode_message(MSG_REGISTER_RESPONSE, terminal, platform_sequence, &body)
}

fn decode_bcd(bytes: &[u8]) -> Result<String> {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let high = byte >> 4;
        let low = byte & 0x0f;
        if high > 9 || low > 9 {
            return Err(GatewayError::InvalidResponse(
                "JT/T 808 terminal ID contains invalid BCD".to_owned(),
            ));
        }
        output.push(char::from(b'0' + high));
        output.push(char::from(b'0' + low));
    }
    Ok(output)
}

fn encode_bcd(value: &str) -> Result<Vec<u8>> {
    if !value.len().is_multiple_of(2) || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(GatewayError::InvalidData(
            "JT/T 808 terminal ID must contain an even number of digits".to_owned(),
        ));
    }
    Ok(value
        .as_bytes()
        .chunks_exact(2)
        .map(|digits| ((digits[0] - b'0') << 4) | (digits[1] - b'0'))
        .collect())
}

fn decode_location(body: &[u8]) -> Result<HashMap<Jt808Field, f64>> {
    if body.len() < 28 {
        return Err(GatewayError::InvalidResponse(
            "JT/T 808 location report is too short".to_owned(),
        ));
    }
    let alarm = be_u32(&body[0..4]);
    let status = be_u32(&body[4..8]);
    let mut values = HashMap::new();
    values.insert(Jt808Field::AlarmFlags, f64::from(alarm));
    values.insert(Jt808Field::StatusFlags, f64::from(status));
    values.insert(
        Jt808Field::Latitude,
        f64::from(be_u32(&body[8..12])) / 1_000_000.0,
    );
    values.insert(
        Jt808Field::Longitude,
        f64::from(be_u32(&body[12..16])) / 1_000_000.0,
    );
    values.insert(Jt808Field::AltitudeM, f64::from(be_u16(&body[16..18])));
    values.insert(
        Jt808Field::SpeedKmh,
        f64::from(be_u16(&body[18..20])) / 10.0,
    );
    values.insert(Jt808Field::DirectionDeg, f64::from(be_u16(&body[20..22])));
    insert_status(&mut values, Jt808Field::AccOn, status, 0);
    insert_status(&mut values, Jt808Field::Positioned, status, 1);
    insert_status(&mut values, Jt808Field::LatitudeSouth, status, 2);
    insert_status(&mut values, Jt808Field::LongitudeWest, status, 3);
    insert_status(&mut values, Jt808Field::OutOfService, status, 4);
    insert_status(&mut values, Jt808Field::OilCut, status, 10);
    insert_status(&mut values, Jt808Field::CircuitCut, status, 11);
    insert_status(&mut values, Jt808Field::DoorLocked, status, 12);

    let mut cursor = 28;
    while cursor < body.len() {
        if cursor + 2 > body.len() {
            return Err(GatewayError::InvalidResponse(
                "truncated JT/T 808 location extension".to_owned(),
            ));
        }
        let id = body[cursor];
        let length = usize::from(body[cursor + 1]);
        cursor += 2;
        let data = body.get(cursor..cursor + length).ok_or_else(|| {
            GatewayError::InvalidResponse("truncated JT/T 808 extension data".to_owned())
        })?;
        decode_extension(id, data, &mut values)?;
        cursor += length;
    }
    Ok(values)
}

fn decode_extension(id: u8, data: &[u8], values: &mut HashMap<Jt808Field, f64>) -> Result<()> {
    match (id, data.len()) {
        (0x01, 4) => {
            values.insert(Jt808Field::MileageKm, f64::from(be_u32(data)) / 10.0);
        },
        (0x02, 2) => {
            values.insert(Jt808Field::FuelLiters, f64::from(be_u16(data)) / 10.0);
        },
        (0x03, 2) => {
            values.insert(Jt808Field::RecorderSpeedKmh, f64::from(be_u16(data)) / 10.0);
        },
        (0x04, 2) => {
            values.insert(Jt808Field::AlarmEventId, f64::from(be_u16(data)));
        },
        (0x06, 2) => {
            values.insert(
                Jt808Field::TemperatureC,
                f64::from(i16::from_be_bytes([data[0], data[1]])) / 10.0,
            );
        },
        (0x25, 4) => {
            values.insert(Jt808Field::SignalStatus, f64::from(be_u32(data)));
        },
        (0x2a, 2) => {
            values.insert(Jt808Field::IoStatus, f64::from(be_u16(data)));
        },
        (0x2b, 4) => {
            values.insert(Jt808Field::AnalogAd0, f64::from(be_u16(&data[..2])) / 100.0);
            values.insert(Jt808Field::AnalogAd1, f64::from(be_u16(&data[2..])) / 100.0);
        },
        (0x30, 1) => {
            values.insert(Jt808Field::WirelessSignal, f64::from(data[0]));
        },
        (0x31, 1) => {
            values.insert(Jt808Field::GnssSatellites, f64::from(data[0]));
        },
        _ => {},
    }
    Ok(())
}

fn insert_status(values: &mut HashMap<Jt808Field, f64>, field: Jt808Field, status: u32, bit: u8) {
    values.insert(field, f64::from((status >> bit) & 1));
}

/// Projects a decoded location report, skipping points that cannot be
/// represented rather than failing the whole report.
///
/// One misconfigured scale used to abort the batch, which dropped the vehicle's
/// TCP connection; the terminal reconnected, reported again, and lost the
/// connection again, so a single bad point silently cost every other point on
/// that vehicle.
fn project_points(
    points: &[Jt808PointConfig],
    values: &HashMap<Jt808Field, f64>,
    diagnostics: &AtomicDiagnostics,
) -> DataBatch {
    tcp_terminal_server::project_points("JT/T 808", points, diagnostics, |address| {
        values.get(&address.field).copied()
    })
}

/// Compares a supplied token against the configured one in constant time.
///
/// A short-circuiting comparison lets a peer recover the token one byte at a
/// time by timing how quickly each guess is rejected.
fn tokens_match(supplied: &[u8], expected: &[u8]) -> bool {
    let mut difference = u8::from(supplied.len() != expected.len());
    for (index, byte) in expected.iter().enumerate() {
        difference |= byte ^ supplied.get(index).copied().unwrap_or(0);
    }
    difference == 0
}

fn be_u16(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]])
}

fn be_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

#[cfg(test)]
mod tests;
