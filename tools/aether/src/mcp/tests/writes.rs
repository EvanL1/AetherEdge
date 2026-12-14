use super::*;

macro_rules! write_case {
    ($name:ident, $method:ident($params:expr), $request:expr, $body:expr $(, $setup:ident)? $(,)?) => {
        #[tokio::test]
        async fn $name() -> anyhow::Result<()> {
            let server = MockServer::start().await;
            $($setup(&server).await;)?
            reply_once(&server, $request, $body).await;
            let result = write_mcp(&server.uri())?.$method(Parameters($params)).await;
            assert_ne!(result.is_error, Some(true), "{result:?}");
            Ok(())
        }
    };
}

write_case!(
    channels_create_posts_the_new_channel_body,
    channels_create(ChannelsCreateParams {
        name: "new-channel".into(),
        protocol: "modbus".into(),
        parameters: json!({ "host": "10.0.0.5", "port": 502 }),
        description: None,
        id: None,
        enabled: false,
        confirmed: true,
    }),
    governed_write("POST", "/api/channels").and(body_json(json!({
        "name": "new-channel",
        "protocol": "modbus",
        "parameters": { "host": "10.0.0.5", "port": 502 },
        "enabled": false,
    }))),
    json!({ "id": 1002 }),
);

write_case!(
    channels_update_uses_put_on_the_channel_id,
    channels_update(ChannelsUpdateParams {
        channel_id: 1001,
        body: json!({ "description": "updated" }),
        expected_revision: 7,
        confirmed: true,
    }),
    governed_write("PUT", "/api/channels/1001")
        .and(header("x-aether-expected-revision", "7"))
        .and(body_json(json!({ "description": "updated" }))),
    json!({ "id": 1001 }),
);

write_case!(
    channels_delete_uses_delete_on_the_channel_id,
    channels_delete(ChannelMutationIdParams {
        channel_id: 1001,
        expected_revision: 7,
        confirmed: true,
    }),
    governed_write("DELETE", "/api/channels/1001").and(header("x-aether-expected-revision", "7")),
    json!({ "success": true }),
);

#[tokio::test]
// Each operation has its own server so swapped request bodies cannot satisfy both mocks.
async fn channels_enable_puts_enabled_true_and_channels_disable_puts_enabled_false()
-> anyhow::Result<()> {
    for (enabled, expected_revision) in [(true, 7_u64), (false, 8)] {
        let server = MockServer::start().await;

        reply_once(
            &server,
            governed_write("PUT", "/api/channels/1001/enabled")
                .and(header(
                    "x-aether-expected-revision",
                    expected_revision.to_string(),
                ))
                .and(body_json(json!({"enabled": enabled}))),
            json!({}),
        )
        .await;
        let mcp = write_mcp(&server.uri())?;
        let params = Parameters(ChannelMutationIdParams {
            channel_id: 1001,
            expected_revision,
            confirmed: true,
        });
        let result = if enabled {
            mcp.channels_enable(params).await
        } else {
            mcp.channels_disable(params).await
        };
        assert_ne!(result.is_error, Some(true), "{result:?}");
    }
    Ok(())
}

fn channel_reconciliation_response() -> Value {
    json!({
        "success": true,
        "data": {
            "request_id": "018f2a74-5700-7f42-9da4-73b247c9c003",
            "scope": "all",
            "channel_id": null,
            "items": [
                {
                    "channel_id": 7,
                    "desired": {
                        "status": "present",
                        "revision": 3,
                        "enabled": true
                    },
                    "runtime_projection": "degraded",
                    "reconciliation_required": true
                }
            ],
            "degraded_count": 1,
            "reconciliation_required": true,
            "completion_audit": {
                "status": "incomplete",
                "retryable": false,
                "message": "terminal audit must be reconciled"
            },
            "retryable": false,
            "message": "runtime reconciliation for all channels accepted"
        }
    })
}

