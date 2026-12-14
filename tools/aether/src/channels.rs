//! Channel management and runtime reconciliation.

use crate::output::{
    confirm_delete, print_labeled, print_success, print_value, send_checked_json, send_json,
};
use crate::transport_security::{confirmed_request, require_access_token};
use anyhow::Result;
use clap::Subcommand;
use serde::Deserialize;
use serde_json::Value;

mod points;
pub use points::PointCommands;

#[derive(Subcommand)]
pub enum ChannelCommands {
    #[command(about = "List all configured communication channels")]
    List,

    #[command(about = "Get status of a specific channel")]
    Status {
        /// Channel ID
        channel_id: u32,
    },

    #[command(about = "Reconcile all channel runtimes from authoritative desired state")]
    Reconcile {
        /// Explicitly confirm this high-risk runtime reconciliation
        #[arg(long)]
        confirmed: bool,
    },

    #[command(about = "Check communication service health")]
    Health,

    #[command(about = "Create a new communication channel")]
    Create {
        /// Channel name (must be unique)
        #[arg(long)]
        name: String,
        /// Protocol type (for example modbus_tcp, modbus_rtu, di_do, or can)
        #[arg(long)]
        protocol: String,
        /// Protocol parameters as JSON string (e.g. '{"host":"192.168.1.10","port":502}')
        #[arg(long)]
        params: String,
        /// Channel description
        #[arg(long)]
        description: Option<String>,
        /// Start channel immediately (default: false)
        #[arg(long, default_value_t = false, action = clap::ArgAction::Set)]
        enabled: bool,
        /// Override channel ID (auto-assigned if omitted)
        #[arg(long)]
        id: Option<u32>,
        /// Explicitly confirm this high-risk commissioning change
        #[arg(long)]
        confirmed: bool,
    },

    #[command(about = "Update an existing channel's configuration")]
    Update {
        /// Channel ID to update
        channel_id: u32,
        /// New channel name
        #[arg(long)]
        name: Option<String>,
        /// Updated protocol parameters as JSON string
        #[arg(long)]
        params: Option<String>,
        /// Updated description
        #[arg(long)]
        description: Option<String>,
        /// Compare-and-set guard for the current desired-state revision
        #[arg(long)]
        expected_revision: u64,
        /// Explicitly confirm this high-risk commissioning change
        #[arg(long)]
        confirmed: bool,
    },

    /// Delete a channel and its measurement-owned dependents
    #[command(
        about = "Delete a channel and its measurement-owned dependents (action routes must be removed first)"
    )]
    Delete {
        /// Channel ID to delete
        channel_id: u32,
        /// Skip confirmation prompt
        #[arg(short, long)]
        force: bool,
        /// Compare-and-set guard for the current desired-state revision
        #[arg(long)]
        expected_revision: u64,
        /// Explicitly confirm this high-risk commissioning change
        #[arg(long)]
        confirmed: bool,
    },

    #[command(about = "Enable a channel")]
    Enable {
        /// Channel ID
        channel_id: u32,
        /// Compare-and-set guard for the current desired-state revision
        #[arg(long)]
        expected_revision: u64,
        /// Explicitly confirm this high-risk commissioning change
        #[arg(long)]
        confirmed: bool,
    },

    #[command(about = "Disable a channel")]
    Disable {
        /// Channel ID
        channel_id: u32,
        /// Compare-and-set guard for the current desired-state revision
        #[arg(long)]
        expected_revision: u64,
        /// Explicitly confirm this high-risk commissioning change
        #[arg(long)]
        confirmed: bool,
    },

    #[command(about = "Show a channel's point mappings")]
    Mappings {
        /// Channel ID
        channel_id: u32,
    },

    #[command(about = "List points on a channel with no protocol address mapping")]
    UnmappedPoints {
        /// Channel ID
        channel_id: u32,
    },

    #[command(about = "Manage channel points (T/S/C/A)")]
    Points {
        #[command(subcommand)]
        command: PointCommands,
    },
}

