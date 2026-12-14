//! Routing management module
//!
//! Provides functionality to manage channel-to-instance point routing via HTTP API

use crate::output::{print_labeled, send_json};
use crate::transport_security::{confirmed_request, require_access_token};
use anyhow::Result;
use clap::{Subcommand, ValueEnum};
use reqwest::Method;
use serde_json::Value;

/// Physical point types valid as measurement destinations.
#[derive(Clone, ValueEnum)]
pub(crate) enum MeasurementFourRemote {
    /// Telemetry
    T,
    /// Signal
    S,
}

impl MeasurementFourRemote {
    const fn as_str(&self) -> &'static str {
        match self {
            Self::T => "T",
            Self::S => "S",
        }
    }
}

/// Physical point types valid as action-command destinations.
#[derive(Clone, ValueEnum)]
pub(crate) enum ActionFourRemote {
    /// Binary control point
    C,
    /// Analog adjustment point
    A,
}

impl ActionFourRemote {
    const fn as_str(&self) -> &'static str {
        match self {
            Self::C => "C",
            Self::A => "A",
        }
    }
}

#[derive(Subcommand)]
pub enum ActionRoutingCommands {
    /// Create or replace one physical action route
    Upsert {
        /// Instance ID
        instance_id: u32,
        /// Logical action-point ID
        action_point_id: u32,
        /// Physical destination channel
        #[arg(long)]
        channel_id: u32,
        /// Physical destination type: C (control) or A (adjustment)
        #[arg(long, value_enum)]
        channel_type: ActionFourRemote,
        /// Physical destination point ID
        #[arg(long)]
        channel_point_id: u32,
        /// Create the route disabled
        #[arg(long)]
        disabled: bool,
        /// Current logical-routing revision
        #[arg(long)]
        expected_revision: u64,
        /// Explicitly confirm this physical command-topology change
        #[arg(long)]
        confirmed: bool,
    },
    /// Delete one physical action route
    Delete {
        /// Instance ID
        instance_id: u32,
        /// Logical action-point ID
        action_point_id: u32,
        /// Current logical-routing revision
        #[arg(long)]
        expected_revision: u64,
        /// Explicitly confirm this physical command-topology change
        #[arg(long)]
        confirmed: bool,
    },
    /// Enable one physical action route
    Enable {
        /// Instance ID
        instance_id: u32,
        /// Logical action-point ID
        action_point_id: u32,
        /// Current logical-routing revision
        #[arg(long)]
        expected_revision: u64,
        /// Explicitly confirm this physical command-topology change
        #[arg(long)]
        confirmed: bool,
    },
    /// Disable one physical action route
    Disable {
        /// Instance ID
        instance_id: u32,
        /// Logical action-point ID
        action_point_id: u32,
        /// Current logical-routing revision
        #[arg(long)]
        expected_revision: u64,
        /// Explicitly confirm this physical command-topology change
        #[arg(long)]
        confirmed: bool,
    },
}

#[derive(Subcommand)]
pub enum MeasurementRoutingCommands {
    /// Create or replace one measurement route
    Upsert {
        /// Instance ID
        instance_id: u32,
        /// Logical measurement-point ID
        measurement_point_id: u32,
        /// Physical source channel
        #[arg(long)]
        channel_id: u32,
        /// Physical source type: T (telemetry) or S (signal)
        #[arg(long, value_enum)]
        channel_type: MeasurementFourRemote,
        /// Physical source point ID
        #[arg(long)]
        channel_point_id: u32,
        /// Create the route disabled
        #[arg(long)]
        disabled: bool,
        /// Current logical-routing revision
        #[arg(long)]
        expected_revision: u64,
        /// Explicitly confirm this topology change
        #[arg(long)]
        confirmed: bool,
    },
    /// Delete one measurement route
    Delete {
        instance_id: u32,
        measurement_point_id: u32,
        #[arg(long)]
        expected_revision: u64,
        #[arg(long)]
        confirmed: bool,
    },
    /// Enable one measurement route
    Enable {
        instance_id: u32,
        measurement_point_id: u32,
        #[arg(long)]
        expected_revision: u64,
        #[arg(long)]
        confirmed: bool,
    },
    /// Disable one measurement route
    Disable {
        instance_id: u32,
        measurement_point_id: u32,
        #[arg(long)]
        expected_revision: u64,
        #[arg(long)]
        confirmed: bool,
    },
}