#[tokio::test]
async fn channels_reconcile_uses_the_canonical_governed_endpoint_and_typed_receipt()
-> anyhow::Result<()> {
    let server = MockServer::start().await;
    reply_once(
        &server,
        governed_write("POST", "/api/channels/reconcile"),
        channel_reconciliation_response(),
    )
    .await;

    let mcp = write_mcp(&server.uri())?;
    let result = mcp
        .channels_reconcile(Parameters(ChannelsReconcileParams { confirmed: true }))
        .await;

    assert_ne!(result.is_error, Some(true), "{result:?}");
    let structured = result
        .structured_content
        .context("structured reconciliation receipt")?;
    assert_eq!(structured["data"]["scope"], "all");
    assert_eq!(structured["data"]["reconciliation_required"], true);
    assert_eq!(
        structured["data"]["completion_audit"]["status"],
        "incomplete"
    );
    assert_eq!(structured["data"]["retryable"], false);

    let requests = server
        .received_requests()
        .await
        .context("request recording enabled")?;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.path(), "/api/channels/reconcile");
    let request_id = requests[0]
        .headers
        .get("x-request-id")
        .context("request ID header")?
        .to_str()
        .context("ASCII request ID")?;
    uuid::Uuid::parse_str(request_id).context("UUID request ID")?;
    Ok(())
}

#[tokio::test]
async fn channels_reconcile_rejects_remote_plaintext_before_http() -> anyhow::Result<()> {
    let mcp = write_mcp("http://192.0.2.10:6001")?;
    let result = mcp
        .channels_reconcile(Parameters(ChannelsReconcileParams { confirmed: true }))
        .await;

    assert_eq!(result.is_error, Some(true), "{result:?}");
    let rendered = serde_json::to_string(&result).context("serialize MCP result")?;
    assert!(rendered.contains("non-loopback plaintext"), "{rendered}");
    Ok(())
}

#[tokio::test]
async fn every_unconfirmed_channel_tool_stops_before_http() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let mcp = write_mcp(&server.uri())?;

    let results = [
        mcp.channels_create(Parameters(ChannelsCreateParams {
            name: "blocked".to_string(),
            protocol: "modbus_tcp".to_string(),
            parameters: json!({}),
            description: None,
            id: None,
            enabled: false,
            confirmed: false,
        }))
        .await,
        mcp.channels_update(Parameters(ChannelsUpdateParams {
            channel_id: 1001,
            body: json!({"name": "blocked"}),
            expected_revision: 7,
            confirmed: false,
        }))
        .await,
        mcp.channels_delete(Parameters(ChannelMutationIdParams {
            channel_id: 1001,
            expected_revision: 7,
            confirmed: false,
        }))
        .await,
        mcp.channels_enable(Parameters(ChannelMutationIdParams {
            channel_id: 1001,
            expected_revision: 7,
            confirmed: false,
        }))
        .await,
        mcp.channels_disable(Parameters(ChannelMutationIdParams {
            channel_id: 1001,
            expected_revision: 7,
            confirmed: false,
        }))
        .await,
        mcp.channels_reconcile(Parameters(ChannelsReconcileParams { confirmed: false }))
            .await,
    ];

    assert!(
        results.iter().all(|result| result.is_error == Some(true)),
        "{results:?}"
    );
    assert!(
        server
            .received_requests()
            .await
            .context("request recording enabled")?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn channels_points_batch_posts_the_body_verbatim() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    reply_once(
        &server,
        governed_write("POST", "/api/channels/1001/points/batch")
            .and(header("x-aether-expected-revision", "7"))
            .and(body_json(json!({ "delete": [{ "point_id": 3 }] }))),
        json!({}),
    )
    .await;

    let mcp = write_mcp(&server.uri())?;
    let result = to_call_result(
        mcp.channels
            .points_batch(1001, &json!({ "delete": [{ "point_id": 3 }] }), true, 7)
            .await,
    );

    assert_ne!(result.is_error, Some(true), "{result:?}");
    Ok(())
}

#[tokio::test]
async fn rules_enable_and_disable_hit_their_own_paths() -> anyhow::Result<()> {
    for (enabled, path) in [
        (true, "/api/rules/9/enable"),
        (false, "/api/rules/9/disable"),
    ] {
        let server = MockServer::start().await;
        mock_rules_revision(&server).await;
        reply_once(
            &server,
            governed_write("POST", path)
                .and(body_json(json!({"confirmed":true,"expected_revision":7}))),
            json!({}),
        )
        .await;
        let mcp = write_mcp(&server.uri())?;
        let params = Parameters(RuleMutationIdParams {
            rule_id: 9,
            confirmed: true,
        });
        let result = if enabled {
            mcp.rules_enable(params).await
        } else {
            mcp.rules_disable(params).await
        };
        assert_ne!(result.is_error, Some(true), "{result:?}");
    }
    Ok(())
}

// A missing description must also be absent on the wire.
write_case!(
    rules_create_posts_the_name_and_description,
    rules_create(RulesCreateParams {
        name: "new-rule".into(),
        description: None,
        confirmed: true,
    }),
    governed_write("POST", "/api/rules").and(body_json(json!({
        "name": "new-rule",
        "confirmed": true,
        "expected_revision": 7
    }))),
    json!({ "id": 10 }),
    mock_rules_revision,
);

