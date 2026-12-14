use super::{
    ChannelClient, ChannelCommands, PointCommands, mutation_receipt_summary,
    reconciliation_receipt_summary,
};
use anyhow::Context;
use clap::Parser;
use reqwest::Client;
use serde_json::{Value, json};
use wiremock::matchers::{body_json, body_partial_json, header, header_exists, method, path};
use wiremock::{Mock, MockBuilder, MockServer, ResponseTemplate};

#[derive(Parser)]
struct ChannelCli {
    #[command(subcommand)]
    command: ChannelCommands,
}

fn parse(args: &str) -> Result<ChannelCommands, clap::Error> {
    let args = std::iter::once("channels").chain(args.split_whitespace());
    Ok(ChannelCli::try_parse_from(args)?.command)
}

#[test]
fn create_is_disabled_by_default_and_requires_explicit_confirmation() -> anyhow::Result<()> {
    let cmd = parse("create --name meter --protocol modbus --params {} --confirmed")?;
    let ChannelCommands::Create {
        enabled, confirmed, ..
    } = cmd
    else {
        anyhow::bail!("expected create command");
    };
    assert!(!enabled, "new channels must be inert by default");
    assert!(confirmed);
    Ok(())
}

#[test]
fn lifecycle_commands_parse_expected_revision_and_confirmation() -> anyhow::Result<()> {
    let cmd = parse("delete 1001 --force --confirmed --expected-revision 7")?;
    let ChannelCommands::Delete {
        force,
        confirmed,
        expected_revision,
        ..
    } = cmd
    else {
        anyhow::bail!("expected delete command");
    };
    assert!(force);
    assert!(confirmed, "--force must not replace --confirmed");
    assert_eq!(expected_revision, 7);
    Ok(())
}

fn assert_revision_required(args: &str) {
    let Err(error) = parse(args) else {
        panic!("{args} accepted without a revision")
    };
    assert!(error.to_string().contains("--expected-revision"), "{error}");
}

#[test]
fn channel_mutation_cli_rejects_a_missing_expected_revision() {
    for args in [
        "update 1001 --name meter-2 --confirmed",
        "delete 1001 --force --confirmed",
        "enable 1001 --confirmed",
        "disable 1001 --confirmed",
    ] {
        assert_revision_required(args);
    }
}

#[test]
fn point_topology_mutations_require_the_same_revision_fence_as_channel_mutations() {
    for args in [
        "points add 1 T 0 --name Power --confirmed",
        "points update 1 T 0 --name Power --confirmed",
        "points remove 1 T 0 --confirmed",
        "points batch 1 --file points.json --confirmed",
    ] {
        assert_revision_required(args);
    }
}

#[test]
fn adding_a_point_accepts_its_protocol_mapping() -> anyhow::Result<()> {
    let mapping = r#"{"slave_id":1,"function_code":3,"register_address":0}"#;
    let cmd = parse(&format!(
        "points add 1 T 0 --name Power --expected-revision 3 --confirmed --protocol-mapping {mapping}"
    ))?;
    let ChannelCommands::Points {
        command: PointCommands::Add {
            protocol_mapping, ..
        },
    } = cmd
    else {
        anyhow::bail!("expected a points add command");
    };
    assert_eq!(protocol_mapping.as_deref(), Some(mapping));
    Ok(())
}

#[test]
fn reconcile_requires_explicit_confirmation_in_the_cli_schema() -> anyhow::Result<()> {
    assert!(matches!(
        parse("reconcile --confirmed")?,
        ChannelCommands::Reconcile { confirmed: true }
    ));
    Ok(())
}

#[test]
fn update_enable_and_disable_parse_revision_guards_and_confirmation() -> anyhow::Result<()> {
    for args in ["update 1001 --name meter-2", "enable 1001", "disable 1001"] {
        let cmd = parse(&format!("{args} --confirmed --expected-revision 7"))?;
        let (confirmed, expected_revision) = match cmd {
            ChannelCommands::Update {
                confirmed,
                expected_revision,
                ..
            }
            | ChannelCommands::Enable {
                confirmed,
                expected_revision,
                ..
            }
            | ChannelCommands::Disable {
                confirmed,
                expected_revision,
                ..
            } => (confirmed, expected_revision),
            _ => anyhow::bail!("expected governed channel mutation"),
        };
        assert!(confirmed);
        assert_eq!(expected_revision, 7);
    }
    Ok(())
}

