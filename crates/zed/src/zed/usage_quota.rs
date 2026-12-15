//! Read-only account quotas from Codex ACP and Antigravity. Never starts an agent turn.
use serde_json::Value;
#[cfg(test)]
use serde_json::json;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug)]
pub struct Quota {
    pub minutes: u64,
    pub remaining: f64,
    pub resets_at: Option<u64>,
}

pub fn parse_limits(value: &Value) -> Vec<Quota> {
    let Some(pools) = value["pools"].as_array() else { return Vec::new(); };
    let Some(pool) = pools.iter().find(|pool| pool["poolId"].as_str() == Some("codex")) else {
        return Vec::new();
    };
    let Some(meters) = pool["meters"].as_array() else { return Vec::new(); };
    let mut quotas: Vec<_> = meters.iter().filter_map(|meter| {
        let minutes = match meter["window"].as_str()? {
            "PT5H" => 300,
            "P7D" => 10080,
            _ => return None,
        };
        let used = meter["usedPercent"].as_f64()?;
        if !used.is_finite() || !(0.0..=100.0).contains(&used) { return None; }
        let resets_at = meter["resetsAt"].as_str()
            .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
            .and_then(|time| u64::try_from(time.timestamp()).ok());
        Some(Quota { minutes, remaining: 100.0 - used, resets_at })
    }).collect();
    quotas.sort_by_key(|quota| quota.minutes);
    quotas
}

impl Quota {
    pub fn label(&self) -> String {
        let window = match self.minutes {
            300 => "5h".to_owned(),
            10080 => "7d".to_owned(),
            n => format!("{n}m"),
        };
        let percent = if self.remaining > 0.0 && self.remaining < 1.0 {
            format!("{:.2}", self.remaining)
        } else {
            format!("{:.0}", self.remaining)
        };
        format!("{window}: {percent}%")
    }

