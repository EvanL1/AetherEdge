//! DL/T 645-2007 read-only meter adapter.
//!
//! A frame contains 68H, six address bytes, 68H, control, length, data,
//! checksum and 16H. The data field uses a wrapping +0x33 byte offset.

mod channel;

pub use channel::{Dl645Channel, Dl645ChannelConfig, Dl645ChannelParamsConfig, Dl645Transport};

use crate::protocols::core::error::{GatewayError, Result};

/// Frame start/end markers
const FRAME_START: u8 = 0x68;
const FRAME_END: u8 = 0x16;

/// Control codes
const CTRL_READ_DATA: u8 = 0x11; // Read data request
const CTRL_READ_DATA_RESP: u8 = 0x91; // Normal response
const CTRL_READ_DATA_ERR: u8 = 0xD1; // Error response

/// Wrapping addition on transmit, subtraction on receive.
const DATA_OFFSET: u8 = 0x33;

/// Broadcast address (for single-meter scenarios)
const BROADCAST_ADDR: [u8; 6] = [0xAA; 6];

/// Fixed (data identifier, point ID) pairs in polling order.
const STANDARD_POINTS: &[(u32, u32)] = &[
    (0x0001_0000, 1), // Positive active energy
    (0x0002_0000, 2), // Reverse active energy
    (0x0201_0100, 3), // Phase A/B/C voltage
    (0x0201_0200, 4),
    (0x0201_0300, 5),
    (0x0202_0100, 6), // Phase A/B/C current
    (0x0202_0200, 7),
    (0x0202_0300, 8),
    (0x0203_0000, 9),  // Active power
    (0x0204_0000, 10), // Reactive power
    (0x0206_0000, 11), // Power factor
];

/// Twelve BCD digits, most significant byte first in memory and last on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeterAddress {
    bytes: [u8; 6],
}

impl MeterAddress {
    /// Create a meter address from a 12-digit string.
    ///
    /// # Errors
    ///
    /// Returns error if the string is not exactly 12 digits.
    pub fn parse(s: &str) -> Result<Self> {
        if s.len() != 12 {
            return Err(GatewayError::Config(format!(
                "Meter address must be 12 digits, got {} digits",
                s.len()
            )));
        }

        if !s.bytes().all(|c| c.is_ascii_digit()) {
            return Err(GatewayError::Config(
                "Meter address must contain only digits".into(),
            ));
        }

        let mut bytes = [0u8; 6];
        for (byte, pair) in bytes.iter_mut().zip(s.as_bytes().chunks_exact(2)) {
            *byte = ((pair[0] - b'0') << 4) | (pair[1] - b'0');
        }
        Ok(Self { bytes })
    }

    /// Create a broadcast address (0xAAAAAAAAAAAA).
    #[must_use]
    pub fn broadcast() -> Self {
        Self {
            bytes: BROADCAST_ADDR,
        }
    }

    /// Convert to bytes for transmission (reversed byte order).
    #[must_use]
    pub fn to_wire_bytes(&self) -> [u8; 6] {
        let mut wire = self.bytes;
        wire.reverse();
        wire
    }

    /// Parse from wire bytes (reversed byte order).
    pub fn from_wire_bytes(wire: &[u8]) -> Result<Self> {
        let mut bytes: [u8; 6] = wire.try_into().map_err(|_| {
            GatewayError::Protocol(format!(
                "Expected 6 bytes for meter address, got {}",
                wire.len()
            ))
        })?;
        bytes.reverse();
        Ok(Self { bytes })
    }
}

impl std::fmt::Display for MeterAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Format as 12-digit BCD string
        for &b in &self.bytes {
            write!(f, "{}{}", b >> 4, b & 0x0F)?;
        }
        Ok(())
    }
}

/// Four-byte data identifier in wire order (DI0 through DI3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataIdentifier {
    /// DI bytes in order: [DI0, DI1, DI2, DI3]
    bytes: [u8; 4],
}