#[test]
fn typed_receipt_summary_exposes_degraded_runtime_and_incomplete_audit() -> anyhow::Result<()> {
    let response = json!({
        "success": true,
        "data": {
            "channel_id": 1001,
            "request_id": "018f2a74-5700-7f42-9da4-73b247c9c001",
            "operation": "enable",
            "resulting_revision": 8,
            "desired_enabled": true,
            "runtime_projection": "degraded",
            "reconciliation_required": true,
            "completion_audit": {
                "status": "incomplete",
                "retryable": false,
                "message": "terminal audit must be reconciled"
            },
            "retryable": false
        }
    });

    let summary = mutation_receipt_summary(&response)?;
    assert!(summary.contains("desired enabled"), "{summary}");
    assert!(summary.contains("runtime projection degraded"), "{summary}");
    assert!(summary.contains("reconciliation required"), "{summary}");
    assert!(summary.contains("completion audit incomplete"), "{summary}");
    assert!(summary.contains("do not retry automatically"), "{summary}");
    assert!(!summary.contains("connected"), "{summary}");
    Ok(())
}

#[test]
fn typed_reconciliation_receipt_exposes_scope_degradation_and_audit_state() -> anyhow::Result<()> {
    let response = reconciliation_response();

    let receipt = super::parse_reconciliation_receipt(&response)?;
    let summary = reconciliation_receipt_summary(&receipt);
    assert!(summary.contains("all channels"), "{summary}");
    assert!(summary.contains("2 channel(s)"), "{summary}");
    assert!(summary.contains("1 degraded"), "{summary}");
    assert!(summary.contains("reconciliation required"), "{summary}");
    assert!(summary.contains("completion audit incomplete"), "{summary}");
    assert!(summary.contains("do not retry automatically"), "{summary}");
    assert!(!summary.contains("parameters"), "{summary}");
    Ok(())
}

