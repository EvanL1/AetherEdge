//! `aether mcp` — expose CLI capabilities as MCP tools.
//!
//! Read-only tools are always registered. `--allow-write` adds only high-risk
//! commands that already pass through transport-neutral application
//! capability, authorization, confirmation, and audit policy. Ungoverned
//! management mutations remain available through their compatibility CLI/HTTP
//! surfaces but are deliberately absent from MCP `tools/list`.
//!
//! Every tool calls exactly one client method and passes the result through
//! `to_call_result`, which maps `Ok` onto `CallToolResult::structured` and
//! `Err` onto `CallToolResult::error` (the server failed, or is unreachable)
//! -- never `Err(ErrorData)`, which MCP clients render opaquely and would
//! hide the server's own diagnostic text.

use std::path::Path;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, ListResourcesResult, PaginatedRequestParams,
    ReadResourceRequestParams, ReadResourceResult, Resource, ResourceContents, ServerCapabilities,
    ServerInfo,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, tool, tool_handler, tool_router};
use serde_json::Value;

use aether_application::{
    CapabilityDescriptor, EXECUTE_RULE_CAPABILITY, MANAGE_ALARM_RULE_CAPABILITY,
    MANAGE_CHANNEL_CAPABILITY, MANAGE_ROUTING_CAPABILITY, MANAGE_RULE_CAPABILITY,
    RECONCILE_CHANNELS_CAPABILITY, RESOLVE_ALERT_CAPABILITY, WRITE_POINT_CAPABILITY,
};
use aether_pack::{ActivePackSet, load_active_packs};

use crate::alarms::AlarmClient;
use crate::channels::ChannelClient;
use crate::history::HistoryClient;
use crate::models::client::ModelClient;
use crate::net::NetClient;
use crate::routing::{RouteMutation, RoutingClient};
use crate::rules::RuleClient;
use crate::templates::TemplateClient;

mod params;
use params::*;

/// Every tool body ends with this: `Ok` becomes structured content, `Err`
/// becomes visible error text -- never `Err(ErrorData)`, which MCP clients
/// render opaquely and would hide the server's own diagnostic text.
fn to_call_result(result: anyhow::Result<Value>) -> CallToolResult {
    match result {
        Ok(v) => CallToolResult::structured(v),
        Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("{e:#}"))]),
    }
}

/// The complete MCP write surface and its transport-neutral application
/// capability. Keep this mapping exact: `--allow-write` is only a registration
/// gate and never substitutes for per-invocation confirmation.
const MCP_WRITE_CAPABILITY_MAPPING: [(&str, CapabilityDescriptor); 22] = [
    ("channels_create", MANAGE_CHANNEL_CAPABILITY),
    ("channels_update", MANAGE_CHANNEL_CAPABILITY),
    ("channels_delete", MANAGE_CHANNEL_CAPABILITY),
    ("channels_enable", MANAGE_CHANNEL_CAPABILITY),
    ("channels_disable", MANAGE_CHANNEL_CAPABILITY),
    ("channels_reconcile", RECONCILE_CHANNELS_CAPABILITY),
    ("models_instances_action", WRITE_POINT_CAPABILITY),
    ("rules_execute", EXECUTE_RULE_CAPABILITY),
    ("rules_enable", MANAGE_RULE_CAPABILITY),
    ("rules_disable", MANAGE_RULE_CAPABILITY),
    ("rules_create", MANAGE_RULE_CAPABILITY),
    ("rules_update", MANAGE_RULE_CAPABILITY),
    ("rules_delete", MANAGE_RULE_CAPABILITY),
    ("alarms_rule_create", MANAGE_ALARM_RULE_CAPABILITY),
    ("alarms_rule_update", MANAGE_ALARM_RULE_CAPABILITY),
    ("alarms_rule_delete", MANAGE_ALARM_RULE_CAPABILITY),
    ("alarms_rule_enable", MANAGE_ALARM_RULE_CAPABILITY),
    ("alarms_rule_disable", MANAGE_ALARM_RULE_CAPABILITY),
    ("alarms_resolve", RESOLVE_ALERT_CAPABILITY),
    ("routing_action_upsert", MANAGE_ROUTING_CAPABILITY),
    ("routing_action_delete", MANAGE_ROUTING_CAPABILITY),
    ("routing_action_set_enabled", MANAGE_ROUTING_CAPABILITY),
];