#[derive(Subcommand)]
pub enum RoutingCommands {
    /// List routing configurations
    List {
        /// Filter by instance ID
        #[arg(short = 'i', long)]
        instance: Option<u32>,
        /// Filter by channel ID
        #[arg(long)]
        channel: Option<u32>,
    },

    /// Manage governed measurement routes
    Measurement {
        #[command(subcommand)]
        command: MeasurementRoutingCommands,
    },

    /// Manage governed physical action routes
    Action {
        #[command(subcommand)]
        command: ActionRoutingCommands,
    },
}

pub async fn handle_command(cmd: RoutingCommands, base_url: &str, json: bool) -> Result<()> {
    let client = RoutingClient::new(base_url)?;

    match cmd {
        RoutingCommands::List { instance, channel } => {
            let (scope, result) = client.list(instance, channel).await?;
            print_labeled(format_args!("Routing{scope}"), &result, json)?;
        },
        RoutingCommands::Measurement { command } => {
            let result = match command {
                MeasurementRoutingCommands::Upsert {
                    instance_id,
                    measurement_point_id,
                    channel_id,
                    channel_type,
                    channel_point_id,
                    disabled,
                    expected_revision,
                    confirmed,
                } => {
                    client
                        .mutate_measurement_route(
                            instance_id,
                            measurement_point_id,
                            RouteMutation::Upsert {
                                channel_id,
                                channel_type: channel_type.as_str(),
                                channel_point_id,
                                enabled: !disabled,
                            },
                            expected_revision,
                            confirmed,
                        )
                        .await?
                },
                MeasurementRoutingCommands::Delete {
                    instance_id,
                    measurement_point_id,
                    expected_revision,
                    confirmed,
                } => {
                    client
                        .mutate_measurement_route(
                            instance_id,
                            measurement_point_id,
                            RouteMutation::Delete,
                            expected_revision,
                            confirmed,
                        )
                        .await?
                },
                MeasurementRoutingCommands::Enable {
                    instance_id,
                    measurement_point_id,
                    expected_revision,
                    confirmed,
                }
                | MeasurementRoutingCommands::Disable {
                    instance_id,
                    measurement_point_id,
                    expected_revision,
                    confirmed,
                } => {
                    let enabled = matches!(command, MeasurementRoutingCommands::Enable { .. });
                    client
                        .mutate_measurement_route(
                            instance_id,
                            measurement_point_id,
                            RouteMutation::SetEnabled(enabled),
                            expected_revision,
                            confirmed,
                        )
                        .await?
                },
            };
            print_labeled("Measurement routing", &result, json)?;
        },
        RoutingCommands::Action { command } => {
            let result = match command {
                ActionRoutingCommands::Upsert {
                    instance_id,
                    action_point_id,
                    channel_id,
                    channel_type,
                    channel_point_id,
                    disabled,
                    expected_revision,
                    confirmed,
                } => {
                    client
                        .mutate_action_route(
                            instance_id,
                            action_point_id,
                            RouteMutation::Upsert {
                                channel_id,
                                channel_type: channel_type.as_str(),
                                channel_point_id,
                                enabled: !disabled,
                            },
                            expected_revision,
                            confirmed,
                        )
                        .await?
                },
                ActionRoutingCommands::Delete {
                    instance_id,
                    action_point_id,
                    expected_revision,
                    confirmed,
                } => {
                    client
                        .mutate_action_route(
                            instance_id,
                            action_point_id,
                            RouteMutation::Delete,
                            expected_revision,
                            confirmed,
                        )
                        .await?
                },
                ActionRoutingCommands::Enable {
                    instance_id,
                    action_point_id,
                    expected_revision,
                    confirmed,
                }
                | ActionRoutingCommands::Disable {
                    instance_id,
                    action_point_id,
                    expected_revision,
                    confirmed,
                } => {
                    let enabled = matches!(command, ActionRoutingCommands::Enable { .. });
                    client
                        .mutate_action_route(
                            instance_id,
                            action_point_id,
                            RouteMutation::SetEnabled(enabled),
                            expected_revision,
                            confirmed,
                        )
                        .await?
                },
            };
            print_labeled("Action routing", &result, json)?;
        },
    }

    Ok(())
}

