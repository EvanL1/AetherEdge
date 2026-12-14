use super::*;
use anyhow::Context;

mod reads;
mod writes;
use serde_json::json;
use wiremock::matchers::{body_json, header, header_exists, method, path, query_param};
use wiremock::{Mock, MockBuilder, MockServer, ResponseTemplate};

#[test]
fn configured_pack_knowledge_requires_the_runtime_manifest() -> anyhow::Result<()> {
    let config = tempfile::tempdir().context("temporary MCP config")?;
    std::fs::write(config.path().join("global.yaml"), "packs: []\n")
        .context("empty Pack selection")?;

    let error = match AetherMcp::from_active_pack_config(
        &test_urls("http://localhost:1"),
        false,
        config.path(),
    ) {
        Ok(_) => panic!("production MCP startup must not use a static runtime fallback"),
        Err(error) => error,
    };

    assert!(error.to_string().contains("runtime-manifest.json"));
    Ok(())
}

#[test]
fn resources_capability_is_advertised() -> anyhow::Result<()> {
    let server = AetherMcp::new(&test_urls("http://localhost:1"), false)?;
    let info = server.get_info();
    assert!(
        info.capabilities.resources.is_some(),
        "resources capability missing from get_info"
    );
    Ok(())
}

fn test_urls(base: &str) -> BaseUrls {
    BaseUrls {
        io: base.to_string(),
        automation: base.to_string(),
        alarm: base.to_string(),
        uplink: base.to_string(),
        history: base.to_string(),
    }
}

#[test]
fn missing_local_installation_degrades_to_the_generic_surface() -> anyhow::Result<()> {
    let server = AetherMcp::from_active_pack_config(
        &test_urls("http://localhost:0"),
        false,
        std::path::Path::new("/nonexistent-aether-config-directory"),
    )
    .context("mcp must start without an on-host runtime installation")?;
    assert!(
        server
            .doc_resources
            .iter()
            .any(|resource| resource.uri.starts_with("aether://docs/")),
        "kernel documentation resources must still be served"
    );
    assert!(
        server
            .doc_resources
            .iter()
            .all(|resource| !resource.uri.starts_with("aether://packs/")),
        "no Pack resources may appear without a local Pack context"
    );
    Ok(())
}

#[test]
fn base_urls_derive_every_domain_from_the_gateway_base() {
    let urls = BaseUrls::from_api_base("http://edge.example.test:6005/");
    assert_eq!(urls.io, "http://edge.example.test:6005/api/v1/io");
    assert_eq!(
        urls.automation,
        "http://edge.example.test:6005/api/v1/automation"
    );
    assert_eq!(urls.alarm, "http://edge.example.test:6005/api/v1/alarm");
    assert_eq!(urls.uplink, "http://edge.example.test:6005/api/v1/uplink");
    assert_eq!(urls.history, "http://edge.example.test:6005/api/v1/history");
}

fn write_mcp(base: &str) -> anyhow::Result<AetherMcp> {
    let mut server = AetherMcp::new(&test_urls(base), true)?;
    let token = "signed-access-token";
    server.channels = ChannelClient::with_access_token(base, token)?;
    server.models = ModelClient::with_access_token(base, token)?;
    server.alarms = AlarmClient::with_access_token(base, token)?;
    server.rules = RuleClient::with_access_token(base, token)?;
    server.routing = RoutingClient::with_access_token(base, token)?;
    Ok(server)
}

fn read_mcp(server: &MockServer) -> anyhow::Result<AetherMcp> {
    AetherMcp::new(&test_urls(&server.uri()), false)
}

fn tool_names(allow_write: bool) -> anyhow::Result<Vec<String>> {
    let mcp = AetherMcp::new(&test_urls("http://localhost:1"), allow_write)?;
    Ok(mcp
        .tool_router
        .list_all()
        .iter()
        .map(|tool| tool.name.to_string())
        .collect())
}

fn get(route: &str) -> MockBuilder {
    Mock::given(method("GET")).and(path(route))
}

fn governed_write(verb: &'static str, route: &str) -> MockBuilder {
    Mock::given(method(verb))
        .and(path(route))
        .and(header("authorization", "Bearer signed-access-token"))
        .and(header_exists("x-request-id"))
        .and(header("x-aether-confirmed", "true"))
}

async fn reply_once(server: &MockServer, request: MockBuilder, body: Value) {
    request
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .expect(1)
        .mount(server)
        .await;
}

async fn mock_rules_revision(server: &MockServer) {
    get("/api/rules")
        .and(query_param("page", "1"))
        .and(query_param("page_size", "1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-aether-configuration-revision", "7")
                .set_body_json(json!({"data": {"list": []}})),
        )
        .expect(1)
        .mount(server)
        .await;
}

