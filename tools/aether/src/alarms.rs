//! Active alerts, alarm rules, historical events and monitoring.

use anyhow::Result;
use clap::Subcommand;
use reqwest::RequestBuilder;
use serde_json::Value;

use crate::output::{print_action, print_value, send_checked_json, send_json};
use crate::transport_security::confirmed_request;

#[derive(Subcommand)]
pub enum AlarmCommands {
    #[command(about = "List currently active alerts")]
    List {
        /// Filter by channel ID
        #[arg(long)]
        channel: Option<i64>,
        /// Filter by warning level (1=low, 2=medium, 3=high)
        #[arg(long)]
        level: Option<i64>,
        /// Keyword search (rule name, channel, point)
        #[arg(long)]
        keyword: Option<String>,
        /// Page number (1-based)
        #[arg(long, default_value = "1")]
        page: i64,
        /// Page size
        #[arg(long, default_value = "50")]
        size: i64,
    },

    #[command(about = "Get details of a specific active alert")]
    Get {
        /// Alert ID
        id: i64,
    },

    #[command(about = "Manually resolve an active alert")]
    Resolve {
        /// Active alert ID
        id: i64,
        /// Confirm that the alert indication may be cleared
        #[arg(long)]
        confirmed: bool,
    },

    #[command(about = "List alarm rules")]
    Rules {
        /// Filter by channel ID
        #[arg(long)]
        channel: Option<i64>,
        /// Show only enabled rules
        #[arg(long)]
        enabled: bool,
        /// Filter by warning level (1=low, 2=medium, 3=high)
        #[arg(long)]
        level: Option<i64>,
        /// Keyword search
        #[arg(long)]
        keyword: Option<String>,
        /// Page number (1-based)
        #[arg(long, default_value = "1")]
        page: i64,
        /// Page size
        #[arg(long, default_value = "50")]
        size: i64,
    },

    #[command(about = "Get details of a specific alarm rule")]
    RuleGet {
        /// Rule ID
        id: i64,
    },

    #[command(about = "List historical alert events")]
    Events {
        /// Filter by rule ID
        #[arg(long)]
        rule: Option<i64>,
        /// Filter by event type: trigger or recovery
        #[arg(long)]
        event_type: Option<String>,
        /// Filter by warning level (1=low, 2=medium, 3=high)
        #[arg(long)]
        level: Option<i64>,
        /// Keyword search
        #[arg(long)]
        keyword: Option<String>,
        /// Page number (1-based)
        #[arg(long, default_value = "1")]
        page: i64,
        /// Page size
        #[arg(long, default_value = "50")]
        size: i64,
    },

    #[command(about = "Show alert count and rule statistics")]
    Stats,

    #[command(about = "Show alarm monitor loop status")]
    Monitor,

    #[command(about = "Create an alarm rule from a JSON file")]
    RuleCreate {
        /// Path to a JSON file matching alarm's CreateRuleRequest
        #[arg(long)]
        file: String,
        /// Confirm this high-risk alarm-policy mutation
        #[arg(long)]
        confirmed: bool,
    },

    #[command(about = "Update an alarm rule from a JSON file (only present fields change)")]
    RuleUpdate {
        /// Rule ID
        id: i64,
        /// Path to a JSON file matching alarm's UpdateRuleRequest
        #[arg(long)]
        file: String,
        /// Confirm this high-risk alarm-policy mutation
        #[arg(long)]
        confirmed: bool,
    },

    #[command(about = "Delete an alarm rule")]
    RuleDelete {
        /// Rule ID
        id: i64,
        /// Confirm this high-risk alarm-policy mutation
        #[arg(long)]
        confirmed: bool,
    },

    #[command(about = "Enable an alarm rule")]
    RuleEnable {
        /// Rule ID
        id: i64,
        /// Confirm this high-risk alarm-policy mutation
        #[arg(long)]
        confirmed: bool,
    },

    #[command(about = "Disable an alarm rule")]
    RuleDisable {
        /// Rule ID
        id: i64,
        /// Confirm this high-risk alarm-policy mutation
        #[arg(long)]
        confirmed: bool,
    },
}

