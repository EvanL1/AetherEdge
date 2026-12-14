use super::{GatewayError, PointConfig, Result};
use aether_config::io::MAX_CHANNEL_TIMING_MS;
use aether_core::PointType;
use std::collections::HashMap;
use std::time::Duration;
use voltage_iec104::ClientConfig;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_T1_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_T2_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_T3_TIMEOUT: Duration = Duration::from_secs(20);

/// IEC 60870-5-104 information object address owned by this adapter.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Iec104Address {
    pub ioa: u32,
    pub type_id: u8,
}

impl Iec104Address {
    pub fn new(ioa: u32, type_id: u8) -> Self {
        Self { ioa, type_id }
    }
}

/// Decode the persisted IEC 104 point mapping owned by this adapter.
///
/// Accepted representations are a JSON address string, an object containing
/// `address`, or the structured `{ "ioa": ..., "type_id": ... }` form.
pub(crate) fn parse_point_mapping(mapping: &str) -> Result<Iec104Address> {
    let value: serde_json::Value = serde_json::from_str(mapping)
        .map_err(|error| GatewayError::Config(format!("invalid IEC 104 point mapping: {error}")))?;
    parse_point_mapping_value(&value)
}

/// Decode an IEC 104 point mapping from an already parsed JSON value.
pub(crate) fn parse_point_mapping_value(mapping: &serde_json::Value) -> Result<Iec104Address> {
    let values = match mapping {
        serde_json::Value::String(address) => return parse_point_address(address),
        serde_json::Value::Object(values) => values,
        _ => {
            return Err(GatewayError::Config(
                "IEC 104 point mapping must be a string or object".to_string(),
            ));
        },
    };

    let allowed_fields = if values.contains_key("address") {
        &["address"][..]
    } else {
        &["ioa", "type_id"][..]
    };
    if let Some(field) = values
        .keys()
        .find(|field| !allowed_fields.contains(&field.as_str()))
    {
        return Err(GatewayError::Config(format!(
            "unknown IEC 104 point mapping field '{field}'"
        )));
    }

    if let Some(address) = values.get("address") {
        let address = address.as_str().ok_or_else(|| {
            GatewayError::Config("IEC 104 point 'address' must be a string".to_string())
        })?;
        return parse_point_address(address);
    }

    let ioa = values
        .get("ioa")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| {
            GatewayError::Config(
                "IEC 104 point mapping requires 'address' or numeric 'ioa'".to_string(),
            )
        })?;
    let ioa = u32::try_from(ioa)
        .map_err(|_| GatewayError::Config("IEC 104 point 'ioa' exceeds u32".to_string()))?;
    let type_id = match values.get("type_id") {
        Some(value) => {
            let value = value.as_u64().ok_or_else(|| {
                GatewayError::Config("IEC 104 point 'type_id' must be a u8".to_string())
            })?;
            u8::try_from(value).map_err(|_| {
                GatewayError::Config("IEC 104 point 'type_id' exceeds u8".to_string())
            })?
        },
        None => 0,
    };

    Ok(Iec104Address::new(ioa, type_id))
}

fn parse_point_address(address: &str) -> Result<Iec104Address> {
    let (ioa, type_id) = address.split_once(':').unwrap_or((address, ""));
    let ioa = ioa.trim().parse::<u32>().map_err(|_| {
        GatewayError::Config(format!("invalid IEC 104 information object address: {ioa}"))
    })?;
    let type_id = if type_id.is_empty() {
        0
    } else {
        type_id.trim().parse::<u8>().map_err(|_| {
            GatewayError::Config(format!("invalid IEC 104 point type ID: {type_id}"))
        })?
    };
    Ok(Iec104Address::new(ioa, type_id))
}

/// IEC 104 channel configuration.
#[derive(Debug, Clone)]
pub struct Iec104ChannelConfig {
    /// Target address (e.g., "192.168.1.100:2404")
    pub address: String,

    /// Common address of ASDU (station address)
    pub common_address: u16,

    /// Connection timeout
    pub connect_timeout: Duration,

    /// T1 timeout (send/receive APDU)
    pub t1_timeout: Duration,

    /// T2 timeout (no data acknowledgement)
    pub t2_timeout: Duration,

    /// T3 timeout (test frame)
    pub t3_timeout: Duration,

    /// Max unconfirmed I-frames (K parameter)
    pub k: u16,

    /// Latest ack threshold (W parameter)
    pub w: u16,

    /// Point configurations (IOA to point mapping)
    pub points: Vec<PointConfig<Iec104Address>>,

    /// IOA to (point_id, point_type) mapping (built from points)
    pub(super) ioa_mapping: HashMap<u32, (u32, PointType)>,
}

impl Iec104ChannelConfig {
    /// Create a new configuration.
    pub fn new(address: impl Into<String>) -> Self {
        Self {
            address: address.into(),
            common_address: 1,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            t1_timeout: DEFAULT_T1_TIMEOUT,
            t2_timeout: DEFAULT_T2_TIMEOUT,
            t3_timeout: DEFAULT_T3_TIMEOUT,
            k: 12,
            w: 8,
            points: Vec::new(),
            ioa_mapping: HashMap::new(),
        }
    }

