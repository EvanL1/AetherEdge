use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct AlarmsListParams {
    /// Filter by channel ID
    pub(super) channel: Option<i64>,
    /// Filter by warning level (1=low, 2=medium, 3=high)
    pub(super) level: Option<i64>,
    /// Keyword search across rule name, channel, point
    pub(super) keyword: Option<String>,
    /// Page number (1-based)
    #[serde(default = "default_page")]
    pub(super) page: i64,
    /// Page size
    #[serde(default = "default_size")]
    pub(super) size: i64,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct AlarmsGetParams {
    /// Alert ID
    pub(super) id: i64,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct AlarmsRulesListParams {
    /// Filter by channel ID
    pub(super) channel: Option<i64>,
    /// Filter by enabled/disabled state
    pub(super) enabled: Option<bool>,
    /// Filter by warning level (1=low, 2=medium, 3=high)
    pub(super) level: Option<i64>,
    /// Keyword search across rule name, channel, point
    pub(super) keyword: Option<String>,
    /// Page number (1-based)
    #[serde(default = "default_page")]
    pub(super) page: i64,
    /// Page size
    #[serde(default = "default_size")]
    pub(super) size: i64,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct AlarmsRuleGetParams {
    /// Alarm rule ID
    pub(super) id: i64,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct AlarmsEventsParams {
    /// Filter by alarm rule ID
    pub(super) rule: Option<i64>,
    /// Filter by event type: "trigger" (alarm raised) or "recovery" (alarm cleared)
    pub(super) event_type: Option<String>,
    /// Filter by warning level (1=low, 2=medium, 3=high)
    pub(super) level: Option<i64>,
    /// Keyword search across rule name, channel, point
    pub(super) keyword: Option<String>,
    /// Page number (1-based)
    #[serde(default = "default_page")]
    pub(super) page: i64,
    /// Page size
    #[serde(default = "default_size")]
    pub(super) size: i64,
}

fn default_page() -> i64 {
    1
}
fn default_size() -> i64 {
    50
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct ChannelIdParams {
    /// Channel ID
    pub(super) channel_id: u32,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct ChannelsPointsParams {
    /// Channel ID
    pub(super) channel_id: u32,
    /// Optional point-type filter: T | S | C | A
    pub(super) point_type: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct ChannelsPointsMappingParams {
    /// Channel ID
    pub(super) channel_id: u32,
    /// Point type: T | S | C | A
    pub(super) point_type: String,
    /// Point ID
    pub(super) point_id: u32,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct RuleIdParams {
    /// Rule ID
    pub(super) rule_id: i64,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct RuleMutationIdParams {
    /// Rule ID
    pub(super) rule_id: i64,
    /// Explicitly confirms this high-risk rule-policy mutation.
    pub(super) confirmed: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct AlarmRuleMutationIdParams {
    /// Alarm rule ID
    pub(super) id: i64,
    /// Explicitly confirms this high-risk alarm-policy mutation.
    pub(super) confirmed: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct AlertResolveParams {
    /// Active alert ID
    pub(super) id: i64,
    /// Explicitly confirms that the active alert indication may be cleared.
    pub(super) confirmed: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct HistoryQueryParams {
    /// Logical key identifying the series, e.g. "io:1001:T"
    pub(super) series_key: String,
    /// Point ID within that series
    pub(super) point_id: String,
    /// Start of the time range (RFC3339); omit for no lower bound
    pub(super) from: Option<String>,
    /// End of the time range (RFC3339); omit for "now"
    pub(super) to: Option<String>,
    /// Page number (1-based)
    #[serde(default = "default_page")]
    pub(super) page: i64,
    /// Page size
    #[serde(default = "default_size")]
    pub(super) size: i64,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct HistoryLatestParams {
    /// Logical key identifying the series, e.g. "io:1001:T"
    pub(super) series_key: String,
    /// Point ID within that series
    pub(super) point_id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct ModelsInstancesParams {
    /// Filter by product type, e.g. "ESS", "Battery"
    pub(super) product: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct TemplatesListParams {
    /// Filter by protocol, e.g. "modbus"
    pub(super) protocol: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct ChannelsCreateParams {
    /// Channel name
    pub(super) name: String,
    /// Protocol identifier, e.g. "modbus", "iec104"
    pub(super) protocol: String,
    /// Protocol-specific connection parameters (shape depends on `protocol`)
    pub(super) parameters: Value,
    /// Optional description
    pub(super) description: Option<String>,
    /// Explicit channel ID; omit to auto-assign
    pub(super) id: Option<u32>,
    /// Whether the channel starts enabled. Defaults to false so creation is inert.
    #[serde(default)]
    #[schemars(default)]
    pub(super) enabled: bool,
    /// Explicitly confirms this high-risk channel commissioning mutation.
    pub(super) confirmed: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct ChannelsUpdateParams {
    /// Channel ID
    pub(super) channel_id: u32,
    /// Partial update body -- only fields present are changed
    pub(super) body: Value,
    /// Required desired-state compare-and-set revision from the latest channel read (minimum 1)
    #[schemars(range(min = 1))]
    pub(super) expected_revision: u64,
    /// Explicitly confirms this high-risk channel commissioning mutation.
    pub(super) confirmed: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct ChannelMutationIdParams {
    /// Channel ID
    pub(super) channel_id: u32,
    /// Required desired-state compare-and-set revision from the latest channel read (minimum 1)
    #[schemars(range(min = 1))]
    pub(super) expected_revision: u64,
    /// Explicitly confirms this high-risk channel commissioning mutation.
    pub(super) confirmed: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct ChannelsReconcileParams {
    /// Explicitly confirms this high-risk, non-idempotent runtime reconciliation.
    pub(super) confirmed: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct RulesCreateParams {
    /// Rule name
    pub(super) name: String,
    /// Optional description
    pub(super) description: Option<String>,
    /// Explicitly confirms this high-risk rule-policy mutation.
    pub(super) confirmed: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct RulesUpdateParams {
    /// Rule ID
    pub(super) rule_id: i64,
    /// Partial update body -- only fields present are changed
    pub(super) body: Value,
    /// Explicitly confirms this high-risk rule-policy mutation.
    pub(super) confirmed: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct RulesExecuteParams {
    /// Rule ID
    pub(super) rule_id: i64,
    /// Explicitly confirms that the rule may dispatch real device commands.
    pub(super) confirmed: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct AlarmsRuleCreateParams {
    /// Full CreateRuleRequest body: service_type, channel_id, data_type,
    /// point_id, rule_name, operator, value, and optionally warning_level,
    /// enabled, description
    pub(super) body: Value,
    /// Explicitly confirms this high-risk alarm-policy mutation.
    pub(super) confirmed: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct AlarmsRuleUpdateParams {
    /// Alarm rule ID
    pub(super) id: i64,
    /// Partial UpdateRuleRequest body -- only fields present are changed
    pub(super) body: Value,
    /// Explicitly confirms this high-risk alarm-policy mutation.
    pub(super) confirmed: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct ModelsInstancesActionParams {
    /// Instance ID
    pub(super) instance_id: u32,
    /// Numeric action point ID encoded as a string (for example, "1")
    pub(super) point_id: String,
    /// Value to write
    pub(super) value: f64,
    /// Explicitly confirms this high-risk device command.
    pub(super) confirmed: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct RoutingActionUpsertParams {
    /// Instance that owns the logical action point.
    pub(super) instance_id: u32,
    /// Logical action-point ID within the instance model.
    pub(super) action_point_id: u32,
    /// Physical destination channel.
    pub(super) channel_id: u32,
    /// Physical command-owned point type: C or A.
    pub(super) channel_type: String,
    /// Physical destination point ID within the channel.
    pub(super) channel_point_id: u32,
    /// Whether the new route participates in command dispatch.
    #[serde(default = "default_routing_enabled")]
    pub(super) enabled: bool,
    /// Current shared logical-routing revision from the latest routing query.
    #[schemars(range(min = 1))]
    pub(super) expected_revision: u64,
    /// Explicitly confirms this high-risk physical topology change.
    pub(super) confirmed: bool,
}

const fn default_routing_enabled() -> bool {
    true
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct RoutingActionDeleteParams {
    /// Instance that owns the logical action point.
    pub(super) instance_id: u32,
    /// Logical action-point ID within the instance model.
    pub(super) action_point_id: u32,
    /// Current shared logical-routing revision from the latest routing query.
    #[schemars(range(min = 1))]
    pub(super) expected_revision: u64,
    /// Explicitly confirms this high-risk physical topology change.
    pub(super) confirmed: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(super) struct RoutingActionSetEnabledParams {
    /// Instance that owns the logical action point.
    pub(super) instance_id: u32,
    /// Logical action-point ID within the instance model.
    pub(super) action_point_id: u32,
    /// Whether the route participates in command dispatch.
    pub(super) enabled: bool,
    /// Current shared logical-routing revision from the latest routing query.
    #[schemars(range(min = 1))]
    pub(super) expected_revision: u64,
    /// Explicitly confirms this high-risk physical topology change.
    pub(super) confirmed: bool,
}
