//! HTTP client for model management

use crate::output::{send_checked, send_checked_json, send_json};
use crate::transport_security::{confirmed_request, require_access_token};
use anyhow::Result;
use serde_json::Value;
use std::collections::HashMap;

crate::transport_security::service_client!(ModelClient);

impl ModelClient {
    // Product operations
    pub async fn list_products(&self) -> Result<Value> {
        let request = self.client.get(format!("{}/api/products", self.base_url));
        send_checked_json(self.apply_auth(request)?, "Failed to get products").await
    }

    pub async fn get_product(&self, name: &str) -> Result<Value> {
        let request = self
            .client
            .get(format!("{}/api/products/{}", self.base_url, name));
        send_checked_json(self.apply_auth(request)?, "Failed to get product").await
    }

    // Instance operations
    pub async fn list_instances(&self, product: Option<&str>) -> Result<Value> {
        let mut request = self.client.get(format!("{}/api/instances", self.base_url));
        if let Some(product_name) = product {
            request = request.query(&[("product_name", product_name)]);
        }
        send_checked_json(self.apply_auth(request)?, "Failed to get instances").await
    }

    pub async fn get_instance(&self, name: &str) -> Result<Value> {
        let request = self
            .client
            .get(format!("{}/api/instances/{}", self.base_url, name));
        send_checked_json(self.apply_auth(request)?, "Failed to get instance").await
    }

    /// Read current instance values from automation's authoritative SHM view.
    pub async fn get_instance_data(
        &self,
        instance_id: u32,
        data_type: Option<&str>,
    ) -> Result<Value> {
        let mut request = self.client.get(format!(
            "{}/api/instances/{instance_id}/data",
            self.base_url
        ));
        if let Some(data_type) = data_type {
            request = request.query(&[("type", data_type)]);
        }
        send_json(self.apply_auth(request)?, "Failed to get instance data").await
    }

    #[allow(clippy::disallowed_methods)] // json! macro internally uses unwrap (safe for known valid JSON)
    pub async fn create_instance(
        &self,
        product: &str,
        name: &str,
        props: HashMap<String, String>,
    ) -> Result<()> {
        // The gateway treats every non-GET method as a governed mutation; the
        // CLI invocation itself is the operator's confirmation for this
        // service-level unguarded operation.
        let request = self
            .client
            .post(format!("{}/api/instances", self.base_url))
            .header("x-aether-confirmed", "true")
            .json(&serde_json::json!({
                "product": product,
                "name": name,
                "properties": props
            }));
        send_checked(self.apply_auth(request)?, "Failed to create instance").await?;
        Ok(())
    }

    #[allow(clippy::disallowed_methods)] // json! macro internally uses unwrap (safe for known valid JSON)
    pub async fn update_instance(&self, name: &str, props: HashMap<String, String>) -> Result<()> {
        let request = self
            .client
            .put(format!("{}/api/instances/{}", self.base_url, name))
            .header("x-aether-confirmed", "true")
            .json(&serde_json::json!({
                "properties": props
            }));
        send_checked(self.apply_auth(request)?, "Failed to update instance").await?;
        Ok(())
    }

    pub async fn delete_instance(&self, name: &str) -> Result<()> {
        let request = self
            .client
            .delete(format!("{}/api/instances/{}", self.base_url, name))
            .header("x-aether-confirmed", "true");
        send_checked(self.apply_auth(request)?, "Failed to delete instance").await?;
        Ok(())
    }

    /// automation's `ActionRequest` takes a numeric point ID encoded as a string.
    ///
    /// A successful response means the local command plane accepted the
    /// request. It does not prove that the physical device executed it or
    /// reached the requested state.
    pub async fn execute_action(
        &self,
        instance_id: u32,
        point_id: &str,
        value: f64,
        confirmed: bool,
    ) -> Result<Value> {
        let token = self.require_device_control_auth(confirmed)?;
        let body = serde_json::json!({
            "point_id": point_id,
            "value": value,
            "confirmed": confirmed
        });
        let request = self
            .client
            .post(format!(
                "{}/api/instances/{}/action",
                self.base_url, instance_id
            ))
            .bearer_auth(token)
            .json(&body);
        send_json(
            confirmed_request(request),
            "Failed to execute instance action",
        )
        .await
    }

