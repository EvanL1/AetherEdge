//! Construction of the protocol runtimes selected in the registry.
use super::*;

#[cfg(feature = "modbus")]
pub(super) mod modbus {
    use super::*;
    use crate::protocols::adapters::modbus::{ModbusChannel, ModbusChannelConfig};
    use aether_config::io::MAX_CHANNEL_TIMING_MS;

    fn required_string_parameter<'a>(
        parameters: &'a HashMap<String, Value>,
        parameter: &str,
    ) -> Result<&'a str> {
        parameters
            .get(parameter)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| IoError::config(format!("'{parameter}' must be a non-empty string")))
    }

    fn required_number<T: TryFrom<u64>>(
        parameters: &HashMap<String, Value>,
        parameter: &str,
    ) -> Result<T> {
        let value = parameters
            .get(parameter)
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .ok_or_else(|| IoError::config(format!("'{parameter}' must be a positive integer")))?;
        T::try_from(value).map_err(|_| {
            IoError::config(format!(
                "'{parameter}' exceeds the {} range",
                std::any::type_name::<T>()
            ))
        })
    }

    fn timing_parameter(
        parameters: &HashMap<String, Value>,
        parameter: &str,
    ) -> Result<Option<u64>> {
        let Some(value) = parameters.get(parameter) else {
            return Ok(None);
        };
        let value = value.as_u64().ok_or_else(|| {
            IoError::config(format!(
                "'{parameter}' must be a positive integer number of milliseconds"
            ))
        })?;
        if !(1..=MAX_CHANNEL_TIMING_MS).contains(&value) {
            return Err(IoError::config(format!(
                "'{parameter}' must be between 1 and {MAX_CHANNEL_TIMING_MS} milliseconds"
            )));
        }
        Ok(Some(value))
    }

    fn reject_unknown_parameters(config: &ChannelConfig, adapter_keys: &[&str]) -> Result<()> {
        if let Some(key) = config.parameters.keys().find(|key| {
            !adapter_keys.contains(&key.as_str()) && !RUNTIME_PARAMETER_KEYS.contains(&key.as_str())
        }) {
            return Err(IoError::config(format!(
                "unknown {} parameter '{key}'",
                config.protocol()
            )));
        }
        Ok(())
    }

    pub(in crate::protocols::factory) fn tcp(
        config: &ChannelConfig,
    ) -> Result<ModbusChannelConfig> {
        let host = required_string_parameter(&config.parameters, "host")?;
        let port: u16 = required_number(&config.parameters, "port")?;
        configure(
            config,
            ModbusChannelConfig::tcp(format!("{host}:{port}")),
            &["host", "port", "read_timeout_ms"],
        )
    }

    pub(in crate::protocols::factory) fn rtu(
        config: &ChannelConfig,
    ) -> Result<ModbusChannelConfig> {
        let device = required_string_parameter(&config.parameters, "device")?;
        let baud_rate = required_number(&config.parameters, "baud_rate")?;
        configure(
            config,
            ModbusChannelConfig::rtu(device, baud_rate),
            &["device", "baud_rate", "read_timeout_ms"],
        )
    }

    fn configure(
        config: &ChannelConfig,
        mut transport: ModbusChannelConfig,
        keys: &[&str],
    ) -> Result<ModbusChannelConfig> {
        if let Some(ms) = timing_parameter(&config.parameters, "read_timeout_ms")? {
            transport = transport.with_io_timeout(std::time::Duration::from_millis(ms));
        }
        reject_unknown_parameters(config, keys)?;
        Ok(transport)
    }

    pub(in crate::protocols::factory) fn build(
        config: &RuntimeChannelConfig,
        transport: ModbusChannelConfig,
    ) -> Result<Box<dyn ChannelRuntime>> {
        let points = crate::core::channels::converters::convert_to_modbus_point_configs(config)?;
        Ok(Box::new(ModbusChannel::new(
            transport.with_points(points),
            config.id(),
        )))
    }
}

