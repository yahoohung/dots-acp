//! Read-only Dots daily usage query via an isolated native Codex app-server subprocess.
//!
//! Never sends model prompts, never writes to ACP stdout, never logs raw account
//! responses, and never substitutes Codex quota for Dots daily usage.

use crate::auth;
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::Stdio,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const DAILY_WINDOW_MINS: i64 = 1440;
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_LINE_BYTES: usize = 262_144;
const HKT_OFFSET_SECS: i64 = 8 * 3600;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UsageStatus {
    Available,
    Unavailable,
    ProbeFailed,
}
impl UsageStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Unavailable => "unavailable",
            Self::ProbeFailed => "probe_failed",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DailyUsage {
    pub status: UsageStatus,
    pub limit_ids: Vec<String>,
    pub used_percent: Option<f64>,
    pub remaining_percent: Option<f64>,
    pub window_duration_mins: Option<i64>,
    pub resets_at: Option<i64>,
    pub resets_at_hkt: Option<String>,
    pub source: &'static str,
}

impl DailyUsage {
    pub fn unavailable(limit_ids: Vec<String>) -> Self {
        Self {
            status: UsageStatus::Unavailable,
            limit_ids,
            used_percent: None,
            remaining_percent: None,
            window_duration_mins: None,
            resets_at: None,
            resets_at_hkt: None,
            source: "Native App Server",
        }
    }

    pub fn probe_failed() -> Self {
        Self {
            status: UsageStatus::ProbeFailed,
            limit_ids: Vec::new(),
            used_percent: None,
            remaining_percent: None,
            window_duration_mins: None,
            resets_at: None,
            resets_at_hkt: None,
            source: "Native App Server",
        }
    }

    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "status": self.status.as_str(),
            "limitIds": self.limit_ids,
            "source": self.source,
        });
        if self.status == UsageStatus::Available {
            out["usedPercent"] = json!(self.used_percent);
            out["remainingPercent"] = json!(self.remaining_percent);
            out["windowDurationMins"] = json!(self.window_duration_mins);
            out["resetsAt"] = json!(self.resets_at);
            out["resetsAtHkt"] = json!(self.resets_at_hkt);
        }
        out
    }

    pub fn render_human(&self) -> String {
        let mut out = String::new();
        out.push_str("Dots Daily Usage\n");
        out.push_str("─────────────────────────────\n");
        match self.status {
            UsageStatus::Available => {
                let used = self
                    .used_percent
                    .map(format_percent)
                    .unwrap_or_else(|| "Unknown".into());
                let remaining = self
                    .remaining_percent
                    .map(format_percent)
                    .unwrap_or_else(|| "Unknown".into());
                let reset = self.resets_at_hkt.as_deref().unwrap_or("Unknown");
                out.push_str(&format!("Used           {used}\n"));
                out.push_str(&format!("Remaining      {remaining}\n"));
                out.push_str("Window         24 hours\n");
                out.push_str(&format!("Reset          {reset}\n"));
                out.push_str(&format!("Source         {}\n", self.source));
            }
            UsageStatus::Unavailable => {
                out.push_str("Used           Unknown\n");
                out.push_str("Remaining      Unknown\n");
                out.push_str("Reset          Unknown\n");
                if self.limit_ids.is_empty() {
                    out.push_str("Status         Not exposed\n");
                } else {
                    out.push_str(&format!(
                        "Status         Not exposed (observed pools: {})\n",
                        self.limit_ids.join(", ")
                    ));
                }
                out.push_str(&format!("Source         {}\n", self.source));
            }
            UsageStatus::ProbeFailed => {
                out.push_str("Used           Unknown\n");
                out.push_str("Remaining      Unknown\n");
                out.push_str("Reset          Unknown\n");
                out.push_str("Status         Probe failed\n");
                out.push_str(&format!("Source         {}\n", self.source));
            }
        }
        out
    }
}

