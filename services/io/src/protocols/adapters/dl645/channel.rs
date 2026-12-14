//! DL/T 645 gateway transport, configuration and sequential polling.

use std::sync::Arc;
use std::time::Duration;

use aether_config::io::MAX_CHANNEL_TIMING_MS;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_serial::{DataBits, Parity, SerialPortBuilderExt, SerialStream, StopBits};
use tracing::{debug, info, warn};

use crate::protocols::ChannelRuntime;
use crate::protocols::core::data::{DataBatch, DataPoint};
use crate::protocols::core::diagnostics::AtomicDiagnostics;
use crate::protocols::core::error::{GatewayError, Result};
use crate::protocols::core::logging::{
    ChannelLogConfig, ChannelLogHandler, ErrorContext, LogContext,
};
use crate::protocols::core::metadata::{DriverMetadata, HasMetadata};
use crate::protocols::core::{ConnectionState, Diagnostics, PointFailure, PollResult};

use super::{
    DataFormat, DataIdentifier, FRAME_START, MeterAddress, STANDARD_POINTS, decode_response,
    encode_read_request, parse_bcd_data,
};

const MAX_FRAME_SIZE: usize = 256;
/// Transport wrapper for DL/T 645 communication.
///
/// Supports both TCP (via gateway) and Serial (direct connection) transports.
pub enum Dl645Transport {
    /// TCP connection (typically through RS485-to-TCP gateway)
    Tcp(TcpStream),
    /// Serial connection (direct RS485/RS232)
    Serial(SerialStream),
}

impl Dl645Transport {
    /// Create a new TCP transport.
    pub async fn connect_tcp(host: &str, port: u16, timeout_ms: u64) -> Result<Self> {
        let addr = format!("{}:{}", host, port);
        let stream = timeout(Duration::from_millis(timeout_ms), TcpStream::connect(&addr))
            .await
            .map_err(|_| GatewayError::Connection(format!("Connection timeout to {}", addr)))?
            .map_err(|e| {
                GatewayError::Connection(format!("Failed to connect to {}: {}", addr, e))
            })?;

        // Disable Nagle's algorithm for low-latency
        stream.set_nodelay(true).ok();

        Ok(Self::Tcp(stream))
    }

    /// Create a new Serial transport.
    pub fn connect_serial(config: &Dl645ChannelConfig) -> Result<Self> {
        let device = config
            .device
            .as_ref()
            .ok_or_else(|| GatewayError::Config("Serial device not specified".into()))?;

        let parity = match config.parity.as_str() {
            "none" => Parity::None,
            "even" => Parity::Even,
            "odd" => Parity::Odd,
            _ => {
                return Err(GatewayError::Config(format!(
                    "Invalid parity: {}",
                    config.parity
                )));
            },
        };

        let data_bits = DataBits::try_from(config.data_bits).map_err(|_| {
            GatewayError::Config(format!("Invalid data bits: {}", config.data_bits))
        })?;
        let stop_bits = StopBits::try_from(config.stop_bits).map_err(|_| {
            GatewayError::Config(format!("Invalid stop bits: {}", config.stop_bits))
        })?;

        let port = tokio_serial::new(device, config.baud_rate)
            .parity(parity)
            .data_bits(data_bits)
            .stop_bits(stop_bits)
            .open_native_async()
            .map_err(|e| {
                GatewayError::Connection(format!("Failed to open serial port {}: {}", device, e))
            })?;

        Ok(Self::Serial(port))
    }

    /// Send a frame and receive the response (unified interface).
    pub async fn transact(&mut self, frame: &[u8], timeout_ms: u64) -> Result<Vec<u8>> {
        match self {
            Self::Tcp(stream) => {
                transact_stream(stream, frame, timeout_ms, "Connection closed by remote").await
            },
            Self::Serial(stream) => {
                transact_stream(stream, frame, timeout_ms, "Serial port closed").await
            },
        }
    }

