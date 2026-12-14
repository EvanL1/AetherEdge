use common::schema::{
    ACTION_ROUTING_TABLE, ADJUSTMENT_POINTS_TABLE, CHANNELS_TABLE, CONTROL_POINTS_TABLE,
    INSTANCES_TABLE, MEASUREMENT_ROUTING_TABLE, SIGNAL_POINTS_TABLE, TELEMETRY_POINTS_TABLE,
};
use std::collections::BTreeMap;

use anyhow::Context as _;
use sqlx::sqlite::SqlitePoolOptions;
use tempfile::TempDir;

use super::*;

mod points;
mod routing;

async fn memory_pool() -> Result<SqlitePool> {
    Ok(SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await?)
}

async fn initialized_pool(path: &Path) -> Result<SqlitePool> {
    init_database(path).await?;
    let options = common::bootstrap_database::sqlite_connect_options(
        path.to_str().context("database path must be UTF-8")?,
    );
    Ok(SqlitePoolOptions::new().connect_with(options).await?)
}

const LEGACY_JSON_POINT_MAPPINGS_TABLE: &str = r#"
    CREATE TABLE json_point_mappings (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        channel_id INTEGER NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
        point_id INTEGER NOT NULL,
        point_type TEXT NOT NULL,
        json_path TEXT NOT NULL,
        data_type TEXT DEFAULT 'float',
        scale REAL DEFAULT 1.0,
        offset REAL DEFAULT 0.0,
        description TEXT,
        UNIQUE(channel_id, point_id, point_type)
    )
"#;

async fn prepare_channel_delete(pool: &SqlitePool, channel_id: i64) -> Result<i64> {
    let revision: i64 = sqlx::query_scalar("SELECT revision FROM channels WHERE channel_id = ?")
        .bind(channel_id)
        .fetch_one(pool)
        .await?;
    let tombstone = revision
        .checked_add(1)
        .context("channel revision exhausted in test fixture")?;
    sqlx::query(
        "INSERT INTO channel_revision_tombstones (channel_id, last_revision) VALUES (?, ?) \
         ON CONFLICT(channel_id) DO UPDATE SET last_revision = excluded.last_revision",
    )
    .bind(channel_id)
    .bind(tombstone)
    .execute(pool)
    .await?;
    Ok(tombstone)
}

async fn legacy_json_mapping_pool() -> Result<SqlitePool> {
    let pool = memory_pool().await?;
    sqlx::query(CHANNELS_TABLE).execute(&pool).await?;
    for ddl in [
        TELEMETRY_POINTS_TABLE,
        SIGNAL_POINTS_TABLE,
        CONTROL_POINTS_TABLE,
        ADJUSTMENT_POINTS_TABLE,
    ] {
        sqlx::query(ddl).execute(&pool).await?;
    }
    sqlx::query(LEGACY_JSON_POINT_MAPPINGS_TABLE)
        .execute(&pool)
        .await?;
    sqlx::query("PRAGMA user_version = 11")
        .execute(&pool)
        .await?;
    Ok(pool)
}

#[tokio::test]
async fn migrate_v12_atomically_moves_every_json_mapping_inline_and_drops_legacy_table()
-> Result<()> {
    let pool = legacy_json_mapping_pool().await?;
    sqlx::query(
        "INSERT INTO channels (channel_id, name, protocol, enabled, config) \
         VALUES (7, 'mqtt-channel', 'mqtt', 0, '{}')",
    )
    .execute(&pool)
    .await?;
    for (table, point_id) in [
        ("telemetry_points", 1_i64),
        ("signal_points", 2),
        ("control_points", 3),
        ("adjustment_points", 4),
    ] {
        sqlx::query(&format!(
            "INSERT INTO {table} (channel_id, point_id, signal_name) \
             VALUES (7, ?, 'legacy')"
        ))
        .bind(point_id)
        .execute(&pool)
        .await?;
    }
    sqlx::query(
        "INSERT INTO json_point_mappings \
         (channel_id, point_id, point_type, json_path, data_type, scale, offset, description) \
         VALUES (7, 1, 'T', '$.telemetry', 'float', 0.1, -1.0, 'power'), \
                (7, 2, 'S', '$.signal', 'boolean', 1.0, 0.0, NULL), \
                (7, 3, 'C', '$.control', 'integer', 2.0, 1.0, NULL), \
                (7, 4, 'A', '$.adjustment', 'str', 1.0, 0.0, NULL)",
    )
    .execute(&pool)
    .await?;

    run_migrations(&pool).await?;

    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE type = 'table' AND name = 'json_point_mappings'",
        )
        .fetch_one(&pool)
        .await?,
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("PRAGMA user_version")
            .fetch_one(&pool)
            .await?,
        SCHEMA_VERSION as i64
    );
    let telemetry: String = sqlx::query_scalar(
        "SELECT protocol_mappings FROM telemetry_points \
         WHERE channel_id = 7 AND point_id = 1",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&telemetry)?,
        serde_json::json!({
            "json_path": "$.telemetry",
            "data_type": "float",
            "scale": 0.1,
            "offset": -1.0,
            "description": "power"
        })
    );
    for (table, point_id, expected_type) in [
        ("signal_points", 2_i64, "bool"),
        ("control_points", 3, "int"),
        ("adjustment_points", 4, "string"),
    ] {
        let mapping: String = sqlx::query_scalar(&format!(
            "SELECT protocol_mappings FROM {table} \
             WHERE channel_id = 7 AND point_id = ?"
        ))
        .bind(point_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&mapping)?["data_type"],
            expected_type
        );
    }
    Ok(())
}

