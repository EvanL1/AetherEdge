//! Configuration export module
//!
//! This module provides functionality to export configuration from the SQLite
//! database back to YAML/CSV files.

use anyhow::{Context, Result};
use common::{ApiConfig, BaseServiceConfig, LoggingConfig, service_ports};
use sqlx::{Row, SqlitePool, sqlite::SqliteRow};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;
use tracing::{debug, info};

// Cross-platform config schema (shared with io/automation via aether-config).
use aether_config::automation::{AutomationConfig, RuleConfig, RuleCore, RulesConfig};
use aether_config::io::{ChannelConfig, ChannelCore, IoConfig, StoredChannelConfig};

/// CSV column headers for point exports
const POINT_CSV_HEADERS: [&str; 8] = [
    "point_id",
    "signal_name",
    "scale",
    "offset",
    "unit",
    "reverse",
    "data_type",
    "description",
];

/// CSV column headers for instance mapping exports
const INSTANCE_MAPPING_CSV_HEADERS: [&str; 6] = [
    "channel_id",
    "channel_type",
    "channel_point_id",
    "instance_type",
    "instance_point_id",
    "description",
];

/// Result type for export operations
#[derive(Debug, Default)]
pub struct ExportResult {
    pub files_exported: Vec<String>,
    pub records_exported: usize,
}

/// Configuration exporter
pub struct ConfigExporter {
    pool: SqlitePool,
}

impl ConfigExporter {
    /// Create a new exporter
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Export configuration for a specific service
    pub async fn export_service(
        &self,
        service: &str,
        output_dir: impl AsRef<Path>,
    ) -> Result<ExportResult> {
        info!("Export: {}", service);

        let output_dir = output_dir.as_ref();

        // Ensure output directory exists
        std::fs::create_dir_all(output_dir).context("Failed to create output directory")?;

        debug!("Exporting to directory: {:?}", output_dir);

        let result = match service {
            "global" => self.export_global(output_dir).await?,
            "aether-io" => self.export_io(output_dir).await?,
            "aether-automation" => self.export_automation(output_dir).await?,
            "rules" => self.export_rules(output_dir).await?,
            _ => {
                return Err(anyhow::anyhow!("Unknown service: {}", service));
            },
        };

        info!(
            "{}: {} files, {} records",
            service,
            result.files_exported.len(),
            result.records_exported
        );
        Ok(result)
    }

    async fn export_global(&self, output_dir: &Path) -> Result<ExportResult> {
        let mut result = ExportResult::default();

        let rows = sqlx::query(
            "SELECT key, value, type FROM service_config WHERE service_name = 'global' ORDER BY key",
        )
        .fetch_all(&self.pool)
        .await?;

        // Build nested structure from dot-separated keys
        let mut root = serde_yml::Mapping::new();
        for row in &rows {
            let key: String = row.try_get("key")?;
            let value: String = row.try_get("value")?;
            let type_hint: Option<String> = row.try_get("type").ok();

            let yaml_value = match type_hint.as_deref() {
                Some("integer") | Some("int") => value
                    .parse::<i64>()
                    .map(|n| serde_yml::Value::Number(n.into()))
                    .unwrap_or(serde_yml::Value::String(value)),
                Some("boolean") | Some("bool") => {
                    serde_yml::Value::Bool(value.eq_ignore_ascii_case("true") || value == "1")
                },
                Some("float") => value
                    .parse::<f64>()
                    .ok()
                    .map(|f| serde_yml::Value::Number(f.into()))
                    .unwrap_or(serde_yml::Value::String(value)),
                _ => {
                    if let Ok(n) = value.parse::<i64>() {
                        serde_yml::Value::Number(n.into())
                    } else if value.eq_ignore_ascii_case("true")
                        || value.eq_ignore_ascii_case("false")
                    {
                        serde_yml::Value::Bool(value.eq_ignore_ascii_case("true"))
                    } else {
                        serde_yml::Value::String(value)
                    }
                },
            };

            let parts: Vec<&str> = key.split('.').collect();
            insert_nested(&mut root, &parts, yaml_value);
        }

        let yaml_path = output_dir.join("global.yaml");
        let yaml_content = serde_yml::to_string(&root)?;
        std::fs::write(&yaml_path, yaml_content)?;
        result.files_exported.push("global.yaml".to_string());
        result.records_exported = rows.len();

        Ok(result)
    }