fn read_rule(file: &str) -> Result<Value> {
    let raw = std::fs::read_to_string(file)
        .map_err(|e| anyhow::anyhow!("Failed to read rule file {file}: {e}"))?;
    serde_json::from_str(&raw).map_err(|e| anyhow::anyhow!("Invalid JSON in rule file {file}: {e}"))
}

pub async fn handle_command(cmd: AlarmCommands, base_url: &str, json: bool) -> Result<()> {
    use AlarmCommands::*;

    let client = AlarmClient::new(base_url)?;

    match cmd {
        List {
            channel,
            level,
            keyword,
            page,
            size,
        } => {
            let data = client
                .list_alerts(channel, level, keyword.as_deref(), page, size)
                .await?;
            print_table(&data, json, "No active alerts.", print_alerts);
        },
        Get { id } => print_value(&client.get_alert(id).await?, json),

        Resolve { id, confirmed } => {
            let data = client.resolve_alert(id, confirmed).await?;
            print_action(&data, "Alert resolved", json);
        },
        Rules {
            channel,
            enabled,
            level,
            keyword,
            page,
            size,
        } => {
            let enabled = enabled.then_some(true);
            let data = client
                .list_rules(channel, enabled, level, keyword.as_deref(), page, size)
                .await?;
            print_table(&data, json, "No alarm rules found.", print_rules);
        },
        RuleGet { id } => print_value(&client.get_rule(id).await?, json),

        Events {
            rule,
            event_type,
            level,
            keyword,
            page,
            size,
        } => {
            let event_type = event_type.as_deref();
            let data = client
                .list_events(rule, event_type, level, keyword.as_deref(), page, size)
                .await?;
            print_table(&data, json, "No alert events found.", print_events);
        },
        Stats => print_value(&client.get_statistics().await?, json),

        Monitor => print_value(&client.get_monitor_status().await?, json),

        RuleCreate { file, confirmed } => {
            print_value(
                &client.create_rule(&read_rule(&file)?, confirmed).await?,
                json,
            );
        },
        RuleUpdate {
            id,
            file,
            confirmed,
        } => {
            let body = read_rule(&file)?;
            let data = client.update_rule(id, &body, confirmed).await?;
            print_action(&data, "Rule updated", json);
        },
        RuleDelete { id, confirmed } => {
            let data = client.delete_rule(id, confirmed).await?;
            print_action(&data, "Rule deleted", json);
        },
        RuleEnable { id, confirmed } | RuleDisable { id, confirmed } => {
            let enabled = matches!(cmd, RuleEnable { .. });
            let data = client.set_rule_enabled(id, enabled, confirmed).await?;
            let message = if enabled {
                "Rule enabled"
            } else {
                "Rule disabled"
            };
            print_action(&data, message, json);
        },
    }

    Ok(())
}

// ── Human-readable table printers ────────────────────────────────────────────

fn print_table(data: &Value, json: bool, empty: &str, print_rows: fn(&[Value])) {
    if json {
        crate::output::print_success(data);
        return;
    }
    let page = &data["data"];
    let Some(items) = page["list"].as_array().filter(|items| !items.is_empty()) else {
        println!("{empty}");
        return;
    };
    print_rows(items);
    println!("\nTotal: {}", page["total"].as_i64().unwrap_or_default());
}

fn triggered_at(item: &Value, format: &str) -> String {
    let Some(ts) = item["triggered_at"].as_i64() else {
        return "-".into();
    };
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|dt| dt.format(format).to_string())
        .unwrap_or_else(|| ts.to_string())
}

