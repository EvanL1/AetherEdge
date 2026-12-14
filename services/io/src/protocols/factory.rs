//! Compile-time protocol composition for the IO service.
//!
//! This is the single registry for discovery metadata, channel parameter
//! validation, point-mapping validation, and runtime construction. Entries use
//! synchronous function pointers: protocol clients are compiled during channel
//! activation, while device/network I/O remains owned by the unified runtime
//! task.

use std::collections::HashMap;
use std::sync::LazyLock;

use aether_core::PointType;
use common::{ValidationLevel, ValidationResult};
use serde_json::{Map, Value};

use crate::core::channels::RuntimeChannelConfig;
use crate::core::channels::runtime_policy::{ChannelRuntimePolicy, RUNTIME_PARAMETER_KEYS};
use crate::core::config::ChannelConfig;
use crate::error::{IoError, Result};
use crate::protocols::core::metadata::{DriverMetadata, HasMetadata, ProtocolMetadata};
use crate::protocols::runtime::ChannelRuntime;

mod builders;

type ParameterValidator = fn(&ChannelConfig) -> Result<()>;
type MappingValidator = fn(PointType, u32, &Value) -> Result<()>;
type RuntimeBuilder = fn(&RuntimeChannelConfig) -> Result<Box<dyn ChannelRuntime>>;

/// One statically composed production protocol.
///
/// Function pointers avoid a second trait-object allocation. The only dynamic
/// object retained at runtime is the heterogeneous [`ChannelRuntime`] itself.
pub(crate) struct ProtocolFactory {
    metadata: ProtocolMetadata,
    default_poll_interval_ms: u64,
    numeric_mapping_fields: &'static [&'static str],
    validate_parameters: ParameterValidator,
    validate_mapping: MappingValidator,
    build_runtime: RuntimeBuilder,
}

impl ProtocolFactory {
    fn new(
        mut metadata: ProtocolMetadata,
        default_poll_interval_ms: u64,
        numeric_mapping_fields: &'static [&'static str],
        validate_parameters: ParameterValidator,
        validate_mapping: MappingValidator,
        build_runtime: RuntimeBuilder,
    ) -> Self {
        for driver in &mut metadata.drivers {
            driver
                .parameters
                .retain(|parameter| !RUNTIME_PARAMETER_KEYS.contains(&parameter.name));
            driver
                .parameters
                .extend(ChannelRuntimePolicy::parameter_metadata(
                    default_poll_interval_ms,
                ));
        }
        Self {
            metadata,
            default_poll_interval_ms,
            numeric_mapping_fields,
            validate_parameters,
            validate_mapping,
            build_runtime,
        }
    }

    pub(crate) fn metadata(&self) -> &ProtocolMetadata {
        &self.metadata
    }

    pub(crate) fn default_poll_interval_ms(&self) -> u64 {
        self.default_poll_interval_ms
    }

    pub(crate) fn numeric_mapping_fields(&self) -> &'static [&'static str] {
        self.numeric_mapping_fields
    }

    pub(crate) fn validate_channel(&self, config: &ChannelConfig) -> Result<()> {
        validate_common_channel(config)?;
        ChannelRuntimePolicy::compile(&config.parameters, self.default_poll_interval_ms)?;
        (self.validate_parameters)(config)
    }

    pub(crate) fn validate_point_mapping(
        &self,
        point_type: PointType,
        point_id: u32,
        mapping: &Value,
    ) -> Result<()> {
        if mapping.is_null() || mapping.as_object().is_some_and(Map::is_empty) {
            return Ok(());
        }
        (self.validate_mapping)(point_type, point_id, mapping)
    }

    pub(crate) fn build(&self, config: &RuntimeChannelConfig) -> Result<Box<dyn ChannelRuntime>> {
        // Startup/reconciliation may consume persisted state that did not pass
        // the current command boundary, so validation remains mandatory.
        validate_common_channel(config.channel_config())?;
        (self.build_runtime)(config)
    }
}