    async fn export_io(&self, output_dir: &Path) -> Result<ExportResult> {
        let mut result = ExportResult::default();

        let mut config = IoConfig::default();
        self.load_service_settings(
            &mut config.service,
            &mut config.api,
            6000,
            Some(&mut config.logging),
        )
        .await?;
        let yaml_path = output_dir.join("io.yaml");

        config.channels = self.export_channels().await?;
        result.records_exported += config.channels.len();
        std::fs::write(yaml_path, serde_yml::to_string(&config)?)?;
        result.files_exported.push("io.yaml".into());

        for channel in &config.channels {
            let channel_id = channel.id();
            let dir = output_dir.join(channel_id.to_string());
            std::fs::create_dir_all(&dir)?;
            for kind in ["telemetry", "signal", "control", "adjustment"] {
                self.export_points(channel_id, kind, &dir, &mut result)
                    .await?;
            }
        }

        // Export channel templates
        let templates = self.export_channel_templates().await?;
        if !templates.is_empty() {
            let templates_dir = output_dir.join("templates");
            std::fs::create_dir_all(&templates_dir)?;
            for (name, template_json) in &templates {
                let safe_name = name.replace(['/', '\\', ' '], "_");
                let json_path = templates_dir.join(format!("{}.json", safe_name));
                std::fs::write(&json_path, serde_json::to_string_pretty(template_json)?)?;
                result
                    .files_exported
                    .push(format!("templates/{}.json", safe_name));
                result.records_exported += 1;
            }
        }

        Ok(result)
    }

    async fn export_automation(&self, output_dir: &Path) -> Result<ExportResult> {
        let mut result = ExportResult::default();

        let mut config = AutomationConfig::default();
        self.load_service_settings(
            &mut config.service,
            &mut config.api,
            service_ports::IO_PORT,
            None,
        )
        .await?;
        let yaml_path = output_dir.join("automation.yaml");
        let yaml_content = serde_yml::to_string(&config)?;
        std::fs::write(&yaml_path, yaml_content)?;
        result.files_exported.push("automation.yaml".to_string());

        // Export instances
        let instances = self.export_instances().await?;
        if !instances.is_empty() {
            let instances_yaml = output_dir.join("instances.yaml");
            let instances_map: BTreeMap<String, serde_yml::Value> =
                BTreeMap::from_iter([("instances".to_string(), serde_yml::to_value(&instances)?)]);
            std::fs::write(&instances_yaml, serde_yml::to_string(&instances_map)?)?;
            result.files_exported.push("instances.yaml".to_string());
            result.records_exported += instances.len();
        }

        // Export instance mappings to CSV files
        for instance_name in instances.keys() {
            let mappings = self.export_instance_mappings(instance_name).await?;
            if !mappings.is_empty() {
                let instance_dir = output_dir.join(format!("instances/{}", instance_name));
                std::fs::create_dir_all(&instance_dir)?;

                let csv_path = instance_dir.join("channel_routing.csv");
                self.write_csv(&csv_path, &INSTANCE_MAPPING_CSV_HEADERS, &mappings)?;

                let relative_path = format!("instances/{}/channel_routing.csv", instance_name);
                result.files_exported.push(relative_path);
                result.records_exported += mappings.len();
            }
        }

        // Export rules as individual JSON files (matching sync input format)
        let rules_dir = output_dir.join("rules");
        let rules = self.export_rules_as_json(&rules_dir).await?;
        result.files_exported.extend(rules.files_exported);
        result.records_exported += rules.records_exported;

        Ok(result)
    }

