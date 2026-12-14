//! Point CRUD Integration Tests
//!
//! This test suite verifies the complete CRUD lifecycle for all four point types:
//! - Telemetry (T)
//! - Signal (S)
//! - Control (C)
//! - Adjustment (A)
//!
//! Test flow for each point type:
//! 1. CREATE: POST to create point
//! 2. READ: GET to verify point was created with correct data
//! 3. UPDATE: PUT to modify point
//! 4. READ: GET to verify update was applied
//! 5. DELETE: DELETE to remove point
//! 6. VERIFY: GET should return 404 after deletion

#![allow(clippy::disallowed_methods)] // Integration test - unwrap is acceptable

mod support;

use anyhow::Result;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::json;
use support::admin_access_token;
use tower::ServiceExt;

/// Create test SQLite database with required schema
async fn create_test_database() -> Result<sqlx::SqlitePool> {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await?;
    common::schema::init_io_schema(&pool).await?;
    sqlx::query(
        "INSERT INTO channels (channel_id, name, protocol, enabled, config) \
         VALUES (1001, 'Test Channel', 'modbus_tcp', 0, '{}')",
    )
    .execute(&pool)
    .await?;

    sqlx::query(
        r#"CREATE TABLE IF NOT EXISTS measurement_routing (
            routing_id INTEGER PRIMARY KEY AUTOINCREMENT,
            channel_id INTEGER,
            channel_type TEXT,
            channel_point_id INTEGER
        )"#,
    )
    .execute(&pool)
    .await?;

    sqlx::query(
        r#"CREATE TABLE IF NOT EXISTS action_routing (
            routing_id INTEGER PRIMARY KEY AUTOINCREMENT,
            channel_id INTEGER,
            channel_type TEXT,
            channel_point_id INTEGER
        )"#,
    )
    .execute(&pool)
    .await?;

    Ok(pool)
}

/// Helper function to create a test app router
async fn create_test_app() -> Result<axum::Router> {
    support::create_test_app_with_pool(create_test_database().await?).await
}