fn reconciliation_response() -> Value {
    json!({
        "success": true,
        "data": {
            "request_id": "018f2a74-5700-7f42-9da4-73b247c9c002",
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
                    "runtime_projection": "active",
                    "reconciliation_required": false
                },
                {
                    "channel_id": 8,
                    "desired": {
                        "status": "absent",
                        "last_revision": 4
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

#[test]
fn reconciliation_rejects_inconsistent_items_and_scope() {
    for (field, value) in [
        ("/data/channel_id", json!(7)),
        ("/data/items/0/desired/revision", json!(0)),
        ("/data/items/0/desired/enabled", Value::Null),
        ("/data/items/1/desired/last_revision", json!(0)),
        ("/data/items/1/reconciliation_required", json!(false)),
        ("/data/degraded_count", json!(0)),
        ("/data/reconciliation_required", json!(false)),
        ("/data/completion_audit/retryable", json!(true)),
    ] {
        let mut response = reconciliation_response();
        let Some(slot) = response.pointer_mut(field) else {
            panic!("missing fixture field {field}")
        };
        *slot = value;
        assert!(
            super::parse_reconciliation_receipt(&response).is_err(),
            "{field}"
        );
    }
}

fn anonymous(server: &MockServer) -> ChannelClient {
    ChannelClient {
        client: Client::new(),
        base_url: server.uri(),
        access_token: None,
    }
}

fn signed(server: &MockServer) -> anyhow::Result<ChannelClient> {
    ChannelClient::with_access_token(&server.uri(), "signed-access-token")
}

fn endpoint(verb: &'static str, route: &str) -> MockBuilder {
    Mock::given(method(verb)).and(path(route))
}

fn channel_write(verb: &'static str, route: &str) -> MockBuilder {
    endpoint(verb, route)
        .and(header("authorization", "Bearer signed-access-token"))
        .and(header_exists("x-request-id"))
        .and(header("x-aether-confirmed", "true"))
}

fn point_write(verb: &'static str, route: &str) -> MockBuilder {
    endpoint(verb, route)
        .and(header("x-aether-confirmed", "true"))
        .and(header("x-aether-expected-revision", "7"))
        .and(header_exists("x-request-id"))
}

async fn requests(server: &MockServer) -> anyhow::Result<Vec<wiremock::Request>> {
    server
        .received_requests()
        .await
        .context("recorded requests")
}

async fn reply(server: &MockServer, request: MockBuilder, status: u16, body: Value) {
    request
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .expect(1)
        .mount(server)
        .await;
}

fn assert_error(result: anyhow::Result<Value>, expected: &str) {
    let error = result.unwrap_err().to_string();
    assert!(error.contains(expected), "{error}");
}

#[tokio::test]
async fn channel_mutation_fails_before_http_without_confirmation_token_or_valid_revision()
-> anyhow::Result<()> {
    let server = MockServer::start().await;
    let client = signed(&server)?;
    for (client, confirmed, expected) in [
        (&client, false, "--confirmed"),
        (&anonymous(&server), true, "AETHER_ACCESS_TOKEN"),
    ] {
        for result in [
            client
                .create_channel(
                    "blocked",
                    "modbus_tcp",
                    json!({}),
                    None,
                    None,
                    false,
                    confirmed,
                )
                .await,
            client
                .update_channel(1001, json!({"name":"blocked"}), confirmed, Some(1))
                .await,
            client.delete_channel(1001, confirmed, Some(1)).await,
            client.set_enabled(1001, true, confirmed, Some(1)).await,
            client.set_enabled(1001, false, confirmed, Some(1)).await,
        ] {
            assert_error(result, expected);
        }
    }
    let result = client
        .update_channel(1001, json!({"name":"meter"}), true, Some(0))
        .await;
    assert_error(result, "at least 1");
    assert_eq!(server.received_requests().await.map(|r| r.len()), Some(0));
    Ok(())
}

#[tokio::test]
async fn channel_mutation_fails_before_http_without_an_expected_revision() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let client = signed(&server)?;
    for result in [
        client
            .update_channel(1001, json!({"name":"blocked"}), true, None)
            .await,
        client.delete_channel(1001, true, None).await,
        client.set_enabled(1001, true, true, None).await,
    ] {
        assert_error(result, "--expected-revision");
    }
    assert_eq!(server.received_requests().await.map(|r| r.len()), Some(0));
    Ok(())
}

#[tokio::test]
async fn reconciliation_fails_before_http_without_confirmation_or_token() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    assert_error(
        signed(&server)?.reconcile_channels(false).await,
        "--confirmed",
    );
    assert_error(
        anonymous(&server).reconcile_channels(true).await,
        "AETHER_ACCESS_TOKEN",
    );
    assert_eq!(server.received_requests().await.map(|r| r.len()), Some(0));
    Ok(())
}

#[test]
fn channel_mutation_never_attaches_bearer_to_remote_plaintext_http() -> anyhow::Result<()> {
    let plaintext =
        ChannelClient::with_access_token("http://192.0.2.10:6001", "signed-access-token")?;
    let error = plaintext
        .validate_mutation(true, None)
        .expect_err("remote plaintext must fail before request construction")
        .to_string();
    assert!(error.contains("non-loopback plaintext"), "{error}");

    let https =
        ChannelClient::with_access_token("https://edge.example.test", "signed-access-token")?;
    assert_eq!(
        https.validate_mutation(true, Some(1))?,
        "signed-access-token"
    );
    Ok(())
}

#[tokio::test]
async fn create_posts_governed_headers_and_defaults_disabled() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let request = channel_write("POST", "/api/channels").and(body_json(json!({
        "name": "meter",
        "protocol": "modbus",
        "parameters": {},
        "enabled": false,
    })));
    reply(&server, request, 200, json!({})).await;

    let client = signed(&server)?;
    client
        .create_channel("meter", "modbus", json!({}), None, None, false, true)
        .await?;

    let requests = requests(&server).await?;
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .headers
            .get("x-aether-expected-revision")
            .is_none(),
        "create has no prior revision and must omit the CAS header"
    );
    Ok(())
}

#[tokio::test]
async fn reconciliation_posts_the_canonical_governed_endpoint_with_a_uuid_request_id()
-> anyhow::Result<()> {
    let server = MockServer::start().await;
    reply(
        &server,
        channel_write("POST", "/api/channels/reconcile"),
        200,
        reconciliation_response(),
    )
    .await;

    let client = signed(&server)?;
    let response = client.reconcile_channels(true).await?;
    assert_eq!(response["data"]["scope"], "all");
    assert_eq!(response["data"]["retryable"], false);

    let requests = requests(&server).await?;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.path(), "/api/channels/reconcile");
    let request_id = requests[0]
        .headers
        .get("x-request-id")
        .context("request ID header")?
        .to_str()?;
    uuid::Uuid::parse_str(request_id)?;
    Ok(())
}