pub(crate) struct AetherMcp {
    channels: ChannelClient,
    alarms: AlarmClient,
    rules: RuleClient,
    routing: RoutingClient,
    history: HistoryClient,
    models: ModelClient,
    templates: TemplateClient,
    net: NetClient,
    doc_resources: Vec<crate::mcp_docs::DocResource>,
    tool_router: ToolRouter<AetherMcp>,
}

pub(crate) struct BaseUrls {
    pub io: String,
    pub automation: String,
    pub alarm: String,
    pub uplink: String,
    pub history: String,
}

impl BaseUrls {
    /// Derives every domain base from the single API gateway base URL.
    /// The gateway proxies each capability domain under `/api/v1/{domain}`;
    /// internal service ports are never addressed directly.
    pub(crate) fn from_api_base(api_base: &str) -> Self {
        let api = api_base.trim_end_matches('/');
        Self {
            io: format!("{api}/api/v1/io"),
            automation: format!("{api}/api/v1/automation"),
            alarm: format!("{api}/api/v1/alarm"),
            uplink: format!("{api}/api/v1/uplink"),
            history: format!("{api}/api/v1/history"),
        }
    }
}

impl AetherMcp {
    /// Constructs the fail-safe generic MCP surface with no domain Pack active.
    #[cfg(test)]
    pub(crate) fn new(urls: &BaseUrls, allow_write: bool) -> anyhow::Result<Self> {
        Self::with_active_packs(urls, allow_write, &ActivePackSet::empty())
    }

    /// Constructs MCP from the single shared `<config>/global.yaml` Pack entry.
    /// A host with no local installation at all degrades to the generic
    /// kernel surface instead of refusing to start: every tool talks to the
    /// API gateway at call time, so server startup must not require an
    /// on-host runtime installation. A present but broken installation still
    /// fails closed — configured Packs must never be silently dropped. The
    /// warning goes to stderr, which stdio MCP clients do not parse.
    pub(crate) fn from_active_pack_config(
        urls: &BaseUrls,
        allow_write: bool,
        config_directory: &Path,
    ) -> anyhow::Result<Self> {
        if !config_directory.join("global.yaml").exists() {
            eprintln!(
                "aether mcp: no local configuration under {}; serving the generic kernel surface",
                config_directory.display()
            );
            return Self::with_active_packs(urls, allow_write, &ActivePackSet::empty());
        }
        let active_packs = Self::load_local_pack_context(config_directory)?;
        Self::with_active_packs(urls, allow_write, &active_packs)
    }

    fn load_local_pack_context(config_directory: &Path) -> anyhow::Result<ActivePackSet> {
        let runtime_manifest = aether_runtime_catalog::load_runtime_manifest_for_current_process(
            config_directory,
            env!("CARGO_PKG_VERSION"),
        )?;
        let pack_runtime = runtime_manifest.pack_runtime()?;
        Ok(load_active_packs(config_directory, &pack_runtime)?)
    }

    fn with_active_packs(
        urls: &BaseUrls,
        allow_write: bool,
        active_packs: &ActivePackSet,
    ) -> anyhow::Result<Self> {
        let mut tool_router = Self::read_only_router();
        if allow_write {
            let write_router = Self::write_router();
            debug_assert_eq!(
                write_router.list_all().len(),
                MCP_WRITE_CAPABILITY_MAPPING.len()
            );
            tool_router += write_router;
        }

        #[cfg(test)]
        let alarms = AlarmClient::with_access_token(&urls.alarm, "mcp-test-access-token")?;
        #[cfg(not(test))]
        let alarms = AlarmClient::new(&urls.alarm)?;

        Ok(Self {
            channels: ChannelClient::new(&urls.io)?,
            alarms,
            rules: RuleClient::new(&urls.automation)?,
            routing: RoutingClient::new(&urls.automation)?,
            history: HistoryClient::new(&urls.history)?,
            models: ModelClient::new(&urls.automation)?,
            templates: TemplateClient::new(&urls.io)?,
            net: NetClient::new(&urls.uplink)?,
            doc_resources: crate::mcp_docs::doc_resources(active_packs)?,
            tool_router,
        })
    }
}