#[tokio::test]
async fn migrate_v12_rolls_back_all_rows_on_non_equivalent_inline_conflict() -> Result<()> {
    let pool = legacy_json_mapping_pool().await?;
    sqlx::query(
        "INSERT INTO channels (channel_id, name, protocol, enabled, config) \
         VALUES (7, 'http-channel', 'http', 0, '{}')",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO telemetry_points \
         (channel_id, point_id, signal_name, protocol_mappings) \
         VALUES (7, 1, 'first', NULL), \
                (7, 2, 'conflict', '{\"json_path\":\"$.new\"}')",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO json_point_mappings \
         (channel_id, point_id, point_type, json_path) \
         VALUES (7, 1, 'T', '$.first'), (7, 2, 'T', '$.old')",
    )
    .execute(&pool)
    .await?;

    let error = run_migrations(&pool)
        .await
        .expect_err("conflicting authority must fail closed");

    assert!(format!("{error:#}").contains("non-equivalent inline"));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("PRAGMA user_version")
            .fetch_one(&pool)
            .await?,
        11
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM json_point_mappings")
            .fetch_one(&pool)
            .await?,
        2
    );
    let first: Option<String> = sqlx::query_scalar(
        "SELECT protocol_mappings FROM telemetry_points \
         WHERE channel_id = 7 AND point_id = 1",
    )
    .fetch_one(&pool)
    .await?;
    assert!(first.is_none(), "earlier row must roll back with conflict");
    Ok(())
}

#[tokio::test]
async fn migrate_v12_rejects_non_json_protocol_without_dropping_legacy_rows() -> Result<()> {
    let pool = legacy_json_mapping_pool().await?;
    sqlx::query(
        "INSERT INTO channels (channel_id, name, protocol, enabled, config) \
         VALUES (7, 'modbus-channel', 'modbus_tcp', 0, '{}')",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO telemetry_points (channel_id, point_id, signal_name) \
         VALUES (7, 1, 'wrong-protocol')",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO json_point_mappings \
         (channel_id, point_id, point_type, json_path) \
         VALUES (7, 1, 'T', '$.value')",
    )
    .execute(&pool)
    .await?;

    let error = run_migrations(&pool)
        .await
        .expect_err("non-JSON protocol mapping must fail closed");

    assert!(format!("{error:#}").contains("non-JSON protocol"));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM json_point_mappings")
            .fetch_one(&pool)
            .await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn fresh_schema_has_no_legacy_json_mapping_table() -> Result<()> {
    let workspace = TempDir::new()?;
    let database_file = workspace.path().join("aether.db");
    let pool = initialized_pool(&database_file).await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE type = 'table' AND name = 'json_point_mappings'",
        )
        .fetch_one(&pool)
        .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn migrate_v11_installs_one_stable_logical_routing_cas_head() -> Result<()> {
    let pool = memory_pool().await?;
    sqlx::query("PRAGMA user_version = 10")
        .execute(&pool)
        .await?;

    run_migrations(&pool).await?;

    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT revision FROM configuration_revisions \
             WHERE scope = 'logical_routing'",
        )
        .fetch_one(&pool)
        .await?,
        1
    );
    sqlx::query(
        "UPDATE configuration_revisions SET revision = 7 \
         WHERE scope = 'logical_routing'",
    )
    .execute(&pool)
    .await?;
    let mut connection = pool.acquire().await?;
    migrate_v11(&mut connection).await?;
    drop(connection);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT revision FROM configuration_revisions \
             WHERE scope = 'logical_routing'",
        )
        .fetch_one(&pool)
        .await?,
        7,
        "idempotent migration must not reset the authority head"
    );
    Ok(())
}

