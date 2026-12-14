//! Database schema initialization
//!
//! Provides unified database initialization for all Aether tables.
//! All tables are created in a single `aether.db` file.

use anyhow::{Context, Result, anyhow, bail, ensure};
use sqlx::{Connection, Row, Sqlite, SqliteConnection, SqlitePool};
use std::path::Path;
use tracing::{info, warn};

// Import DDL constants from common (shared schema definitions)
use common::schema::{
    CHANNEL_ID_INSERT_GUARD_TRIGGER, CHANNEL_ID_UPDATE_GUARD_TRIGGER,
    CHANNEL_REVISION_DELETE_GUARD_TRIGGER, CHANNEL_REVISION_INSERT_GUARD_TRIGGER,
    CHANNEL_REVISION_STEP_GUARD_TRIGGER, CHANNEL_REVISION_TOMBSTONES_TABLE,
    CHANNEL_REVISION_UPDATE_GUARD_TRIGGER, CHANNEL_TEMPLATES_TABLE, CONFIGURATION_REVISIONS_TABLE,
    INSTANCE_PROPERTIES_TABLE, LOGICAL_ROUTING_INTEGRITY_TRIGGER_NAMES,
    LOGICAL_ROUTING_INTEGRITY_TRIGGERS, OBSOLETE_CHANNEL_REVISION_TRIGGER_NAMES,
};

use super::file_utils;

mod json_mappings;
mod legacy;
mod points;

#[cfg(test)]
mod tests;

use json_mappings::migrate_v12;
use legacy::{migrate_v0, migrate_v1, migrate_v2, migrate_v3, migrate_v4, migrate_v5, migrate_v6};
use points::migrate_v7;

/// Current schema structure version — increment when adding migrations
pub(crate) const SCHEMA_VERSION: i32 = 13;

/// Run pending schema migrations based on `PRAGMA user_version`
///
/// Reads the database's current version, executes any outstanding migrations
/// sequentially, then stamps the new version. All migration queries run on
/// a single connection to keep `PRAGMA foreign_keys` state consistent.
async fn run_migrations(pool: &SqlitePool) -> Result<()> {
    let current: i32 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(pool)
        .await?;

    if current >= SCHEMA_VERSION {
        return Ok(());
    }

    info!("Schema migration: v{current} -> v{SCHEMA_VERSION}");

    // Acquire a single connection — PRAGMA foreign_keys is per-connection
    let mut conn = pool.acquire().await?;

    // An unversioned database needs both the prototype cleanup (v0) and v1.
    let first = if current < 1 { 0 } else { current + 1 };
    for version in first..=SCHEMA_VERSION {
        match version {
            0 => migrate_v0(&mut conn).await,
            1 => migrate_v1(&mut conn).await,
            2 => migrate_v2(&mut conn).await,
            3 => migrate_v3(&mut conn).await,
            4 => migrate_v4(&mut conn).await,
            5 => migrate_v5(&mut conn).await,
            6 => migrate_v6(&mut conn).await,
            7 => migrate_v7(&mut conn).await,
            8 => migrate_v8(&mut conn).await,
            9 => migrate_v9(&mut conn).await,
            10 => migrate_v10(&mut conn).await,
            11 => migrate_v11(&mut conn).await,
            12 => migrate_v12(&mut conn).await,
            13 => migrate_v13(&mut conn).await,
            _ => bail!("No migration for schema v{version}"),
        }
        .with_context(|| format!("Migration v{version} failed"))?;
    }

    sqlx::query(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))
        .execute(&mut *conn)
        .await?;

    info!("Schema migration complete: v{SCHEMA_VERSION}");
    Ok(())
}

async fn sqlite_column_exists(
    conn: &mut SqliteConnection,
    table: &str,
    column: &str,
) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pragma_table_info(?) WHERE name = ?)")
            .bind(table)
            .bind(column)
            .fetch_one(conn)
            .await?,
    )
}

async fn begin_immediate_transaction(
    conn: &mut SqliteConnection,
    version: i32,
) -> Result<sqlx::Transaction<'_, Sqlite>> {
    conn.begin_with("BEGIN IMMEDIATE")
        .await
        .with_context(|| format!("begin Migration v{version} immediate transaction"))
}

