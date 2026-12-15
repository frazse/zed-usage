//! Read-only Codex quota probe. Never starts an agent turn.
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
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
    let limits = &value["result"]["rateLimits"];
    ["primary", "secondary"].iter().filter_map(|key| {
        let window = &limits[*key];
        let used = window["usedPercent"].as_f64()?;
        if !used.is_finite() || !(0.0..=100.0).contains(&used) {
            return None;
        }
        Some(Quota {
            minutes: window["windowDurationMins"].as_u64()?,
            remaining: 100.0 - used,
            resets_at: window["resetsAt"].as_u64(),
        })
    }).collect()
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
                format!("{} · resets in {}h {}m", self.label(), left / 3600, (left % 3600) / 60)
            }
            None => self.label(),
        }
    }
}

pub fn read_codex() -> Result<Vec<Quota>, String> {
    let binary = std::env::var_os("ZED_USAGE_CODEX_BIN").unwrap_or_else(|| "codex".into());
    let mut child = Command::new(binary)
        .arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn().map_err(|_| "Codex CLI unavailable".to_owned())?;
    let result = (|| {
        let mut input = child.stdin.take().ok_or("Missing Codex stdin")?;
        let output = child.stdout.take().ok_or("Missing Codex stdout")?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let Ok(line) = line else { break };
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    if tx.send(value).is_err() { break; }
                }
            }
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let wait_for = |id: u64| -> Result<Value, String> {
            loop {
                let value = rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .map_err(|_| "Codex quota request timed out or disconnected".to_owned())?;
                if value["id"].as_u64() == Some(id) {
                    if value.get("error").is_some() { return Err("Codex rejected quota request".to_owned()); }
                    return Ok(value);
                }
            }
        };
        writeln!(input, "{}", json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"zed_usage","title":"Zed Usage","version":"0.1.0"}}})).map_err(|e| e.to_string())?;
        wait_for(1)?;
        writeln!(input, "{}", json!({"method":"initialized"})).map_err(|e| e.to_string())?;
        writeln!(input, "{}", json!({"id":2,"method":"account/rateLimits/read"})).map_err(|e| e.to_string())?;
        let quotas = parse_limits(&wait_for(2)?);
        if quotas.is_empty() { Err("Codex returned no quota windows".to_owned()) } else { Ok(quotas) }
    })();
    let _ = child.kill();
    let _ = child.wait();
    result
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
        let q = parse_limits(&json!({"result":{"rateLimits":{"primary":{"usedPercent":22,"windowDurationMins":300,"resetsAt":1800000000},"secondary":{"usedPercent":58,"windowDurationMins":10080}}}}));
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
    fn missing_or_invalid_is_not_full_quota() {
        assert!(parse_limits(&json!({"result":{"rateLimits":{"primary":{"usedPercent":101,"windowDurationMins":300},"secondary":null}}})).is_empty());
    }
}

use gpui::{App, Context, IntoElement, Render, SharedString, Task, Window};
use ui::{Button, Tooltip, prelude::*};
use workspace::{HideStatusItem, ItemHandle, StatusItemView};

pub struct UsageIndicator {
    quotas: Vec<Quota>,
    error: Option<String>,
    agy_groups: Vec<UsageGroup>,
    agy_error: Option<String>,
    refreshing: bool,
    _poll: Task<()>,
}

impl UsageIndicator {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let executor = cx.background_executor().clone();
        let poll = cx.spawn(async move |this, cx| {
            loop {
                if this.update(cx, |this, _| { this.refreshing = true; }).is_err() { break; }
                let result = executor.spawn(async { read_codex() }).await;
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
        });
        Self { quotas: Vec::new(), error: None, agy_groups: Vec::new(), agy_error: None, refreshing: true, _poll: poll }
    }

    fn apply(&mut self, result: Result<Vec<Quota>, String>) {
        match result {
            Ok(quotas) => { self.quotas = quotas; self.error = None; }
            Err(error) => { self.error = Some(error); }
        }
        self.refreshing = false;
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.refreshing { return; }
        self.refreshing = true;
        let executor = cx.background_executor().clone();
        // Replacing the polling task cancels its next scheduled refresh.
        self._poll = cx.spawn(async move |this, cx| {
            loop {
                if this.update(cx, |this, _| { this.refreshing = true; }).is_err() { break; }
                let result = executor.spawn(async { read_codex() }).await;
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
        });
        cx.notify();
    }
}

impl Render for UsageIndicator {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let label = if self.quotas.is_empty() {
            if self.error.is_some() { "Codex: unavailable".to_owned() } else { "Codex: …".to_owned() }
        } else {
            format!("Codex {}{}", self.quotas.iter().map(Quota::label).collect::<Vec<_>>().join(" · "),
                if self.error.is_some() { " (stale)" } else { "" })
        };
        let details: SharedString = format!("{}{}\nClick to refresh",
            self.quotas.iter().map(Quota::detail).collect::<Vec<_>>().join("\n"),
            self.error.as_ref().map(|error| format!("\n{error}")).unwrap_or_default()).into();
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