impl DataIdentifier {
    /// Create from a hex string (8 characters, e.g., "00010000").
    pub fn from_hex_str(s: &str) -> Result<Self> {
        if s.len() != 8 {
            return Err(GatewayError::Config(format!(
                "Data identifier must be 8 hex characters, got {}",
                s.len()
            )));
        }

        if let Some(byte) = s.bytes().find(|b| !b.is_ascii_hexdigit()) {
            return Err(GatewayError::Config(format!(
                "Invalid hex character: {}",
                char::from(byte)
            )));
        }
        u32::from_str_radix(s, 16)
            .map(Self::from_u32)
            .map_err(|error| GatewayError::Config(error.to_string()))
    }

    /// Create from raw bytes [DI0, DI1, DI2, DI3].
    #[must_use]
    pub fn from_bytes(bytes: [u8; 4]) -> Self {
        Self { bytes }
    }

    #[must_use]
    pub fn from_u32(value: u32) -> Self {
        Self::from_bytes(value.to_le_bytes())
    }

    /// Get bytes for wire transmission (already in correct order).
    #[must_use]
    pub fn to_wire_bytes(&self) -> [u8; 4] {
        self.bytes
    }

    /// Get the DI as hex string (DI3-DI2-DI1-DI0).
    #[must_use]
    pub fn to_hex_string(&self) -> String {
        self.to_string()
    }
}

impl std::fmt::Display for DataIdentifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:08X}", u32::from_le_bytes(self.bytes))
    }
}

fn encode_data(bytes: [u8; 4]) -> [u8; 4] {
    bytes.map(|b| b.wrapping_add(DATA_OFFSET))
}

fn decode_data(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().map(|b| b.wrapping_sub(DATA_OFFSET)).collect()
}

/// Calculate checksum (sum of all bytes from first 0x68 to before CS).
fn calculate_checksum(frame: &[u8]) -> u8 {
    frame.iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
}

/// Build a read request for one data identifier.
pub fn encode_read_request(meter_addr: &MeterAddress, data_id: &DataIdentifier) -> Vec<u8> {
    let mut frame = Vec::with_capacity(16);
    frame.push(FRAME_START);
    frame.extend_from_slice(&meter_addr.to_wire_bytes());
    frame.extend_from_slice(&[FRAME_START, CTRL_READ_DATA, 4]);
    frame.extend_from_slice(&encode_data(data_id.to_wire_bytes()));
    frame.push(calculate_checksum(&frame));
    frame.push(FRAME_END);
    frame
}

/// Response frame parsing result.
#[derive(Debug)]
pub struct Dl645Response {
    /// Meter address from response
    pub meter_addr: MeterAddress,
    /// Data identifier from response
    pub data_id: DataIdentifier,
    /// Decoded data bytes (without DI)
    pub data: Vec<u8>,
}

/// Error codes from DL/T 645-2007.
#[derive(Debug, Clone, Copy)]
pub enum Dl645Error {
    /// Rate/block number does not exist
    NoData = 0x01,
    /// Date/time error
    DateError = 0x02,
    /// No permission
    NoPermission = 0x04,
    /// Frame verification error
    FrameError = 0x08,
    /// Other error
    OtherError = 0x10,
}

impl std::fmt::Display for Dl645Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoData => write!(f, "Data does not exist"),
            Self::DateError => write!(f, "Date/time error"),
            Self::NoPermission => write!(f, "No permission"),
            Self::FrameError => write!(f, "Frame verification error"),
            Self::OtherError => write!(f, "Other error"),
        }
    }
}

