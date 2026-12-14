//! IEC 60870-5-104 protocol adapter.
//!
//! This module provides the `Iec104Channel` adapter that integrates
//! `voltage_iec104` with the protocol layer's `ChannelRuntime` trait.
//!
//! IEC 104 is an event-driven protocol - data is received via spontaneous
//! transmissions from the controlled station (RTU/substation).
//!
//! # Example
//!
//! ```rust,ignore
//! use crate::protocols::prelude::*;
//! use crate::protocols::adapters::iec104::{Iec104Channel, Iec104ChannelConfig};
//!
//! let config = Iec104ChannelConfig::new("192.168.1.100:2404")
//!     .with_common_address(1);
//!
//! let mut channel = Iec104Channel::new(config);
//! channel.connect().await?;
//! channel.start_data_transfer().await?;
//!
//! // Take the runtime's single event receiver
//! let mut rx = channel.take_event_receiver().ok_or("event receiver already taken")?;
//! while let Some(event) = rx.recv().await {
//!     match event {
//!         DataEvent::DataUpdate(batch) => { /* process data */ }
//!         _ => {}
//!     }
//! }
//! ```

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, TimeZone, Utc};
use voltage_iec104::{Cp56Time2a, Iec104Client, Iec104Event};

use async_trait::async_trait;

use crate::protocols::core::data::{DataBatch, DataPoint, Value};
use crate::protocols::core::diagnostics::AtomicDiagnostics;
use crate::protocols::core::error::{GatewayError, Result};
use crate::protocols::core::point::PointConfig;
use crate::protocols::core::traits::{
    ConnectionState, DataEvent, DataEventReceiver, DataEventSender, Diagnostics, PointFailure,
    PollResult, data_event_channel,
};
use crate::protocols::runtime::ChannelRuntime;
use aether_core::PointType;
use aether_domain::PointQuality;

mod config;

pub use config::{Iec104Address, Iec104ChannelConfig, Iec104ParamsConfig};
pub(crate) use config::{parse_point_mapping, parse_point_mapping_value};

/// IEC 104 channel adapter.
///
/// This struct wraps a `voltage_iec104::Iec104Client` and implements
/// the protocol layer's `ChannelRuntime` trait.
///
/// Note: This adapter follows the "protocol layer separated from storage" design.
/// The channel returns DataBatch via events; the service layer handles persistence.
pub struct Iec104Channel {
    config: Iec104ChannelConfig,
    client: Iec104Client,
    state: Arc<std::sync::RwLock<ConnectionState>>,
    diagnostics: Arc<AtomicDiagnostics>,
    /// Last interrogation timestamp (Unix millis, 0 = never)
    last_interrogation_ms: AtomicU64,
    /// Event sender for the unified channel task.
    event_tx: DataEventSender,
    /// Sole event receiver, taken once by the unified channel task.
    event_rx: Option<DataEventReceiver>,
    poll_task: Option<tokio::task::JoinHandle<()>>,
    /// Point ID -> index lookup for O(1) access
    point_index: HashMap<u32, usize>,
}

impl Iec104Channel {
    /// Create a new IEC 104 channel.
    pub fn new(config: Iec104ChannelConfig) -> Self {
        let client_config = config.to_client_config();
        let client = Iec104Client::new(client_config);
        let (event_tx, event_rx) = data_event_channel();

        // Build point ID -> index mapping for O(1) lookup
        let point_index: HashMap<u32, usize> = config
            .points
            .iter()
            .enumerate()
            .map(|(i, p)| (p.id, i))
            .collect();

        Self {
            config,
            client,
            state: Arc::new(std::sync::RwLock::new(ConnectionState::Disconnected)),
            diagnostics: Arc::new(AtomicDiagnostics::new()),
            last_interrogation_ms: AtomicU64::new(0),
            event_tx,
            event_rx: Some(event_rx),
            poll_task: None,
            point_index,
        }
    }