// HTTP client for routing management
crate::transport_security::service_client!(RoutingClient);

pub(crate) enum RouteMutation<'a> {
    Upsert {
        channel_id: u32,
        channel_type: &'a str,
        channel_point_id: u32,
        enabled: bool,
    },
    SetEnabled(bool),
    Delete,
}

impl RoutingClient {
    pub(crate) async fn list_all(&self) -> Result<Value> {
        Ok(self.list(None, None).await?.1)
    }

    async fn list(&self, instance: Option<u32>, channel: Option<u32>) -> Result<(String, Value)> {
        let (path, scope) = match (instance, channel) {
            (Some(_), Some(_)) => anyhow::bail!("Use either --instance or --channel, not both"),
            (Some(id), None) => (
                format!("/api/instances/{id}/routing"),
                format!(" for instance {id}"),
            ),
            (_, Some(id)) => (
                format!("/api/routing/by-channel/{id}"),
                format!(" for channel {id}"),
            ),
            _ => ("/api/routing".into(), String::new()),
        };
        let request = self.client.get(format!("{}{path}", self.base_url));
        let response = self.apply_auth(request)?.send().await?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            let hint = if scope.is_empty() {
                " (ensure automation is running)"
            } else {
                ""
            };
            anyhow::bail!("Failed to list routing{scope}: {status} - {text}{hint}");
        }
        Ok((scope, response.json().await?))
    }

    pub(crate) async fn mutate_measurement_route(
        &self,
        instance_id: u32,
        measurement_id: u32,
        mutation: RouteMutation<'_>,
        expected_revision: u64,
        confirmed: bool,
    ) -> Result<Value> {
        let context = match mutation {
            RouteMutation::Upsert { channel_type, .. } => {
                if !matches!(channel_type, "T" | "S") {
                    anyhow::bail!("measurement routing channel type must be T or S");
                }
                "Failed to upsert measurement routing"
            },
            RouteMutation::Delete => "Failed to delete measurement routing",
            RouteMutation::SetEnabled(_) => "Failed to change measurement-routing state",
        };
        self.send_mutation(
            format!("/api/instances/{instance_id}/measurements/{measurement_id}/routing"),
            mutation,
            context,
            expected_revision,
            confirmed,
        )
        .await
    }

    pub(crate) async fn mutate_action_route(
        &self,
        instance_id: u32,
        action_id: u32,
        mutation: RouteMutation<'_>,
        expected_revision: u64,
        confirmed: bool,
    ) -> Result<Value> {
        let context = match mutation {
            RouteMutation::Upsert { channel_type, .. } => {
                if !matches!(channel_type, "C" | "A") {
                    anyhow::bail!("action routing channel type must be C or A");
                }
                "Failed to upsert action routing"
            },
            RouteMutation::Delete => "Failed to delete action routing",
            RouteMutation::SetEnabled(_) => "Failed to change action-routing state",
        };
        self.send_mutation(
            format!("/api/instances/{instance_id}/actions/{action_id}/routing"),
            mutation,
            context,
            expected_revision,
            confirmed,
        )
        .await
    }

    async fn send_mutation(
        &self,
        path: String,
        mutation: RouteMutation<'_>,
        error_context: &'static str,
        expected_revision: u64,
        confirmed: bool,
    ) -> Result<Value> {
        let token = self.require_routing_management_auth(expected_revision, confirmed)?;
        let mut body = serde_json::json!({
            "expected_revision": expected_revision,
            "confirmed": confirmed,
        });
        let method = match mutation {
            RouteMutation::Upsert {
                channel_id,
                channel_type,
                channel_point_id,
                enabled,
            } => {
                body["channel_id"] = channel_id.into();
                body["four_remote"] = channel_type.into();
                body["channel_point_id"] = channel_point_id.into();
                body["enabled"] = enabled.into();
                Method::PUT
            },
            RouteMutation::SetEnabled(enabled) => {
                body["enabled"] = enabled.into();
                Method::PATCH
            },
            RouteMutation::Delete => Method::DELETE,
        };
        let request = self
            .client
            .request(method, format!("{}{path}", self.base_url))
            .bearer_auth(token)
            .json(&body);
        send_json(confirmed_request(request), error_context).await
    }

    fn require_routing_management_auth(
        &self,
        expected_revision: u64,
        confirmed: bool,
    ) -> Result<&str> {
        if expected_revision == 0 || expected_revision >= i64::MAX as u64 {
            anyhow::bail!("expected revision must be in 1..i64::MAX");
        }
        if !confirmed {
            anyhow::bail!("routing mutation requires explicit confirmation (--confirmed)");
        }
        require_access_token(
            &self.base_url,
            self.access_token.as_deref(),
            "routing mutation",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ActionRoutingCommands, MeasurementRoutingCommands, RouteMutation, RoutingClient,
        RoutingCommands,
    };
    use anyhow::Context;
    use clap::Parser;
    use wiremock::matchers::{body_json, header, header_exists, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn routing_clients_preserve_the_supplied_base_url() -> anyhow::Result<()> {
        let url = "http://localhost:6005/api/v1/automation/";
        assert_eq!(RoutingClient::new(url)?.base_url, url);
        assert_eq!(
            RoutingClient::with_access_token(url, "test-token")?.base_url,
            url
        );
        Ok(())
    }

    #[tokio::test]
    async fn list_all_attaches_bearer_when_access_token_is_present() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/routing"))
            .and(header("authorization", "Bearer signed-access-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;

        let client = RoutingClient::with_access_token(&server.uri(), "signed-access-token")
            .context("routing client")?;
        client.list_all().await.context("authenticated list")?;
        Ok(())
    }

    #[tokio::test]
    async fn list_all_stays_unauthenticated_without_access_token() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/routing"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;

        let client = RoutingClient::from_token(&server.uri(), None)?;
        client.list_all().await.context("tokenless list")?;

        let requests = server
            .received_requests()
            .await
            .context("received requests")?;
        assert!(
            requests
                .iter()
                .all(|request| !request.headers.contains_key("authorization")),
            "tokenless reads must not carry an authorization header"
        );
        Ok(())
    }

    async fn expect_mutation(
        server: &MockServer,
        verb: &'static str,
        endpoint: &str,
        body: serde_json::Value,
    ) {
        Mock::given(method(verb))
            .and(path(endpoint))
            .and(header("authorization", "Bearer signed-access-token"))
            .and(header("x-aether-confirmed", "true"))
            .and(header_exists("x-request-id"))
            .and(body_json(body))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(server)
            .await;
    }

    async fn expect_route_upsert<'a>(
        server: &MockServer,
        endpoint: &str,
        code: &'a str,
    ) -> RouteMutation<'a> {
        expect_mutation(
            server,
            "PUT",
            endpoint,
            serde_json::json!({
                "channel_id": 3, "four_remote": code, "channel_point_id": 5,
                "enabled": true, "expected_revision": 9, "confirmed": true
            }),
        )
        .await;
        RouteMutation::Upsert {
            channel_id: 3,
            channel_type: code,
            channel_point_id: 5,
            enabled: true,
        }
    }

    #[tokio::test]
    async fn measurement_route_upsert_uses_the_governed_per_point_contract() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        let target =
            expect_route_upsert(&server, "/api/instances/7/measurements/2/routing", "T").await;
        let client = RoutingClient::with_access_token(&server.uri(), "signed-access-token")?;
        client
            .mutate_measurement_route(7, 2, target, 9, true)
            .await?;
        Ok(())
    }

    #[test]
    fn bearer_writes_reject_remote_plaintext_before_token_access() -> anyhow::Result<()> {
        let client = RoutingClient::from_token("http://192.0.2.10:6002", None)?;

        let error = client
            .require_routing_management_auth(9, true)
            .expect_err("remote plaintext must fail closed");
        assert!(error.to_string().contains("refusing to send"), "{error:#}");
        Ok(())
    }

    #[derive(Parser)]
    struct RoutingCli {
        #[command(subcommand)]
        command: RoutingCommands,
    }

    #[test]
    fn action_subcommands_expose_explicit_confirmation() -> anyhow::Result<()> {
        let cli = RoutingCli::try_parse_from(
            "routing action disable 7 1 --expected-revision 9 --confirmed".split_whitespace(),
        )
        .context("governed action-routing CLI")?;

        assert!(matches!(
            cli.command,
            RoutingCommands::Action {
                command: ActionRoutingCommands::Disable {
                    instance_id: 7,
                    action_point_id: 1,
                    expected_revision: 9,
                    confirmed: true,
                }
            }
        ));
        Ok(())
    }

    #[test]
    fn measurement_subcommands_require_revision_and_confirmation() -> anyhow::Result<()> {
        let cli = RoutingCli::try_parse_from("routing measurement upsert 7 2 --channel-id 3 --channel-type t --channel-point-id 5 --expected-revision 9 --confirmed".split_whitespace())
        .context("governed measurement-routing CLI")?;

        assert!(matches!(
            cli.command,
            RoutingCommands::Measurement {
                command: MeasurementRoutingCommands::Upsert {
                    instance_id: 7,
                    measurement_point_id: 2,
                    expected_revision: 9,
                    confirmed: true,
                    ..
                }
            }
        ));
        Ok(())
    }

    #[tokio::test]
    async fn action_route_upsert_uses_the_governed_http_contract() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        let target = expect_route_upsert(&server, "/api/instances/7/actions/1/routing", "A").await;
        let client = RoutingClient::with_access_token(&server.uri(), "signed-access-token")?;
        client.mutate_action_route(7, 1, target, 9, true).await?;
        Ok(())
    }

    #[tokio::test]
    async fn delete_and_patch_send_the_exact_revision_and_confirmation() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        let endpoint = "/api/instances/7/measurements/2/routing";
        for (verb, body) in [
            (
                "DELETE",
                serde_json::json!({"expected_revision": 10, "confirmed": true}),
            ),
            (
                "PATCH",
                serde_json::json!({"expected_revision": 9, "confirmed": true, "enabled": false}),
            ),
        ] {
            expect_mutation(&server, verb, endpoint, body).await;
        }
        let client = RoutingClient::with_access_token(&server.uri(), "signed-access-token")?;
        client
            .mutate_measurement_route(7, 2, RouteMutation::SetEnabled(false), 9, true)
            .await?;
        client
            .mutate_measurement_route(7, 2, RouteMutation::Delete, 10, true)
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn action_route_mutation_rejects_unconfirmed_before_http() -> anyhow::Result<()> {
        let server = MockServer::start().await;
        let client = RoutingClient::with_access_token(&server.uri(), "signed-access-token")
            .context("routing client")?;

        let error = client
            .mutate_action_route(7, 1, RouteMutation::Delete, 9, false)
            .await
            .expect_err("unconfirmed routing mutation must fail");
        assert!(error.to_string().contains("explicit confirmation"));
        assert!(
            server
                .received_requests()
                .await
                .context("received requests")?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn retired_ambiguous_write_commands_are_not_parseable() {
        for command in ["create", "batch", "delete-instance", "delete-channel"] {
            let result = RoutingCli::try_parse_from(["routing", command]);
            assert!(
                result.is_err(),
                "retired command must stay absent: {command}"
            );
        }
    }
}
