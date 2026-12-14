use super::{GatewayError, PointConfig, Result};
use aether_config::io::MAX_CHANNEL_TIMING_MS;
use opcua::client::IdentityToken;
use opcua::crypto::SecurityPolicy;
use opcua::types::{Identifier, MessageSecurityMode, NodeId};
use std::collections::HashMap;
use std::time::Duration;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_SESSION_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// OPC UA node address owned by this adapter.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OpcUaAddress {
    pub node_id: String,
    #[serde(default)]
    pub namespace_index: u16,
}

impl OpcUaAddress {
    pub fn new(node_id: impl Into<String>, namespace_index: u16) -> Self {
        Self {
            node_id: node_id.into(),
            namespace_index,
        }
    }
}

/// Decode the persisted OPC UA point mapping owned by this adapter.
///
/// Accepted representations are a JSON address string, an object containing
/// `address`, or `{ "namespace_index": ..., "node_id": ... }`.
pub(crate) fn parse_point_mapping(mapping: &str) -> Result<OpcUaAddress> {
    let value: serde_json::Value = serde_json::from_str(mapping)
        .map_err(|error| GatewayError::Config(format!("invalid OPC UA point mapping: {error}")))?;
    parse_point_mapping_value(&value)
}

/// Decode an OPC UA point mapping from an already parsed JSON value.
pub(crate) fn parse_point_mapping_value(mapping: &serde_json::Value) -> Result<OpcUaAddress> {
    let values = match mapping {
        serde_json::Value::String(address) => return parse_point_address(address),
        serde_json::Value::Object(values) => values,
        _ => {
            return Err(GatewayError::Config(
                "OPC UA point mapping must be a string or object".to_string(),
            ));
        },
    };

    let allowed_fields = if values.contains_key("address") {
        &["address"][..]
    } else {
        &["namespace_index", "node_id"][..]
    };
    if let Some(field) = values
        .keys()
        .find(|field| !allowed_fields.contains(&field.as_str()))
    {
        return Err(GatewayError::Config(format!(
            "unknown OPC UA point mapping field '{field}'"
        )));
    }

    if let Some(address) = values.get("address") {
        let address = address.as_str().ok_or_else(|| {
            GatewayError::Config("OPC UA point 'address' must be a string".to_string())
        })?;
        return parse_point_address(address);
    }

    let node_id = values
        .get("node_id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            GatewayError::Config("OPC UA point mapping requires 'address' or 'node_id'".to_string())
        })?;
    if node_id.starts_with("ns=") {
        return parse_point_address(node_id);
    }
    let namespace_index = match values.get("namespace_index") {
        Some(value) => {
            let value = value.as_u64().ok_or_else(|| {
                GatewayError::Config("OPC UA 'namespace_index' must be a u16".to_string())
            })?;
            u16::try_from(value).map_err(|_| {
                GatewayError::Config("OPC UA 'namespace_index' exceeds u16".to_string())
            })?
        },
        None => 0,
    };
    validate_node_id(node_id)?;
    Ok(OpcUaAddress {
        node_id: node_id.to_owned(),
        namespace_index,
    })
}

fn parse_point_address(address: &str) -> Result<OpcUaAddress> {
    let (namespace_index, node_id) = if let Some(namespaced) = address.strip_prefix("ns=") {
        let (namespace, node_id) = namespaced.split_once(';').ok_or_else(|| {
            GatewayError::Config(format!(
                "invalid OPC UA address '{address}': expected 'ns=N;i=ID' or 'ns=N;s=Name'"
            ))
        })?;
        let namespace_index = namespace.parse::<u16>().map_err(|_| {
            GatewayError::Config(format!("invalid OPC UA namespace index: {namespace}"))
        })?;
        (namespace_index, node_id)
    } else {
        (0, address)
    };

    validate_node_id(node_id)?;

    Ok(OpcUaAddress {
        node_id: node_id.to_string(),
        namespace_index,
    })
}

fn validate_node_id(node_id: &str) -> Result<()> {
    if matches!(node_id.as_bytes(), [b'i' | b's' | b'g' | b'b', b'=', ..]) {
        return Ok(());
    }
    Err(GatewayError::Config(format!(
        "invalid OPC UA node ID '{node_id}': expected i=, s=, g=, or b="
    )))
}

