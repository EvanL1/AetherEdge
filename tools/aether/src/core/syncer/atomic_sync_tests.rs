use super::*;
use sqlx::SqlitePool;
use std::fs;
use tempfile::TempDir;

fn write_site(workspace: &TempDir) -> Result<(PathBuf, PathBuf)> {
    let config_path = workspace.path().join("config");
    let database_path = workspace.path().join("data");
    fs::create_dir_all(config_path.join("io"))?;
    fs::create_dir_all(config_path.join("automation/rules"))?;

    fs::write(config_path.join("global.yaml"), "site_name: commissioned\n")?;
    fs::write(
        config_path.join("io/io.yaml"),
        r#"
channels:
  - id: 1
    name: configured-channel
    protocol: modbus_tcp
    enabled: false
"#,
    )?;
    fs::create_dir_all(config_path.join("io/1"))?;
    fs::write(
        config_path.join("io/1/telemetry.csv"),
        "point_id,signal_name,description,unit,scale,offset,data_type,reverse\n\
             77,temperature,,,1,0,float64,false\n",
    )?;
    fs::write(
        config_path.join("automation/automation.yaml"),
        "auto_load_instances: false\n",
    )?;
    fs::write(
        config_path.join("automation/instances.yaml"),
        r#"
instances:
  - instance_id: 1
    instance_name: configured-device
    product_name: ExampleDevice
"#,
    )?;
    write_managed_rule(&config_path, "first revision")?;

    Ok((config_path, database_path))
}

fn write_managed_rule(config_path: &Path, description: &str) -> Result<()> {
    let rule = serde_json::json!({
        "id": "configured-rule",
        "name": "Configured rule",
        "description": description,
        "enabled": false,
        "priority": 7,
        "flow_json": {
            "nodes": [
                {
                    "id": "start",
                    "type": "start",
                    "position": { "x": 0, "y": 0 },
                    "data": { "config": { "wires": { "default": ["end"] } } }
                },
                {
                    "id": "end",
                    "type": "end",
                    "position": { "x": 100, "y": 0 }
                }
            ],
            "edges": []
        }
    });
    fs::write(
        config_path.join("automation/rules/configured-rule.json"),
        serde_json::to_vec_pretty(&rule)?,
    )?;
    Ok(())
}

fn write_instance_routing(config_path: &Path, rows: &str) -> Result<()> {
    let instance_directory = config_path.join("automation/instances/configured-device");
    fs::create_dir_all(&instance_directory)?;
    fs::write(
        instance_directory.join("channel_routing.csv"),
        format!("channel_id,channel_type,channel_point_id,instance_type,instance_point_id\n{rows}"),
    )?;
    Ok(())
}

async fn connect(database_file: &Path) -> Result<SqlitePool> {
    Ok(sqlx::sqlite::SqlitePoolOptions::new()
        .connect_with(common::bootstrap_database::sqlite_connect_options(
            database_file.to_str().context("database path")?,
        ))
        .await?)
}

async fn count(pool: &SqlitePool, table: &str) -> Result<i64> {
    Ok(sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
        .fetch_one(pool)
        .await?)
}

async fn seed_site(file: &Path) -> Result<SqlitePool> {
    schema::init_database(file).await?;
    let pool = connect(file).await?;
    sqlx::query(
        "INSERT INTO service_config (service_name, key, value, type) \
             VALUES ('global', 'site_name', 'original', 'string')",
    )
    .execute(&pool)
    .await?;
    Ok(pool)
}

async fn site_name(pool: &SqlitePool) -> Result<String> {
    Ok(sqlx::query_scalar(
        "SELECT value FROM service_config WHERE service_name = 'global' AND key = 'site_name'",
    )
    .fetch_one(pool)
    .await?)
}

