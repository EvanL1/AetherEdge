//! Apply site YAML and CSV configuration in one SQLite transaction.

mod automation;

use aether_config::io::{IoConfig, Point, StoredChannelConfig};
use anyhow::{Context, Result};
use common::validation::CsvFields;
use serde::de::DeserializeOwned;
use serde_json::Value as JsonValue;
use sqlx::{Sqlite, Transaction};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

use super::file_utils::{
    CsvRowError, flatten_json, load_csv_typed_with_errors, load_csv_with_errors,
};
use super::schema;

const ACTION_ROUTING_SYNC_GUARD: &str = "action routing requires the governed action-routing command; configuration sync supports measurement routing only";

/// Try parsing a string as a JSON number. Empty strings default to 0.
fn str_to_json_number(s: &str) -> Option<JsonValue> {
    use serde_json::Number;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        Some(JsonValue::from(0))
    } else if let Ok(n) = trimmed.parse::<i64>() {
        Some(JsonValue::Number(Number::from(n)))
    } else if let Ok(f) = trimmed.parse::<f64>() {
        Number::from_f64(f).map(JsonValue::Number)
    } else {
        None
    }
}

/// Convert mapping entries: numeric_fields become JSON numbers, rest stay strings.
fn convert_fields(
    mapping: HashMap<String, String>,
    numeric_fields: &[&str],
) -> HashMap<String, JsonValue> {
    mapping
        .into_iter()
        .map(|(k, v)| {
            let json_val = if numeric_fields.contains(&k.as_str()) {
                str_to_json_number(&v).unwrap_or(JsonValue::String(v))
            } else {
                JsonValue::String(v)
            };
            (k, json_val)
        })
        .collect()
}

/// Normalize protocol_data numeric fields to JSON numbers (not strings)
///
/// Ensures type consistency between CSV import and runtime API operations.
/// Modbus/CAN numeric fields (slave_id, function_code, etc.) should be numbers.
fn normalize_protocol_mapping(
    protocol: &str,
    mapping: HashMap<String, String>,
) -> HashMap<String, JsonValue> {
    match protocol {
        "modbus_tcp" | "modbus_rtu" => {
            let mut normalized = convert_fields(
                mapping,
                &[
                    "slave_id",
                    "function_code",
                    "register_address",
                    "bit_position",
                ],
            );
            // Ensure bit_position exists and is an integer (convert 0.0 → 0)
            let bp = normalized
                .entry("bit_position".to_string())
                .or_insert_with(|| JsonValue::from(0));
            if let Some(f) = bp.as_f64() {
                *bp = JsonValue::from(f.round() as i64);
            }
            normalized
        },
        "can" => {
            let mut normalized = convert_fields(
                mapping,
                &["can_id", "start_bit", "bit_length", "scale", "offset"],
            );
            normalized
                .entry("signed".to_string())
                .or_insert_with(|| JsonValue::Bool(false));
            normalized
                .entry("scale".to_string())
                .or_insert_with(|| JsonValue::from(1));
            normalized
                .entry("offset".to_string())
                .or_insert_with(|| JsonValue::from(0));
            normalized
        },
        "di_do" | "gpio" | "dido" => convert_fields(mapping, &["gpio_number"]),
        _ => convert_fields(mapping, &[]),
    }
}

/// Error that occurred during sync
#[derive(Debug, Clone)]
pub struct SyncError {
    /// Item that caused the error
    pub item: String,
    /// Error message
    pub error: String,
}

fn record_csv_errors(
    errors: &mut Vec<SyncError>,
    channel_id: i32,
    file: &str,
    rows: Vec<CsvRowError>,
) {
    errors.extend(rows.into_iter().map(|row| SyncError {
        item: format!("channel-{channel_id}/{file}:row-{}", row.row_number),
        error: row.error,
    }));
}

struct PointFields {
    base: Point,
    scale: f64,
    offset: f64,
    reverse: bool,
    data_type: String,
}

