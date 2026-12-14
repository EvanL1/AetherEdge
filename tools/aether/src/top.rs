//! Interactive TUI dashboard for real-time AetherEdge monitoring
//!
//! `aether top` — hierarchical navigation across all services:
//! ←→ switch view (Channels / Instances / Rules) | ↑↓ navigate | Enter drill | Esc back
//!
//! Drawing logic is in `top_draw.rs`.

use anyhow::{Context, Result};
use crossterm::ExecutableCommand;
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::widgets::TableState;
use reqwest::Client;
use serde_json::Value;
use std::io;
use std::time::{Duration, Instant};

// ─── Data Model (pub(crate) for top_draw access) ────────────────────────────

pub(crate) struct ChannelInfo {
    pub id: u32,
    pub name: String,
    pub protocol: String,
    pub connected: bool,
    pub error_count: u64,
    pub read_count: u64,
    pub point_count: usize,
    pub address: String,
}

pub(crate) struct PointRow {
    pub point_id: u32,
    pub name: String,
    pub value: f64,
    pub unit: String,
    /// Millisecond epoch timestamp of last update (0 = unknown)
    pub ts_ms: u64,
}

pub(crate) struct InstanceInfo {
    pub id: u32,
    pub name: String,
    pub product: String,
}

pub(crate) struct InstPointRow {
    pub point_id: u32,
    pub kind: &'static str,
    pub name: String,
    pub value: f64,
    pub unit: String,
    /// Routing source/target, e.g. "Ch1:T.1" or "Ch1:C.3"
    pub routing: String,
    /// Millisecond epoch timestamp of last update (0 = unknown)
    pub ts_ms: u64,
}

pub(crate) struct RuleInfo {
    pub id: i64,
    pub name: String,
    pub enabled: bool,
    pub description: String,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum View {
    Channels,
    Instances,
    Rules,
}

impl View {
    pub const ALL: [View; 3] = [View::Channels, View::Instances, View::Rules];

    pub fn index(self) -> usize {
        match self {
            View::Channels => 0,
            View::Instances => 1,
            View::Rules => 2,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            View::Channels => "Channels",
            View::Instances => "Instances",
            View::Rules => "Rules",
        }
    }

    fn next(self) -> Self {
        View::ALL[(self.index() + 1) % View::ALL.len()]
    }

