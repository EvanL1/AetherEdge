use super::*;

#[tokio::test]
async fn database_initialization_is_repeatable() -> Result<()> {
    let workspace = TempDir::new()?;
    let database_file = workspace.path().join("aether.db");

    init_database(&database_file).await?;
    let pool = SqlitePool::connect(database_file.to_str().unwrap_or_default()).await?;
    let revisions = || {
        sqlx::query_as::<_, (String, i64)>(
            "SELECT scope, revision FROM configuration_revisions ORDER BY scope",
        )
        .fetch_all(&pool)
    };
    assert_eq!(
        revisions().await?,
        [
            ("automation_rules".into(), 1),
            ("logical_routing".into(), 1)
        ]
    );
    sqlx::query("UPDATE configuration_revisions SET revision = 7")
        .execute(&pool)
        .await?;
    init_database(&database_file).await?;
    assert_eq!(
        revisions().await?,
        [
            ("automation_rules".into(), 7),
            ("logical_routing".into(), 7)
        ]
    );

    Ok(())
}

#[tokio::test]
async fn database_initialization_is_safe_when_repeated_concurrently() -> Result<()> {
    let workspace = TempDir::new()?;
    let database_file = workspace.path().join("aether.db");
    init_database(&database_file).await?;

    let (first, second, third, fourth) = tokio::join!(
        init_database(&database_file),
        init_database(&database_file),
        init_database(&database_file),
        init_database(&database_file),
    );
    for result in [first, second, third, fourth] {
        result?;
    }

    Ok(())
}

#[tokio::test]
async fn fresh_database_installs_strict_channel_revision_contract() -> Result<()> {
    let workspace = TempDir::new()?;
    let database_file = workspace.path().join("aether.db");
    let pool = initialized_pool(&database_file).await?;

    sqlx::query(
        "INSERT INTO channels (channel_id, name, protocol, enabled, config) \
         VALUES (7, 'fresh-current', 'modbus_tcp', 0, '{}')",
    )
    .execute(&pool)
    .await?;
    let error = sqlx::query("UPDATE channels SET name = 'unrevisioned' WHERE channel_id = 7")
        .execute(&pool)
        .await
        .expect_err("unrevisioned update must fail");
    assert!(error.to_string().contains("requires explicit revision"));
    sqlx::query(
        "UPDATE channels SET name = 'revisioned-write', revision = revision + 1 \
         WHERE channel_id = 7 AND revision = 1",
    )
    .execute(&pool)
    .await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT revision FROM channels WHERE channel_id = 7")
            .fetch_one(&pool)
            .await?,
        2
    );

    sqlx::query(
        "UPDATE channels SET protocol = 'modbus_tcp', revision = revision + 1 \
         WHERE channel_id = 7 AND revision = 2",
    )
    .execute(&pool)
    .await?;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT revision FROM channels WHERE channel_id = 7")
            .fetch_one(&pool)
            .await?,
        3,
        "explicit governed update must not be bumped twice"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE type = 'trigger' \
               AND name IN (\
                   'bump_channel_revision',\
                   'reject_exhausted_channel_revision',\
                   'reject_exhausted_channel_revision_on_recreate',\
                   'advance_channel_revision_on_recreate',\
                   'reject_exhausted_channel_revision_on_delete',\
                   'tombstone_channel_revision_on_delete'\
               )",
        )
        .fetch_one(&pool)
        .await?,
        0,
        "automatic repair triggers must be absent"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE type = 'trigger' \
               AND name IN (\
                   'require_channel_revision_on_update',\
                   'require_next_channel_revision',\
                   'require_fresh_channel_revision_on_recreate',\
                   'require_channel_delete_tombstone',\
                   'require_valid_channel_id_on_insert',\
                   'require_valid_channel_id_on_update'\
               )",
        )
        .fetch_one(&pool)
        .await?,
        6
    );
    Ok(())
}

