use super::*;

macro_rules! read_case {
    ($name:ident, $method:ident($($params:expr)?), $request:expr, $body:expr $(, $key:literal => $value:expr)? $(,)?) => {
        #[tokio::test]
        async fn $name() -> anyhow::Result<()> {
            let server = MockServer::start().await;
            reply_once(&server, $request, $body).await;
            let result = read_mcp(&server)?.$method($(Parameters($params))?).await;
            assert_ne!(result.is_error, Some(true), "{result:?}");
            $(let value = result.structured_content.context("expected structured content")?;
              assert_eq!(value[$key], $value);)?
            Ok(())
        }
    };
}

read_case!(
    net_mqtt_status_calls_the_right_endpoint,
    net_mqtt_status(),
    get("/mqtt/status"),
    json!({ "connected": true }), "connected" => true,
);

#[tokio::test]
async fn net_mqtt_status_surfaces_server_error_as_visible_content() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    get("/mqtt/status")
        .respond_with(
            ResponseTemplate::new(500)
                .set_body_json(json!({ "success": false, "message": "broker unreachable" })),
        )
        .mount(&server)
        .await;

    let mcp = read_mcp(&server)?;
    let result = mcp.net_mqtt_status().await;

    assert_eq!(result.is_error, Some(true));
    let text = result
        .content
        .iter()
        .find_map(|c| c.as_text().map(|t| t.text.clone()))
        .context("expected text content")?;
    assert!(text.contains("broker unreachable"), "{text}");
    Ok(())
}

read_case!(
    net_mqtt_config_get_calls_the_config_endpoint,
    net_mqtt_config_get(),
    get("/mqtt/config"),
    json!({ "host": "10.0.0.1" }), "host" => "10.0.0.1",
);

read_case!(
    net_cert_info_calls_the_certificate_info_endpoint,
    net_cert_info(),
    get("/certificate/info"),
    json!({ "ca_cert": "present" }), "ca_cert" => "present",
);

// NOTE: `AlarmClient::list_alerts`/`list_rules`/`list_events` build their query
// string from server-side param names (`channel_id`, `warning_level`,
// `page_size`, `rule_id`, ...), not the CLI-facing arg names (`channel`,
// `level`, `size`, `rule`). The matchers below assert the real wire shape.

read_case!(
    alarms_list_forwards_all_filters,
    alarms_list(AlarmsListParams {
        channel: Some(1001),
        level: Some(3),
        keyword: Some("temp".into()),
        page: 1,
        size: 50,
    }),
    get("/alerts")
        .and(query_param("channel_id", "1001"))
        .and(query_param("warning_level", "3"))
        .and(query_param("keyword", "temp"))
        .and(query_param("page", "1"))
        .and(query_param("page_size", "50")),
    json!({ "alerts": [] }),
);

read_case!(
    alarms_get_uses_the_id_in_the_path,
    alarms_get(AlarmsGetParams { id: 7 }),
    get("/alerts/7"),
    json!({ "id": 7 }), "id" => 7,
);

read_case!(
    alarms_rules_list_forwards_the_enabled_filter,
    alarms_rules_list(AlarmsRulesListParams {
        channel: None,
        enabled: Some(true),
        level: None,
        keyword: None,
        page: 1,
        size: 50,
    }),
    get("/rules").and(query_param("enabled", "true")),
    json!({ "rules": [] }),
);

read_case!(
    alarms_rule_get_uses_the_id_in_the_path,
    alarms_rule_get(AlarmsRuleGetParams { id: 12 }),
    get("/rules/12"),
    json!({ "id": 12 }), "id" => 12,
);

read_case!(
    alarms_events_forwards_the_event_type_filter,
    alarms_events(AlarmsEventsParams {
        rule: None,
        event_type: Some("recovery".into()),
        level: None,
        keyword: None,
        page: 1,
        size: 50,
    }),
    get("/alert-events").and(query_param("event_type", "recovery")),
    json!({ "events": [] }),
);

read_case!(
    alarms_stats_calls_the_statistics_endpoint,
    alarms_stats(),
    get("/alert-statistics"),
    json!({ "total": 3 }), "total" => 3,
);

