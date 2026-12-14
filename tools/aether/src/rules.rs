//! Rule management module
//!
//! Provides functionality to manage business rules via HTTP API

use crate::output::{confirm_delete, print_labeled, send_checked, send_checked_json};
use crate::transport_security::{confirmed_request, require_access_token};
use anyhow::Result;
use clap::Subcommand;
use reqwest::RequestBuilder;
use serde_json::Value;

#[derive(Subcommand)]
pub enum RuleCommands {
    /// List all rules
    #[command(about = "List all configured business rules")]
    List {
        /// Show only enabled rules
        #[arg(long)]
        enabled: bool,
    },

    /// Get rule details
    #[command(about = "Show detailed information about a rule")]
    Get {
        /// Rule ID
        rule_id: i64,
    },

    /// Enable a rule
    #[command(about = "Enable a business rule")]
    Enable {
        /// Rule ID
        rule_id: i64,
        /// Confirm this high-risk rule-policy mutation
        #[arg(long)]
        confirmed: bool,
    },

    /// Disable a rule
    #[command(about = "Disable a business rule")]
    Disable {
        /// Rule ID
        rule_id: i64,
        /// Confirm this high-risk rule-policy mutation
        #[arg(long)]
        confirmed: bool,
    },

    /// Execute a rule
    #[command(about = "Execute a rule (evaluate and execute if conditions met)")]
    Execute {
        /// Rule ID
        rule_id: i64,
        /// Confirm that executing the rule may dispatch real device commands
        #[arg(long)]
        confirmed: bool,
    },

    /// Create a new rule (empty shell, configure with 'update')
    #[command(about = "Create a new business rule")]
    Create {
        /// Rule name
        #[arg(long)]
        name: String,
        /// Rule description
        #[arg(long)]
        description: Option<String>,
        /// Confirm this high-risk rule-policy mutation
        #[arg(long)]
        confirmed: bool,
    },

    /// Update rule metadata and/or flow logic
    #[command(about = "Update rule metadata and/or flow logic")]
    Update {
        /// Rule ID
        rule_id: i64,
        /// New rule name
        #[arg(long)]
        name: Option<String>,
        /// New description
        #[arg(long)]
        description: Option<String>,
        /// Enable or disable the rule
        #[arg(long)]
        enabled: Option<bool>,
        /// Rule priority (lower = higher priority)
        #[arg(long)]
        priority: Option<u32>,
        /// Cooldown between executions in milliseconds
        #[arg(long)]
        cooldown_ms: Option<u64>,
        /// Path to Vue Flow JSON file (use '-' for stdin)
        #[arg(long = "flow-json")]
        flow_json: Option<String>,
        /// Confirm this high-risk rule-policy mutation
        #[arg(long)]
        confirmed: bool,
    },

    /// Delete a rule
    #[command(about = "Delete a business rule")]
    Delete {
        /// Rule ID
        rule_id: i64,
        /// Skip confirmation prompt
        #[arg(short, long)]
        force: bool,
        /// Confirm this high-risk rule-policy mutation (`--force` only skips the prompt)
        #[arg(long)]
        confirmed: bool,
    },
}