#[cfg(any(
    feature = "dl645",
    feature = "cjt188",
    feature = "iec101",
    feature = "gb32960",
    feature = "jt808",
    feature = "bacnet",
    feature = "iec61850",
    all(feature = "j1939", target_os = "linux"),
    all(feature = "gpio", target_os = "linux"),
))]
fn runtime_mapping(point: &crate::core::config::Point) -> Result<Option<Value>> {
    let Some(raw_mapping) = point.protocol_mappings.as_deref() else {
        return Ok(None);
    };
    let mapping: Value = serde_json::from_str(raw_mapping)
        .map_err(|error| invalid_mapping(point.point_id, &error.to_string()))?;
    if mapping.is_null() || mapping.as_object().is_some_and(Map::is_empty) {
        Ok(None)
    } else {
        Ok(Some(mapping))
    }
}

#[cfg(any(
    feature = "dl645",
    feature = "cjt188",
    feature = "iec101",
    feature = "gb32960",
    feature = "jt808",
    all(feature = "j1939", target_os = "linux"),
    all(feature = "gpio", target_os = "linux"),
))]
fn reject_mapped_points<'a>(
    protocol: &str,
    point_type: PointType,
    points: impl Iterator<Item = &'a crate::core::config::Point>,
) -> Result<()> {
    for point in points {
        if runtime_mapping(point)?.is_some() {
            return Err(invalid_mapping(
                point.point_id,
                &format!("{protocol} does not support {point_type:?} mappings"),
            ));
        }
    }
    Ok(())
}

#[cfg(any(
    feature = "dl645",
    feature = "cjt188",
    feature = "iec101",
    feature = "gb32960",
    feature = "jt808",
    all(feature = "j1939", target_os = "linux"),
))]
fn reject_mapped_outputs(config: &RuntimeChannelConfig, protocol: &str) -> Result<()> {
    reject_mapped_points(
        protocol,
        PointType::Control,
        config.control_points.iter().map(|p| &p.base),
    )?;
    reject_mapped_points(
        protocol,
        PointType::Adjustment,
        config.adjustment_points.iter().map(|p| &p.base),
    )
}

#[cfg(feature = "mqtt")]
pub(super) fn build_mqtt(config: &RuntimeChannelConfig) -> Result<Box<dyn ChannelRuntime>> {
    use crate::protocols::adapters::mqtt::{MqttChannel, MqttParamsConfig};

    let parameters: MqttParamsConfig =
        decode_parameters(&config.channel_config().parameters, "MQTT")?;
    Ok(Box::new(MqttChannel::new(parameters, config)?))
}

#[cfg(feature = "http")]
pub(super) fn build_http(config: &RuntimeChannelConfig) -> Result<Box<dyn ChannelRuntime>> {
    use crate::protocols::adapters::http::{HttpChannel, HttpParamsConfig};

    let parameters: HttpParamsConfig =
        decode_parameters(&config.channel_config().parameters, "HTTP")?;
    Ok(Box::new(HttpChannel::new(parameters, config)?))
}

#[cfg(feature = "ble")]
pub(super) fn build_ble(config: &RuntimeChannelConfig) -> Result<Box<dyn ChannelRuntime>> {
    use crate::core::channels::converters::convert_to_ble_point_configs;
    use crate::protocols::adapters::ble::BleChannel;
    use crate::protocols::adapters::ble_config::BleParamsConfig;

    let parameters: BleParamsConfig =
        decode_parameters(&config.channel_config().parameters, "BLE")?;
    Ok(Box::new(BleChannel::new(
        parameters.into_config()?,
        config.id(),
        convert_to_ble_point_configs(config)?,
    )?))
}

#[cfg(feature = "zigbee")]
pub(super) fn build_zigbee(config: &RuntimeChannelConfig) -> Result<Box<dyn ChannelRuntime>> {
    use crate::core::channels::converters::convert_to_zigbee_point_configs;
    use crate::protocols::adapters::zigbee::ZigbeeChannel;
    use crate::protocols::adapters::zigbee_config::ZigbeeParamsConfig;

    let parameters: ZigbeeParamsConfig =
        decode_parameters(&config.channel_config().parameters, "Zigbee")?;
    Ok(Box::new(ZigbeeChannel::new(
        parameters.into_config()?,
        config.id(),
        convert_to_zigbee_point_configs(config)?,
    )?))
}

#[cfg(feature = "iec104")]
pub(super) fn build_iec104(config: &RuntimeChannelConfig) -> Result<Box<dyn ChannelRuntime>> {
    use crate::core::channels::converters::convert_to_iec104_point_configs;
    use crate::protocols::adapters::iec104::{Iec104Channel, Iec104ParamsConfig};

    let parameters: Iec104ParamsConfig =
        decode_parameters(&config.channel_config().parameters, "IEC 104")?;
    parameters.validate()?;
    Ok(Box::new(Iec104Channel::new(
        parameters
            .into_config()
            .with_points(convert_to_iec104_point_configs(config)?),
    )))
}