/// Helper function to make HTTP requests and extract response
async fn make_request(
    app: &mut axum::Router,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> Result<(StatusCode, serde_json::Value)> {
    let mut req_builder = Request::builder().method(method).uri(uri);

    if matches!(method, "POST" | "PUT" | "DELETE") && uri.contains("/points/") {
        let channel_id = uri
            .split('/')
            .nth(3)
            .ok_or_else(|| anyhow::anyhow!("missing channel ID in mutation URI"))?;
        let revision_request = Request::builder()
            .method("GET")
            .uri(format!("/api/channels/{channel_id}"))
            .body(Body::empty())?;
        let revision_response = app.clone().oneshot(revision_request).await?;
        let revision_body = revision_response.into_body().collect().await?.to_bytes();
        let revision_json: serde_json::Value = serde_json::from_slice(&revision_body)?;
        let revision = revision_json["data"]["revision"].as_u64().unwrap_or(1);
        req_builder = req_builder
            .header("authorization", format!("Bearer {}", admin_access_token()))
            .header("x-aether-confirmed", "true")
            .header("x-aether-expected-revision", revision.to_string());
    }

    support::send(app, req_builder, body).await
}

// ============================================================================
// Telemetry Point CRUD Tests
// ============================================================================

#[tokio::test]
async fn batch_reports_one_committed_revision_and_rejects_unknown_update_fields() -> Result<()> {
    let mut app = create_test_app().await?;
    let uri = "/api/channels/1001/points/batch";
    let batch = json!({
        "create": [{"point_type": "T", "point_id": 17, "data": {"signal_name": "test"}}],
        "update": [{"point_type": "T", "point_id": 17, "data": {"scale": 2.0}}]
    });
    let (status, body) = make_request(&mut app, "POST", uri, Some(batch)).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let receipt = &body["data"];
    assert_eq!(receipt["resulting_revision"], 2);
    assert_eq!(receipt["total_operations"], 2);
    assert_eq!(receipt["succeeded"], 2);
    assert_eq!(receipt["failed"], 0);
    assert_eq!(receipt["errors"], json!([]));
    assert_eq!(receipt["operation_stats"]["create"]["succeeded"], 1);
    assert_eq!(receipt["operation_stats"]["update"]["succeeded"], 1);
    assert_eq!(receipt["operation_stats"]["delete"]["total"], 0);
    let invalid = json!({
        "update": [{"point_type": "T", "point_id": 17, "data": {"scale": 4.0, "typo": true}}]
    });
    let (status, error) = make_request(&mut app, "POST", uri, Some(invalid)).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    let (_, channel) = make_request(&mut app, "GET", "/api/channels/1001", None).await?;
    assert_eq!(channel["data"]["revision"], 2);
    Ok(())
}

#[tokio::test]
async fn test_telemetry_point_crud_lifecycle() -> Result<()> {
    let mut app = create_test_app().await?;

    let channel_id = 1001;
    let point_id = 100;

    // Step 1: CREATE - Create a telemetry point
    let create_payload = json!({
        "channel_id": channel_id,
        "point_id": point_id,
        "signal_name": "Temperature_Sensor_1",
        "scale": 0.1,
        "offset": -40.0,
        "unit": "°C",
        "reverse": false,
        "data_type": "int16",
        "description": "Outdoor temperature sensor"
    });

    let (status, create_body) = make_request(
        &mut app,
        "POST",
        &format!("/api/channels/{}/T/points/{}", channel_id, point_id),
        Some(create_payload),
    )
    .await?;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(create_body["success"], true);
    assert_eq!(create_body["data"]["channel_id"], channel_id);
    assert_eq!(create_body["data"]["point_id"], point_id);
    assert_eq!(create_body["data"]["point_type"], "T");

    // Step 2: READ - Verify point was created
    let (status, read_body_1) = make_request(
        &mut app,
        "GET",
        &format!("/api/channels/{}/T/points/{}", channel_id, point_id),
        None,
    )
    .await?;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(read_body_1["success"], true);
    assert_eq!(read_body_1["data"]["point_id"], point_id);
    assert_eq!(read_body_1["data"]["signal_name"], "Temperature_Sensor_1");
    assert_eq!(read_body_1["data"]["scale"], 0.1);
    assert_eq!(read_body_1["data"]["offset"], -40.0);
    assert_eq!(read_body_1["data"]["unit"], "°C");
    assert_eq!(read_body_1["data"]["data_type"], "int16");

    // Step 3: UPDATE - Modify the point
    let update_payload = json!({
        "signal_name": "Temperature_Sensor_1_Updated",
        "scale": 0.2,
        "description": "Updated outdoor temperature sensor"
    });

    let (status, update_body) = make_request(
        &mut app,
        "PUT",
        &format!("/api/channels/{}/T/points/{}", channel_id, point_id),
        Some(update_payload),
    )
    .await?;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(update_body["success"], true);

    // Step 4: READ - Verify update was applied
    let (status, read_body_2) = make_request(
        &mut app,
        "GET",
        &format!("/api/channels/{}/T/points/{}", channel_id, point_id),
        None,
    )
    .await?;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(read_body_2["success"], true);
    assert_eq!(
        read_body_2["data"]["signal_name"],
        "Temperature_Sensor_1_Updated"
    );
    assert_eq!(read_body_2["data"]["scale"], 0.2);
    assert_eq!(read_body_2["data"]["offset"], -40.0); // Should remain unchanged
    assert_eq!(
        read_body_2["data"]["description"],
        "Updated outdoor temperature sensor"
    );

    // Step 5: DELETE - Remove the point
    let (status, delete_body) = make_request(
        &mut app,
        "DELETE",
        &format!("/api/channels/{}/T/points/{}", channel_id, point_id),
        None,
    )
    .await?;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(delete_body["success"], true);
    assert_eq!(delete_body["data"]["channel_id"], channel_id);
    assert_eq!(delete_body["data"]["point_id"], point_id);

    // Step 6: VERIFY - GET should return 404 after deletion
    let (status, _) = make_request(
        &mut app,
        "GET",
        &format!("/api/channels/{}/T/points/{}", channel_id, point_id),
        None,
    )
    .await?;

    assert_eq!(status, StatusCode::NOT_FOUND);

    Ok(())
}

// ============================================================================
// Signal Point CRUD Tests
// ============================================================================

#[tokio::test]
async fn test_signal_point_crud_lifecycle() -> Result<()> {
    let mut app = create_test_app().await?;

    let channel_id = 1001;
    let point_id = 200;

    // Step 1: CREATE
    let create_payload = json!({
        "channel_id": channel_id,
        "point_id": point_id,
        "signal_name": "Door_Status_1",
        "scale": 1.0,
        "offset": 0.0,
        "unit": "",
        "reverse": false,
        "data_type": "bool",
        "description": "Front door open/close status"
    });

    let (status, _) = make_request(
        &mut app,
        "POST",
        &format!("/api/channels/{}/S/points/{}", channel_id, point_id),
        Some(create_payload),
    )
    .await?;

    assert_eq!(status, StatusCode::OK);

    // Step 2: READ
    let (status, read_body_1) = make_request(
        &mut app,
        "GET",
        &format!("/api/channels/{}/S/points/{}", channel_id, point_id),
        None,
    )
    .await?;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(read_body_1["data"]["signal_name"], "Door_Status_1");
    assert_eq!(read_body_1["data"]["data_type"], "bool");

    // Step 3: UPDATE
    let update_payload = json!({
        "signal_name": "Door_Status_1_Updated",
        "reverse": true,
        "description": "Front door status (inverted logic)"
    });

    let (status, _) = make_request(
        &mut app,
        "PUT",
        &format!("/api/channels/{}/S/points/{}", channel_id, point_id),
        Some(update_payload),
    )
    .await?;

    assert_eq!(status, StatusCode::OK);

    // Step 4: READ - Verify update
    let (status, read_body_2) = make_request(
        &mut app,
        "GET",
        &format!("/api/channels/{}/S/points/{}", channel_id, point_id),
        None,
    )
    .await?;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(read_body_2["data"]["signal_name"], "Door_Status_1_Updated");
    assert_eq!(read_body_2["data"]["reverse"], true);

    // Step 5: DELETE
    let (status, _) = make_request(
        &mut app,
        "DELETE",
        &format!("/api/channels/{}/S/points/{}", channel_id, point_id),
        None,
    )
    .await?;

    assert_eq!(status, StatusCode::OK);

    // Step 6: VERIFY deletion
    let (status, _) = make_request(
        &mut app,
        "GET",
        &format!("/api/channels/{}/S/points/{}", channel_id, point_id),
        None,
    )
    .await?;

    assert_eq!(status, StatusCode::NOT_FOUND);

    Ok(())
}

// ============================================================================
// Control Point CRUD Tests
// ============================================================================

#[tokio::test]
async fn test_control_point_crud_lifecycle() -> Result<()> {
    let mut app = create_test_app().await?;

    let channel_id = 1001;
    let point_id = 300;

    // Step 1: CREATE
    let create_payload = json!({
        "channel_id": channel_id,
        "point_id": point_id,
        "signal_name": "Pump_Control_1",
        "scale": 1.0,
        "offset": 0.0,
        "unit": "",
        "reverse": false,
        "data_type": "bool",
        "description": "Water pump on/off control"
    });

    let (status, _) = make_request(
        &mut app,
        "POST",
        &format!("/api/channels/{}/C/points/{}", channel_id, point_id),
        Some(create_payload),
    )
    .await?;

    assert_eq!(status, StatusCode::OK);

    // Step 2: READ
    let (status, read_body_1) = make_request(
        &mut app,
        "GET",
        &format!("/api/channels/{}/C/points/{}", channel_id, point_id),
        None,
    )
    .await?;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(read_body_1["data"]["signal_name"], "Pump_Control_1");

    // Step 3: UPDATE
    let update_payload = json!({
        "signal_name": "Pump_Control_1_Updated",
        "reverse": true
    });

    let (status, _) = make_request(
        &mut app,
        "PUT",
        &format!("/api/channels/{}/C/points/{}", channel_id, point_id),
        Some(update_payload),
    )
    .await?;

    assert_eq!(status, StatusCode::OK);

    // Step 4: READ - Verify update
    let (status, read_body_2) = make_request(
        &mut app,
        "GET",
        &format!("/api/channels/{}/C/points/{}", channel_id, point_id),
        None,
    )
    .await?;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(read_body_2["data"]["signal_name"], "Pump_Control_1_Updated");
    assert_eq!(read_body_2["data"]["reverse"], true);

    // Step 5: DELETE
    let (status, _) = make_request(
        &mut app,
        "DELETE",
        &format!("/api/channels/{}/C/points/{}", channel_id, point_id),
        None,
    )
    .await?;

    assert_eq!(status, StatusCode::OK);

    // Step 6: VERIFY deletion
    let (status, _) = make_request(
        &mut app,
        "GET",
        &format!("/api/channels/{}/C/points/{}", channel_id, point_id),
        None,
    )
    .await?;

    assert_eq!(status, StatusCode::NOT_FOUND);

    Ok(())
}

// ============================================================================
// Adjustment Point CRUD Tests
// ============================================================================

#[tokio::test]
async fn test_adjustment_point_crud_lifecycle() -> Result<()> {
    let mut app = create_test_app().await?;

    let channel_id = 1001;
    let point_id = 400;

    // Step 1: CREATE
    let create_payload = json!({
        "channel_id": channel_id,
        "point_id": point_id,
        "signal_name": "Setpoint_Temperature",
        "scale": 0.1,
        "offset": 0.0,
        "unit": "°C",
        "reverse": false,
        "data_type": "int16",
        "description": "Target temperature setpoint"
    });

    let (status, _) = make_request(
        &mut app,
        "POST",
        &format!("/api/channels/{}/A/points/{}", channel_id, point_id),
        Some(create_payload),
    )
    .await?;

    assert_eq!(status, StatusCode::OK);

    // Step 2: READ
    let (status, read_body_1) = make_request(
        &mut app,
        "GET",
        &format!("/api/channels/{}/A/points/{}", channel_id, point_id),
        None,
    )
    .await?;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(read_body_1["data"]["signal_name"], "Setpoint_Temperature");
    assert_eq!(read_body_1["data"]["scale"], 0.1);

    // Step 3: UPDATE
    let update_payload = json!({
        "signal_name": "Setpoint_Temperature_Updated",
        "scale": 0.01,
        "unit": "K"
    });

    let (status, _) = make_request(
        &mut app,
        "PUT",
        &format!("/api/channels/{}/A/points/{}", channel_id, point_id),
        Some(update_payload),
    )
    .await?;

    assert_eq!(status, StatusCode::OK);

    // Step 4: READ - Verify update
    let (status, read_body_2) = make_request(
        &mut app,
        "GET",
        &format!("/api/channels/{}/A/points/{}", channel_id, point_id),
        None,
    )
    .await?;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        read_body_2["data"]["signal_name"],
        "Setpoint_Temperature_Updated"
    );
    assert_eq!(read_body_2["data"]["scale"], 0.01);
    assert_eq!(read_body_2["data"]["unit"], "K");

    // Step 5: DELETE
    let (status, _) = make_request(
        &mut app,
        "DELETE",
        &format!("/api/channels/{}/A/points/{}", channel_id, point_id),
        None,
    )
    .await?;

    assert_eq!(status, StatusCode::OK);

    // Step 6: VERIFY deletion
    let (status, _) = make_request(
        &mut app,
        "GET",
        &format!("/api/channels/{}/A/points/{}", channel_id, point_id),
        None,
    )
    .await?;

    assert_eq!(status, StatusCode::NOT_FOUND);

    Ok(())
}

