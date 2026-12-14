use super::*;

struct PointTableMigration {
    table: &'static str,
    new_table: &'static str,
    legacy_backup_table: &'static str,
    create_sql: &'static str,
    copy_sql: &'static str,
}

const POINT_TABLE_MIGRATIONS: [PointTableMigration; 4] = [
    PointTableMigration {
        table: "telemetry_points",
        new_table: "telemetry_points_new",
        legacy_backup_table: "telemetry_points_backup",
        create_sql: r#"
            CREATE TABLE telemetry_points_new (
                point_id INTEGER NOT NULL,
                channel_id INTEGER NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
                signal_name TEXT NOT NULL,
                scale REAL DEFAULT 1.0,
                offset REAL DEFAULT 0.0,
                unit TEXT,
                reverse INTEGER DEFAULT 0,
                data_type TEXT,
                description TEXT,
                protocol_mappings TEXT,
                PRIMARY KEY (channel_id, point_id)
            )
        "#,
        copy_sql: r#"
            INSERT INTO telemetry_points_new
                (point_id, channel_id, signal_name, scale, offset, unit, reverse,
                 data_type, description, protocol_mappings)
            SELECT point_id, channel_id, signal_name, scale, offset, unit, reverse,
                   data_type, description, protocol_mappings
            FROM telemetry_points
        "#,
    },
    PointTableMigration {
        table: "signal_points",
        new_table: "signal_points_new",
        legacy_backup_table: "signal_points_backup",
        create_sql: r#"
            CREATE TABLE signal_points_new (
                point_id INTEGER NOT NULL,
                channel_id INTEGER NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
                signal_name TEXT NOT NULL,
                scale REAL DEFAULT 1.0,
                offset REAL DEFAULT 0.0,
                unit TEXT,
                reverse INTEGER DEFAULT 0,
                normal_state INTEGER DEFAULT 0,
                data_type TEXT,
                description TEXT,
                protocol_mappings TEXT,
                PRIMARY KEY (channel_id, point_id)
            )
        "#,
        copy_sql: r#"
            INSERT INTO signal_points_new
                (point_id, channel_id, signal_name, scale, offset, unit, reverse,
                 normal_state, data_type, description, protocol_mappings)
            SELECT point_id, channel_id, signal_name, scale, offset, unit, reverse,
                   normal_state, data_type, description, protocol_mappings
            FROM signal_points
        "#,
    },
    PointTableMigration {
        table: "control_points",
        new_table: "control_points_new",
        legacy_backup_table: "control_points_backup",
        create_sql: r#"
            CREATE TABLE control_points_new (
                point_id INTEGER NOT NULL,
                channel_id INTEGER NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
                signal_name TEXT NOT NULL,
                scale REAL DEFAULT 1.0,
                offset REAL DEFAULT 0.0,
                unit TEXT,
                reverse INTEGER DEFAULT 0,
                data_type TEXT,
                description TEXT,
                protocol_mappings TEXT,
                PRIMARY KEY (channel_id, point_id)
            )
        "#,
        copy_sql: r#"
            INSERT INTO control_points_new
                (point_id, channel_id, signal_name, scale, offset, unit, reverse,
                 data_type, description, protocol_mappings)
            SELECT point_id, channel_id, signal_name, scale, offset, unit, reverse,
                   data_type, description, protocol_mappings
            FROM control_points
        "#,
    },
    PointTableMigration {
        table: "adjustment_points",
        new_table: "adjustment_points_new",
        legacy_backup_table: "adjustment_points_backup",
        create_sql: r#"
            CREATE TABLE adjustment_points_new (
                point_id INTEGER NOT NULL,
                channel_id INTEGER NOT NULL REFERENCES channels(channel_id) ON DELETE CASCADE,
                signal_name TEXT NOT NULL,
                scale REAL DEFAULT 1.0,
                offset REAL DEFAULT 0.0,
                unit TEXT,
                reverse INTEGER DEFAULT 0,
                data_type TEXT,
                description TEXT,
                protocol_mappings TEXT,
                PRIMARY KEY (channel_id, point_id)
            )
        "#,
        copy_sql: r#"
            INSERT INTO adjustment_points_new
                (point_id, channel_id, signal_name, scale, offset, unit, reverse,
                 data_type, description, protocol_mappings)
            SELECT point_id, channel_id, signal_name, scale, offset, unit, reverse,
                   data_type, description, protocol_mappings
            FROM adjustment_points
        "#,
    },
];