#[tokio::test]
async fn point_csv_round_trip_keeps_late_mapping_columns() -> Result<()> {
    let workspace = TempDir::new()?;
    let (config, db) = write_site(&workspace)?;
    let channel = config.join("io/1");
    std::fs::write(
        channel.join("telemetry.csv"),
        "point_id,signal_name,scale,offset,unit,reverse,data_type,description\n\
             1,one,1,0,V,false,float32,first\n2,two,2,3,V,true,float64,second\n3,three,1,0,V,false,float32,third\n",
    )?;
    ConfigSyncer::new(&config, &db).sync_all().await?;
    let pool = connect(&db.join("aether.db")).await?;
    for (id, mapping) in [
        (1, r#"{"register_address":10}"#),
        (2, r#"{"register_address":20,"bit_position":3}"#),
    ] {
        sqlx::query("UPDATE telemetry_points SET protocol_mappings = ? WHERE point_id = ?")
            .bind(mapping)
            .bind(id)
            .execute(&pool)
            .await?;
    }
    let result = crate::core::ConfigExporter::new(pool)
        .export_service("aether-io", config.join("io"))
        .await?;
    assert_eq!(result.records_exported, 6);
    assert_eq!(
        fs::read_to_string(channel.join("mapping/telemetry_mapping.csv"))?,
        "point_id,bit_position,register_address\n1,,10\n2,3,20\n"
    );
    let restored = workspace.path().join("restored");
    ConfigSyncer::new(&config, &restored).sync_all().await?;
    let pool = connect(&restored.join("aether.db")).await?;
    let mappings: Vec<String> =
        sqlx::query_scalar("SELECT protocol_mappings FROM telemetry_points ORDER BY point_id")
            .fetch_all(&pool)
            .await?;
    let mappings: Vec<JsonValue> = mappings
        .iter()
        .map(|raw| serde_json::from_str(raw))
        .collect::<serde_json::Result<_>>()?;
    assert_eq!(
        mappings,
        [
            serde_json::json!({"register_address":10, "bit_position":0}),
            serde_json::json!({"register_address":20, "bit_position":3}),
            JsonValue::Null,
        ]
    );
    Ok(())
}

#[tokio::test]
async fn generic_sync_preserves_distribution_product_identity_verbatim() -> Result<()> {
    let workspace = TempDir::new()?;
    let (config_path, database_path) = write_site(&workspace)?;
    let instances_path = config_path.join("automation/instances.yaml");
    let instances =
        fs::read_to_string(&instances_path)?.replace("ExampleDevice", "distribution_alias");
    fs::write(instances_path, instances)?;

    ConfigSyncer::new(&config_path, &database_path)
        .sync_all()
        .await?;

    let pool = connect(&database_path.join("aether.db")).await?;
    let product_name: String =
        sqlx::query_scalar("SELECT product_name FROM instances WHERE instance_id = 1")
            .fetch_one(&pool)
            .await?;
    assert_eq!(product_name, "distribution_alias");
    Ok(())
}

#[tokio::test]
async fn measurement_routing_remains_supported_by_configuration_sync() -> Result<()> {
    let workspace = TempDir::new()?;
    let (config_path, database_path) = write_site(&workspace)?;
    write_instance_routing(&config_path, "1,T,77,M,88\n")?;

    ConfigSyncer::new(&config_path, &database_path)
        .sync_all()
        .await?;

    let pool = connect(&database_path.join("aether.db")).await?;
    let route: (i64, String, i64) = sqlx::query_as(
        "SELECT channel_id, channel_type, measurement_id FROM measurement_routing \
             WHERE instance_id = 1",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(route, (1, "T".to_owned(), 88));
    Ok(())
}

#[tokio::test]
async fn offline_sync_atomically_fences_every_online_configuration_head() -> Result<()> {
    let workspace = TempDir::new()?;
    let (config_path, database_path) = write_site(&workspace)?;
    let syncer = ConfigSyncer::new(&config_path, &database_path);
    syncer.sync_all().await?;

    let database_file = database_path.join("aether.db");
    let pool = connect(&database_file).await?;
    let before: Vec<(String, i64)> = sqlx::query_as(
        "SELECT scope, revision FROM configuration_revisions \
             WHERE scope IN ('logical_routing', 'automation_rules', 'instances') \
             ORDER BY scope",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(before.len(), 3);
    pool.close().await;

    write_managed_rule(&config_path, "imported second revision")?;
    write_instance_routing(&config_path, "1,T,77,M,88\n")?;
    syncer.sync_all().await?;

    let pool = connect(&database_file).await?;
    let after: Vec<(String, i64)> = sqlx::query_as(
        "SELECT scope, revision FROM configuration_revisions \
             WHERE scope IN ('logical_routing', 'automation_rules', 'instances') \
             ORDER BY scope",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        after,
        before
            .iter()
            .map(|(scope, revision)| (scope.clone(), revision + 1))
            .collect::<Vec<_>>()
    );

    for (scope, stale_revision) in before {
        let stale_update = sqlx::query(
            "UPDATE configuration_revisions SET revision = revision + 1 \
                 WHERE scope = ? AND revision = ?",
        )
        .bind(scope)
        .bind(stale_revision)
        .execute(&pool)
        .await?;
        assert_eq!(
            stale_update.rows_affected(),
            0,
            "a pre-import CAS token must be fenced after restart"
        );
    }
    Ok(())
}

#[tokio::test]
async fn action_routing_in_configuration_fails_closed_and_rolls_back_measurements() -> Result<()> {
    let workspace = TempDir::new()?;
    let (config_path, database_path) = write_site(&workspace)?;
    write_instance_routing(&config_path, "1,T,77,M,88\n1,C,9,A,10\n")?;

    let error = ConfigSyncer::new(&config_path, &database_path)
        .sync_all()
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("governed action-routing command"),
        "unexpected error: {error:#}"
    );

    let pool = connect(&database_path.join("aether.db")).await?;
    let measurement_count = count(&pool, "measurement_routing").await?;
    let action_count = count(&pool, "action_routing").await?;
    let instance_count = count(&pool, "instances").await?;
    assert_eq!(measurement_count, 0, "the site transaction must roll back");
    assert_eq!(action_count, 0);
    assert_eq!(instance_count, 0);
    Ok(())
}

#[tokio::test]
async fn force_sync_refuses_to_cascade_delete_existing_action_routing() -> Result<()> {
    let workspace = TempDir::new()?;
    let (config_path, database_path) = write_site(&workspace)?;
    ConfigSyncer::new(&config_path, &database_path)
        .sync_all()
        .await?;

    let database_file = database_path.join("aether.db");
    let pool = connect(&database_file).await?;
    sqlx::query(
        "INSERT INTO control_points \
             (point_id, channel_id, signal_name, reverse, data_type) \
             VALUES (9, 1, 'start', 0, 'bool')",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO action_routing \
             (instance_id, instance_name, action_id, channel_id, channel_type, channel_point_id) \
             VALUES (1, 'configured-device', 10, 1, 'C', 9)",
    )
    .execute(&pool)
    .await?;
    pool.close().await;
    fs::write(config_path.join("global.yaml"), "site_name: replacement\n")?;

    let error = ConfigSyncer::new(&config_path, &database_path)
        .with_force(true)
        .sync_all()
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("governed action-routing command"),
        "unexpected error: {error:#}"
    );

    let pool = connect(&database_file).await?;
    let action_count = count(&pool, "action_routing").await?;
    let control_count = count(&pool, "control_points").await?;
    let name = site_name(&pool).await?;
    assert_eq!(action_count, 1);
    assert_eq!(control_count, 1);
    assert_eq!(name, "commissioned");
    Ok(())
}

#[tokio::test]
async fn force_sync_removes_measurement_routes_before_replacing_physical_parents() -> Result<()> {
    let workspace = TempDir::new()?;
    let (config_path, database_path) = write_site(&workspace)?;
    write_instance_routing(&config_path, "1,T,77,M,88\n")?;
    ConfigSyncer::new(&config_path, &database_path)
        .sync_all()
        .await?;

    fs::write(
        config_path.join("io/1/telemetry.csv"),
        "point_id,signal_name,description,unit,scale,offset,data_type,reverse\n\
             78,replacement_temperature,,,1,0,float64,false\n",
    )?;
    write_instance_routing(&config_path, "1,T,78,M,88\n")?;

    ConfigSyncer::new(&config_path, &database_path)
        .with_force(true)
        .sync_all()
        .await?;

    let pool = connect(&database_path.join("aether.db")).await?;
    let route: (i64, String, i64) = sqlx::query_as(
        "SELECT channel_id, channel_type, channel_point_id \
             FROM measurement_routing WHERE instance_id = 1 AND measurement_id = 88",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(route, (1, "T".to_owned(), 78));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM telemetry_points \
                 WHERE channel_id = 1 AND point_id = 77",
        )
        .fetch_one(&pool)
        .await?,
        0
    );
    Ok(())
}

fn write_minimal_site(
    workspace: &TempDir,
    site: &str,
    auto_load: &str,
) -> Result<(PathBuf, PathBuf)> {
    let config_path = workspace.path().join("config");
    let database_path = workspace.path().join("data");
    fs::create_dir_all(config_path.join("io"))?;
    fs::create_dir_all(config_path.join("automation"))?;

    fs::write(
        config_path.join("global.yaml"),
        format!("site_name: {site}\n"),
    )?;
    fs::write(
        config_path.join("io/io.yaml"),
        r#"
channels:
  - id: 1
    name: disabled-simulator
    protocol: modbus_tcp
    enabled: false
"#,
    )?;
    fs::write(
        config_path.join("automation/automation.yaml"),
        format!("auto_load_instances: {auto_load}\n"),
    )?;
    Ok((config_path, database_path))
}

#[tokio::test]
async fn all_service_sync_rolls_back_earlier_writes_when_a_later_config_fails() -> Result<()> {
    let workspace = TempDir::new()?;
    let (config_path, database_path) = write_minimal_site(&workspace, "replacement", "[invalid")?;
    let database_file = database_path.join("aether.db");
    seed_site(&database_file).await?.close().await;

    let syncer = ConfigSyncer::new(&config_path, &database_path);
    let error = syncer.sync_all().await.unwrap_err();
    let rendered_error = format!("{error:#}");
    assert!(
        rendered_error.contains("automation.yaml"),
        "unexpected error: {rendered_error}"
    );

    let pool = connect(&database_file).await?;
    let global_value = site_name(&pool).await?;
    let channel_count = count(&pool, "channels").await?;

    assert_eq!(global_value, "original");
    assert_eq!(channel_count, 0);
    Ok(())
}

#[tokio::test]
async fn all_service_sync_commits_every_domain_together() -> Result<()> {
    let workspace = TempDir::new()?;
    let (config_path, database_path) = write_minimal_site(&workspace, "commissioned", "false")?;
    let syncer = ConfigSyncer::new(&config_path, &database_path);
    let results = syncer.sync_all().await?;
    assert_eq!(results.len(), 3);

    let database_file = database_path.join("aether.db");
    let pool = connect(&database_file).await?;
    let global_value = site_name(&pool).await?;
    let channel_count = count(&pool, "channels").await?;
    let automation_sync_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sync_metadata WHERE service = 'automation'")
            .fetch_one(&pool)
            .await?;

    assert_eq!(global_value, "commissioned");
    assert_eq!(channel_count, 1);
    assert_eq!(automation_sync_count, 1);
    Ok(())
}

#[tokio::test]
async fn empty_site_guard_rejects_commissioned_rows_before_any_sync_write() -> Result<()> {
    let workspace = TempDir::new()?;
    let config_path = workspace.path().join("config");
    let database_path = workspace.path().join("data");
    fs::create_dir_all(config_path.join("io"))?;
    fs::create_dir_all(config_path.join("automation"))?;
    fs::write(config_path.join("global.yaml"), "api:\n  host: 127.0.0.1\n")?;
    fs::write(config_path.join("io/io.yaml"), "channels: []\n")?;
    fs::write(
        config_path.join("automation/automation.yaml"),
        "auto_load_instances: false\n",
    )?;
    fs::write(
        config_path.join("automation/instances.yaml"),
        "instances: []\n",
    )?;

    let database_file = database_path.join("aether.db");
    schema::init_database(&database_file).await?;
    let pool = connect(&database_file).await?;
    sqlx::query(
        "INSERT INTO channels (channel_id, name, protocol, enabled, config) \
             VALUES (99, 'concurrent-channel', 'modbus_tcp', 1, '{}')",
    )
    .execute(&pool)
    .await?;
    pool.close().await;

    let error = ConfigSyncer::new(&config_path, &database_path)
        .requiring_empty_site()
        .sync_all()
        .await
        .unwrap_err();
    assert!(error.to_string().contains("channels contains 1 row"));

    let pool = connect(&database_file).await?;
    let channel_count = count(&pool, "channels").await?;
    let sync_count = count(&pool, "sync_metadata").await?;
    assert_eq!(channel_count, 1);
    assert_eq!(
        sync_count, 0,
        "guard failure must roll back all sync writes"
    );
    Ok(())
}

#[tokio::test]
async fn force_sync_clears_rules_when_the_rules_directory_is_absent() -> Result<()> {
    let workspace = TempDir::new()?;
    let (config_path, database_path) = write_site(&workspace)?;
    ConfigSyncer::new(&config_path, &database_path)
        .sync_all()
        .await?;

    fs::remove_dir_all(config_path.join("automation/rules"))?;
    ConfigSyncer::new(&config_path, &database_path)
        .with_force(true)
        .sync_all()
        .await?;

    let pool = connect(&database_path.join("aether.db")).await?;
    let rule_count = count(&pool, "rules").await?;
    assert_eq!(rule_count, 0, "force sync must mirror an empty rule set");
    Ok(())
}

#[tokio::test]
async fn repeated_non_force_sync_preserves_api_owned_dependents_and_rule_identity() -> Result<()> {
    let workspace = TempDir::new()?;
    let (config_path, database_path) = write_site(&workspace)?;
    let syncer = ConfigSyncer::new(&config_path, &database_path);
    syncer.sync_all().await?;

    let database_file = database_path.join("aether.db");
    let pool = connect(&database_file).await?;
    sqlx::query(
        "INSERT INTO channel_templates \
             (name, protocol, points_snapshot, mappings_snapshot, source_channel_id) \
             VALUES ('api-template', 'modbus_tcp', '[]', '[]', 1)",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
            "INSERT INTO measurement_routing \
             (instance_id, instance_name, channel_id, channel_type, channel_point_id, measurement_id) \
             VALUES (1, 'configured-device', 1, 'T', 77, 88)",
        )
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO instance_properties (instance_id, property_id, value_json) \
             VALUES (1, 99, '\"api-owned\"')",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO channels (channel_id, name, protocol, enabled, config) \
             VALUES (99, 'api-channel', 'modbus_tcp', 0, '{}')",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO instances (instance_id, instance_name, product_name) \
             VALUES (99, 'api-device', 'ExampleDevice')",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO service_config (service_name, key, value, type) \
             VALUES ('aether-io', 'api.only', 'preserve', 'string')",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO rules (name, nodes_json, flow_json, enabled) \
             VALUES ('API-owned rule', '{}', '{}', 0)",
    )
    .execute(&pool)
    .await?;
    let configured_rule_id: i64 =
        sqlx::query_scalar("SELECT id FROM rules WHERE name = 'Configured rule'")
            .fetch_one(&pool)
            .await?;
    sqlx::query(
        "INSERT INTO rule_history (rule_id, triggered_at, execution_result) \
             VALUES (?, '2026-07-11T00:00:00Z', 'preserve')",
    )
    .bind(configured_rule_id)
    .execute(&pool)
    .await?;
    pool.close().await;

    write_managed_rule(&config_path, "second revision")?;
    syncer.sync_all().await?;

    let pool = connect(&database_file).await?;
    let channel_count = count(&pool, "channels").await?;
    let instance_count = count(&pool, "instances").await?;
    let template_source: Option<i64> = sqlx::query_scalar(
        "SELECT source_channel_id FROM channel_templates WHERE name = 'api-template'",
    )
    .fetch_one(&pool)
    .await?;
    let routing_target: Option<i64> = sqlx::query_scalar(
        "SELECT channel_id FROM measurement_routing \
             WHERE instance_id = 1 AND measurement_id = 88",
    )
    .fetch_one(&pool)
    .await?;
    let property_value: String = sqlx::query_scalar(
        "SELECT value_json FROM instance_properties \
             WHERE instance_id = 1 AND property_id = 99",
    )
    .fetch_one(&pool)
    .await?;
    let api_config_value: String = sqlx::query_scalar(
        "SELECT value FROM service_config \
             WHERE service_name = 'aether-io' AND key = 'api.only'",
    )
    .fetch_one(&pool)
    .await?;
    let rule_count = count(&pool, "rules").await?;
    let (rule_id_after_sync, rule_description): (i64, String) =
        sqlx::query_as("SELECT id, description FROM rules WHERE name = 'Configured rule'")
            .fetch_one(&pool)
            .await?;
    let history_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM rule_history WHERE rule_id = ?")
            .bind(configured_rule_id)
            .fetch_one(&pool)
            .await?;

    assert_eq!(channel_count, 2, "API-created channel must be preserved");
    assert_eq!(instance_count, 2, "API-created instance must be preserved");
    assert_eq!(template_source, Some(1));
    assert_eq!(routing_target, Some(1));
    assert_eq!(property_value, "\"api-owned\"");
    assert_eq!(api_config_value, "preserve");
    assert_eq!(rule_count, 2, "repeated sync must not duplicate rules");
    assert_eq!(rule_id_after_sync, configured_rule_id);
    assert_eq!(rule_description, "second revision");
    assert_eq!(history_count, 1, "rule history must not be cascaded away");
    Ok(())
}