/// OPC UA security policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpcUaSecurityPolicy {
    /// No security (development/testing only).
    #[default]
    None,
    /// Basic128Rsa15.
    Basic128Rsa15,
    /// Basic256.
    Basic256,
    /// Basic256Sha256.
    Basic256Sha256,
    /// Aes128Sha256RsaOaep.
    Aes128Sha256RsaOaep,
    /// Aes256Sha256RsaPss.
    Aes256Sha256RsaPss,
}

impl OpcUaSecurityPolicy {
    /// Get the security policy URI string.
    pub(super) fn to_uri(self) -> &'static str {
        match self {
            Self::None => SecurityPolicy::None.to_uri(),
            Self::Basic128Rsa15 => SecurityPolicy::Basic128Rsa15.to_uri(),
            Self::Basic256 => SecurityPolicy::Basic256.to_uri(),
            Self::Basic256Sha256 => SecurityPolicy::Basic256Sha256.to_uri(),
            Self::Aes128Sha256RsaOaep => SecurityPolicy::Aes128Sha256RsaOaep.to_uri(),
            Self::Aes256Sha256RsaPss => SecurityPolicy::Aes256Sha256RsaPss.to_uri(),
        }
    }
}

/// OPC UA message security mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpcUaMessageSecurityMode {
    /// No security.
    #[default]
    None,
    /// Sign only.
    Sign,
    /// Sign and encrypt.
    SignAndEncrypt,
}

impl OpcUaMessageSecurityMode {
    /// Convert to opcua MessageSecurityMode.
    pub(super) fn to_message_security_mode(self) -> MessageSecurityMode {
        match self {
            Self::None => MessageSecurityMode::None,
            Self::Sign => MessageSecurityMode::Sign,
            Self::SignAndEncrypt => MessageSecurityMode::SignAndEncrypt,
        }
    }
}

/// OPC UA identity/authentication configuration.
#[derive(Debug, Clone, Default)]
pub enum OpcUaIdentity {
    /// Anonymous authentication.
    #[default]
    Anonymous,
    /// Username/password authentication.
    UserName {
        /// Username.
        username: String,
        /// Password.
        password: String,
    },
}

impl OpcUaIdentity {
    /// Convert to opcua IdentityToken.
    pub(super) fn to_identity_token(&self) -> IdentityToken {
        match self {
            Self::Anonymous => IdentityToken::Anonymous,
            Self::UserName { username, password } => {
                IdentityToken::UserName(username.clone(), password.clone())
            },
        }
    }
}

/// Enforce the temporary boundary documented for RUSTSEC-2023-0071.
///
/// `async-opcua` currently brings in an RSA implementation with a known timing
/// side channel. The dependency is retained so anonymous, unsecured field
/// devices remain usable, but every path that would create or use RSA private
/// key material is rejected before the client is built.
pub(super) fn validate_dependency_exception(config: &OpcUaChannelConfig) -> Result<()> {
    if config.security_policy != OpcUaSecurityPolicy::None
        || config.message_security_mode != OpcUaMessageSecurityMode::None
    {
        return Err(GatewayError::Unsupported(
            "OPC UA signing and encryption are temporarily disabled because the upstream RSA \
             dependency is affected by RUSTSEC-2023-0071"
                .to_string(),
        ));
    }

    if !matches!(&config.identity, OpcUaIdentity::Anonymous) {
        return Err(GatewayError::Unsupported(
            "OPC UA username/password authentication is disabled while only unsecured \
             sessions are permitted; use anonymous access or a separately audited adapter"
                .to_string(),
        ));
    }

    Ok(())
}

/// Subscription configuration for OPC UA.
#[derive(Debug, Clone)]
pub struct SubscriptionConfig {
    /// Publishing interval in milliseconds.
    pub publishing_interval_ms: u64,

    /// Lifetime count (multiplier of publishing interval).
    pub lifetime_count: u32,

    /// Keep-alive count.
    pub keep_alive_count: u32,