// Body assertion added beyond the plan's draft (Task 8's review flagged
// this gap for channels_create/channels_update): without it, a swapped
// rule_id/body argument order would still pass.
write_case!(
    rules_update_uses_put_on_the_rule_id,
    rules_update(RulesUpdateParams {
        rule_id: 9,
        body: json!({ "name": "renamed" }),
        confirmed: true,
    }),
    governed_write("PUT", "/api/rules/9").and(body_json(json!({
        "name": "renamed",
        "confirmed": true,
        "expected_revision": 7
    }))),
    json!({ "id": 9 }),
    mock_rules_revision,
);

write_case!(
    rules_delete_uses_delete_on_the_rule_id,
    rules_delete(RuleMutationIdParams {
        rule_id: 9,
        confirmed: true
    }),
    governed_write("DELETE", "/api/rules/9").and(body_json(json!({
        "confirmed": true,
        "expected_revision": 7
    }))),
    json!({ "success": true }),
    mock_rules_revision,
);

write_case!(
    rules_execute_forwards_authenticated_confirmation,
    rules_execute(RulesExecuteParams {
        rule_id: 9,
        confirmed: true
    }),
    governed_write("POST", "/api/rules/9/execute").and(body_json(json!({ "confirmed": true }))),
    json!({ "executed": true }),
);

#[tokio::test]
async fn alarms_rule_create_posts_the_full_body() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let body = json!({
        "service_type": "io", "channel_id": 1001, "data_type": "T",
        "point_id": 5, "rule_name": "over-temp", "operator": ">", "value": 85.0
    });
    reply_once(
        &server,
        governed_write("POST", "/rules").and(body_json(body.clone())),
        json!({ "id": 7 }),
    )
    .await;

    let mcp = write_mcp(&server.uri())?;
    let result = mcp
        .alarms_rule_create(Parameters(AlarmsRuleCreateParams {
            body,
            confirmed: true,
        }))
        .await;

    assert_ne!(result.is_error, Some(true), "{result:?}");
    Ok(())
}

write_case!(
    alarms_rule_update_uses_put_on_the_id,
    alarms_rule_update(AlarmsRuleUpdateParams {
        id: 7,
        body: json!({ "value": 90.0 }),
        confirmed: true,
    }),
    governed_write("PUT", "/rules/7").and(body_json(json!({ "value": 90.0 }))),
    json!({}),
);

write_case!(
    alarms_rule_delete_uses_delete_on_the_id,
    alarms_rule_delete(AlarmRuleMutationIdParams {
        id: 7,
        confirmed: true
    }),
    governed_write("DELETE", "/rules/7"),
    json!({}),
);

// Confirmed against AlarmClient::set_rule_enabled in alarms.rs: alarm
// genuinely uses PATCH here (a documented, deliberate divergence from
// automation's rules_enable/disable, which use POST) -- not a plan-drafting
// error.
#[tokio::test]
async fn alarms_rule_enable_and_disable_use_patch_on_their_own_paths() -> anyhow::Result<()> {
    for (enabled, path) in [(true, "/rules/7/enable"), (false, "/rules/7/disable")] {
        let server = MockServer::start().await;

        reply_once(&server, governed_write("PATCH", path), json!({})).await;
        let mcp = write_mcp(&server.uri())?;
        let params = Parameters(AlarmRuleMutationIdParams {
            id: 7,
            confirmed: true,
        });
        let result = if enabled {
            mcp.alarms_rule_enable(params).await
        } else {
            mcp.alarms_rule_disable(params).await
        };
        assert_ne!(result.is_error, Some(true), "{result:?}");
    }
    Ok(())
}

write_case!(
    alarms_resolve_forwards_authenticated_confirmation,
    alarms_resolve(AlertResolveParams {
        id: 12,
        confirmed: true
    }),
    governed_write("PATCH", "/alerts/12/resolve"),
    json!({}),
);

