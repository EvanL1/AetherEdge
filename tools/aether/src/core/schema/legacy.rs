use super::*;

/// v0: Legacy ad-hoc rules-table rebuild (originally `migrate_rules_table_if_needed`).
///
/// Old prototype shape used `id TEXT` on the `rules` table. If we encounter
/// such a table on a freshly-imported DB, drop both `rules` and `rule_history`
/// so the post-migration `CREATE TABLE IF NOT EXISTS` recreates them with
/// the correct schema. Gated by `current < 1` in run_migrations so it only
/// runs on databases that pre-date the user_version system.
pub(super) async fn migrate_v0(conn: &mut SqliteConnection) -> Result<()> {
    let row = sqlx::query("SELECT type FROM pragma_table_info('rules') WHERE name = 'id'")
        .fetch_optional(&mut *conn)
        .await?;

    let Some(row) = row else {
        return Ok(()); // no rules table yet, nothing to do
    };

    let col_type: String = row.try_get("type")?;
    if !col_type.eq_ignore_ascii_case("TEXT") {
        return Ok(()); // already INTEGER-keyed, skip
    }

    warn!("Migration v0: legacy rules table (id TEXT) detected — dropping for rebuild");
    sqlx::query("DROP TABLE IF EXISTS rule_history")
        .execute(&mut *conn)
        .await?;
    sqlx::query("DROP TABLE IF EXISTS rules")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// v1: Remove `products` foreign key from `instances` table, drop obsolete tables
///
/// Old schema had `REFERENCES products(product_name)` on instances.product_name.
/// Products are now compile-time constants — the FK and table are no longer needed.
pub(super) async fn migrate_v1(conn: &mut SqliteConnection) -> Result<()> {
    if !sqlite_table_exists(conn, "products").await? {
        info!("Migration v1: skipped (products table not found)");
        return Ok(());
    }

    info!("Migration v1: rebuilding instances table, removing products FK");

    sqlx::query("PRAGMA foreign_keys=OFF")
        .execute(&mut *conn)
        .await?;

    // Rebuild instances without products FK (matches INSTANCES_TABLE DDL)
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS instances_new (
            instance_id INTEGER NOT NULL PRIMARY KEY,
            instance_name TEXT NOT NULL UNIQUE,
            product_name TEXT NOT NULL,
            parent_id INTEGER,
            properties TEXT,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (parent_id) REFERENCES instances(instance_id) ON DELETE SET NULL
        )",
    )
    .execute(&mut *conn)
    .await?;

    // Copy data — old table has no parent_id, defaults to NULL
    sqlx::query(
        "INSERT INTO instances_new
            (instance_id, instance_name, product_name, properties, created_at, updated_at)
         SELECT instance_id, instance_name, product_name, properties, created_at, updated_at
         FROM instances",
    )
    .execute(&mut *conn)
    .await?;

    sqlx::query("DROP TABLE instances")
        .execute(&mut *conn)
        .await?;
    sqlx::query("ALTER TABLE instances_new RENAME TO instances")
        .execute(&mut *conn)
        .await?;

    // Drop obsolete product-related tables
    for table in [
        "products",
        "measurement_points",
        "action_points",
        "property_templates",
        "product_library_meta",
    ] {
        sqlx::query(&format!("DROP TABLE IF EXISTS {table}"))
            .execute(&mut *conn)
            .await?;
    }

    sqlx::query("PRAGMA foreign_keys=ON")
        .execute(&mut *conn)
        .await?;

    info!("Migration v1: complete");
    Ok(())
}

/// v2 marker retained for schema-number continuity.
///
/// Domain product aliases were removed from the generic kernel in 0.5.0.
/// Distributions that used them must apply their Pack-owned compatibility
/// mapping before running the kernel schema upgrade.
pub(super) async fn migrate_v2(_conn: &mut SqliteConnection) -> Result<()> {
    info!("Migration v2: domain product aliases are Pack-owned (kernel no-op)");
    Ok(())
}