#[cfg(feature = "opcua")]
pub(super) fn build_opcua(config: &RuntimeChannelConfig) -> Result<Box<dyn ChannelRuntime>> {
    use crate::core::channels::converters::convert_to_opcua_point_configs;
    use crate::protocols::adapters::opcua::{OpcUaChannel, OpcUaParamsConfig};

    let parameters: OpcUaParamsConfig =
        decode_parameters(&config.channel_config().parameters, "OPC UA")?;
    parameters.validate()?;
    Ok(Box::new(OpcUaChannel::new(
        parameters
            .into_config()
            .with_points(convert_to_opcua_point_configs(config)?),
    )))
}

#[cfg(feature = "dl645")]
pub(super) fn build_dl645(config: &RuntimeChannelConfig) -> Result<Box<dyn ChannelRuntime>> {
    use crate::protocols::adapters::dl645::{Dl645Channel, Dl645ChannelParamsConfig};

    reject_mapped_points(
        "DL/T 645",
        PointType::Telemetry,
        config.telemetry_points.iter().map(|point| &point.base),
    )?;
    reject_mapped_points(
        "DL/T 645",
        PointType::Signal,
        config.signal_points.iter().map(|point| &point.base),
    )?;
    reject_mapped_outputs(config, "DL/T 645")?;
    let parameters: Dl645ChannelParamsConfig =
        decode_parameters(&config.channel_config().parameters, "DL/T 645")?;
    parameters.validate()?;
    Ok(Box::new(Dl645Channel::new(
        parameters.into_channel_config(),
        config.id(),
    )))
}

#[cfg(feature = "bacnet")]
pub(super) fn build_bacnet(config: &RuntimeChannelConfig) -> Result<Box<dyn ChannelRuntime>> {
    use crate::protocols::adapters::bacnet::{
        BacnetChannel, BacnetParamsConfig, BacnetPointConfig, parse_point_mapping,
    };

    let parameters: BacnetParamsConfig =
        decode_parameters(&config.channel_config().parameters, "BACnet/IP")?;
    parameters.validate()?;
    let mut points = Vec::with_capacity(config.point_count());

    for (point, kind, transform) in configured_points(config) {
        let mapping = runtime_mapping(point)?.ok_or_else(|| {
            let label = format!("{kind:?}").to_ascii_lowercase();
            invalid_mapping(
                point.point_id,
                &format!("BACnet {label} point requires a mapping"),
            )
        })?;
        if kind == PointType::Adjustment && transform.scale == 0.0 {
            return Err(invalid_mapping(
                point.point_id,
                "BACnet adjustment scale must not be zero",
            ));
        }
        points.push(BacnetPointConfig {
            point_id: point.point_id,
            point_type: kind,
            mapping: parse_point_mapping(&mapping, kind)?,
            scale: transform.scale,
            offset: transform.offset,
            reverse: kind != PointType::Telemetry && transform.reverse,
        });
    }
    Ok(Box::new(BacnetChannel::new(
        parameters,
        config.id(),
        points,
    )?))
}

#[cfg(any(
    feature = "cjt188",
    feature = "iec101",
    feature = "gb32960",
    feature = "jt808"
))]
pub(super) fn build_read_only<P: serde::de::DeserializeOwned, A, C: ChannelRuntime + 'static>(
    config: &RuntimeChannelConfig,
    protocol: &str,
    validate: fn(&P) -> crate::protocols::Result<()>,
    parse: fn(&Value, PointType) -> crate::protocols::Result<A>,
    create: fn(
        P,
        u32,
        Vec<crate::protocols::core::point::PointConfig<A>>,
    ) -> crate::protocols::Result<C>,
) -> Result<Box<dyn ChannelRuntime>> {
    use crate::protocols::core::point::{PointConfig, TransformConfig};
    reject_mapped_outputs(config, protocol)?;
    let parameters = decode_parameters(&config.channel_config().parameters, protocol)?;
    validate(&parameters)?;
    let required_mapping = |point: &crate::core::config::Point, kind: PointType| {
        let mapping = runtime_mapping(point)?.ok_or_else(|| {
            let label = if kind == PointType::Telemetry {
                "telemetry"
            } else {
                "signal"
            };
            invalid_mapping(
                point.point_id,
                &format!("{protocol} {label} point requires a mapping"),
            )
        })?;
        parse(&mapping, kind).map_err(IoError::from)
    };
    let mut points = Vec::with_capacity(config.telemetry_points.len() + config.signal_points.len());
    for point in &config.telemetry_points {
        let mapping = required_mapping(&point.base, PointType::Telemetry)?;
        points.push(
            PointConfig::telemetry(point.base.point_id, mapping)
                .with_transform(TransformConfig::linear(point.scale, point.offset)),
        );
    }
    for point in &config.signal_points {
        let mapping = required_mapping(&point.base, PointType::Signal)?;
        points.push(
            PointConfig::signal(point.base.point_id, mapping).with_transform(TransformConfig {
                reverse: point.reverse,
                ..Default::default()
            }),
        );
    }
    Ok(Box::new(create(parameters, config.id(), points)?))
}