/// Parse a response frame.
///
/// Returns the parsed response or an error description.
pub fn decode_response(frame: &[u8]) -> Result<Dl645Response> {
    if frame.len() < 14 {
        return Err(GatewayError::Protocol(format!(
            "Frame too short: {} bytes",
            frame.len()
        )));
    }

    // Verify frame markers
    if frame[0] != FRAME_START || frame[7] != FRAME_START {
        return Err(GatewayError::Protocol("Invalid frame start markers".into()));
    }

    if frame.last() != Some(&FRAME_END) {
        return Err(GatewayError::Protocol("Invalid frame end marker".into()));
    }

    // Verify checksum
    let cs_idx = frame.len() - 2;
    let expected_cs = calculate_checksum(&frame[..cs_idx]);
    if frame[cs_idx] != expected_cs {
        return Err(GatewayError::Protocol(format!(
            "Checksum mismatch: expected {:02X}, got {:02X}",
            expected_cs, frame[cs_idx]
        )));
    }

    let expected_len = 12 + usize::from(frame[9]);
    if frame.len() != expected_len {
        return Err(GatewayError::Protocol(format!(
            "Frame length mismatch: expected {}, got {}",
            expected_len,
            frame.len()
        )));
    }

    let payload = &frame[10..cs_idx];
    match frame[8] {
        CTRL_READ_DATA_RESP => {
            let (di, data) = payload
                .split_first_chunk::<4>()
                .ok_or_else(|| GatewayError::Protocol("Response data too short for DI".into()))?;
            Ok(Dl645Response {
                meter_addr: MeterAddress::from_wire_bytes(&frame[1..7])?,
                data_id: DataIdentifier::from_bytes(di.map(|b| b.wrapping_sub(DATA_OFFSET))),
                data: decode_data(data),
            })
        },
        CTRL_READ_DATA_ERR => {
            // The minimum frame and declared length checks guarantee two payload bytes.
            let error = match payload[0].wrapping_sub(DATA_OFFSET) {
                0x01 => Dl645Error::NoData,
                0x02 => Dl645Error::DateError,
                0x04 => Dl645Error::NoPermission,
                0x08 => Dl645Error::FrameError,
                _ => Dl645Error::OtherError,
            };
            Err(GatewayError::Protocol(format!("Meter error: {error}")))
        },
        ctrl => Err(GatewayError::Protocol(format!(
            "Unexpected control code: {ctrl:02X}"
        ))),
    }
}

/// Data format specification for a data item.
#[derive(Debug, Clone, Copy)]
pub enum DataFormat {
    /// XXXXXX.XX (6 integer digits + 2 decimal digits)
    Energy,
    /// XXX.X (3 integer digits + 1 decimal digit)
    Voltage,
    /// XXX.XXX (3 integer digits + 3 decimal digits)
    Current,
    /// XX.XXXX (2 integer digits + 4 decimal digits, can be negative)
    Power,
    /// X.XXX (1 integer digit + 3 decimal digits, can be negative)
    PowerFactor,
    /// Raw bytes (no parsing)
    Raw,
}

impl DataFormat {
    /// Get the format based on data identifier.
    #[must_use]
    pub fn from_data_id(di: &DataIdentifier) -> Self {
        Self::from_di_code(u32::from_le_bytes(di.bytes))
    }

    /// The high word identifies the quantity independently of phase and tariff.
    #[must_use]
    pub fn from_di_code(di_code: u32) -> Self {
        match di_code >> 16 {
            0x0001 | 0x0002 => Self::Energy,
            0x0201 => Self::Voltage,
            0x0202 => Self::Current,
            0x0203..=0x0205 => Self::Power,
            0x0206 | 0x0207 => Self::PowerFactor,
            _ => Self::Raw,
        }
    }
}

/// Decode little-endian BCD. Keep whole and fractional parts separate so
/// rounding and signed zero match the meter's existing point values.
pub fn parse_bcd_data(data: &[u8], format: DataFormat) -> Result<f64> {
    use DataFormat::*;
    let short = |name: &str| GatewayError::Protocol(format!("Insufficient data for {name}"));
    let bcd = bcd_to_u32;
    let (whole, fraction, scale, negative) = match format {
        Energy => {
            let &[a, b, c, d, ..] = data else {
                return Err(short("energy"));
            };
            (
                bcd(b) + bcd(c) * 100 + bcd(d) * 10_000,
                bcd(a),
                100.0,
                false,
            )
        },
        Voltage => {
            let &[a, b, ..] = data else {
                return Err(short("voltage"));
            };
            (
                u32::from(a >> 4) + bcd(b) * 10,
                u32::from(a & 15),
                10.0,
                false,
            )
        },
        Current => {
            let &[a, b, c, ..] = data else {
                return Err(short("current"));
            };
            (
                u32::from(b >> 4) + bcd(c) * 10,
                bcd(a) + u32::from(b & 15) * 100,
                1_000.0,
                false,
            )
        },
        Power => {
            let &[a, b, c, ..] = data else {
                return Err(short("power"));
            };
            (
                bcd(c & 0x7f),
                bcd(a) + bcd(b) * 100,
                10_000.0,
                c & 0x80 != 0,
            )
        },
        PowerFactor => {
            let &[a, b, ..] = data else {
                return Err(short("power factor"));
            };
            (
                u32::from((b & 0x7f) >> 4),
                bcd(a) + u32::from(b & 15) * 100,
                1_000.0,
                b & 0x80 != 0,
            )
        },
        Raw => return Ok(f64::from(data.first().copied().unwrap_or(0))),
    };
    let value = f64::from(whole) + f64::from(fraction) / scale;
    Ok(if negative { -value } else { value })
}