    /// Set connection state.
    fn set_state(&self, state: ConnectionState) {
        if let Ok(mut s) = self.state.write() {
            *s = state;
        }
    }

    /// Get connection state.
    fn get_state(&self) -> ConnectionState {
        self.state
            .read()
            .map(|s| *s)
            .unwrap_or(ConnectionState::Error)
    }

    /// Start data transfer (STARTDT).
    pub async fn start_data_transfer(&mut self) -> Result<()> {
        self.client
            .start_dt()
            .await
            .map_err(|e| GatewayError::Protocol(e.to_string()))
    }

    /// Stop data transfer (STOPDT).
    pub async fn stop_data_transfer(&mut self) -> Result<()> {
        self.client
            .stop_dt()
            .await
            .map_err(|e| GatewayError::Protocol(e.to_string()))
    }

    /// Send general interrogation command.
    pub async fn general_interrogation(&mut self) -> Result<()> {
        self.client
            .general_interrogation(self.config.common_address)
            .await
            .map_err(|e| GatewayError::Protocol(e.to_string()))?;

        // Record interrogation timestamp (lock-free)
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        self.last_interrogation_ms.store(now_ms, Ordering::Relaxed);
        Ok(())
    }

    /// Send counter interrogation command.
    ///
    /// Group 5 = request group 1 counter interrogation (general)
    pub async fn counter_interrogation(&mut self, group: u8) -> Result<()> {
        self.client
            .counter_interrogation(self.config.common_address, group)
            .await
            .map_err(|e| GatewayError::Protocol(e.to_string()))
    }

    /// Send clock synchronization command.
    pub async fn clock_sync(&mut self) -> Result<()> {
        let time = cp56time2a_now();
        self.client
            .clock_sync(self.config.common_address, time)
            .await
            .map_err(|e| GatewayError::Protocol(e.to_string()))
    }

    /// Poll for events (must be called periodically).
    pub async fn poll(&mut self) -> Result<()> {
        match self.client.poll().await {
            Ok(Some(event)) => {
                self.handle_iec104_event(event).await;
                Ok(())
            },
            Ok(None) => Ok(()),
            Err(e) => {
                let err_msg = e.to_string();
                self.record_error(err_msg.clone());
                Err(GatewayError::Protocol(err_msg))
            },
        }
    }

    /// Handle IEC 104 event.
    async fn handle_iec104_event(&self, event: Iec104Event) {
        match event {
            Iec104Event::Connected => {
                self.set_state(ConnectionState::Connected);
                let _ = self
                    .event_tx
                    .try_send(DataEvent::ConnectionChanged(ConnectionState::Connected));
            },
            Iec104Event::Disconnected => {
                self.set_state(ConnectionState::Disconnected);
                let _ = self
                    .event_tx
                    .try_send(DataEvent::ConnectionChanged(ConnectionState::Disconnected));
            },
            Iec104Event::DataTransferStarted => {
                // Data transfer is active
            },
            Iec104Event::DataTransferStopped => {
                // Data transfer stopped
            },
            Iec104Event::DataUpdate(points) => {
                let PollResult { data, failures } = self.convert_data_points(points);
                for failure in failures {
                    self.record_error(format!(
                        "IEC 104 point {} rejected: {}",
                        failure.point_id, failure.error
                    ));
                }
                if !data.is_empty() {
                    // Send event (service layer handles storage)
                    let _ = self.event_tx.try_send(DataEvent::DataUpdate(data));

                    // Update diagnostics (lock-free)
                    self.diagnostics.inc_read();
                }
            },
            Iec104Event::AsduReceived(_asdu) => {
                // Raw ASDU - usually for command responses
            },
            Iec104Event::CommandConfirm { ioa, success } => {
                // Command confirmation (lock-free)
                if success {
                    self.diagnostics.inc_write();
                } else {
                    self.diagnostics
                        .record_error(format!("Command failed for IOA {}", ioa));
                }
            },
            Iec104Event::InterrogationComplete { common_address: _ } => {
                // Interrogation finished
            },
            Iec104Event::Error(msg) => {
                self.record_error(msg.clone());
                let _ = self.event_tx.try_send(DataEvent::Error(msg));
            },
        }
    }

