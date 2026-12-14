//! OPC UA protocol adapter.
//!
//! This module provides the `OpcUaChannel` adapter that integrates
//! `async-opcua` with the protocol layer's `ChannelRuntime` trait.
//!
//! OPC UA supports both polling and subscription (event-driven) modes.
//! This adapter primarily uses the subscription mode for real-time data updates.
//!
//! # Example
//!
//! ```rust,ignore
//! use crate::protocols::prelude::*;
//! use crate::protocols::adapters::opcua::{OpcUaChannel, OpcUaChannelConfig, SubscriptionConfig};
//!
//! let config = OpcUaChannelConfig::new("opc.tcp://192.168.1.100:4840")
//!     .with_subscription(SubscriptionConfig::default())
//!     .with_points(points);
//!
//! let mut channel = OpcUaChannel::new(config);
//! channel.connect().await?;
//! let result = channel.poll_once().await;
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

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use opcua::client::{ClientBuilder, DataChangeCallback, MonitoredItem, Session};
use opcua::types::{
    AttributeId, DataValue, MonitoredItemCreateRequest, NodeId, StatusCode, TimestampsToReturn,
    UAString, UserTokenPolicy, Variant, WriteValue,
};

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

use config::validate_dependency_exception;
pub use config::{
    MonitoredItemConfig, OpcUaAddress, OpcUaChannelConfig, OpcUaIdentity, OpcUaMessageSecurityMode,
    OpcUaParamsConfig, OpcUaSecurityPolicy, SubscriptionConfig,
};
pub(crate) use config::{parse_point_mapping, parse_point_mapping_value};

/// OPC UA channel adapter.
///
/// This struct wraps an `async-opcua` client and implements
/// the protocol layer's `ChannelRuntime` trait.
///
/// Note: This adapter follows the "protocol layer separated from storage" design.
/// The channel emits DataEvent::DataUpdate events; the service layer handles persistence.
pub struct OpcUaChannel {
    /// Configuration.
    config: OpcUaChannelConfig,
    /// opcua session.
    session: Option<Arc<Session>>,
    /// Connection state.
    state: Arc<std::sync::RwLock<ConnectionState>>,
    /// Diagnostics (lock-free).
    diagnostics: Arc<AtomicDiagnostics>,
    /// OPC UA specific: Current subscription ID (0 = none).
    diag_subscription_id: AtomicU32,
    /// OPC UA specific: Number of monitored items.
    diag_monitored_items_count: AtomicUsize,
    /// OPC UA specific: Last data received timestamp (Unix millis, 0 = never).
    diag_last_data_received_ms: Arc<AtomicU64>,
    /// Event sender for the unified channel task.
    event_tx: DataEventSender,
    /// Sole event receiver, taken once by the unified channel task.
    event_rx: Option<DataEventReceiver>,
    /// Current subscription ID.
    subscription_id: Option<u32>,
}