    /// Maximum notifications per publish (0 = unlimited).
    pub max_notifications_per_publish: u32,

    /// Priority (0-255).
    pub priority: u8,

    /// Whether publishing is enabled.
    pub publishing_enabled: bool,
}

impl Default for SubscriptionConfig {
    fn default() -> Self {
        Self {
            publishing_interval_ms: 1000,
            lifetime_count: 30,
            keep_alive_count: 10,
            max_notifications_per_publish: 0,
            priority: 0,
            publishing_enabled: true,
        }
    }
}

/// Monitored item configuration.
#[derive(Debug, Clone)]
pub struct MonitoredItemConfig {
    /// Sampling interval in milliseconds (-1 = use subscription publishing interval).
    pub sampling_interval_ms: i64,

    /// Queue size for buffering values.
    pub queue_size: u32,

    /// Whether to discard oldest values when queue is full.
    pub discard_oldest: bool,

    /// Deadband for data change filtering (optional).
    pub deadband: Option<f64>,
}

impl Default for MonitoredItemConfig {
    fn default() -> Self {
        Self {
            sampling_interval_ms: -1,
            queue_size: 10,
            discard_oldest: true,
            deadband: None,
        }
    }
}

/// OPC UA channel configuration.
#[derive(Debug, Clone)]
pub struct OpcUaChannelConfig {
    /// Server endpoint URL (e.g., "opc.tcp://192.168.1.100:4840").
    pub endpoint_url: String,

    /// Application name.
    pub application_name: String,

    /// Application URI.
    pub application_uri: String,

    /// Security policy.
    pub security_policy: OpcUaSecurityPolicy,

    /// Message security mode.
    pub message_security_mode: OpcUaMessageSecurityMode,

    /// Identity/authentication.
    pub identity: OpcUaIdentity,

    /// Connection timeout.
    pub connect_timeout: Duration,

    /// Session timeout.
    pub session_timeout: Duration,

    /// Request timeout.
    pub request_timeout: Duration,

    /// Subscription configuration.
    pub subscription: SubscriptionConfig,

    /// Monitored item configuration.
    pub monitored_item: MonitoredItemConfig,

    /// Whether to automatically trust server certificates (development only).
    pub trust_server_certs: bool,

    /// Session retry limit.
    pub session_retry_limit: u32,

    /// PKI directory path (for certificate storage).
    pub pki_dir: Option<String>,

    /// Point configurations.
    pub points: Vec<PointConfig<OpcUaAddress>>,

    /// NodeID to point_id mapping (built from points).
    /// Split by identifier type for O(1) lookup without format! allocation.
    /// Numeric identifiers (i=123) are most common and get fastest lookup.
    numeric_mapping: HashMap<(u16, u32), u32>,
    /// String identifiers (s=Temperature)
    string_mapping: HashMap<(u16, String), u32>,
    /// Fallback for guid/bytestring identifiers (rarely used)
    other_mapping: HashMap<String, u32>,
    /// Point ID -> index lookup for O(1) access (mirrors iec104 pattern)
    point_index: HashMap<u32, usize>,
}

impl OpcUaChannelConfig {
    /// Create a new configuration with the given endpoint URL.
    pub fn new(endpoint_url: impl Into<String>) -> Self {
        Self {
            endpoint_url: endpoint_url.into(),
            application_name: "Aether OPC UA Client".to_string(),
            application_uri: "urn:aether:opcua:client".to_string(),
            security_policy: OpcUaSecurityPolicy::None,
            message_security_mode: OpcUaMessageSecurityMode::None,
            identity: OpcUaIdentity::Anonymous,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            session_timeout: DEFAULT_SESSION_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            subscription: SubscriptionConfig::default(),
            monitored_item: MonitoredItemConfig::default(),
            trust_server_certs: true,
            session_retry_limit: 3,
            pki_dir: None,
            points: Vec::new(),
            numeric_mapping: HashMap::new(),
            string_mapping: HashMap::new(),
            other_mapping: HashMap::new(),
            point_index: HashMap::new(),
        }
    }

    /// Set application name.
    pub fn with_application_name(mut self, name: impl Into<String>) -> Self {
        self.application_name = name.into();
        self
    }

