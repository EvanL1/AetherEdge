//! Offline import of instances, measurement routes and rules in the site transaction.

use super::{ACTION_ROUTING_SYNC_GUARD, ConfigSyncer, SyncError, SyncResult};
use crate::core::file_utils::load_csv;
use aether_config::automation::AutomationConfig;
use anyhow::{Context, Result};
use serde_json::Value as JsonValue;
use sqlx::{Sqlite, Transaction};
use std::path::Path;
use tracing::{debug, info, warn};

impl ConfigSyncer {
    pub(super) async fn sync_automation_in_transaction(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
    ) -> Result<SyncResult> {
        let mut stats = SyncResult::default();
        let config_dir = self.config_path.join("automation");

        debug!("Sync automation: {:?}", config_dir);

        let yaml_path = config_dir.join("automation.yaml");
        let yaml_content = std::fs::read_to_string(&yaml_path)
            .with_context(|| format!("Failed to read {:?}", yaml_path))?;
        let _automation_config: AutomationConfig =
            serde_yml::from_str(&yaml_content).context("Failed to parse automation.yaml")?;
        let yaml_config = serde_yml::from_str::<JsonValue>(&yaml_content)
            .context("Failed to parse automation.yaml as JSON")?;

        // In force mode: DELETE all rows before INSERT (full replace).
        // In default mode, rows are updated in place and unmatched rows remain.
        if self.force {
            sqlx::query("DELETE FROM service_config WHERE service_name = ?")
                .bind("aether-automation")
                .execute(&mut **tx)
                .await?;

            // Delete in correct order: child tables first, parent tables last
            sqlx::query("DELETE FROM measurement_routing")
                .execute(&mut **tx)
                .await?;

            // Product definitions are filesystem/Pack inputs, not rows owned by
            // the generic kernel schema, so only instance state is cleared.
            sqlx::query("DELETE FROM instances")
                .execute(&mut **tx)
                .await?;

            stats.items_deleted = 3; // Cleared config, measurement routing, and instances
        }

        // Insert service configuration
        let config_count = self
            .insert_service_config(tx, "aether-automation", &yaml_config)
            .await?;
        stats.items_synced += config_count;

        debug!("Config: {}", config_count);

        // Validate external product JSON files if directory exists
        let products_dir = config_dir.join("products");
        if products_dir.is_dir() {
            let product_errors = aether_pack::validate_product_directory(&products_dir);
            for (filename, error) in &product_errors {
                stats.errors.push(SyncError {
                    item: format!("products/{}", filename),
                    error: error.clone(),
                });
            }
            if product_errors.is_empty() {
                // Load once to verify the explicit site-library contract.
                match aether_pack::ProductLibrary::load(Some(&products_dir)) {
                    Ok(lib) => {
                        info!("Products: {} (explicit site library)", lib.len());
                    },
                    Err(e) => {
                        stats.errors.push(SyncError {
                            item: "products/".to_string(),
                            error: format!("Failed to load product library: {}", e),
                        });
                    },
                }
            }
        }

        // Load and sync instances
        let instances_path = config_dir.join("instances.yaml");
        if instances_path.exists() {
            let instances_count = self
                .sync_instances(tx, &instances_path, &config_dir, &mut stats.errors)
                .await?;
            stats.items_synced += instances_count;
            debug!("Instances: {}", instances_count);
        }

        // Load and sync rules (part of automation)
        let rules_dir = config_dir.join("rules");
        // Force mode mirrors the configured rule set exactly. An absent rules
        // directory represents an empty set, so stale database rules must be
        // removed even when there are no files to iterate.
        if self.force {
            sqlx::query("DELETE FROM rules").execute(&mut **tx).await?;
            stats.items_deleted += 1;
        }
        if rules_dir.exists() {
            let rules_count = self.sync_rules(tx, &rules_dir).await?;
            stats.items_synced += rules_count;
            debug!("Rules: {}", rules_count);
        }

        // Update sync timestamp
        self.update_sync_timestamp(tx, "automation").await?;

        // Report errors if any
        if !stats.errors.is_empty() {
            warn!("{} sync errors:", stats.errors.len());
            for error in &stats.errors {
                warn!("  {}: {}", error.item, error.error);
            }
        }

        info!(
            "Automation: {} synced, {} del, {} err",
            stats.items_synced,
            stats.items_deleted,
            stats.errors.len()
        );

        Ok(stats)
    }

