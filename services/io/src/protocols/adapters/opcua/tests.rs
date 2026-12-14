use super::config::make_node_id_key;
use super::*;
use anyhow::Context;

#[test]
fn persisted_point_mapping_accepts_string_form() -> Result<()> {
    let address = parse_point_mapping(r#""ns=2;i=1234""#)?;

    assert_eq!(address.namespace_index, 2);
    assert_eq!(address.node_id, "i=1234");
    Ok(())
}

#[test]
fn persisted_point_mapping_accepts_object_forms_without_cloning_value() -> Result<()> {
    for mapping in [
        serde_json::json!({"address": "ns=2;i=1234"}),
        serde_json::json!({"namespace_index": 2, "node_id": "i=1234"}),
    ] {
        let address = parse_point_mapping_value(&mapping)?;
        assert_eq!(address.namespace_index, 2);
        assert_eq!(address.node_id, "i=1234");
    }
    Ok(())
}

#[test]
fn persisted_point_mapping_rejects_unknown_fields() {
    for mapping in [
        serde_json::json!({"address": "ns=2;i=1234", "attribute": 13}),
        serde_json::json!({
            "namespace_index": 2,
            "node_id": "i=1234",
            "attribute": 13
        }),
    ] {
        assert!(parse_point_mapping_value(&mapping).is_err());
    }
}

#[test]
fn persisted_point_mapping_rejects_malformed_values() {
    for mapping in [
        "null",
        r#"{"address":1}"#,
        r#"{"namespace_index":65536,"node_id":"i=1"}"#,
        r#"{"node_id":"invalid"}"#,
    ] {
        assert!(parse_point_mapping(mapping).is_err(), "{mapping}");
    }
}

#[test]
fn test_opcua_config() {
    let config = OpcUaChannelConfig::new("opc.tcp://localhost:4840")
        .with_security(
            OpcUaSecurityPolicy::Basic256Sha256,
            OpcUaMessageSecurityMode::SignAndEncrypt,
        )
        .with_user_identity("user", "pass");

    assert_eq!(config.endpoint_url, "opc.tcp://localhost:4840");
    assert_eq!(config.security_policy, OpcUaSecurityPolicy::Basic256Sha256);
    assert_eq!(
        config.message_security_mode,
        OpcUaMessageSecurityMode::SignAndEncrypt
    );
}

#[test]
fn opcua_dependency_exception_allows_only_anonymous_unsecured_sessions() {
    let safe = OpcUaChannelConfig::new("opc.tcp://localhost:4840");
    assert!(validate_dependency_exception(&safe).is_ok());

    let rsa_security = OpcUaChannelConfig::new("opc.tcp://localhost:4840").with_security(
        OpcUaSecurityPolicy::Basic256Sha256,
        OpcUaMessageSecurityMode::SignAndEncrypt,
    );
    assert!(validate_dependency_exception(&rsa_security).is_err());

    let credentials =
        OpcUaChannelConfig::new("opc.tcp://localhost:4840").with_user_identity("user", "password");
    assert!(validate_dependency_exception(&credentials).is_err());
}

#[test]
fn test_node_id_parsing() {
    let node_id = parse_node_id("i=1234", 2);
    assert_eq!(node_id.namespace, 2);

    let node_id = parse_node_id("s=Temperature", 2);
    assert_eq!(node_id.namespace, 2);

    let node_id = parse_node_id("Temperature", 2);
    assert_eq!(node_id.namespace, 2);
}

#[test]
fn test_variant_conversion() -> std::result::Result<(), &'static str> {
    let value = convert_variant_to_value(&Variant::Double(25.5))?;
    assert_eq!(value.as_f64(), Some(25.5));

    let value = convert_variant_to_value(&Variant::Boolean(true))?;
    assert_eq!(value.as_bool(), Some(true));

    let value = convert_variant_to_value(&Variant::Int32(100))?;
    assert_eq!(value.as_i64(), Some(100));
    Ok(())
}

#[test]
fn mixed_subscription_update_keeps_numeric_points_and_diagnoses_non_numeric_values()
-> anyhow::Result<()> {
    let config = OpcUaChannelConfig::new("opc.tcp://localhost:4840").with_points(
        (1..=6)
            .map(|id| PointConfig::telemetry(id, OpcUaAddress::new(format!("i={id}"), 2)))
            .collect(),
    );
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(4);
    let diagnostics = Arc::new(AtomicDiagnostics::new());
    let last_data_received_ms = Arc::new(AtomicU64::new(0));
    let items = [
        (
            NodeId::new(2, 1_u32),
            DataValue::value_only(Variant::Double(25.5)),
        ),
        (
            NodeId::new(2, 2_u32),
            DataValue::value_only(Variant::String(UAString::from("not numeric"))),
        ),
        (NodeId::new(2, 3_u32), DataValue::value_only(Variant::Empty)),
        (
            NodeId::new(2, 4_u32),
            DataValue::value_only(Variant::UInt64(u64::MAX)),
        ),
        (
            NodeId::new(2, 5_u32),
            DataValue::value_only(Variant::Double(f64::NAN)),
        ),
        (
            NodeId::new(2, 6_u32),
            DataValue::value_only(Variant::Boolean(true)),
        ),
    ];

    handle_data_change(
        &config,
        &items,
        &event_tx,
        &diagnostics,
        &last_data_received_ms,
    );

    let DataEvent::DataUpdate(batch) = event_rx.try_recv().context("numeric update emitted")?
    else {
        panic!("expected data update");
    };
    assert_eq!(batch.len(), 2);
    assert_eq!(
        batch.iter().map(|point| point.id).collect::<Vec<_>>(),
        vec![1, 6]
    );
    assert!(matches!(
        batch
            .iter()
            .find(|point| point.id == 6)
            .map(|point| &point.value),
        Some(Value::Bool(true))
    ));
    assert_eq!(diagnostics.error_count(), 4);
    assert_eq!(diagnostics.read_count(), 1);
    Ok(())
}

#[test]
fn test_quality_conversion() {
    let quality = convert_status_code_to_quality(StatusCode::Good);
    assert_eq!(quality, PointQuality::Good);

    let quality = convert_status_code_to_quality(StatusCode::BadNodeIdUnknown);
    assert_eq!(quality, PointQuality::Bad);
}

#[test]
fn test_channel_capabilities() {
    let config = OpcUaChannelConfig::new("opc.tcp://localhost:4840");
    let channel = OpcUaChannel::new(config);

    assert_eq!(channel.name(), "OPC UA");
}

#[test]
fn test_node_id_key() {
    let key = make_node_id_key(2, "s=Temperature");
    assert_eq!(key, "ns=2;s=Temperature");
}

#[tokio::test]
async fn disconnected_writes_keep_protocol_specific_results_and_counters() -> Result<()> {
    let config = OpcUaChannelConfig::new("opc.tcp://localhost:4840").with_points(vec![
        PointConfig::control(1, OpcUaAddress::new("i=1", 2)),
        PointConfig::adjustment(2, OpcUaAddress::new("i=1", 2)),
    ]);
    let mut channel = OpcUaChannel::new(config);
    assert_eq!(
        ChannelRuntime::write_control(&mut channel, &[(99, 1.0), (1, -1.0)]).await?,
        0
    );
    assert_eq!(
        ChannelRuntime::write_adjustment(&mut channel, &[(2, 3.5), (99, 0.0)]).await?,
        0
    );
    let stats = channel.diagnostics().await?;
    assert_eq!((stats.write_count, stats.error_count), (0, 0));
    Ok(())
}