    async fn read_single_di(
        &mut self,
        config: &Dl645ChannelConfig,
        meter: &MeterAddress,
        di: &DataIdentifier,
    ) -> Result<Vec<u8>> {
        let request = encode_read_request(meter, di);
        let timeout_ms = config.io_timeout.as_millis() as u64;
        let mut retries = 0;
        loop {
            let response = self
                .transact(&request, timeout_ms)
                .await
                .and_then(|frame| decode_response(&frame));
            match response {
                Ok(response) => return Ok(response.data),
                Err(error) if retries == config.retry_count => return Err(error),
                Err(_) => {
                    retries += 1;
                    debug!("Retry {retries} for DI {di}");
                    tokio::time::sleep(config.frame_delay).await;
                },
            }
        }
    }

    /// Serial streams close on drop.
    pub async fn close(&mut self) -> Result<()> {
        if let Self::Tcp(stream) = self {
            let _ = stream.shutdown().await;
        }
        Ok(())
    }
}

/// Send frame and receive response over any async stream.
async fn transact_stream<T: AsyncReadExt + AsyncWriteExt + Unpin>(
    stream: &mut T,
    frame: &[u8],
    timeout_ms: u64,
    closed_msg: &str,
) -> Result<Vec<u8>> {
    timeout(Duration::from_millis(timeout_ms), stream.write_all(frame))
        .await
        .map_err(|_| GatewayError::WriteTimeout)??;
    receive_frame(stream, timeout_ms, closed_msg).await
}

/// Common frame receiving logic for both TCP and Serial transports.
async fn receive_frame<T: AsyncReadExt + Unpin>(
    stream: &mut T,
    timeout_ms: u64,
    closed_msg: &str,
) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; MAX_FRAME_SIZE];
    let mut used = 0;
    let duration = Duration::from_millis(timeout_ms);
    while used < MAX_FRAME_SIZE {
        let n = timeout(duration, stream.read(&mut buf[used..]))
            .await
            .map_err(|_| GatewayError::ReadTimeout)??;
        if n == 0 {
            return Err(GatewayError::Connection(closed_msg.into()));
        }
        used += n;
        // Some gateways prefix a frame with wake bytes. Never read the length
        // field until the header after that prefix has actually arrived.
        let received = &buf[..used];
        if used >= 14
            && let Some(start) = received.iter().position(|&b| b == FRAME_START)
            && let Some(&length) = received.get(start + 9)
        {
            let end = start + 12 + usize::from(length);
            if end <= used {
                buf.truncate(end);
                buf.drain(..start);
                return Ok(buf);
            }
        }
    }
    Err(GatewayError::Protocol("Response too large".into()))
}

/// Configuration for channel parameters (from TOML config).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dl645ChannelParamsConfig {
    /// Meter address (12 BCD digits, required)
    pub meter_address: String,

    // TCP mode
    /// TCP host address
    #[serde(default)]
    pub host: Option<String>,
    /// TCP port
    #[serde(default = "default_port")]
    pub port: u16,

    // Serial RTU mode
    /// Serial device path (e.g., "/dev/ttyUSB0" or "/dev/tty.usbserial-*")
    #[serde(default)]
    pub device: Option<String>,
    /// Serial baud rate (default: 2400 for older meters, 9600 for newer)
    #[serde(default = "default_baud_rate")]
    pub baud_rate: u32,
    /// Data bits (default: 8)
    #[serde(default = "default_data_bits")]
    pub data_bits: u8,
    /// Stop bits (default: 1)
    #[serde(default = "default_stop_bits")]
    pub stop_bits: u8,
    /// Parity: "none", "even", "odd" (default: "even" per DL/T 645 standard)
    #[serde(default = "default_parity")]
    pub parity: String,

    // Common parameters
    /// Connection timeout in milliseconds
    #[serde(default = "default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    /// I/O timeout in milliseconds
    #[serde(default = "default_io_timeout_ms")]
    pub timeout_ms: u64,
    /// Number of retries on failure
    #[serde(default = "default_retry_count")]
    pub retry_count: u32,
    /// Delay between frames in milliseconds
    #[serde(default = "default_frame_delay_ms")]
    pub frame_delay_ms: u64,
}