fn print_alerts(items: &[Value]) {
    println!(
        "{:<6} {:<20} {:<8} {:<10} {:<8} {:<8} Triggered",
        "ID", "Rule", "Level", "Channel", "Type", "Point"
    );
    println!("{}", "-".repeat(80));
    for item in items {
        let level = match item["warning_level"].as_i64() {
            Some(1) => "low",
            Some(2) => "medium",
            Some(3) => "high",
            _ => "?",
        };
        println!(
            "{:<6} {:<20} {:<8} {:<10} {:<8} {:<8} {}",
            item["id"].as_i64().unwrap_or_default(),
            truncate(item["rule_name"].as_str().unwrap_or("-"), 19),
            level,
            item["channel_id"].as_i64().unwrap_or_default(),
            item["data_type"].as_str().unwrap_or("-"),
            item["point_id"].as_i64().unwrap_or_default(),
            triggered_at(item, "%m-%d %H:%M:%S")
        );
    }
}

fn print_rules(items: &[Value]) {
    println!(
        "{:<6} {:<22} {:<8} {:<10} {:<8} {:<5} {:<5} Enabled",
        "ID", "Name", "Level", "Channel", "Type", "Op", "Thresh"
    );
    println!("{}", "-".repeat(80));
    for item in items {
        let value = item["value"]
            .as_f64()
            .map(|v| format!("{v:.2}"))
            .unwrap_or_else(|| "-".into());
        let enabled = match item["enabled"].as_bool() {
            Some(true) => "yes",
            Some(false) => "no",
            None => "-",
        };
        println!(
            "{:<6} {:<22} {:<8} {:<10} {:<8} {:<5} {:<5} {}",
            item["id"].as_i64().unwrap_or_default(),
            truncate(item["rule_name"].as_str().unwrap_or("-"), 21),
            item["warning_level"].as_i64().unwrap_or_default(),
            item["channel_id"].as_i64().unwrap_or_default(),
            item["data_type"].as_str().unwrap_or("-"),
            item["operator"].as_str().unwrap_or("-"),
            value,
            enabled
        );
    }
}

fn print_events(items: &[Value]) {
    println!(
        "{:<6} {:<20} {:<10} {:<8} {:<10} {:<12}",
        "ID", "Rule", "EventType", "Level", "Duration", "TriggeredAt"
    );
    println!("{}", "-".repeat(80));
    for item in items {
        let duration = item["duration"]
            .as_i64()
            .map(|s| format!("{s}s"))
            .unwrap_or_else(|| "-".into());
        println!(
            "{:<6} {:<20} {:<10} {:<8} {:<10} {}",
            item["id"].as_i64().unwrap_or_default(),
            truncate(item["rule_name"].as_str().unwrap_or("-"), 19),
            item["event_type"].as_str().unwrap_or("-"),
            item["warning_level"].as_i64().unwrap_or_default(),
            duration,
            triggered_at(item, "%m-%d %H:%M")
        );
    }
}