/// Registry of the exact protocol factories compiled into this IO binary.
pub struct ProtocolRegistry {
    factories: Vec<ProtocolFactory>,
}

impl ProtocolRegistry {
    /// Iterate discovery metadata without cloning it into a second registry.
    pub fn protocols(&self) -> impl ExactSizeIterator<Item = &ProtocolMetadata> {
        self.factories.iter().map(ProtocolFactory::metadata)
    }

    /// Resolve one exact protocol identifier advertised by the runtime manifest.
    #[must_use]
    pub fn resolve(&self, protocol: &str) -> Option<&ProtocolMetadata> {
        self.factory(protocol).map(ProtocolFactory::metadata)
    }

    pub(crate) fn factory(&self, protocol: &str) -> Option<&ProtocolFactory> {
        self.factories
            .iter()
            .find(|factory| factory.metadata.protocol_type == protocol)
    }
}

fn validate_common_channel(config: &ChannelConfig) -> Result<()> {
    let mut validation = ValidationResult::new(ValidationLevel::Schema);
    config.validate(&mut validation, 0);
    if validation.is_valid {
        Ok(())
    } else {
        Err(IoError::config(
            "channel parameters do not satisfy the runtime protocol schema",
        ))
    }
}

/// Strictly decode the adapter-owned part of a flat channel parameter object.
///
/// `MapDeserializer` borrows JSON values directly, avoiding the previous
/// `HashMap -> Value -> typed DTO` deep clone.
fn decode_parameters<T>(parameters: &HashMap<String, Value>, protocol: &str) -> Result<T>
where
    T: serde::de::DeserializeOwned,
{
    let entries = parameters
        .iter()
        .filter(|(key, _)| !RUNTIME_PARAMETER_KEYS.contains(&key.as_str()))
        .map(|(key, value)| (key.as_str(), value));
    let deserializer = serde::de::value::MapDeserializer::<_, serde_json::Error>::new(entries);
    T::deserialize(deserializer)
        .map_err(|error| IoError::config(format!("invalid {protocol} parameters: {error}")))
}

fn invalid_mapping(point_id: u32, reason: &str) -> IoError {
    IoError::config(format!(
        "point {point_id} mapping validation failed: {reason}"
    ))
}

fn validate_parameters<T: serde::de::DeserializeOwned>(
    config: &ChannelConfig,
    label: &str,
    check: fn(&T) -> crate::protocols::Result<()>,
) -> Result<()> {
    let params = decode_parameters(&config.parameters, label)?;
    check(&params).map_err(Into::into)
}

fn checked_mapping<T, E: std::fmt::Display>(
    id: u32,
    parsed: std::result::Result<T, E>,
) -> Result<()> {
    parsed
        .map(|_| ())
        .map_err(|error| invalid_mapping(id, &error.to_string()))
}

fn metadata(
    id: &'static str,
    display_name: &'static str,
    description: &'static str,
    driver: DriverMetadata,
) -> ProtocolMetadata {
    ProtocolMetadata {
        name: id,
        protocol_type: id,
        display_name,
        description,
        drivers: vec![driver],
        supports_points: true,
    }
}