#[tool_router(router = read_only_router)]
impl AetherMcp {
    #[tool(description = "Show MQTT connection status (connected/disconnected, broker address)")]
    async fn net_mqtt_status(&self) -> CallToolResult {
        to_call_result(self.net.mqtt_status().await)
    }

    #[tool(description = "Show the current uplink configuration (MQTT broker, TLS settings)")]
    async fn net_mqtt_config_get(&self) -> CallToolResult {
        to_call_result(self.net.mqtt_config().await)
    }

    #[tool(
        description = "Show installed TLS certificate info (which of ca_cert/client_cert/client_key are present)"
    )]
    async fn net_cert_info(&self) -> CallToolResult {
        to_call_result(self.net.cert_info().await)
    }

    #[tool(description = "List active alarms, optionally filtered by channel/level/keyword")]
    async fn alarms_list(&self, Parameters(p): Parameters<AlarmsListParams>) -> CallToolResult {
        to_call_result(
            self.alarms
                .list_alerts(p.channel, p.level, p.keyword.as_deref(), p.page, p.size)
                .await,
        )
    }

    #[tool(description = "Get a specific active alert by ID")]
    async fn alarms_get(&self, Parameters(p): Parameters<AlarmsGetParams>) -> CallToolResult {
        to_call_result(self.alarms.get_alert(p.id).await)
    }

    #[tool(description = "List alarm rules, optionally filtered by channel/enabled/level/keyword")]
    async fn alarms_rules_list(
        &self,
        Parameters(p): Parameters<AlarmsRulesListParams>,
    ) -> CallToolResult {
        to_call_result(
            self.alarms
                .list_rules(
                    p.channel,
                    p.enabled,
                    p.level,
                    p.keyword.as_deref(),
                    p.page,
                    p.size,
                )
                .await,
        )
    }

    #[tool(description = "Get a specific alarm rule by ID")]
    async fn alarms_rule_get(
        &self,
        Parameters(p): Parameters<AlarmsRuleGetParams>,
    ) -> CallToolResult {
        to_call_result(self.alarms.get_rule(p.id).await)
    }

    #[tool(
        description = "List historical alarm events, optionally filtered by rule/type/level/keyword"
    )]
    async fn alarms_events(&self, Parameters(p): Parameters<AlarmsEventsParams>) -> CallToolResult {
        to_call_result(
            self.alarms
                .list_events(
                    p.rule,
                    p.event_type.as_deref(),
                    p.level,
                    p.keyword.as_deref(),
                    p.page,
                    p.size,
                )
                .await,
        )
    }

    #[tool(description = "Get aggregate alarm statistics")]
    async fn alarms_stats(&self) -> CallToolResult {
        to_call_result(self.alarms.get_statistics().await)
    }

    #[tool(description = "List all configured communication channels")]
    async fn channels_list(&self) -> CallToolResult {
        to_call_result(self.channels.list_channels().await)
    }

    #[tool(description = "Get the connection status of a specific channel")]
    async fn channels_status(&self, Parameters(p): Parameters<ChannelIdParams>) -> CallToolResult {
        to_call_result(self.channels.get_channel_status(p.channel_id).await)
    }

    #[tool(description = "Show a channel's point-to-instance mappings")]
    async fn channels_mappings(
        &self,
        Parameters(p): Parameters<ChannelIdParams>,
    ) -> CallToolResult {
        to_call_result(self.channels.mappings(p.channel_id).await)
    }

    #[tool(
        description = "List points on a channel that have no protocol address mapping (points not wired to a device register; instance routing is a separate concern)"
    )]
    async fn channels_unmapped_points(
        &self,
        Parameters(p): Parameters<ChannelIdParams>,
    ) -> CallToolResult {
        to_call_result(self.channels.unmapped_points(p.channel_id).await)
    }

    #[tool(description = "List points on a channel, optionally filtered by type (T/S/C/A)")]
    async fn channels_points(
        &self,
        Parameters(p): Parameters<ChannelsPointsParams>,
    ) -> CallToolResult {
        to_call_result(
            self.channels
                .list_points(p.channel_id, p.point_type.as_deref())
                .await,
        )
    }

    #[tool(description = "Show the instance mapping for a single point")]
    async fn channels_points_mapping(
        &self,
        Parameters(p): Parameters<ChannelsPointsMappingParams>,
    ) -> CallToolResult {
        to_call_result(
            self.channels
                .point_mapping(p.channel_id, &p.point_type, p.point_id)
                .await,
        )
    }

    #[tool(description = "List all business rules")]
    async fn rules_list(&self) -> CallToolResult {
        to_call_result(self.rules.list_rules().await)
    }

    #[tool(description = "Get a specific business rule by ID")]
    async fn rules_get(&self, Parameters(p): Parameters<RuleIdParams>) -> CallToolResult {
        to_call_result(self.rules.get_rule(p.rule_id).await)
    }

    #[tool(description = "List all M2C/C2M routing entries")]
    async fn routing_list(&self) -> CallToolResult {
        to_call_result(self.routing.list_all().await)
    }

    #[tool(description = "Query historical time-series data for a point over a time range")]
    async fn history_query(&self, Parameters(p): Parameters<HistoryQueryParams>) -> CallToolResult {
        to_call_result(
            self.history
                .query_range(
                    &p.series_key,
                    &p.point_id,
                    p.from.as_deref(),
                    p.to.as_deref(),
                    p.page,
                    p.size,
                )
                .await,
        )
    }

    #[tool(description = "Get the latest historical value for a point")]
    async fn history_latest(
        &self,
        Parameters(p): Parameters<HistoryLatestParams>,
    ) -> CallToolResult {
        to_call_result(self.history.get_latest(&p.series_key, &p.point_id).await)
    }

    #[tool(description = "List available product types")]
    async fn models_products(&self) -> CallToolResult {
        to_call_result(self.models.list_products().await)
    }

    #[tool(description = "List device instances, optionally filtered by product type")]
    async fn models_instances(
        &self,
        Parameters(p): Parameters<ModelsInstancesParams>,
    ) -> CallToolResult {
        to_call_result(self.models.list_instances(p.product.as_deref()).await)
    }

    #[tool(description = "List channel configuration templates, optionally filtered by protocol")]
    async fn templates_list(
        &self,
        Parameters(p): Parameters<TemplatesListParams>,
    ) -> CallToolResult {
        to_call_result(self.templates.list_templates(p.protocol.as_deref()).await)
    }
}

