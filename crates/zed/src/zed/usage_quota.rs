//! Read-only Codex quota probe. Never starts an agent turn.
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug)]
pub struct Quota {
    pub minutes: u64,
    pub remaining: u64,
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
            remaining: (100.0 - used).round() as u64,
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
        format!("{window}: {}%", self.remaining)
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
    fn missing_or_invalid_is_not_full_quota() {
        assert!(parse_limits(&json!({"result":{"rateLimits":{"primary":{"usedPercent":101,"windowDurationMins":300},"secondary":null}}})).is_empty());
    }
}
