use super::tcp_terminal_server::tests as support;
use super::*;
use crate::protocols::core::data::Value;
use crate::protocols::core::point::TransformConfig;
use crate::protocols::core::traits::DataEvent;
use anyhow::Context;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::time::{Duration, timeout};

#[test]
fn token_comparison_examines_every_configured_byte() {
    // Constant time is not observable from a test; what is testable is that
    // the comparison still answers correctly at both ends of the token and
    // on a length mismatch.
    let expected = b"provisioned-token";
    assert!(tokens_match(expected, expected));
    assert!(!tokens_match(b"Xrovisioned-token", expected));
    assert!(!tokens_match(b"provisioned-tokeX", expected));
    assert!(!tokens_match(b"provisioned-toke", expected));
    assert!(!tokens_match(b"provisioned-tokenX", expected));
    assert!(!tokens_match(b"", expected));
}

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
            Jt808PointMapping {
                field: Jt808Field::SpeedKmh,
            },
        )
        .with_transform(TransformConfig::linear(scale, offset)),
    ];
    let values = HashMap::from([(Jt808Field::SpeedKmh, raw)]);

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
            Jt808PointMapping {
                field: Jt808Field::SpeedKmh,
            },
        )
        .with_transform(TransformConfig::linear(scale, offset))
    };
    let points = vec![point(1, f64::MAX, f64::MAX), point(2, 1.0, 0.0)];
    let values = HashMap::from([(Jt808Field::SpeedKmh, 88.6)]);
    let diagnostics = AtomicDiagnostics::new();

    let batch = project_points(&points, &values, &diagnostics);

    let survivor = batch.iter().next().context("the healthy point survives")?;
    assert_eq!(survivor.id, 2);
    assert_eq!(survivor.value, Value::Float(88.6));
    assert_eq!(batch.len(), 1);
    assert_eq!(diagnostics.error_count(), 1);
    Ok(())
}

#[tokio::test]
async fn a_terminal_that_guesses_a_token_is_answered_once_and_closed() -> anyhow::Result<()> {
    // An unconfigured terminal id is already dropped on sight. Leaving the
    // socket open after a bad token made a known id the one thing on this
    // server that answers guesses for as long as the peer cares to ask.
    let bind = support::free_port().await?;
    let mut channel = channel_on(&bind)?;
    channel.connect().await?;
    channel.start_events().await?;

    let identity = auth_header();
    let mut terminal = TcpStream::connect(&bind).await?;
    let guess = encode_message(MSG_AUTHENTICATE, &identity, 1, b"wrong-token")?;
    terminal.write_all(&guess).await?;

    let mut answer = Vec::new();
    timeout(Duration::from_secs(5), terminal.read_to_end(&mut answer)).await??;

    let decoded = unescape(&answer[1..answer.len() - 1])?;
    let response = decode_message(&decoded)?;
    assert_eq!(response.header.message_id, MSG_PLATFORM_GENERAL_RESPONSE);
    assert_eq!(
        response.body.last(),
        Some(&RESULT_FAILURE),
        "the terminal still learns why it was refused"
    );
    assert!(
        channel
            .diagnostics()
            .await?
            .last_error
            .is_some_and(|error| error.contains("incorrect token")),
        "a token guess must be visible to an operator"
    );

    channel.disconnect().await?;
    Ok(())
}

fn channel_on(bind: &str) -> Result<Jt808Channel> {
    Jt808Channel::new(
        Jt808ParamsConfig {
            bind: bind.to_owned(),
            auth_tokens: HashMap::from([(
                "013800138000".to_owned(),
                "provisioned-token".to_owned(),
            )]),
        },
        1,
        vec![PointConfig::telemetry(
            8,
            Jt808PointMapping {
                field: Jt808Field::SpeedKmh,
            },
        )],
    )
}

fn location_body() -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&0_u32.to_be_bytes());
    body.extend_from_slice(&3_u32.to_be_bytes());
    body.extend_from_slice(&30_901_248_u32.to_be_bytes());
    body.extend_from_slice(&103_767_680_u32.to_be_bytes());
    body.extend_from_slice(&500_u16.to_be_bytes());
    body.extend_from_slice(&886_u16.to_be_bytes());
    body.extend_from_slice(&123_u16.to_be_bytes());
    // BCD collection time; a location report is 28 bytes before extensions.
    body.extend_from_slice(&[0x24, 1, 2, 3, 4, 5]);
    body
}

/// Authenticates over `bind` and reports one location, returning the socket
/// so the caller keeps the connection open.
async fn report_one_location(bind: &str) -> anyhow::Result<TcpStream> {
    let identity = auth_header();
    let mut terminal = TcpStream::connect(bind).await?;
    let authentication = encode_message(MSG_AUTHENTICATE, &identity, 1, b"provisioned-token")?;
    terminal.write_all(&authentication).await?;
    let location = encode_message(MSG_LOCATION, &identity, 2, &location_body())?;
    terminal.write_all(&location).await?;
    Ok(terminal)
}

fn auth_header() -> Jt808Header {
    Jt808Header {
        message_id: MSG_AUTHENTICATE,
        sequence: 1,
        ..header(None)
    }
}

fn header(version: Option<u8>) -> Jt808Header {
    Jt808Header {
        message_id: MSG_LOCATION,
        terminal_id: if version.is_some() {
            "00000000138001380000".to_owned()
        } else {
            "013800138000".to_owned()
        },
        sequence: 7,
        version,
        encrypted: 0,
        subpackaged: false,
    }
}