fn truncate(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

// ── HTTP client ───────────────────────────────────────────────────────────────

crate::transport_security::service_client!(AlarmClient);

impl AlarmClient {
    fn page(&self, path: &str, page: i64, size: i64) -> RequestBuilder {
        self.client
            .get(format!("{}/{path}", self.base_url))
            .query(&[("page", page), ("page_size", size)])
    }

    async fn list(
        &self,
        request: RequestBuilder,
        level: Option<i64>,
        keyword: Option<&str>,
        label: &str,
    ) -> Result<Value> {
        let request = request
            .query(&[("warning_level", level)])
            .query(&[("keyword", keyword)]);
        let response = self.apply_auth(request)?.send().await?;
        if !response.status().is_success() {
            anyhow::bail!(
                "Failed to list {label}: {} — ensure alarm is running",
                response.status()
            );
        }
        Ok(response.json().await?)
    }

    async fn get_by_id(&self, path: &str, id: i64, label: &str) -> Result<Value> {
        let request = self.client.get(format!("{}/{path}/{id}", self.base_url));
        let response = self.apply_auth(request)?.send().await?;
        if !response.status().is_success() {
            anyhow::bail!("{label} {id} not found (HTTP {})", response.status());
        }
        Ok(response.json().await?)
    }

    async fn send_mutation(
        &self,
        request: RequestBuilder,
        confirmed: bool,
        context: &str,
    ) -> Result<Value> {
        let token = self.alarm_management_token(confirmed)?;
        send_json(confirmed_request(request.bearer_auth(token)), context).await
    }

    pub(crate) async fn list_alerts(
        &self,
        channel: Option<i64>,
        level: Option<i64>,
        keyword: Option<&str>,
        page: i64,
        size: i64,
    ) -> Result<Value> {
        let request = self
            .page("alerts", page, size)
            .query(&[("channel_id", channel)]);
        self.list(request, level, keyword, "alerts").await
    }

    pub(crate) async fn get_alert(&self, id: i64) -> Result<Value> {
        self.get_by_id("alerts", id, "Alert").await
    }

    pub(crate) async fn resolve_alert(&self, id: i64, confirmed: bool) -> Result<Value> {
        let request = self
            .client
            .patch(format!("{}/alerts/{id}/resolve", self.base_url));
        self.send_mutation(request, confirmed, "Failed to resolve active alert")
            .await
    }

    pub(crate) async fn list_rules(
        &self,
        channel: Option<i64>,
        enabled: Option<bool>,
        level: Option<i64>,
        keyword: Option<&str>,
        page: i64,
        size: i64,
    ) -> Result<Value> {
        let request = self
            .page("rules", page, size)
            .query(&[("channel_id", channel)])
            .query(&[("enabled", enabled)]);
        self.list(request, level, keyword, "alarm rules").await
    }

    pub(crate) async fn get_rule(&self, id: i64) -> Result<Value> {
        self.get_by_id("rules", id, "Rule").await
    }

    pub(crate) async fn list_events(
        &self,
        rule: Option<i64>,
        event_type: Option<&str>,
        level: Option<i64>,
        keyword: Option<&str>,
        page: i64,
        size: i64,
    ) -> Result<Value> {
        let request = self
            .page("alert-events", page, size)
            .query(&[("rule_id", rule)])
            .query(&[("event_type", event_type)]);
        self.list(request, level, keyword, "alert events").await
    }

    pub(crate) async fn get_statistics(&self) -> Result<Value> {
        let request = self
            .client
            .get(format!("{}/alert-statistics", self.base_url));
        send_checked_json(self.apply_auth(request)?, "Failed to get alarm statistics").await
    }

    async fn get_monitor_status(&self) -> Result<Value> {
        let request = self.client.get(format!("{}/monitor/status", self.base_url));
        send_checked_json(self.apply_auth(request)?, "Failed to get monitor status").await
    }

    pub(crate) async fn create_rule(&self, body: &Value, confirmed: bool) -> Result<Value> {
        let request = self
            .client
            .post(format!("{}/rules", self.base_url))
            .json(body);
        self.send_mutation(request, confirmed, "Failed to create alarm rule")
            .await
    }

    pub(crate) async fn update_rule(
        &self,
        id: i64,
        body: &Value,
        confirmed: bool,
    ) -> Result<Value> {
        let request = self
            .client
            .put(format!("{}/rules/{id}", self.base_url))
            .json(body);
        self.send_mutation(request, confirmed, "Failed to update alarm rule")
            .await
    }

    pub(crate) async fn delete_rule(&self, id: i64, confirmed: bool) -> Result<Value> {
        let request = self.client.delete(format!("{}/rules/{id}", self.base_url));
        self.send_mutation(request, confirmed, "Failed to delete alarm rule")
            .await
    }

    /// alarm uses PATCH here; automation uses POST for the same semantics on its
    /// own business rules. Do not unify — the services genuinely differ.
    pub(crate) async fn set_rule_enabled(
        &self,
        id: i64,
        enabled: bool,
        confirmed: bool,
    ) -> Result<Value> {
        let action = if enabled { "enable" } else { "disable" };
        let request = self
            .client
            .patch(format!("{}/rules/{id}/{action}", self.base_url));
        self.send_mutation(
            request,
            confirmed,
            &format!("Failed to {action} alarm rule"),
        )
        .await
    }

    fn alarm_management_token(&self, confirmed: bool) -> Result<&str> {
        if !confirmed {
            anyhow::bail!("alarm policy commands require explicit --confirmed");
        }
        crate::transport_security::require_secure_bearer_transport(&self.base_url)?;
        self.access_token.as_deref().ok_or_else(|| {
            anyhow::anyhow!(
                "alarm policy commands require AETHER_ACCESS_TOKEN from an authenticated Admin or Engineer session"
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::AlarmClient;
    use serde_json::json;
    use wiremock::matchers::{body_json, header, header_exists, method, path};
    use wiremock::{Mock, MockBuilder, MockServer, ResponseTemplate};

    #[test]
    fn table_names_stop_at_a_utf8_boundary() {
        let name = "站点温度高报警测试";
        assert_eq!(super::truncate(name, 19), "站点温度高报");
        assert_eq!(super::truncate(name, 21), "站点温度高报警");
        assert_eq!(super::truncate("温度", 19), "温度");
    }

    #[test]
    fn bearer_writes_reject_remote_plaintext_before_token_access() -> anyhow::Result<()> {
        let client = AlarmClient::from_token("http://192.0.2.10:6007", None)?;

        let error = client
            .alarm_management_token(true)
            .expect_err("remote plaintext must fail closed");
        assert!(error.to_string().contains("refusing to send"), "{error:#}");
        Ok(())
    }

    #[tokio::test]
    async fn alarm_rule_mutation_fails_before_http_without_confirmation_or_access_token()
    -> anyhow::Result<()> {
        let server = MockServer::start().await;
        let mut client = AlarmClient::with_access_token(&server.uri(), "signed-access-token")?;
        let error = client
            .create_rule(&json!({}), false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("--confirmed"), "{error}");

        client.access_token = None;
        let error = client.delete_rule(7, true).await.unwrap_err().to_string();
        assert!(error.contains("AETHER_ACCESS_TOKEN"), "{error}");
        assert_eq!(server.received_requests().await.map(|r| r.len()), Some(0));
        Ok(())
    }

    fn write(verb: &'static str, route: &str) -> MockBuilder {
        Mock::given(method(verb))
            .and(path(route))
            .and(header("authorization", "Bearer signed-access-token"))
            .and(header_exists("x-request-id"))
            .and(header("x-aether-confirmed", "true"))
    }

    async fn mock(
        request: MockBuilder,
        response: ResponseTemplate,
    ) -> anyhow::Result<(MockServer, AlarmClient)> {
        let server = MockServer::start().await;
        request
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let client = AlarmClient::with_access_token(&server.uri(), "signed-access-token")?;
        Ok((server, client))
    }

    fn ok(body: serde_json::Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(body)
    }

    fn rejected(status: u16, message: &str) -> ResponseTemplate {
        ResponseTemplate::new(status)
            .set_body_json(json!({"success":false,"message":message,"data":null}))
    }

    #[tokio::test]
    async fn resolve_alert_uses_governed_patch_contract() -> anyhow::Result<()> {
        let response = ok(json!({
            "success": true, "message": "Alert resolved",
            "data": {
                "alert_id": 12, "rule_id": 7, "request_id": "request-1",
                "audit": { "status": "recorded", "retryable": false }
            }
        }));
        let (_server, client) = mock(write("PATCH", "/alerts/12/resolve"), response).await?;
        assert_eq!(
            client.resolve_alert(12, true).await?["data"]["alert_id"],
            12
        );
        Ok(())
    }

    #[tokio::test]
    async fn create_rule_posts_full_body() -> anyhow::Result<()> {
        let body = json!({
            "service_type": "io", "channel_id": 1001, "data_type": "T", "point_id": 5,
            "rule_name": "over-temp", "warning_level": 3, "operator": ">", "value": 85.0,
            "enabled": true, "description": "cell temperature"
        });
        let request = write("POST", "/rules").and(body_json(&body));
        let (_server, client) = mock(request, ok(json!({"id":7}))).await?;
        assert_eq!(client.create_rule(&body, true).await?["id"], 7);
        Ok(())
    }

    #[tokio::test]
    async fn update_rule_uses_put_and_forwards_the_body() -> anyhow::Result<()> {
        let body = json!({"value": 90.0});
        let request = write("PUT", "/rules/7").and(body_json(&body));
        let (_server, client) = mock(request, ok(json!({}))).await?;
        client.update_rule(7, &body, true).await?;
        Ok(())
    }

    #[tokio::test]
    async fn delete_rule_uses_delete() -> anyhow::Result<()> {
        let (_server, client) = mock(write("DELETE", "/rules/7"), ok(json!({}))).await?;
        client.delete_rule(7, true).await?;
        Ok(())
    }

    #[tokio::test]
    async fn enable_uses_patch_on_the_enable_path() -> anyhow::Result<()> {
        let (_server, client) = mock(write("PATCH", "/rules/7/enable"), ok(json!({}))).await?;
        client.set_rule_enabled(7, true, true).await?;
        Ok(())
    }

    #[tokio::test]
    async fn disable_uses_patch_on_the_disable_path() -> anyhow::Result<()> {
        let (_server, client) = mock(write("PATCH", "/rules/7/disable"), ok(json!({}))).await?;
        client.set_rule_enabled(7, false, true).await?;
        Ok(())
    }

    #[tokio::test]
    async fn delete_rule_surfaces_inline_error_message() -> anyhow::Result<()> {
        let response = rejected(404, "Rule 999 not found");
        let (_server, client) = mock(write("DELETE", "/rules/999"), response).await?;
        let err = client.delete_rule(999, true).await.unwrap_err().to_string();
        assert!(err.contains("Rule 999 not found"), "{err}");
        Ok(())
    }

    #[tokio::test]
    async fn create_rule_surfaces_inline_error_message() -> anyhow::Result<()> {
        let response = rejected(400, "Invalid operator. Allowed: >, <, >=, <=, ==, !=");
        let (_server, client) = mock(write("POST", "/rules"), response).await?;
        let body = json!({"operator": "?"});
        let err = client
            .create_rule(&body, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Invalid operator"), "{err}");
        Ok(())
    }

    #[tokio::test]
    async fn update_rule_surfaces_inline_error_message() -> anyhow::Result<()> {
        let response = rejected(404, "Rule 7 not found");
        let (_server, client) = mock(write("PUT", "/rules/7"), response).await?;
        let body = json!({"value":90.0});
        let err = client
            .update_rule(7, &body, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Rule 7 not found"), "{err}");
        Ok(())
    }

    #[tokio::test]
    async fn enable_error_names_the_enable_action() -> anyhow::Result<()> {
        let err = toggle_error(true, "/rules/7/enable").await?;
        assert!(err.contains("Failed to enable alarm rule"), "{err}");
        Ok(())
    }

    #[tokio::test]
    async fn disable_error_names_the_disable_action() -> anyhow::Result<()> {
        let err = toggle_error(false, "/rules/7/disable").await?;
        assert!(err.contains("Failed to disable alarm rule"), "{err}");
        Ok(())
    }

    async fn toggle_error(enabled: bool, route: &str) -> anyhow::Result<String> {
        let (_server, client) = mock(write("PATCH", route), ResponseTemplate::new(500)).await?;
        Ok(client
            .set_rule_enabled(7, enabled, true)
            .await
            .unwrap_err()
            .to_string())
    }

    #[tokio::test]
    async fn reads_attach_bearer_token_when_present() -> anyhow::Result<()> {
        let request = Mock::given(method("GET"))
            .and(path("/rules"))
            .and(header("authorization", "Bearer signed-access-token"));
        let response = ok(json!({"success":true,"data":{"list":[],"total":0}}));
        let (_server, client) = mock(request, response).await?;
        client.list_rules(None, None, None, None, 1, 50).await?;
        Ok(())
    }

    #[tokio::test]
    async fn reads_without_token_carry_no_authorization_header() -> anyhow::Result<()> {
        let request = Mock::given(method("GET"))
            .and(path("/alert-statistics"))
            .and(|request: &wiremock::Request| !request.headers.contains_key("authorization"));
        let response = ok(json!({"success": true, "data": {}}));
        let (_server, mut client) = mock(request, response).await?;
        client.access_token = None;
        client.get_statistics().await?;
        Ok(())
    }
}