/// The four fixed CSV stems also name their corresponding SQLite point tables.
async fn sync_point_type<T: DeserializeOwned + CsvFields>(
    tx: &mut Transaction<'_, Sqlite>,
    path: &Path,
    channel_id: i32,
    protocol: &str,
    kind: &'static str,
    extract_fields: impl Fn(T) -> PointFields,
    errors: &mut Vec<SyncError>,
) -> Result<usize> {
    let filename = format!("{kind}.csv");
    let csv_file = path.join(&filename);
    if !csv_file.exists() {
        return Ok(0);
    }
    let (points, csv_errors) = load_csv_typed_with_errors::<T, _>(&csv_file)?;
    record_csv_errors(errors, channel_id, &filename, csv_errors);

    let mut mappings = HashMap::new();
    let filename = format!("mapping/{kind}_mapping.csv");
    let mapping_file = path.join(&filename);
    if mapping_file.exists() {
        let (rows, csv_errors) = load_csv_with_errors(&mapping_file)?;
        record_csv_errors(errors, channel_id, &filename, csv_errors);
        for mut row in rows {
            if let Some(id) = row.remove("point_id") {
                mappings.insert(id, normalize_protocol_mapping(protocol, row));
            }
        }
    }

    let mut count = 0;

    // Update in place so dependent rows are not affected by SQLite REPLACE's
    // implicit DELETE. Full replacement is handled explicitly before this
    // function when force mode is enabled.
    let insert_sql = format!(
        "INSERT INTO {kind}_points (point_id, channel_id, signal_name, scale, offset, unit, reverse, data_type, description, protocol_mappings)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(channel_id, point_id) DO UPDATE SET
             signal_name = excluded.signal_name,
             scale = excluded.scale,
             offset = excluded.offset,
             unit = excluded.unit,
             reverse = excluded.reverse,
             data_type = excluded.data_type,
             description = excluded.description,
             protocol_mappings = excluded.protocol_mappings"
    );

    for point in points {
        let fields = extract_fields(point);
        let base = fields.base;
        let protocol_mappings = serde_json::to_string(&mappings.get(&base.point_id.to_string()))?;

        if let Err(e) = sqlx::query(&insert_sql)
            .bind(base.point_id)
            .bind(channel_id)
            .bind(base.signal_name)
            .bind(fields.scale)
            .bind(fields.offset)
            .bind(base.unit)
            .bind(fields.reverse)
            .bind(fields.data_type)
            .bind(base.description)
            .bind(protocol_mappings)
            .execute(&mut **tx)
            .await
        {
            errors.push(SyncError {
                item: format!("channel-{channel_id}/{kind}/point-{}", base.point_id),
                error: e.to_string(),
            });
            continue;
        }
        count += 1;
    }

    Ok(count)
}

/// Result of a sync operation
#[derive(Debug, Default)]
pub struct SyncResult {
    /// Number of items synced
    pub items_synced: usize,
    /// Number of items deleted
    pub items_deleted: usize,
    /// Errors encountered during sync
    pub errors: Vec<SyncError>,
}

/// Configuration syncer
pub struct ConfigSyncer {
    config_path: PathBuf,
    db_path: PathBuf,
    /// When true, DELETE all rows before INSERT (full replace). Default: false (UPSERT).
    force: bool,
    /// Require site-level entities to remain empty until this sync commits.
    require_empty_site: bool,
}

impl ConfigSyncer {
    /// Create a new syncer (default: UPSERT mode)
    pub fn new(config_path: impl AsRef<Path>, db_path: impl AsRef<Path>) -> Self {
        Self {
            config_path: config_path.as_ref().to_path_buf(),
            db_path: db_path.as_ref().to_path_buf(),
            force: false,
            require_empty_site: false,
        }
    }

