//! GB/T 32960 vehicle telemetry server adapter.
//!
//! The adapter accepts terminal-originated TCP reports, validates frame BCC,
//! VIN allow-list membership and the unencrypted payload mode, acknowledges
//! valid reports, and projects common whole-vehicle, position, alarm and drive
//! motor fields into the shared protocol data model.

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

const FRAME_MARKER: [u8; 2] = [0x23, 0x23];
const COMMAND_REALTIME: u8 = 0x02;
const COMMAND_REISSUE: u8 = 0x03;
const RESPONSE_SUCCESS: u8 = 0x01;
const ENCRYPTION_NONE: u8 = 0x01;
const HEADER_LENGTH: usize = 24;
const MAX_FRAME_BYTES: usize = 65_536;
const DEFAULT_BIND: &str = "127.0.0.1:32960";

fn default_bind() -> String {
    DEFAULT_BIND.to_owned()
}

/// GB/T 32960 server parameters.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Gb32960ParamsConfig {
    #[serde(default = "default_bind")]
    pub(crate) bind: String,
    pub(crate) allowed_vins: Vec<String>,
}

impl Gb32960ParamsConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        self.bind.parse::<std::net::SocketAddr>().map_err(|error| {
            GatewayError::Config(format!("invalid GB/T 32960 bind address: {error}"))
        })?;
        // A channel carries one device connection, and a point on this channel
        // names a report field with no VIN beside it. Two allow-listed vehicles
        // would therefore write the same points, and the later report would
        // silently overwrite the earlier one with another vehicle's readings.
        // The field stays a list so per-point vehicle selection can relax this
        // later without breaking configurations written today.
        if self.allowed_vins.len() != 1 {
            return Err(GatewayError::Config(format!(
                "GB/T 32960 allowed_vins must name exactly one VIN, found {}; \
                 points on a channel carry no VIN selector, so give each \
                 vehicle its own channel",
                self.allowed_vins.len()
            )));
        }
        for vin in &self.allowed_vins {
            if vin.len() != 17 || !vin.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
                return Err(GatewayError::Config(format!(
                    "GB/T 32960 VIN '{vin}' must contain 17 ASCII letters or digits"
                )));
            }
        }
        Ok(())
    }
}

/// Supported field selectors for GB/T 32960 reports.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Gb32960Field {
    VehicleStatus,
    ChargingStatus,
    OperationMode,
    SpeedKmh,
    MileageKm,
    TotalVoltageV,
    TotalCurrentA,
    SocPercent,
    DcDcStatus,
    Gear,
    InsulationResistanceKohm,
    AcceleratorPercent,
    BrakeStatus,
    Positioned,
    LongitudeWest,
    LatitudeSouth,
    Longitude,
    Latitude,
    AlarmLevel,
    DriveMotorStatus,
    ControllerTemperatureC,
    DriveMotorSpeedRpm,
    DriveMotorTorqueNm,
    DriveMotorTemperatureC,
    ControllerInputVoltageV,
    ControllerDcCurrentA,
}

/// Point mapping into a decoded GB/T 32960 report.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub(crate) struct Gb32960PointMapping {
    pub(crate) field: Gb32960Field,
    #[serde(default)]
    pub(crate) motor_index: Option<u8>,
}

impl Gb32960PointMapping {
    fn validate(self, point_type: PointType) -> Result<Self> {
        if !matches!(point_type, PointType::Telemetry | PointType::Signal) {
            return Err(GatewayError::Config(
                "GB/T 32960 reports only map telemetry and signal points".to_owned(),
            ));
        }
        let motor_field = matches!(
            self.field,
            Gb32960Field::DriveMotorStatus
                | Gb32960Field::ControllerTemperatureC
                | Gb32960Field::DriveMotorSpeedRpm
                | Gb32960Field::DriveMotorTorqueNm
                | Gb32960Field::DriveMotorTemperatureC
                | Gb32960Field::ControllerInputVoltageV
                | Gb32960Field::ControllerDcCurrentA
        );
        if motor_field != self.motor_index.is_some() {
            return Err(GatewayError::Config(
                "GB/T 32960 motor_index is required only for drive-motor fields".to_owned(),
            ));
        }
        Ok(self)
    }
}

pub(crate) fn parse_point_mapping(
    mapping: &serde_json::Value,
    point_type: PointType,
) -> Result<Gb32960PointMapping> {
    Gb32960PointMapping::deserialize(mapping)
        .map_err(|error| GatewayError::Config(format!("invalid GB/T 32960 mapping: {error}")))?
        .validate(point_type)
}