#[tokio::test]
async fn update_delete_and_enabled_forward_revision_and_governance_headers() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let body = json!({"name":"meter"});
    for request in [
        channel_write("PUT", "/api/channels/1001").and(body_json(&body)),
        channel_write("DELETE", "/api/channels/1001"),
        channel_write("PUT", "/api/channels/1001/enabled").and(body_json(json!({"enabled":true}))),
    ] {
        let request = request.and(header("x-aether-expected-revision", "7"));
        reply(&server, request, 200, json!({})).await;
    }
    let client = signed(&server)?;
    client.update_channel(1001, body, true, Some(7)).await?;
    client.delete_channel(1001, true, Some(7)).await?;
    client.set_enabled(1001, true, true, Some(7)).await?;
    Ok(())
}

#[tokio::test]
async fn channel_queries_remain_available_without_an_access_token() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    reply(&server, endpoint("GET", "/api/channels"), 200, json!([])).await;

    let client = anonymous(&server);
    client.list_channels().await?;

    let requests = requests(&server).await?;
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].headers.get("authorization").is_none(),
        "tokenless reads must go out unauthenticated"
    );
    Ok(())
}

#[tokio::test]
async fn channel_reads_attach_bearer_when_a_token_is_present() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let request =
        endpoint("GET", "/api/channels").and(header("authorization", "Bearer signed-access-token"));
    reply(&server, request, 200, json!([])).await;

    let client = signed(&server)?;
    client.list_channels().await?;
    Ok(())
}

#[tokio::test]
async fn authenticated_channel_reads_refuse_remote_plaintext_transport() -> anyhow::Result<()> {
    let client = ChannelClient::with_access_token("http://192.0.2.10:6005", "signed-access-token")?;
    let error = client.list_channels().await.unwrap_err().to_string();
    assert!(error.contains("non-loopback plaintext"), "{error}");
    Ok(())
}

#[tokio::test]
async fn point_reads_attach_bearer_when_a_token_is_present() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let request = endpoint("GET", "/api/channels/1001/points")
        .and(header("authorization", "Bearer signed-access-token"));
    reply(&server, request, 200, json!({})).await;

    let client = signed(&server)?;
    client.list_points(1001, None).await?;
    Ok(())
}

#[tokio::test]
async fn point_reads_remain_available_without_an_access_token() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let request = endpoint("GET", "/api/channels/1001/points");
    reply(&server, request, 200, json!({})).await;

    let client = anonymous(&server);
    client.list_points(1001, None).await?;

    let requests = requests(&server).await?;
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].headers.get("authorization").is_none(),
        "tokenless reads must go out unauthenticated"
    );
    Ok(())
}

#[tokio::test]
async fn set_enabled_puts_enabled_body() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let request =
        endpoint("PUT", "/api/channels/1001/enabled").and(body_json(json!({ "enabled": false })));
    reply(&server, request, 200, json!({})).await;

    let client = signed(&server)?;
    client.set_enabled(1001, false, true, Some(1)).await?;
    Ok(())
}

