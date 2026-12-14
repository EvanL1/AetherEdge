use super::*;

async fn legacy_point_pool() -> Result<SqlitePool> {
    let pool = memory_pool().await?;

    sqlx::query("PRAGMA foreign_keys=ON").execute(&pool).await?;
    sqlx::query(CHANNELS_TABLE).execute(&pool).await?;

    for ddl in [
        TELEMETRY_POINTS_TABLE,
        SIGNAL_POINTS_TABLE,
        CONTROL_POINTS_TABLE,
        ADJUSTMENT_POINTS_TABLE,
    ] {
        let legacy_ddl = ddl.replace(" ON DELETE CASCADE", "");
        sqlx::query(&legacy_ddl).execute(&pool).await?;
    }

    sqlx::query(
        "INSERT INTO channels (channel_id, name, protocol, enabled, config) \
         VALUES (7, 'legacy-channel', 'modbus_tcp', 1, '{\"host\":\"127.0.0.1\"}')",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO telemetry_points \
         (point_id, channel_id, signal_name, scale, offset, unit, reverse, data_type, \
          description, protocol_mappings) \
         VALUES (101, 7, 'temperature', 1.5, -2.0, 'C', 1, 'f64', \
                 'telemetry sentinel', '{\"register\":1}')",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO signal_points \
         (point_id, channel_id, signal_name, scale, offset, unit, reverse, normal_state, \
          data_type, description, protocol_mappings) \
         VALUES (102, 7, 'breaker_closed', 2.5, 3.0, NULL, 0, 1, 'bool', \
                 'signal sentinel', '{\"bit\":2}')",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO control_points \
         (point_id, channel_id, signal_name, scale, offset, unit, reverse, data_type, \
          description, protocol_mappings) \
         VALUES (103, 7, 'start', 1.0, 0.0, NULL, 1, 'bool', \
                 'control sentinel', '{\"coil\":3}')",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO adjustment_points \
         (point_id, channel_id, signal_name, scale, offset, unit, reverse, data_type, \
          description, protocol_mappings) \
         VALUES (104, 7, 'setpoint', 0.1, -10.0, 'kW', 0, 'f32', \
                 'adjustment sentinel', '{\"holding\":4}')",
    )
    .execute(&pool)
    .await?;

    // Schema objects attached to rebuilt point tables must survive the
    // migration. Include both Aether's standard objects and arbitrary
    // operator-created objects in the fixture.
    for (index, table) in [
        ("idx_telemetry_points_channel", "telemetry_points"),
        ("idx_signal_points_channel", "signal_points"),
        ("idx_control_points_channel", "control_points"),
        ("idx_adjustment_points_channel", "adjustment_points"),
    ] {
        sqlx::query(&format!("CREATE INDEX {index} ON {table}(channel_id)"))
            .execute(&pool)
            .await?;
    }
    sqlx::query(
        "CREATE INDEX operator_signal_description \
         ON signal_points(description) WHERE description IS NOT NULL",
    )
    .execute(&pool)
    .await?;

    sqlx::query(INSTANCES_TABLE).execute(&pool).await?;
    sqlx::query(MEASUREMENT_ROUTING_TABLE)
        .execute(&pool)
        .await?;
    sqlx::query(ACTION_ROUTING_TABLE).execute(&pool).await?;
    sqlx::query(
        "INSERT INTO instances (instance_id, instance_name, product_name) \
         VALUES (1, 'migration-instance', 'ExampleDevice')",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO measurement_routing \
         (instance_id, instance_name, channel_id, channel_type, channel_point_id, measurement_id) \
         VALUES (1, 'migration-instance', 7, 'T', 101, 1), \
                (1, 'migration-instance', 7, 'S', 102, 2)",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO action_routing \
         (instance_id, instance_name, action_id, channel_id, channel_type, channel_point_id) \
         VALUES (1, 'migration-instance', 1, 7, 'C', 103), \
                (1, 'migration-instance', 2, 7, 'A', 104)",
    )
    .execute(&pool)
    .await?;
    common::schema::install_channel_revision_guards(&pool).await?;
    create_triggers(&pool).await?;

    sqlx::query("CREATE TABLE operator_point_audit (message TEXT NOT NULL)")
        .execute(&pool)
        .await?;
    sqlx::query(
        "CREATE TRIGGER operator_control_update \
         AFTER UPDATE ON control_points FOR EACH ROW \
         BEGIN \
             INSERT INTO operator_point_audit(message) VALUES (NEW.signal_name); \
         END",
    )
    .execute(&pool)
    .await?;

    sqlx::query("PRAGMA user_version = 6")
        .execute(&pool)
        .await?;

    Ok(pool)
}