    /// Convert IEC 104 data points, preserving numeric samples when peers
    /// include indeterminate or non-finite values in the same update.
    fn convert_data_points(&self, points: Vec<voltage_iec104::DataPoint>) -> PollResult {
        let mut batch = DataBatch::with_capacity(points.len());
        let mut failures = Vec::new();

        for point in points {
            // Look up (point_id, point_type) from IOA, or use IOA with Telemetry as fallback
            let (point_id, point_type) = self
                .config
                .ioa_mapping
                .get(&point.ioa)
                .copied()
                .unwrap_or((point.ioa, PointType::Telemetry));

            let value = match convert_iec104_value(&point.value) {
                Ok(value) => value,
                Err(error) => {
                    failures.push(PointFailure::new(point_id, error));
                    continue;
                },
            };

            // Convert quality
            let quality = convert_iec104_quality(&point.quality);

            // Convert source timestamp
            let source_timestamp = point.timestamp.as_ref().and_then(cp56time2a_to_datetime);

            let dp = DataPoint {
                id: point_id,
                point_type,
                value,
                quality,
                timestamp: Utc::now(),
                source_timestamp,
            };

            batch.add(dp);
        }

        if failures.is_empty() {
            PollResult::success(batch)
        } else {
            PollResult::partial(batch, failures)
        }
    }

    /// Record an error (lock-free).
    fn record_error(&self, error: String) {
        self.diagnostics.record_error(error);
    }

    /// Find point config by ID (O(1) lookup).
    fn find_point(&self, id: u32) -> Option<&PointConfig<Iec104Address>> {
        self.point_index
            .get(&id)
            .map(|&idx| &self.config.points[idx])
    }

    fn name(&self) -> &'static str {
        "IEC 60870-5-104"
    }
}

/// Convert an IEC 104 value to the numeric live-acquisition representation.
fn convert_iec104_value(
    value: &voltage_iec104::DataValue,
) -> std::result::Result<Value, &'static str> {
    match value {
        voltage_iec104::DataValue::Single(v) => Ok(Value::Bool(*v)),
        voltage_iec104::DataValue::Double(dp) => {
            use voltage_iec104::DoublePointValue;
            match dp {
                DoublePointValue::Off => Ok(Value::Bool(false)),
                DoublePointValue::On => Ok(Value::Bool(true)),
                DoublePointValue::Indeterminate | DoublePointValue::IndeterminateOrFaulty => {
                    Err("IEC 104 double-point value is indeterminate")
                },
            }
        },
        voltage_iec104::DataValue::Normalized(v) if v.is_finite() => Ok(Value::Float(*v as f64)),
        voltage_iec104::DataValue::Float(v) if v.is_finite() => Ok(Value::Float(*v as f64)),
        voltage_iec104::DataValue::Normalized(_) | voltage_iec104::DataValue::Float(_) => {
            Err("IEC 104 floating-point value is not finite")
        },
        voltage_iec104::DataValue::Scaled(v) => Ok(Value::Integer(*v as i64)),
        voltage_iec104::DataValue::Counter(v) => Ok(Value::Integer(*v as i64)),
        voltage_iec104::DataValue::Bitstring(v) => Ok(Value::Integer(*v as i64)),
        voltage_iec104::DataValue::StepPosition(v) => Ok(Value::Integer(*v as i64)),
        voltage_iec104::DataValue::BinaryCounter { value, .. } => Ok(Value::Integer(*value as i64)),
    }
}

/// Convert Cp56Time2a to `DateTime<Utc>`.
fn cp56time2a_to_datetime(time: &Cp56Time2a) -> Option<DateTime<Utc>> {
    if time.invalid {
        return None;
    }

    // Year is stored as offset from 2000
    let year = 2000 + time.year as i32;
    let month = time.month as u32;
    let day = time.day as u32;
    let hour = time.hours as u32;
    let minute = time.minutes as u32;
    let second = (time.milliseconds / 1000) as u32;
    let millisecond = (time.milliseconds % 1000) as u32;

    Utc.with_ymd_and_hms(year, month, day, hour, minute, second)
        .single()
        .map(|dt| dt + chrono::Duration::milliseconds(millisecond as i64))
}