fn parse_params(raw: &str) -> Result<Value> {
    serde_json::from_str(raw)
        .map_err(|error| anyhow::anyhow!("--params must be valid JSON: {error}"))
}

pub async fn handle_command(cmd: ChannelCommands, base_url: &str, json: bool) -> Result<()> {
    let client = ChannelClient::new(base_url)?;

    match cmd {
        ChannelCommands::List => {
            let channels = client.list_channels().await?;
            print_labeled("Channels", &channels, json)?;
        },
        ChannelCommands::Status { channel_id } => {
            let status = client.get_channel_status(channel_id).await?;
            print_labeled(format_args!("Channel {channel_id} status"), &status, json)?;
        },
        ChannelCommands::Reconcile { confirmed } => {
            let (response, receipt) = client.reconcile(confirmed).await?;
            if json {
                print_success(&response);
            } else {
                println!("{}", reconciliation_receipt_summary(&receipt));
            }
        },
        ChannelCommands::Health => {
            let health = client.check_health().await?;
            print_labeled("Service health", &health, json)?;
        },
        ChannelCommands::Create {
            name,
            protocol,
            params,
            description,
            enabled,
            id,
            confirmed,
        } => {
            let result = client
                .create_channel(
                    &name,
                    &protocol,
                    parse_params(&params)?,
                    description.as_deref(),
                    id,
                    enabled,
                    confirmed,
                )
                .await?;
            print_mutation_receipt(&result, json)?;
        },
        ChannelCommands::Update {
            channel_id,
            name,
            params,
            description,
            expected_revision,
            confirmed,
        } => {
            let mut body = serde_json::json!({});
            if let Some(name) = name {
                body["name"] = Value::String(name);
            }
            if let Some(params) = params {
                body["parameters"] = parse_params(&params)?;
            }
            if let Some(description) = description {
                body["description"] = Value::String(description);
            }
            let result = client
                .update_channel(channel_id, body, confirmed, Some(expected_revision))
                .await?;
            print_mutation_receipt(&result, json)?;
        },
        ChannelCommands::Delete {
            channel_id,
            force,
            expected_revision,
            confirmed,
        } => {
            client.validate_mutation(confirmed, Some(expected_revision))?;
            if !force && !json && !confirm_delete(format_args!("channel {channel_id}"))? {
                return Ok(());
            }
            let result = client
                .delete_channel(channel_id, confirmed, Some(expected_revision))
                .await?;
            print_mutation_receipt(&result, json)?;
        },
        ChannelCommands::Enable {
            channel_id,
            expected_revision,
            confirmed,
        }
        | ChannelCommands::Disable {
            channel_id,
            expected_revision,
            confirmed,
        } => {
            let enabled = matches!(cmd, ChannelCommands::Enable { .. });
            let data = client
                .set_enabled(channel_id, enabled, confirmed, Some(expected_revision))
                .await?;
            print_mutation_receipt(&data, json)?;
        },
        ChannelCommands::Mappings { channel_id } => {
            print_value(&client.mappings(channel_id).await?, json)
        },
        ChannelCommands::UnmappedPoints { channel_id } => {
            print_value(&client.unmapped_points(channel_id).await?, json)
        },
        ChannelCommands::Points { command } => client.handle_points(command, json).await?,
    }

    Ok(())
}

#[derive(Deserialize)]
struct ChannelMutationEnvelope {
    data: ChannelMutationReceipt,
}

#[derive(Deserialize)]
struct ChannelMutationReceipt {
    channel_id: u32,
    request_id: String,
    operation: String,
    resulting_revision: u64,
    desired_enabled: bool,
    runtime_projection: String,
    reconciliation_required: bool,
    completion_audit: ChannelCompletionAuditReceipt,
    retryable: bool,
}