fn default_port() -> u16 {
    8899
}
fn default_baud_rate() -> u32 {
    2400
}
fn default_data_bits() -> u8 {
    8
}
fn default_stop_bits() -> u8 {
    1
}
fn default_parity() -> String {
    "even".to_owned()
}
fn default_connect_timeout_ms() -> u64 {
    5000
}
fn default_io_timeout_ms() -> u64 {
    3000
}
fn default_retry_count() -> u32 {
    2
}
fn default_frame_delay_ms() -> u64 {
    200
}

impl Dl645ChannelParamsConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        MeterAddress::parse(&self.meter_address)?;

        let nonblank = |value: &str| !value.trim().is_empty();
        let host = self.host.as_deref().is_some_and(nonblank);
        let device = self.device.as_deref().is_some_and(nonblank);
        if host == device {
            return Err(GatewayError::Config(
                "DL/T 645 requires exactly one nonblank host or serial device".to_owned(),
            ));
        }
        if host && self.port == 0 {
            return Err(GatewayError::Config(
                "DL/T 645 TCP port must be greater than zero".to_owned(),
            ));
        }

        if device {
            if self.baud_rate == 0 {
                return Err(GatewayError::Config(
                    "DL/T 645 baud_rate must be greater than zero".to_owned(),
                ));
            }
            if !(5..=8).contains(&self.data_bits) {
                return Err(GatewayError::Config(
                    "DL/T 645 data_bits must be in 5..=8".to_owned(),
                ));
            }
            if !matches!(self.stop_bits, 1 | 2) {
                return Err(GatewayError::Config(
                    "DL/T 645 stop_bits must be 1 or 2".to_owned(),
                ));
            }
            if !matches!(self.parity.as_str(), "none" | "even" | "odd") {
                return Err(GatewayError::Config(
                    "DL/T 645 parity must be none, even, or odd".to_owned(),
                ));
            }
        }

        for (name, value) in [
            ("connect_timeout_ms", self.connect_timeout_ms),
            ("timeout_ms", self.timeout_ms),
            ("frame_delay_ms", self.frame_delay_ms),
        ] {
            if !(1..=MAX_CHANNEL_TIMING_MS).contains(&value) {
                return Err(GatewayError::Config(format!(
                    "DL/T 645 {name} must be between 1 and {MAX_CHANNEL_TIMING_MS}"
                )));
            }
        }
        Ok(())
    }

    /// Check if this is a TCP configuration.
    #[must_use]
    pub fn is_tcp(&self) -> bool {
        self.host.is_some()
    }

    /// Get the TCP address string.
    pub fn tcp_address(&self) -> Option<String> {
        self.host.as_ref().map(|h| format!("{}:{}", h, self.port))
    }

    /// Convert to internal channel config.
    pub fn into_channel_config(self) -> Dl645ChannelConfig {
        Dl645ChannelConfig {
            meter_address: self.meter_address,
            host: self.host,
            port: self.port,
            device: self.device,
            baud_rate: self.baud_rate,
            data_bits: self.data_bits,
            stop_bits: self.stop_bits,
            parity: self.parity,
            connect_timeout: Duration::from_millis(self.connect_timeout_ms),
            io_timeout: Duration::from_millis(self.timeout_ms),
            retry_count: self.retry_count,
            frame_delay: Duration::from_millis(self.frame_delay_ms),
        }
    }
}

