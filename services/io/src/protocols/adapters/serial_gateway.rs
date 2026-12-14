//! Shared serial and transparent TCP gateway I/O for CJ/T 188 and IEC 101.

use std::time::Duration;

use aether_core::PointType;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_serial::{DataBits, Parity, SerialPortBuilderExt, SerialStream, StopBits};
use tokio_util::either::Either;

use crate::protocols::core::data::Value;
use crate::protocols::core::error::{GatewayError, Result};
use crate::protocols::core::metadata::{ParameterMetadata, ParameterType};
use crate::protocols::core::point::PointConfig;
use crate::protocols::core::traits::{PointFailure, PollResult};

pub(super) type Transport = Either<TcpStream, SerialStream>;

pub(super) struct Gateway<'a> {
    pub protocol: &'static str,
    pub host: Option<&'a str>,
    pub port: u16,
    pub device: Option<&'a str>,
    pub baud_rate: u32,
    pub parity: &'a str,
    pub timeout_ms: u64,
}

pub(super) fn default_parity() -> String {
    "even".to_owned()
}

impl Gateway<'_> {
    fn parity(&self) -> Result<Parity> {
        match self.parity.to_ascii_lowercase().as_str() {
            "none" => Ok(Parity::None),
            "odd" => Ok(Parity::Odd),
            "even" => Ok(Parity::Even),
            _ => Err(GatewayError::Config(format!(
                "{} parity must be none, even, or odd",
                self.protocol
            ))),
        }
    }

    pub fn validate(&self) -> Result<()> {
        let invalid = |message: &str| GatewayError::Config(format!("{} {message}", self.protocol));
        let nonblank = |value: &str| !value.trim().is_empty();
        let host = self.host.is_some_and(nonblank);
        if host == self.device.is_some_and(nonblank) {
            return Err(invalid(
                "requires exactly one nonblank host or serial device",
            ));
        }
        if host && self.port == 0 {
            return Err(invalid("TCP port must be greater than zero"));
        }
        if self.baud_rate == 0 {
            return Err(invalid("baud_rate must be greater than zero"));
        }
        self.parity()?;
        if !(1..=aether_config::io::MAX_CHANNEL_TIMING_MS).contains(&self.timeout_ms) {
            return Err(invalid(&format!(
                "timeout_ms must be between 1 and {}",
                aether_config::io::MAX_CHANNEL_TIMING_MS
            )));
        }
        Ok(())
    }

    pub async fn connect(&self) -> Result<Transport> {
        if let Some(host) = self.host {
            let stream = timeout(
                Duration::from_millis(self.timeout_ms),
                TcpStream::connect((host, self.port)),
            )
            .await
            .map_err(|_| GatewayError::ConnectionTimeout(self.timeout_ms))?
            .map_err(|error| GatewayError::Connection(error.to_string()))?;
            return Ok(Either::Left(stream));
        }
        let device = self.device.ok_or_else(|| {
            GatewayError::Config(format!("{} serial device is missing", self.protocol))
        })?;
        tokio_serial::new(device, self.baud_rate)
            .data_bits(DataBits::Eight)
            .parity(self.parity()?)
            .stop_bits(StopBits::One)
            .open_native_async()
            .map(Either::Right)
            .map_err(|error| GatewayError::Connection(error.to_string()))
    }
}

pub(super) async fn write_frame(
    stream: &mut Transport,
    bytes: &[u8],
    duration: Duration,
) -> Result<()> {
    timeout(duration, async {
        stream.write_all(bytes).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| GatewayError::WriteTimeout)??;
    Ok(())
}

pub(super) fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0_u8, |sum, byte| sum.wrapping_add(*byte))
}

pub(super) fn transform<A>(point: &PointConfig<A>, raw: f64) -> Option<Value> {
    if point.point_type == PointType::Signal {
        return Some(Value::Bool(point.transform.apply_bool(raw != 0.0)));
    }
    let value = point.transform.apply(raw);
    value.is_finite().then_some(Value::Float(value))
}

pub(super) fn not_connected<A>(points: &[PointConfig<A>]) -> PollResult {
    PollResult::failed(
        points
            .iter()
            .map(|point| PointFailure::new(point.id, "Not connected"))
            .collect(),
    )
}

pub(super) fn parameters(
    port: u16,
    baud_rate: u32,
    timeout_ms: u64,
    host_description: &'static str,
    port_description: &'static str,
    timeout_description: &'static str,
) -> Vec<ParameterMetadata> {
    use ParameterType::{Integer, String};
    let optional = ParameterMetadata::optional;
    vec![
        optional(
            "host",
            "TCP host",
            host_description,
            String,
            serde_json::Value::Null,
        ),
        optional("port", "TCP port", port_description, Integer, port.into())
            .with_integer_range(1, u64::from(u16::MAX)),
        optional(
            "device",
            "Serial device",
            "Serial device path; mutually exclusive with host",
            String,
            serde_json::Value::Null,
        ),
        optional(
            "baud_rate",
            "Baud rate",
            "Serial baud rate",
            Integer,
            baud_rate.into(),
        )
        .with_integer_range(1, u64::from(u32::MAX)),
        optional(
            "parity",
            "Parity",
            "Serial parity: none, even, or odd",
            String,
            "even".into(),
        ),
        optional(
            "timeout_ms",
            "Timeout",
            timeout_description,
            Integer,
            timeout_ms.into(),
        )
        .with_integer_range(1, aether_config::io::MAX_CHANNEL_TIMING_MS),
    ]
}