    fn prev(self) -> Self {
        View::ALL[(self.index() + View::ALL.len() - 1) % View::ALL.len()]
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Depth {
    List,
    Detail,
}

pub(crate) struct TopState {
    pub view: View,
    pub depth: Depth,
    pub channels: Vec<ChannelInfo>,
    pub ch_table: TableState,
    pub points: Vec<PointRow>,
    pub pt_table: TableState,
    pub hide_zero: bool,
    pub instances: Vec<InstanceInfo>,
    pub inst_table: TableState,
    pub inst_points: Vec<InstPointRow>,
    pub inst_pt_table: TableState,
    pub rules: Vec<RuleInfo>,
    pub rule_table: TableState,
    pub host_display: String,
    pub error_msg: Option<String>,
    pub shm_ok: bool,
}

impl TopState {
    fn new(host_display: String) -> Self {
        Self {
            view: View::Channels,
            depth: Depth::List,
            channels: Vec::new(),
            ch_table: TableState::default(),
            points: Vec::new(),
            pt_table: TableState::default(),
            hide_zero: false,
            instances: Vec::new(),
            inst_table: TableState::default(),
            inst_points: Vec::new(),
            inst_pt_table: TableState::default(),
            rules: Vec::new(),
            rule_table: TableState::default(),
            host_display,
            error_msg: None,
            shm_ok: false,
        }
    }

    fn active_table(&mut self) -> &mut TableState {
        if self.depth == Depth::Detail {
            return match self.view {
                View::Channels => &mut self.pt_table,
                View::Instances => &mut self.inst_pt_table,
                View::Rules => &mut self.rule_table,
            };
        }
        match self.view {
            View::Channels => &mut self.ch_table,
            View::Instances => &mut self.inst_table,
            View::Rules => &mut self.rule_table,
        }
    }

    fn active_len(&self) -> usize {
        if self.depth == Depth::Detail {
            return match self.view {
                View::Channels => self.visible_points().len(),
                View::Instances => self.inst_points.len(),
                View::Rules => self.rules.len(),
            };
        }
        match self.view {
            View::Channels => self.channels.len(),
            View::Instances => self.instances.len(),
            View::Rules => self.rules.len(),
        }
    }

    fn move_up(&mut self) {
        let tbl = self.active_table();
        let i = tbl.selected().unwrap_or(0);
        if i > 0 {
            tbl.select(Some(i - 1));
        }
    }

    fn move_down(&mut self) {
        let max = self.active_len().saturating_sub(1);
        let tbl = self.active_table();
        let i = tbl.selected().unwrap_or(0);
        if i < max {
            tbl.select(Some(i + 1));
        }
    }

    fn selected_ch_id(&self) -> Option<u32> {
        self.ch_table
            .selected()
            .and_then(|i| self.channels.get(i))
            .map(|ch| ch.id)
    }

    fn selected_inst_id(&self) -> Option<u32> {
        self.inst_table
            .selected()
            .and_then(|i| self.instances.get(i))
            .map(|inst| inst.id)
    }

    pub fn visible_points(&self) -> Vec<&PointRow> {
        self.points
            .iter()
            // hide_zero hides only real zero readings. NaN (rendered "—",
            // meaning "no data fetched") satisfies `value != 0.0` because
            // NaN ≠ 0.0 in IEEE-754, so missing-data rows stay visible.
            // Don't conflate "device returned zero" with "device offline".
            .filter(|p| !self.hide_zero || p.value != 0.0)
            .collect()
    }
}

// ─── Entry Point ────────────────────────────────────────────────────────────

pub async fn run_top(io_url: &str, automation_url: &str) -> Result<()> {
    let client = crate::gateway_client::builder(io_url)?
        .timeout(Duration::from_secs(5))
        .build()?;
    let url = reqwest::Url::parse(io_url)?;
    let mut state = TopState::new(url.host_str().unwrap_or("localhost").to_owned());

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    let result = async {
        stdout.execute(EnterAlternateScreen)?;
        let mut terminal = Terminal::new(CrosstermBackend::new(&mut stdout))?;
        let mut refresh_at = Instant::now();
        loop {
            if Instant::now() >= refresh_at {
                state.error_msg = refresh(&client, io_url, automation_url, &mut state)
                    .await
                    .err()
                    .map(|err| err.to_string());
                refresh_at = Instant::now() + Duration::from_secs(1);
            }
            terminal.draw(|f| crate::top_draw::draw_ui(f, &state))?;

            let wait = refresh_at.saturating_duration_since(Instant::now());
            if tokio::task::block_in_place(|| event::poll(wait))?
                && let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                if key.code == KeyCode::Char('q') {
                    return Ok(());
                }
                let previous = (state.view, state.depth);
                handle_key(key.code, &mut state);
                if previous != (state.view, state.depth) || key.code == KeyCode::Char('r') {
                    refresh_at = Instant::now();
                }
            }
        }
    }
    .await;
    disable_raw_mode()?;
    stdout.execute(LeaveAlternateScreen)?;
    result
}

fn handle_key(code: KeyCode, state: &mut TopState) {
    use KeyCode::{BackTab, Char, Down, Enter, Esc, Left, Right, Tab, Up};
    match code {
        Esc | Left if state.depth == Depth::Detail => state.depth = Depth::List,
        Left | BackTab => {
            state.view = state.view.prev();
            state.depth = Depth::List;
        },
        Right if state.depth == Depth::Detail => {},
        Right | Tab => {
            state.view = state.view.next();
            state.depth = Depth::List;
        },
        Enter
            if state.depth == Depth::List
                && state.view != View::Rules
                && state.active_len() != 0
                && state.error_msg.is_none() =>
        {
            state.depth = Depth::Detail;
            state.active_table().select(Some(0));
        },
        Up | Char('k') => state.move_up(),
        Down | Char('j') => state.move_down(),
        Char('z') => state.hide_zero = !state.hide_zero,
        Char(n @ '1'..='3') => {
            state.view = View::ALL[n as usize - '1' as usize];
            state.depth = Depth::List;
        },
        _ => {},
    }
}

// Keep the selected parent fixed while viewing its points, even if the list reorders.
async fn refresh(client: &Client, io: &str, automation: &str, state: &mut TopState) -> Result<()> {
    match (state.view, state.depth) {
        (View::Channels, Depth::List) => {
            state.channels = fetch_channels(client, io).await?;
            clamp_select(&mut state.ch_table, state.channels.len());
        },
        (View::Instances, Depth::List) => {
            state.instances = fetch_instances(client, automation).await?;
            clamp_select(&mut state.inst_table, state.instances.len());
        },
        (View::Rules, _) => {
            state.rules = fetch_rules(client, automation).await?;
            clamp_select(&mut state.rule_table, state.rules.len());
        },
        (View::Channels, Depth::Detail) => {
            let id = state.selected_ch_id().context("No channel selected")?;
            (state.points, state.shm_ok) = load_points(client, io, id).await?;
            let visible = state.visible_points().len();
            clamp_select(&mut state.pt_table, visible);
        },
        (View::Instances, Depth::Detail) => {
            let id = state.selected_inst_id().context("No instance selected")?;
            (state.inst_points, state.shm_ok) = fetch_inst_points(client, automation, id).await?;
            clamp_select(&mut state.inst_pt_table, state.inst_points.len());
        },
    }
    Ok(())
}

fn clamp_select(table: &mut TableState, len: usize) {
    let selected = table.selected().unwrap_or_default();
    table.select(len.checked_sub(1).map(|last| selected.min(last)));
}

async fn get_data(client: &Client, url: &str) -> Result<Value> {
    let token = crate::transport_security::access_token_from_env();
    let request = crate::transport_security::apply_auth(url, token.as_deref(), client.get(url))?;
    let mut json: Value = request.send().await?.error_for_status()?.json().await?;
    json.get_mut("data")
        .map(Value::take)
        .context("Missing API response data")
}

async fn fetch_channels(client: &Client, base: &str) -> Result<Vec<ChannelInfo>> {
    let url = format!("{base}/api/channels");
    let data = get_data(client, &url).await?;
    let list = data["list"].as_array().context("Missing channel list")?;
    let mut channels = Vec::with_capacity(list.len());
    for ch in list {
        let id = ch["id"].as_u64().unwrap_or_default() as u32;
        if id == 0 {
            continue;
        }
        // Disabled channels have a configuration but no runtime diagnostics.
        let status = if ch["enabled"] == false {
            Value::Null
        } else {
            get_data(client, &format!("{url}/{id}/status"))
                .await
                .unwrap_or_default()
        };
        let stats = &status["statistics"];
        let extra = &stats["extra"];
        channels.push(ChannelInfo {
            id,
            name: ch["name"].as_str().unwrap_or_default().into(),
            protocol: ch["protocol"].as_str().unwrap_or_default().into(),
            connected: status["connected"]
                .as_bool()
                .or_else(|| ch["connected"].as_bool())
                .unwrap_or_default(),
            error_count: stats["error_count"].as_u64().unwrap_or_default(),
            read_count: stats["read_count"].as_u64().unwrap_or_default(),
            point_count: extra["points"].as_u64().unwrap_or_default() as usize,
            address: extra["address"].as_str().unwrap_or_default().into(),
        });
    }
    channels.sort_by_key(|c| c.id);
    Ok(channels)
}

async fn load_points(client: &Client, base: &str, id: u32) -> Result<(Vec<PointRow>, bool)> {
    let url = format!("{base}/api/channels/{id}");
    let data = get_data(client, &format!("{url}/points?type=T")).await?;
    let defs = data["telemetry"]
        .as_array()
        .context("Missing telemetry list")?;
    let mut rows = Vec::with_capacity(defs.len());
    let mut reachable = defs.is_empty();
    for p in defs {
        let point_id = p["point_id"].as_u64().unwrap_or_default() as u32;
        let sample = get_data(client, &format!("{url}/T/{point_id}")).await;
        reachable |= sample.is_ok();
        let (value, ts_ms) = sample
            .as_ref()
            .ok()
            .and_then(parse_live_sample)
            .unwrap_or((f64::NAN, 0));
        rows.push(PointRow {
            point_id,
            value,
            ts_ms,
            name: p["signal_name"].as_str().unwrap_or_default().into(),
            unit: p["unit"].as_str().unwrap_or_default().into(),
        });
    }
    Ok((rows, reachable))
}

async fn fetch_instances(client: &Client, base: &str) -> Result<Vec<InstanceInfo>> {
    let data = get_data(client, &format!("{base}/api/instances")).await?;
    let list = data["list"].as_array().context("Missing instance list")?;
    Ok(list
        .iter()
        .map(|i| InstanceInfo {
            id: i["instance_id"].as_u64().unwrap_or_default() as u32,
            name: i["instance_name"].as_str().unwrap_or_default().into(),
            product: i["product_name"].as_str().unwrap_or_default().into(),
        })
        .collect())
}

async fn fetch_rules(client: &Client, base: &str) -> Result<Vec<RuleInfo>> {
    let data = get_data(client, &format!("{base}/api/rules")).await?;
    let list = data["list"].as_array().context("Missing rule list")?;
    Ok(list
        .iter()
        .map(|r| RuleInfo {
            id: r["id"].as_i64().unwrap_or_default(),
            name: r["name"].as_str().unwrap_or_default().into(),
            enabled: r["enabled"].as_bool().unwrap_or_default(),
            description: r["description"].as_str().unwrap_or_default().into(),
        })
        .collect())
}

async fn fetch_inst_points(
    client: &Client,
    base: &str,
    id: u32,
) -> Result<(Vec<InstPointRow>, bool)> {
    let url = format!("{base}/api/instances/{id}");
    let data = get_data(client, &format!("{url}/points")).await?;
    let live = get_data(client, &format!("{url}/data")).await;
    let reachable = live.is_ok();
    let live = live.unwrap_or_default();
    let mut rows = Vec::new();
    for (group, id_key, kind, arrow) in [
        ("measurements", "measurement_id", "M", "←"),
        ("actions", "action_id", "A", "→"),
    ] {
        let Some(defs) = data[group].as_array() else {
            continue;
        };
        for p in defs {
            let point_id = p[id_key].as_u64().unwrap_or_default() as u32;
            let (value, ts_ms) =
                parse_live_sample(&live[group][point_id.to_string()]).unwrap_or((f64::NAN, 0));
            rows.push(InstPointRow {
                point_id,
                kind,
                value,
                ts_ms,
                name: p["name"].as_str().unwrap_or_default().into(),
                unit: p["unit"].as_str().unwrap_or_default().into(),
                routing: format_routing(p, arrow),
            });
        }
    }
    Ok((rows, reachable))
}

/// Format routing info from point JSON: "← Ch1:T.5" or "→ Ch1:C.3"
fn format_routing(point: &Value, arrow: &str) -> String {
    let r = match point.get("routing") {
        Some(v) if !v.is_null() => v,
        _ => return String::new(),
    };
    let ch_id = r["channel_id"].as_u64().unwrap_or(0);
    let ch_type = r["channel_type"].as_str().unwrap_or("?");
    let pt_id = r["channel_point_id"].as_u64().unwrap_or(0);
    if ch_id == 0 {
        return String::new();
    }
    format!("{arrow} Ch{ch_id}:{ch_type}.{pt_id}")
}

/// Current time in milliseconds (for staleness comparison)
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Format a millisecond epoch timestamp as HH:MM:SS local time
pub(crate) fn format_time(ts_ms: u64) -> String {
    if ts_ms == 0 {
        return "-".to_string();
    }
    use chrono::{Local, TimeZone};
    let secs = (ts_ms / 1000) as i64;
    match Local.timestamp_opt(secs, 0) {
        chrono::LocalResult::Single(dt) => {
            let today = Local::now().date_naive();
            if dt.date_naive() == today {
                dt.format("%H:%M:%S").to_string()
            } else {
                dt.format("%m-%d %H:%M:%S").to_string()
            }
        },
        _ => "-".to_string(),
    }
}

/// Is this timestamp stale (older than threshold)?
pub(crate) fn is_stale(ts_ms: u64, threshold_s: u64) -> bool {
    if ts_ms == 0 {
        return true;
    }
    now_ms().saturating_sub(ts_ms) / 1000 > threshold_s
}

fn parse_live_sample(sample: &Value) -> Option<(f64, u64)> {
    let value = sample.get("value").and_then(|value| {
        value
            .as_f64()
            .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
    })?;
    if !value.is_finite() {
        return None;
    }
    let timestamp = sample
        .get("timestamp_ms")
        .or_else(|| sample.get("timestamp"))
        .and_then(|timestamp| {
            timestamp
                .as_u64()
                .or_else(|| timestamp.as_str().and_then(|value| value.parse().ok()))
        })
        .unwrap_or(0);
    Some((value, timestamp))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

    #[tokio::test]
    async fn refreshing_a_list_only_reads_the_visible_view() -> Result<()> {
        let api = MockServer::start().await;
        Mock::given(path("/api/instances"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data":{"list":[{"instance_id":7,"instance_name":"pump"}]}
            })))
            .expect(1)
            .mount(&api)
            .await;
        let mut state = TopState::new("localhost".into());
        handle_key(KeyCode::Tab, &mut state);
        refresh(&Client::new(), &api.uri(), &api.uri(), &mut state).await?;
        assert_eq!(state.selected_inst_id(), Some(7));
        assert_eq!(api.received_requests().await.unwrap_or_default().len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn refused_list_is_an_error_instead_of_an_empty_view() -> Result<()> {
        let api = MockServer::start().await;
        Mock::given(path("/api/rules"))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({})))
            .mount(&api)
            .await;
        assert!(fetch_rules(&Client::new(), &api.uri()).await.is_err());
        Ok(())
    }

    #[test]
    fn parses_shm_samples_from_channel_and_instance_apis() {
        let channel = serde_json::json!({
            "value": "12.5",
            "timestamp": "1729000815000",
            "source": "shm"
        });
        let instance = serde_json::json!({
            "value": 7.25,
            "timestamp_ms": 1729000816000_u64
        });

        assert_eq!(parse_live_sample(&channel), Some((12.5, 1729000815000)));
        assert_eq!(parse_live_sample(&instance), Some((7.25, 1729000816000)));
        assert_eq!(parse_live_sample(&serde_json::json!({"value": null})), None);
    }
}