    async fn export_rules(&self, output_dir: &Path) -> Result<ExportResult> {
        let mut result = ExportResult::default();

        let mut config = RulesConfig::default();
        self.load_service_settings(
            &mut config.service,
            &mut config.api,
            service_ports::AUTOMATION_PORT,
            None,
        )
        .await?;
        let yaml_path = output_dir.join("rules.yaml");
        let yaml_content = serde_yml::to_string(&config)?;
        std::fs::write(&yaml_path, yaml_content)?;
        result.files_exported.push("rules.yaml".to_string());

        // Export rules list
        let rules_list = self.export_rules_list().await?;
        if !rules_list.is_empty() {
            let rules_count = rules_list.len(); // Get length before move
            let rules_yaml = output_dir.join("rules_list.yaml");
            let rules_map: BTreeMap<String, Vec<RuleConfig>> =
                BTreeMap::from_iter([("rules".to_string(), rules_list)]); // Move, not clone
            std::fs::write(&rules_yaml, serde_yml::to_string(&rules_map)?)?;
            result.files_exported.push("rules_list.yaml".to_string());
            result.records_exported += rules_count;
        }

        Ok(result)
    }

    async fn load_service_settings(
        &self,
        service: &mut BaseServiceConfig,
        api: &mut ApiConfig,
        fallback_port: u16,
        mut logging: Option<&mut LoggingConfig>,
    ) -> Result<()> {
        let rows = sqlx::query("SELECT key, value FROM service_config")
            .fetch_all(&self.pool)
            .await?;
        for row in rows {
            let key: &str = row.try_get("key")?;
            let value: String = row.try_get("value")?;
            match (key, logging.as_deref_mut()) {
                ("service_name", _) => service.name = value,
                ("api_host", _) => api.host = value,
                ("service.port" | "api_port" | "port", _) => {
                    api.port = value.parse().unwrap_or(fallback_port)
                },
                ("log_level", Some(log)) => log.level = value,
                ("log_file_prefix", Some(log)) => log.file_prefix = Some(value),
                _ => {},
            }
        }
        Ok(())
    }

    async fn export_channels(&self) -> Result<Vec<Arc<ChannelConfig>>> {
        let mut channels = Vec::new();

        let rows = sqlx::query("SELECT channel_id, name, protocol, enabled, config FROM channels")
            .fetch_all(&self.pool)
            .await?;

        for row in rows {
            let channel_id: u32 = row.try_get("channel_id")?;
            let name: String = row.try_get("name")?;
            let protocol: Option<String> = row.try_get("protocol")?;
            let protocol = protocol
                .filter(|value| !value.trim().is_empty())
                .with_context(|| format!("channel {channel_id} is missing its protocol"))?;
            let enabled: bool = row.try_get("enabled")?;
            let config_str: Option<String> = row.try_get("config")?;
            let stored_config = StoredChannelConfig::decode(config_str.as_deref())
                .with_context(|| format!("channel {channel_id} has an invalid stored config"))?;

            let channel = ChannelConfig {
                core: ChannelCore {
                    id: channel_id,
                    name,
                    description: stored_config.description,
                    protocol,
                    enabled,
                },
                parameters: stored_config.parameters,
                logging: stored_config.logging,
            };

            channels.push(Arc::new(channel));
        }

        Ok(channels)
    }