/// Mutations deliberately absent from the production MCP catalog. A name
/// stays here until its application capability and exact MCP mapping are
/// both reviewed.
const UNEXPOSED_WRITE_TOOL_NAMES: &[&str] = &[
    "channels_points_batch",
    "net_mqtt_config_set",
    "net_mqtt_reconnect",
    "net_mqtt_disconnect",
    "net_cert_upload",
    "net_cert_delete",
];

#[test]
fn retired_instance_measurement_write_is_absent_from_capability_surfaces() -> anyhow::Result<()> {
    let names = tool_names(true)?;
    assert!(
        !names.contains(&"models_instances_measurement".to_string()),
        "retired live-state write must not be registered as an MCP tool"
    );
    Ok(())
}

#[test]
fn every_exposed_mcp_write_maps_to_a_governed_application_capability() -> anyhow::Result<()> {
    use aether_application::{AuditPolicy, ConfirmationPolicy, OperationKind};

    let catalog = aether_application::capability_catalog();
    for (tool_name, mapped_capability) in MCP_WRITE_CAPABILITY_MAPPING {
        let catalog_capability = catalog
            .iter()
            .copied()
            .find(|capability| capability.name() == mapped_capability.name())
            .unwrap_or_else(|| panic!("{tool_name} maps to a capability absent from catalog"));

        assert_eq!(catalog_capability, mapped_capability, "{tool_name}");
        assert_eq!(
            mapped_capability.kind(),
            OperationKind::Command,
            "{tool_name}"
        );
        assert_eq!(
            mapped_capability.confirmation(),
            ConfirmationPolicy::Always,
            "{tool_name}"
        );
        assert_eq!(
            mapped_capability.audit_policy(),
            AuditPolicy::Required,
            "{tool_name}"
        );
    }

    let read_only = tool_names(false)?;
    let exposed_writes = tool_names(true)?
        .into_iter()
        .filter(|name| !read_only.contains(name))
        .collect::<std::collections::BTreeSet<_>>();
    let mapped_tools = MCP_WRITE_CAPABILITY_MAPPING
        .iter()
        .map(|(tool_name, _)| (*tool_name).to_string())
        .collect::<std::collections::BTreeSet<_>>();

    assert_eq!(exposed_writes, mapped_tools);
    Ok(())
}

fn confirmed_tool<'a>(
    tools: &'a [rmcp::model::Tool],
    name: &str,
    capability: CapabilityDescriptor,
) -> anyhow::Result<&'a rmcp::model::Tool> {
    assert!(
        MCP_WRITE_CAPABILITY_MAPPING.contains(&(name, capability)),
        "missing exact capability mapping for {name}"
    );
    let tool = tools
        .iter()
        .find(|tool| tool.name == name)
        .with_context(|| format!("production write tool is absent: {name}"))?;
    let required = tool
        .input_schema
        .get("required")
        .and_then(Value::as_array)
        .with_context(|| format!("missing required properties for {name}"))?;
    assert!(
        required.iter().any(|field| field == "confirmed"),
        "{name} must require confirmed"
    );
    Ok(tool)
}

#[test]
fn governed_policy_mutations_have_exact_capability_mappings_and_confirmation_schema()
-> anyhow::Result<()> {
    use aether_application::{
        MANAGE_ALARM_RULE_CAPABILITY, MANAGE_RULE_CAPABILITY, RESOLVE_ALERT_CAPABILITY,
    };

    let expected = [
        ("rules_enable", MANAGE_RULE_CAPABILITY),
        ("rules_disable", MANAGE_RULE_CAPABILITY),
        ("rules_create", MANAGE_RULE_CAPABILITY),
        ("rules_update", MANAGE_RULE_CAPABILITY),
        ("rules_delete", MANAGE_RULE_CAPABILITY),
        ("alarms_rule_create", MANAGE_ALARM_RULE_CAPABILITY),
        ("alarms_rule_update", MANAGE_ALARM_RULE_CAPABILITY),
        ("alarms_rule_delete", MANAGE_ALARM_RULE_CAPABILITY),
        ("alarms_rule_enable", MANAGE_ALARM_RULE_CAPABILITY),
        ("alarms_rule_disable", MANAGE_ALARM_RULE_CAPABILITY),
        ("alarms_resolve", RESOLVE_ALERT_CAPABILITY),
    ];

    let tools = AetherMcp::new(&test_urls("http://localhost:1"), true)?
        .tool_router
        .list_all();
    for (tool_name, capability) in expected {
        let tool = confirmed_tool(&tools, tool_name, capability)?;
        let description = tool.description.as_deref().unwrap_or_default();
        assert!(
            description.contains("high-risk"),
            "{tool_name} must disclose its high-risk classification"
        );
        assert!(
            description.contains("clients must not automatically retry an incomplete audit result"),
            "{tool_name} must disclose terminal-audit retry semantics"
        );
    }

    let alert_description = tools
        .iter()
        .find(|tool| tool.name == "alarms_resolve")
        .and_then(|tool| tool.description.as_deref())
        .context("alert-resolution description")?;
    assert!(
        alert_description.contains("clears an operator-visible alert indication"),
        "alert resolution must disclose its indication-clearing risk"
    );
    Ok(())
}