fn build_registry() -> ProtocolRegistry {
    use crate::protocols::adapters::*;

    #[cfg(feature = "modbus")]
    const MODBUS_FIELDS: &[&str] = &[
        "slave_id",
        "function_code",
        "register_address",
        "bit_position",
    ];
    #[cfg(feature = "modbus")]
    let modbus_mapping: MappingValidator =
        |kind, id, value| checked_mapping(id, modbus_config::parse_point_mapping(kind, id, value));

    ProtocolRegistry {
        factories: vec![
            #[cfg(feature = "modbus")]
            ProtocolFactory::new(
                ProtocolMetadata {
                    name: "modbus",
                    display_name: "Modbus TCP",
                    description: "Industrial Modbus TCP protocol",
                    protocol_type: "modbus_tcp",
                    drivers: vec![modbus::ModbusChannel::tcp_metadata()],
                    supports_points: true,
                },
                1_000,
                MODBUS_FIELDS,
                |c| builders::modbus::tcp(c).map(drop),
                modbus_mapping,
                |c| builders::modbus::build(c, builders::modbus::tcp(c.channel_config())?),
            ),
            #[cfg(feature = "modbus")]
            ProtocolFactory::new(
                metadata(
                    "modbus_rtu",
                    "Modbus RTU",
                    "Industrial Modbus RTU protocol over a serial device",
                    modbus::ModbusChannel::rtu_metadata(),
                ),
                1_000,
                MODBUS_FIELDS,
                |c| builders::modbus::rtu(c).map(drop),
                modbus_mapping,
                |c| builders::modbus::build(c, builders::modbus::rtu(c.channel_config())?),
            ),
            #[cfg(all(feature = "gpio", target_os = "linux"))]
            ProtocolFactory::new(
                ProtocolMetadata {
                    name: "gpio",
                    display_name: "GPIO",
                    description: "Digital Input/Output via GPIO pins",
                    protocol_type: "di_do",
                    drivers: vec![gpio::GpiodDriver::metadata(), gpio::SysfsDriver::metadata()],
                    supports_points: true,
                },
                200,
                &["gpio_number"],
                |c| validate_parameters(c, "GPIO", gpio::GpioChannelParamsConfig::validate),
                |kind, id, value| checked_mapping(id, gpio::parse_point_mapping(value, kind)),
                builders::build_gpio,
            ),
            #[cfg(feature = "iec104")]
            ProtocolFactory::new(
                metadata(
                    "iec104",
                    "IEC 60870-5-104",
                    "IEC 104 telecontrol protocol over TCP/IP",
                    iec104::Iec104Channel::metadata(),
                ),
                100,
                &["ioa", "type_id"],
                |c| validate_parameters(c, "IEC 104", iec104::Iec104ParamsConfig::validate),
                |_, id, value| checked_mapping(id, iec104::parse_point_mapping_value(value)),
                builders::build_iec104,
            ),
            #[cfg(feature = "opcua")]
            ProtocolFactory::new(
                metadata(
                    "opcua",
                    "OPC UA",
                    "OPC UA client for industrial automation",
                    opcua::OpcUaChannel::metadata(),
                ),
                1_000,
                &["namespace_index"],
                |c| validate_parameters(c, "OPC UA", opcua::OpcUaParamsConfig::validate),
                |_, id, value| checked_mapping(id, opcua::parse_point_mapping_value(value)),
                builders::build_opcua,
            ),
            #[cfg(all(feature = "can", target_os = "linux"))]
            ProtocolFactory::new(
                metadata(
                    "can",
                    "CAN Bus",
                    "Controller Area Network (CAN) bus protocol",
                    can::CanClient::metadata(),
                ),
                200,
                &[
                    "can_id",
                    "start_bit",
                    "byte_offset",
                    "bit_position",
                    "bit_length",
                    "scale",
                    "offset",
                ],
                |c| validate_parameters(c, "CAN", can::CanChannelParamsConfig::validate),
                |kind, id, value| {
                    checked_mapping(id, can::config::parse_point_mapping(value, kind, id))
                },
                builders::build_can,
            ),
            #[cfg(all(feature = "j1939", target_os = "linux"))]
            ProtocolFactory::new(
                metadata(
                    "j1939",
                    "SAE J1939",
                    "SAE J1939 vehicle network protocol over CAN",
                    can::J1939Client::metadata(),
                ),
                1_000,
                &["spn", "active_raw_value"],
                |c| validate_parameters(c, "J1939", can::J1939Config::validate),
                |kind, id, value| {
                    checked_mapping(id, can::j1939::validate_point_mapping(kind, value))
                },
                builders::build_j1939,
            ),
            #[cfg(feature = "dl645")]
            ProtocolFactory::new(
                metadata(
                    "dl645",
                    "DL/T 645-2007",
                    "DL/T 645-2007 smart meter protocol",
                    dl645::Dl645Channel::metadata(),
                ),
                1_000,
                &[],
                |c| validate_parameters(c, "DL/T 645", dl645::Dl645ChannelParamsConfig::validate),
                |_, id, _| {
                    Err(invalid_mapping(
                        id,
                        "this protocol does not consume inline point mappings",
                    ))
                },
                builders::build_dl645,
            ),
            #[cfg(feature = "bacnet")]
            ProtocolFactory::new(
                ProtocolMetadata {
                    name: "bacnet",
                    display_name: "BACnet/IP",
                    description: "BACnet/IP building automation protocol over UDP",
                    protocol_type: "bacnet_ip",
                    drivers: vec![bacnet::BacnetChannel::metadata()],
                    supports_points: true,
                },
                1_000,
                &[
                    "object_type",
                    "object_instance",
                    "property_id",
                    "array_index",
                ],
                |c| validate_parameters(c, "BACnet/IP", bacnet::BacnetParamsConfig::validate),
                |kind, id, value| checked_mapping(id, bacnet::parse_point_mapping(value, kind)),
                builders::build_bacnet,
            ),
            #[cfg(feature = "cjt188")]
            ProtocolFactory::new(
                metadata(
                    "cjt188",
                    "CJ/T 188",
                    "CJ/T 188 household meter protocol over serial or TCP",
                    cjt188::Cjt188Channel::metadata(),
                ),
                5_000,
                &["data_id", "byte_offset", "byte_length"],
                |c| validate_parameters(c, "CJ/T 188", cjt188::Cjt188ParamsConfig::validate),
                |kind, id, value| checked_mapping(id, cjt188::parse_point_mapping(value, kind)),
                |c| {
                    builders::build_read_only(
                        c,
                        "CJ/T 188",
                        cjt188::Cjt188ParamsConfig::validate,
                        cjt188::parse_point_mapping,
                        cjt188::Cjt188Channel::new,
                    )
                },
            ),
            #[cfg(feature = "iec101")]
            ProtocolFactory::new(
                metadata(
                    "iec101",
                    "IEC 60870-5-101",
                    "IEC 101 unbalanced master over serial or TCP gateway",
                    iec101::Iec101Channel::metadata(),
                ),
                5_000,
                &["ioa", "type_id"],
                |c| validate_parameters(c, "IEC 101", iec101::Iec101ParamsConfig::validate),
                |kind, id, value| checked_mapping(id, iec101::parse_point_mapping(value, kind)),
                |c| {
                    builders::build_read_only(
                        c,
                        "IEC 101",
                        iec101::Iec101ParamsConfig::validate,
                        iec101::parse_point_mapping,
                        iec101::Iec101Channel::new,
                    )
                },
            ),
            #[cfg(feature = "gb32960")]
            ProtocolFactory::new(
                metadata(
                    "gb32960",
                    "GB/T 32960",
                    "GB/T 32960 vehicle telemetry terminal server",
                    gb32960::Gb32960Channel::metadata(),
                ),
                1_000,
                &["motor_index"],
                |c| validate_parameters(c, "GB/T 32960", gb32960::Gb32960ParamsConfig::validate),
                |kind, id, value| checked_mapping(id, gb32960::parse_point_mapping(value, kind)),
                |c| {
                    builders::build_read_only(
                        c,
                        "GB/T 32960",
                        gb32960::Gb32960ParamsConfig::validate,
                        gb32960::parse_point_mapping,
                        gb32960::Gb32960Channel::new,
                    )
                },
            ),
            #[cfg(feature = "jt808")]
            ProtocolFactory::new(
                metadata(
                    "jt808",
                    "JT/T 808",
                    "Authenticated JT/T 808 positioning terminal server",
                    jt808::Jt808Channel::metadata(),
                ),
                1_000,
                &[],
                |c| validate_parameters(c, "JT/T 808", jt808::Jt808ParamsConfig::validate),
                |kind, id, value| checked_mapping(id, jt808::parse_point_mapping(value, kind)),
                |c| {
                    builders::build_read_only(
                        c,
                        "JT/T 808",
                        jt808::Jt808ParamsConfig::validate,
                        jt808::parse_point_mapping,
                        jt808::Jt808Channel::new,
                    )
                },
            ),
            #[cfg(feature = "mqtt")]
            ProtocolFactory::new(
                metadata(
                    "mqtt",
                    "MQTT JSON",
                    "Event-driven MQTT subscriber with JSONPath point mappings",
                    mqtt::MqttChannel::metadata(),
                ),
                1_000,
                &[],
                |c| validate_parameters(c, "MQTT", mqtt::MqttParamsConfig::validate),
                |kind, id, value| {
                    checked_mapping(id, json_mapper::validate_point_mapping(kind, id, value))
                },
                builders::build_mqtt,
            ),
            #[cfg(feature = "http")]
            ProtocolFactory::new(
                metadata(
                    "http",
                    "HTTP JSON",
                    "Polling HTTP client with JSONPath point mappings",
                    http::HttpChannel::metadata(),
                ),
                5_000,
                &[],
                |c| validate_parameters(c, "HTTP", http::HttpParamsConfig::validate),
                |kind, id, value| {
                    checked_mapping(id, json_mapper::validate_point_mapping(kind, id, value))
                },
                builders::build_http,
            ),
            #[cfg(feature = "ble")]
            ProtocolFactory::new(
                metadata(
                    "ble",
                    "BLE GATT",
                    "Bluetooth Low Energy GATT client",
                    ble::BleChannel::metadata(),
                ),
                1_000,
                &[],
                |c| {
                    decode_parameters::<ble_config::BleParamsConfig>(&c.parameters, "BLE")?
                        .into_config()?;
                    Ok(())
                },
                |kind, id, value| checked_mapping(id, ble::validate_point_mapping(kind, value)),
                builders::build_ble,
            ),
            #[cfg(feature = "zigbee")]
            ProtocolFactory::new(
                metadata(
                    "zigbee",
                    "Zigbee",
                    "Zigbee protocol via TCP-connected coordinator gateway",
                    zigbee::ZigbeeChannel::metadata(),
                ),
                1_000,
                &[],
                |c| {
                    decode_parameters::<zigbee_config::ZigbeeParamsConfig>(
                        &c.parameters,
                        "Zigbee",
                    )?
                    .into_config()?;
                    Ok(())
                },
                |kind, id, value| checked_mapping(id, zigbee::validate_point_mapping(kind, value)),
                builders::build_zigbee,
            ),
            #[cfg(feature = "iec61850")]
            ProtocolFactory::new(
                metadata(
                    "iec61850",
                    "IEC 61850 MMS",
                    "IEC 61850 MMS client over TCP/ISO transport",
                    iec61850::Iec61850Channel::metadata(),
                ),
                1_000,
                &["ctrl_model"],
                |c| validate_parameters(c, "IEC 61850", iec61850::Iec61850ParamsConfig::validate),
                |kind, id, value| checked_mapping(id, iec61850::parse_point_mapping(value, kind)),
                builders::build_iec61850,
            ),
        ],
    }
}

static PROTOCOL_REGISTRY: LazyLock<ProtocolRegistry> = LazyLock::new(build_registry);

/// Return the exact static protocol composition for this binary.
#[must_use]
pub fn get_protocol_registry() -> &'static ProtocolRegistry {
    &PROTOCOL_REGISTRY
}

#[cfg(test)]
mod tests;