#[tokio::test]
async fn set_enabled_surfaces_typed_error_message_and_suggestion() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    reply(
        &server,
        endpoint("PUT", "/api/channels/9/enabled"),
        400,
        json!({
            "success": false,
            "error": {
                "code": "CHANNEL_NOT_FOUND",
                "message": "channel 9 missing",
                "suggestion": "run aether sync"
            }
        }),
    )
    .await;

    let client = signed(&server)?;
    let err = client
        .set_enabled(9, true, true, Some(1))
        .await
        .unwrap_err()
        .to_string();

    assert!(err.contains("channel 9 missing"), "{err}");
    assert!(err.contains("run aether sync"), "{err}");
    Ok(())
}

async fn mock_get(route: &str, status: u16, body: Value) -> (MockServer, ChannelClient) {
    let server = MockServer::start().await;
    reply(&server, endpoint("GET", route), status, body).await;
    let client = anonymous(&server);
    (server, client)
}

#[tokio::test]
async fn mappings_gets_the_mappings_path() -> anyhow::Result<()> {
    let (_server, client) =
        mock_get("/api/channels/1001/mappings", 200, json!({"mappings":[]})).await;
    client.mappings(1001).await?;
    Ok(())
}

#[tokio::test]
async fn unmapped_points_gets_the_unmapped_points_path() -> anyhow::Result<()> {
    let (_server, client) = mock_get(
        "/api/channels/1001/unmapped-points",
        200,
        json!({"points":[]}),
    )
    .await;
    client.unmapped_points(1001).await?;
    Ok(())
}

fn missing_channel() -> Value {
    json!({
        "success":false,
        "error":{"code":"CHANNEL_NOT_FOUND","message":"channel 9 missing"}
    })
}

#[tokio::test]
async fn mappings_surfaces_typed_error_message() {
    let (_server, client) = mock_get("/api/channels/9/mappings", 404, missing_channel()).await;
    assert_error(client.mappings(9).await, "channel 9 missing");
}

#[tokio::test]
async fn unmapped_points_surfaces_typed_error_message() {
    let (_server, client) =
        mock_get("/api/channels/9/unmapped-points", 404, missing_channel()).await;
    assert_error(client.unmapped_points(9).await, "channel 9 missing");
}

async fn run_point(client: &ChannelClient, args: &str) -> anyhow::Result<()> {
    let ChannelCommands::Points { command } = parse(&format!("points {args}"))? else {
        anyhow::bail!("expected point command");
    };
    client.handle_points(command, true).await
}

#[tokio::test]
async fn point_mapping_update_replaces_only_the_selected_mapping() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let request = point_write("PUT", "/api/channels/1001/mappings").and(body_json(json!({
        "mode": "replace",
        "mappings": [{"point_id": 5, "four_remote": "T", "protocol_data": {"register_address": 0}}]
    })));
    reply(&server, request, 200, json!({})).await;
    let client = anonymous(&server);
    let flags = r#"--protocol-mapping {"register_address":0} --confirmed --expected-revision 7"#;
    let error = run_point(&client, &format!("update 1001 T 5 --name x {flags}"))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("separately"), "{error}");
    run_point(&client, &format!("update 1001 t 5 {flags}")).await?;
    assert_eq!(requests(&server).await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn points_batch_posts_body_verbatim() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let request = point_write("POST", "/api/channels/1001/points/batch")
        .and(body_json(json!({ "delete": [{ "point_id": 3 }] })));
    reply(&server, request, 200, json!({})).await;

    let client = anonymous(&server);
    let body = json!({ "delete": [{ "point_id": 3 }] });
    assert!(client.points_batch(1001, &body, false, 7).await.is_err());
    assert!(client.points_batch(1001, &body, true, 0).await.is_err());
    assert!(requests(&server).await?.is_empty());
    client.points_batch(1001, &body, true, 7).await?;
    Ok(())
}