#[tokio::test]
async fn unreadable_instance_properties_roll_back_the_site_transaction() -> Result<()> {
    let workspace = TempDir::new()?;
    let (config_path, database_path) = write_site(&workspace)?;
    let properties_directory = config_path.join("automation/instances/configured-device");
    fs::create_dir_all(&properties_directory)?;
    fs::write(properties_directory.join("properties.csv"), [0xff])?;

    let database_file = database_path.join("aether.db");
    seed_site(&database_file).await?.close().await;

    let error = ConfigSyncer::new(&config_path, &database_path)
        .sync_all()
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("properties.csv"));

    let pool = connect(&database_file).await?;
    let name = site_name(&pool).await?;
    let instance_count = count(&pool, "instances").await?;
    assert_eq!(name, "original");
    assert_eq!(instance_count, 0);
    Ok(())
}

#[tokio::test]
async fn rejected_instance_property_insert_rolls_back_the_site_transaction() -> Result<()> {
    let workspace = TempDir::new()?;
    let (config_path, database_path) = write_site(&workspace)?;
    let properties_directory = config_path.join("automation/instances/configured-device");
    fs::create_dir_all(&properties_directory)?;
    fs::write(
        properties_directory.join("properties.csv"),
        "point_index,value\n1,configured\n",
    )?;

    let database_file = database_path.join("aether.db");
    let pool = seed_site(&database_file).await?;
    sqlx::query(
        "CREATE TRIGGER reject_instance_property_insert \
             BEFORE INSERT ON instance_properties \
             BEGIN SELECT RAISE(ABORT, 'property write rejected'); END",
    )
    .execute(&pool)
    .await?;
    pool.close().await;

    let error = ConfigSyncer::new(&config_path, &database_path)
        .sync_all()
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("property write rejected"));

    let pool = connect(&database_file).await?;
    let name = site_name(&pool).await?;
    let instance_count = count(&pool, "instances").await?;
    assert_eq!(name, "original");
    assert_eq!(instance_count, 0);
    Ok(())
}