async fn point_snapshot(pool: &SqlitePool) -> Result<BTreeMap<String, Vec<Vec<String>>>> {
    let mut snapshot = BTreeMap::new();

    for (table, columns) in POINT_TABLE_COLUMNS {
        let quoted_columns = columns
            .iter()
            .map(|column| format!("quote({column})"))
            .collect::<Vec<_>>()
            .join(", ");
        let rows = sqlx::query(&format!(
            "SELECT {quoted_columns} FROM {table} ORDER BY channel_id, point_id"
        ))
        .fetch_all(pool)
        .await?;
        let values = rows
            .iter()
            .map(|row| {
                (0..columns.len())
                    .map(|index| row.try_get(index))
                    .collect::<std::result::Result<Vec<String>, sqlx::Error>>()
            })
            .collect::<std::result::Result<Vec<_>, sqlx::Error>>()?;
        snapshot.insert(table.to_owned(), values);
    }

    Ok(snapshot)
}

async fn point_schema_snapshot(pool: &SqlitePool) -> Result<Vec<(String, String, String, String)>> {
    Ok(sqlx::query_as(
        "SELECT tbl_name, type, name, sql FROM sqlite_master \
         WHERE tbl_name IN \
             ('telemetry_points', 'signal_points', 'control_points', 'adjustment_points') \
           AND type IN ('index', 'trigger') AND sql IS NOT NULL \
         ORDER BY tbl_name, type, name",
    )
    .fetch_all(pool)
    .await?)
}

async fn routing_snapshot(pool: &SqlitePool) -> Result<BTreeMap<String, Vec<Vec<String>>>> {
    let mut snapshot = BTreeMap::new();
    for (table, columns) in [
        (
            "measurement_routing",
            &[
                "routing_id",
                "instance_id",
                "instance_name",
                "channel_id",
                "channel_type",
                "channel_point_id",
                "measurement_id",
                "description",
                "enabled",
                "created_at",
                "updated_at",
            ][..],
        ),
        (
            "action_routing",
            &[
                "routing_id",
                "instance_id",
                "instance_name",
                "action_id",
                "channel_id",
                "channel_type",
                "channel_point_id",
                "description",
                "enabled",
                "created_at",
                "updated_at",
            ][..],
        ),
    ] {
        let quoted_columns = columns
            .iter()
            .map(|column| format!("quote({column})"))
            .collect::<Vec<_>>()
            .join(", ");
        let rows = sqlx::query(&format!(
            "SELECT {quoted_columns} FROM {table} ORDER BY routing_id"
        ))
        .fetch_all(pool)
        .await?;
        let values = rows
            .iter()
            .map(|row| {
                (0..columns.len())
                    .map(|index| row.try_get(index))
                    .collect::<std::result::Result<Vec<String>, sqlx::Error>>()
            })
            .collect::<std::result::Result<Vec<_>, sqlx::Error>>()?;
        snapshot.insert(table.to_owned(), values);
    }
    Ok(snapshot)
}

async fn point_fk_delete_action(pool: &SqlitePool, table: &str) -> Result<String> {
    sqlx::query_scalar(&format!(
        "SELECT on_delete FROM pragma_foreign_key_list('{table}') \
         WHERE \"table\" = 'channels' AND \"from\" = 'channel_id' AND \"to\" = 'channel_id'"
    ))
    .fetch_one(pool)
    .await
    .with_context(|| format!("read {table}.channel_id foreign key"))
}

