use super::*;

fn point(point_type: PointType) -> BacnetPointConfig {
    BacnetPointConfig {
        point_id: 7,
        point_type,
        mapping: present_value(),
        scale: 1.0,
        offset: 0.0,
        reverse: false,
    }
}

async fn connected(device: &UdpSocket, points: Vec<BacnetPointConfig>) -> Result<BacnetChannel> {
    let address = device.local_addr()?;
    let params = BacnetParamsConfig {
        host: address.ip().to_string(),
        port: address.port(),
        timeout_ms: default_timeout_ms(),
        local_port: 0,
    };
    let mut channel = BacnetChannel::new(params, 1, points)?;
    channel.connect().await?;
    Ok(channel)
}

#[test]
fn a_write_that_cannot_narrow_to_a_bacnet_real_is_refused() -> Result<()> {
    // A BACnet Real is 32-bit and an `as` cast saturates, so this value
    // used to reach the device as +inf: a command nobody wrote.
    assert!((1e300_f64 as f32).is_infinite());
    let error = encode_write_property(1, &present_value(), 1e300).expect_err("must refuse");
    assert!(
        matches!(error, GatewayError::DataConversion(_)),
        "unexpected error: {error:?}"
    );
    encode_write_property(1, &present_value(), 12.5)?;
    Ok(())
}

#[tokio::test]
async fn a_reply_to_an_abandoned_request_never_answers_the_next_one() -> anyhow::Result<()> {
    let device = UdpSocket::bind("127.0.0.1:0").await?;
    let mut channel = connected(
        &device,
        vec![BacnetPointConfig {
            point_id: 5,
            ..point(PointType::Telemetry)
        }],
    )
    .await?;
    let responder = async {
        let mut buf = [0; MAX_DATAGRAM];
        let (_, peer) = device.recv_from(&mut buf).await?;
        for id in [99, 1] {
            let ack = [
                0x30, id, 0x0c, 0x0c, 0, 0, 0, 7, 0x19, 85, 0x3e, 0x44, 0x41, 0x48, 0, 0, 0x3f,
            ];
            device.send_to(&encode_bvlc(&ack)?, peer).await?;
        }
        Ok::<_, GatewayError>(())
    };
    let (sent, result) = timeout(Duration::from_secs(5), async {
        tokio::join!(responder, channel.poll_once())
    })
    .await?;
    sent?;
    assert!(
        result.failures.is_empty(),
        "failures: {:?}",
        result.failures
    );
    assert_eq!(
        result.data.iter().next().map(|p| p.value),
        Some(Value::Float(12.5))
    );
    assert!(
        channel
            .diagnostics
            .last_error()
            .is_some_and(|error| error.contains("answers no pending request")),
        "the discarded datagram must be visible to an operator"
    );
    Ok(())
}

#[test]
fn point_projection_matches_the_shared_transform() -> Result<()> {
    // Every adapter has to agree with TransformConfig bit for bit; a fused
    // multiply-add rounds once where the shared transform rounds twice, so
    // the same point read through two adapters would not compare equal.
    let point = BacnetPointConfig {
        point_id: 1,
        scale: 0.1,
        offset: -0.01,
        ..point(PointType::Telemetry)
    };
    assert_ne!(
        0.1_f64.mul_add(point.scale, point.offset),
        TransformConfig::linear(point.scale, point.offset).apply(0.1),
        "pick constants that actually distinguish the two formulas"
    );
    assert_eq!(
        transform_value(Value::Float(0.1), &point)?,
        Value::Float(TransformConfig::linear(point.scale, point.offset).apply(0.1))
    );
    Ok(())
}

fn present_value() -> BacnetPointMapping {
    BacnetPointMapping {
        object_type: 0,
        object_instance: 7,
        property_id: 85,
        array_index: None,
        priority: None,
    }
}

#[test]
fn read_property_request_uses_bacnet_context_tags() -> Result<()> {
    let request = property_request(9, SERVICE_CONFIRMED_READ_PROPERTY, &present_value())?;
    assert_eq!(
        request,
        [0x00, 0x05, 0x09, 0x0c, 0x0c, 0, 0, 0, 7, 0x19, 85]
    );
    Ok(())
}

#[test]
fn complex_ack_decodes_real_present_value() -> Result<()> {
    let apdu = [
        0x30, 9, 0x0c, 0x0c, 0, 0, 0, 7, 0x19, 85, 0x3e, 0x44, 0x41, 0x48, 0, 0, 0x3f,
    ];
    let value = decode_read_property_ack(&apdu, 9)?;
    assert_eq!(value, Value::Float(12.5));
    Ok(())
}