    pub fn detail(&self) -> String {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        match self.resets_at {
            Some(reset) => {
                let left = reset.saturating_sub(now);
                if reset <= now {
                    format!("{} · reported reset passed; refresh required", self.label())
                } else {
                    format!("{} · resets in {}h {}m", self.label(), left / 3600, (left % 3600) / 60)
                }
            }
            None => self.label(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct UsageGroup {
    name: String,
    quotas: Vec<Quota>,
}

pub fn parse_antigravity(value: &Value) -> Result<Vec<UsageGroup>, String> {
    if value["status"].as_str() != Some("SUCCESS") {
        return Err("Antigravity rejected usage request".into());
    }
    let groups = value["command"]["data"]["groups"].as_array()
        .ok_or("Antigravity returned no quota groups")?;
    let result: Vec<_> = groups.iter().filter_map(|group| {
        let name = group["name"].as_str()?.to_owned();
        let mut quotas: Vec<_> = group["buckets"].as_array()?.iter().filter_map(|bucket| {
            let minutes = match bucket["window"].as_str()? {
                "5h" => 300,
                "weekly" => 10080,
                _ => return None,
            };
            let fraction = bucket["remaining_fraction"].as_f64()?;
            if !fraction.is_finite() || !(0.0..=1.0).contains(&fraction) { return None; }
            let resets_at = bucket["reset_time"].as_str()
                .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
                .and_then(|time| u64::try_from(time.timestamp()).ok());
            Some(Quota { minutes, remaining: fraction * 100.0, resets_at })
        }).collect();
        quotas.sort_by_key(|quota| quota.minutes);
        if quotas.is_empty() { return None; }
        Some(UsageGroup { name, quotas })
    }).collect();
    if result.is_empty() { Err("Antigravity returned no quota windows".into()) } else { Ok(result) }
}

pub fn read_antigravity() -> Result<Vec<UsageGroup>, String> {
    let binary = std::env::var_os("ZED_USAGE_AGY_BIN").unwrap_or_else(|| "agy".into());
    let mut child = Command::new(binary).args(["usage", "--json"])
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null())
        .spawn().map_err(|_| "Antigravity CLI unavailable".to_owned())?;
    let result = (|| {
        let mut output = child.stdout.take().ok_or("Missing Antigravity stdout")?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut data = Vec::new();
            let result = output.by_ref().take(1024 * 1024).read_to_end(&mut data).map(|_| data);
            let _ = tx.send(result);
        });
        let data = rx.recv_timeout(Duration::from_secs(10))
            .map_err(|_| "Antigravity quota request timed out".to_owned())?
            .map_err(|_| "Could not read Antigravity output".to_owned())?;
        let value: Value = serde_json::from_slice(&data).map_err(|_| "Invalid Antigravity usage JSON".to_owned())?;
        parse_antigravity(&value)
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_windows_by_duration() {
        let q = parse_limits(&json!({"pools":[{"poolId":"codex","meters":[{"usedPercent":22,"window":"PT5H","resetsAt":"2026-12-20T11:04:06Z"},{"usedPercent":58,"window":"P7D"}]}]}));
        assert_eq!(q[0].label(), "5h: 78%");
        assert_eq!(q[1].label(), "7d: 42%");
    }
    #[test]
    fn antigravity_groups_and_fractional_quota() {
        let value = json!({"status":"SUCCESS","command":{"data":{"groups":[
            {"name":"Gemini Models","buckets":[
                {"window":"weekly","remaining_fraction":0.0026565499138087034,"reset_time":"2026-12-20T11:04:06Z"},
                {"window":"5h","remaining_fraction":1,"reset_time":"2026-12-15T14:24:44Z"}]},
            {"name":"Claude and GPT models","buckets":[{"window":"weekly","remaining_fraction":1},{"window":"5h","remaining_fraction":1}]}
        ]}}});
        let groups = parse_antigravity(&value).unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].quotas[0].label(), "5h: 100%");
        assert_eq!(groups[0].quotas[1].label(), "7d: 0.27%");
        assert!(groups[0].quotas[1].resets_at.is_some());
        assert_eq!(groups[1].quotas[1].resets_at, None);
    }
    #[test]
    fn keeps_last_codex_snapshot_after_disconnect_and_recovers() {
        let mut snapshot = CodexSnapshot::default();
        snapshot.apply(Ok(vec![Quota { minutes: 300, remaining: 78.0, resets_at: None }]));
        let timestamp = snapshot.last_updated;
        snapshot.apply(Err("Open a Codex ACP thread to connect".into()));
        assert_eq!(snapshot.label(), "Codex 5h: 78% (cached)");
        assert_eq!(snapshot.last_updated, timestamp);
        assert!(snapshot.details().contains("Last successful fetch"));
        snapshot.apply(Ok(vec![Quota { minutes: 300, remaining: 65.0, resets_at: None }]));
        assert_eq!(snapshot.label(), "Codex 5h: 65%");
    }

    #[test]
    fn missing_or_invalid_is_not_full_quota() {
        assert!(parse_limits(&json!({"pools":[{"poolId":"codex","meters":[{"usedPercent":101,"window":"PT5H"}]}]})).is_empty());
    }
}

use gpui::{App, Context, IntoElement, Render, SharedString, Task, WeakEntity, Window};
use ui::{Button, Tooltip, prelude::*};
use workspace::{HideStatusItem, ItemHandle, StatusItemView, Workspace};

// Keep the last successful observation independently of the selected ACP thread.
#[derive(Default)]
struct CodexSnapshot {
    quotas: Vec<Quota>,
    last_updated: Option<SystemTime>,
    error: Option<String>,
}

impl CodexSnapshot {
    fn apply(&mut self, result: Result<Vec<Quota>, String>) {
        match result {
            Ok(quotas) => {
                self.quotas = quotas;
                self.last_updated = Some(SystemTime::now());
                self.error = None;
            }
            Err(error) => {
                // A disconnected or temporarily unavailable agent does not mean
                // the previous quota vanished. Never invent a refreshed balance.
                self.error = Some(error);
            }
        }
    }

    fn label(&self) -> String {
        if self.quotas.is_empty() {
            return if self.error.is_some() { "Codex: unavailable".into() } else { "Codex: …".into() };
        }
        let expired = self.quotas.iter().any(|q| q.resets_at.is_some_and(|reset| {
            reset <= SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
        }));
        format!("Codex {}{}", self.quotas.iter().map(Quota::label).collect::<Vec<_>>().join(" · "),
            if self.error.is_some() || expired { " (cached)" } else { "" })
    }