#[test]
fn governed_channel_commands_have_exact_capability_mapping_and_safe_schema() -> anyhow::Result<()> {
    use aether_application::{MANAGE_CHANNEL_CAPABILITY, RECONCILE_CHANNELS_CAPABILITY};

    let expected = [
        ("channels_create", MANAGE_CHANNEL_CAPABILITY),
        ("channels_update", MANAGE_CHANNEL_CAPABILITY),
        ("channels_delete", MANAGE_CHANNEL_CAPABILITY),
        ("channels_enable", MANAGE_CHANNEL_CAPABILITY),
        ("channels_disable", MANAGE_CHANNEL_CAPABILITY),
        ("channels_reconcile", RECONCILE_CHANNELS_CAPABILITY),
    ];
    let tools = AetherMcp::new(&test_urls("http://localhost:1"), true)?
        .tool_router
        .list_all();
    for (tool_name, capability) in expected {
        let tool = confirmed_tool(&tools, tool_name, capability)?;
        let description = tool.description.as_deref().unwrap_or_default();
        assert!(description.contains("high-risk"), "{tool_name}");
        assert!(description.contains("degraded"), "{tool_name}");
        assert!(
            description.contains("must not automatically retry"),
            "{tool_name}"
        );
    }

    let create = tools
        .iter()
        .find(|tool| tool.name == "channels_create")
        .context("create tool")?;
    assert!(
        !create
            .input_schema
            .get("required")
            .and_then(serde_json::Value::as_array)
            .context("create required fields")?
            .iter()
            .any(|name| name == "enabled"),
        "enabled must be optional and default false"
    );
    assert_eq!(
        create
            .input_schema
            .get("properties")
            .and_then(|properties| properties.get("enabled"))
            .and_then(|enabled| enabled.get("default")),
        Some(&serde_json::Value::Bool(false)),
        "enabled schema must advertise the inert false default"
    );
    assert!(
        create
            .input_schema
            .get("properties")
            .and_then(|properties| properties.get("expected_revision"))
            .is_none(),
        "create has no prior revision and must not expose expected_revision"
    );

    for tool_name in [
        "channels_update",
        "channels_delete",
        "channels_enable",
        "channels_disable",
    ] {
        let tool = tools
            .iter()
            .find(|tool| tool.name == tool_name)
            .unwrap_or_else(|| panic!("missing {tool_name}"));
        let revision = tool
            .input_schema
            .get("properties")
            .and_then(|properties| properties.get("expected_revision"))
            .unwrap_or_else(|| panic!("{tool_name} must expose expected_revision"));
        assert_eq!(revision.get("minimum").and_then(Value::as_u64), Some(1));
    }
    Ok(())
}

#[test]
fn read_only_router_has_no_write_tools() -> anyhow::Result<()> {
    let names = tool_names(false)?;

    assert!(names.contains(&"net_mqtt_status".to_string()), "{names:?}");
    assert!(
        !names.contains(&"net_mqtt_config_set".to_string()),
        "{names:?}"
    );
    Ok(())
}

#[test]
fn write_router_is_empty_without_allow_write() -> anyhow::Result<()> {
    let names = tool_names(false)?;

    for (write_tool, _) in MCP_WRITE_CAPABILITY_MAPPING {
        assert!(!names.contains(&write_tool.to_string()), "{names:?}");
    }
    for unexposed_tool in UNEXPOSED_WRITE_TOOL_NAMES {
        assert!(!names.contains(&(*unexposed_tool).to_string()), "{names:?}");
    }
    // Route-count safety net catches a future write tool landing in the
    // wrong impl block or a name collision overwriting a read-only route.
    assert_eq!(names.len(), 23, "{names:?}");
    Ok(())
}

#[test]
fn write_router_is_present_with_allow_write() -> anyhow::Result<()> {
    let names = tool_names(true)?;

    for (write_tool, _) in MCP_WRITE_CAPABILITY_MAPPING {
        assert!(names.contains(&write_tool.to_string()), "{names:?}");
    }
    for unexposed_tool in UNEXPOSED_WRITE_TOOL_NAMES {
        assert!(!names.contains(&(*unexposed_tool).to_string()), "{names:?}");
    }
    // Read-only tools are still present too -- --allow-write ADDS, doesn't replace.
    assert!(names.contains(&"channels_list".to_string()), "{names:?}");
    // Route-count safety net: 23 read-only + 22 governed writes.
    assert_eq!(names.len(), 45, "{names:?}");
    Ok(())
}