fn format_percent(v: f64) -> String {
    let rounded = (v * 10.0).round() / 10.0;
    if (rounded - rounded.round()).abs() < 1e-9 {
        format!("{}%", rounded.round() as i64)
    } else {
        format!("{rounded:.1}%")
    }
}

/// Format a positive Unix timestamp (seconds) in Asia/Hong_Kong (fixed UTC+8).
pub fn format_hkt(unix_secs: i64) -> Option<String> {
    if unix_secs <= 0 {
        return None;
    }
    let local = unix_secs.checked_add(HKT_OFFSET_SECS)?;
    let days = local.div_euclid(86_400);
    let secs_of_day = local.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let (year, month, day) = civil_from_days(days);
    Some(format!(
        "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} HKT"
    ))
}

// Howard Hinnant's civil-from-days algorithm (Gregorian calendar, Unix epoch = 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

fn exact_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

fn finite_percent(v: &Value) -> Option<f64> {
    let Value::Number(n) = v else {
        return None;
    };
    let val = n.as_f64()?;
    if val.is_finite() && (0.0..=100.0).contains(&val) {
        Some(val)
    } else {
        None
    }
}

/// Pure parser for the `result` object returned by `account/rateLimits/read`.
///
/// Matches ONLY pools whose inner `limitId` is `"dot"` or `"dots"` (case-insensitive)
/// and ONLY accepts a unique `1440`-minute (24-hour) window across `primary`/`secondary`.
/// Never falls back to `rateLimits` or `"codex"`.
pub fn parse_rate_limits(result: &Value) -> Result<DailyUsage, &'static str> {
    let Some(obj) = result.as_object() else {
        return Err("rateLimits result must be a JSON object");
    };
    let pools = match obj.get("rateLimitsByLimitId") {
        None | Some(Value::Null) => return Ok(DailyUsage::unavailable(Vec::new())),
        Some(Value::Object(map)) => map,
        Some(_) => return Err("rateLimitsByLimitId must be an object"),
    };

    let mut limit_ids = Vec::new();
    let mut daily_windows: Vec<&serde_json::Map<String, Value>> = Vec::new();
    for pool in pools.values() {
        let Some(pool_obj) = pool.as_object() else {
            continue;
        };
        let Some(limit_id) = pool_obj.get("limitId").and_then(Value::as_str) else {
            continue;
        };
        limit_ids.push(limit_id.to_string());
        if limit_id.eq_ignore_ascii_case("dot") || limit_id.eq_ignore_ascii_case("dots") {
            for key in ["primary", "secondary"] {
                if let Some(window) = pool_obj.get(key).and_then(Value::as_object) {
                    if window.get("windowDurationMins").and_then(exact_i64)
                        == Some(DAILY_WINDOW_MINS)
                    {
                        daily_windows.push(window);
                    }
                }
            }
        }
    }

    if daily_windows.len() != 1 {
        return Ok(DailyUsage::unavailable(limit_ids));
    }
    let window = daily_windows[0];
    let Some(used) = window.get("usedPercent").and_then(finite_percent) else {
        return Ok(DailyUsage::unavailable(limit_ids));
    };
    let remaining = (100.0 - used).clamp(0.0, 100.0);
    let resets_at = window
        .get("resetsAt")
        .and_then(exact_i64)
        .filter(|&ts| ts > 0);
    let resets_at_hkt = resets_at.and_then(format_hkt);

    Ok(DailyUsage {
        status: UsageStatus::Available,
        limit_ids,
        used_percent: Some(used),
        remaining_percent: Some(remaining),
        window_duration_mins: Some(DAILY_WINDOW_MINS),
        resets_at,
        resets_at_hkt,
        source: "Native App Server",
    })
}

/// Query Dots daily usage using an isolated native `codex app-server --listen stdio://`
/// subprocess. Strict 10-second timeout; always reaps the child process.
pub fn probe_daily_usage(cli: &Path, isolated_profile: Option<&Path>) -> DailyUsage {
    probe_daily_usage_with_timeout(cli, isolated_profile, PROBE_TIMEOUT)
}