    async fn export_points(
        &self,
        channel_id: u32,
        kind: &str,
        dir: &Path,
        result: &mut ExportResult,
    ) -> Result<()> {
        let query = format!(
            "SELECT point_id, signal_name, scale, offset, unit, reverse, data_type, description, protocol_mappings
             FROM {kind}_points WHERE channel_id = ? ORDER BY point_id"
        );
        let rows = sqlx::query(&query)
            .bind(i64::from(channel_id))
            .fetch_all(&self.pool)
            .await?;
        if rows.is_empty() {
            return Ok(());
        }

        let mut points = Vec::with_capacity(rows.len());
        let mut mappings = Vec::new();
        for row in rows {
            let id = row.try_get::<i64, _>("point_id")?.to_string();
            if let Some(raw) = row.try_get::<Option<String>, _>("protocol_mappings")?
                && let Ok(serde_json::Value::Object(fields)) = serde_json::from_str(&raw)
            {
                let mut mapping = HashMap::new();
                for (key, value) in fields {
                    let text = match value {
                        serde_json::Value::String(text) => text,
                        serde_json::Value::Number(_) | serde_json::Value::Bool(_) => {
                            value.to_string()
                        },
                        _ => continue,
                    };
                    mapping.insert(key, text);
                }
                mapping.insert("point_id".into(), id.clone());
                mappings.push(mapping);
            }
            points.push(Self::point_fields(&row, id)?);
        }

        self.write_csv(dir.join(format!("{kind}.csv")), &POINT_CSV_HEADERS, &points)?;
        result
            .files_exported
            .push(format!("{channel_id}/{kind}.csv"));
        result.records_exported += points.len();
        if !mappings.is_empty() {
            // Optional fields may first appear on any point in the channel.
            let mut keys: BTreeSet<_> = mappings
                .iter()
                .flat_map(|row| row.keys().map(String::as_str))
                .collect();
            keys.remove("point_id");
            let headers: Vec<_> = std::iter::once("point_id").chain(keys).collect();
            std::fs::create_dir_all(dir.join("mapping"))?;
            let file = format!("mapping/{kind}_mapping.csv");
            self.write_csv(dir.join(&file), &headers, &mappings)?;
            result.files_exported.push(format!("{channel_id}/{file}"));
            result.records_exported += mappings.len();
        }
        Ok(())
    }

    fn point_fields(row: &SqliteRow, id: String) -> Result<HashMap<String, String>> {
        let mut fields = HashMap::from([
            ("point_id".into(), id),
            ("signal_name".into(), row.try_get("signal_name")?),
        ]);
        for key in ["scale", "offset"] {
            if let Ok(value) = row.try_get::<f64, _>(key) {
                fields.insert(key.into(), value.to_string());
            }
        }
        if let Ok(reverse) = row.try_get::<bool, _>("reverse") {
            fields.insert("reverse".into(), reverse.to_string());
        }
        for key in ["unit", "data_type", "description"] {
            if let Ok(Some(value)) = row.try_get::<Option<String>, _>(key) {
                fields.insert(key.into(), value);
            }
        }
        Ok(fields)
    }

    async fn export_instances(
        &self,
    ) -> Result<BTreeMap<String, BTreeMap<String, serde_yml::Value>>> {
        let mut instances = BTreeMap::new();

        // Since schema v5 the `properties` column was removed from `instances`;
        // property values now live in `instance_properties(instance_id, property_id, value_json)`.
        let rows = sqlx::query(
            "SELECT instance_id, instance_name, product_name FROM instances ORDER BY instance_id",
        )
        .fetch_all(&self.pool)
        .await?;

        for row in rows {
            let instance_id: i64 = row.try_get("instance_id")?;
            let instance_name: String = row.try_get("instance_name")?;
            let product_name: String = row.try_get("product_name")?;

            let mut instance_data = BTreeMap::new();
            instance_data.insert(
                "product_name".to_string(),
                serde_yml::Value::String(product_name),
            );

            // Read property values from instance_properties table (keyed by integer property_id).
            let prop_rows = sqlx::query(
                "SELECT property_id, value_json FROM instance_properties WHERE instance_id = ?",
            )
            .bind(instance_id)
            .fetch_all(&self.pool)
            .await
            .unwrap_or_default();

            if !prop_rows.is_empty() {
                let mut props_map = serde_json::Map::new();
                for pr in prop_rows {
                    let pid: i64 = pr.try_get("property_id")?;
                    let val_json: String = pr.try_get("value_json")?;
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&val_json) {
                        props_map.insert(pid.to_string(), val);
                    }
                }
                if let Ok(yaml_props) = serde_yml::to_value(serde_json::Value::Object(props_map)) {
                    instance_data.insert("properties".to_string(), yaml_props);
                }
            }

            instances.insert(instance_name, instance_data);
        }