    fn require_device_control_auth(&self, confirmed: bool) -> Result<&str> {
        if !confirmed {
            anyhow::bail!("device control requires explicit confirmation (--confirmed)");
        }
        require_access_token(
            &self.base_url,
            self.access_token.as_deref(),
            "device control",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::ModelClient;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn list_products_attaches_bearer_when_access_token_is_present() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/products"))
            .and(header("authorization", "Bearer signed-access-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;

        let client = ModelClient::with_access_token(&server.uri(), "signed-access-token")?;
        client.list_products().await?;
        Ok(())
    }

    #[tokio::test]
    async fn list_products_stays_unauthenticated_without_access_token() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/products"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;

        let client = ModelClient::from_token(&server.uri(), None)?;
        client.list_products().await?;

        let requests = server
            .received_requests()
            .await
            .ok_or_else(|| anyhow::anyhow!("request recording disabled"))?;
        assert!(
            requests
                .iter()
                .all(|request| !request.headers.contains_key("authorization")),
            "tokenless reads must not carry an authorization header"
        );
        Ok(())
    }

    #[tokio::test]
    async fn instance_writes_send_the_gateway_confirmation_header() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/instances"))
            .and(header("x-aether-confirmed", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/api/instances/pump-1"))
            .and(header("x-aether-confirmed", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/api/instances/pump-1"))
            .and(header("x-aether-confirmed", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let client = ModelClient::from_token(&server.uri(), None)?;
        client
            .create_instance("pump", "pump-1", std::collections::HashMap::new())
            .await?;
        client
            .update_instance("pump-1", std::collections::HashMap::new())
            .await?;
        client.delete_instance("pump-1").await?;
        Ok(())
    }

    #[test]
    fn bearer_writes_reject_remote_plaintext_before_token_access() -> anyhow::Result<()> {
        let client = ModelClient::from_token("http://192.0.2.10:6002", None)?;

        let error = client
            .require_device_control_auth(true)
            .expect_err("remote plaintext must fail closed");
        assert!(error.to_string().contains("refusing to send"), "{error:#}");
        Ok(())
    }

    #[tokio::test]
    async fn execute_action_posts_numeric_string_point_id() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/instances/3/action"))
            .and(header("authorization", "Bearer signed-access-token"))
            .and(header("x-aether-confirmed", "true"))
            .and(body_json(serde_json::json!({
                "point_id": "1",
                "value": 4500.0,
                "confirmed": true
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let client = ModelClient::with_access_token(&server.uri(), "signed-access-token")?;
        client.execute_action(3, "1", 4500.0, true).await?;
        Ok(())
    }

    #[tokio::test]
    async fn execute_action_rejects_unconfirmed_before_http() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        let client = ModelClient::with_access_token(&server.uri(), "signed-access-token")?;

        let error = client
            .execute_action(3, "1", 4500.0, false)
            .await
            .expect_err("unconfirmed device control must fail closed");

        assert!(error.to_string().contains("explicit confirmation"));
        assert!(
            server
                .received_requests()
                .await
                .ok_or_else(|| anyhow::anyhow!("request recording disabled"))?
                .is_empty(),
            "unconfirmed command must not make an HTTP request"
        );
        Ok(())
    }

    #[tokio::test]
    async fn execute_action_fails_before_http_without_access_token() -> anyhow::Result<()> {
        let client = ModelClient::from_token("http://127.0.0.1:1", None)?;

        let error = client
            .execute_action(3, "1", 4500.0, true)
            .await
            .expect_err("missing token must fail closed");

        assert!(error.to_string().contains("AETHER_ACCESS_TOKEN"));
        Ok(())
    }

    #[tokio::test]
    async fn execute_action_surfaces_automation_typed_error() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/instances/3/action"))
            .respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({
                "success": false,
                "error": { "code": "CHANNEL_OFFLINE", "message": "channel 1001 offline" }
            })))
            .mount(&server)
            .await;

        let client = ModelClient::with_access_token(&server.uri(), "signed-access-token")?;
        let err = client
            .execute_action(3, "1", 1.0, true)
            .await
            .unwrap_err()
            .to_string();

        assert!(err.contains("channel 1001 offline"), "{err}");
        Ok(())
    }

    #[tokio::test]
    async fn instance_data_reads_the_shm_backed_api() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/instances/3/data"))
            .and(wiremock::matchers::query_param("type", "measurement"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "data": {"101": {"value": 650.5, "timestamp_ms": 42}}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = ModelClient::from_token(&server.uri(), None)?;
        let data = client.get_instance_data(3, Some("measurement")).await?;
        assert_eq!(data["data"]["101"]["value"], 650.5);
        Ok(())
    }
}