async fn finish_immediate_transaction(
    transaction: sqlx::Transaction<'_, Sqlite>,
    version: i32,
    result: Result<()>,
) -> Result<()> {
    if let Err(error) = result {
        return match transaction.rollback().await {
            Ok(()) => Err(error),
            Err(rollback_error) => Err(anyhow!(
                "Migration v{version} failed: {error:#}; rollback also failed: {rollback_error}"
            )),
        };
    }
    transaction
        .commit()
        .await
        .with_context(|| format!("commit Migration v{version} immediate transaction"))
}

/// v8: Persist safety constraints for writable adjustment points.
///
/// The runtime model has always carried these fields, but the SQLite schema
/// discarded them. The additive migration has no destructive window and is a
/// no-op during first-install migration (the tables are created afterwards
/// from the current DDL).
async fn migrate_v8(conn: &mut SqliteConnection) -> Result<()> {
    if !sqlite_table_exists(conn, "adjustment_points").await? {
        info!("Migration v8: adjustment_points not yet created, skipping ALTER");
        return Ok(());
    }

    let mut transaction = conn.begin().await?;
    for (column, definition) in [
        ("min_value", "REAL"),
        ("max_value", "REAL"),
        ("step", "REAL DEFAULT 1.0"),
    ] {
        if !sqlite_column_exists(&mut transaction, "adjustment_points", column).await? {
            sqlx::query(&format!(
                "ALTER TABLE adjustment_points ADD COLUMN {column} {definition}"
            ))
            .execute(&mut *transaction)
            .await?;
        }
    }
    transaction.commit().await?;
    info!("Migration v8: adjustment point safety constraints persisted");
    Ok(())
}

/// v9: Add optimistic concurrency to authoritative channel configuration.
async fn migrate_v9(conn: &mut SqliteConnection) -> Result<()> {
    if !sqlite_table_exists(conn, "channels").await? {
        info!("Migration v9: channels not yet created, deferring to current DDL");
        return Ok(());
    }

    let mut transaction = conn.begin().await?;
    if !sqlite_column_exists(&mut transaction, "channels", "revision").await? {
        sqlx::query(
            "ALTER TABLE channels ADD COLUMN revision INTEGER NOT NULL DEFAULT 1 \
             CHECK (TYPEOF(revision) = 'integer' AND revision >= 1)",
        )
        .execute(&mut *transaction)
        .await?;
    }
    sqlx::query(CHANNEL_REVISION_UPDATE_GUARD_TRIGGER)
        .execute(&mut *transaction)
        .await?;
    sqlx::query(CHANNEL_REVISION_STEP_GUARD_TRIGGER)
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await?;
    info!("Migration v9: channel revision CAS guards installed");
    Ok(())
}

/// v10: Retain a revision high-water mark across channel deletion.
///
/// This prevents a stale compare-and-set token for a deleted entity from
/// matching a later entity that uses the same explicit channel identity.
/// Recreated rows must supply the next revision directly.
async fn migrate_v10(conn: &mut SqliteConnection) -> Result<()> {
    if !sqlite_table_exists(conn, "channels").await? {
        info!("Migration v10: channels not yet created, deferring to current DDL");
        return Ok(());
    }

    let mut transaction = conn.begin().await?;
    ensure!(
        sqlite_column_exists(&mut transaction, "channels", "revision").await?,
        "Migration v10 requires the v9 channels.revision column"
    );

    let has_exhausted_revision: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM channels WHERE revision >= 9223372036854775807)",
    )
    .fetch_one(&mut *transaction)
    .await?;
    ensure!(
        !has_exhausted_revision,
        "Migration v10 cannot invalidate an exhausted channel revision"
    );
    // Invalidate every token issued before the tombstone generation existed.
    // This closes the only recoverable v9 delete/recreate ABA case for live
    // rows; deleted identities absent from the v9 schema had no durable fact.
    sqlx::query("UPDATE channels SET revision = revision + 1")
        .execute(&mut *transaction)
        .await?;

    for statement in [
        CHANNEL_REVISION_TOMBSTONES_TABLE,
        CHANNEL_REVISION_INSERT_GUARD_TRIGGER,
        CHANNEL_REVISION_DELETE_GUARD_TRIGGER,
    ] {
        sqlx::query(statement).execute(&mut *transaction).await?;
    }
    transaction.commit().await?;
    info!("Migration v10: strict channel revision tombstone and ABA guards installed");
    Ok(())
}