#[tokio::test]
async fn deleting_an_action_target_fails_closed_instead_of_deleting_its_route() -> Result<()> {
    let workspace = TempDir::new()?;
    let database_file = workspace.path().join("aether.db");
    let pool = initialized_pool(&database_file).await?;

    sqlx::query(
        "INSERT INTO channels (channel_id, name, protocol, enabled, config) \
         VALUES (7, 'governed-channel', 'modbus_tcp', 0, '{}')",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO instances (instance_id, instance_name, product_name) \
         VALUES (1, 'governed-instance', 'ExampleDevice')",
    )
    .execute(&pool)
    .await?;

    for (point_table, channel_type, point_id, action_id) in [
        ("control_points", "C", 103_i64, 1_i64),
        ("adjustment_points", "A", 104_i64, 2_i64),
    ] {
        sqlx::query(&format!(
            "INSERT INTO {point_table} \
             (point_id, channel_id, signal_name, reverse, data_type) \
             VALUES (?, 7, 'target', 0, 'bool')"
        ))
        .bind(point_id)
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO action_routing \
             (instance_id, instance_name, action_id, channel_id, channel_type, channel_point_id) \
             VALUES (1, 'governed-instance', ?, 7, ?, ?)",
        )
        .bind(action_id)
        .bind(channel_type)
        .bind(point_id)
        .execute(&pool)
        .await?;

        let error = sqlx::query(&format!(
            "DELETE FROM {point_table} WHERE channel_id = 7 AND point_id = ?"
        ))
        .bind(point_id)
        .execute(&pool)
        .await
        .err()
        .context("action target deletion unexpectedly bypassed governance")?;
        assert!(
            error
                .to_string()
                .contains("governed action-routing command"),
            "unexpected error: {error}"
        );

        let error = sqlx::query(&format!(
            "UPDATE {point_table} SET point_id = point_id + 1000 \
             WHERE channel_id = 7 AND point_id = ?"
        ))
        .bind(point_id)
        .execute(&pool)
        .await
        .err()
        .context("action target identity update unexpectedly bypassed governance")?;
        assert!(
            error
                .to_string()
                .contains("governed action-routing command"),
            "unexpected error: {error}"
        );

        let route_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM action_routing \
             WHERE instance_id = 1 AND action_id = ?",
        )
        .bind(action_id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(route_count, 1);
    }

    for (statement, context) in [
        (
            "DELETE FROM channels WHERE channel_id = 7",
            "channel deletion unexpectedly mutated action routing",
        ),
        (
            "DELETE FROM instances WHERE instance_id = 1",
            "instance deletion unexpectedly cascaded into action routing",
        ),
    ] {
        let error = sqlx::query(statement)
            .execute(&pool)
            .await
            .err()
            .with_context(|| context)?;
        assert!(
            error
                .to_string()
                .contains("governed action-routing command"),
            "unexpected error: {error}"
        );
    }

    let route_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM action_routing")
        .fetch_one(&pool)
        .await?;
    assert_eq!(route_count, 2);

    Ok(())
}