    /// Set security policy and message security mode.
    pub fn with_security(
        mut self,
        policy: OpcUaSecurityPolicy,
        mode: OpcUaMessageSecurityMode,
    ) -> Self {
        self.security_policy = policy;
        self.message_security_mode = mode;
        self
    }

    /// Set username/password identity.
    pub fn with_user_identity(
        mut self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.identity = OpcUaIdentity::UserName {
            username: username.into(),
            password: password.into(),
        };
        self
    }

    /// Set connection timeout.
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Set session timeout.
    pub fn with_session_timeout(mut self, timeout: Duration) -> Self {
        self.session_timeout = timeout;
        self
    }

    /// Set subscription configuration.
    pub fn with_subscription(mut self, config: SubscriptionConfig) -> Self {
        self.subscription = config;
        self
    }

    /// Set monitored item configuration.
    pub fn with_monitored_item(mut self, config: MonitoredItemConfig) -> Self {
        self.monitored_item = config;
        self
    }

    /// Set whether to trust server certificates.
    pub fn with_trust_server_certs(mut self, trust: bool) -> Self {
        self.trust_server_certs = trust;
        self
    }

    /// Add point configurations.
    pub fn with_points(mut self, points: Vec<PointConfig<OpcUaAddress>>) -> Self {
        // Build NodeID mapping and point_index from point configs
        for (i, point) in points.iter().enumerate() {
            self.point_index.insert(point.id, i);
            let addr = &point.address;
            let ns = addr.namespace_index;
            let node_id = &addr.node_id;

            // Parse identifier type and store in appropriate map
            if let Some(num_str) = node_id.strip_prefix("i=") {
                // Numeric identifier (most common)
                if let Ok(num) = num_str.parse::<u32>() {
                    self.numeric_mapping.insert((ns, num), point.id);
                }
            } else if let Some(s) = node_id.strip_prefix("s=") {
                // String identifier
                self.string_mapping.insert((ns, s.to_string()), point.id);
            } else {
                // Guid or ByteString - use full key format
                let key = make_node_id_key(ns, node_id);
                self.other_mapping.insert(key, point.id);
            }
        }
        self.points = points;
        self
    }

    /// Find point config by ID (O(1) lookup).
    pub fn find_point_config(&self, point_id: u32) -> Option<&PointConfig<OpcUaAddress>> {
        self.point_index
            .get(&point_id)
            .map(|&idx| &self.points[idx])
    }

    /// Find point_id by NodeId directly (O(1) lookup without allocation for numeric IDs).
    ///
    /// This is the hot-path function called on every data change notification.
    /// Numeric identifiers (most common) use direct HashMap lookup without format!.
    pub fn find_point_id_by_node_id(&self, node_id: &NodeId) -> Option<u32> {
        let ns = node_id.namespace;
        match &node_id.identifier {
            Identifier::Numeric(n) => {
                // Most common case: O(1) lookup, no allocation
                self.numeric_mapping.get(&(ns, *n)).copied()
            },
            Identifier::String(s) => {
                // String lookup - need to convert UAString to String for HashMap key
                self.string_mapping
                    .get(&(ns, s.as_ref().to_string()))
                    .copied()
            },
            Identifier::Guid(g) => {
                // Rare: fallback to formatted key
                let key = format!("ns={};g={}", ns, g);
                self.other_mapping.get(&key).copied()
            },
            Identifier::ByteString(b) => {
                // Rare: fallback to formatted key
                let key = format!("ns={};b={:?}", ns, b.value.as_deref().unwrap_or(&[]));
                self.other_mapping.get(&key).copied()
            },
        }
    }
}