/// Create Cp56Time2a from current time.
fn cp56time2a_now() -> Cp56Time2a {
    use chrono::Datelike;
    use chrono::Timelike;

    let now = Utc::now();

    Cp56Time2a {
        milliseconds: now.second() as u16 * 1000 + now.timestamp_subsec_millis() as u16,
        minutes: now.minute() as u8,
        hours: now.hour() as u8,
        day: now.day() as u8,
        day_of_week: now.weekday().num_days_from_monday() as u8 + 1, // 1=Monday
        month: now.month() as u8,
        year: ((now.year() as u16).saturating_sub(2000) & 0x7F) as u8,
        invalid: false,
        summer_time: false,
    }
}

/// Convert IEC 104 Quality to Quality.
fn convert_iec104_quality(quality: &voltage_iec104::Quality) -> PointQuality {
    if quality.is_good() {
        PointQuality::Good
    } else if quality.invalid {
        PointQuality::Bad
    } else {
        PointQuality::Uncertain
    }
}

// ============================================================================
// HasMetadata Implementation
// ============================================================================

use crate::protocols::core::metadata::{
    DriverMetadata, HasMetadata, ParameterMetadata, ParameterType,
};

impl HasMetadata for Iec104Channel {
    #[allow(clippy::disallowed_methods)] // json! macro
    fn metadata() -> DriverMetadata {
        DriverMetadata {
            name: "iec104",
            display_name: "IEC 60870-5-104",
            description: "IEC 104 telecontrol protocol over TCP/IP for SCADA systems.",
            is_recommended: true,
            example_config: serde_json::json!({
                "address": "192.168.1.100:2404",
                "common_address": 1,
                "connect_timeout_ms": 10000,
                "t1_timeout_s": 15,
                "t2_timeout_s": 10,
                "t3_timeout_s": 20
            }),
            parameters: vec![
                ParameterMetadata::required(
                    "address",
                    "Server Address",
                    "IEC 104 server address in host:port format",
                    ParameterType::String,
                ),
                ParameterMetadata::optional(
                    "common_address",
                    "Common Address",
                    "ASDU common address (station address)",
                    ParameterType::Integer,
                    serde_json::json!(1),
                ),
                ParameterMetadata::optional(
                    "connect_timeout_ms",
                    "Connect Timeout (ms)",
                    "Connection timeout in milliseconds",
                    ParameterType::Integer,
                    serde_json::json!(10000),
                ),
                ParameterMetadata::optional(
                    "t1_timeout_s",
                    "T1 Timeout (s)",
                    "Send/receive APDU timeout in seconds",
                    ParameterType::Integer,
                    serde_json::json!(15),
                ),
                ParameterMetadata::optional(
                    "t2_timeout_s",
                    "T2 Timeout (s)",
                    "No data acknowledgement timeout in seconds",
                    ParameterType::Integer,
                    serde_json::json!(10),
                ),
                ParameterMetadata::optional(
                    "t3_timeout_s",
                    "T3 Timeout (s)",
                    "Test frame timeout in seconds",
                    ParameterType::Integer,
                    serde_json::json!(20),
                ),
            ],
        }
    }
}

#[async_trait]
impl ChannelRuntime for Iec104Channel {
    fn is_event_driven(&self) -> bool {
        true
    }

    async fn connect(&mut self) -> Result<()> {
        self.set_state(ConnectionState::Connecting);

        match self.client.connect().await {
            Ok(()) => {
                self.set_state(ConnectionState::Connected);
                Ok(())
            },
            Err(e) => {
                self.set_state(ConnectionState::Error);
                let err_msg = e.to_string();
                self.record_error(err_msg.clone());
                Err(GatewayError::Connection(err_msg))
            },
        }
    }