        Ok(instances)
    }

    async fn export_instance_mappings(
        &self,
        instance_name: &str,
    ) -> Result<Vec<HashMap<String, String>>> {
        // Query measurement_routing table (T/S → M)
        let measurement_query = "SELECT mr.channel_id, mr.channel_type, mr.channel_point_id,
                                'M' as instance_type, mr.measurement_id as instance_point_id
                     FROM measurement_routing mr
                     JOIN instances i ON mr.instance_id = i.instance_id
                     WHERE i.instance_name = ?
                     ORDER BY mr.channel_id, mr.channel_type, mr.channel_point_id";

        let measurement_rows = sqlx::query(measurement_query)
            .bind(instance_name)
            .fetch_all(&self.pool)
            .await?;

        // Query action_routing table (A → C/A)
        let action_query = "SELECT ar.channel_id, ar.channel_type, ar.channel_point_id,
                           'A' as instance_type, ar.action_id as instance_point_id
                     FROM action_routing ar
                     JOIN instances i ON ar.instance_id = i.instance_id
                     WHERE i.instance_name = ?
                     ORDER BY ar.channel_id, ar.channel_type, ar.channel_point_id";

        let action_rows = sqlx::query(action_query)
            .bind(instance_name)
            .fetch_all(&self.pool)
            .await?;

        let mut mappings = Vec::new();

        // Process both measurement and action mappings
        let all_rows = measurement_rows
            .iter()
            .map(|r| ("M", r))
            .chain(action_rows.iter().map(|r| ("A", r)));

        for (instance_type, row) in all_rows {
            let mut mapping = HashMap::new();
            mapping.insert(
                "channel_id".to_string(),
                row.try_get::<i64, _>("channel_id")?.to_string(),
            );
            mapping.insert("channel_type".to_string(), row.try_get("channel_type")?);
            mapping.insert(
                "channel_point_id".to_string(),
                row.try_get::<i64, _>("channel_point_id")?.to_string(),
            );
            mapping.insert("instance_type".to_string(), instance_type.to_string());
            mapping.insert(
                "instance_point_id".to_string(),
                row.try_get::<i64, _>("instance_point_id")?.to_string(),
            );

            if let Ok(Some(desc)) = row.try_get::<Option<String>, _>("description") {
                mapping.insert("description".to_string(), desc);
            }

            mappings.push(mapping);
        }

        Ok(mappings)
    }

    async fn export_rules_list(&self) -> Result<Vec<RuleConfig>> {
        let mut rules_list = Vec::new();

        let rows =
            sqlx::query("SELECT id, name, description, flow_json, enabled, priority FROM rules")
                .fetch_all(&self.pool)
                .await?;

        for row in rows {
            let id: i64 = row.try_get("id")?;
            let name: String = row.try_get("name")?;
            let description: Option<String> = row.try_get("description")?;
            let flow_json_str: String = row.try_get("flow_json")?;
            let enabled: bool = row.try_get("enabled")?;
            let priority: i64 = row.try_get("priority")?;

            // Parse flow_json string to serde_json::Value
            let flow_json = serde_json::from_str(&flow_json_str).unwrap_or(serde_json::Value::Null);

            let rule = RuleConfig {
                core: RuleCore {
                    id,
                    name,
                    description,
                    enabled,
                    priority: u32::try_from(priority).unwrap_or(0),
                },
                flow_json,
            };

            rules_list.push(rule);
        }

        Ok(rules_list)
    }

    async fn export_channel_templates(&self) -> Result<Vec<(String, serde_json::Value)>> {
        let rows = sqlx::query(
            "SELECT template_id, name, description, protocol, points_snapshot, mappings_snapshot, source_channel_id
             FROM channel_templates ORDER BY template_id",
        )
        .fetch_all(&self.pool)
        .await?;

        let mut templates = Vec::new();
        for row in rows {
            let name: String = row.try_get("name")?;
            let description: Option<String> = row.try_get("description")?;
            let protocol: String = row.try_get("protocol")?;
            let points_snapshot: String = row.try_get("points_snapshot")?;
            let mappings_snapshot: String = row.try_get("mappings_snapshot")?;
            let source_channel_id: Option<i64> = row.try_get("source_channel_id")?;

            let template = serde_json::json!({
                "name": name,
                "description": description,
                "protocol": protocol,
                "points_snapshot": serde_json::from_str::<serde_json::Value>(&points_snapshot)
                    .unwrap_or(serde_json::Value::Null),
                "mappings_snapshot": serde_json::from_str::<serde_json::Value>(&mappings_snapshot)
                    .unwrap_or(serde_json::Value::Null),
                "source_channel_id": source_channel_id,
            });

            templates.push((name, template));
        }

        Ok(templates)
    }

    async fn export_rules_as_json(&self, rules_dir: &Path) -> Result<ExportResult> {
        let mut result = ExportResult::default();

        let rows = sqlx::query(
            "SELECT id, name, description, flow_json, nodes_json, enabled, priority, cooldown_ms, trigger_config
             FROM rules ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;

        if rows.is_empty() {
            return Ok(result);
        }

        std::fs::create_dir_all(rules_dir)?;

        for row in rows {
            let id: i64 = row.try_get("id")?;
            let name: String = row.try_get("name")?;
            let description: Option<String> = row.try_get("description")?;
            let flow_json_str: String = row.try_get("flow_json")?;
            let enabled: bool = row.try_get("enabled")?;
            let priority: i64 = row.try_get("priority")?;
            let cooldown_ms: i64 = row.try_get("cooldown_ms")?;

            let flow_json: serde_json::Value =
                serde_json::from_str(&flow_json_str).unwrap_or(serde_json::Value::Null);

            let rule_file = serde_json::json!({
                "name": name,
                "description": description.unwrap_or_default(),
                "enabled": enabled,
                "priority": priority,
                "cooldown_ms": cooldown_ms,
                "flow_json": flow_json,
                "format": "vue-flow",
                "id": id.to_string(),
            });

            let safe_name = if name.is_empty() {
                format!("rule_{}", id)
            } else {
                name.replace(['/', '\\', ' ', '.'], "_").to_lowercase()
            };
            let json_path = rules_dir.join(format!("{}.json", safe_name));
            std::fs::write(&json_path, serde_json::to_string_pretty(&rule_file)?)?;

            result
                .files_exported
                .push(format!("rules/{}.json", safe_name));
            result.records_exported += 1;
        }

        Ok(result)
    }

    /// Write records to a CSV file with the given column headers
    fn write_csv(
        &self,
        path: impl AsRef<Path>,
        headers: &[&str],
        rows: &[HashMap<String, String>],
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut wtr = csv::Writer::from_path(path)?;
        wtr.write_record(headers)?;
        for row in rows {
            let record: Vec<&str> = headers
                .iter()
                .map(|h| row.get(*h).map(|s| s.as_str()).unwrap_or(""))
                .collect();
            wtr.write_record(&record)?;
        }
        wtr.flush()?;
        Ok(())
    }
}

/// Insert a value into a nested YAML mapping using a dot-separated key path.
fn insert_nested(root: &mut serde_yml::Mapping, parts: &[&str], value: serde_yml::Value) {
    if parts.len() == 1 {
        root.insert(serde_yml::Value::String(parts[0].to_string()), value);
        return;
    }

    let key = serde_yml::Value::String(parts[0].to_string());
    let entry = root
        .entry(key)
        .or_insert_with(|| serde_yml::Value::Mapping(serde_yml::Mapping::new()));

    if let serde_yml::Value::Mapping(nested) = entry {
        insert_nested(nested, &parts[1..], value);
    }
}