/// v11: Add one shared CAS head for the complete logical-routing aggregate.
async fn migrate_v11(conn: &mut SqliteConnection) -> Result<()> {
    let mut transaction = conn.begin().await?;
    sqlx::query(CONFIGURATION_REVISIONS_TABLE)
        .execute(&mut *transaction)
        .await?;
    sqlx::query(
        "INSERT INTO configuration_revisions (scope, revision) \
         VALUES ('logical_routing', 1) ON CONFLICT(scope) DO NOTHING",
    )
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    info!("Migration v11: logical-routing CAS head installed");
    Ok(())
}

/// v13: Remove automatic channel-revision repair and require governed writes.
async fn migrate_v13(conn: &mut SqliteConnection) -> Result<()> {
    if !sqlite_table_exists(conn, "channels").await? {
        info!("Migration v13: channels not yet created, deferring to current DDL");
        return Ok(());
    }

    let mut transaction = conn.begin().await?;
    sqlx::query(CHANNEL_REVISION_TOMBSTONES_TABLE)
        .execute(&mut *transaction)
        .await?;
    for trigger in OBSOLETE_CHANNEL_REVISION_TRIGGER_NAMES {
        sqlx::query(&format!("DROP TRIGGER IF EXISTS {trigger}"))
            .execute(&mut *transaction)
            .await?;
    }
    for statement in [
        CHANNEL_REVISION_UPDATE_GUARD_TRIGGER,
        CHANNEL_REVISION_STEP_GUARD_TRIGGER,
        CHANNEL_REVISION_INSERT_GUARD_TRIGGER,
        CHANNEL_REVISION_DELETE_GUARD_TRIGGER,
        CHANNEL_ID_INSERT_GUARD_TRIGGER,
        CHANNEL_ID_UPDATE_GUARD_TRIGGER,
    ] {
        sqlx::query(statement).execute(&mut *transaction).await?;
    }
    transaction.commit().await?;
    info!("Migration v13: strict channel revision guards installed");
    Ok(())
}

async fn sqlite_table_exists(conn: &mut SqliteConnection, table: &str) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name=?")
            .bind(table)
            .fetch_one(&mut *conn)
            .await?,
    )
}

/// Initialize all database tables in aether.db
///
/// Creates all tables, indexes, and triggers needed by Aether services.
/// This is a unified initialization that replaces the old per-service approach.
///
/// @input db_path: `impl AsRef<Path>` - Path to SQLite database file
/// @output `Result<()>` - Success or initialization error
/// @throws anyhow::Error - Database connection or schema creation failure
/// @side-effects Creates database file if not exists, creates all tables/indexes/triggers
pub async fn init_database(db_path: impl AsRef<Path>) -> Result<()> {
    let db_path = db_path.as_ref();

    // Ensure data directory exists
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    // Connect to database with shared options (foreign_keys=ON, WAL, create_if_missing)
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect_with(common::bootstrap_database::sqlite_connect_options(
            db_path.to_str().unwrap_or_default(),
        ))
        .await
        .with_context(|| "Failed to connect to database")?;

    // Set file permissions for Docker compatibility
    file_utils::set_database_permissions(db_path)?;

    // Run versioned schema migrations (PRAGMA user_version based).
    // The legacy "id TEXT" rules-table rebuild is now `migrate_v0`, gated on
    // `current < 1` — there is no separate post-migration step any more.
    run_migrations(&pool).await?;

    common::schema::init_configuration_schema(&pool).await?;
    create_indexes(&pool).await?;

    // === Triggers ===
    create_triggers(&pool).await?;

    info!("DB init: {}", db_path.display());
    Ok(())
}

/// Create all database indexes
async fn create_indexes(pool: &SqlitePool) -> Result<()> {
    // Point tables indexes
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_telemetry_points_channel ON telemetry_points(channel_id)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_signal_points_channel ON signal_points(channel_id)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_control_points_channel ON control_points(channel_id)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_adjustment_points_channel ON adjustment_points(channel_id)",
    )
    .execute(pool)
    .await?;

    // Instance routing indexes
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_measurement_routing_instance ON measurement_routing(instance_id)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_action_routing_instance ON action_routing(instance_id)",
    )
    .execute(pool)
    .await?;

    // Rule indexes
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_rules_enabled ON rules(enabled)")
        .execute(pool)
        .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_rule_history_rule ON rule_history(rule_id)")
        .execute(pool)
        .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_rule_history_time ON rule_history(triggered_at)")
        .execute(pool)
        .await?;

    Ok(())
}