/// v7: Add cascading channel ownership to every point table.
///
/// Older installers rebuilt these tables one process invocation at a time,
/// which exposed a window where live point data had been moved into ad-hoc
/// backup tables. This migration rebuilds all four tables under one
/// `BEGIN IMMEDIATE`, copies named columns only, and validates both row counts
/// and foreign keys before committing. Existing explicit indexes and triggers
/// are restored and verified in the same transaction. Stale `*_new` and legacy
/// installer `*_backup` tables are treated as errors; they are never
/// overwritten or adopted.
pub(super) async fn migrate_v7(conn: &mut SqliteConnection) -> Result<()> {
    info!("Migration v7: point tables gain ON DELETE CASCADE");

    // Foreign-key enforcement is a connection setting and SQLite ignores
    // attempts to change it inside a transaction. Enable and verify it first.
    sqlx::query("PRAGMA foreign_keys=ON")
        .execute(&mut *conn)
        .await?;
    let foreign_keys_enabled: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
        .fetch_one(&mut *conn)
        .await?;
    ensure!(
        foreign_keys_enabled == 1,
        "Migration v7 requires SQLite foreign key enforcement"
    );

    let mut transaction = begin_immediate_transaction(conn, 7).await?;
    let result = migrate_v7_in_transaction(&mut transaction).await;
    finish_immediate_transaction(transaction, 7, result).await?;
    info!("Migration v7: complete");
    Ok(())
}

async fn migrate_v7_in_transaction(conn: &mut SqliteConnection) -> Result<()> {
    ensure_no_legacy_point_backups(conn).await?;

    let mut existing_tables = 0_usize;
    for migration in &POINT_TABLE_MIGRATIONS {
        if sqlite_table_exists(conn, migration.table).await? {
            existing_tables += 1;
        }
    }

    if existing_tables == 0 {
        ensure_no_stale_point_tables(conn).await?;
        info!("Migration v7: point tables not yet created, skipping rebuild");
        return Ok(());
    }
    if existing_tables != POINT_TABLE_MIGRATIONS.len() {
        ensure_no_stale_point_tables(conn).await?;
        bail!("Migration v7 requires all four live point tables; found {existing_tables}");
    }

    let mut all_have_cascade = true;
    for migration in &POINT_TABLE_MIGRATIONS {
        all_have_cascade &= point_table_has_cascade(conn, migration.table).await?;
    }
    if all_have_cascade {
        ensure_no_stale_point_tables(conn).await?;
        info!("Migration v7: point tables already use ON DELETE CASCADE");
        return Ok(());
    }

    // Any trigger that references a point table makes SQLite reparse that
    // dependency while the table is being rebuilt. Remove the canonical
    // integrity layer inside this same transaction and restore it after all
    // four identities are stable; rollback restores the original definitions
    // if any rebuild step fails.
    for trigger in LOGICAL_ROUTING_INTEGRITY_TRIGGER_NAMES {
        sqlx::query(&format!("DROP TRIGGER IF EXISTS {trigger}"))
            .execute(&mut *conn)
            .await?;
    }

    // Check each staging name immediately before it is used. If a later table
    // is stale, earlier rebuilds have already happened inside this transaction;
    // the outer rollback must restore every live table and its data.
    for migration in &POINT_TABLE_MIGRATIONS {
        if sqlite_table_exists(conn, migration.new_table).await? {
            bail!(
                "Migration v7 refuses stale staging table `{}`",
                migration.new_table
            );
        }

        let original_rows: i64 =
            sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {}", migration.table))
                .fetch_one(&mut *conn)
                .await?;
        let schema_objects = point_table_schema_objects(conn, migration.table).await?;

        sqlx::query(migration.create_sql)
            .execute(&mut *conn)
            .await
            .with_context(|| format!("create {}", migration.new_table))?;
        ensure!(
            point_table_has_cascade(conn, migration.new_table).await?,
            "Migration v7 staging table `{}` has the wrong channel foreign key",
            migration.new_table
        );

        sqlx::query(migration.copy_sql)
            .execute(&mut *conn)
            .await
            .with_context(|| format!("copy named columns into {}", migration.new_table))?;

        let copied_rows: i64 =
            sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {}", migration.new_table))
                .fetch_one(&mut *conn)
                .await?;
        ensure!(
            copied_rows == original_rows,
            "Migration v7 row-count mismatch for `{}`: expected {original_rows}, copied {copied_rows}",
            migration.table
        );
        ensure_point_foreign_keys_valid(conn, migration.new_table).await?;

        sqlx::query(&format!("DROP TABLE {}", migration.table))
            .execute(&mut *conn)
            .await?;
        sqlx::query(&format!(
            "ALTER TABLE {} RENAME TO {}",
            migration.new_table, migration.table
        ))
        .execute(&mut *conn)
        .await?;

        restore_point_table_schema_objects(conn, migration.table, &schema_objects).await?;

        ensure!(
            point_table_has_cascade(conn, migration.table).await?,
            "Migration v7 live table `{}` lost its cascading channel foreign key",
            migration.table
        );
        ensure_point_foreign_keys_valid(conn, migration.table).await?;
    }

    for trigger in LOGICAL_ROUTING_INTEGRITY_TRIGGERS {
        sqlx::query(trigger).execute(&mut *conn).await?;
    }

    Ok(())
}