/// Convert a BCD byte to u32 (treats each nibble as a decimal digit).
fn bcd_to_u32(bcd: u8) -> u32 {
    u32::from((bcd >> 4) * 10 + (bcd & 0x0F))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocols::{ChannelRuntime, ConnectionState};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::timeout;

    fn params() -> anyhow::Result<Dl645ChannelParamsConfig> {
        Ok(serde_json::from_value(serde_json::json!({
            "meter_address": "123456789012", "host":"127.0.0.1"
        }))?)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn connection_state_query_is_safe_on_a_tokio_runtime_thread() -> anyhow::Result<()> {
        let params = params()?;
        let channel = Dl645Channel::new(params.into_channel_config(), 645);

        assert_eq!(channel.connection_state(), ConnectionState::Disconnected);
        Ok(())
    }

    #[test]
    fn test_meter_address_from_str() -> Result<()> {
        let addr = MeterAddress::parse("123456789012")?;
        assert_eq!(addr.to_string(), "123456789012");
        Ok(())
    }

    #[test]
    fn test_meter_address_wire_format() -> Result<()> {
        let addr = MeterAddress::parse("123456789012")?;
        let wire = addr.to_wire_bytes();
        assert_eq!(wire, [0x12, 0x90, 0x78, 0x56, 0x34, 0x12]);
        assert_eq!(wire[0], 0x12);
        assert_eq!(wire[5], 0x12);
        Ok(())
    }

    #[test]
    fn test_meter_address_invalid() {
        assert!(MeterAddress::parse("12345").is_err());
        assert!(MeterAddress::parse("12345678901a").is_err());
    }

    #[test]
    fn test_data_identifier_from_hex() -> Result<()> {
        let di = DataIdentifier::from_hex_str("00010000")?;
        assert_eq!(di.to_hex_string(), "00010000");
        Ok(())
    }

    #[test]
    fn test_data_identifier_wire_format() -> Result<()> {
        let di = DataIdentifier::from_hex_str("00010000")?;
        let wire = di.to_wire_bytes();
        // DI3-DI2-DI1-DI0 = 00-01-00-00, wire order is [DI0, DI1, DI2, DI3]
        assert_eq!(wire, [0x00, 0x00, 0x01, 0x00]);
        Ok(())
    }

    #[test]
    fn test_encode_decode_data() {
        let original = [0x00, 0x01, 0x02, 0xFF];
        let encoded = encode_data(original);
        let decoded = decode_data(&encoded);
        assert_eq!(decoded, original);
    }

    #[test]
    fn test_checksum_calculation() {
        let frame = vec![0x68, 0x12, 0x34, 0x56, 0x78, 0x90, 0x12, 0x68, 0x11, 0x04];
        let cs = calculate_checksum(&frame);
        // Sum all bytes mod 256
        let expected: u8 = frame.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        assert_eq!(cs, expected);
    }

    #[test]
    fn test_encode_read_request() -> Result<()> {
        let meter_addr = MeterAddress::parse("123456789012")?;
        let data_id = DataIdentifier::from_hex_str("00010000")?;

        let frame = encode_read_request(&meter_addr, &data_id);

        // Verify frame structure
        assert_eq!(frame[0], FRAME_START);
        assert_eq!(frame[7], FRAME_START);
        assert_eq!(frame[8], CTRL_READ_DATA);
        assert_eq!(frame[9], 4); // Data length
        assert_eq!(frame.last(), Some(&FRAME_END));

        // Verify frame length: 1 + 6 + 1 + 1 + 1 + 4 + 1 + 1 = 16
        assert_eq!(frame.len(), 16);
        Ok(())
    }

    #[test]
    fn test_decode_response_valid() -> Result<()> {
        let mut frame = vec![
            0x68, 0x12, 0x90, 0x78, 0x56, 0x34, 0x12, 0x68, 0x91, 0x08, 0x33, 0x33, 0x34, 0x33,
            0x45, 0x67, 0x89, 0xab,
        ];
        frame.push(calculate_checksum(&frame));
        frame.push(0x16);
        let response = decode_response(&frame)?;
        assert_eq!(response.meter_addr.to_string(), "123456789012");
        assert_eq!(response.data_id.to_hex_string(), "00010000");
        assert_eq!(response.data, vec![0x12, 0x34, 0x56, 0x78]);
        Ok(())
    }

    #[test]
    fn test_decode_response_checksum_error() {
        let frame = vec![
            0x68, 0x12, 0x90, 0x78, 0x56, 0x34, 0x12, 0x68, 0x91, 0x04, 0x33, 0x33, 0x34,
            0x33, // Encoded DI
            0x00, // Wrong checksum
            0x16,
        ];

        assert!(decode_response(&frame).is_err());
    }

    #[test]
    fn test_bcd_to_u32() {
        assert_eq!(bcd_to_u32(0x12), 12);
        assert_eq!(bcd_to_u32(0x99), 99);
        assert_eq!(bcd_to_u32(0x00), 0);
    }

    #[test]
    fn test_parse_energy() -> Result<()> {
        // 123456.78 kWh -> [0x78, 0x56, 0x34, 0x12] (BCD, LSB first)
        let data = vec![0x78, 0x56, 0x34, 0x12];
        let value = parse_bcd_data(&data, DataFormat::Energy)?;
        assert!((value - 123456.78).abs() < 0.001);
        Ok(())
    }

    #[test]
    fn test_parse_voltage() -> Result<()> {
        // 220.5 V -> [0x05, 0x22] (XXX.X, BCD)
        let data = vec![0x05, 0x22];
        let value = parse_bcd_data(&data, DataFormat::Voltage)?;
        assert!((value - 220.5).abs() < 0.01);
        Ok(())
    }

    #[test]
    fn test_parse_current() -> Result<()> {
        // 1.123 A -> [0x23, 0x11, 0x00] (XXX.XXX, BCD)
        let data = vec![0x23, 0x11, 0x00];
        let value = parse_bcd_data(&data, DataFormat::Current)?;
        assert!((value - 1.123).abs() < 0.001);
        Ok(())
    }

    #[test]
    fn test_data_format_detection() -> Result<()> {
        let energy_di = DataIdentifier::from_hex_str("00010000")?;
        assert!(matches!(
            DataFormat::from_data_id(&energy_di),
            DataFormat::Energy
        ));

        let voltage_di = DataIdentifier::from_hex_str("02010100")?;
        assert!(matches!(
            DataFormat::from_data_id(&voltage_di),
            DataFormat::Voltage
        ));

        let current_di = DataIdentifier::from_hex_str("02020100")?;
        assert!(matches!(
            DataFormat::from_data_id(&current_di),
            DataFormat::Current
        ));
        Ok(())
    }

    #[test]
    fn test_channel_config_tcp() -> anyhow::Result<()> {
        let mut params = params()?;
        params.host = Some("192.168.1.100".into());

        assert!(params.is_tcp());
        assert_eq!(params.tcp_address(), Some("192.168.1.100:8899".to_string()));

        let config = params.into_channel_config();
        assert_eq!(config.meter_address, "123456789012");
        assert_eq!(config.connect_timeout, Duration::from_millis(5000));
        assert_eq!(config.io_timeout, Duration::from_millis(3000));
        Ok(())
    }

    #[test]
    fn test_channel_config_serial() -> anyhow::Result<()> {
        let mut params = params()?;
        params.host = None;
        params.device = Some("/dev/ttyUSB0".into());

        assert!(!params.is_tcp());
        assert_eq!(params.tcp_address(), None);

        let config = params.into_channel_config();
        assert_eq!(config.meter_address, "123456789012");
        assert_eq!(config.device, Some("/dev/ttyUSB0".to_string()));
        assert_eq!(config.baud_rate, 2400);
        assert_eq!(config.parity, "even");
        Ok(())
    }

    #[test]
    fn test_data_identifier_from_u32() {
        // Test total positive active energy (0x00010000)
        let di = DataIdentifier::from_u32(0x0001_0000);
        assert_eq!(di.to_hex_string(), "00010000");

        // Test phase A voltage (0x02010100)
        let di = DataIdentifier::from_u32(0x0201_0100);
        assert_eq!(di.to_hex_string(), "02010100");

        // Test wire bytes
        let di = DataIdentifier::from_u32(0x0001_0000);
        let wire = di.to_wire_bytes();
        assert_eq!(wire, [0x00, 0x00, 0x01, 0x00]);
    }

    #[test]
    fn test_standard_points_count() {
        // Verify we have 11 standard points
        assert_eq!(STANDARD_POINTS.len(), 11);

        // Verify all DI codes are unique
        let di_codes: Vec<u32> = STANDARD_POINTS.iter().map(|(di, _)| *di).collect();
        let unique_count = di_codes
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len();
        assert_eq!(di_codes.len(), unique_count);
    }

    #[test]
    fn formats_match_fixed_points_and_preserve_sign_and_precision() -> Result<()> {
        use DataFormat::*;
        let expected = [
            Energy,
            Energy,
            Voltage,
            Voltage,
            Voltage,
            Current,
            Current,
            Current,
            Power,
            Power,
            PowerFactor,
        ];
        for (&(code, _), format) in STANDARD_POINTS.iter().zip(expected) {
            assert_eq!(format as u8, DataFormat::from_di_code(code) as u8);
        }
        for (format, bytes, expected) in [
            (Power, &[0x34, 0x12, 0x85][..], -5.1234_f64),
            (PowerFactor, &[0x23, 0x81], -0.123),
            (PowerFactor, &[0, 0x80], -0.0),
            (Voltage, &[0x05, 0x22], 220.5),
            (Current, &[0x23, 0x11, 0], 1.123),
            (Energy, &[0x78, 0x56, 0x34, 0x12], 123456.78),
        ] {
            assert_eq!(parse_bcd_data(bytes, format)?.to_bits(), expected.to_bits());
            assert!(parse_bcd_data(&bytes[..bytes.len() - 1], format).is_err());
        }
        assert_eq!(parse_bcd_data(&[], Raw)?, 0.0);
        Ok(())
    }

    #[tokio::test]
    async fn polling_retries_a_bad_frame_but_not_an_incomplete_value() -> anyhow::Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let mut params = params()?;
        params.port = listener.local_addr()?.port();
        params.frame_delay_ms = 1;
        params.retry_count = 1;
        let mut channel = Dl645Channel::new(params.into_channel_config(), 1);
        assert_eq!(channel.poll_once().await.failure_count(), 11);
        channel.connect().await?;
        let (mut peer, _) = listener.accept().await?;
        let meter = async {
            let mut request = [0; 16];
            for attempt in 0_usize..=11 {
                peer.read_exact(&mut request).await?;
                let index = attempt.saturating_sub(1);
                let code = STANDARD_POINTS[index].0;
                assert_eq!(
                    &request[10..14],
                    &code.to_le_bytes().map(|b| b.wrapping_add(0x33))
                );
                let mut reply = request[..14].to_vec();
                reply[8] = 0x91;
                if attempt != 2 {
                    reply[9] = 8;
                    reply.extend_from_slice(&[0x34, 0x33, 0x33, 0x33]);
                }
                reply.push(calculate_checksum(&reply) ^ u8::from(attempt == 0));
                reply.push(0x16);
                peer.write_all(&reply).await?;
            }
            Ok::<_, std::io::Error>(())
        };
        let (sent, poll) = timeout(Duration::from_secs(5), async {
            tokio::join!(meter, channel.poll_once())
        })
        .await?;
        sent?;
        assert_eq!((poll.success_count(), poll.failure_count()), (10, 1));
        assert_eq!(poll.failures[0].point_id, 2);
        let d = channel.diagnostics().await?;
        assert_eq!((d.read_count, d.error_count), (10, 1));
        channel.disconnect().await?;
        Ok(())
    }
}