#[cfg(all(feature = "can", target_os = "linux"))]
pub(super) fn build_can(config: &RuntimeChannelConfig) -> Result<Box<dyn ChannelRuntime>> {
    use crate::core::channels::converters::convert_to_can_point_configs;
    use crate::protocols::adapters::can::{CanChannelParamsConfig, CanClient};

    let parameters: CanChannelParamsConfig =
        decode_parameters(&config.channel_config().parameters, "CAN")?;
    parameters.validate()?;
    let mut client = CanClient::new(parameters.into_config());
    client.add_points(convert_to_can_point_configs(config)?)?;
    Ok(Box::new(client))
}

#[cfg(all(feature = "j1939", target_os = "linux"))]
pub(super) fn build_j1939(config: &RuntimeChannelConfig) -> Result<Box<dyn ChannelRuntime>> {
    use crate::protocols::adapters::can::{J1939Client, J1939Config, J1939PointConfig};
    use crate::protocols::core::point::TransformConfig;

    let parameters: J1939Config = decode_parameters(&config.channel_config().parameters, "J1939")?;
    parameters.validate()?;
    reject_mapped_outputs(config, "J1939")?;
    let mut points = Vec::with_capacity(config.telemetry_points.len() + config.signal_points.len());
    for point in &config.telemetry_points {
        let Some(mapping) = runtime_mapping(&point.base)? else {
            continue;
        };
        points.push(
            J1939PointConfig::from_mapping(
                point.base.point_id,
                PointType::Telemetry,
                &mapping,
                TransformConfig {
                    scale: point.scale,
                    offset: point.offset,
                    reverse: point.reverse,
                    ..TransformConfig::default()
                },
            )
            .map_err(|error| IoError::config(error.to_string()))?,
        );
    }
    for point in &config.signal_points {
        let Some(mapping) = runtime_mapping(&point.base)? else {
            continue;
        };
        points.push(
            J1939PointConfig::from_mapping(
                point.base.point_id,
                PointType::Signal,
                &mapping,
                TransformConfig {
                    reverse: point.reverse,
                    ..TransformConfig::default()
                },
            )
            .map_err(|error| IoError::config(error.to_string()))?,
        );
    }
    Ok(Box::new(J1939Client::new(parameters, points)?))
}