const POINT_TABLE_COLUMNS: [(&str, &[&str]); 4] = [
    (
        "telemetry_points",
        &[
            "point_id",
            "channel_id",
            "signal_name",
            "scale",
            "offset",
            "unit",
            "reverse",
            "data_type",
            "description",
            "protocol_mappings",
        ],
    ),
    (
        "signal_points",
        &[
            "point_id",
            "channel_id",
            "signal_name",
            "scale",
            "offset",
            "unit",
            "reverse",
            "normal_state",
            "data_type",
            "description",
            "protocol_mappings",
        ],
    ),
    (
        "control_points",
        &[
            "point_id",
            "channel_id",
            "signal_name",
            "scale",
            "offset",
            "unit",
            "reverse",
            "data_type",
            "description",
            "protocol_mappings",
        ],
    ),
    (
        "adjustment_points",
        &[
            "point_id",
            "channel_id",
            "signal_name",
            "scale",
            "offset",
            "unit",
            "reverse",
            "data_type",
            "description",
            "protocol_mappings",
        ],
    ),
];

#[tokio::test]
async fn generic_schema_refuses_to_drop_pack_owned_legacy_properties() -> Result<()> {
    let pool = memory_pool().await?;
    sqlx::query(
        "CREATE TABLE instances (\
             instance_id INTEGER PRIMARY KEY,\
             instance_name TEXT NOT NULL UNIQUE,\
             product_name TEXT NOT NULL,\
             properties TEXT,\
             parent_id INTEGER,\
             created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,\
             updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP\
         )",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO instances (instance_id, instance_name, product_name, properties) \
         VALUES (1, 'legacy', 'DistributionDevice', '{\"domain_key\":42}')",
    )
    .execute(&pool)
    .await?;
    let mut connection = pool.acquire().await?;

    let error = migrate_v5(&mut connection)
        .await
        .err()
        .context("generic v5 migration unexpectedly consumed Pack-owned properties")?;

    assert!(format!("{error:#}").contains("Pack-owned legacy properties"));
    let properties: String =
        sqlx::query_scalar("SELECT properties FROM instances WHERE instance_id = 1")
            .fetch_one(&mut *connection)
            .await?;
    assert_eq!(properties, r#"{"domain_key":42}"#);
    Ok(())
}

#[tokio::test]
async fn generic_v2_marker_does_not_rewrite_distribution_product_names() -> Result<()> {
    let pool = memory_pool().await?;
    sqlx::query(
        "CREATE TABLE instances (instance_id INTEGER PRIMARY KEY, product_name TEXT NOT NULL)",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO instances (instance_id, product_name) VALUES (1, 'distribution_alias')",
    )
    .execute(&pool)
    .await?;
    let mut connection = pool.acquire().await?;

    migrate_v2(&mut connection).await?;

    let product: String =
        sqlx::query_scalar("SELECT product_name FROM instances WHERE instance_id = 1")
            .fetch_one(&mut *connection)
            .await?;
    assert_eq!(product, "distribution_alias");
    Ok(())
}

#[tokio::test]
async fn migrate_v9_and_v10_add_revision_and_aba_guards() -> Result<()> {
    let pool = memory_pool().await?;
    sqlx::query(
        "CREATE TABLE channels (\
             channel_id INTEGER NOT NULL PRIMARY KEY,\
             name TEXT NOT NULL UNIQUE,\
             protocol TEXT,\
             enabled INTEGER NOT NULL DEFAULT 1,\
             config TEXT,\
             created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,\
             updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP\
         )",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO channels (channel_id, name, protocol, enabled, config) \
         VALUES (7, 'pre-v9', 'modbus_tcp', 0, '{}')",
    )
    .execute(&pool)
    .await?;
    sqlx::query("PRAGMA user_version = 8")
        .execute(&pool)
        .await?;

    run_migrations(&pool).await?;

    assert_eq!(
        sqlx::query_scalar::<_, i64>("PRAGMA user_version")
            .fetch_one(&pool)
            .await?,
        SCHEMA_VERSION as i64
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT revision FROM channels WHERE channel_id = 7")
            .fetch_one(&pool)
            .await?,
        2,
        "v10 must invalidate every token issued before tombstones existed"
    );
    let error =
        sqlx::query("UPDATE channels SET config = '{\"unrevisioned\":true}' WHERE channel_id = 7")
            .execute(&pool)
            .await
            .expect_err("unrevisioned update must fail after migration");
    assert!(error.to_string().contains("requires explicit revision"));
    sqlx::query(
        "UPDATE channels SET config = '{\"revisioned\":true}', revision = 3 \
         WHERE channel_id = 7 AND revision = 2",
    )
    .execute(&pool)
    .await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT revision FROM channels WHERE channel_id = 7")
            .fetch_one(&pool)
            .await?,
        3
    );
    sqlx::query(
        "UPDATE channels SET protocol = 'modbus_tcp', revision = 4 \
         WHERE channel_id = 7 AND revision = 3",
    )
    .execute(&pool)
    .await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT revision FROM channels WHERE channel_id = 7")
            .fetch_one(&pool)
            .await?,
        4,
        "explicit CAS revision must not be incremented twice"
    );

    assert_eq!(prepare_channel_delete(&pool, 7).await?, 5);
    sqlx::query("DELETE FROM channels WHERE channel_id = 7")
        .execute(&pool)
        .await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT last_revision FROM channel_revision_tombstones WHERE channel_id = 7",
        )
        .fetch_one(&pool)
        .await?,
        5
    );
    sqlx::query(
        "INSERT INTO channels (channel_id, name, protocol, enabled, config, revision) \
         VALUES (7, 'revisioned-recreate', 'modbus_tcp', 0, '{}', 6)",
    )
    .execute(&pool)
    .await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT revision FROM channels WHERE channel_id = 7")
            .fetch_one(&pool)
            .await?,
        6,
        "recreation must explicitly advance beyond the delete tombstone"
    );

    Ok(())
}

