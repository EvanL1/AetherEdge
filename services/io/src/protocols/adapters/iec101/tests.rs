use super::*;
use crate::protocols::core::data::Value;
use crate::protocols::core::point::TransformConfig;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

#[tokio::test]
async fn interrogation_prefers_exact_type_then_the_first_type_at_a_wildcard_address() -> Result<()>
{
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut config = params()?;
    config.port = listener.local_addr()?.port();
    let points = [(1, 5, 11), (2, 5, 0), (3, 5, 13), (4, 6, 13)]
        .map(|(id, ioa, type_id)| PointConfig::telemetry(id, Iec101PointMapping { ioa, type_id }));
    let mut channel = Iec101Channel::new(config, 1, points.into())?;
    channel.connect().await?;
    let (mut peer, _) = listener.accept().await?;
    for control in [0x53, 0x73] {
        peer.write_all(&[SINGLE_ACK, START_FIXED, 0, 1, 1, FRAME_END])
            .await?;
        for asdu in [
            &[100, 1, 7, 0, 1, 0][..],
            &[11, 1, 20, 0, 1, 0, 5, 0, 0, 42, 0, 0x80],
            &[1, 1, 20, 0, 1, 0, 5, 0, 0, 1],
            &[100, 1, 10, 0, 1, 0],
        ] {
            peer.write_all(&encode_variable_frame(0x08, 1, 1, asdu)?)
                .await?;
        }
        let poll = channel.poll_once().await;
        let request = read_frame(&mut peer, Duration::from_secs(2), 1).await?;
        assert_eq!(request[4], control);
        let values: Vec<_> = poll
            .data
            .iter()
            .map(|p| (p.id, p.value, p.quality))
            .collect();
        assert_eq!(
            values,
            [
                (1, Value::Float(42.0), PointQuality::Bad),
                (2, Value::Float(1.0), PointQuality::Good),
                (3, Value::Float(1.0), PointQuality::Good),
            ]
        );
        assert_eq!(poll.failure_count(), 1);
        assert_eq!(poll.failures[0].point_id, 4);
    }
    let d = channel.diagnostics().await?;
    assert_eq!((d.read_count, d.error_count), (6, 2));
    channel.disconnect().await
}

#[test]
fn an_integrated_total_reads_quality_from_bcr_notation_not_a_qds() -> Result<()> {
    // M_IT_NA_1 ends in BCR sequence notation, not a QDS: bits 0..=4 hold
    // a sequence number that advances with every counter interrogation.
    // Masking it as a QDS read sequence bit 4 as a quality bit, so every
    // counter whose sequence reached 16 came back Uncertain -- half of
    // every meter's readings, alternating in 16-interrogation blocks.
    for sequence in 0..32_u8 {
        let (numeric, quality) = decode_measurement(15, &[0x39, 0x30, 0, 0, sequence])?;
        assert_eq!(numeric, 12_345.0, "sequence {sequence}");
        assert_eq!(quality, PointQuality::Good, "sequence {sequence}");
    }

    // Carry, counter-adjusted and invalid still speak for the reading.
    for (flag, expected) in [
        (0x20, PointQuality::Uncertain),
        (0x40, PointQuality::Uncertain),
        (0x80, PointQuality::Bad),
    ] {
        let (_, quality) = decode_measurement(15, &[0, 0, 0, 0, flag])?;
        assert_eq!(quality, expected, "flag {flag:#x}");
    }
    Ok(())
}

#[test]
fn a_short_float_still_reads_every_qds_quality_bit() -> Result<()> {
    // The BCR carve-out must not loosen the descriptor every other type
    // carries: blocked (0x10) is a QDS bit and still means Uncertain.
    for flag in [0x10, 0x20, 0x40] {
        let (_, quality) = decode_measurement(13, &[0, 0, 0, 0, flag])?;
        assert_eq!(quality, PointQuality::Uncertain, "QDS flag {flag:#x}");
    }
    Ok(())
}