/// Internal channel configuration.
#[derive(Debug, Clone)]
pub struct Dl645ChannelConfig {
    /// Meter address (12 BCD digits)
    pub meter_address: String,
    /// TCP host
    pub host: Option<String>,
    /// TCP port
    pub port: u16,
    /// Serial device path
    pub device: Option<String>,
    /// Serial baud rate
    pub baud_rate: u32,
    /// Data bits
    pub data_bits: u8,
    /// Stop bits
    pub stop_bits: u8,
    /// Parity: "none", "even", "odd"
    pub parity: String,
    /// Connection timeout
    pub connect_timeout: Duration,
    /// I/O timeout
    pub io_timeout: Duration,
    /// Retry count
    pub retry_count: u32,
    /// Frame delay
    pub frame_delay: Duration,
}

/// DL/T 645 channel adapter.
///
/// This implements the `ChannelRuntime` trait for DL/T 645-2007 protocol.
/// The channel supports reading data from intelligent electricity meters
/// but does not support control or adjustment commands.
pub struct Dl645Channel {
    config: Dl645ChannelConfig,
    channel_id: u32,
    connection: Option<(Dl645Transport, MeterAddress)>,
    state: ConnectionState,
    diagnostics: AtomicDiagnostics,
    log_context: LogContext,
}

impl Dl645Channel {
    /// Create a new DL/T 645 channel.
    pub fn new(config: Dl645ChannelConfig, channel_id: u32) -> Self {
        Self {
            config,
            channel_id,
            connection: None,
            state: ConnectionState::Disconnected,
            diagnostics: AtomicDiagnostics::new(),
            log_context: LogContext::new(channel_id),
        }
    }

    /// Get a description of the current endpoint for logging.
    fn endpoint_description(&self) -> String {
        if let Some(host) = &self.config.host {
            format!("{}:{}", host, self.config.port)
        } else if let Some(device) = &self.config.device {
            format!("{} @ {} baud", device, self.config.baud_rate)
        } else {
            "unknown".to_string()
        }
    }

    /// Create transport based on channel config (TCP or Serial).
    async fn create_transport(&self) -> Result<Dl645Transport> {
        if let Some(host) = &self.config.host {
            info!(
                "[DL645:{}] Connecting via TCP to {}:{}",
                self.channel_id, host, self.config.port
            );
            let timeout_ms = self.config.connect_timeout.as_millis() as u64;
            Dl645Transport::connect_tcp(host, self.config.port, timeout_ms).await
        } else if let Some(device) = &self.config.device {
            info!(
                "[DL645:{}] Connecting via Serial to {} @ {} baud",
                self.channel_id, device, self.config.baud_rate
            );
            Dl645Transport::connect_serial(&self.config)
        } else {
            Err(GatewayError::Config(
                "Either 'host' (TCP) or 'device' (Serial) must be specified".into(),
            ))
        }
    }
}

impl HasMetadata for Dl645Channel {
    fn metadata() -> DriverMetadata {
        DriverMetadata {
            name: "dl645",
            display_name: "DL/T 645-2007",
            description: "DL/T 645-2007 smart meter protocol (read-only, uses standard data points)",
            is_recommended: false,
            example_config: serde_json::json!({
                "meter_address": "123456789012", "host": "192.168.1.200",
                "port": default_port(), "timeout_ms": default_io_timeout_ms(),
                "retry_count": default_retry_count(), "frame_delay_ms": default_frame_delay_ms(),
            }),
            parameters: vec![],
        }
    }
}