// ============================================================================
// Boundary Condition Tests
// ============================================================================

#[tokio::test]
async fn test_duplicate_point_creation() -> Result<()> {
    let mut app = create_test_app().await?;

    let channel_id = 1001;
    let point_id = 500;

    let create_payload = json!({
        "channel_id": channel_id,
        "point_id": point_id,
        "signal_name": "Test_Point",
        "data_type": "float32"
    });

    // First creation should succeed
    let (status, _) = make_request(
        &mut app,
        "POST",
        &format!("/api/channels/{}/T/points/{}", channel_id, point_id),
        Some(create_payload.clone()),
    )
    .await?;

    assert_eq!(status, StatusCode::OK);

    // Second creation with same ID should fail with 409 Conflict
    let (status, _) = make_request(
        &mut app,
        "POST",
        &format!("/api/channels/{}/T/points/{}", channel_id, point_id),
        Some(create_payload),
    )
    .await?;

    assert_eq!(status, StatusCode::CONFLICT);

    Ok(())
}

#[tokio::test]
async fn test_update_nonexistent_point() -> Result<()> {
    let mut app = create_test_app().await?;

    let channel_id = 1001;
    let point_id = 999; // Non-existent point

    let update_payload = json!({
        "signal_name": "Should_Fail"
    });

    let (status, _) = make_request(
        &mut app,
        "PUT",
        &format!("/api/channels/{}/T/points/{}", channel_id, point_id),
        Some(update_payload),
    )
    .await?;

    assert_eq!(status, StatusCode::NOT_FOUND);

    Ok(())
}