/// Create routing cleanup and governance triggers.
async fn create_triggers(pool: &SqlitePool) -> Result<()> {
    // Validation reads and trigger replacement must share one write-intent
    // transaction. A deferred transaction lets concurrent initializers all
    // acquire read locks and then fail while upgrading to a writer; IMMEDIATE
    // serializes that upgrade through SQLite's configured busy timeout.
    let mut transaction = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .context("begin logical-routing trigger transaction")?;
    validate_existing_logical_routing(&mut transaction).await?;

    // Legacy point cleanup triggers silently changed the logical-routing
    // aggregate without its CAS/audit boundary. Remove them even from an
    // already initialized database; governed point deletion now rejects a
    // referenced T/S point until routing authority removes the route.
    for trigger in [
        "cleanup_routing_on_telemetry_delete",
        "cleanup_routing_on_signal_delete",
        "cleanup_routing_on_control_delete",
        "cleanup_routing_on_adjustment_delete",
    ]
    .into_iter()
    .chain(LOGICAL_ROUTING_INTEGRITY_TRIGGER_NAMES.iter().copied())
    {
        sqlx::query(&format!("DROP TRIGGER IF EXISTS {trigger}"))
            .execute(&mut *transaction)
            .await?;
    }

    // Routing is a separate governed aggregate. Direct SQL may not create a
    // dangling/mistyped target or let parent/point foreign-key actions mutate
    // routing without its CAS and audit boundary.
    for trigger in LOGICAL_ROUTING_INTEGRITY_TRIGGERS {
        sqlx::query(trigger).execute(&mut *transaction).await?;
    }

    transaction.commit().await?;

    Ok(())
}

async fn validate_existing_logical_routing(
    transaction: &mut sqlx::Transaction<'_, Sqlite>,
) -> Result<()> {
    let invalid_measurement_routes: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM measurement_routing AS route \
         WHERE NOT EXISTS (\
                   SELECT 1 FROM instances \
                   WHERE instance_id = route.instance_id \
                     AND instance_name = route.instance_name\
               ) \
            OR route.channel_id IS NULL \
            OR route.channel_type IS NULL \
            OR route.channel_point_id IS NULL \
            OR (route.channel_type = 'T' AND NOT EXISTS (\
                   SELECT 1 FROM telemetry_points \
                   WHERE channel_id = route.channel_id \
                     AND point_id = route.channel_point_id\
               )) \
            OR (route.channel_type = 'S' AND NOT EXISTS (\
                   SELECT 1 FROM signal_points \
                   WHERE channel_id = route.channel_id \
                     AND point_id = route.channel_point_id\
               )) \
            OR route.channel_type NOT IN ('T', 'S')",
    )
    .fetch_one(&mut **transaction)
    .await?;
    ensure!(
        invalid_measurement_routes == 0,
        "logical-routing integrity validation found {invalid_measurement_routes} invalid measurement route(s); repair them through the governed measurement-routing command before initialization"
    );

    let invalid_action_routes: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM action_routing AS route \
         WHERE NOT EXISTS (\
                   SELECT 1 FROM instances \
                   WHERE instance_id = route.instance_id \
                     AND instance_name = route.instance_name\
               ) \
            OR route.channel_id IS NULL \
            OR route.channel_type IS NULL \
            OR route.channel_point_id IS NULL \
            OR (route.channel_type = 'C' AND NOT EXISTS (\
                   SELECT 1 FROM control_points \
                   WHERE channel_id = route.channel_id \
                     AND point_id = route.channel_point_id\
               )) \
            OR (route.channel_type = 'A' AND NOT EXISTS (\
                   SELECT 1 FROM adjustment_points \
                   WHERE channel_id = route.channel_id \
                     AND point_id = route.channel_point_id\
               )) \
            OR route.channel_type NOT IN ('C', 'A')",
    )
    .fetch_one(&mut **transaction)
    .await?;
    ensure!(
        invalid_action_routes == 0,
        "logical-routing integrity validation found {invalid_action_routes} invalid action route(s); repair them through the governed action-routing command before initialization"
    );
    Ok(())
}