#[tokio::test]
async fn net_mqtt_config_set_posts_the_body_verbatim() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    reply_once(
        &server,
        Mock::given(method("POST"))
            .and(path("/mqtt/config"))
            .and(body_json(json!({ "host": "new", "port": 1883 }))),
        json!({ "success": true }),
    )
    .await;

    let mcp = write_mcp(&server.uri())?;
    let result = to_call_result(
        mcp.net
            .mqtt_config_set(&json!({ "host": "new", "port": 1883 }))
            .await,
    );

    assert_ne!(result.is_error, Some(true), "{result:?}");
    Ok(())
}

#[tokio::test]
async fn net_mqtt_reconnect_and_disconnect_hit_their_own_paths() -> anyhow::Result<()> {
    let reconnect_server = MockServer::start().await;
    reply_once(
        &reconnect_server,
        Mock::given(method("POST")).and(path("/mqtt/reconnect")),
        json!({}),
    )
    .await;
    let mcp = write_mcp(&reconnect_server.uri())?;
    let result = to_call_result(mcp.net.mqtt_reconnect().await);
    assert_ne!(result.is_error, Some(true), "{result:?}");

    let disconnect_server = MockServer::start().await;
    reply_once(
        &disconnect_server,
        Mock::given(method("POST")).and(path("/mqtt/disconnect")),
        json!({}),
    )
    .await;
    let mcp = write_mcp(&disconnect_server.uri())?;
    let result = to_call_result(mcp.net.mqtt_disconnect().await);
    assert_ne!(result.is_error, Some(true), "{result:?}");
    Ok(())
}

#[tokio::test]
async fn net_cert_upload_reads_the_file_and_posts_multipart() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    reply_once(
        &server,
        Mock::given(method("POST"))
            .and(path("/certificate/upload"))
            .and(wiremock::matchers::header_regex(
                "content-type",
                "^multipart/form-data; boundary=",
            ))
            .and(wiremock::matchers::body_string_contains(
                "name=\"cert_type\"",
            ))
            .and(wiremock::matchers::body_string_contains("client_key")),
        json!({ "success": true }),
    )
    .await;

    let dir = tempfile::tempdir()?;
    let cert_path = dir.path().join("ca.pem");
    std::fs::write(&cert_path, b"-----BEGIN CERTIFICATE-----\n")?;

    let mcp = write_mcp(&server.uri())?;
    let result = to_call_result(mcp.net.cert_upload("client_key", &cert_path).await);

    assert_ne!(result.is_error, Some(true), "{result:?}");
    Ok(())
}

#[tokio::test]
async fn net_cert_upload_reports_a_missing_file_as_a_visible_tool_error() -> anyhow::Result<()> {
    let mcp = write_mcp("http://127.0.0.1:1")?;
    let result = to_call_result(
        mcp.net
            .cert_upload("ca_cert", Path::new("/nonexistent/ca.pem"))
            .await,
    );

    assert_eq!(result.is_error, Some(true));
    let text = result
        .content
        .iter()
        .find_map(|c| c.as_text().map(|t| t.text.clone()))
        .context("expected text content")?;
    assert!(text.contains("/nonexistent/ca.pem"), "{text}");
    Ok(())
}

#[tokio::test]
async fn net_cert_delete_uses_the_cert_type_in_the_path() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    reply_once(
        &server,
        Mock::given(method("DELETE")).and(path("/certificate/client_key")),
        json!({}),
    )
    .await;

    let mcp = write_mcp(&server.uri())?;
    let result = to_call_result(mcp.net.cert_delete("client_key").await);

    assert_ne!(result.is_error, Some(true), "{result:?}");
    Ok(())
}

#[test]
fn cas_mutation_mcp_schemas_require_expected_revision() -> anyhow::Result<()> {
    for schema in [
        serde_json::to_value(schemars::schema_for!(ChannelsUpdateParams))?,
        serde_json::to_value(schemars::schema_for!(ChannelMutationIdParams))?,
        serde_json::to_value(schemars::schema_for!(RoutingActionUpsertParams))?,
        serde_json::to_value(schemars::schema_for!(RoutingActionDeleteParams))?,
        serde_json::to_value(schemars::schema_for!(RoutingActionSetEnabledParams))?,
    ] {
        let required = schema["required"]
            .as_array()
            .context("object schema must declare required properties")?;
        assert!(
            required
                .iter()
                .any(|property| property == "expected_revision"),
            "expected_revision must be mandatory in MCP mutation schema: {schema}"
        );
    }
    Ok(())
}