#[tokio::test]
async fn measurement_targets_and_parents_fail_closed_for_direct_sql() -> Result<()> {
    let workspace = TempDir::new()?;
    let database_file = workspace.path().join("aether.db");
    let pool = initialized_pool(&database_file).await?;

    for statement in [
        "INSERT INTO channels (channel_id, name, protocol, enabled, config) \
         VALUES (8, 'measurement-channel', 'modbus_tcp', 0, '{}')",
        "INSERT INTO instances (instance_id, instance_name, product_name) \
         VALUES (2, 'measurement-instance', 'ExampleDevice')",
        "INSERT INTO telemetry_points (point_id, channel_id, signal_name) \
         VALUES (201, 8, 'temperature')",
        "INSERT INTO signal_points (point_id, channel_id, signal_name) \
         VALUES (202, 8, 'running')",
    ] {
        sqlx::query(statement).execute(&pool).await?;
    }

    for (instance_name, channel_type, point_id) in [
        ("measurement-instance", "T", 999_i64),
        ("measurement-instance", "T", 202_i64),
        ("wrong-instance-name", "S", 202_i64),
    ] {
        let error = sqlx::query(
            "INSERT INTO measurement_routing \
             (instance_id, instance_name, channel_id, channel_type, channel_point_id, measurement_id) \
             VALUES (2, ?, 8, ?, ?, 99)",
        )
        .bind(instance_name)
        .bind(channel_type)
        .bind(point_id)
        .execute(&pool)
        .await
        .err()
        .context("invalid measurement route unexpectedly bypassed target validation")?;
        assert!(
            error
                .to_string()
                .contains("matching instance and T/S physical target"),
            "unexpected error: {error}"
        );
    }

    sqlx::query(
        "INSERT INTO measurement_routing \
         (instance_id, instance_name, channel_id, channel_type, channel_point_id, measurement_id) \
         VALUES (2, 'measurement-instance', 8, 'T', 201, 1), \
                (2, 'measurement-instance', 8, 'S', 202, 2)",
    )
    .execute(&pool)
    .await?;

    let error = sqlx::query(
        "UPDATE measurement_routing SET channel_point_id = 202 \
         WHERE instance_id = 2 AND measurement_id = 1",
    )
    .execute(&pool)
    .await
    .err()
    .context("mistyped measurement target update unexpectedly succeeded")?;
    assert!(
        error
            .to_string()
            .contains("matching instance and T/S physical target"),
        "unexpected error: {error}"
    );

    for (statement, expected_context) in [
        (
            "UPDATE telemetry_points SET point_id = 301 \
             WHERE channel_id = 8 AND point_id = 201",
            "changing a measurement target identity",
        ),
        (
            "DELETE FROM signal_points WHERE channel_id = 8 AND point_id = 202",
            "deleting a measurement target",
        ),
        (
            "DELETE FROM channels WHERE channel_id = 8",
            "deleting a measurement channel",
        ),
        (
            "DELETE FROM instances WHERE instance_id = 2",
            "deleting a measurement instance",
        ),
    ] {
        let error = sqlx::query(statement)
            .execute(&pool)
            .await
            .err()
            .context("measurement routing parent mutation unexpectedly succeeded")?;
        assert!(
            error.to_string().contains(expected_context),
            "unexpected error: {error}"
        );
    }

    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM measurement_routing")
            .fetch_one(&pool)
            .await?,
        2
    );
    Ok(())
}

#[tokio::test]
async fn action_route_direct_sql_requires_the_matching_physical_kind() -> Result<()> {
    let workspace = TempDir::new()?;
    let database_file = workspace.path().join("aether.db");
    let pool = initialized_pool(&database_file).await?;

    for statement in [
        "INSERT INTO channels (channel_id, name, protocol, enabled, config) \
         VALUES (9, 'action-channel', 'modbus_tcp', 0, '{}')",
        "INSERT INTO instances (instance_id, instance_name, product_name) \
         VALUES (3, 'action-instance', 'ExampleDevice')",
        "INSERT INTO adjustment_points (point_id, channel_id, signal_name) \
         VALUES (301, 9, 'setpoint')",
    ] {
        sqlx::query(statement).execute(&pool).await?;
    }

    let error = sqlx::query(
        "INSERT INTO action_routing \
         (instance_id, instance_name, action_id, channel_id, channel_type, channel_point_id) \
         VALUES (3, 'action-instance', 1, 9, 'C', 301)",
    )
    .execute(&pool)
    .await
    .err()
    .context("mistyped action target unexpectedly bypassed target validation")?;
    assert!(
        error
            .to_string()
            .contains("matching instance and C/A physical target"),
        "unexpected error: {error}"
    );
    Ok(())
}