#[tokio::test]
async fn point_mutations_send_the_full_governed_contract() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    for verb in ["POST", "PUT", "DELETE"] {
        reply(
            &server,
            point_write(verb, "/api/channels/1001/T/points/5"),
            200,
            json!({}),
        )
        .await;
    }

    let client = anonymous(&server);
    for args in [
        "add 1001 T 5 --name voltage --unit V",
        "update 1001 T 5 --name voltage",
        "remove 1001 T 5",
    ] {
        run_point(
            &client,
            &format!("{args} --confirmed --expected-revision 7"),
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_protocol_mapping_reaches_the_service_as_an_encoded_string() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let request =
        point_write("POST", "/api/channels/1001/T/points/5").and(body_partial_json(json!({
            "protocol_mappings":
                r#"{"function_code":3,"register_address":0,"slave_id":1}"#
        })));
    reply(&server, request, 200, json!({})).await;

    let mapping = r#"{"slave_id":1,"function_code":3,"register_address":0}"#;
    let args = format!(
        "add 1001 T 5 --name power --unit kW --protocol-mapping {mapping} --confirmed --expected-revision 7"
    );
    run_point(&anonymous(&server), &args).await?;
    Ok(())
}

#[tokio::test]
async fn a_malformed_protocol_mapping_fails_before_the_request_is_sent() {
    let server = MockServer::start().await;
    let args = "add 1 T 0 --name power --unit kW --protocol-mapping {oops --confirmed --expected-revision 1";
    let error = run_point(&anonymous(&server), args).await.unwrap_err();
    assert_eq!(server.received_requests().await.map(|r| r.len()), Some(0));
    assert!(error.to_string().contains("not valid JSON"), "{error}");
}

#[tokio::test]
async fn point_mutation_surfaces_conflict_and_recovery_suggestion() {
    let server = MockServer::start().await;
    reply(
        &server,
        endpoint("DELETE", "/api/channels/7/T/points/17"),
        409,
        json!({
            "error": {"message": "revision conflict", "suggestion": "refresh channel 7"}
        }),
    )
    .await;
    let client = anonymous(&server);
    let error = run_point(&client, "remove 7 T 17 --confirmed --expected-revision 1")
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("HTTP 409 Conflict"), "{error}");
    assert!(
        error.contains("revision conflict (suggestion: refresh channel 7)"),
        "{error}"
    );
}

#[tokio::test]
async fn points_batch_surfaces_typed_error_message() {
    let server = MockServer::start().await;
    reply(
        &server,
        endpoint("POST", "/api/channels/1001/points/batch"),
        400,
        json!({
            "success": false,
            "error": { "code": "INVALID_POINT", "message": "point 3 not found" }
        }),
    )
    .await;

    let client = anonymous(&server);
    let body = json!({ "delete": [{ "point_id": 3 }] });
    let err = client
        .points_batch(1001, &body, true, 7)
        .await
        .unwrap_err()
        .to_string();

    assert!(err.contains("point 3 not found"), "{err}");
}

#[tokio::test]
async fn point_mapping_uses_type_in_path() -> anyhow::Result<()> {
    let route = "/api/channels/1001/T/points/5/mapping";
    let (_server, client) = mock_get(route, 200, json!({"instance_id":3})).await;
    assert_eq!(client.point_mapping(1001, "T", 5).await?["instance_id"], 3);
    Ok(())
}

#[tokio::test]
async fn point_mapping_uses_a_different_type_segment() -> anyhow::Result<()> {
    let route = "/api/channels/1001/C/points/5/mapping";
    let (_server, client) = mock_get(route, 200, json!({"instance_id":9})).await;
    assert_eq!(client.point_mapping(1001, "C", 5).await?["instance_id"], 9);
    Ok(())
}

#[tokio::test]
async fn point_mapping_surfaces_typed_error_message() {
    let body = json!({
        "success":false, "error":{"code":"MAPPING_NOT_FOUND","message":"point 5 has no mapping"}
    });
    let (_server, client) = mock_get("/api/channels/1001/T/points/5/mapping", 404, body).await;
    assert_error(
        client.point_mapping(1001, "T", 5).await,
        "point 5 has no mapping",
    );
}