// NOTE: `ChannelClient::list_channels` requests bare `/api/channels` (no
// `/list` suffix). io separately registers `/api/channels/list` for a
// handler literally named `list_channels` -- a name collision with this
// client method, but not the same route: the CLI client never calls it.
read_case!(
    channels_list_calls_the_bare_channels_endpoint,
    channels_list(),
    get("/api/channels"),
    json!({ "channels": [] }),
);

read_case!(
    channels_status_uses_the_channel_id_in_the_path,
    channels_status(ChannelIdParams { channel_id: 1001 }),
    get("/api/channels/1001/status"),
    json!({ "online": true }), "online" => true,
);

read_case!(
    channels_mappings_uses_the_channel_id_in_the_path,
    channels_mappings(ChannelIdParams { channel_id: 1001 }),
    get("/api/channels/1001/mappings"),
    json!({ "mappings": [] }),
);

read_case!(
    channels_unmapped_points_uses_the_channel_id_in_the_path,
    channels_unmapped_points(ChannelIdParams { channel_id: 1001 }),
    get("/api/channels/1001/unmapped-points"),
    json!({ "points": [] }),
);

read_case!(
    channels_points_forwards_the_type_filter,
    channels_points(ChannelsPointsParams {
        channel_id: 1001,
        point_type: Some("T".into())
    }),
    get("/api/channels/1001/points").and(query_param("type", "T")),
    json!({ "points": [] }),
);

// Mounted only on "C" -- every other point-type test in this suite uses
// "T", so this proves the type segment is the actual parameter, not a
// hardcoded "T" (mirrors channels.rs's own
// point_mapping_uses_a_different_type_segment test for the same reason).
read_case!(
    channels_points_mapping_uses_the_type_segment_in_the_path,
    channels_points_mapping(ChannelsPointsMappingParams {
        channel_id: 1001,
        point_type: "C".into(),
        point_id: 5,
    }),
    get("/api/channels/1001/C/points/5/mapping"),
    json!({ "instance_id": 3 }), "instance_id" => 3,
);

read_case!(
    rules_list_calls_the_rules_endpoint,
    rules_list(),
    get("/api/rules"),
    json!({ "rules": [] }),
);

read_case!(
    rules_get_uses_the_rule_id_in_the_path,
    rules_get(RuleIdParams { rule_id: 9 }),
    get("/api/rules/9"),
    json!({ "id": 9 }), "id" => 9,
);

read_case!(
    routing_list_calls_the_routing_endpoint,
    routing_list(),
    get("/api/routing"),
    json!({ "routes": [] }),
);

// NOTE: `HistoryClient::query_range` GETs `/data/query` (not
// `/query` -- there's an extra `/data` segment shared with
// `get_latest` below).
read_case!(
    history_query_forwards_the_time_range,
    history_query(HistoryQueryParams {
        series_key: "io:1001:T".into(),
        point_id: "5".into(),
        from: None,
        to: None,
        page: 1,
        size: 50,
    }),
    get("/data/query")
        .and(query_param("series_key", "io:1001:T"))
        .and(query_param("point_id", "5")),
    json!({ "points": [] }),
);

// NOTE: `HistoryClient::get_latest` GETs `/data/latest` (not
// `/latest`).
read_case!(
    history_latest_uses_the_point_id,
    history_latest(HistoryLatestParams { series_key: "io:1001:T".into(), point_id: "5".into() }),
    get("/data/latest")
    .and(query_param("series_key", "io:1001:T"))
    .and(query_param("point_id", "5")),
    json!({ "value": 42.0 }), "value" => 42.0,
);

read_case!(
    models_products_calls_the_products_endpoint,
    models_products(),
    get("/api/products"),
    json!({ "products": [] }),
);

// NOTE: `ModelClient::list_instances` GETs bare `/api/instances` with an
// optional canonical `?product_name=` query string. There is no `/list`
// suffix for the full model response.
read_case!(
    models_instances_forwards_the_product_filter,
    models_instances(ModelsInstancesParams {
        product: Some("ESS".into())
    }),
    get("/api/instances").and(query_param("product_name", "ESS")),
    json!({ "instances": [] }),
);

read_case!(
    templates_list_forwards_the_protocol_filter,
    templates_list(TemplatesListParams {
        protocol: Some("modbus".into())
    }),
    get("/api/templates").and(query_param("protocol", "modbus")),
    json!({ "templates": [] }),
);