#[tool_router(router = write_router)]
impl AetherMcp {
    #[tool(
        description = "Create a communication channel through the authenticated, explicitly confirmed, and audited io.channel.manage application command. This is a high-risk, non-idempotent commissioning mutation; enabled defaults to false. Success may report a degraded runtime projection or incomplete completion audit: inspect request_id, resulting_revision, and reconciliation_required. Clients must not automatically retry.",
        annotations(read_only_hint = false)
    )]
    async fn channels_create(
        &self,
        Parameters(p): Parameters<ChannelsCreateParams>,
    ) -> CallToolResult {
        to_call_result(
            self.channels
                .create_channel(
                    &p.name,
                    &p.protocol,
                    p.parameters,
                    p.description.as_deref(),
                    p.id,
                    p.enabled,
                    p.confirmed,
                )
                .await,
        )
    }

    #[tool(
        description = "Update a communication channel through the authenticated, explicitly confirmed, and audited io.channel.manage application command. This is a high-risk, non-idempotent commissioning mutation; expected_revision from the latest channel read is required as a compare-and-set guard. Success may report a degraded runtime projection or incomplete completion audit: inspect request_id, resulting_revision, and reconciliation_required. Clients must not automatically retry.",
        annotations(read_only_hint = false)
    )]
    async fn channels_update(
        &self,
        Parameters(p): Parameters<ChannelsUpdateParams>,
    ) -> CallToolResult {
        to_call_result(
            self.channels
                .update_channel(p.channel_id, p.body, p.confirmed, Some(p.expected_revision))
                .await,
        )
    }

    #[tool(
        description = "Delete a communication channel through the authenticated, explicitly confirmed, and audited io.channel.manage application command. Action-route references cause a conflict and are never silently cascaded. This is a high-risk, non-idempotent commissioning mutation; success may report a degraded runtime projection or incomplete completion audit. Inspect request_id, resulting_revision, and reconciliation_required. Clients must not automatically retry.",
        annotations(read_only_hint = false)
    )]
    async fn channels_delete(
        &self,
        Parameters(p): Parameters<ChannelMutationIdParams>,
    ) -> CallToolResult {
        to_call_result(
            self.channels
                .delete_channel(p.channel_id, p.confirmed, Some(p.expected_revision))
                .await,
        )
    }

    #[tool(
        description = "Enable a communication channel through the authenticated, explicitly confirmed, and audited io.channel.manage application command. This is a high-risk, non-idempotent lifecycle mutation; activation-pending or degraded is accepted and requires reconciliation, not proof of connectivity. Inspect request_id, resulting_revision, and reconciliation_required. Clients must not automatically retry, including when completion audit is incomplete.",
        annotations(read_only_hint = false)
    )]
    async fn channels_enable(
        &self,
        Parameters(p): Parameters<ChannelMutationIdParams>,
    ) -> CallToolResult {
        to_call_result(
            self.channels
                .set_enabled(p.channel_id, true, p.confirmed, Some(p.expected_revision))
                .await,
        )
    }

    #[tool(
        description = "Disable a communication channel through the authenticated, explicitly confirmed, and audited io.channel.manage application command. This is a high-risk, non-idempotent lifecycle mutation; a degraded runtime projection is accepted and requires reconciliation. Inspect request_id, resulting_revision, and reconciliation_required. Clients must not automatically retry, including when completion audit is incomplete.",
        annotations(read_only_hint = false)
    )]
    async fn channels_disable(
        &self,
        Parameters(p): Parameters<ChannelMutationIdParams>,
    ) -> CallToolResult {
        to_call_result(
            self.channels
                .set_enabled(p.channel_id, false, p.confirmed, Some(p.expected_revision))
                .await,
        )
    }

    #[tool(
        description = "Reconcile every channel runtime from authoritative desired state through the authenticated, explicitly confirmed, and audited io.channel.reconcile application command. This is a high-risk, non-idempotent operation that can reconnect protocol sessions. Inspect request_id, each sanitized item, degraded_count, reconciliation_required, and completion_audit. Clients must not automatically retry, including when runtime convergence or terminal audit remains incomplete.",
        annotations(read_only_hint = false)
    )]
    async fn channels_reconcile(
        &self,
        Parameters(p): Parameters<ChannelsReconcileParams>,
    ) -> CallToolResult {
        to_call_result(self.channels.reconcile_channels(p.confirmed).await)
    }

    #[tool(
        description = "Execute a rule now through the authenticated, explicitly confirmed, and audited application command. Selected device actions are accepted by the local command plane; success does not prove physical-device completion.",
        annotations(read_only_hint = false)
    )]
    async fn rules_execute(&self, Parameters(p): Parameters<RulesExecuteParams>) -> CallToolResult {
        to_call_result(self.rules.execute_rule(p.rule_id, p.confirmed).await)
    }

    #[tool(
        description = "Enable a business rule through the authenticated, explicitly confirmed, and audited rule-management application command. This is a high-risk rule-policy mutation; clients must not automatically retry an incomplete audit result.",
        annotations(read_only_hint = false)
    )]
    async fn rules_enable(
        &self,
        Parameters(p): Parameters<RuleMutationIdParams>,
    ) -> CallToolResult {
        to_call_result(
            self.rules
                .set_rule_enabled(p.rule_id, true, p.confirmed)
                .await,
        )
    }

    #[tool(
        description = "Disable a business rule through the authenticated, explicitly confirmed, and audited rule-management application command. This is a high-risk rule-policy mutation; clients must not automatically retry an incomplete audit result.",
        annotations(read_only_hint = false)
    )]
    async fn rules_disable(
        &self,
        Parameters(p): Parameters<RuleMutationIdParams>,
    ) -> CallToolResult {
        to_call_result(
            self.rules
                .set_rule_enabled(p.rule_id, false, p.confirmed)
                .await,
        )
    }

    #[tool(
        description = "Create a disabled business-rule shell through the authenticated, explicitly confirmed, and audited rule-management application command. This is a high-risk rule-policy mutation; clients must not automatically retry an incomplete audit result.",
        annotations(read_only_hint = false)
    )]
    async fn rules_create(&self, Parameters(p): Parameters<RulesCreateParams>) -> CallToolResult {
        to_call_result(
            self.rules
                .create_rule(&p.name, p.description.as_deref(), p.confirmed)
                .await,
        )
    }

    #[tool(
        description = "Update a business rule through the authenticated, explicitly confirmed, and audited rule-management application command. `body` is the partial rule update object. This is a high-risk rule-policy mutation; clients must not automatically retry an incomplete audit result.",
        annotations(read_only_hint = false)
    )]
    async fn rules_update(&self, Parameters(p): Parameters<RulesUpdateParams>) -> CallToolResult {
        to_call_result(self.rules.update_rule(p.rule_id, p.body, p.confirmed).await)
    }

    #[tool(
        description = "Delete a business rule through the authenticated, explicitly confirmed, and audited rule-management application command. This is a high-risk rule-policy mutation; clients must not automatically retry an incomplete audit result.",
        annotations(read_only_hint = false)
    )]
    async fn rules_delete(
        &self,
        Parameters(p): Parameters<RuleMutationIdParams>,
    ) -> CallToolResult {
        to_call_result(self.rules.delete_rule(p.rule_id, p.confirmed).await)
    }

    #[tool(
        description = "Create an alarm rule through the authenticated, explicitly confirmed, and audited alarm-policy application command. `body` must match the alarm CreateRuleRequest. This is a high-risk alarm-policy mutation; clients must not automatically retry an incomplete audit result.",
        annotations(read_only_hint = false)
    )]
    async fn alarms_rule_create(
        &self,
        Parameters(p): Parameters<AlarmsRuleCreateParams>,
    ) -> CallToolResult {
        to_call_result(self.alarms.create_rule(&p.body, p.confirmed).await)
    }

    #[tool(
        description = "Update an alarm rule through the authenticated, explicitly confirmed, and audited alarm-policy application command. `body` is a partial UpdateRuleRequest. This is a high-risk alarm-policy mutation; clients must not automatically retry an incomplete audit result.",
        annotations(read_only_hint = false)
    )]
    async fn alarms_rule_update(
        &self,
        Parameters(p): Parameters<AlarmsRuleUpdateParams>,
    ) -> CallToolResult {
        to_call_result(self.alarms.update_rule(p.id, &p.body, p.confirmed).await)
    }

    #[tool(
        description = "Delete an alarm rule through the authenticated, explicitly confirmed, and audited alarm-policy application command. This is a high-risk alarm-policy mutation; clients must not automatically retry an incomplete audit result.",
        annotations(read_only_hint = false)
    )]
    async fn alarms_rule_delete(
        &self,
        Parameters(p): Parameters<AlarmRuleMutationIdParams>,
    ) -> CallToolResult {
        to_call_result(self.alarms.delete_rule(p.id, p.confirmed).await)
    }

    #[tool(
        description = "Enable an alarm rule through the authenticated, explicitly confirmed, and audited alarm-policy application command. This is a high-risk alarm-policy mutation; clients must not automatically retry an incomplete audit result.",
        annotations(read_only_hint = false)
    )]
    async fn alarms_rule_enable(
        &self,
        Parameters(p): Parameters<AlarmRuleMutationIdParams>,
    ) -> CallToolResult {
        to_call_result(self.alarms.set_rule_enabled(p.id, true, p.confirmed).await)
    }

    #[tool(
        description = "Disable an alarm rule through the authenticated, explicitly confirmed, and audited alarm-policy application command. This is a high-risk alarm-policy mutation; clients must not automatically retry an incomplete audit result.",
        annotations(read_only_hint = false)
    )]
    async fn alarms_rule_disable(
        &self,
        Parameters(p): Parameters<AlarmRuleMutationIdParams>,
    ) -> CallToolResult {
        to_call_result(self.alarms.set_rule_enabled(p.id, false, p.confirmed).await)
    }

    #[tool(
        description = "Resolve an active alert through the authenticated, explicitly confirmed, and audited alert-resolution application command. This high-risk command clears an operator-visible alert indication; clients must not automatically retry an incomplete audit result.",
        annotations(read_only_hint = false)
    )]
    async fn alarms_resolve(
        &self,
        Parameters(p): Parameters<AlertResolveParams>,
    ) -> CallToolResult {
        to_call_result(self.alarms.resolve_alert(p.id, p.confirmed).await)
    }

    #[tool(
        description = "Submit a control action through the authenticated, explicitly confirmed, and audited application command. Success means the local command plane accepted it, not that the physical device executed it.",
        annotations(read_only_hint = false)
    )]
    async fn models_instances_action(
        &self,
        Parameters(p): Parameters<ModelsInstancesActionParams>,
    ) -> CallToolResult {
        to_call_result(
            self.models
                .execute_action(p.instance_id, &p.point_id, p.value, p.confirmed)
                .await,
        )
    }

    #[tool(
        description = "Change the physical C/A destination of an action route through the authenticated, explicitly confirmed, and audited application command. This is a high-risk topology mutation; success does not execute a device command, and clients must not automatically retry an incomplete audit or publication result.",
        annotations(read_only_hint = false)
    )]
    async fn routing_action_upsert(
        &self,
        Parameters(p): Parameters<RoutingActionUpsertParams>,
    ) -> CallToolResult {
        to_call_result(
            self.routing
                .mutate_action_route(
                    p.instance_id,
                    p.action_point_id,
                    RouteMutation::Upsert {
                        channel_id: p.channel_id,
                        channel_type: &p.channel_type,
                        channel_point_id: p.channel_point_id,
                        enabled: p.enabled,
                    },
                    p.expected_revision,
                    p.confirmed,
                )
                .await,
        )
    }

    #[tool(
        description = "Delete an action route through the authenticated, explicitly confirmed, and audited application command. This is a high-risk physical-topology mutation; success does not execute a device command, and clients must not automatically retry an incomplete audit or publication result.",
        annotations(read_only_hint = false)
    )]
    async fn routing_action_delete(
        &self,
        Parameters(p): Parameters<RoutingActionDeleteParams>,
    ) -> CallToolResult {
        to_call_result(
            self.routing
                .mutate_action_route(
                    p.instance_id,
                    p.action_point_id,
                    RouteMutation::Delete,
                    p.expected_revision,
                    p.confirmed,
                )
                .await,
        )
    }

    #[tool(
        description = "Enable or disable an action route through the authenticated, explicitly confirmed, and audited application command. This is a high-risk physical-topology mutation; success does not execute a device command, and clients must not automatically retry an incomplete audit or publication result.",
        annotations(read_only_hint = false)
    )]
    async fn routing_action_set_enabled(
        &self,
        Parameters(p): Parameters<RoutingActionSetEnabledParams>,
    ) -> CallToolResult {
        to_call_result(
            self.routing
                .mutate_action_route(
                    p.instance_id,
                    p.action_point_id,
                    RouteMutation::SetEnabled(p.enabled),
                    p.expected_revision,
                    p.confirmed,
                )
                .await,
        )
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for AetherMcp {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let resources = self
            .doc_resources
            .iter()
            .map(|d| {
                let mut r = Resource::new(&d.uri, crate::mcp_docs::resource_name(&d.uri))
                    .with_mime_type("text/markdown");
                if let Some(title) = crate::mcp_docs::frontmatter_field(&d.body, "title") {
                    r = r.with_title(title);
                }
                if let Some(desc) = crate::mcp_docs::frontmatter_field(&d.body, "description") {
                    r = r.with_description(desc);
                }
                r
            })
            .collect();
        Ok(ListResourcesResult::with_all_items(resources))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResult, ErrorData> {
        let doc = self
            .doc_resources
            .iter()
            .find(|d| d.uri == request.uri)
            .ok_or_else(|| {
                ErrorData::resource_not_found(format!("unknown resource: {}", request.uri), None)
            })?;
        Ok(ReadResourceResult::new(vec![
            ResourceContents::TextResourceContents {
                uri: doc.uri.to_string(),
                mime_type: Some("text/markdown".to_string()),
                text: doc.body.to_string(),
                meta: None,
            },
        ]))
    }
}

#[cfg(test)]
mod tests;