/// v3: Add `channel_templates` table for protocol point-table template management
///
/// Stores JSON snapshots of channel point definitions and protocol mappings,
/// enabling "save once → apply many" workflows for identically-configured devices.
pub(super) async fn migrate_v3(conn: &mut SqliteConnection) -> Result<()> {
    info!("Migration v3: creating channel_templates table");

    sqlx::query(CHANNEL_TEMPLATES_TABLE)
        .execute(&mut *conn)
        .await?;

    info!("Migration v3: complete");
    Ok(())
}

/// v4: Add `trigger_config` column to `rules` table
///
/// The column was added to DDL definitions but never migrated for existing databases.
/// Without it, `repository.rs::hydrate_rule()` fails with "no such column: trigger_config",
/// causing the rule engine to load zero rules.
pub(super) async fn migrate_v4(conn: &mut SqliteConnection) -> Result<()> {
    info!("Migration v4: adding trigger_config column to rules table");

    // If the rules table doesn't exist yet, skip — it will be created fresh
    // with trigger_config included when aether init runs the full DDL.
    if !sqlite_table_exists(conn, "rules").await? {
        info!("Migration v4: rules table not yet created, skipping ALTER TABLE");
        return Ok(());
    }

    // Check if column already exists (idempotent)
    if !sqlite_column_exists(conn, "rules", "trigger_config").await? {
        sqlx::query("ALTER TABLE rules ADD COLUMN trigger_config TEXT")
            .execute(&mut *conn)
            .await?;
        info!("Migration v4: added trigger_config column");
    } else {
        info!("Migration v4: trigger_config column already exists (skipped)");
    }

    Ok(())
}

async fn commit_rebuild(conn: &mut SqliteConnection) -> Result<()> {
    sqlx::query("COMMIT").execute(&mut *conn).await?;
    sqlx::query("PRAGMA foreign_keys=ON").execute(conn).await?;
    Ok(())
}

/// v5: Move per-instance property values out of `instances.properties` JSON
/// column into a dedicated `instance_properties` table, then drop the column.
///
/// Old shape: each instance row had a `properties TEXT` column holding a
/// `{name: value}` JSON map. That made single-property writes require a
/// read-modify-write of the whole map (last-write-wins on concurrent edits)
/// and left no schema-level constraint on which keys are valid.
///
/// New shape: one row per (instance_id, property_id) in `instance_properties`
/// — mirrors `measurement_routing` / `action_routing`. Resolving legacy names
/// to Pack-owned numeric property IDs is a distribution migration. The generic
/// kernel performs only the structural drop after all legacy maps are empty.
pub(super) async fn migrate_v5(conn: &mut SqliteConnection) -> Result<()> {
    info!("Migration v5: instance properties JSON column -> instance_properties table");

    // Wrap the entire migration in a transaction so a mid-flight crash leaves
    // no partial work behind. PRAGMA foreign_keys must be set outside any
    // transaction (SQLite no-ops it inside), so we toggle around the BEGIN.
    sqlx::query("PRAGMA foreign_keys=OFF")
        .execute(&mut *conn)
        .await?;
    sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;

    sqlx::query(INSTANCE_PROPERTIES_TABLE)
        .execute(&mut *conn)
        .await?;

    // Commit the table creation even if there are no legacy values to migrate.
    if !sqlite_table_exists(conn, "instances").await? {
        info!("Migration v5: instances table missing, skipping data migration");
        return commit_rebuild(conn).await;
    }
    if !sqlite_column_exists(conn, "instances", "properties").await? {
        info!("Migration v5: properties column already dropped, nothing to migrate");
        return commit_rebuild(conn).await;
    }

    // A generic kernel cannot resolve domain property names to Pack-owned
    //    numeric templates. Refuse to drop non-empty legacy data. The owning
    //    distribution must first apply its versioned Pack migration asset.
    let legacy_property_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM instances \
         WHERE properties IS NOT NULL AND TRIM(properties) NOT IN ('', '{}')",
    )
    .fetch_one(&mut *conn)
    .await?;
    if legacy_property_rows > 0 {
        sqlx::query("ROLLBACK").execute(&mut *conn).await?;
        sqlx::query("PRAGMA foreign_keys=ON")
            .execute(&mut *conn)
            .await?;
        anyhow::bail!(
            "{legacy_property_rows} instances still contain Pack-owned legacy properties; \
             apply the distribution's pre-v5 property migration before upgrading"
        );
    }

    // Rebuild `instances` without the `properties` column. SQLite < 3.35
    //    cannot DROP COLUMN, and even on newer versions table rebuild keeps
    //    behaviour consistent across deployments.
    sqlx::query(
        "CREATE TABLE instances_new (
            instance_id INTEGER NOT NULL PRIMARY KEY,
            instance_name TEXT NOT NULL UNIQUE,
            product_name TEXT NOT NULL,
            parent_id INTEGER,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (parent_id) REFERENCES instances(instance_id) ON DELETE SET NULL
        )",
    )
    .execute(&mut *conn)
    .await?;

    sqlx::query(
        "INSERT INTO instances_new \
            (instance_id, instance_name, product_name, parent_id, created_at, updated_at) \
         SELECT instance_id, instance_name, product_name, parent_id, created_at, updated_at \
         FROM instances",
    )
    .execute(&mut *conn)
    .await?;

    sqlx::query("DROP TABLE instances")
        .execute(&mut *conn)
        .await?;
    sqlx::query("ALTER TABLE instances_new RENAME TO instances")
        .execute(&mut *conn)
        .await?;

    commit_rebuild(conn).await?;

    info!("Migration v5: complete (properties column dropped)");
    Ok(())
}