    fn details(&self) -> String {
        let age = self.last_updated.and_then(|time| time.elapsed().ok()).map(|age| {
            format!("\nLast successful fetch: {}m {}s ago", age.as_secs() / 60, age.as_secs() % 60)
        }).unwrap_or_default();
        let error = self.error.as_ref().map(|error| format!("\n{error}\nShowing last known values if available.")).unwrap_or_default();
        format!("{}{}{}\nClick to refresh",
            self.quotas.iter().map(Quota::detail).collect::<Vec<_>>().join("\n"), age, error)
    }
}

pub struct UsageIndicator {
    workspace: WeakEntity<Workspace>,
    codex: CodexSnapshot,
    agy_groups: Vec<UsageGroup>,
    agy_error: Option<String>,
    refreshing: bool,
    _poll: Task<()>,
}

impl UsageIndicator {
    pub fn new(workspace: WeakEntity<Workspace>, cx: &mut Context<Self>) -> Self {
        let poll = Self::poll(workspace.clone(), cx);
        Self { workspace, codex: CodexSnapshot::default(), agy_groups: Vec::new(), agy_error: None, refreshing: true, _poll: poll }
    }

    fn poll(workspace: WeakEntity<Workspace>, cx: &mut Context<Self>) -> Task<()> {
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            loop {
                if this.update(cx, |this, _| { this.refreshing = true; }).is_err() { break; }
                let request = workspace.update(cx, |workspace, cx| {
                    let panel = workspace.panel::<agent_ui::AgentPanel>(cx)?;
                    let connections = panel.read(cx).connection_store().read(cx).active_acp_connections(cx);
                    let codex = connections.into_iter().find(|entry| {
                        entry.agent_id.0.to_ascii_lowercase().contains("codex")
                    })?;
                    Some(codex.connection.account_quota(cx))
                }).ok().flatten();
                let result = if let Some(request) = request {
                    match futures::future::select(request, executor.timer(Duration::from_secs(10))).await {
                        futures::future::Either::Left((Ok(value), _)) => {
                            let quotas = parse_limits(&value);
                            if quotas.is_empty() { Err("Codex ACP returned no quota windows".to_owned()) } else { Ok(quotas) }
                        }
                        futures::future::Either::Left((Err(error), _)) => Err(error.to_string()),
                        futures::future::Either::Right(_) => Err("Codex ACP quota request timed out".to_owned()),
                    }
                } else {
                    Err("Open a Codex ACP thread to connect".to_owned())
                };
                let agy = executor.spawn(async { read_antigravity() }).await;
                if this.update(cx, |this, cx| {
                    this.apply(result);
                    match agy {
                        Ok(groups) => { this.agy_groups = groups; this.agy_error = None; }
                        Err(error) => { this.agy_error = Some(error); }
                    }
                    cx.notify();
                }).is_err() { break; }
                executor.timer(Duration::from_secs(60)).await;
                if this.update(cx, |_, _| {}).is_err() { break; }
            }
        })
    }

    fn apply(&mut self, result: Result<Vec<Quota>, String>) {
        self.codex.apply(result);
        self.refreshing = false;
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.refreshing { return; }
        self.refreshing = true;
        self._poll = Self::poll(self.workspace.clone(), cx);
        cx.notify();
    }
}

impl Render for UsageIndicator {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let label = self.codex.label();
        let details: SharedString = self.codex.details().into();
        let agy_label = if self.agy_groups.is_empty() {
            if self.agy_error.is_some() { "AGY: unavailable".to_owned() } else { "AGY: …".to_owned() }
        } else {
            let groups = self.agy_groups.iter().map(|group| {
                let name = match group.name.as_str() {
                    "Gemini Models" => "Gemini",
                    "Claude and GPT models" => "Claude/GPT",
                    other => other,
                };
                format!("{name} {}", group.quotas.iter().map(Quota::label).collect::<Vec<_>>().join(" · "))
            }).collect::<Vec<_>>().join(" | ");
            format!("AGY {groups}{}", if self.agy_error.is_some() { " (stale)" } else { "" })
        };
        let agy_details: SharedString = format!("{}{}\nClick to refresh",
            self.agy_groups.iter().map(|group| format!("{}: {}", group.name, group.quotas.iter().map(Quota::detail).collect::<Vec<_>>().join(" · "))).collect::<Vec<_>>().join("\n"),
            self.agy_error.as_ref().map(|error| format!("\n{error}")).unwrap_or_default()).into();
        h_flex().gap_1().child(Button::new("agent-usage-quota", label)
            .label_size(LabelSize::Small)
            .tooltip(Tooltip::text(details))
            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))))
            .child(Button::new("antigravity-usage-quota", agy_label)
                .label_size(LabelSize::Small)
                .tooltip(Tooltip::text(agy_details))
                .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))))
    }
}

impl StatusItemView for UsageIndicator {
    fn set_active_pane_item(&mut self, _: Option<&dyn ItemHandle>, _: &mut Window, _: &mut Context<Self>) {}
    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> { None }
}
