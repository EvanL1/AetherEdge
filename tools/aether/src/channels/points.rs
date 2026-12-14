//! Point reads and topology mutations use the parent channel's URL and revision.

use super::ChannelClient;
use crate::output::{confirm_delete, print_success, print_value, send_json};
use crate::transport_security::confirmed_request;
use anyhow::Result;
use clap::Subcommand;
use reqwest::RequestBuilder;
use serde_json::{Map, Value, json};

fn parse_protocol_mapping(raw: &str) -> Result<Value> {
    serde_json::from_str(raw)
        .map_err(|error| anyhow::anyhow!("--protocol-mapping is not valid JSON: {error}"))
}

#[derive(Subcommand)]
pub enum PointCommands {
    #[command(about = "List points (grouped by T/S/C/A)")]
    List {
        /// Channel ID
        channel_id: u32,
        /// Filter by point type: T, S, C, or A
        #[arg(long, value_name = "TYPE")]
        r#type: Option<String>,
    },

    #[command(about = "Add a point to a channel")]
    Add {
        /// Channel ID
        channel_id: u32,
        /// Point type: T (telemetry), S (signal), C (control), A (adjustment)
        point_type: String,
        /// Point ID
        point_id: u32,
        /// Signal name
        #[arg(long)]
        name: String,
        /// Unit (e.g., V, A, kW)
        #[arg(long, default_value = "")]
        unit: String,
        /// Scale factor
        #[arg(long)]
        scale: Option<f64>,
        /// Description
        #[arg(long)]
        description: Option<String>,
        /// Data type (default: float32 for T/A, bool for S/C)
        #[arg(long)]
        data_type: Option<String>,
        /// Protocol-specific address mapping, as JSON. Modbus example:
        /// '{"slave_id":1,"function_code":3,"register_address":0}'
        #[arg(long, value_name = "JSON")]
        protocol_mapping: Option<String>,
        /// Channel revision this mutation expects, from the latest channel read
        #[arg(long)]
        expected_revision: u64,
        /// Confirm the governed point-topology mutation
        #[arg(long)]
        confirmed: bool,
    },

    #[command(about = "Update a point's attributes")]
    Update {
        /// Channel ID
        channel_id: u32,
        /// Point type: T, S, C, A
        point_type: String,
        /// Point ID
        point_id: u32,
        /// Signal name
        #[arg(long)]
        name: Option<String>,
        /// Unit
        #[arg(long)]
        unit: Option<String>,
        /// Scale factor
        #[arg(long)]
        scale: Option<f64>,
        /// Description
        #[arg(long)]
        description: Option<String>,
        /// Replace the protocol mapping separately from other point attributes
        #[arg(long, value_name = "JSON")]
        protocol_mapping: Option<String>,
        /// Channel revision this mutation expects, from the latest channel read
        #[arg(long)]
        expected_revision: u64,
        /// Confirm the governed point-topology mutation
        #[arg(long)]
        confirmed: bool,
    },

    #[command(about = "Remove a point from a channel")]
    Remove {
        /// Channel ID
        channel_id: u32,
        /// Point type: T, S, C, A
        point_type: String,
        /// Point ID
        point_id: u32,
        /// Force deletion without confirmation
        #[arg(short, long)]
        force: bool,
        /// Channel revision this mutation expects, from the latest channel read
        #[arg(long)]
        expected_revision: u64,
        /// Confirm the governed point-topology mutation
        #[arg(long)]
        confirmed: bool,
    },

    #[command(about = "Batch create/update/delete points from a JSON file")]
    Batch {
        /// Channel ID
        channel_id: u32,
        /// Path to a JSON file: {"create":[],"update":[],"delete":[]}
        #[arg(long)]
        file: String,
        /// Channel revision from the latest channel read
        #[arg(long)]
        expected_revision: u64,
        /// Confirm all operations in this atomic batch
        #[arg(long)]
        confirmed: bool,
    },

    #[command(about = "Show the instance mapping for a single point")]
    Mapping {
        /// Channel ID
        channel_id: u32,
        /// Point type: T | S | C | A
        #[arg(value_parser = ["T", "S", "C", "A"])]
        point_type: String,
        /// Point ID
        point_id: u32,
    },
}

fn print_change(data: &Value, json: bool, message: std::fmt::Arguments<'_>) {
    if json {
        print_success(data);
    } else {
        println!("{message}");
    }
}

impl ChannelClient {
    pub(crate) async fn list_points(
        &self,
        channel_id: u32,
        type_filter: Option<&str>,
    ) -> Result<Value> {
        let mut url = format!("{}/api/channels/{channel_id}/points", self.base_url);
        if let Some(t) = type_filter {
            url.push_str(&format!("?type={t}"));
        }
        let request = self.apply_auth(self.client.get(&url))?;
        send_json(request, "Failed to list points").await
    }

    fn point_url(&self, channel_id: u32, point_type: &str, point_id: u32) -> String {
        format!(
            "{}/api/channels/{channel_id}/{point_type}/points/{point_id}",
            self.base_url
        )
    }

    pub(crate) async fn point_mapping(
        &self,
        channel_id: u32,
        point_type: &str,
        point_id: u32,
    ) -> Result<Value> {
        let url = self.point_url(channel_id, point_type, point_id);
        let request = self.client.get(format!("{url}/mapping"));
        send_json(self.apply_auth(request)?, "Failed to get point mapping").await
    }