impl OpcUaChannel {
    /// Create a new OPC UA channel.
    pub fn new(config: OpcUaChannelConfig) -> Self {
        let (event_tx, event_rx) = data_event_channel();

        Self {
            config,
            session: None,
            state: Arc::new(std::sync::RwLock::new(ConnectionState::Disconnected)),
            diagnostics: Arc::new(AtomicDiagnostics::new()),
            diag_subscription_id: AtomicU32::new(0),
            diag_monitored_items_count: AtomicUsize::new(0),
            diag_last_data_received_ms: Arc::new(AtomicU64::new(0)),
            event_tx,
            event_rx: Some(event_rx),
            subscription_id: None,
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

    /// Create subscription and add monitored items.
    pub async fn create_subscription(&mut self) -> Result<u32> {
        let session = self.session.as_ref().ok_or(GatewayError::NotConnected)?;

        let sub_config = &self.config.subscription;

        // Create subscription with data change callback
        // Use Arc to avoid cloning the entire config on each callback invocation
        let event_tx = self.event_tx.clone();
        let diagnostics = self.diagnostics.clone();
        let last_data_received_ms = self.diag_last_data_received_ms.clone();
        let config = Arc::new(self.config.clone()); // Clone once, wrap in Arc

        let subscription_id = session
            .create_subscription(
                Duration::from_millis(sub_config.publishing_interval_ms),
                sub_config.lifetime_count,
                sub_config.keep_alive_count,
                sub_config.max_notifications_per_publish,
                sub_config.priority,
                sub_config.publishing_enabled,
                DataChangeCallback::new(move |data_value: DataValue, item: &MonitoredItem| {
                    let node_id = item.item_to_monitor().node_id.clone();
                    let item_data = [(node_id, data_value)];

                    handle_data_change(
                        &config,
                        &item_data,
                        &event_tx,
                        &diagnostics,
                        &last_data_received_ms,
                    );
                }),
            )
            .await
            .map_err(|e| GatewayError::Protocol(format!("Failed to create subscription: {}", e)))?;

        self.subscription_id = Some(subscription_id);

        // Update diagnostics (lock-free)
        self.diag_subscription_id
            .store(subscription_id, Ordering::Relaxed);

        Ok(subscription_id)
    }

    /// Add monitored items to the subscription.
    pub async fn add_monitored_items(&mut self) -> Result<usize> {
        let session = self.session.as_ref().ok_or(GatewayError::NotConnected)?;

        let subscription_id = self
            .subscription_id
            .ok_or_else(|| GatewayError::Protocol("No active subscription".into()))?;

        // Build monitored item requests with pre-allocated capacity
        let mut items_to_create: Vec<MonitoredItemCreateRequest> =
            Vec::with_capacity(self.config.points.len());
        for point in &self.config.points {
            let node_id = parse_node_id(&point.address.node_id, point.address.namespace_index);
            items_to_create.push(node_id.into());
        }

        if items_to_create.is_empty() {
            return Ok(0);
        }

        let count = items_to_create.len();

        // Create monitored items
        session
            .create_monitored_items(subscription_id, TimestampsToReturn::Both, items_to_create)
            .await
            .map_err(|e| {
                GatewayError::Protocol(format!("Failed to create monitored items: {}", e))
            })?;

        // Update diagnostics (lock-free)
        self.diag_monitored_items_count
            .store(count, Ordering::Relaxed);

        Ok(count)
    }

    async fn write_points(&self, kind: PointType, commands: &[(u32, f64)]) -> Result<usize> {
        let Some(session) = &self.session else {
            return Ok(0);
        };
        let mut written = 0;
        for &(id, value) in commands {
            let Some(point) = self.config.find_point_config(id) else {
                continue;
            };
            let variant = if kind == PointType::Control {
                Variant::Boolean(point.transform.apply_bool(value != 0.0))
            } else {
                let Ok(raw) = point.transform.reverse_apply(value) else {
                    continue;
                };
                Variant::Double(raw)
            };
            let addr = &point.address;
            let write = WriteValue {
                node_id: parse_node_id(&addr.node_id, addr.namespace_index),
                attribute_id: AttributeId::Value as u32,
                index_range: UAString::null(),
                value: DataValue::new_now(variant),
            };
            if let Ok(statuses) = session.write(&[write]).await
                && statuses.first().is_some_and(|status| status.is_good())
            {
                written += 1;
            }
        }
        self.diagnostics.add_write(written as u64);
        Ok(written)
    }

    fn name(&self) -> &'static str {
        "OPC UA"
    }
}

// ==================== Helper Functions ====================

/// Parse NodeId from string.
fn parse_node_id(identifier: &str, namespace_index: u16) -> NodeId {
    // Support multiple formats:
    // - "i=1234" -> Numeric identifier
    // - "s=Temperature" -> String identifier
    // - Just a string -> String identifier

    if let Some(id_str) = identifier.strip_prefix("i=") {
        if let Ok(id) = id_str.parse::<u32>() {
            return NodeId::new(namespace_index, id);
        }
    } else if let Some(s_str) = identifier.strip_prefix("s=") {
        return NodeId::new(namespace_index, s_str.to_string());
    }

    // Default to string identifier
    NodeId::new(namespace_index, identifier.to_string())
}

/// Handle data change callback.
///
/// Processes OPC UA data change notifications and emits events.
/// The service layer (io) is responsible for persistence.
fn handle_data_change(
    config: &OpcUaChannelConfig,
    items: &[(NodeId, DataValue)],
    event_tx: &DataEventSender,
    diagnostics: &Arc<AtomicDiagnostics>,
    last_data_received_ms: &Arc<AtomicU64>,
) {
    let mut batch = DataBatch::new();

    for (node_id, data_value) in items {
        // Find mapped point_id directly from NodeId (O(1), no allocation for numeric IDs)
        let point_id = match config.find_point_id_by_node_id(node_id) {
            Some(id) => id,
            None => continue, // Skip unconfigured nodes
        };

        // Find point config (O(1) via point_index)
        let point_config = config.find_point_config(point_id);

        match convert_data_value_with_id(point_id, point_config, data_value) {
            Ok(point) => batch.add(point),
            Err(failure) => diagnostics.record_error(format!(
                "OPC UA point {} rejected: {}",
                failure.point_id, failure.error
            )),
        }
    }

    if batch.is_empty() {
        return;
    }

    // Queue the event; the service-layer channel task owns persistence.
    let _ = event_tx.try_send(DataEvent::DataUpdate(batch));

    // Update diagnostics (lock-free)
    diagnostics.inc_read();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    last_data_received_ms.store(now_ms, Ordering::Relaxed);
}

/// Convert DataValue to DataPoint with explicit ID.
fn convert_data_value_with_id(
    point_id: u32,
    config: Option<&PointConfig<OpcUaAddress>>,
    dv: &DataValue,
) -> std::result::Result<DataPoint, PointFailure> {
    let value = dv
        .value
        .as_ref()
        .ok_or_else(|| PointFailure::new(point_id, "OPC UA data value is null"))?;
    let converted_value =
        convert_variant_to_value(value).map_err(|error| PointFailure::new(point_id, error))?;

    // Convert quality
    let quality = dv
        .status
        .map(convert_status_code_to_quality)
        .unwrap_or(PointQuality::Good);

    // Get timestamp
    let timestamp = Utc::now();
    let source_timestamp = dv
        .source_timestamp
        .as_ref()
        .and_then(opcua_datetime_to_chrono);

    // Get point_type from config or default to Telemetry
    let point_type = config
        .map(|cfg| cfg.point_type)
        .unwrap_or(PointType::Telemetry);

    // Apply transform if config is available
    let final_value = match (config, converted_value) {
        (Some(cfg), Value::Float(value)) => Value::Float(cfg.transform.apply(value)),
        (Some(cfg), Value::Integer(value)) => Value::Float(cfg.transform.apply(value as f64)),
        (Some(cfg), Value::Bool(value)) => Value::Bool(cfg.transform.apply_bool(value)),
        (_, value) => value,
    };

    if matches!(final_value, Value::Float(value) if !value.is_finite()) {
        return Err(PointFailure::new(
            point_id,
            "OPC UA transformed value is not finite",
        ));
    }

    Ok(DataPoint {
        id: point_id,
        point_type,
        value: final_value,
        quality,
        timestamp,
        source_timestamp,
    })
}

/// Convert an OPC UA scalar to the numeric live-acquisition representation.
fn convert_variant_to_value(variant: &Variant) -> std::result::Result<Value, &'static str> {
    match variant {
        Variant::Boolean(v) => Ok(Value::Bool(*v)),
        Variant::SByte(v) => Ok(Value::Integer(*v as i64)),
        Variant::Byte(v) => Ok(Value::Integer(*v as i64)),
        Variant::Int16(v) => Ok(Value::Integer(*v as i64)),
        Variant::UInt16(v) => Ok(Value::Integer(*v as i64)),
        Variant::Int32(v) => Ok(Value::Integer(*v as i64)),
        Variant::UInt32(v) => Ok(Value::Integer(*v as i64)),
        Variant::Int64(v) => Ok(Value::Integer(*v)),
        Variant::UInt64(v) => i64::try_from(*v)
            .map(Value::Integer)
            .map_err(|_| "OPC UA UInt64 value exceeds the live-state integer range"),
        Variant::Float(v) if v.is_finite() => Ok(Value::Float(*v as f64)),
        Variant::Double(v) if v.is_finite() => Ok(Value::Float(*v)),
        Variant::Float(_) | Variant::Double(_) => Err("OPC UA floating-point value is not finite"),
        Variant::String(_) => Err("OPC UA string value is not supported for live acquisition"),
        Variant::Empty => Err("OPC UA data value is null"),
        _ => Err("OPC UA value type is not supported for live acquisition"),
    }
}