pub fn probe_daily_usage_with_timeout(
    cli: &Path,
    isolated_profile: Option<&Path>,
    timeout: Duration,
) -> DailyUsage {
    if !auth::native_present(cli) {
        return DailyUsage::probe_failed();
    }
    if let Some(profile) = isolated_profile {
        match auth::validate_profile_readonly(profile) {
            Ok(false) => return DailyUsage::unavailable(Vec::new()),
            Ok(true) => {}
            Err(_) => return DailyUsage::probe_failed(),
        }
    }
    run_probe(cli, isolated_profile, timeout).unwrap_or_else(|_| DailyUsage::probe_failed())
}

fn read_response(
    rx: &mpsc::Receiver<Option<String>>,
    expected_id: u64,
    deadline: Instant,
) -> Result<Value, &'static str> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("timeout waiting for app-server response");
        }
        let line = match rx.recv_timeout(remaining) {
            Ok(Some(line)) => line,
            Ok(None) => return Err("app-server closed before responding"),
            Err(_) => return Err("timeout waiting for app-server response"),
        };
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = serde_json::from_str(&line).map_err(|_| "invalid JSON from app-server")?;
        if msg.get("id").and_then(Value::as_u64) != Some(expected_id) {
            continue;
        }
        if msg.get("error").is_some() {
            return Err("app-server returned JSON-RPC error");
        }
        let result = msg
            .get("result")
            .filter(|v| v.is_object())
            .cloned()
            .ok_or("app-server response missing object result")?;
        return Ok(result);
    }
}

fn run_probe(
    cli: &Path,
    isolated_profile: Option<&Path>,
    timeout: Duration,
) -> Result<DailyUsage, &'static str> {
    let mut cmd = auth::base_command(cli, isolated_profile, true);
    cmd.args(["app-server", "--listen", "stdio://"]);
    if isolated_profile.is_some() {
        cmd.args(["-c", "cli_auth_credentials_store=\"file\""]);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "failed to spawn app-server")?;

    let mut stdin = child.stdin.take().ok_or("missing child stdin")?;
    let stdout = child.stdout.take().ok_or("missing child stdout")?;

    let (tx, rx) = mpsc::channel::<Option<String>>();
    let reader = thread::spawn(move || {
        use std::io::Read;
        let mut buf_reader = BufReader::new(stdout);
        loop {
            let mut raw = Vec::new();
            let read = (&mut buf_reader)
                .take((MAX_LINE_BYTES + 1) as u64)
                .read_until(b'\n', &mut raw);
            match read {
                Ok(0) | Err(_) => {
                    let _ = tx.send(None);
                    break;
                }
                Ok(_) if raw.len() > MAX_LINE_BYTES => {
                    let _ = tx.send(None);
                    break;
                }
                Ok(_) => {
                    let Ok(line) = String::from_utf8(raw) else {
                        let _ = tx.send(None);
                        break;
                    };
                    if tx.send(Some(line)).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let deadline = Instant::now() + timeout;
    let outcome = (|| -> Result<DailyUsage, &'static str> {
        let init = json!({
            "id": 1,
            "method": "initialize",
            "params": {
                "clientInfo": {
                    "name": "dots-acp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        });
        writeln!(stdin, "{init}").map_err(|_| "write initialize failed")?;
        stdin.flush().map_err(|_| "flush initialize failed")?;
        let _ = read_response(&rx, 1, deadline)?;

        let initialized = json!({"method": "initialized"});
        let read_limits = json!({"id": 2, "method": "account/rateLimits/read"});
        writeln!(stdin, "{initialized}").map_err(|_| "write initialized failed")?;
        writeln!(stdin, "{read_limits}").map_err(|_| "write rateLimits/read failed")?;
        stdin.flush().map_err(|_| "flush rateLimits/read failed")?;

        let result = read_response(&rx, 2, deadline)?;
        parse_rate_limits(&result)
    })();

    // Always close stdin, terminate, and reap the subprocess before returning.
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();

    outcome
}