#[tokio::test]
async fn test_delete_nonexistent_point() -> Result<()> {
    let mut app = create_test_app().await?;

    let channel_id = 1001;
    let point_id = 999; // Non-existent point

    let (status, _) = make_request(
        &mut app,
        "DELETE",
        &format!("/api/channels/{}/T/points/{}", channel_id, point_id),
        None,
    )
    .await?;

    assert_eq!(status, StatusCode::NOT_FOUND);

    Ok(())
}

#[tokio::test]
async fn test_create_point_with_nonexistent_channel() -> Result<()> {
    let mut app = create_test_app().await?;

    let channel_id = 9999; // Non-existent channel
    let point_id = 1;

    let create_payload = json!({
        "channel_id": channel_id,
        "point_id": point_id,
        "signal_name": "Should_Fail",
        "data_type": "float32"
    });

    let (status, _) = make_request(
        &mut app,
        "POST",
        &format!("/api/channels/{}/T/points/{}", channel_id, point_id),
        Some(create_payload),
    )
    .await?;

    assert_eq!(status, StatusCode::NOT_FOUND);

    Ok(())
}

#[tokio::test]
async fn test_update_with_empty_fields() -> Result<()> {
    let mut app = create_test_app().await?;

    let channel_id = 1001;
    let point_id = 600;

    // First create a point
    let create_payload = json!({
        "channel_id": channel_id,
        "point_id": point_id,
        "signal_name": "Test_Point",
        "data_type": "float32"
    });

    let (status, _) = make_request(
        &mut app,
        "POST",
        &format!("/api/channels/{}/T/points/{}", channel_id, point_id),
        Some(create_payload),
    )
    .await?;

    assert_eq!(status, StatusCode::OK);

    // Try to update with empty object (no fields)
    let update_payload = json!({});

    let (status, _) = make_request(
        &mut app,
        "PUT",
        &format!("/api/channels/{}/T/points/{}", channel_id, point_id),
        Some(update_payload),
    )
    .await?;

    // Should return 400 Bad Request (no fields to update)
    assert_eq!(status, StatusCode::BAD_REQUEST);

    Ok(())
}