async fn point_table_has_cascade(conn: &mut SqliteConnection, table: &str) -> Result<bool> {
    let matching_foreign_keys: i64 = sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM pragma_foreign_key_list('{table}') \
         WHERE \"table\" = 'channels' \
           AND \"from\" = 'channel_id' \
           AND \"to\" = 'channel_id' \
           AND UPPER(on_delete) = 'CASCADE'"
    ))
    .fetch_one(&mut *conn)
    .await?;
    Ok(matching_foreign_keys == 1)
}

async fn ensure_point_foreign_keys_valid(conn: &mut SqliteConnection, table: &str) -> Result<()> {
    let violation = sqlx::query(&format!("PRAGMA foreign_key_check('{table}')"))
        .fetch_optional(&mut *conn)
        .await?;
    ensure!(
        violation.is_none(),
        "Migration v7 foreign-key validation failed for `{table}`"
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PointTableSchemaObject {
    object_type: String,
    name: String,
    sql: String,
}

async fn point_table_schema_objects(
    conn: &mut SqliteConnection,
    table: &str,
) -> Result<Vec<PointTableSchemaObject>> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT type, name, sql FROM sqlite_master \
         WHERE tbl_name = ? AND type IN ('index', 'trigger') AND sql IS NOT NULL \
         ORDER BY type, name",
    )
    .bind(table)
    .fetch_all(&mut *conn)
    .await?;

    Ok(rows
        .into_iter()
        .map(|(object_type, name, sql)| PointTableSchemaObject {
            object_type,
            name,
            sql,
        })
        .collect())
}

async fn restore_point_table_schema_objects(
    conn: &mut SqliteConnection,
    table: &str,
    schema_objects: &[PointTableSchemaObject],
) -> Result<()> {
    for object in schema_objects {
        sqlx::query(&object.sql)
            .execute(&mut *conn)
            .await
            .with_context(|| {
                format!(
                    "restore {} `{}` for point table `{table}`",
                    object.object_type, object.name
                )
            })?;
    }

    let restored = point_table_schema_objects(conn, table).await?;
    ensure!(
        restored == schema_objects,
        "Migration v7 did not exactly restore indexes/triggers for `{table}`"
    );
    Ok(())
}

async fn ensure_no_stale_point_tables(conn: &mut SqliteConnection) -> Result<()> {
    for migration in &POINT_TABLE_MIGRATIONS {
        if sqlite_table_exists(conn, migration.new_table).await? {
            bail!(
                "Migration v7 refuses stale staging table `{}`",
                migration.new_table
            );
        }
    }
    Ok(())
}

async fn ensure_no_legacy_point_backups(conn: &mut SqliteConnection) -> Result<()> {
    for migration in &POINT_TABLE_MIGRATIONS {
        if sqlite_table_exists(conn, migration.legacy_backup_table).await? {
            bail!(
                "Migration v7 refuses legacy installer backup table `{}`; \
                 recover its data before retrying",
                migration.legacy_backup_table
            );
        }
    }
    Ok(())
}