    async fn disconnect(&mut self) -> Result<()> {
        // Stop poll task if running
        if let Some(task) = self.poll_task.take() {
            task.abort();
        }

        // Stop data transfer first
        let _ = self.stop_data_transfer().await;

        // Disconnect
        match self.client.disconnect().await {
            Ok(()) => {
                self.set_state(ConnectionState::Disconnected);
                Ok(())
            },
            Err(e) => Err(GatewayError::Connection(e.to_string())),
        }
    }

    async fn poll_once(&mut self) -> PollResult {
        // IEC 104 is event-driven, so poll_once fetches any pending events
        // from the underlying client and converts them to a DataBatch.
        let event = match self.client.poll().await {
            Ok(ev) => ev,
            Err(_e) => {
                // Lock-free error recording
                self.diagnostics.add_error(1);
                // Return empty result with no failure tracking (connection-level error)
                return PollResult::success(DataBatch::new());
            },
        };

        let result = if let Some(voltage_iec104::Iec104Event::DataUpdate(points)) = event {
            self.convert_data_points(points)
        } else {
            PollResult::success(DataBatch::new())
        };

        if !result.data.is_empty() {
            // Lock-free read count increment
            self.diagnostics.inc_read();
        }

        result
    }

    async fn write_control(&mut self, commands: &[(u32, f64)]) -> Result<usize> {
        let mut written = 0;
        for &(id, value) in commands {
            let Some(point) = self.find_point(id) else {
                continue;
            };
            let ioa = point.address.ioa;
            if self
                .client
                .single_command(self.config.common_address, ioa, value != 0.0, false)
                .await
                .is_ok()
            {
                written += 1;
            }
        }
        self.diagnostics.add_write(written as u64);
        Ok(written)
    }

    async fn write_adjustment(&mut self, commands: &[(u32, f64)]) -> Result<usize> {
        let mut written = 0;
        for &(id, value) in commands {
            let Some(point) = self.find_point(id) else {
                continue;
            };
            let Ok(raw) = point.transform.reverse_apply(value) else {
                continue;
            };
            let ioa = point.address.ioa;
            if self
                .client
                .setpoint_float(self.config.common_address, ioa, raw as f32, false)
                .await
                .is_ok()
            {
                written += 1;
            }
        }
        self.diagnostics.add_write(written as u64);
        Ok(written)
    }

    fn take_event_receiver(&mut self) -> Option<DataEventReceiver> {
        self.event_rx.take()
    }

    async fn start_events(&mut self) -> Result<()> {
        // For IEC 104, start means starting data transfer and initial GI
        self.start_data_transfer().await?;
        self.general_interrogation().await?;
        Ok(())
    }

    async fn stop_events(&mut self) -> Result<()> {
        // Abort poll task if running
        if let Some(task) = self.poll_task.take() {
            task.abort();
        }
        self.stop_data_transfer().await
    }

    async fn diagnostics(&self) -> Result<Diagnostics> {
        let state = self.get_state();

        // Calculate seconds since last interrogation (lock-free)
        let last_interrogation_secs = {
            let ms = self.last_interrogation_ms.load(Ordering::Relaxed);
            if ms == 0 {
                None
            } else {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                Some((now_ms.saturating_sub(ms)) / 1000)
            }
        };

        Ok(Diagnostics {
            protocol: self.name().to_string(),
            connection_state: state,
            read_count: self.diagnostics.read_count(),
            write_count: self.diagnostics.write_count(),
            error_count: self.diagnostics.error_count(),
            last_error: self.diagnostics.last_error(),
            extra: serde_json::json!({
                "address": self.config.address,
                "common_address": self.config.common_address,
                "points": self.config.points.len(),
                "last_interrogation": last_interrogation_secs,
            }),
        })
    }

    fn connection_state(&self) -> ConnectionState {
        self.get_state()
    }
}

#[cfg(test)]
mod tests;