#[tokio::test]
async fn create_persists_mapping_and_metadata_update_preserves_it() -> Result<()> {
    let mut app = create_test_app().await?;
    let channel_id = 1001;
    let point_id = 700;
    let mapping = json!({
        "slave_id": 1,
        "function_code": 3,
        "register_address": 100,
        "data_type": "uint16",
        "byte_order": "ABCD"
    });

    let create_payload = json!({
        "channel_id": channel_id,
        "point_id": point_id,
        "signal_name": "Mapped_Telemetry",
        "scale": 1.0,
        "offset": 0.0,
        "reverse": false,
        "data_type": "uint16",
        "protocol_mappings": serde_json::to_string(&mapping)?
    });
    let (status, _) = make_request(
        &mut app,
        "POST",
        &format!("/api/channels/{channel_id}/T/points/{point_id}"),
        Some(create_payload),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);

    let (status, created) = make_request(
        &mut app,
        "GET",
        &format!("/api/channels/{channel_id}/T/points/{point_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created["data"]["protocol_mapping"], mapping);

    let (status, _) = make_request(
        &mut app,
        "PUT",
        &format!("/api/channels/{channel_id}/T/points/{point_id}"),
        Some(json!({"description": "metadata-only update"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);

    let (status, updated) = make_request(
        &mut app,
        "GET",
        &format!("/api/channels/{channel_id}/T/points/{point_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["data"]["protocol_mapping"], mapping);

    Ok(())
}

#[tokio::test]
async fn point_create_and_update_reject_wrong_types_and_unknown_fields() -> Result<()> {
    let mut app = create_test_app().await?;
    let channel_id = 1001;

    let (status, _) = make_request(
        &mut app,
        "POST",
        &format!("/api/channels/{channel_id}/S/points/701"),
        Some(json!({
            "channel_id": channel_id,
            "point_id": 701,
            "signal_name": "Invalid_Signal",
            "scale": "not-a-number",
            "reverse": false
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = make_request(
        &mut app,
        "POST",
        &format!("/api/channels/{channel_id}/T/points/702"),
        Some(json!({
            "channel_id": channel_id,
            "point_id": 702,
            "signal_name": "Strict_Telemetry",
            "reverse": false,
            "data_type": "float32"
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = make_request(
        &mut app,
        "PUT",
        &format!("/api/channels/{channel_id}/T/points/702"),
        Some(json!({
            "signal_name": "must-not-be-applied",
            "unexpected_field": true
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, point) = make_request(
        &mut app,
        "GET",
        &format!("/api/channels/{channel_id}/T/points/702"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(point["data"]["signal_name"], "Strict_Telemetry");

    Ok(())
}