#[test]
fn complex_ack_decodes_instances_whose_identifier_contains_the_opening_tag() -> Result<()> {
    // Scanning for the 0x3e opening tag collides with the object
    // identifier that precedes it. Instance 62 encodes as `00 00 00 3e`,
    // which made an ordinary read fail; instance 0x3E1234 puts 0x3e in the
    // first identifier byte, which decoded the wrong bytes and produced a
    // Bool that entered live state as a valid reading.
    for instance in [62_u32, 0x003E_1234] {
        let mut apdu = vec![0x30, 9, 0x0c, 0x0c];
        apdu.extend_from_slice(&instance.to_be_bytes());
        apdu.extend_from_slice(&[0x19, 85, 0x3e, 0x44, 0x41, 0x48, 0, 0, 0x3f]);
        let value = decode_read_property_ack(&apdu, 9)?;
        assert_eq!(value, Value::Float(12.5), "instance {instance}");
    }
    Ok(())
}

#[test]
fn complex_ack_with_array_index_decodes_the_property_value() -> Result<()> {
    let apdu = [
        0x30, 9, 0x0c, 0x0c, 0, 0, 0, 62, 0x19, 85, 0x29, 3, 0x3e, 0x44, 0x41, 0x48, 0, 0, 0x3f,
    ];
    let value = decode_read_property_ack(&apdu, 9)?;
    assert_eq!(value, Value::Float(12.5));
    Ok(())
}

#[test]
fn bvlc_parser_skips_source_address() -> Result<()> {
    let packet = [
        0x81, 0x0a, 0, 16, 1, 0x08, 0, 1, 2, 10, 11, 0x30, 9, 0x0c, 0x3e, 0x10,
    ];
    assert_eq!(decode_bvlc_apdu(&packet)?, &packet[11..]);
    Ok(())
}

#[test]
fn point_mapping_rejects_out_of_range_fields() {
    use serde_json::json;
    let too_large = json!({"object_type":1024,"object_instance":1,"property_id":85});
    let bad_priority = json!({"object_type":0,"object_instance":1,"property_id":85,"priority":17});
    assert!(parse_point_mapping(&too_large, PointType::Telemetry).is_err());
    assert!(parse_point_mapping(&bad_priority, PointType::Control).is_err());
}

#[test]
fn binary_output_write_uses_bacnet_enumerated_value() -> Result<()> {
    let mapping = BacnetPointMapping {
        object_type: 4,
        object_instance: 2,
        property_id: 85,
        array_index: None,
        priority: Some(8),
    };
    let request = encode_write_property(1, &mapping, 1.0)?;
    assert!(
        request
            .windows(4)
            .any(|window| window == [0x3e, 0x91, 1, 0x3f])
    );
    assert!(request.ends_with(&[0x49, 8]));
    Ok(())
}

#[tokio::test]
async fn writes_transform_by_type_and_stop_at_the_first_failure() -> anyhow::Result<()> {
    let device = UdpSocket::bind("127.0.0.1:0").await?;
    let control = BacnetPointConfig {
        reverse: true,
        mapping: BacnetPointMapping {
            object_type: 4,
            ..present_value()
        },
        ..point(PointType::Control)
    };
    let adjustment = BacnetPointConfig {
        scale: 2.0,
        offset: 3.0,
        mapping: BacnetPointMapping {
            array_index: Some(256),
            priority: Some(8),
            ..present_value()
        },
        ..point(PointType::Adjustment)
    };
    let mut channel = connected(&device, vec![control, adjustment]).await?;
    let responder = async {
        let mut buf = [0; MAX_DATAGRAM];
        for (invoke, suffix) in [
            (1, &[0x3e, 0x91, 0, 0x3f][..]),
            (
                2,
                &[0x2a, 1, 0, 0x3e, 0x44, 0x41, 0x48, 0, 0, 0x3f, 0x49, 8],
            ),
        ] {
            let (len, peer) = device.recv_from(&mut buf).await?;
            let apdu = decode_bvlc_apdu(&buf[..len])?;
            assert_eq!(&apdu[..4], &[0, 5, invoke, 15]);
            assert!(apdu.ends_with(suffix));
            device
                .send_to(&encode_bvlc(&[0x20, invoke, 15])?, peer)
                .await?;
        }
        Ok::<_, GatewayError>(())
    };
    let writes = async {
        let result = channel.write_control(&[(7, 1.0), (9, 0.0), (7, 0.0)]).await;
        assert!(matches!(result, Err(GatewayError::PointNotFound(_))));
        assert_eq!(channel.write_adjustment(&[(7, 28.0)]).await?, 1);
        assert_eq!(channel.diagnostics().await?.write_count, 2);
        Ok::<_, GatewayError>(())
    };
    timeout(Duration::from_secs(5), async {
        tokio::try_join!(responder, writes)
    })
    .await??;
    Ok(())
}