/// OPC UA channel parameters for JSON configuration.
///
/// This is a serde-friendly version of the configuration that can be
/// deserialized from JSON and converted to `OpcUaChannelConfig`.
///
/// # Example JSON
///
/// ```json
/// {
///     "endpoint_url": "opc.tcp://192.168.1.100:4840",
///     "username": "user",
///     "password": "pass",
///     "trust_server_certs": true
/// }
/// ```
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpcUaParamsConfig {
    /// OPC UA server endpoint URL
    pub endpoint_url: String,

    /// Application name (optional)
    #[serde(default = "default_app_name")]
    pub application_name: String,

    /// Username for authentication (optional, for username/password mode)
    #[serde(default)]
    pub username: Option<String>,

    /// Password for authentication (optional)
    #[serde(default)]
    pub password: Option<String>,

    /// Connection timeout in milliseconds
    #[serde(default = "default_opcua_connect_timeout")]
    pub connect_timeout_ms: u64,

    /// Session timeout in milliseconds
    #[serde(default = "default_session_timeout")]
    pub session_timeout_ms: u64,

    /// Whether to trust server certificates
    #[serde(default = "default_trust_certs")]
    pub trust_server_certs: bool,

    /// Publishing interval in milliseconds for subscription
    #[serde(default = "default_publishing_interval")]
    pub publishing_interval_ms: u64,

    /// Sampling interval in milliseconds for monitored items
    #[serde(default = "default_sampling_interval")]
    pub sampling_interval_ms: u64,
}

fn default_app_name() -> String {
    "Aether OPC UA Client".to_string()
}

fn default_opcua_connect_timeout() -> u64 {
    DEFAULT_CONNECT_TIMEOUT.as_millis() as u64
}

fn default_session_timeout() -> u64 {
    DEFAULT_SESSION_TIMEOUT.as_millis() as u64
}

fn default_trust_certs() -> bool {
    true
}

fn default_publishing_interval() -> u64 {
    1000
}

fn default_sampling_interval() -> u64 {
    500
}

impl OpcUaParamsConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        let endpoint = self.endpoint_url.trim();
        if endpoint
            .strip_prefix("opc.tcp://")
            .is_none_or(|authority| authority.trim_matches('/').is_empty())
        {
            return Err(GatewayError::Config(
                "OPC UA endpoint_url must be a nonblank opc.tcp:// URL".to_owned(),
            ));
        }
        if self.application_name.trim().is_empty() {
            return Err(GatewayError::Config(
                "OPC UA application_name must be nonblank".to_owned(),
            ));
        }
        match (&self.username, &self.password) {
            (None, None) => {},
            (Some(username), Some(password))
                if !username.trim().is_empty() && !password.is_empty() => {},
            _ => {
                return Err(GatewayError::Config(
                    "OPC UA username and password must be supplied together and nonblank"
                        .to_owned(),
                ));
            },
        }
        for (name, value) in [
            ("connect_timeout_ms", self.connect_timeout_ms),
            ("session_timeout_ms", self.session_timeout_ms),
            ("publishing_interval_ms", self.publishing_interval_ms),
            ("sampling_interval_ms", self.sampling_interval_ms),
        ] {
            if !(1..=MAX_CHANNEL_TIMING_MS).contains(&value) {
                return Err(GatewayError::Config(format!(
                    "OPC UA {name} must be between 1 and {MAX_CHANNEL_TIMING_MS}"
                )));
            }
        }
        Ok(())
    }

    /// Convert to OpcUaChannelConfig.
    ///
    /// Note: Points must be set separately via `with_points()`.
    pub fn into_config(self) -> OpcUaChannelConfig {
        let mut config = OpcUaChannelConfig::new(self.endpoint_url)
            .with_application_name(self.application_name)
            .with_connect_timeout(Duration::from_millis(self.connect_timeout_ms))
            .with_session_timeout(Duration::from_millis(self.session_timeout_ms))
            .with_trust_server_certs(self.trust_server_certs)
            .with_subscription(SubscriptionConfig {
                publishing_interval_ms: self.publishing_interval_ms,
                ..SubscriptionConfig::default()
            })
            .with_monitored_item(MonitoredItemConfig {
                sampling_interval_ms: self.sampling_interval_ms as i64,
                ..MonitoredItemConfig::default()
            });

        // Set identity based on username/password
        if let (Some(username), Some(password)) = (self.username, self.password) {
            config = config.with_user_identity(username, password);
        }

        config
    }
}

/// Create a key for NodeID mapping.
pub(super) fn make_node_id_key(namespace_index: u16, identifier: &str) -> String {
    format!("ns={};{}", namespace_index, identifier)
}