    /// Sync instances and their mappings
    async fn sync_instances(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        instances_path: &Path,
        config_dir: &Path,
        errors: &mut Vec<SyncError>,
    ) -> Result<usize> {
        let mut count = 0;

        let yaml_content = std::fs::read_to_string(instances_path)?;
        let instances_data: JsonValue = serde_yml::from_str(&yaml_content)?;

        // Support both array format (recommended) and legacy object format
        if let Some(instances_array) = instances_data.get("instances").and_then(|v| v.as_array()) {
            // Array format: instances: [{instance_id: 1, instance_name: "x", product_name: "y", ...}]
            for instance_data in instances_array {
                // Parse and validate instance_id (required, must be > 0)
                let instance_id = match instance_data.get("instance_id").and_then(|v| v.as_u64()) {
                    Some(id) if id > 0 => id as u32,
                    _ => {
                        errors.push(SyncError {
                            item: "Instance definition".to_string(),
                            error: format!(
                                "Invalid or missing instance_id: {:?}",
                                instance_data.get("instance_id")
                            ),
                        });
                        continue;
                    },
                };

                let instance_name = instance_data
                    .get("instance_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");

                let product_name = instance_data
                    .get("product_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");

                // Validate required fields
                if instance_name.is_empty() {
                    errors.push(SyncError {
                        item: format!("Instance with id {}", instance_id),
                        error: "Missing instance_name".to_string(),
                    });
                    continue;
                }

                if product_name.is_empty() {
                    errors.push(SyncError {
                        item: format!("Instance: {}", instance_name),
                        error: "Missing product_name".to_string(),
                    });
                    continue;
                }

                // Parse optional parent_id for topology hierarchy
                let parent_id = instance_data
                    .get("parent_id")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32);

                count += self
                    .process_single_instance(
                        tx,
                        instance_id,
                        instance_name,
                        product_name,
                        parent_id,
                        config_dir,
                        errors,
                    )
                    .await?;
            }
        } else if let Some(instances) = instances_data.get("instances").and_then(|v| v.as_object())
        {
            // Legacy object format: instances: {instance_name: {product_name: "x", ...}}
            for (instance_name, instance_data) in instances {
                let product_name = instance_data
                    .get("product_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");

                // Generate a new instance_id for legacy format
                let instance_id = self.get_next_instance_id(tx).await?;

                count += self
                    .process_single_instance(
                        tx,
                        instance_id,
                        instance_name,
                        product_name,
                        None,
                        config_dir,
                        errors,
                    )
                    .await?;
            }
        }