    /// Set force mode: DELETE all rows before INSERT (destructive full replace)
    pub fn with_force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }

    /// Reserve the SQLite writer lock and reject commissioned rows before any
    /// configuration writes. This guard is intended only for first-run setup.
    pub fn requiring_empty_site(mut self) -> Self {
        self.require_empty_site = true;
        self
    }

    /// Sync every configuration domain inside one SQLite transaction.
    ///
    /// This is the site-level apply primitive used by the CLI. Readers either
    /// observe the previous configuration or the complete replacement; a
    /// parser, filesystem, or database error in a later domain rolls back all
    /// earlier writes.
    pub async fn sync_all(&self) -> Result<Vec<(&'static str, SyncResult)>> {
        let db_file = self.db_path.join("aether.db");
        schema::init_database(&db_file).await?;
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect_with(common::bootstrap_database::sqlite_connect_options(
                db_file.to_str().unwrap_or_default(),
            ))
            .await
            .context("Failed to connect to unified configuration database")?;
        let mut tx = if self.require_empty_site {
            pool.begin_with("BEGIN IMMEDIATE").await?
        } else {
            pool.begin().await?
        };

        if self.force {
            let action_route_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM action_routing")
                .fetch_one(&mut *tx)
                .await?;
            if action_route_count != 0 {
                anyhow::bail!(
                    "{ACTION_ROUTING_SYNC_GUARD}; --force would mutate \
                     {action_route_count} existing action route(s)"
                );
            }

            // Measurement routing is configuration-owned, but it is a child
            // aggregate of both physical points/channels and instances. Remove
            // it before IO full replacement so routing-integrity triggers do
            // not permit a transient/silent physical-parent cascade. The same
            // site transaction later rebuilds the configured routes.
            sqlx::query("DELETE FROM measurement_routing")
                .execute(&mut *tx)
                .await?;
        }

        if self.require_empty_site
            && let Some((table, count)) = occupied_site_table(&mut tx).await?
        {
            anyhow::bail!("setup requires an empty site, but {table} contains {count} row(s)");
        }

        let results = vec![
            ("global", self.sync_global_in_transaction(&mut tx).await?),
            ("aether-io", self.sync_io_in_transaction(&mut tx).await?),
            (
                "aether-automation",
                self.sync_automation_in_transaction(&mut tx).await?,
            ),
        ];
        if let Some((service, result)) =
            results.iter().find(|(_, result)| !result.errors.is_empty())
        {
            let details = result
                .errors
                .iter()
                .map(|error| format!("{}: {}", error.item, error.error))
                .collect::<Vec<_>>()
                .join("; ");
            anyhow::bail!("Configuration errors in {service}: {details}");
        }

        if self.require_empty_site
            && let Some((table, count)) = occupied_site_table(&mut tx).await?
        {
            anyhow::bail!(
                "setup requires an empty site, but the synced configuration would leave {count} row(s) in {table}"
            );
        }

        // `aether sync` is an explicitly confirmed, service-stopped import,
        // but its committed configuration must still fence revision tokens
        // issued before the import. Advance every online-owned aggregate head
        // in this same site transaction so a restarted service cannot accept
        // an ABA-stale command against the newly imported state.
        advance_offline_configuration_heads(&mut tx).await?;

        tx.commit().await?;
        Ok(results)
    }

    async fn sync_global_in_transaction(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
    ) -> Result<SyncResult> {
        let mut stats = SyncResult::default();
        let global_yaml_path = self.config_path.join("global.yaml");

        // If global.yaml doesn't exist, skip (optional configuration)
        if !global_yaml_path.exists() {
            debug!("No global.yaml, skip");
            return Ok(stats);
        }

        debug!("Sync global: {:?}", global_yaml_path);

        // Read and parse YAML
        let yaml_content = std::fs::read_to_string(&global_yaml_path)
            .with_context(|| format!("Failed to read {:?}", global_yaml_path))?;
        let yaml_config: JsonValue =
            serde_yml::from_str(&yaml_content).context("Failed to parse global.yaml")?;

        // Insert global configuration
        let config_count = self
            .insert_service_config(tx, "global", &yaml_config)
            .await?;
        stats.items_synced += config_count;

        debug!("Global: {} items", config_count);

        // Update sync timestamp
        self.update_sync_timestamp(tx, "global").await?;

        info!("Global: {} synced", stats.items_synced);

        Ok(stats)
    }

    async fn sync_io_in_transaction(&self, tx: &mut Transaction<'_, Sqlite>) -> Result<SyncResult> {
        let mut stats = SyncResult::default();
        let config_dir = self.config_path.join("io");

        debug!("Sync io: {:?}", config_dir);

        let yaml_path = config_dir.join("io.yaml");
        let yaml_content = std::fs::read_to_string(&yaml_path)
            .with_context(|| format!("Failed to read {:?}", yaml_path))?;
        let io_config: IoConfig =
            serde_yml::from_str(&yaml_content).context("Failed to parse io.yaml")?;
        let mut yaml_config =
            serde_json::to_value(io_config).context("Failed to convert config to JSON")?;
        let channels = match yaml_config
            .as_object_mut()
            .and_then(|obj| obj.remove("channels"))
        {
            Some(JsonValue::Array(channels)) => channels,
            _ => Vec::new(),
        };
        let mut channel_names = HashMap::new();
        for (index, channel) in channels.iter().enumerate() {
            if let Some(name) = channel.get("name").and_then(JsonValue::as_str)
                && let Some(previous) = channel_names.insert(name, index)
            {
                anyhow::bail!(
                    "Duplicate channel name '{name}' found at indices {previous} and {index}. \
                     Channel names must be unique. Please rename one of the channels in io.yaml."
                );
            }
        }

        // In force mode: DELETE all rows before INSERT (full replace).
        // In default mode, rows are updated in place and unmatched rows remain.
        let mut deleted: u64 = 0;
        if self.force {
            let has_exhausted_revision: bool = sqlx::query_scalar(
                "SELECT EXISTS(\
                     SELECT 1 FROM channels WHERE revision >= 9223372036854775807\
                 )",
            )
            .fetch_one(&mut **tx)
            .await?;
            anyhow::ensure!(
                !has_exhausted_revision,
                "force sync cannot replace a channel with an exhausted revision"
            );

            // A full replacement is still an authoritative channel deletion.
            // Persist the next revision before the delete so the same trigger
            // and ABA guard used by the governed API remain mandatory here.
            sqlx::query(
                "INSERT INTO channel_revision_tombstones \
                     (channel_id, last_revision, deleted_at) \
                 SELECT channel_id, revision + 1, CURRENT_TIMESTAMP FROM channels WHERE TRUE \
                 ON CONFLICT(channel_id) DO UPDATE SET \
                     last_revision = MAX(last_revision, excluded.last_revision), \
                     deleted_at = excluded.deleted_at",
            )
            .execute(&mut **tx)
            .await?;

            for table in [
                "telemetry_points",
                "signal_points",
                "control_points",
                "adjustment_points",
                "channels",
            ] {
                deleted += sqlx::query(&format!("DELETE FROM {table}"))
                    .execute(&mut **tx)
                    .await?
                    .rows_affected();
            }
            deleted += sqlx::query("DELETE FROM service_config WHERE service_name = ?")
                .bind("aether-io")
                .execute(&mut **tx)
                .await?
                .rows_affected();
        }

        stats.items_deleted = deleted as usize;

        // Insert service configuration
        let config_count = self
            .insert_service_config(tx, "aether-io", &yaml_config)
            .await?;
        stats.items_synced += config_count;

        debug!("Config: {} items", config_count);

        // Insert channels first (before points, due to foreign key constraints)
        let channels_count = self.insert_channels(tx, channels).await?;
        stats.items_synced += channels_count;

        debug!("Channels: {}", channels_count);

        // Load and insert channel-specific points
        let channel_points_count = self
            .insert_channel_specific_points(tx, &config_dir, &mut stats.errors)
            .await?;
        stats.items_synced += channel_points_count;

        debug!("Points: {}", channel_points_count);

        // Update sync timestamp
        self.update_sync_timestamp(tx, "io").await?;

        info!(
            "Io: {} synced, {} del, {} err",
            stats.items_synced,
            stats.items_deleted,
            stats.errors.len()
        );

        Ok(stats)
    }

    /// Insert service configuration into database
    async fn insert_service_config(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        service_name: &str,
        config: &JsonValue,
    ) -> Result<usize> {
        if self.force {
            sqlx::query("DELETE FROM service_config WHERE service_name = ?")
                .bind(service_name)
                .execute(&mut **tx)
                .await?;
        }

        let flattened = flatten_json(config, None);
        let mut count = 0;

        for (key, value) in flattened {
            let (value_str, value_type) = match value {
                JsonValue::String(s) => (s, "string"),
                JsonValue::Bool(b) => (b.to_string(), "boolean"),
                JsonValue::Number(n) => (n.to_string(), "number"),
                JsonValue::Array(a) => (serde_json::to_string(&JsonValue::Array(a))?, "array"),
                JsonValue::Object(o) => (serde_json::to_string(&JsonValue::Object(o))?, "object"),
                JsonValue::Null => continue,
            };

            sqlx::query(
                "INSERT INTO service_config (service_name, key, value, type) VALUES (?, ?, ?, ?)
                 ON CONFLICT(service_name, key) DO UPDATE SET
                     value = excluded.value,
                     type = excluded.type,
                     updated_at = CURRENT_TIMESTAMP",
            )
            .bind(service_name)
            .bind(&key)
            .bind(&value_str)
            .bind(value_type)
            .execute(&mut **tx)
            .await?;

            count += 1;
        }

        Ok(count)
    }

    /// Insert channels
    async fn insert_channels(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        channels: Vec<JsonValue>,
    ) -> Result<usize> {
        let mut count = 0;
        for channel in channels {
            let channel_id = match channel.get("id").and_then(|v| v.as_u64()) {
                Some(id) if id > 0 && id <= u16::MAX as u64 => id as i32,
                Some(id) => {
                    warn!("Invalid channel ID {}: skip", id);
                    continue;
                },
                None => {
                    warn!("Channel missing id: skip");
                    continue;
                },
            };

            let name = channel["name"].as_str().unwrap_or_default().to_owned();
            let protocol = channel["protocol"].as_str().unwrap_or_default().to_owned();
            let enabled = channel["enabled"].as_bool().unwrap_or(true);

            let config = StoredChannelConfig::from_value(channel)
                .with_context(|| {
                    format!("Channel {channel_id} has an invalid stored configuration payload")
                })?
                .encode()
                .with_context(|| {
                    format!("Channel {channel_id} configuration payload cannot be encoded")
                })?;

            let initial_revision: i64 = sqlx::query_scalar(
                "SELECT COALESCE((SELECT last_revision + 1 \
                                  FROM channel_revision_tombstones \
                                  WHERE channel_id = ?), 1)",
            )
            .bind(channel_id)
            .fetch_one(&mut **tx)
            .await?;

            sqlx::query(
                "INSERT INTO channels (channel_id, name, protocol, enabled, config, revision)
                 VALUES (?, ?, ?, ?, ?, ?)
                 ON CONFLICT(channel_id) DO UPDATE SET
                     name = excluded.name,
                     protocol = excluded.protocol,
                     enabled = excluded.enabled,
                     config = excluded.config,
                     revision = channels.revision + 1,
                     updated_at = CURRENT_TIMESTAMP",
            )
            .bind(channel_id)
            .bind(name)
            .bind(protocol)
            .bind(enabled)
            .bind(&config)
            .bind(initial_revision)
            .execute(&mut **tx)
            .await?;

            count += 1;
        }

        Ok(count)
    }

    /// Insert channel-specific points from CSV files
    async fn insert_channel_specific_points(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        config_dir: &Path,
        errors: &mut Vec<SyncError>,
    ) -> Result<usize> {
        use aether_config::io::{AdjustmentPoint, ControlPoint, SignalPoint, TelemetryPoint};

        let mut total_count = 0;

        for entry in std::fs::read_dir(config_dir)? {
            let path = entry?.path();
            if !path.is_dir() {
                continue;
            }
            let Some(channel_id) = path
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| name.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|name| name.parse::<i32>().ok())
            else {
                continue;
            };

            // Query protocol for this channel (needed for normalization)
            let protocol: String =
                sqlx::query_scalar("SELECT protocol FROM channels WHERE channel_id = ?")
                    .bind(channel_id)
                    .fetch_one(&mut **tx)
                    .await
                    .unwrap_or_else(|_| "modbus_tcp".to_string()); // Default fallback

            total_count += sync_point_type(
                tx,
                &path,
                channel_id,
                &protocol,
                "telemetry",
                |p: TelemetryPoint| PointFields {
                    base: p.base,
                    scale: p.scale,
                    offset: p.offset,
                    reverse: p.reverse,
                    data_type: p.data_type,
                },
                errors,
            )
            .await?;

            total_count += sync_point_type(
                tx,
                &path,
                channel_id,
                &protocol,
                "signal",
                |p: SignalPoint| PointFields {
                    base: p.base,
                    scale: 1.0,
                    offset: 0.0,
                    reverse: p.reverse,
                    data_type: "int".to_string(),
                },
                errors,
            )
            .await?;

            total_count += sync_point_type(
                tx,
                &path,
                channel_id,
                &protocol,
                "control",
                |p: ControlPoint| PointFields {
                    base: p.base,
                    scale: 1.0,
                    offset: 0.0,
                    reverse: false,
                    data_type: "bool".to_string(),
                },
                errors,
            )
            .await?;

            total_count += sync_point_type(
                tx,
                &path,
                channel_id,
                &protocol,
                "adjustment",
                |p: AdjustmentPoint| PointFields {
                    base: p.base,
                    scale: p.scale,
                    offset: p.offset,
                    reverse: false,
                    data_type: p.data_type,
                },
                errors,
            )
            .await?;
        }

        Ok(total_count)
    }

    /// Update sync timestamp in sync_metadata table
    async fn update_sync_timestamp(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        service_name: &str,
    ) -> Result<()> {
        let timestamp = sqlx::types::chrono::Utc::now()
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();

        sqlx::query(
            "INSERT INTO sync_metadata (service, last_sync) VALUES (?, ?)
             ON CONFLICT(service) DO UPDATE SET last_sync = excluded.last_sync",
        )
        .bind(service_name)
        .bind(&timestamp)
        .execute(&mut **tx)
        .await?;

        Ok(())
    }
}