#[tokio::test]
async fn structurally_invalid_rule_rolls_back_the_site_transaction() -> Result<()> {
    let workspace = TempDir::new()?;
    let (config_path, database_path) = write_site(&workspace)?;
    fs::write(
        config_path.join("automation/rules/configured-rule.json"),
        r#"{
                "name": "structurally-invalid",
                "enabled": true,
                "flow_json": {}
            }"#,
    )?;

    let database_file = database_path.join("aether.db");
    seed_site(&database_file).await?.close().await;

    let error = ConfigSyncer::new(&config_path, &database_path)
        .sync_all()
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("structurally-invalid"));

    let pool = connect(&database_file).await?;
    let name = site_name(&pool).await?;
    assert_eq!(name, "original");
    Ok(())
}

#[tokio::test]
async fn rule_without_enabled_field_is_imported_disabled() -> Result<()> {
    let workspace = TempDir::new()?;
    let (config_path, database_path) = write_site(&workspace)?;
    let rule_path = config_path.join("automation/rules/configured-rule.json");
    let mut rule: JsonValue = serde_json::from_slice(&fs::read(&rule_path)?)?;
    rule.as_object_mut()
        .context("rule object")?
        .remove("enabled");
    fs::write(&rule_path, serde_json::to_vec_pretty(&rule)?)?;

    ConfigSyncer::new(&config_path, &database_path)
        .sync_all()
        .await?;

    let pool = connect(&database_path.join("aether.db")).await?;
    let enabled: bool =
        sqlx::query_scalar("SELECT enabled FROM rules WHERE name = 'Configured rule'")
            .fetch_one(&pool)
            .await?;
    assert!(!enabled);
    Ok(())
}

#[tokio::test]
async fn rule_without_a_non_empty_name_rolls_back_with_file_context() -> Result<()> {
    let workspace = TempDir::new()?;
    let (config_path, database_path) = write_site(&workspace)?;
    let rule_path = config_path.join("automation/rules/configured-rule.json");
    let mut rule: JsonValue = serde_json::from_slice(&fs::read(&rule_path)?)?;
    rule.as_object_mut()
        .context("rule object")?
        .insert("name".to_owned(), JsonValue::String("   ".to_owned()));
    fs::write(&rule_path, serde_json::to_vec_pretty(&rule)?)?;

    let database_file = database_path.join("aether.db");
    seed_site(&database_file).await?.close().await;

    let error = ConfigSyncer::new(&config_path, &database_path)
        .sync_all()
        .await
        .unwrap_err();
    let error = format!("{error:#}");
    assert!(error.contains("configured-rule.json"));
    assert!(error.contains("non-empty name"));

    let pool = connect(&database_file).await?;
    let name = site_name(&pool).await?;
    assert_eq!(name, "original");
    Ok(())
}