// A missing table is created from current DDL after migrations.
async fn needs_rebuild(conn: &mut SqliteConnection, table: &str, clause: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=? AND COALESCE(sql, '') NOT LIKE ?)",
    ).bind(table).bind(clause).fetch_one(conn).await?)
}

/// v6: Structural integrity pass.
///
/// Rolls up several long-overdue fixes in one shot:
/// - `rules.id` gains AUTOINCREMENT so deleted ids are never reused
/// - `rule_history.rule_id` gains `ON DELETE CASCADE` (no more orphan history)
/// - `channel_templates.source_channel_id` gains FK to channels + an index
/// - Drops 2 unused indexes on `alert_rule` (description and created_at —
///   the former never matched equality, the latter rarely queried)
///
/// All work runs inside a single transaction with FK off; if anything fails
/// we leave the DB untouched.
pub(super) async fn migrate_v6(conn: &mut SqliteConnection) -> Result<()> {
    info!("Migration v6: structural integrity pass");

    sqlx::query("PRAGMA foreign_keys=OFF")
        .execute(&mut *conn)
        .await?;
    sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;

    // ── 1. Rebuild `rules` with AUTOINCREMENT ────────────────────────────
    //
    if needs_rebuild(conn, "rules", "%AUTOINCREMENT%").await? {
        sqlx::query(
            "CREATE TABLE rules_new (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL,
                description TEXT,
                enabled INTEGER DEFAULT 1,
                priority INTEGER DEFAULT 0,
                cooldown_ms INTEGER DEFAULT 0,
                trigger_config TEXT,
                nodes_json TEXT NOT NULL,
                flow_json TEXT,
                format TEXT DEFAULT 'vue-flow',
                created_at TEXT DEFAULT CURRENT_TIMESTAMP,
                updated_at TEXT DEFAULT CURRENT_TIMESTAMP
            )",
        )
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT INTO rules_new \
                (id, name, description, enabled, priority, cooldown_ms, trigger_config, \
                 nodes_json, flow_json, format, created_at, updated_at) \
             SELECT id, name, description, enabled, priority, cooldown_ms, trigger_config, \
                    nodes_json, flow_json, format, created_at, updated_at \
             FROM rules",
        )
        .execute(&mut *conn)
        .await?;
        // Seed sqlite_sequence so AUTOINCREMENT continues past the highest id.
        sqlx::query(
            "INSERT OR REPLACE INTO sqlite_sequence (name, seq) \
             SELECT 'rules_new', COALESCE(MAX(id), 0) FROM rules_new",
        )
        .execute(&mut *conn)
        .await?;
        sqlx::query("DROP TABLE rules").execute(&mut *conn).await?;
        sqlx::query("ALTER TABLE rules_new RENAME TO rules")
            .execute(&mut *conn)
            .await?;
        // Rename the sequence row too so it matches the renamed table.
        sqlx::query("UPDATE sqlite_sequence SET name='rules' WHERE name='rules_new'")
            .execute(&mut *conn)
            .await?;
        info!("Migration v6: rules table rebuilt with AUTOINCREMENT");
    }

    // ── 2. Rebuild `rule_history` with ON DELETE CASCADE ─────────────────
    if needs_rebuild(conn, "rule_history", "%ON DELETE CASCADE%").await? {
        // Clean orphaned history rows first — they would block the FK CHECK
        // once enforcement is enabled at the pool level (P1-1 follow-up).
        let orphans: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM rule_history \
             WHERE rule_id NOT IN (SELECT id FROM rules)",
        )
        .fetch_one(&mut *conn)
        .await?;
        if orphans > 0 {
            warn!(
                "Migration v6: deleting {} orphaned rule_history rows (no matching rule)",
                orphans
            );
            sqlx::query("DELETE FROM rule_history WHERE rule_id NOT IN (SELECT id FROM rules)")
                .execute(&mut *conn)
                .await?;
        }

        sqlx::query(
            "CREATE TABLE rule_history_new (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                rule_id INTEGER NOT NULL REFERENCES rules(id) ON DELETE CASCADE,
                triggered_at TEXT NOT NULL,
                execution_result TEXT,
                error TEXT
            )",
        )
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT INTO rule_history_new (id, rule_id, triggered_at, execution_result, error) \
             SELECT id, rule_id, triggered_at, execution_result, error FROM rule_history",
        )
        .execute(&mut *conn)
        .await?;
        sqlx::query("DROP TABLE rule_history")
            .execute(&mut *conn)
            .await?;
        sqlx::query("ALTER TABLE rule_history_new RENAME TO rule_history")
            .execute(&mut *conn)
            .await?;
        info!("Migration v6: rule_history rebuilt with ON DELETE CASCADE");
    }

    // ── 3. Rebuild `channel_templates` with FK + index ───────────────────
    if needs_rebuild(conn, "channel_templates", "%REFERENCES channels%").await? {
        // Null out any source_channel_id that no longer points at a real
        // channel — once FK is declared, those rows would fail constraint.
        sqlx::query(
            "UPDATE channel_templates SET source_channel_id = NULL \
             WHERE source_channel_id IS NOT NULL \
               AND source_channel_id NOT IN (SELECT channel_id FROM channels)",
        )
        .execute(&mut *conn)
        .await?;

        sqlx::query(
            "CREATE TABLE channel_templates_new (
                template_id       INTEGER PRIMARY KEY AUTOINCREMENT,
                name              TEXT NOT NULL UNIQUE,
                description       TEXT,
                protocol          TEXT NOT NULL,
                points_snapshot   TEXT NOT NULL,
                mappings_snapshot TEXT NOT NULL,
                source_channel_id INTEGER REFERENCES channels(channel_id) ON DELETE SET NULL,
                created_at        TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                updated_at        TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
            )",
        )
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT INTO channel_templates_new \
                (template_id, name, description, protocol, points_snapshot, \
                 mappings_snapshot, source_channel_id, created_at, updated_at) \
             SELECT template_id, name, description, protocol, points_snapshot, \
                    mappings_snapshot, source_channel_id, created_at, updated_at \
             FROM channel_templates",
        )
        .execute(&mut *conn)
        .await?;
        sqlx::query("DROP TABLE channel_templates")
            .execute(&mut *conn)
            .await?;
        sqlx::query("ALTER TABLE channel_templates_new RENAME TO channel_templates")
            .execute(&mut *conn)
            .await?;
        info!("Migration v6: channel_templates rebuilt with source_channel_id FK");
    }

    // Fresh databases get the index during bootstrap.
    if sqlite_table_exists(conn, "channel_templates").await? {
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_channel_templates_source \
             ON channel_templates(source_channel_id)",
        )
        .execute(&mut *conn)
        .await?;
    }

    // ── 4. Drop unused alert_rule indexes ────────────────────────────────
    sqlx::query("DROP INDEX IF EXISTS idx_alert_rule_description")
        .execute(&mut *conn)
        .await?;
    sqlx::query("DROP INDEX IF EXISTS idx_alert_rule_created_at")
        .execute(&mut *conn)
        .await?;

    commit_rebuild(conn).await?;

    info!("Migration v6: complete");
    Ok(())
}