#[derive(Debug, Deserialize)]
struct ChannelCompletionAuditReceipt {
    status: String,
    retryable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ChannelReconciliationScopeReceipt {
    All,
    One,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ChannelRuntimeProjectionReceipt {
    Stopped,
    ActivationPending,
    Active,
    Degraded,
    Removed,
}

impl ChannelRuntimeProjectionReceipt {
    const fn reconciliation_required(self) -> bool {
        matches!(self, Self::ActivationPending | Self::Degraded)
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum ChannelDesiredStateReceipt {
    Present {
        revision: u64,
        #[serde(rename = "enabled")]
        _enabled: bool,
    },
    Absent {
        last_revision: Option<u64>,
    },
}

#[derive(Debug, Deserialize)]
struct ChannelReconciliationItemReceipt {
    channel_id: u32,
    desired: ChannelDesiredStateReceipt,
    runtime_projection: ChannelRuntimeProjectionReceipt,
    reconciliation_required: bool,
}

#[derive(Debug, Deserialize)]
struct ChannelReconciliationReceipt {
    request_id: String,
    scope: ChannelReconciliationScopeReceipt,
    channel_id: Option<u32>,
    items: Vec<ChannelReconciliationItemReceipt>,
    degraded_count: usize,
    reconciliation_required: bool,
    completion_audit: ChannelCompletionAuditReceipt,
    retryable: bool,
    message: String,
}

#[derive(Deserialize)]
struct ChannelReconciliationEnvelope {
    success: bool,
    data: ChannelReconciliationReceipt,
}

fn mutation_receipt_summary(response: &Value) -> Result<String> {
    let envelope = ChannelMutationEnvelope::deserialize(response)
        .map_err(|error| anyhow::anyhow!("invalid channel mutation receipt: {error}"))?;
    let receipt = envelope.data;
    if receipt.retryable || receipt.completion_audit.retryable {
        anyhow::bail!("invalid channel mutation receipt: channel commands are non-idempotent");
    }
    let desired_state = if receipt.desired_enabled {
        "enabled"
    } else {
        "disabled"
    };
    let reconciliation = if receipt.reconciliation_required {
        "reconciliation required"
    } else {
        "runtime projection reconciled"
    };
    Ok(format!(
        "Channel {} {} accepted at revision {}; desired {}; runtime projection {}; {}; completion audit {}; request {}; do not retry automatically",
        receipt.channel_id,
        receipt.operation,
        receipt.resulting_revision,
        desired_state,
        receipt.runtime_projection,
        reconciliation,
        receipt.completion_audit.status,
        receipt.request_id
    ))
}

fn print_mutation_receipt(response: &Value, json: bool) -> Result<()> {
    if json {
        print_success(response);
    } else {
        println!("{}", mutation_receipt_summary(response)?);
    }
    Ok(())
}

fn parse_reconciliation_receipt(response: &Value) -> Result<ChannelReconciliationReceipt> {
    let envelope = ChannelReconciliationEnvelope::deserialize(response)
        .map_err(|error| anyhow::anyhow!("invalid channel reconciliation receipt: {error}"))?;
    if !envelope.success {
        anyhow::bail!("invalid channel reconciliation receipt: success must be true");
    }

    let receipt = envelope.data;
    match (receipt.scope, receipt.channel_id) {
        (ChannelReconciliationScopeReceipt::All, None)
        | (ChannelReconciliationScopeReceipt::One, Some(_)) => {},
        _ => anyhow::bail!("invalid channel reconciliation receipt: scope and channel_id disagree"),
    }
    uuid::Uuid::parse_str(&receipt.request_id)
        .map_err(|error| anyhow::anyhow!("invalid channel reconciliation request_id: {error}"))?;
    if receipt.retryable || receipt.completion_audit.retryable {
        anyhow::bail!("invalid channel reconciliation receipt: reconciliation is non-idempotent");
    }
    if receipt.message.trim().is_empty() {
        anyhow::bail!("invalid channel reconciliation receipt: message must not be empty");
    }

    let mut computed_degraded_count = 0;
    let mut computed_reconciliation_required = false;
    for item in &receipt.items {
        if item.channel_id > 9_999 {
            anyhow::bail!(
                "invalid channel reconciliation receipt: channel ID {} exceeds 9999",
                item.channel_id
            );
        }
        match item.desired {
            ChannelDesiredStateReceipt::Present { revision: 0, .. } => anyhow::bail!(
                "invalid channel reconciliation receipt: desired revision must be at least 1"
            ),
            ChannelDesiredStateReceipt::Absent {
                last_revision: Some(0),
            } => anyhow::bail!(
                "invalid channel reconciliation receipt: last revision must be at least 1"
            ),
            _ => {},
        }
        if item.runtime_projection == ChannelRuntimeProjectionReceipt::Degraded {
            computed_degraded_count += 1;
        }
        if item.reconciliation_required != item.runtime_projection.reconciliation_required() {
            anyhow::bail!(
                "invalid channel reconciliation receipt: channel {} projection and reconciliation flag disagree",
                item.channel_id
            );
        }
        computed_reconciliation_required |= item.reconciliation_required;
    }
    if receipt.degraded_count != computed_degraded_count {
        anyhow::bail!(
            "invalid channel reconciliation receipt: degraded_count does not match items"
        );
    }
    if receipt.reconciliation_required != computed_reconciliation_required {
        anyhow::bail!(
            "invalid channel reconciliation receipt: reconciliation_required does not match items"
        );
    }

    Ok(receipt)
}

fn reconciliation_receipt_summary(receipt: &ChannelReconciliationReceipt) -> String {
    let scope = match receipt.channel_id {
        Some(id) => format!("channel {id}"),
        None => "all channels".to_string(),
    };
    let reconciliation = if receipt.reconciliation_required {
        "reconciliation required"
    } else {
        "runtime projections reconciled"
    };
    format!(
        "Runtime reconciliation for {scope} accepted: {} channel(s), {} degraded; {reconciliation}; completion audit {}; request {}; do not retry automatically",
        receipt.items.len(),
        receipt.degraded_count,
        receipt.completion_audit.status,
        receipt.request_id
    )
}

// HTTP client for channel management
crate::transport_security::service_client!(ChannelClient);

impl ChannelClient {
    pub(crate) async fn list_channels(&self) -> Result<Value> {
        let request = self.client.get(format!("{}/api/channels", self.base_url));
        let response = self.apply_auth(request)?.send().await?;

        if response.status().is_success() {
            Ok(response.json().await?)
        } else {
            Err(anyhow::anyhow!(
                "Failed to get channels: {} - ensure io is running (aether services start)",
                response.status()
            ))
        }
    }

    async fn channel_get(&self, channel_id: u32, path: &str, context: &str) -> Result<Value> {
        let url = format!("{}/api/channels/{channel_id}/{path}", self.base_url);
        send_json(self.apply_auth(self.client.get(url))?, context).await
    }

    pub(crate) async fn get_channel_status(&self, channel_id: u32) -> Result<Value> {
        self.channel_get(channel_id, "status", "Failed to get channel status")
            .await
    }

    pub(crate) async fn mappings(&self, channel_id: u32) -> Result<Value> {
        self.channel_get(channel_id, "mappings", "Failed to get channel mappings")
            .await
    }

    pub(crate) async fn unmapped_points(&self, channel_id: u32) -> Result<Value> {
        self.channel_get(
            channel_id,
            "unmapped-points",
            "Failed to get unmapped points",
        )
        .await
    }

    pub(crate) async fn reconcile_channels(&self, confirmed: bool) -> Result<Value> {
        let (response, _) = self.reconcile(confirmed).await?;
        Ok(response)
    }

    async fn reconcile(&self, confirmed: bool) -> Result<(Value, ChannelReconciliationReceipt)> {
        let request = self
            .client
            .post(format!("{}/api/channels/reconcile", self.base_url));
        let request = self.governed_request(request, confirmed, None)?;
        let value = send_json(request, "Failed to reconcile channel runtimes").await?;
        let receipt = parse_reconciliation_receipt(&value)?;
        if receipt.scope != ChannelReconciliationScopeReceipt::All {
            anyhow::bail!(
                "invalid channel reconciliation receipt: full reconciliation must report scope=all"
            );
        }
        Ok((value, receipt))
    }

    async fn check_health(&self) -> Result<Value> {
        let request = self.client.get(format!("{}/health", self.base_url));
        send_checked_json(self.apply_auth(request)?, "Service unhealthy").await
    }

    pub(crate) async fn create_channel(
        &self,
        name: &str,
        protocol: &str,
        parameters: Value,
        description: Option<&str>,
        id: Option<u32>,
        enabled: bool,
        confirmed: bool,
    ) -> Result<Value> {
        let mut body = serde_json::json!({
            "name": name,
            "protocol": protocol,
            "parameters": parameters,
            "enabled": enabled,
        });
        if let Some(desc) = description {
            body["description"] = Value::String(desc.to_string());
        }
        if let Some(channel_id) = id {
            body["channel_id"] = Value::Number(channel_id.into());
        }
        let request = self
            .client
            .post(format!("{}/api/channels", self.base_url))
            .json(&body);
        let request = self.governed_request(request, confirmed, None)?;
        send_json(request, "Failed to create channel").await
    }

    pub(crate) async fn update_channel(
        &self,
        channel_id: u32,
        body: Value,
        confirmed: bool,
        expected_revision: Option<u64>,
    ) -> Result<Value> {
        let request = self
            .client
            .put(format!("{}/api/channels/{channel_id}", self.base_url))
            .json(&body);
        let request = self.governed_revisioned_request(request, confirmed, expected_revision)?;
        send_json(request, &format!("Failed to update channel {channel_id}")).await
    }

    pub(crate) async fn delete_channel(
        &self,
        channel_id: u32,
        confirmed: bool,
        expected_revision: Option<u64>,
    ) -> Result<Value> {
        let request = self
            .client
            .delete(format!("{}/api/channels/{channel_id}", self.base_url));
        let request = self.governed_revisioned_request(request, confirmed, expected_revision)?;
        send_json(request, &format!("Failed to delete channel {channel_id}")).await
    }

    pub(crate) async fn set_enabled(
        &self,
        channel_id: u32,
        enabled: bool,
        confirmed: bool,
        expected_revision: Option<u64>,
    ) -> Result<Value> {
        let request = self
            .client
            .put(format!(
                "{}/api/channels/{channel_id}/enabled",
                self.base_url
            ))
            .json(&serde_json::json!({ "enabled": enabled }));
        let request = self.governed_revisioned_request(request, confirmed, expected_revision)?;
        send_json(request, "Failed to set channel enabled state").await
    }

    fn validate_mutation(&self, confirmed: bool, expected_revision: Option<u64>) -> Result<&str> {
        if !confirmed {
            anyhow::bail!("channel management requires explicit --confirmed");
        }
        if expected_revision == Some(0) {
            anyhow::bail!("--expected-revision must be at least 1");
        }
        require_access_token(
            &self.base_url,
            self.access_token.as_deref(),
            "channel management",
        )
    }

    fn governed_request(
        &self,
        request: reqwest::RequestBuilder,
        confirmed: bool,
        expected_revision: Option<u64>,
    ) -> Result<reqwest::RequestBuilder> {
        let token = self.validate_mutation(confirmed, expected_revision)?;
        let mut request = confirmed_request(request.bearer_auth(token));
        if let Some(revision) = expected_revision {
            request = request.header("x-aether-expected-revision", revision.to_string());
        }
        Ok(request)
    }

    fn governed_revisioned_request(
        &self,
        request: reqwest::RequestBuilder,
        confirmed: bool,
        expected_revision: Option<u64>,
    ) -> Result<reqwest::RequestBuilder> {
        let revision = expected_revision.ok_or_else(|| {
            anyhow::anyhow!(
                "online channel mutations require --expected-revision from the latest channel read"
            )
        })?;
        self.governed_request(request, confirmed, Some(revision))
    }
}

#[cfg(test)]
mod tests;