/// Convert OPC UA StatusCode to Quality.
fn convert_status_code_to_quality(status: StatusCode) -> PointQuality {
    if status.is_good() {
        PointQuality::Good
    } else if status.is_bad() {
        PointQuality::Bad
    } else {
        PointQuality::Uncertain
    }
}

/// Convert OPC UA DateTime to chrono DateTime.
fn opcua_datetime_to_chrono(dt: &opcua::types::DateTime) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp_millis(dt.as_chrono().timestamp_millis())
}

// ============================================================================
// HasMetadata Implementation
// ============================================================================

use crate::protocols::core::metadata::{
    DriverMetadata, HasMetadata, ParameterMetadata, ParameterType,
};

impl HasMetadata for OpcUaChannel {
    #[allow(clippy::disallowed_methods)] // json! macro
    fn metadata() -> DriverMetadata {
        DriverMetadata {
            name: "opcua",
            display_name: "OPC UA",
            description: "OPC UA client for industrial automation data exchange.",
            is_recommended: true,
            example_config: serde_json::json!({
                "endpoint_url": "opc.tcp://192.168.1.100:4840",
                "application_name": "Aether OPC UA Client",
                "username": "user",
                "password": "password",
                "trust_server_certs": true,
                "publishing_interval_ms": 1000,
                "sampling_interval_ms": 500
            }),
            parameters: vec![
                ParameterMetadata::required(
                    "endpoint_url",
                    "Endpoint URL",
                    "OPC UA server endpoint URL (opc.tcp://host:port)",
                    ParameterType::String,
                ),
                ParameterMetadata::optional(
                    "application_name",
                    "Application Name",
                    "Client application name for identification",
                    ParameterType::String,
                    serde_json::json!("Aether OPC UA Client"),
                ),
                ParameterMetadata::optional(
                    "username",
                    "Username",
                    "Username for authentication (if using username/password)",
                    ParameterType::String,
                    serde_json::Value::Null,
                ),
                ParameterMetadata::optional(
                    "password",
                    "Password",
                    "Password for authentication",
                    ParameterType::String,
                    serde_json::Value::Null,
                ),
                ParameterMetadata::optional(
                    "connect_timeout_ms",
                    "Connect Timeout (ms)",
                    "Connection timeout in milliseconds",
                    ParameterType::Integer,
                    serde_json::json!(30000),
                ),
                ParameterMetadata::optional(
                    "session_timeout_ms",
                    "Session Timeout (ms)",
                    "Session timeout in milliseconds",
                    ParameterType::Integer,
                    serde_json::json!(60000),
                ),
                ParameterMetadata::optional(
                    "trust_server_certs",
                    "Trust Server Certs",
                    "Auto-trust server certificates (for development)",
                    ParameterType::Boolean,
                    serde_json::json!(true),
                ),
                ParameterMetadata::optional(
                    "publishing_interval_ms",
                    "Publishing Interval (ms)",
                    "Subscription publishing interval in milliseconds",
                    ParameterType::Integer,
                    serde_json::json!(1000),
                ),
                ParameterMetadata::optional(
                    "sampling_interval_ms",
                    "Sampling Interval (ms)",
                    "Monitored item sampling interval in milliseconds",
                    ParameterType::Integer,
                    serde_json::json!(500),
                ),
            ],
        }
    }
}