        Ok(count)
    }

    /// Process a single instance: load properties, insert into DB, load mappings
    async fn process_single_instance(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        instance_id: u32,
        instance_name: &str,
        product_name: &str,
        parent_id: Option<u32>,
        config_dir: &Path,
        errors: &mut Vec<SyncError>,
    ) -> Result<usize> {
        let mut count = 0;

        // Load properties from instance directory CSV
        let instance_dir = config_dir.join("instances").join(instance_name);
        let properties = Self::load_instance_properties(&instance_dir)
            .with_context(|| format!("Failed to load properties for instance {instance_name}"))?;

        // Since schema v5 the `instances` table no longer has a `properties` column.
        // Properties are stored in the `instance_properties` table keyed by property_id.
        if let Err(e) = sqlx::query(
            "INSERT INTO instances (instance_id, instance_name, product_name, parent_id)
             VALUES (?, ?, ?, ?)
             ON CONFLICT(instance_id) DO UPDATE SET
                 instance_name = excluded.instance_name,
                 product_name = excluded.product_name,
                 parent_id = excluded.parent_id,
                 updated_at = CURRENT_TIMESTAMP",
        )
        .bind(instance_id)
        .bind(instance_name)
        .bind(product_name)
        .bind(parent_id.map(|id| id as i64))
        .execute(&mut **tx)
        .await
        {
            errors.push(SyncError {
                item: format!("Instance: {}", instance_name),
                error: e.to_string(),
            });
            return Ok(0);
        }

        count += 1;

        // Write property values into `instance_properties` (schema v5+).
        // The CSV uses integer `point_index` as property_id. Insert each value
        // as a JSON scalar; skip entries that cannot be parsed as integer ids.
        for (key, value) in &properties {
            if let Ok(property_id) = key.parse::<i64>() {
                let value_json = serde_json::to_string(value).with_context(|| {
                    format!("Failed to serialize property {key} for instance {instance_name}")
                })?;
                sqlx::query(
                    "INSERT INTO instance_properties (instance_id, property_id, value_json)
                     VALUES (?, ?, ?)
                     ON CONFLICT(instance_id, property_id) DO UPDATE SET
                         value_json = excluded.value_json,
                         updated_at = CURRENT_TIMESTAMP",
                )
                .bind(instance_id as i64)
                .bind(property_id)
                .bind(&value_json)
                .execute(&mut **tx)
                .await
                .with_context(|| {
                    format!("Failed to write property {key} for instance {instance_name}")
                })?;
            }
        }

        let mappings_csv = instance_dir.join("channel_routing.csv");
        if mappings_csv.exists() {
            count += self
                .insert_instance_mappings(tx, instance_name, &mappings_csv, errors)
                .await?;
        }

        Ok(count)
    }

    /// Get next available instance_id
    async fn get_next_instance_id(&self, tx: &mut Transaction<'_, Sqlite>) -> Result<u32> {
        let max_id: Option<u32> = sqlx::query_scalar("SELECT MAX(instance_id) FROM instances")
            .fetch_optional(&mut **tx)
            .await?;

        Ok(max_id.unwrap_or(0) + 1)
    }

    fn load_instance_properties(instance_dir: &Path) -> Result<serde_json::Map<String, JsonValue>> {
        let path = instance_dir.join("properties.csv");
        let mut properties = serde_json::Map::new();
        if path.exists() {
            for mut row in load_csv(&path)? {
                if let (Some(index), Some(value)) = (row.remove("point_index"), row.remove("value"))
                {
                    properties.insert(index, JsonValue::String(value));
                }
            }
        }
        Ok(properties)
    }

    /// Insert instance mappings
    async fn insert_instance_mappings(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        instance_name: &str,
        mappings_path: &Path,
        errors: &mut Vec<SyncError>,
    ) -> Result<usize> {
        let mappings = match load_csv(mappings_path) {
            Ok(m) => m,
            Err(e) => {
                errors.push(SyncError {
                    item: format!("CSV file: {}", mappings_path.display()),
                    error: e.to_string(),
                });
                return Ok(0);
            },
        };

        let mut success_count = 0;
        for mapping in &mappings {
            let mut parse_id = |field: &str, context: &str| {
                let number = mapping
                    .get(field)
                    .and_then(|v| v.parse::<i32>().ok())
                    .filter(|&id| id > 0);
                if number.is_none() {
                    errors.push(SyncError {
                        item: format!("Routing {context}"),
                        error: format!("Invalid or missing {field}: {:?}", mapping.get(field)),
                    });
                }
                number
            };

            let Some(channel_id) = parse_id("channel_id", &format!("for {instance_name}")) else {
                continue;
            };
            let channel_type = mapping
                .get("channel_type")
                .map(String::as_str)
                .unwrap_or_default();
            let route_ctx = format!("{channel_id}:{channel_type} for {instance_name}");
            if !matches!(channel_type, "T" | "S" | "C" | "A") {
                errors.push(SyncError {
                    item: format!("Routing {route_ctx}"),
                    error: format!("Invalid channel_type '{channel_type}': must be T, S, C, or A"),
                });
                continue;
            }
            let Some(channel_point_id) = parse_id("channel_point_id", &route_ctx) else {
                continue;
            };
            let Some(instance_point_id) = parse_id("instance_point_id", &route_ctx) else {
                continue;
            };
            let instance_type = mapping
                .get("instance_type")
                .map(String::as_str)
                .unwrap_or_default();

            // Measurement routes remain configuration-owned. Action routes are
            // commands and must pass through the governed application boundary.
            let insert_result = match instance_type {
                "M" => {
                    sqlx::query(
                        "INSERT INTO measurement_routing (instance_id, instance_name, channel_id, channel_type, channel_point_id, measurement_id)
                         VALUES ((SELECT instance_id FROM instances WHERE instance_name = ?), ?, ?, ?, ?, ?)
                         ON CONFLICT(instance_id, measurement_id) DO UPDATE SET
                             instance_name = excluded.instance_name,
                             channel_id = excluded.channel_id,
                             channel_type = excluded.channel_type,
                             channel_point_id = excluded.channel_point_id,
                             updated_at = CURRENT_TIMESTAMP"
                    )
                    .bind(instance_name).bind(instance_name)
                    .bind(channel_id).bind(channel_type).bind(channel_point_id).bind(instance_point_id)
                    .execute(&mut **tx).await
                },
                "A" => {
                    errors.push(SyncError {
                        item: format!("Action routing {route_ctx}:{channel_point_id}"),
                        error: ACTION_ROUTING_SYNC_GUARD.to_owned(),
                    });
                    continue;
                },
                _ => Err(sqlx::Error::Configuration(
                    format!("Invalid instance_type: {}. Must be 'M' or 'A'", instance_type).into(),
                )),
            };

            if let Err(e) = insert_result {
                let kind = if instance_type == "M" {
                    "Measurement"
                } else {
                    "Action"
                };
                errors.push(SyncError {
                    item: format!("{} routing {}:{}", kind, route_ctx, channel_point_id),
                    error: e.to_string(),
                });
                continue;
            }

            success_count += 1;
        }

        Ok(success_count)
    }

    /// Sync rules from JSON/YAML files (vue-flow/node-red compatible)
    async fn sync_rules(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        rules_dir: &Path,
    ) -> Result<usize> {
        let mut count = 0;

        for entry in std::fs::read_dir(rules_dir)? {
            let entry = entry?;
            let path = entry.path();

            let extension = path.extension().and_then(|e| e.to_str());

            // Support both JSON and YAML formats
            let rule_data: JsonValue = match extension {
                Some("json") => {
                    let json_content = std::fs::read_to_string(&path)?;
                    serde_json::from_str(&json_content)?
                },
                Some("yaml") | Some("yml") => {
                    let yaml_content = std::fs::read_to_string(&path)?;
                    serde_yml::from_str(&yaml_content)?
                },
                _ => continue, // Skip non-JSON/YAML files
            };

            // id is auto-generated by SQLite (INTEGER PRIMARY KEY AUTOINCREMENT)
            let name = rule_data
                .get("name")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!("Rule file '{}': expected a non-empty name", path.display())
                })?;
            let description = rule_data.get("description").and_then(JsonValue::as_str);
            let enabled = rule_data
                .get("enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let priority = rule_data
                .get("priority")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);

            let flow_value = rule_data.get("flow_json").unwrap_or(&rule_data);
            // Both flow columns come from the single sanctioned producer so
            // flow_json/nodes_json can never diverge.
            let columns = aether_rules::flow_column_values(flow_value).with_context(|| {
                format!(
                    "Rule '{}' ({}): invalid Vue Flow structure",
                    name,
                    path.file_name().unwrap_or_default().to_string_lossy()
                )
            })?;

            let existing_rule_id: Option<i64> =
                sqlx::query_scalar("SELECT id FROM rules WHERE name = ? ORDER BY id LIMIT 1")
                    .bind(name)
                    .fetch_optional(&mut **tx)
                    .await?;

            if let Some(rule_id) = existing_rule_id {
                sqlx::query(
                    "UPDATE rules SET
                         description = ?,
                         flow_json = ?,
                         nodes_json = ?,
                         enabled = ?,
                         priority = ?,
                         updated_at = CURRENT_TIMESTAMP
                     WHERE id = ?",
                )
                .bind(description)
                .bind(&columns.flow_json)
                .bind(&columns.nodes_json)
                .bind(enabled)
                .bind(priority)
                .bind(rule_id)
                .execute(&mut **tx)
                .await?;
            } else {
                sqlx::query(
                    "INSERT INTO rules (name, description, flow_json, nodes_json, enabled, priority)
                     VALUES (?, ?, ?, ?, ?, ?)",
                )
                .bind(name)
                .bind(description)
                .bind(&columns.flow_json)
                .bind(&columns.nodes_json)
                .bind(enabled)
                .bind(priority)
                .execute(&mut **tx)
                .await?;
            }

            count += 1;
        }

        Ok(count)
    }
}