#[cfg(all(feature = "gpio", target_os = "linux"))]
pub(super) fn build_gpio(config: &RuntimeChannelConfig) -> Result<Box<dyn ChannelRuntime>> {
    use crate::protocols::adapters::gpio::{
        GpioChannel, GpioChannelConfig, GpioChannelParamsConfig, GpioDriverType, GpioPinConfig,
    };

    let parameters: GpioChannelParamsConfig =
        decode_parameters(&config.channel_config().parameters, "GPIO")?;
    parameters.validate()?;
    let GpioChannelParamsConfig {
        driver,
        gpio_chip,
        sysfs_base_path,
    } = parameters;
    let is_sysfs = driver.eq_ignore_ascii_case("sysfs");
    let driver = if is_sysfs {
        GpioDriverType::Sysfs {
            base_path: sysfs_base_path,
        }
    } else {
        GpioDriverType::Gpiod
    };
    let mut channel_config = GpioChannelConfig {
        driver,
        pins: Vec::new(),
    };
    reject_mapped_points(
        "GPIO",
        PointType::Telemetry,
        config.telemetry_points.iter().map(|point| &point.base),
    )?;
    reject_mapped_points(
        "GPIO",
        PointType::Adjustment,
        config.adjustment_points.iter().map(|point| &point.base),
    )?;
    let mut add_point = |point_type: PointType,
                         point_id: u32,
                         reverse: bool,
                         point: &crate::core::config::Point|
     -> Result<()> {
        let Some(mapping) = runtime_mapping(point)? else {
            return Ok(());
        };
        let gpio_number =
            crate::protocols::adapters::gpio::parse_point_mapping(&mapping, point_type)
                .map_err(|error| invalid_mapping(point_id, &error.to_string()))?
                .gpio_number;
        let pin = match (is_sysfs, point_type) {
            (true, PointType::Signal) => GpioPinConfig::digital_input_sysfs(gpio_number, point_id),
            (true, PointType::Control) => {
                GpioPinConfig::digital_output_sysfs(gpio_number, point_id)
            },
            (false, PointType::Signal) => {
                let mut pin =
                    GpioPinConfig::digital_input(gpio_chip.as_str(), gpio_number, point_id);
                pin.gpio_number = Some(gpio_number);
                pin
            },
            (false, PointType::Control) => {
                let mut pin =
                    GpioPinConfig::digital_output(gpio_chip.as_str(), gpio_number, point_id);
                pin.gpio_number = Some(gpio_number);
                pin
            },
            _ => return Err(invalid_mapping(point_id, "unsupported GPIO point type")),
        }
        .with_active_low(reverse);
        channel_config.pins.push(pin);
        Ok(())
    };

    for point in &config.signal_points {
        add_point(
            PointType::Signal,
            point.base.point_id,
            point.reverse,
            &point.base,
        )?;
    }
    for point in &config.control_points {
        add_point(
            PointType::Control,
            point.base.point_id,
            point.reverse,
            &point.base,
        )?;
    }
    Ok(Box::new(GpioChannel::new(channel_config, config.id())))
}

#[cfg(feature = "iec61850")]
pub(super) fn build_iec61850(config: &RuntimeChannelConfig) -> Result<Box<dyn ChannelRuntime>> {
    use crate::protocols::adapters::iec61850::{
        Iec61850Channel, Iec61850ParamsConfig, parse_point_mapping,
    };
    use crate::protocols::core::point::PointConfig;
    let parameters: Iec61850ParamsConfig =
        decode_parameters(&config.channel_config().parameters, "IEC 61850")?;
    parameters.validate()?;
    let mut points = Vec::with_capacity(config.point_count());
    for (point, kind, transform) in configured_points(config) {
        let Some(value) = runtime_mapping(point)? else {
            continue;
        };
        let address = parse_point_mapping(&value, kind)
            .map_err(|error| invalid_mapping(point.point_id, &error.to_string()))?;
        points.push(PointConfig::new(point.point_id, kind, address).with_transform(transform));
    }
    Ok(Box::new(Iec61850Channel::new(
        config.name(),
        &parameters,
        points,
    )))
}

#[cfg(any(feature = "iec61850", feature = "bacnet"))]
fn configured_points(
    config: &RuntimeChannelConfig,
) -> impl Iterator<
    Item = (
        &crate::core::config::Point,
        PointType,
        crate::protocols::core::point::TransformConfig,
    ),
> {
    use crate::protocols::core::point::TransformConfig;
    let telemetry = config.telemetry_points.iter().map(|p| {
        (
            &p.base,
            PointType::Telemetry,
            TransformConfig {
                reverse: p.reverse,
                ..TransformConfig::linear(p.scale, p.offset)
            },
        )
    });
    let signal = config.signal_points.iter().map(|p| {
        (
            &p.base,
            PointType::Signal,
            TransformConfig {
                reverse: p.reverse,
                ..Default::default()
            },
        )
    });
    let control = config.control_points.iter().map(|p| {
        (
            &p.base,
            PointType::Control,
            TransformConfig {
                reverse: p.reverse,
                ..Default::default()
            },
        )
    });
    let adjustment = config.adjustment_points.iter().map(|p| {
        (
            &p.base,
            PointType::Adjustment,
            TransformConfig::linear(p.scale, p.offset),
        )
    });
    telemetry.chain(signal).chain(control).chain(adjustment)
}