#[async_trait]
impl ChannelRuntime for OpcUaChannel {
    fn is_event_driven(&self) -> bool {
        true
    }

    async fn connect(&mut self) -> Result<()> {
        validate_dependency_exception(&self.config)?;
        self.set_state(ConnectionState::Connecting);

        // Build client
        let mut builder = ClientBuilder::new()
            .application_name(&self.config.application_name)
            .application_uri(&self.config.application_uri)
            .session_retry_limit(self.config.session_retry_limit as i32)
            .create_sample_keypair(false);

        if self.config.trust_server_certs {
            builder = builder.trust_server_certs(true);
        }

        if let Some(pki_dir) = &self.config.pki_dir {
            builder = builder.pki_dir(pki_dir);
        }

        let mut client = builder
            .client()
            .map_err(|e| GatewayError::Config(e.join(", ")))?;

        // Prepare endpoint and identity
        let identity = self.config.identity.to_identity_token();
        let security_policy = self.config.security_policy.to_uri();
        let message_mode = self.config.message_security_mode.to_message_security_mode();

        // Connect to server
        let (session, event_loop) = client
            .connect_to_matching_endpoint(
                (
                    self.config.endpoint_url.as_str(),
                    security_policy,
                    message_mode,
                    UserTokenPolicy::anonymous(),
                ),
                identity,
            )
            .await
            .map_err(|e| {
                self.set_state(ConnectionState::Error);
                GatewayError::Connection(e.to_string())
            })?;

        // Wait for connection to be established
        session.wait_for_connection().await;

        self.session = Some(session);
        self.set_state(ConnectionState::Connected);

        // Spawn event loop in background
        let state = self.state.clone();
        let event_tx = self.event_tx.clone();
        tokio::spawn(async move {
            let _handle = event_loop.spawn();

            // Note: The spawned event loop will run until the session is closed.
            // When the connection is lost, the state will be updated via callbacks.
            // For now, we just keep running. In a production implementation,
            // we'd monitor the handle for completion.
            let _ = state;
            let _ = event_tx;
        });

        // Send connection event
        let _ = self
            .event_tx
            .try_send(DataEvent::ConnectionChanged(ConnectionState::Connected));

        Ok(())
    }

