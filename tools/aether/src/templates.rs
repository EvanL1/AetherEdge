//! Template management module
//!
//! Provides functionality to manage channel templates via HTTP API

use crate::output::{confirm_delete, print_labeled, send_checked, send_checked_json};
use anyhow::Result;
use clap::Subcommand;
use serde_json::Value;
use tracing::info;

#[derive(Subcommand)]
pub enum TemplateCommands {
    /// List all templates
    #[command(about = "List all channel templates")]
    List {
        /// Filter by protocol type
        #[arg(short, long)]
        protocol: Option<String>,
    },

    /// Get template details
    #[command(about = "Show detailed information about a template")]
    Get {
        /// Template ID
        id: i64,
    },

    /// Create template from channel snapshot
    #[command(about = "Snapshot a channel's configuration as a reusable template")]
    Snapshot {
        /// Source channel ID to snapshot
        channel_id: u32,
        /// Template name
        #[arg(short, long)]
        name: String,
        /// Template description
        #[arg(short, long)]
        description: Option<String>,
    },

    /// Apply template to a channel
    #[command(about = "Apply a template to a target channel")]
    Apply {
        /// Template ID
        template_id: i64,
        /// Target channel ID
        channel_id: u32,
        /// Clear existing points before applying
        #[arg(long)]
        clear: bool,
        /// Override slave ID for Modbus
        #[arg(long)]
        slave_id: Option<u8>,
    },

    /// Delete a template
    #[command(about = "Delete a channel template")]
    Delete {
        /// Template ID
        id: i64,
        /// Force deletion without confirmation
        #[arg(short, long)]
        force: bool,
    },
}

pub async fn handle_command(cmd: TemplateCommands, base_url: &str, json: bool) -> Result<()> {
    let client = TemplateClient::new(base_url)?;

    match cmd {
        TemplateCommands::List { protocol } => {
            let templates = client.list_templates(protocol.as_deref()).await?;
            print_labeled("Templates", &templates, json)
        },
        TemplateCommands::Get { id } => {
            let template = client.get_template(id).await?;
            print_labeled(format_args!("Template {id}"), &template, json)
        },
        TemplateCommands::Snapshot {
            channel_id,
            name,
            description,
        } => {
            let result = client
                .snapshot_channel(channel_id, &name, description)
                .await?;
            print_labeled(
                format_args!("Template created from channel {channel_id}"),
                &result,
                json,
            )
        },
        TemplateCommands::Apply {
            template_id,
            channel_id,
            clear,
            slave_id,
        } => {
            let result = client
                .apply_template(template_id, channel_id, clear, slave_id)
                .await?;
            print_labeled(
                format_args!("Template {template_id} applied to channel {channel_id}"),
                &result,
                json,
            )
        },
        TemplateCommands::Delete { id, force } => handle_delete(&client, id, force, json).await,
    }
}

async fn handle_delete(client: &TemplateClient, id: i64, force: bool, json: bool) -> Result<()> {
    if !force && !json && !confirm_delete(format_args!("template {id}"))? {
        return Ok(());
    }
    client.delete_template(id).await?;
    if json {
        crate::output::print_ok();
    } else {
        info!("Template {} deleted", id);
    }
    Ok(())
}

crate::transport_security::service_client!(TemplateClient);

impl TemplateClient {
    pub(crate) async fn list_templates(&self, protocol: Option<&str>) -> Result<Value> {
        let mut url = format!("{}/api/templates", self.base_url);
        if let Some(p) = protocol {
            url.push_str(&format!("?protocol={}", p));
        }
        let response = self.apply_auth(self.client.get(&url))?.send().await?;
        if response.status().is_success() {
            Ok(response.json().await?)
        } else {
            Err(anyhow::anyhow!(
                "Failed to list templates: {} - ensure io is running",
                response.status()
            ))
        }
    }

    async fn get_template(&self, id: i64) -> Result<Value> {
        let request = self
            .client
            .get(format!("{}/api/templates/{}", self.base_url, id));
        send_checked_json(self.apply_auth(request)?, "Failed to get template").await
    }

    #[allow(clippy::disallowed_methods)]
    async fn snapshot_channel(
        &self,
        channel_id: u32,
        name: &str,
        description: Option<String>,
    ) -> Result<Value> {
        let url = format!(
            "{}/api/templates/from-channel/{}",
            self.base_url, channel_id
        );
        let mut body = serde_json::json!({ "name": name });
        if let Some(d) = description {
            body["description"] = serde_json::json!(d);
        }
        self.post(&url, &body, "Failed to snapshot channel").await
    }

    #[allow(clippy::disallowed_methods)]
    async fn apply_template(
        &self,
        template_id: i64,
        channel_id: u32,
        clear: bool,
        slave_id: Option<u8>,
    ) -> Result<Value> {
        let mut body = serde_json::json!({});
        if clear {
            body["clear_existing"] = serde_json::json!(true);
        }
        if let Some(sid) = slave_id {
            body["slave_id_override"] = serde_json::json!(sid);
        }
        let url = format!(
            "{}/api/templates/{template_id}/apply/{channel_id}",
            self.base_url
        );
        self.post(&url, &body, "Failed to apply template").await
    }

    async fn post(&self, url: &str, body: &Value, context: &str) -> Result<Value> {
        let request = self
            .client
            .post(url)
            .json(body)
            .header("x-aether-confirmed", "true");
        let response = self.apply_auth(request)?.send().await?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            anyhow::bail!("{context}: {status} - {text}");
        }
        Ok(response.json().await?)
    }

    async fn delete_template(&self, id: i64) -> Result<()> {
        let request = self
            .client
            .delete(format!("{}/api/templates/{}", self.base_url, id))
            .header("x-aether-confirmed", "true");
        send_checked(self.apply_auth(request)?, "Failed to delete template").await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::TemplateClient;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn template_reads_attach_bearer_when_a_token_is_present() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/templates"))
            .and(header("authorization", "Bearer signed-access-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;

        let client = TemplateClient::with_access_token(&server.uri(), "signed-access-token")?;
        client.list_templates(None).await?;
        Ok(())
    }

    #[tokio::test]
    async fn template_reads_remain_available_without_an_access_token() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/templates"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;

        let client = TemplateClient::from_token(&server.uri(), None)?;
        client.list_templates(None).await?;

        let requests = server
            .received_requests()
            .await
            .ok_or_else(|| anyhow::anyhow!("request recording disabled"))?;
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].headers.get("authorization").is_none(),
            "tokenless reads must go out unauthenticated"
        );
        Ok(())
    }

    #[tokio::test]
    async fn template_mutations_send_the_confirmed_header() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/templates/from-channel/7"))
            .and(header("x-aether-confirmed", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/templates/1/apply/7"))
            .and(header("x-aether-confirmed", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/api/templates/1"))
            .and(header("x-aether-confirmed", "true"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let client = TemplateClient::from_token(&server.uri(), None)?;
        client.snapshot_channel(7, "snap", None).await?;
        client.apply_template(1, 7, false, None).await?;
        client.delete_template(1).await?;
        Ok(())
    }

    #[tokio::test]
    async fn authenticated_template_reads_refuse_remote_plaintext_transport() -> anyhow::Result<()>
    {
        let client =
            TemplateClient::with_access_token("http://192.0.2.10:6005", "signed-access-token")?;
        let error = client.list_templates(None).await.unwrap_err().to_string();
        assert!(error.contains("non-loopback plaintext"), "{error}");
        Ok(())
    }
}
