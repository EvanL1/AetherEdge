use super::*;
use anyhow::Context;
use std::time::Duration;

#[test]
fn persisted_point_mapping_accepts_string_form() -> Result<()> {
    let address = parse_point_mapping(r#""1001:13""#)?;

    assert_eq!((address.ioa, address.type_id), (1001, 13));
    Ok(())
}

#[test]
fn persisted_point_mapping_accepts_object_forms_without_cloning_value() -> Result<()> {
    for (mapping, expected) in [
        (serde_json::json!({"address": "1001:13"}), (1001, 13)),
        (serde_json::json!({"ioa": 1001, "type_id": 13}), (1001, 13)),
    ] {
        let address = parse_point_mapping_value(&mapping)?;
        assert_eq!((address.ioa, address.type_id), expected);
    }
    Ok(())
}

#[test]
fn persisted_point_mapping_rejects_unknown_fields() {
    for mapping in [
        serde_json::json!({"address": "1001:13", "offset": 1}),
        serde_json::json!({"ioa": 1001, "type_id": 13, "offset": 1}),
    ] {
        assert!(parse_point_mapping_value(&mapping).is_err());
    }
}

#[test]
fn persisted_point_mapping_rejects_malformed_values() {
    for mapping in [
        "null",
        r#"{"address":1}"#,
        r#"{"ioa":4294967296}"#,
        r#"{"ioa":1,"type_id":256}"#,
    ] {
        assert!(parse_point_mapping(mapping).is_err(), "{mapping}");
    }
}

#[test]
fn test_iec104_channel_config() {
    let config = Iec104ChannelConfig::new("127.0.0.1:2404")
        .with_common_address(1)
        .with_connect_timeout(Duration::from_secs(10));

    assert_eq!(config.address, "127.0.0.1:2404");
    assert_eq!(config.common_address, 1);
    assert_eq!(config.connect_timeout, Duration::from_secs(10));
}

#[test]
fn test_iec104_channel_capabilities() {
    let config = Iec104ChannelConfig::new("127.0.0.1:2404");
    let channel = Iec104Channel::new(config);

    assert_eq!(channel.name(), "IEC 60870-5-104");
}

#[tokio::test]
async fn event_receiver_is_taken_once_and_receives_updates() -> anyhow::Result<()> {
    let mut channel = Iec104Channel::new(Iec104ChannelConfig::new("127.0.0.1:2404"));
    let mut receiver = channel
        .take_event_receiver()
        .context("event receiver available")?;
    assert!(channel.take_event_receiver().is_none());

    let sent = channel
        .event_tx
        .try_send(DataEvent::ConnectionChanged(ConnectionState::Connected));

    assert!(sent.is_ok());
    assert!(matches!(
        receiver.recv().await,
        Some(DataEvent::ConnectionChanged(ConnectionState::Connected))
    ));
    Ok(())
}

#[test]
fn test_convert_iec104_value() -> std::result::Result<(), &'static str> {
    assert_eq!(
        convert_iec104_value(&voltage_iec104::DataValue::Single(true))?,
        Value::Bool(true)
    );
    assert_eq!(
        convert_iec104_value(&voltage_iec104::DataValue::Float(23.5))?,
        Value::Float(23.5)
    );
    assert_eq!(
        convert_iec104_value(&voltage_iec104::DataValue::Scaled(100))?,
        Value::Integer(100)
    );
    Ok(())
}

#[test]
fn mixed_acquisition_keeps_numeric_points_and_reports_indeterminate_values() {
    use voltage_iec104::{DataPoint as Iec104DataPoint, DoublePointValue};

    let channel = Iec104Channel::new(Iec104ChannelConfig::new("127.0.0.1:2404"));
    let result = channel.convert_data_points(vec![
        Iec104DataPoint::new(10, voltage_iec104::DataValue::Float(23.5)),
        Iec104DataPoint::new(
            11,
            voltage_iec104::DataValue::Double(DoublePointValue::Indeterminate),
        ),
        Iec104DataPoint::new(12, voltage_iec104::DataValue::Single(true)),
        Iec104DataPoint::new(13, voltage_iec104::DataValue::Float(f32::NAN)),
    ]);

    assert_eq!(result.data.len(), 2);
    assert_eq!(
        result.data.iter().map(|point| point.id).collect::<Vec<_>>(),
        vec![10, 12]
    );
    assert_eq!(
        result
            .failures
            .iter()
            .map(|failure| failure.point_id)
            .collect::<Vec<_>>(),
        vec![11, 13]
    );
}

#[tokio::test]
async fn mixed_event_update_emits_numeric_points_and_records_rejected_point() -> anyhow::Result<()>
{
    use voltage_iec104::{DataPoint as Iec104DataPoint, DoublePointValue};

    let mut channel = Iec104Channel::new(Iec104ChannelConfig::new("127.0.0.1:2404"));
    let mut receiver = channel
        .take_event_receiver()
        .context("event receiver available")?;

    channel
        .handle_iec104_event(Iec104Event::DataUpdate(vec![
            Iec104DataPoint::new(10, voltage_iec104::DataValue::Scaled(100)),
            Iec104DataPoint::new(
                11,
                voltage_iec104::DataValue::Double(DoublePointValue::IndeterminateOrFaulty),
            ),
        ]))
        .await;

    let DataEvent::DataUpdate(batch) = receiver.recv().await.context("numeric update emitted")?
    else {
        panic!("expected data update");
    };
    assert_eq!(batch.len(), 1);
    assert_eq!(batch.iter().next().map(|point| point.id), Some(10));
    assert_eq!(channel.diagnostics.error_count(), 1);
    assert!(
        channel
            .diagnostics
            .last_error()
            .is_some_and(|error| error.contains("point 11 rejected"))
    );
    Ok(())
}

#[test]
fn test_cp56time2a_conversion() -> anyhow::Result<()> {
    let time = Cp56Time2a {
        milliseconds: 30500, // 30 seconds, 500 ms
        minutes: 15,
        hours: 10,
        day: 25,
        day_of_week: 3,
        month: 12,
        year: 24, // 2024
        invalid: false,
        summer_time: false,
    };

    let dt = cp56time2a_to_datetime(&time).context("valid timestamp fixture")?;
    assert_eq!(
        dt.format("%Y-%m-%d %H:%M:%S").to_string(),
        "2024-12-25 10:15:30"
    );
    Ok(())
}

#[tokio::test]
async fn disconnected_writes_keep_protocol_specific_results_and_counters() -> Result<()> {
    let config = Iec104ChannelConfig::new("127.0.0.1:2404").with_points(vec![
        PointConfig::control(1, Iec104Address::new(1, 45)),
        PointConfig::adjustment(2, Iec104Address::new(1, 45)),
    ]);
    let mut channel = Iec104Channel::new(config);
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