#[async_trait]
impl ChannelRuntime for Dl645Channel {
    async fn connect(&mut self) -> Result<()> {
        let start_time = std::time::Instant::now();
        let old_state = self.state;
        self.state = ConnectionState::Connecting;
        self.log_context
            .log_state_changed(old_state, ConnectionState::Connecting)
            .await;

        let address = match MeterAddress::parse(&self.config.meter_address) {
            Ok(address) => address,
            Err(error) => {
                self.state = ConnectionState::Error;
                let message = format!("Invalid meter address: {error}");
                self.log_context
                    .log_error(&message, ErrorContext::Connection)
                    .await;
                return Err(GatewayError::Config(message));
            },
        };

        let duration_ms = start_time.elapsed().as_millis() as u64;

        match self.create_transport().await {
            Ok(transport) => {
                self.connection = Some((transport, address));
                self.state = ConnectionState::Connected;

                let endpoint = self.endpoint_description();
                info!(
                    "[DL645:{}] Connected to {} (meter: {})",
                    self.channel_id, endpoint, self.config.meter_address
                );
                self.log_context.log_connected(&endpoint, duration_ms).await;
                self.log_context
                    .log_state_changed(ConnectionState::Connecting, ConnectionState::Connected)
                    .await;
                Ok(())
            },
            Err(e) => {
                self.state = ConnectionState::Error;
                self.log_context
                    .log_error(&e.to_string(), ErrorContext::Connection)
                    .await;
                self.log_context
                    .log_state_changed(ConnectionState::Connecting, ConnectionState::Error)
                    .await;
                Err(e)
            },
        }
    }

    async fn disconnect(&mut self) -> Result<()> {
        let old_state = self.state;

        if let Some((mut transport, _)) = self.connection.take() {
            let _ = transport.close().await;
        }

        self.state = ConnectionState::Disconnected;

        self.log_context.log_disconnected(None).await;
        self.log_context
            .log_state_changed(old_state, ConnectionState::Disconnected)
            .await;

        Ok(())
    }

    async fn poll_once(&mut self) -> PollResult {
        let start_time = std::time::Instant::now();

        let Some((transport, meter)) = &mut self.connection else {
            self.log_context
                .log_error("Not connected", ErrorContext::Polling)
                .await;
            return PollResult::failed(
                STANDARD_POINTS
                    .iter()
                    .map(|&(_, id)| PointFailure::new(id, "Not connected"))
                    .collect(),
            );
        };

        let mut data = DataBatch::with_capacity(STANDARD_POINTS.len());
        let mut failures = Vec::new();
        for (index, &(code, id)) in STANDARD_POINTS.iter().enumerate() {
            if index != 0 {
                tokio::time::sleep(self.config.frame_delay).await;
            }
            let di = DataIdentifier::from_u32(code);
            // A complete response with a short value is a point failure, not a retry.
            let reading = transport
                .read_single_di(&self.config, meter, &di)
                .await
                .map_err(|error| ("read", error))
                .and_then(|raw| {
                    parse_bcd_data(&raw, DataFormat::from_data_id(&di))
                        .map_err(|error| ("parse", error))
                });
            match reading {
                Ok(value) => {
                    data.add(DataPoint::telemetry(id, value));
                    debug!(
                        "[DL645:{}] Read DI {di} -> point {id} = {value}",
                        self.channel_id
                    );
                },
                Err((stage, error)) => {
                    warn!(
                        "[DL645:{}] Failed to {stage} DI {di} (point {id}): {error}",
                        self.channel_id
                    );
                    failures.push(PointFailure::with_error(id, error.to_string()));
                },
            }
        }
        let reads = data.len();
        let errors = failures.len();
        self.diagnostics.add_read(reads as u64);
        self.diagnostics.add_error(errors as u64);
        let duration_ms = start_time.elapsed().as_millis() as u64;
        debug!(
            "[DL645:{}] poll_once: read {reads} points, {errors} failures in {duration_ms}ms",
            self.channel_id
        );
        self.log_context
            .log_poll_cycle(reads, duration_ms, reads, errors)
            .await;
        PollResult { data, failures }
    }

    async fn diagnostics(&self) -> Result<Diagnostics> {
        let snapshot = self.diagnostics.snapshot();
        Ok(Diagnostics {
            protocol: "dl645".to_string(),
            connection_state: self.state,
            read_count: snapshot.read_count,
            write_count: snapshot.write_count,
            error_count: snapshot.error_count,
            last_error: None,
            extra: serde_json::Value::Null,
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
