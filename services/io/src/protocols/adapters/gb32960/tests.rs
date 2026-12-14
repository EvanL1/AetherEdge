use super::tcp_terminal_server::tests as support;
use super::*;
use crate::protocols::core::data::Value;
use crate::protocols::core::point::TransformConfig;
use crate::protocols::core::traits::DataEvent;
use anyhow::Context;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::time::{Duration, timeout};

const VIN: &str = "LTEST000000000001";

#[test]
fn point_projection_matches_the_shared_transform() -> anyhow::Result<()> {
    // Every adapter has to agree with TransformConfig bit for bit; a fused
    // multiply-add rounds once where the shared transform rounds twice, so
    // the same point read through two adapters would not compare equal.
    let (raw, scale, offset) = (0.1_f64, 0.1_f64, -0.01_f64);
    assert_ne!(
        raw.mul_add(scale, offset),
        TransformConfig::linear(scale, offset).apply(raw),
        "pick constants that actually distinguish the two formulas"
    );
    let points = vec![
        PointConfig::telemetry(
            3,
            Gb32960PointMapping {
                field: Gb32960Field::SpeedKmh,
                motor_index: None,
            },
        )
        .with_transform(TransformConfig::linear(scale, offset)),
    ];
    let values = HashMap::from([((Gb32960Field::SpeedKmh, None), raw)]);

    let batch = project_points(&points, &values, &AtomicDiagnostics::new());

    assert_eq!(
        batch.iter().next().context("point")?.value,
        Value::Float(TransformConfig::linear(scale, offset).apply(raw))
    );
    Ok(())
}

#[test]
fn one_unrepresentable_point_does_not_cost_the_rest_of_the_report() -> anyhow::Result<()> {
    // Failing the batch used to drop the vehicle's connection, so a single
    // misconfigured scale silently cost every other point on that vehicle.
    let point = |point_id, scale, offset| {
        PointConfig::telemetry(
            point_id,
            Gb32960PointMapping {
                field: Gb32960Field::SpeedKmh,
                motor_index: None,
            },
        )
        .with_transform(TransformConfig::linear(scale, offset))
    };
    let points = vec![point(1, f64::MAX, f64::MAX), point(2, 1.0, 0.0)];
    let values = HashMap::from([((Gb32960Field::SpeedKmh, None), 50.0)]);
    let diagnostics = AtomicDiagnostics::new();

    let batch = project_points(&points, &values, &diagnostics);

    let survivor = batch.iter().next().context("the healthy point survives")?;
    assert_eq!(survivor.id, 2);
    assert_eq!(survivor.value, Value::Float(50.0));
    assert_eq!(batch.len(), 1);
    assert_eq!(diagnostics.error_count(), 1);
    Ok(())
}

fn channel_on(bind: &str) -> Result<Gb32960Channel> {
    Gb32960Channel::new(
        Gb32960ParamsConfig {
            bind: bind.to_owned(),
            allowed_vins: vec![VIN.to_owned()],
        },
        1,
        vec![PointConfig::telemetry(
            7,
            Gb32960PointMapping {
                field: Gb32960Field::SpeedKmh,
                motor_index: None,
            },
        )],
    )
}

fn realtime_report() -> Vec<u8> {
    let mut report = vec![24, 1, 2, 3, 4, 5, 0x01];
    report.extend_from_slice(&[
        1, 2, 3, 0x01, 0xf4, 0, 0, 0x30, 0x39, 0x0e, 0x74, 0x27, 0x74, 80, 1, 4, 0, 100, 50, 1,
    ]);
    report
}

#[test]
fn frame_streaming_decoder_validates_bcc_and_preserves_remainder() -> anyhow::Result<()> {
    let frame = encode_frame(COMMAND_REALTIME, 0xfe, VIN, ENCRYPTION_NONE, &[1, 2, 3])?;
    let mut buffer = BytesMut::from(&[&[0x00][..], &frame[..], &frame[..10]].concat()[..]);
    let decoded = decode_next_frame(&mut buffer)?.context("frame")?;
    assert_eq!(decoded.vin, VIN);
    assert_eq!(decoded.data, [1, 2, 3]);
    assert_eq!(buffer.len(), 10);
    Ok(())
}