#[tokio::test]
async fn migrate_v10_upgrades_an_existing_v9_database() -> Result<()> {
    let pool = memory_pool().await?;
    sqlx::query(CHANNELS_TABLE).execute(&pool).await?;
    sqlx::query(CHANNEL_REVISION_UPDATE_GUARD_TRIGGER)
        .execute(&pool)
        .await?;
    sqlx::query(CHANNEL_REVISION_STEP_GUARD_TRIGGER)
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO channels \
         (channel_id, name, protocol, enabled, config, revision) \
         VALUES (7, 'original-v9-entity', 'modbus_tcp', 0, '{}', 1)",
    )
    .execute(&pool)
    .await?;
    sqlx::query("DELETE FROM channels WHERE channel_id = 7")
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO channels \
         (channel_id, name, protocol, enabled, config, revision) \
         VALUES (7, 'replacement-v9-entity', 'modbus_tcp', 0, '{}', 1)",
    )
    .execute(&pool)
    .await?;
    sqlx::query("PRAGMA user_version = 9")
        .execute(&pool)
        .await?;

    run_migrations(&pool).await?;

    assert_eq!(
        sqlx::query_scalar::<_, i64>("PRAGMA user_version")
            .fetch_one(&pool)
            .await?,
        SCHEMA_VERSION as i64
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT revision FROM channels WHERE channel_id = 7")
            .fetch_one(&pool)
            .await?,
        2,
        "v10 must invalidate a token reused by a v9 delete/recreate cycle"
    );
    assert_eq!(prepare_channel_delete(&pool, 7).await?, 3);
    sqlx::query("DELETE FROM channels WHERE channel_id = 7")
        .execute(&pool)
        .await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT last_revision FROM channel_revision_tombstones WHERE channel_id = 7",
        )
        .fetch_one(&pool)
        .await?,
        3
    );
    sqlx::query(
        "INSERT INTO channels (channel_id, name, protocol, enabled, config, revision) \
         VALUES (7, 'revisioned-recreate', 'modbus_tcp', 0, '{}', 4)",
    )
    .execute(&pool)
    .await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT revision FROM channels WHERE channel_id = 7")
            .fetch_one(&pool)
            .await?,
        4,
        "recreation must explicitly advance beyond the v10 tombstone"
    );
    assert_eq!(
        sqlx::query("UPDATE channels SET name = 'stale-cas' WHERE channel_id = 7 AND revision = 1")
            .execute(&pool)
            .await?
            .rows_affected(),
        0,
        "a stale v9 CAS token must not match the recreated entity"
    );

    Ok(())
}

#[tokio::test]
async fn migration_dispatch_respects_the_stored_version() -> Result<()> {
    for version in [0, 1, SCHEMA_VERSION, SCHEMA_VERSION + 1] {
        let pool = memory_pool().await?;
        sqlx::query(&format!("PRAGMA user_version = {version}"))
            .execute(&pool)
            .await?;
        if version == 0 {
            sqlx::query("CREATE TABLE rules (id TEXT PRIMARY KEY)")
                .execute(&pool)
                .await?;
        } else {
            // Only v1 consumes this legacy table. Replaying it would rebuild absent instances.
            sqlx::query("CREATE TABLE products (id INTEGER PRIMARY KEY)")
                .execute(&pool)
                .await?;
        }
        run_migrations(&pool).await?;
        let mut conn = pool.acquire().await?;
        assert_eq!(
            sqlx::query_scalar::<_, i32>("PRAGMA user_version")
                .fetch_one(&mut *conn)
                .await?,
            version.max(SCHEMA_VERSION)
        );
        assert!(!sqlite_table_exists(&mut conn, "rules").await?);
        assert_eq!(
            sqlite_table_exists(&mut conn, "products").await?,
            version != 0
        );
        assert_eq!(
            sqlite_table_exists(&mut conn, "channel_templates").await?,
            version < 3
        );
    }
    Ok(())
}