#[test]
fn registration_response_never_carries_the_configured_token() -> anyhow::Result<()> {
    // A terminal id arrives BCD-decoded off the wire and is a printed,
    // often sequential SIM-style number. Returning the token here would
    // let any peer that names a configured id collect the credential and
    // then pass the authentication gate, making that gate ornamental.
    let mut header = header(None);
    header.message_id = MSG_REGISTER;
    header.sequence = 0x0007;
    let frame = encode_register_response(&header, 0x0011, RESULT_SUCCESS)?;
    let token = b"super-secret-token";

    assert!(
        frame
            .windows(token.len())
            .all(|window| window != token.as_slice()),
        "registration response must not embed a credential"
    );
    let message = decode_message(&frame[1..frame.len() - 1])?;
    assert_eq!(message.body, [0x00, 0x07, RESULT_SUCCESS]);
    Ok(())
}

#[test]
fn escaped_2013_message_round_trips() -> anyhow::Result<()> {
    let framed = encode_message(MSG_HEARTBEAT, &header(None), 7, &[0x7e, 0x7d])?;
    let mut buffer = BytesMut::from(framed.as_slice());
    let message = decode_next_message(&mut buffer)?.context("message")?;
    assert_eq!(message.header.terminal_id, "013800138000");
    assert_eq!(message.body, [0x7e, 0x7d]);
    assert!(buffer.is_empty());
    Ok(())
}

#[test]
fn versioned_header_round_trips_with_twenty_digit_terminal() -> anyhow::Result<()> {
    let framed = encode_message(MSG_HEARTBEAT, &header(Some(1)), 9, &[])?;
    let mut buffer = BytesMut::from(framed.as_slice());
    let message = decode_next_message(&mut buffer)?.context("message")?;
    assert_eq!(message.header.version, Some(1));
    assert_eq!(message.header.terminal_id, "00000000138001380000");
    Ok(())
}

#[test]
fn location_and_extensions_decode_engineering_units() -> anyhow::Result<()> {
    let mut body = location_body();
    body[..4].copy_from_slice(&1_u32.to_be_bytes());
    body.extend_from_slice(&[0x01, 4]);
    body.extend_from_slice(&12_345_u32.to_be_bytes());
    body.extend_from_slice(&[0x06, 2]);
    body.extend_from_slice(&(-55_i16).to_be_bytes());
    let values = decode_location(&body)?;
    assert_eq!(values[&Jt808Field::Latitude], 30.901248);
    assert_eq!(values[&Jt808Field::Longitude], 103.76768);
    assert_eq!(values[&Jt808Field::SpeedKmh], 88.6);
    assert_eq!(values[&Jt808Field::MileageKm], 1234.5);
    assert_eq!(values[&Jt808Field::TemperatureC], -5.5);
    assert_eq!(values[&Jt808Field::AccOn], 1.0);
    assert_eq!(values[&Jt808Field::Positioned], 1.0);
    Ok(())
}

#[test]
fn a_channel_accepts_exactly_one_terminal() -> anyhow::Result<()> {
    // Points name a location field and nothing else, so two configured
    // terminals would write the same point IDs and the later report would
    // overwrite the earlier one with another vehicle's readings.
    let config = |tokens: serde_json::Value| -> serde_json::Result<Jt808ParamsConfig> {
        serde_json::from_value(serde_json::json!({ "auth_tokens": tokens }))
    };

    let missing = config(serde_json::json!({}))?;
    assert_eq!(missing.bind, DEFAULT_BIND);
    assert!(missing.validate().is_err());

    config(serde_json::json!({"013800138000": "provisioned-token"}))?.validate()?;

    let two = config(serde_json::json!({
        "013800138000": "provisioned-token",
        "013800138001": "another-token"
    }))?;
    let error = two.validate().expect_err("two terminals must be refused");
    assert!(
        error.to_string().contains("its own channel"),
        "the error must say what to do instead: {error}"
    );
    Ok(())
}

#[tokio::test]
async fn authenticated_tcp_terminal_emits_location_events() -> anyhow::Result<()> {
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

    let client = report_one_location(&address.to_string()).await?;
    let event = timeout(Duration::from_secs(1), event_rx.recv())
        .await?
        .context("event")?;
    let DataEvent::DataUpdate(batch) = event else {
        panic!("expected data event");
    };
    let point = batch.iter().next().context("point")?;
    assert_eq!(point.id, 8);
    assert_eq!(point.value, Value::Float(88.6));

    cancellation.cancel();
    drop(client);
    server.await??;
    assert_eq!(diagnostics.read_count(), 1);
    Ok(())
}

#[tokio::test]
async fn repeated_start_stop_preserves_diagnostics_and_event_receiver() -> anyhow::Result<()> {
    support::check_lifecycle(channel_on("127.0.0.1:0")?, "jt808", "terminal_count").await
}

#[tokio::test]
async fn connect_reclaims_the_port_its_own_listener_still_holds() -> anyhow::Result<()> {
    let bind = support::free_port().await?;
    let mut channel = channel_on(&bind)?;
    let mut events = support::reconnect(&mut channel).await?;

    // Rebinding is only half the job: the rebuilt server has to serve.
    let terminal = report_one_location(&bind).await?;
    let batch = support::next_data_update(&mut events).await?;
    assert_eq!(
        batch.iter().next().context("point")?.value,
        Value::Float(88.6)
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
async fn a_terminal_that_never_authenticates_loses_its_connection() -> anyhow::Result<()> {
    let bind = support::free_port().await?;
    let mut channel = channel_on(&bind)?;
    support::short_deadline(&mut channel.server);
    support::check_silent_peer(channel, &bind, "without authenticating").await
}