#[tokio::test]
async fn repeated_initialization_replaces_stale_routing_triggers() -> Result<()> {
    let workspace = TempDir::new()?;
    let database_file = workspace.path().join("aether.db");
    let pool = initialized_pool(&database_file).await?;

    sqlx::query("DROP TRIGGER validate_measurement_routing_target_on_insert")
        .execute(&pool)
        .await?;
    sqlx::query(
        "CREATE TRIGGER validate_measurement_routing_target_on_insert \
         BEFORE INSERT ON measurement_routing BEGIN SELECT 1; END",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "CREATE TRIGGER cleanup_routing_on_telemetry_delete \
         AFTER DELETE ON telemetry_points BEGIN DELETE FROM measurement_routing; END",
    )
    .execute(&pool)
    .await?;

    init_database(&database_file).await?;

    let trigger_sql: String = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master \
         WHERE type = 'trigger' AND name = 'validate_measurement_routing_target_on_insert'",
    )
    .fetch_one(&pool)
    .await?;
    assert!(trigger_sql.contains("matching instance and T/S physical target"));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE type = 'trigger' AND name = 'cleanup_routing_on_telemetry_delete'",
        )
        .fetch_one(&pool)
        .await?,
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' \
             AND name IN (\
                'validate_measurement_routing_target_on_insert',\
                'validate_measurement_routing_target_on_update',\
                'validate_action_routing_target_on_insert',\
                'validate_action_routing_target_on_update',\
                'protect_measurement_routing_on_telemetry_delete',\
                'protect_measurement_routing_on_telemetry_identity_update',\
                'protect_measurement_routing_on_signal_delete',\
                'protect_measurement_routing_on_signal_identity_update',\
                'protect_action_routing_on_control_delete',\
                'protect_action_routing_on_control_identity_update',\
                'protect_action_routing_on_adjustment_delete',\
                'protect_action_routing_on_adjustment_identity_update',\
                'protect_measurement_routing_on_channel_delete',\
                'protect_measurement_routing_on_instance_delete',\
                'protect_action_routing_on_channel_delete',\
                'protect_action_routing_on_instance_delete'\
             )",
        )
        .fetch_one(&pool)
        .await?,
        LOGICAL_ROUTING_INTEGRITY_TRIGGER_NAMES.len() as i64
    );
    Ok(())
}

#[tokio::test]
async fn initialization_rejects_preexisting_invalid_routes_without_changing_triggers() -> Result<()>
{
    let workspace = TempDir::new()?;
    let database_file = workspace.path().join("aether.db");
    let pool = initialized_pool(&database_file).await?;

    for statement in [
        "INSERT INTO channels (channel_id, name, protocol, enabled, config) \
         VALUES (10, 'legacy-channel', 'modbus_tcp', 0, '{}')",
        "INSERT INTO instances (instance_id, instance_name, product_name) \
         VALUES (4, 'legacy-instance', 'ExampleDevice')",
        "DROP TRIGGER validate_measurement_routing_target_on_insert",
        "CREATE TRIGGER cleanup_routing_on_telemetry_delete \
         AFTER DELETE ON telemetry_points BEGIN DELETE FROM measurement_routing; END",
        "INSERT INTO measurement_routing \
         (instance_id, instance_name, measurement_id, channel_id, channel_type, channel_point_id) \
         VALUES (4, 'legacy-instance', 1, 10, 'T', 404)",
    ] {
        sqlx::query(statement).execute(&pool).await?;
    }

    let error = init_database(&database_file)
        .await
        .err()
        .context("invalid legacy route unexpectedly passed initialization")?;
    assert!(
        format!("{error:#}").contains("invalid measurement route"),
        "unexpected error: {error:#}"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM measurement_routing")
            .fetch_one(&pool)
            .await?,
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE type = 'trigger' AND name = 'cleanup_routing_on_telemetry_delete'",
        )
        .fetch_one(&pool)
        .await?,
        1,
        "failed validation must not partially replace the trigger set"
    );
    Ok(())
}