    async fn send_point_mutation(
        &self,
        request: RequestBuilder,
        confirmed: bool,
        expected_revision: u64,
        context: &str,
    ) -> Result<Value> {
        if !confirmed {
            anyhow::bail!("point topology mutations require --confirmed");
        }
        if expected_revision == 0 {
            anyhow::bail!("--expected-revision must be at least 1");
        }
        let request = confirmed_request(self.apply_auth(request)?)
            .header("x-aether-expected-revision", expected_revision.to_string());
        send_json(request, context).await
    }

    pub(crate) async fn points_batch(
        &self,
        channel_id: u32,
        body: &Value,
        confirmed: bool,
        expected_revision: u64,
    ) -> Result<Value> {
        let url = format!("{}/api/channels/{channel_id}/points/batch", self.base_url);
        let request = self.client.post(url).json(body);
        self.send_point_mutation(
            request,
            confirmed,
            expected_revision,
            "Failed to apply point batch",
        )
        .await
    }

    pub(super) async fn handle_points(&self, command: PointCommands, json: bool) -> Result<()> {
        match command {
            PointCommands::List { channel_id, r#type } => {
                let data = self.list_points(channel_id, r#type.as_deref()).await?;
                print_value(&data, json);
            },
            PointCommands::Mapping {
                channel_id,
                point_type,
                point_id,
            } => {
                let data = self
                    .point_mapping(channel_id, &point_type, point_id)
                    .await?;
                print_value(&data, json);
            },
            PointCommands::Batch {
                channel_id,
                file,
                confirmed,
                expected_revision,
            } => {
                let raw = std::fs::read_to_string(&file)
                    .map_err(|e| anyhow::anyhow!("Failed to read batch file {file}: {e}"))?;
                let body = serde_json::from_str(&raw)
                    .map_err(|e| anyhow::anyhow!("Invalid JSON in batch file {file}: {e}"))?;
                let data = self
                    .points_batch(channel_id, &body, confirmed, expected_revision)
                    .await?;
                print_value(&data, json);
            },
            PointCommands::Add {
                channel_id,
                point_type,
                point_id,
                name,
                unit,
                scale,
                description,
                data_type,
                protocol_mapping,
                expected_revision,
                confirmed,
            } => {
                let pt = point_type.to_uppercase();
                let default_type = match pt.as_str() {
                    "S" | "C" => "bool",
                    _ => "float32",
                };
                let mut body = json!({
                    "point_id": point_id,
                    "signal_name": name,
                    "unit": unit,
                    "scale": scale.unwrap_or(1.0),
                    "offset": 0.0,
                    "data_type": data_type.as_deref().unwrap_or(default_type),
                    "reverse": false,
                    "description": description.unwrap_or_default()
                });
                if let Some(raw) = protocol_mapping {
                    // Creation takes an encoded JSON string. Replacement takes the object.
                    body["protocol_mappings"] =
                        Value::String(parse_protocol_mapping(&raw)?.to_string());
                }
                let url = self.point_url(channel_id, &pt, point_id);
                let request = self.client.post(url).json(&body);
                let data = self
                    .send_point_mutation(
                        request,
                        confirmed,
                        expected_revision,
                        "Failed to add point",
                    )
                    .await?;
                print_change(
                    &data,
                    json,
                    format_args!("Point {pt}/{point_id} added to channel {channel_id}"),
                );
            },
            PointCommands::Update {
                channel_id,
                point_type,
                point_id,
                name,
                unit,
                scale,
                description,
                protocol_mapping,
                expected_revision,
                confirmed,
            } => {
                let pt = point_type.to_uppercase();
                let mut body = Map::new();
                for (field, value) in [
                    ("signal_name", name),
                    ("unit", unit),
                    ("description", description),
                ] {
                    if let Some(value) = value {
                        body.insert(field.into(), Value::String(value));
                    }
                }
                if let Some(scale) = scale {
                    body.insert("scale".into(), Value::from(scale));
                }
                let request = if let Some(raw) = protocol_mapping {
                    if !body.is_empty() {
                        anyhow::bail!(
                            "Update attributes and protocol mapping separately, reading the channel revision before each change"
                        );
                    }
                    let mapping = parse_protocol_mapping(&raw)?;
                    let url = format!("{}/api/channels/{channel_id}/mappings", self.base_url);
                    self.client.put(url).json(&json!({
                        "mode": "replace",
                        "mappings": [{"point_id": point_id, "four_remote": pt, "protocol_data": mapping}]
                    }))
                } else {
                    anyhow::ensure!(!body.is_empty(), "No fields to update");
                    let url = self.point_url(channel_id, &pt, point_id);
                    self.client.put(url).json(&body)
                };
                let data = self
                    .send_point_mutation(
                        request,
                        confirmed,
                        expected_revision,
                        "Failed to update point",
                    )
                    .await?;
                print_change(
                    &data,
                    json,
                    format_args!("Point {pt}/{point_id} updated on channel {channel_id}"),
                );
            },
            PointCommands::Remove {
                channel_id,
                point_type,
                point_id,
                force,
                expected_revision,
                confirmed,
            } => {
                let pt = point_type.to_uppercase();
                if !force
                    && !json
                    && !confirm_delete(format_args!(
                        "point {pt}/{point_id} from channel {channel_id}"
                    ))?
                {
                    return Ok(());
                }
                let request = self
                    .client
                    .delete(self.point_url(channel_id, &pt, point_id));
                let data = self
                    .send_point_mutation(
                        request,
                        confirmed,
                        expected_revision,
                        "Failed to remove point",
                    )
                    .await?;
                print_change(
                    &data,
                    json,
                    format_args!("Point {pt}/{point_id} removed from channel {channel_id}"),
                );
            },
        }
        Ok(())
    }
}