pub async fn handle_command(cmd: RuleCommands, base_url: &str, json: bool) -> Result<()> {
    let client = RuleClient::new(base_url)?;

    match cmd {
        RuleCommands::List { enabled } => {
            let mut rules = client.list_rules().await?;
            if enabled && let Some(items) = rules.as_array_mut() {
                items.retain(|rule| rule["enabled"] == true);
            }
            print_labeled("Rules", &rules, json)?;
        },
        RuleCommands::Get { rule_id } => {
            let rule = client.get_rule(rule_id).await?;
            print_labeled(format_args!("Rule '{rule_id}'"), &rule, json)?;
        },
        RuleCommands::Enable { rule_id, confirmed }
        | RuleCommands::Disable { rule_id, confirmed } => {
            let enabled = matches!(cmd, RuleCommands::Enable { .. });
            client.set_rule_enabled(rule_id, enabled, confirmed).await?;
            if json {
                crate::output::print_ok();
            } else {
                let state = if enabled { "enabled" } else { "disabled" };
                println!("Rule '{rule_id}' {state}");
            }
        },
        RuleCommands::Execute { rule_id, confirmed } => {
            let result = client.execute_rule(rule_id, confirmed).await?;
            print_labeled(
                format_args!(
                    "Rule '{rule_id}' evaluated; selected commands were accepted or rejected by the local command plane"
                ),
                &result,
                json,
            )?;
        },
        RuleCommands::Create {
            name,
            description,
            confirmed,
        } => {
            let result = client
                .create_rule(&name, description.as_deref(), confirmed)
                .await?;
            print_labeled("Rule created", &result, json)?;
        },
        RuleCommands::Update {
            rule_id,
            name,
            description,
            enabled,
            priority,
            cooldown_ms,
            flow_json,
            confirmed,
        } => {
            let mut body = serde_json::Map::new();
            if let Some(n) = name {
                body.insert("name".into(), Value::String(n));
            }
            if let Some(d) = description {
                body.insert("description".into(), Value::String(d));
            }
            if let Some(e) = enabled {
                body.insert("enabled".into(), Value::Bool(e));
            }
            if let Some(p) = priority {
                body.insert("priority".into(), Value::from(p));
            }
            if let Some(c) = cooldown_ms {
                body.insert("cooldown_ms".into(), Value::from(c));
            }
            if let Some(path) = flow_json {
                let content = if path == "-" {
                    let mut buf = String::new();
                    std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)?;
                    buf
                } else {
                    std::fs::read_to_string(&path)
                        .map_err(|e| anyhow::anyhow!("Failed to read {}: {}", path, e))?
                };
                let flow: Value = serde_json::from_str(&content)
                    .map_err(|e| anyhow::anyhow!("Invalid JSON in flow file: {}", e))?;
                body.insert("flow_json".into(), flow);
            }
            if body.is_empty() {
                anyhow::bail!(
                    "No fields to update. Use --name, --description, --enabled, --priority, --cooldown-ms, or --flow-json"
                );
            }
            let result = client
                .update_rule(rule_id, Value::Object(body), confirmed)
                .await?;
            if json {
                crate::output::print_success(&result);
            } else {
                println!("Rule {} updated", rule_id);
            }
        },
        RuleCommands::Delete {
            rule_id,
            force,
            confirmed,
        } => {
            if !force && !json && !confirm_delete(format_args!("rule {rule_id}"))? {
                return Ok(());
            }
            client.delete_rule(rule_id, confirmed).await?;
            if json {
                crate::output::print_ok();
            } else {
                println!("Rule {} deleted", rule_id);
            }
        },
    }

    Ok(())
}

// HTTP client for rule management
crate::transport_security::service_client!(RuleClient);

impl RuleClient {
    pub(crate) async fn list_rules(&self) -> Result<Value> {
        let request = self.client.get(format!("{}/api/rules", self.base_url));
        let response = self.apply_auth(request)?.send().await?;

        if response.status().is_success() {
            Ok(response.json().await?)
        } else {
            Err(anyhow::anyhow!(
                "Failed to list rules: {} - ensure automation is running (aether services start)",
                response.status()
            ))
        }
    }

    pub(crate) async fn get_rule(&self, rule_id: i64) -> Result<Value> {
        let request = self
            .client
            .get(format!("{}/api/rules/{}", self.base_url, rule_id));
        send_checked_json(self.apply_auth(request)?, "Failed to get rule").await
    }

    pub(crate) async fn set_rule_enabled(
        &self,
        id: i64,
        enabled: bool,
        confirmed: bool,
    ) -> Result<Value> {
        let action = if enabled { "enable" } else { "disable" };
        let request = self
            .client
            .post(format!("{}/api/rules/{id}/{action}", self.base_url));
        self.edit_rule(
            request,
            serde_json::json!({}),
            confirmed,
            &format!("Failed to {action} rule"),
        )
        .await
    }

    pub(crate) async fn execute_rule(&self, rule_id: i64, confirmed: bool) -> Result<Value> {
        let token = self.require_rule_execution_auth(confirmed)?;
        let request = self
            .client
            .post(format!("{}/api/rules/{rule_id}/execute", self.base_url))
            .bearer_auth(token)
            .json(&serde_json::json!({ "confirmed": confirmed }));
        send_checked_json(confirmed_request(request), "Failed to execute rule").await
    }

    pub(crate) async fn create_rule(
        &self,
        name: &str,
        description: Option<&str>,
        confirmed: bool,
    ) -> Result<Value> {
        let mut body = serde_json::json!({ "name": name });
        if let Some(description) = description {
            body["description"] = Value::from(description);
        }
        let request = self.client.post(format!("{}/api/rules", self.base_url));
        self.edit_rule(request, body, confirmed, "Failed to create rule")
            .await
    }

    pub(crate) async fn update_rule(&self, id: i64, body: Value, confirmed: bool) -> Result<Value> {
        let request = self.client.put(format!("{}/api/rules/{id}", self.base_url));
        self.edit_rule(
            request,
            body,
            confirmed,
            &format!("Failed to update rule {id}"),
        )
        .await
    }