    async fn disconnect(&mut self) -> Result<()> {
        // Delete subscription
        if let (Some(session), Some(sub_id)) = (&self.session, self.subscription_id) {
            let _ = session.delete_subscription(sub_id).await;
        }

        // Disconnect session
        if let Some(session) = self.session.take() {
            let _ = session.disconnect().await;
        }

        self.subscription_id = None;
        self.set_state(ConnectionState::Disconnected);

        // Send disconnect event
        let _ = self
            .event_tx
            .try_send(DataEvent::ConnectionChanged(ConnectionState::Disconnected));

        Ok(())
    }

    async fn poll_once(&mut self) -> PollResult {
        // OPC UA is event-driven via subscriptions.
        // Data changes are received asynchronously through the subscription callback.
        // For poll_once, we check for any pending session events but typically
        // return an empty batch since real data comes through DataChange callbacks.
        //
        // In a true polling scenario, you would call session.poll() here,
        // but the OPC UA SDK handles this internally via async tasks.

        if !self.get_state().is_connected() {
            // Return empty result with no failure tracking (connection-level issue)
            return PollResult::success(DataBatch::new());
        }

        // Return empty batch - data comes through subscription callbacks
        PollResult::success(DataBatch::new())
    }

    async fn write_control(&mut self, commands: &[(u32, f64)]) -> Result<usize> {
        self.write_points(PointType::Control, commands).await
    }

    async fn write_adjustment(&mut self, commands: &[(u32, f64)]) -> Result<usize> {
        self.write_points(PointType::Adjustment, commands).await
    }

    fn take_event_receiver(&mut self) -> Option<DataEventReceiver> {
        self.event_rx.take()
    }

    async fn start_events(&mut self) -> Result<()> {
        // For OPC UA, start means creating a subscription with monitored items
        self.create_subscription().await?;
        self.add_monitored_items().await?;
        Ok(())
    }

    async fn stop_events(&mut self) -> Result<()> {
        // Delete subscription
        if let (Some(session), Some(sub_id)) = (&self.session, self.subscription_id.take()) {
            session
                .delete_subscription(sub_id)
                .await
                .map_err(|e| GatewayError::Protocol(e.to_string()))?;
        }

        // Clear diagnostics (lock-free)
        self.diag_subscription_id.store(0, Ordering::Relaxed);
        self.diag_monitored_items_count.store(0, Ordering::Relaxed);

        Ok(())
    }

    async fn diagnostics(&self) -> Result<Diagnostics> {
        let state = self.get_state();

        // Calculate last data received time (lock-free)
        let last_data_received_secs = {
            let ms = self.diag_last_data_received_ms.load(Ordering::Relaxed);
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

        // Get subscription ID (0 = none)
        let subscription_id = match self.diag_subscription_id.load(Ordering::Relaxed) {
            0 => None,
            id => Some(id),
        };

        Ok(Diagnostics {
            protocol: self.name().to_string(),
            connection_state: state,
            read_count: self.diagnostics.read_count(),
            write_count: self.diagnostics.write_count(),
            error_count: self.diagnostics.error_count(),
            last_error: self.diagnostics.last_error(),
            extra: serde_json::json!({
                "endpoint_url": self.config.endpoint_url,
                "application_name": self.config.application_name,
                "security_policy": format!("{:?}", self.config.security_policy),
                "subscription_id": subscription_id,
                "monitored_items_count": self.diag_monitored_items_count.load(Ordering::Relaxed),
                "points_configured": self.config.points.len(),
                "last_data_received_secs_ago": last_data_received_secs,
            }),
        })
    }

    fn connection_state(&self) -> ConnectionState {
        self.get_state()
    }
}

#[cfg(test)]
mod tests;