type Gb32960PointConfig = PointConfig<Gb32960PointMapping>;

#[derive(Debug)]
struct Gb32960Frame {
    command: u8,
    response: u8,
    vin: String,
    encryption: u8,
    data: Vec<u8>,
}

/// Event-driven GB/T 32960 terminal server.
pub struct Gb32960Channel {
    channel_id: u32,
    params: Arc<Gb32960ParamsConfig>,
    points: Arc<Vec<Gb32960PointConfig>>,
    server: TerminalServer,
}

impl Gb32960Channel {
    pub(crate) fn new(
        params: Gb32960ParamsConfig,
        channel_id: u32,
        points: Vec<Gb32960PointConfig>,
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

impl HasMetadata for Gb32960Channel {
    fn metadata() -> DriverMetadata {
        DriverMetadata {
            name: "gb32960",
            display_name: "GB/T 32960",
            description: "Allow-listed GB/T 32960 vehicle telemetry TCP server",
            is_recommended: true,
            example_config: serde_json::json!({
                "bind": DEFAULT_BIND,
                "allowed_vins": ["LTEST000000000001"]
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
                    "allowed_vins",
                    "Allowed VIN",
                    "The one 17-character VIN this channel accepts; give each \
                     vehicle its own channel",
                    ParameterType::Array,
                ),
            ],
        }
    }
}

#[async_trait]
impl ChannelRuntime for Gb32960Channel {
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
            "gb32960",
            serde_json::json!({
                "channel_id":self.channel_id,
                "bind":self.params.bind,
                "allowed_vin_count": self.params.allowed_vins.len(),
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
    params: Arc<Gb32960ParamsConfig>,
    points: Arc<Vec<Gb32960PointConfig>>,
    context: Arc<ServerContext>,
) -> Result<()> {
    let mut buffer = BytesMut::with_capacity(4_096);
    let mut allow_listed = false;
    while context
        .read(
            &mut stream,
            &mut buffer,
            allow_listed,
            "GB/T 32960 terminal held a connection without reporting a VIN",
        )
        .await?
    {
        while let Some(frame) = decode_next_frame(&mut buffer)? {
            if !params.allowed_vins.iter().any(|vin| vin == &frame.vin) {
                return Err(GatewayError::Protocol(format!(
                    "GB/T 32960 terminal VIN {} is not allowed",
                    frame.vin
                )));
            }
            allow_listed = true;
            if frame.encryption != ENCRYPTION_NONE {
                return Err(GatewayError::Unsupported(format!(
                    "GB/T 32960 encryption mode {} is not configured",
                    frame.encryption
                )));
            }
            if matches!(frame.command, COMMAND_REALTIME | COMMAND_REISSUE) && frame.response == 0xfe
            {
                let values = decode_report(&frame.data)?;
                context.publish(project_points(&points, &values, &context.diagnostics));
            }
            let acknowledgement = encode_ack(&frame)?;
            context.reply(&mut stream, &acknowledgement).await?;
        }
    }
    Ok(())
}

fn decode_next_frame(buffer: &mut BytesMut) -> Result<Option<Gb32960Frame>> {
    let Some(marker) = buffer.windows(2).position(|window| window == FRAME_MARKER) else {
        if buffer.len() > 1 {
            buffer.advance(buffer.len() - 1);
        }
        return Ok(None);
    };
    if marker > 0 {
        buffer.advance(marker);
    }
    if buffer.len() < HEADER_LENGTH {
        return Ok(None);
    }
    let data_length = usize::from(u16::from_be_bytes([buffer[22], buffer[23]]));
    let frame_length = HEADER_LENGTH
        .checked_add(data_length)
        .and_then(|length| length.checked_add(1))
        .ok_or_else(|| GatewayError::InvalidResponse("GB/T 32960 length overflow".to_owned()))?;
    if frame_length > MAX_FRAME_BYTES {
        return Err(GatewayError::InvalidResponse(
            "GB/T 32960 frame exceeds configured maximum".to_owned(),
        ));
    }
    if buffer.len() < frame_length {
        return Ok(None);
    }
    let bytes = buffer.split_to(frame_length).freeze();
    let bcc = bytes[2..frame_length - 1]
        .iter()
        .fold(0_u8, |bcc, byte| bcc ^ *byte);
    if bcc != bytes[frame_length - 1] {
        return Err(GatewayError::InvalidResponse(
            "GB/T 32960 BCC mismatch".to_owned(),
        ));
    }
    let vin = std::str::from_utf8(&bytes[4..21])
        .map_err(|_| GatewayError::InvalidResponse("GB/T 32960 VIN is not ASCII".to_owned()))?
        .to_owned();
    Ok(Some(Gb32960Frame {
        command: bytes[2],
        response: bytes[3],
        vin,
        encryption: bytes[21],
        data: bytes[24..frame_length - 1].to_vec(),
    }))
}

fn encode_ack(frame: &Gb32960Frame) -> Result<Vec<u8>> {
    let data = frame.data.get(..6).unwrap_or(&[]);
    encode_frame(
        frame.command,
        RESPONSE_SUCCESS,
        &frame.vin,
        frame.encryption,
        data,
    )
}

fn encode_frame(
    command: u8,
    response: u8,
    vin: &str,
    encryption: u8,
    data: &[u8],
) -> Result<Vec<u8>> {
    if vin.len() != 17 {
        return Err(GatewayError::InvalidData(
            "GB/T 32960 VIN must contain 17 bytes".to_owned(),
        ));
    }
    let length = u16::try_from(data.len()).map_err(|_| {
        GatewayError::InvalidData("GB/T 32960 data unit exceeds u16 length".to_owned())
    })?;
    let mut frame = Vec::with_capacity(HEADER_LENGTH + data.len() + 1);
    frame.extend_from_slice(&FRAME_MARKER);
    frame.push(command);
    frame.push(response);
    frame.extend_from_slice(vin.as_bytes());
    frame.push(encryption);
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(data);
    let bcc = frame[2..].iter().fold(0_u8, |bcc, byte| bcc ^ *byte);
    frame.push(bcc);
    Ok(frame)
}

type FieldKey = (Gb32960Field, Option<u8>);

fn decode_report(data: &[u8]) -> Result<HashMap<FieldKey, f64>> {
    if data.len() < 6 {
        return Err(GatewayError::InvalidResponse(
            "GB/T 32960 report is missing collection time".to_owned(),
        ));
    }
    let mut cursor = 6;
    let mut values = HashMap::new();
    while cursor < data.len() {
        let info_type = data[cursor];
        cursor += 1;
        match info_type {
            0x01 => cursor += decode_vehicle(&data[cursor..], &mut values)?,
            0x02 => cursor += decode_motors(&data[cursor..], &mut values)?,
            0x03 => cursor += fuel_cell_block_length(&data[cursor..])?,
            0x04 => cursor += fixed_block_length(&data[cursor..], 5, "engine")?,
            0x05 => cursor += decode_position(&data[cursor..], &mut values)?,
            0x06 => cursor += fixed_block_length(&data[cursor..], 14, "extreme-value")?,
            0x07 => cursor += decode_alarm(&data[cursor..], &mut values)?,
            0x08 => cursor += storage_voltage_block_length(&data[cursor..])?,
            0x09 => cursor += storage_temperature_block_length(&data[cursor..])?,
            _ => {
                return Err(GatewayError::Unsupported(format!(
                    "GB/T 32960 information type {info_type:#04x} is not supported in mixed reports"
                )));
            },
        }
    }
    Ok(values)
}

fn fixed_block_length(data: &[u8], length: usize, name: &str) -> Result<usize> {
    data.get(..length).ok_or_else(|| {
        GatewayError::InvalidResponse(format!("truncated GB/T 32960 {name} block"))
    })?;
    Ok(length)
}

fn fuel_cell_block_length(data: &[u8]) -> Result<usize> {
    let probe_count = usize::from(be_u16(data.get(6..8).ok_or_else(|| {
        GatewayError::InvalidResponse("truncated GB/T 32960 fuel-cell block".to_owned())
    })?));
    let length = 15_usize
        .checked_add(probe_count.checked_mul(2).ok_or_else(|| {
            GatewayError::InvalidResponse("GB/T 32960 fuel-cell probe count overflow".to_owned())
        })?)
        .ok_or_else(|| GatewayError::InvalidResponse("fuel-cell length overflow".to_owned()))?;
    fixed_block_length(data, length, "fuel-cell")
}

fn storage_voltage_block_length(data: &[u8]) -> Result<usize> {
    let count = usize::from(*data.first().ok_or_else(|| {
        GatewayError::InvalidResponse("truncated GB/T 32960 storage-voltage block".to_owned())
    })?);
    let mut cursor = 1;
    for _ in 0..count {
        let cell_count = usize::from(*data.get(cursor + 9).ok_or_else(|| {
            GatewayError::InvalidResponse(
                "truncated GB/T 32960 storage-voltage subsystem".to_owned(),
            )
        })?);
        cursor = cursor
            .checked_add(10 + cell_count * 2)
            .ok_or_else(|| GatewayError::InvalidResponse("storage length overflow".to_owned()))?;
        if cursor > data.len() {
            return Err(GatewayError::InvalidResponse(
                "truncated GB/T 32960 storage-voltage cells".to_owned(),
            ));
        }
    }
    Ok(cursor)
}

fn storage_temperature_block_length(data: &[u8]) -> Result<usize> {
    let count = usize::from(*data.first().ok_or_else(|| {
        GatewayError::InvalidResponse("truncated GB/T 32960 storage-temperature block".to_owned())
    })?);
    let mut cursor = 1;
    for _ in 0..count {
        let probe_count = usize::from(be_u16(data.get(cursor + 1..cursor + 3).ok_or_else(
            || {
                GatewayError::InvalidResponse(
                    "truncated GB/T 32960 storage-temperature subsystem".to_owned(),
                )
            },
        )?));
        cursor = cursor
            .checked_add(3 + probe_count)
            .ok_or_else(|| GatewayError::InvalidResponse("storage length overflow".to_owned()))?;
        if cursor > data.len() {
            return Err(GatewayError::InvalidResponse(
                "truncated GB/T 32960 storage-temperature probes".to_owned(),
            ));
        }
    }
    Ok(cursor)
}

fn decode_vehicle(data: &[u8], values: &mut HashMap<FieldKey, f64>) -> Result<usize> {
    let data = data.get(..20).ok_or_else(|| {
        GatewayError::InvalidResponse("truncated GB/T 32960 vehicle block".to_owned())
    })?;
    insert(values, Gb32960Field::VehicleStatus, f64::from(data[0]));
    insert(values, Gb32960Field::ChargingStatus, f64::from(data[1]));
    insert(values, Gb32960Field::OperationMode, f64::from(data[2]));
    insert(
        values,
        Gb32960Field::SpeedKmh,
        f64::from(be_u16(&data[3..5])) / 10.0,
    );
    insert(
        values,
        Gb32960Field::MileageKm,
        f64::from(be_u32(&data[5..9])) / 10.0,
    );
    insert(
        values,
        Gb32960Field::TotalVoltageV,
        f64::from(be_u16(&data[9..11])) / 10.0,
    );
    insert(
        values,
        Gb32960Field::TotalCurrentA,
        (f64::from(be_u16(&data[11..13])) - 10_000.0) / 10.0,
    );
    insert(values, Gb32960Field::SocPercent, f64::from(data[13]));
    insert(values, Gb32960Field::DcDcStatus, f64::from(data[14]));
    insert(values, Gb32960Field::Gear, f64::from(data[15]));
    insert(
        values,
        Gb32960Field::InsulationResistanceKohm,
        f64::from(be_u16(&data[16..18])),
    );
    insert(
        values,
        Gb32960Field::AcceleratorPercent,
        f64::from(data[18]),
    );
    insert(values, Gb32960Field::BrakeStatus, f64::from(data[19]));
    Ok(20)
}

fn decode_motors(data: &[u8], values: &mut HashMap<FieldKey, f64>) -> Result<usize> {
    let count = usize::from(*data.first().ok_or_else(|| {
        GatewayError::InvalidResponse("truncated GB/T 32960 motor block".to_owned())
    })?);
    let total = 1_usize
        .checked_add(count.checked_mul(12).ok_or_else(|| {
            GatewayError::InvalidResponse("GB/T 32960 motor count overflow".to_owned())
        })?)
        .ok_or_else(|| GatewayError::InvalidResponse("motor length overflow".to_owned()))?;
    let data = data.get(..total).ok_or_else(|| {
        GatewayError::InvalidResponse("truncated GB/T 32960 motor entries".to_owned())
    })?;
    for index in 0..count {
        let motor_index = u8::try_from(index).map_err(|_| {
            GatewayError::InvalidResponse("GB/T 32960 motor index overflow".to_owned())
        })?;
        let start = 1 + index * 12;
        let motor = &data[start..start + 12];
        insert_motor(
            values,
            Gb32960Field::DriveMotorStatus,
            motor_index,
            f64::from(motor[1]),
        );
        insert_motor(
            values,
            Gb32960Field::ControllerTemperatureC,
            motor_index,
            f64::from(motor[2]) - 40.0,
        );
        insert_motor(
            values,
            Gb32960Field::DriveMotorSpeedRpm,
            motor_index,
            f64::from(be_u16(&motor[3..5])) - 20_000.0,
        );
        insert_motor(
            values,
            Gb32960Field::DriveMotorTorqueNm,
            motor_index,
            (f64::from(be_u16(&motor[5..7])) - 20_000.0) / 10.0,
        );
        insert_motor(
            values,
            Gb32960Field::DriveMotorTemperatureC,
            motor_index,
            f64::from(motor[7]) - 40.0,
        );
        insert_motor(
            values,
            Gb32960Field::ControllerInputVoltageV,
            motor_index,
            f64::from(be_u16(&motor[8..10])) / 10.0,
        );
        insert_motor(
            values,
            Gb32960Field::ControllerDcCurrentA,
            motor_index,
            (f64::from(be_u16(&motor[10..12])) - 10_000.0) / 10.0,
        );
    }
    Ok(total)
}

fn decode_position(data: &[u8], values: &mut HashMap<FieldKey, f64>) -> Result<usize> {
    let data = data.get(..9).ok_or_else(|| {
        GatewayError::InvalidResponse("truncated GB/T 32960 position block".to_owned())
    })?;
    let status = data[0];
    insert(
        values,
        Gb32960Field::Positioned,
        f64::from(status & 0x01 == 0),
    );
    insert(
        values,
        Gb32960Field::LongitudeWest,
        f64::from(status & 0x02 != 0),
    );
    insert(
        values,
        Gb32960Field::LatitudeSouth,
        f64::from(status & 0x04 != 0),
    );
    insert(
        values,
        Gb32960Field::Longitude,
        f64::from(be_u32(&data[1..5])) / 1_000_000.0,
    );
    insert(
        values,
        Gb32960Field::Latitude,
        f64::from(be_u32(&data[5..9])) / 1_000_000.0,
    );
    Ok(9)
}

fn decode_alarm(data: &[u8], values: &mut HashMap<FieldKey, f64>) -> Result<usize> {
    if data.len() < 9 {
        return Err(GatewayError::InvalidResponse(
            "truncated GB/T 32960 alarm block".to_owned(),
        ));
    }
    insert(values, Gb32960Field::AlarmLevel, f64::from(data[0]));
    let mut cursor = 5;
    for _ in 0..4 {
        let count = usize::from(*data.get(cursor).ok_or_else(|| {
            GatewayError::InvalidResponse("truncated GB/T 32960 alarm list".to_owned())
        })?);
        cursor = cursor
            .checked_add(1 + count * 4)
            .ok_or_else(|| GatewayError::InvalidResponse("alarm length overflow".to_owned()))?;
        if cursor > data.len() {
            return Err(GatewayError::InvalidResponse(
                "truncated GB/T 32960 alarm list".to_owned(),
            ));
        }
    }
    Ok(cursor)
}

fn insert(values: &mut HashMap<FieldKey, f64>, field: Gb32960Field, value: f64) {
    values.insert((field, None), value);
}

fn insert_motor(
    values: &mut HashMap<FieldKey, f64>,
    field: Gb32960Field,
    motor_index: u8,
    value: f64,
) {
    values.insert((field, Some(motor_index)), value);
}

/// Projects a decoded report, skipping points that cannot be represented
/// rather than failing the whole report.
///
/// One misconfigured scale used to abort the batch, which dropped the vehicle's
/// TCP connection; the terminal reconnected, reported again, and lost the
/// connection again, so a single bad point silently cost every other point on
/// that vehicle.
fn project_points(
    points: &[Gb32960PointConfig],
    values: &HashMap<FieldKey, f64>,
    diagnostics: &AtomicDiagnostics,
) -> DataBatch {
    tcp_terminal_server::project_points("GB/T 32960", points, diagnostics, |address| {
        values.get(&(address.field, address.motor_index)).copied()
    })
}

fn be_u16(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]])
}

fn be_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

#[cfg(test)]
mod tests;