#[tokio::test]
async fn policy_mutations_reject_unconfirmed_before_any_http_request() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let mcp = write_mcp(&server.uri())?;

    let results = [
        mcp.rules_enable(Parameters(RuleMutationIdParams {
            rule_id: 9,
            confirmed: false,
        }))
        .await,
        mcp.rules_disable(Parameters(RuleMutationIdParams {
            rule_id: 9,
            confirmed: false,
        }))
        .await,
        mcp.rules_create(Parameters(RulesCreateParams {
            name: "blocked".to_string(),
            description: None,
            confirmed: false,
        }))
        .await,
        mcp.rules_update(Parameters(RulesUpdateParams {
            rule_id: 9,
            body: json!({ "name": "blocked" }),
            confirmed: false,
        }))
        .await,
        mcp.rules_delete(Parameters(RuleMutationIdParams {
            rule_id: 9,
            confirmed: false,
        }))
        .await,
        mcp.alarms_rule_create(Parameters(AlarmsRuleCreateParams {
            body: json!({}),
            confirmed: false,
        }))
        .await,
        mcp.alarms_rule_update(Parameters(AlarmsRuleUpdateParams {
            id: 7,
            body: json!({}),
            confirmed: false,
        }))
        .await,
        mcp.alarms_rule_delete(Parameters(AlarmRuleMutationIdParams {
            id: 7,
            confirmed: false,
        }))
        .await,
        mcp.alarms_rule_enable(Parameters(AlarmRuleMutationIdParams {
            id: 7,
            confirmed: false,
        }))
        .await,
        mcp.alarms_rule_disable(Parameters(AlarmRuleMutationIdParams {
            id: 7,
            confirmed: false,
        }))
        .await,
        mcp.alarms_resolve(Parameters(AlertResolveParams {
            id: 12,
            confirmed: false,
        }))
        .await,
    ];

    assert!(
        results.iter().all(|result| result.is_error == Some(true)),
        "every unconfirmed mutation must fail: {results:?}"
    );
    assert!(
        server
            .received_requests()
            .await
            .context("request recording enabled")?
            .is_empty(),
        "unconfirmed MCP policy mutations must perform zero HTTP requests"
    );
    Ok(())
}

write_case!(
    models_instances_action_posts_numeric_point_id_as_a_string,
    models_instances_action(ModelsInstancesActionParams {
        instance_id: 3,
        point_id: "1".into(),
        value: 4500.0,
        confirmed: true,
    }),
    governed_write("POST", "/api/instances/3/action").and(body_json(json!({
        "point_id": "1",
        "value": 4500.0,
        "confirmed": true
    }))),
    json!({}),
);

#[tokio::test]
async fn models_instances_action_rejects_unconfirmed_before_http() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let mcp = write_mcp(&server.uri())?;

    let result = mcp
        .models_instances_action(Parameters(ModelsInstancesActionParams {
            instance_id: 3,
            point_id: "1".to_string(),
            value: 4500.0,
            confirmed: false,
        }))
        .await;

    assert_eq!(result.is_error, Some(true), "{result:?}");
    assert!(
        server
            .received_requests()
            .await
            .context("request recording enabled")?
            .is_empty(),
        "--allow-write must not substitute for per-call confirmation"
    );
    Ok(())
}

write_case!(
    routing_action_upsert_forwards_the_governed_topology_command,
    routing_action_upsert(RoutingActionUpsertParams {
        instance_id: 7,
        action_point_id: 1,
        channel_id: 3,
        channel_type: "A".into(),
        channel_point_id: 5,
        enabled: true,
        expected_revision: 9,
        confirmed: true,
    }),
    governed_write("PUT", "/api/instances/7/actions/1/routing").and(body_json(json!({
        "channel_id": 3,
        "four_remote": "A",
        "channel_point_id": 5,
        "enabled": true,
        "expected_revision": 9,
        "confirmed": true
    }))),
    json!({}),
);

#[tokio::test]
async fn routing_action_delete_rejects_unconfirmed_before_http() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let mcp = write_mcp(&server.uri())?;

    let result = mcp
        .routing_action_delete(Parameters(RoutingActionDeleteParams {
            instance_id: 7,
            action_point_id: 1,
            expected_revision: 9,
            confirmed: false,
        }))
        .await;
    assert_eq!(result.is_error, Some(true), "{result:?}");
    assert!(
        server
            .received_requests()
            .await
            .context("request recording enabled")?
            .is_empty()
    );
    Ok(())
}

write_case!(
    routing_action_set_enabled_forwards_the_governed_topology_command,
    routing_action_set_enabled(RoutingActionSetEnabledParams {
        instance_id: 7,
        action_point_id: 1,
        enabled: false,
        expected_revision: 9,
        confirmed: true,
    }),
    governed_write("PATCH", "/api/instances/7/actions/1/routing").and(body_json(json!({
        "enabled": false,
        "expected_revision": 9,
        "confirmed": true
    }))),
    json!({}),
);