#[tokio::test]
async fn migrate_v7_preserves_all_point_data_and_adds_cascade() -> Result<()> {
    let pool = legacy_point_pool().await?;
    let before = point_snapshot(&pool).await?;
    let schema_before = point_schema_snapshot(&pool).await?;
    let routing_before = routing_snapshot(&pool).await?;

    run_migrations(&pool).await?;

    assert_eq!(
        sqlx::query_scalar::<_, i64>("PRAGMA user_version")
            .fetch_one(&pool)
            .await?,
        SCHEMA_VERSION as i64
    );
    assert_eq!(point_snapshot(&pool).await?, before);
    assert_eq!(point_schema_snapshot(&pool).await?, schema_before);
    assert_eq!(routing_snapshot(&pool).await?, routing_before);
    let constraints = sqlx::query_as::<_, (Option<f64>, Option<f64>, f64)>(
        "SELECT min_value, max_value, step FROM adjustment_points
         WHERE channel_id = 7 AND point_id = 104",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(constraints, (None, None, 1.0));
    for (table, _) in POINT_TABLE_COLUMNS {
        assert_eq!(point_fk_delete_action(&pool, table).await?, "CASCADE");
    }

    // Simulate the governed route-removal command before deleting its
    // channel; v7's assertion here concerns point-table FK behavior.
    for routing_table in ["measurement_routing", "action_routing"] {
        sqlx::query(&format!("DELETE FROM {routing_table}"))
            .execute(&pool)
            .await?;
    }
    prepare_channel_delete(&pool, 7).await?;
    sqlx::query("DELETE FROM channels WHERE channel_id = 7")
        .execute(&pool)
        .await?;
    for (table, _) in POINT_TABLE_COLUMNS {
        let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(&pool)
            .await?;
        assert_eq!(count, 0, "channel delete must cascade into {table}");
    }

    Ok(())
}

#[tokio::test]
async fn migrate_v7_stale_new_table_rolls_back_every_live_table() -> Result<()> {
    let pool = legacy_point_pool().await?;
    let before = point_snapshot(&pool).await?;
    let schema_before = point_schema_snapshot(&pool).await?;
    let routing_before = routing_snapshot(&pool).await?;
    sqlx::query("CREATE TABLE adjustment_points_new (marker TEXT NOT NULL)")
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO adjustment_points_new (marker) VALUES ('stale sentinel')")
        .execute(&pool)
        .await?;

    let error = run_migrations(&pool)
        .await
        .err()
        .context("v7 migration unexpectedly accepted a stale *_new table")?;
    assert!(
        format!("{error:#}").contains("adjustment_points_new"),
        "unexpected migration error: {error:#}"
    );

    assert_eq!(
        sqlx::query_scalar::<_, i64>("PRAGMA user_version")
            .fetch_one(&pool)
            .await?,
        6
    );
    assert_eq!(point_snapshot(&pool).await?, before);
    assert_eq!(point_schema_snapshot(&pool).await?, schema_before);
    assert_eq!(routing_snapshot(&pool).await?, routing_before);
    for (table, _) in POINT_TABLE_COLUMNS {
        assert_eq!(point_fk_delete_action(&pool, table).await?, "NO ACTION");
    }
    for table in [
        "telemetry_points_new",
        "signal_points_new",
        "control_points_new",
    ] {
        let exists: bool = sqlx::query_scalar(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name=?",
        )
        .bind(table)
        .fetch_one(&pool)
        .await?;
        assert!(!exists, "rollback left temporary table {table}");
    }
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT marker FROM adjustment_points_new LIMIT 1")
            .fetch_one(&pool)
            .await?,
        "stale sentinel"
    );

    // A successful immediate transaction proves the failed migration did
    // not leak its transaction into the pooled connection.
    let mut conn = pool.acquire().await?;
    begin_immediate_transaction(&mut conn, 7)
        .await?
        .rollback()
        .await?;

    Ok(())
}

#[tokio::test]
async fn migrate_v7_legacy_backup_table_fails_closed() -> Result<()> {
    let pool = legacy_point_pool().await?;
    let points_before = point_snapshot(&pool).await?;
    let schema_before = point_schema_snapshot(&pool).await?;
    let routing_before = routing_snapshot(&pool).await?;
    sqlx::query(
        "CREATE TABLE telemetry_points_backup AS \
         SELECT * FROM telemetry_points",
    )
    .execute(&pool)
    .await?;

    let error = run_migrations(&pool)
        .await
        .err()
        .context("v7 migration unexpectedly accepted a legacy *_backup table")?;
    assert!(
        format!("{error:#}").contains("telemetry_points_backup"),
        "unexpected migration error: {error:#}"
    );
    assert_eq!(point_snapshot(&pool).await?, points_before);
    assert_eq!(point_schema_snapshot(&pool).await?, schema_before);
    assert_eq!(routing_snapshot(&pool).await?, routing_before);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM telemetry_points_backup")
            .fetch_one(&pool)
            .await?,
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("PRAGMA user_version")
            .fetch_one(&pool)
            .await?,
        6
    );

    Ok(())
}

#[tokio::test]
async fn dropped_v7_transaction_guard_rolls_back_and_releases_write_lock() -> Result<()> {
    let pool = legacy_point_pool().await?;
    let before = point_snapshot(&pool).await?;
    let worker_pool = pool.clone();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();

    let task = tokio::spawn(async move {
        let mut conn = worker_pool.acquire().await?;
        let mut transaction = begin_immediate_transaction(&mut conn, 7).await?;
        sqlx::query(
            "UPDATE telemetry_points SET signal_name = 'uncommitted' \
             WHERE channel_id = 7 AND point_id = 101",
        )
        .execute(&mut *transaction)
        .await?;
        entered_tx
            .send(())
            .map_err(|()| anyhow!("cancellation test receiver disappeared"))?;
        std::future::pending::<()>().await;
        Ok::<(), anyhow::Error>(())
    });

    entered_rx
        .await
        .context("v7 transaction did not reach its cancellation point")?;
    task.abort();
    let join_error = task
        .await
        .err()
        .context("v7 transaction task unexpectedly completed")?;
    assert!(join_error.is_cancelled());

    assert_eq!(point_snapshot(&pool).await?, before);
    let mut conn = pool.acquire().await?;
    begin_immediate_transaction(&mut conn, 7)
        .await?
        .rollback()
        .await?;

    Ok(())
}
