use super::*;
use std::collections::BTreeSet;
#[cfg(any(
    feature = "dl645",
    feature = "iec104",
    feature = "opcua",
    feature = "jt808",
    feature = "bacnet",
    feature = "modbus"
))]
fn config(protocol: &str, parameters: HashMap<String, Value>) -> ChannelConfig {
    use crate::core::config::{ChannelCore, ChannelLoggingConfig};
    ChannelConfig {
        core: ChannelCore {
            id: 1,
            name: format!("{protocol}-test"),
            description: None,
            protocol: protocol.to_owned(),
            enabled: true,
        },
        parameters,
        logging: ChannelLoggingConfig::default(),
    }
}

#[cfg(feature = "jt808")]
#[test]
fn read_only_factory_requires_input_mappings_and_rejects_mapped_outputs() -> anyhow::Result<()> {
    let factory = get_protocol_registry()
        .factory("jt808")
        .ok_or_else(|| anyhow::anyhow!("missing JT808"))?;

    let mut channel = RuntimeChannelConfig::from_base(config(
        "jt808",
        HashMap::from([(
            "auth_tokens".into(),
            serde_json::json!({"123456789012":"test"}),
        )]),
    ));
    let point = serde_json::json!({"point_id": 1, "signal_name": "location"});
    channel
        .telemetry_points
        .push(serde_json::from_value(point.clone())?);
    assert!(
        factory
            .build(&channel)
            .is_err_and(|e| e.to_string().contains("telemetry point requires a mapping"))
    );
    channel.telemetry_points[0].base.protocol_mappings = Some(r#"{"field":"latitude"}"#.into());
    channel
        .signal_points
        .push(serde_json::from_value(point.clone())?);
    assert!(
        factory
            .build(&channel)
            .is_err_and(|e| e.to_string().contains("signal point requires a mapping"))
    );
    channel.signal_points[0].base.protocol_mappings = Some(r#"{"field":"acc_on"}"#.into());
    assert!(factory.build(&channel).is_ok());
    channel.control_points.push(serde_json::from_value(point)?);
    channel.control_points[0].base.protocol_mappings = Some(r#"{"field":"acc_on"}"#.into());
    assert!(
        factory
            .build(&channel)
            .is_err_and(|e| e.to_string().contains("does not support Control"))
    );
    Ok(())
}

#[cfg(feature = "bacnet")]
#[test]
fn bacnet_build_rejects_zero_scale_and_missing_mappings() -> anyhow::Result<()> {
    let mut runtime = RuntimeChannelConfig::from_base(config(
        "bacnet_ip",
        HashMap::from([("host".into(), serde_json::json!("127.0.0.1"))]),
    ));
    let factory = get_protocol_registry()
        .factory("bacnet_ip")
        .ok_or_else(|| anyhow::anyhow!("missing BACnet"))?;
    runtime
        .adjustment_points
        .push(serde_json::from_value(serde_json::json!({
            "point_id":9, "signal_name":"setpoint"
        }))?);
    let rejected = |cfg: &RuntimeChannelConfig, expected: &str| {
        assert!(
            factory
                .build(cfg)
                .is_err_and(|e| e.to_string().contains(expected)),
            "{expected}"
        );
    };
    rejected(&runtime, "adjustment point requires a mapping");
    runtime.adjustment_points[0].base.protocol_mappings =
        Some(r#"{"object_type":1,"object_instance":2,"property_id":85}"#.into());
    runtime.adjustment_points[0].scale = 0.0;
    rejected(&runtime, "adjustment scale must not be zero");
    runtime.adjustment_points[0].scale = 2.0;
    factory.build(&runtime)?;
    Ok(())
}

#[cfg(feature = "modbus")]
#[test]
fn modbus_build_and_validation_enforce_the_same_transport_parameters() -> anyhow::Result<()> {
    for (protocol, key, endpoint, speed, limit) in [
        (
            "modbus_tcp",
            "host",
            "127.0.0.1",
            "port",
            u64::from(u16::MAX),
        ),
        (
            "modbus_rtu",
            "device",
            "/dev/test",
            "baud_rate",
            u64::from(u32::MAX),
        ),
    ] {
        let factory = get_protocol_registry()
            .factory(protocol)
            .ok_or_else(|| anyhow::anyhow!("missing {protocol}"))?;
        let base = HashMap::from([
            (key.into(), serde_json::json!(endpoint)),
            (speed.into(), serde_json::json!(limit)),
        ]);
        let valid = config(protocol, base.clone());
        factory.validate_channel(&valid)?;
        factory.build(&RuntimeChannelConfig::from_base(valid))?;
        for (field, value) in [
            (key, serde_json::json!(" ")),
            (speed, 0.into()),
            (speed, (limit + 1).into()),
            ("read_timeout_ms", 0.into()),
            ("unknown", 1.into()),
        ] {
            let mut params = base.clone();
            params.insert(field.into(), value);
            let invalid = config(protocol, params);
            assert!(
                factory.validate_channel(&invalid).is_err(),
                "{protocol} {field}"
            );
            assert!(
                factory
                    .build(&RuntimeChannelConfig::from_base(invalid))
                    .is_err(),
                "{protocol} {field}"
            );
        }
    }
    Ok(())
}

#[test]
fn canonical_ids_are_unique_and_resolve_exactly() {
    let registry = get_protocol_registry();
    let mut canonical = BTreeSet::new();
    for factory in &registry.factories {
        assert!(canonical.insert(factory.metadata.protocol_type));
        assert!(
            registry
                .factory(factory.metadata.protocol_type)
                .is_some_and(|entry| std::ptr::eq(entry, factory))
        );
    }
}

#[test]
fn every_factory_owns_all_runtime_callbacks() {
    for factory in &get_protocol_registry().factories {
        let _ = factory.validate_parameters;
        let _ = factory.validate_mapping;
        let _ = factory.build_runtime;
        assert!(!factory.metadata.drivers.is_empty());
    }
}

#[test]
fn every_driver_exposes_the_single_shared_runtime_policy_schema() {
    for factory in &get_protocol_registry().factories {
        for driver in &factory.metadata.drivers {
            let names = driver
                .parameters
                .iter()
                .map(|parameter| parameter.name)
                .collect::<Vec<_>>();
            let unique = names.iter().copied().collect::<BTreeSet<_>>();
            assert_eq!(
                unique.len(),
                names.len(),
                "{} contains duplicate parameter metadata",
                driver.name
            );
            for runtime_key in RUNTIME_PARAMETER_KEYS {
                assert!(
                    unique.contains(runtime_key),
                    "{} does not advertise shared runtime parameter {runtime_key}",
                    driver.name
                );
            }
            let poll = driver
                .parameters
                .iter()
                .find(|parameter| parameter.name == "poll_interval_ms");
            assert_eq!(
                poll.and_then(|p| p.default_value.as_ref())
                    .and_then(Value::as_u64),
                Some(factory.default_poll_interval_ms)
            );
        }
    }
}

#[cfg(any(feature = "dl645", feature = "iec104", feature = "opcua"))]
#[test]
fn semantic_channel_parameters_fail_closed_before_runtime_construction() -> anyhow::Result<()> {
    use serde_json::json;
    for (name, parameters) in [
        #[cfg(feature = "iec104")]
        ("iec104", json!({"address":""})),
        #[cfg(feature = "opcua")]
        ("opcua", json!({"endpoint_url":"","username":"operator"})),
        #[cfg(feature = "dl645")]
        (
            "dl645",
            json!({"meter_address":"not-a-meter","host":"127.0.0.1","device":"/dev/ttyUSB0"}),
        ),
    ] {
        let factory = get_protocol_registry()
            .factory(name)
            .ok_or_else(|| anyhow::anyhow!("missing {name}"))?;
        assert!(
            factory
                .validate_channel(&config(name, serde_json::from_value(parameters)?))
                .is_err(),
            "{name}"
        );
    }
    Ok(())
}
