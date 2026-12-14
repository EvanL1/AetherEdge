use super::*;

#[derive(Debug, sqlx::FromRow)]
struct LegacyJsonPointMappingRow {
    id: i64,
    channel_id: i64,
    point_id: i64,
    point_type: String,
    json_path: String,
    data_type: Option<String>,
    scale: Option<f64>,
    offset: Option<f64>,
    description: Option<String>,
}

/// v12: Merge the legacy MQTT/HTTP mapping table into point-owned inline JSON.
///
/// The migration takes an immediate write transaction, validates every legacy
/// row and any pre-existing inline value, then drops the old table only after
/// the complete generation is represented in the four point tables.
pub(super) async fn migrate_v12(conn: &mut SqliteConnection) -> Result<()> {
    if !sqlite_table_exists(conn, "json_point_mappings").await? {
        info!("Migration v12: no legacy JSON mapping table present");
        return Ok(());
    }

    let mut transaction = begin_immediate_transaction(conn, 12).await?;
    let result = migrate_v12_in_transaction(&mut transaction).await;
    finish_immediate_transaction(transaction, 12, result).await?;
    info!("Migration v12: inline JSON mapping authority installed");
    Ok(())
}

async fn migrate_v12_in_transaction(conn: &mut SqliteConnection) -> Result<()> {
    let rows = sqlx::query_as::<_, LegacyJsonPointMappingRow>(
        "SELECT id, channel_id, point_id, point_type, json_path, data_type, \
                scale, offset, description \
         FROM json_point_mappings ORDER BY id",
    )
    .fetch_all(&mut *conn)
    .await?;

    for row in rows {
        migrate_legacy_json_mapping(conn, &row).await?;
    }

    sqlx::query("DROP TABLE json_point_mappings")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn migrate_legacy_json_mapping(
    conn: &mut SqliteConnection,
    row: &LegacyJsonPointMappingRow,
) -> Result<()> {
    ensure!(
        u32::try_from(row.channel_id).is_ok(),
        "legacy JSON mapping row {} has channel_id outside u32",
        row.id
    );
    ensure!(
        u32::try_from(row.point_id).is_ok(),
        "legacy JSON mapping row {} has point_id outside u32",
        row.id
    );
    let protocol: String = sqlx::query_scalar("SELECT protocol FROM channels WHERE channel_id = ?")
        .bind(row.channel_id)
        .fetch_optional(&mut *conn)
        .await?
        .with_context(|| {
            format!(
                "legacy JSON mapping row {} references missing channel {}",
                row.id, row.channel_id
            )
        })?;
    ensure!(
        matches!(
            protocol.trim().to_ascii_lowercase().as_str(),
            "mqtt" | "http"
        ),
        "legacy JSON mapping row {} targets non-JSON protocol `{protocol}`",
        row.id
    );

    let point_table = match row.point_type.trim().to_ascii_uppercase().as_str() {
        "T" => "telemetry_points",
        "S" => "signal_points",
        "C" => "control_points",
        "A" => "adjustment_points",
        other => bail!(
            "legacy JSON mapping row {} has invalid point_type `{other}`",
            row.id
        ),
    };
    let existing_row: Option<Option<String>> = sqlx::query_scalar::<_, Option<String>>(&format!(
        "SELECT protocol_mappings FROM {point_table} WHERE channel_id = ? AND point_id = ?"
    ))
    .bind(row.channel_id)
    .bind(row.point_id)
    .fetch_optional(&mut *conn)
    .await?;
    let existing = existing_row.with_context(|| {
        format!(
            "legacy JSON mapping row {} references missing {} point {}:{}",
            row.id, row.point_type, row.channel_id, row.point_id
        )
    })?;

    let canonical = canonical_legacy_json_mapping(row)?;
    if let Some(existing) = existing.as_deref()
        && !existing.trim().is_empty()
    {
        let existing_value: serde_json::Value =
            serde_json::from_str(existing).with_context(|| {
                format!(
                    "legacy JSON mapping row {} conflicts with invalid inline JSON",
                    row.id
                )
            })?;
        if !existing_value.is_null()
            && !existing_value
                .as_object()
                .is_some_and(serde_json::Map::is_empty)
        {
            let normalized_existing = canonical_inline_json_mapping(&existing_value)
                .with_context(|| format!("validate inline JSON for legacy row {}", row.id))?;
            ensure!(
                normalized_existing == canonical,
                "legacy JSON mapping row {} conflicts with non-equivalent inline protocol_mappings",
                row.id
            );
        }
    }

    let serialized = serde_json::to_string(&canonical)?;
    let updated = sqlx::query(&format!(
        "UPDATE {point_table} SET protocol_mappings = ? WHERE channel_id = ? AND point_id = ?"
    ))
    .bind(serialized)
    .bind(row.channel_id)
    .bind(row.point_id)
    .execute(&mut *conn)
    .await?;
    ensure!(
        updated.rows_affected() == 1,
        "legacy JSON mapping row {} was not durably represented inline",
        row.id
    );
    Ok(())
}

fn canonical_legacy_json_mapping(row: &LegacyJsonPointMappingRow) -> Result<serde_json::Value> {
    let data_type = canonical_json_mapping_data_type(row.data_type.as_deref())
        .with_context(|| format!("legacy JSON mapping row {} has invalid data_type", row.id))?;
    let scale = finite_legacy_mapping_number(row.scale.unwrap_or(1.0), row.id, "scale")?;
    let offset = finite_legacy_mapping_number(row.offset.unwrap_or(0.0), row.id, "offset")?;
    ensure!(
        !row.json_path.trim().is_empty(),
        "legacy JSON mapping row {} has blank json_path",
        row.id
    );
    serde_json_path::JsonPath::parse(&row.json_path).with_context(|| {
        format!(
            "legacy JSON mapping row {} has invalid JSONPath `{}`",
            row.id, row.json_path
        )
    })?;

    let mut mapping = serde_json::Map::new();
    mapping.insert("json_path".to_string(), row.json_path.clone().into());
    mapping.insert("data_type".to_string(), data_type.into());
    mapping.insert("scale".to_string(), scale.into());
    mapping.insert("offset".to_string(), offset.into());
    if let Some(description) = &row.description {
        mapping.insert("description".to_string(), description.clone().into());
    }
    Ok(mapping.into())
}

fn canonical_inline_json_mapping(value: &serde_json::Value) -> Result<serde_json::Value> {
    let values = value
        .as_object()
        .context("inline JSON mapping must be an object")?;
    for field in values.keys() {
        ensure!(
            matches!(
                field.as_str(),
                "json_path" | "data_type" | "scale" | "offset" | "description"
            ),
            "unsupported inline JSON mapping field `{field}`"
        );
    }
    let json_path = values
        .get("json_path")
        .and_then(serde_json::Value::as_str)
        .filter(|path| !path.trim().is_empty())
        .context("inline json_path must be a nonblank string")?;
    serde_json_path::JsonPath::parse(json_path)
        .with_context(|| format!("invalid inline JSONPath `{json_path}`"))?;
    let data_type = match values.get("data_type") {
        None => canonical_json_mapping_data_type(None)?,
        Some(value) => canonical_json_mapping_data_type(Some(
            value
                .as_str()
                .context("inline data_type must be a string")?,
        ))?,
    };
    let scale = inline_finite_mapping_number(values, "scale", 1.0)?;
    let offset = inline_finite_mapping_number(values, "offset", 0.0)?;
    let description = values
        .get("description")
        .map(|value| {
            value
                .as_str()
                .context("inline description must be a string")
        })
        .transpose()?;

    let mut canonical = serde_json::Map::new();
    canonical.insert("json_path".to_string(), json_path.into());
    canonical.insert("data_type".to_string(), data_type.into());
    canonical.insert("scale".to_string(), scale.into());
    canonical.insert("offset".to_string(), offset.into());
    if let Some(description) = description {
        canonical.insert("description".to_string(), description.into());
    }
    Ok(canonical.into())
}

fn canonical_json_mapping_data_type(value: Option<&str>) -> Result<&'static str> {
    match value.unwrap_or("float") {
        "float" => Ok("float"),
        "int" | "integer" => Ok("int"),
        "bool" | "boolean" => Ok("bool"),
        "string" | "str" => Ok("string"),
        other => bail!("unsupported JSON mapping data_type `{other}`"),
    }
}

fn finite_legacy_mapping_number(value: f64, row_id: i64, field: &str) -> Result<f64> {
    ensure!(
        value.is_finite(),
        "legacy JSON mapping row {row_id} has non-finite {field}"
    );
    Ok(value)
}

fn inline_finite_mapping_number(
    values: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    default: f64,
) -> Result<f64> {
    let Some(value) = values.get(field) else {
        return Ok(default);
    };
    let value = value
        .as_f64()
        .with_context(|| format!("inline {field} must be a number"))?;
    ensure!(value.is_finite(), "inline {field} must be finite");
    Ok(value)
}