async fn occupied_site_table(
    tx: &mut Transaction<'_, Sqlite>,
) -> Result<Option<(&'static str, i64)>> {
    for table in ["channels", "instances", "rules"] {
        let count = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(&mut **tx)
            .await?;
        if count != 0 {
            return Ok(Some((table, count)));
        }
    }
    Ok(None)
}

async fn advance_offline_configuration_heads(tx: &mut Transaction<'_, Sqlite>) -> Result<()> {
    for scope in ["logical_routing", "automation_rules", "instances"] {
        sqlx::query(
            "INSERT INTO configuration_revisions (scope, revision) VALUES (?, 1) \
             ON CONFLICT(scope) DO NOTHING",
        )
        .bind(scope)
        .execute(&mut **tx)
        .await
        .with_context(|| format!("initialize offline import revision for {scope}"))?;

        let updated = sqlx::query(
            "UPDATE configuration_revisions \
             SET revision = revision + 1, updated_at = CURRENT_TIMESTAMP \
             WHERE scope = ? AND revision < 9223372036854775807",
        )
        .bind(scope)
        .execute(&mut **tx)
        .await
        .with_context(|| format!("advance offline import revision for {scope}"))?;
        anyhow::ensure!(
            updated.rows_affected() == 1,
            "configuration revision for {scope} is exhausted"
        );
    }
    Ok(())
}

#[cfg(test)]
mod atomic_sync_tests;