    pub(crate) async fn delete_rule(&self, id: i64, confirmed: bool) -> Result<Value> {
        let request = self
            .client
            .delete(format!("{}/api/rules/{id}", self.base_url));
        self.edit_rule(
            request,
            serde_json::json!({}),
            confirmed,
            &format!("Failed to delete rule {id}"),
        )
        .await
    }

    // Only edits need a revision. Validate consent before even querying it.
    async fn edit_rule(
        &self,
        request: RequestBuilder,
        mut body: Value,
        confirmed: bool,
        context: &str,
    ) -> Result<Value> {
        let token = self.require_rule_management_auth(confirmed)?;
        let revision = self.current_rules_revision().await?;
        let fields = body
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("rule update body must be a JSON object"))?;
        fields.insert("confirmed".into(), Value::Bool(true));
        fields.insert("expected_revision".into(), Value::from(revision));
        let request = confirmed_request(request.bearer_auth(token)).json(&body);
        send_checked_json(request, context).await
    }

    fn require_rule_management_auth(&self, confirmed: bool) -> Result<&str> {
        if !confirmed {
            anyhow::bail!("rule management requires explicit --confirmed");
        }
        require_access_token(
            &self.base_url,
            self.access_token.as_deref(),
            "rule management",
        )
    }

    async fn current_rules_revision(&self) -> Result<u64> {
        let request = self
            .client
            .get(format!("{}/api/rules?page=1&page_size=1", self.base_url));
        let response = send_checked(
            self.apply_auth(request)?,
            "Failed to read automation-rules revision",
        )
        .await?;
        let value = response
            .headers()
            .get("x-aether-configuration-revision")
            .or_else(|| response.headers().get(reqwest::header::ETAG))
            .ok_or_else(|| anyhow::anyhow!("rules query did not return a revision header"))?
            .to_str()?
            .trim_matches('"')
            .parse::<u64>()?;
        if value == 0 || value >= i64::MAX as u64 {
            return Err(anyhow::anyhow!("invalid automation-rules revision {value}"));
        }
        Ok(value)
    }

    fn require_rule_execution_auth(&self, confirmed: bool) -> Result<&str> {
        if !confirmed {
            anyhow::bail!("manual rule execution requires explicit confirmation");
        }
        require_access_token(
            &self.base_url,
            self.access_token.as_deref(),
            "manual rule execution",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::RuleClient;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn list_rules_attaches_bearer_when_access_token_is_present() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/rules"))
            .and(header("authorization", "Bearer signed-access-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;

        let client = RuleClient::with_access_token(&server.uri(), "signed-access-token")?;
        client.list_rules().await?;
        Ok(())
    }

    #[tokio::test]
    async fn list_rules_stays_unauthenticated_without_access_token() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/rules"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;

        let client = RuleClient::from_token(&server.uri(), None)?;
        client.list_rules().await?;

        let requests = server
            .received_requests()
            .await
            .ok_or_else(|| anyhow::anyhow!("request recording disabled"))?;
        assert!(
            requests
                .iter()
                .all(|request| !request.headers.contains_key("authorization")),
            "tokenless reads must not carry an authorization header"
        );
        Ok(())
    }

    #[tokio::test]
    async fn rule_edit_checks_confirmation_before_reading_the_revision() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        let client = RuleClient::with_access_token(&server.uri(), "test-token")?;
        assert!(client.set_rule_enabled(7, true, false).await.is_err());
        assert_eq!(server.received_requests().await.map(|r| r.len()), Some(0));
        Ok(())
    }

    #[tokio::test]
    async fn invalid_revision_stops_the_write() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/rules"))
            .respond_with(ResponseTemplate::new(200).insert_header("etag", "\"0\""))
            .expect(1)
            .mount(&server)
            .await;
        let client = RuleClient::with_access_token(&server.uri(), "test-token")?;
        assert!(client.delete_rule(7, true).await.is_err());
        assert_eq!(server.received_requests().await.map(|r| r.len()), Some(1));
        Ok(())
    }

    #[tokio::test]
    async fn execute_rule_sends_the_gateway_confirmation_header() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/rules/7/execute"))
            .and(header("authorization", "Bearer signed-access-token"))
            .and(header("x-aether-confirmed", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let client = RuleClient::with_access_token(&server.uri(), "signed-access-token")?;
        client.execute_rule(7, true).await?;
        Ok(())
    }

    #[test]
    fn bearer_writes_reject_remote_plaintext_before_token_access() -> anyhow::Result<()> {
        let client = RuleClient::from_token("http://192.0.2.10:6002", None)?;

        for result in [
            client.require_rule_management_auth(true),
            client.require_rule_execution_auth(true),
        ] {
            let error = result.expect_err("remote plaintext must fail closed");
            assert!(error.to_string().contains("refusing to send"), "{error:#}");
        }
        Ok(())
    }
}