    /// Set common address.
    pub fn with_common_address(mut self, addr: u16) -> Self {
        self.common_address = addr;
        self
    }

    /// Set connection timeout.
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Set T1 timeout.
    pub fn with_t1_timeout(mut self, timeout: Duration) -> Self {
        self.t1_timeout = timeout;
        self
    }

    /// Set T2 timeout.
    pub fn with_t2_timeout(mut self, timeout: Duration) -> Self {
        self.t2_timeout = timeout;
        self
    }

    /// Set T3 timeout.
    pub fn with_t3_timeout(mut self, timeout: Duration) -> Self {
        self.t3_timeout = timeout;
        self
    }

    /// Add point configurations.
    pub fn with_points(mut self, points: Vec<PointConfig<Iec104Address>>) -> Self {
        // Build IOA mapping from point configs (includes point_type for DataPoint creation)
        for point in &points {
            self.ioa_mapping
                .insert(point.address.ioa, (point.id, point.point_type));
        }
        self.points = points;
        self
    }

    /// Build voltage_iec104 ClientConfig.
    pub(super) fn to_client_config(&self) -> ClientConfig {
        let mut config = ClientConfig::new(&self.address)
            .connect_timeout(self.connect_timeout)
            .t1_timeout(self.t1_timeout)
            .t2_timeout(self.t2_timeout)
            .t3_timeout(self.t3_timeout);
        config.k = self.k;
        config.w = self.w;
        config
    }
}

/// IEC 104 channel parameters for JSON configuration.
///
/// This is a serde-friendly version of the configuration that can be
/// deserialized from JSON and converted to `Iec104ChannelConfig`.
///
/// # Example JSON
///
/// ```json
/// {
///     "address": "192.168.1.100:2404",
///     "common_address": 1,
///     "connect_timeout_ms": 10000
/// }
/// ```
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Iec104ParamsConfig {
    /// Target address (e.g., "192.168.1.100:2404")
    pub address: String,

    /// Common address of ASDU (station address)
    #[serde(default = "default_common_address")]
    pub common_address: u16,

    /// Connection timeout in milliseconds
    #[serde(default = "default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,

    /// T1 timeout in seconds
    #[serde(default = "default_t1_timeout")]
    pub t1_timeout_s: u64,

    /// T2 timeout in seconds
    #[serde(default = "default_t2_timeout")]
    pub t2_timeout_s: u64,

    /// T3 timeout in seconds
    #[serde(default = "default_t3_timeout")]
    pub t3_timeout_s: u64,
}

fn default_common_address() -> u16 {
    1
}

fn default_connect_timeout_ms() -> u64 {
    DEFAULT_CONNECT_TIMEOUT.as_millis() as u64
}

fn default_t1_timeout() -> u64 {
    DEFAULT_T1_TIMEOUT.as_secs()
}

fn default_t2_timeout() -> u64 {
    DEFAULT_T2_TIMEOUT.as_secs()
}

fn default_t3_timeout() -> u64 {
    DEFAULT_T3_TIMEOUT.as_secs()
}

impl Iec104ParamsConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        let address = self.address.trim();
        let (host, port) = address
            .rsplit_once(':')
            .ok_or_else(|| GatewayError::Config("IEC 104 address must be host:port".to_owned()))?;
        if host.trim().is_empty() || port.parse::<u16>().ok().is_none_or(|port| port == 0) {
            return Err(GatewayError::Config(
                "IEC 104 address must contain a nonblank host and nonzero u16 port".to_owned(),
            ));
        }
        if self.common_address == 0 {
            return Err(GatewayError::Config(
                "IEC 104 common_address must be greater than zero".to_owned(),
            ));
        }
        if !(1..=MAX_CHANNEL_TIMING_MS).contains(&self.connect_timeout_ms) {
            return Err(GatewayError::Config(format!(
                "IEC 104 connect_timeout_ms must be between 1 and {MAX_CHANNEL_TIMING_MS}"
            )));
        }
        let max_timeout_seconds = MAX_CHANNEL_TIMING_MS / 1_000;
        for (name, value) in [
            ("t1_timeout_s", self.t1_timeout_s),
            ("t2_timeout_s", self.t2_timeout_s),
            ("t3_timeout_s", self.t3_timeout_s),
        ] {
            if !(1..=max_timeout_seconds).contains(&value) {
                return Err(GatewayError::Config(format!(
                    "IEC 104 {name} must be between 1 and {max_timeout_seconds}"
                )));
            }
        }
        if self.t2_timeout_s >= self.t1_timeout_s {
            return Err(GatewayError::Config(
                "IEC 104 t2_timeout_s must be less than t1_timeout_s".to_owned(),
            ));
        }
        Ok(())
    }

    /// Convert to Iec104ChannelConfig.
    ///
    /// Note: Points must be set separately via `with_points()`.
    pub fn into_config(self) -> Iec104ChannelConfig {
        Iec104ChannelConfig::new(self.address)
            .with_common_address(self.common_address)
            .with_connect_timeout(Duration::from_millis(self.connect_timeout_ms))
            .with_t1_timeout(Duration::from_secs(self.t1_timeout_s))
            .with_t2_timeout(Duration::from_secs(self.t2_timeout_s))
            .with_t3_timeout(Duration::from_secs(self.t3_timeout_s))
    }
}