#[test]
fn vehicle_and_position_blocks_decode_engineering_units() -> anyhow::Result<()> {
    let mut data = realtime_report();
    data.extend_from_slice(&[0x05, 0, 0x06, 0x2f, 0x5e, 0x80, 0x01, 0xd7, 0x84, 0x00]);
    let values = decode_report(&data)?;
    assert_eq!(values[&(Gb32960Field::SpeedKmh, None)], 50.0);
    assert_eq!(values[&(Gb32960Field::MileageKm, None)], 1234.5);
    assert_eq!(values[&(Gb32960Field::TotalCurrentA, None)], 10.0);
    assert_eq!(values[&(Gb32960Field::Longitude, None)], 103.76768);
    assert_eq!(values[&(Gb32960Field::Latitude, None)], 30.901248);
    Ok(())
}

#[test]
fn motor_mapping_requires_an_index() {
    let mapping = serde_json::json!({"field": "drive_motor_speed_rpm"});
    assert!(parse_point_mapping(&mapping, PointType::Telemetry).is_err());
    let mapping = serde_json::json!({
        "field": "drive_motor_speed_rpm",
        "motor_index": 0
    });
    assert!(parse_point_mapping(&mapping, PointType::Telemetry).is_ok());
    assert!(parse_point_mapping(&mapping, PointType::Control).is_err());
}

#[test]
fn a_channel_accepts_exactly_one_vehicle() -> anyhow::Result<()> {
    // Points name a report field and nothing else, so two allow-listed
    // vehicles would write the same point IDs and the later report would
    // overwrite the earlier one with another vehicle's readings.
    let config = |vins: serde_json::Value| -> serde_json::Result<Gb32960ParamsConfig> {
        serde_json::from_value(serde_json::json!({ "allowed_vins": vins }))
    };

    let missing = config(serde_json::json!([]))?;
    assert_eq!(missing.bind, DEFAULT_BIND);
    assert!(missing.validate().is_err());

    config(serde_json::json!([VIN]))?.validate()?;

    let two = config(serde_json::json!([VIN, "LTEST000000000002"]))?;
    let error = two.validate().expect_err("two vehicles must be refused");
    assert!(
        error.to_string().contains("its own channel"),
        "the error must say what to do instead: {error}"
    );
    Ok(())
}

#[tokio::test]
async fn tcp_connection_projects_an_allow_listed_report_to_events() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let channel = channel_on("127.0.0.1:0")?;
    let (context, mut event_rx) = ServerContext::new(1);
    let cancellation = context.cancellation.clone();
    let diagnostics = Arc::clone(&context.diagnostics);
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        handle_connection(stream, channel.params, channel.points, Arc::new(context)).await
    });

    let mut client = TcpStream::connect(address).await?;
    let report = realtime_report();
    let frame = encode_frame(COMMAND_REALTIME, 0xfe, VIN, ENCRYPTION_NONE, &report)?;
    client.write_all(&frame).await?;

    let event = timeout(Duration::from_secs(1), event_rx.recv())
        .await?
        .context("event")?;
    let DataEvent::DataUpdate(batch) = event else {
        panic!("expected data event");
    };
    let point = batch.iter().next().context("point")?;
    assert_eq!(point.id, 7);
    assert_eq!(point.value, Value::Float(50.0));

    cancellation.cancel();
    drop(client);
    server.await??;
    assert_eq!(diagnostics.read_count(), 1);
    Ok(())
}

#[tokio::test]
async fn repeated_start_stop_preserves_diagnostics_and_event_receiver() -> anyhow::Result<()> {
    support::check_lifecycle(channel_on("127.0.0.1:0")?, "gb32960", "allowed_vin_count").await
}

#[tokio::test]
async fn connect_reclaims_the_port_its_own_listener_still_holds() -> anyhow::Result<()> {
    let bind = support::free_port().await?;
    let mut channel = channel_on(&bind)?;
    let mut events = support::reconnect(&mut channel).await?;

    // Rebinding is only half the job: the rebuilt server has to serve.
    let mut terminal = TcpStream::connect(&bind).await?;
    let frame = encode_frame(
        COMMAND_REALTIME,
        0xfe,
        VIN,
        ENCRYPTION_NONE,
        &realtime_report(),
    )?;
    terminal.write_all(&frame).await?;
    let batch = support::next_data_update(&mut events).await?;
    assert_eq!(
        batch.iter().next().context("point")?.value,
        Value::Float(50.0)
    );

    drop(terminal);
    channel.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn a_failed_bind_leaves_a_state_the_supervisor_will_retry() -> anyhow::Result<()> {
    support::check_bind_failure(channel_on).await
}

#[tokio::test]
async fn a_terminal_that_never_names_an_allowed_vin_loses_its_connection() -> anyhow::Result<()> {
    let bind = support::free_port().await?;
    let mut channel = channel_on(&bind)?;
    support::short_deadline(&mut channel.server);
    support::check_silent_peer(channel, &bind, "without reporting a VIN").await
}