#[test]
fn point_projection_matches_the_shared_transform() -> Result<()> {
    // Every adapter has to agree with TransformConfig bit for bit; a fused
    // multiply-add rounds once where the shared transform rounds twice, so
    // the same point read through two adapters would not compare equal.
    let (raw, scale, offset) = (0.1_f64, 0.1_f64, -0.01_f64);
    assert_ne!(
        raw.mul_add(scale, offset),
        TransformConfig::linear(scale, offset).apply(raw),
        "pick constants that actually distinguish the two formulas"
    );
    let address = Iec101PointMapping {
        ioa: 100,
        type_id: 13,
    };
    let transform = TransformConfig::linear(scale, offset);
    let points = vec![PointConfig::telemetry(4, address).with_transform(transform)];
    let values = BTreeMap::from([((100, 13), (raw, PointQuality::Good))]);

    let channel = Iec101Channel::new(params()?, 1, points)?;
    let poll = channel.project_points(&values);
    assert!(poll.failures.is_empty());
    assert_eq!(
        poll.data.iter().next().map(|point| point.value),
        Some(Value::Float(transform.apply(raw)))
    );
    Ok(())
}

fn params() -> Result<Iec101ParamsConfig> {
    Iec101ParamsConfig::deserialize(&serde_json::json!({
        "host": "127.0.0.1", "link_address": 1, "common_address": 1
    }))
    .map_err(|e| GatewayError::Config(e.to_string()))
}

#[test]
fn general_interrogation_is_wrapped_in_ft12_variable_frame() -> Result<()> {
    let params = params()?;
    let asdu = encode_general_interrogation_asdu(&params);
    assert_eq!(asdu, [100, 1, 6, 0, 1, 0, 0, 0, 0, 20]);
    let frame = encode_variable_frame(0x53, 1, 1, &asdu)?;
    assert_eq!(frame[0..5], [0x68, 12, 12, 0x68, 0x53]);
    assert_eq!(decode_variable_frame(&frame, 1, 1)?, asdu);
    Ok(())
}

#[test]
fn variable_frame_shorter_than_its_link_address_is_rejected() {
    // length=2 is a legal eight-byte frame, but with a two-byte link
    // address the ASDU slice below becomes frame[7..6]. Before the guard
    // this panicked the channel task, so a garbled serial line or a hostile
    // transparent-TCP gateway took the channel down instead of dropping one
    // frame. The checksum covers frame[4..6], matching the decoder.
    let frame = vec![0x68, 2, 2, 0x68, 0x53, 0x01, 0x54, FRAME_END];
    assert!(matches!(
        decode_variable_frame(&frame, 1, 2),
        Err(GatewayError::InvalidResponse(_))
    ));
}

#[test]
fn sequential_scaled_values_decode_by_consecutive_ioa() -> Result<()> {
    let params = params()?;
    let asdu = [
        11, 0x82, 20, 0, 1, 0, 5, 0, 0, 0x34, 0x12, 0, 0xfe, 0xff, 0x80,
    ];
    let header = parse_asdu_header(&asdu, &params)?;
    let mut values = BTreeMap::new();
    decode_measurement_asdu(&asdu, &params, &header, &mut values)?;
    assert_eq!(values[&(5, 11)], (4660.0, PointQuality::Good));
    assert_eq!(values[&(6, 11)], (-2.0, PointQuality::Bad));
    Ok(())
}

#[test]
fn timestamped_measurements_keep_the_same_value_and_quality() -> Result<()> {
    for (plain, timed, width) in [
        (1, 30, 1),
        (3, 31, 1),
        (5, 32, 2),
        (7, 33, 5),
        (9, 34, 3),
        (11, 35, 3),
        (13, 36, 5),
        (15, 37, 5),
    ] {
        let mut bytes = vec![0x41; width];
        assert_eq!(measurement_value_length(plain), Some(width));
        let expected = decode_measurement(plain, &bytes)?;
        bytes.extend_from_slice(&[0x80; 7]);
        assert_eq!(measurement_value_length(timed), Some(bytes.len()));
        assert_eq!(decode_measurement(timed, &bytes)?, expected);
        assert!(decode_measurement(plain, &bytes[..width - 1]).is_err());
    }
    Ok(())
}

#[test]
fn timestamped_float_ignores_time_but_preserves_quality() -> Result<()> {
    let mut value = vec![0, 0, 0x48, 0x41, 0x20];
    value.extend_from_slice(&[0; 7]);
    assert_eq!(
        decode_measurement(36, &value)?,
        (12.5, PointQuality::Uncertain)
    );
    Ok(())
}

#[test]
fn mapping_rejects_commands_and_unknown_type_ids() {
    let valid = serde_json::json!({"ioa": 100, "type_id": 13});
    assert!(parse_point_mapping(&valid, PointType::Telemetry).is_ok());
    assert!(parse_point_mapping(&valid, PointType::Control).is_err());
    assert!(
        parse_point_mapping(
            &serde_json::json!({"ioa": 100, "type_id": 99}),
            PointType::Telemetry
        )
        .is_err()
    );
}
