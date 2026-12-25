//! Passive CLI status and comprehensive doctor diagnostics.
//! Never writes to user state directories, never opens credentials directly,
//! never sends a model prompt, and never fabricates quota or conformance claims.

#[cfg(feature = "daily-usage")]
use crate::quota::{self, UsageStatus};
use crate::{auth, state, transport::TransportPolicy};
use portable_pty::{native_pty_system, PtySize};
use serde_json::{json, Value};
use std::{fs, os::unix::fs::MetadataExt, path::Path, time::Duration};

pub struct Context<'a> {
    pub cli: &'a Path,
    pub state_root: &'a Path,
    pub t3_database: Option<&'a Path>,
    pub isolated: bool,
    pub offline: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
    Skip,
}
impl CheckStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Warn => "warn",
            Self::Fail => "fail",
            Self::Skip => "skip",
        }
    }
    fn badge(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
            Self::Skip => "SKIP",
        }
    }
}

#[derive(Clone, Debug)]
pub struct CheckItem {
    pub id: &'static str,
    pub label: &'static str,
    pub status: CheckStatus,
    pub summary: String,
    pub details: Value,
    pub remediation: Option<String>,
}

#[derive(Clone, Debug)]
pub struct QuotaInfo {
    pub available: bool,
    pub status: CheckStatus,
    pub summary: String,
}
impl QuotaInfo {
    fn unavailable() -> Self {
        Self {
            available: false,
            status: CheckStatus::Skip,
            summary:
                "Not exposed by native CLI (shown only when a reliable backend interface is available)"
                    .into(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct StatusReport {
    pub version: &'static str,
    pub release_status: &'static str,
    pub platform_supported: bool,
    pub native_cli_present: bool,
    pub native_cli_version: Option<String>,
    pub profile_mode: &'static str,
    pub login_status: &'static str,
    pub profile_safe: bool,
    pub state_directory: &'static str,
    pub active_turn: &'static str,
    pub t3_store_present: Option<bool>,
    pub timeouts: Result<TransportPolicy, &'static str>,
    pub quota: QuotaInfo,
}

#[derive(Clone, Debug)]
pub struct DoctorReport {
    pub version: &'static str,
    pub release_status: &'static str,
    pub profile_mode: &'static str,
    pub checks: Vec<CheckItem>,
    pub quota: QuotaInfo,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DirHealth {
    NotInitialized,
    Private,
    Unsafe,
}
fn inspect_state_dir(root: &Path) -> DirHealth {
    if !root.is_absolute() {
        return DirHealth::Unsafe;
    }
    let meta = match fs::symlink_metadata(root) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return DirHealth::NotInitialized,
        Err(_) => return DirHealth::Unsafe,
    };
    if meta.is_dir() && meta.uid() == unsafe { libc::getuid() } && meta.mode() & 0o077 == 0 {
        DirHealth::Private
    } else {
        DirHealth::Unsafe
    }
}
fn inspect_active_turn(root: &Path, health: DirHealth) -> &'static str {
    match health {
        DirHealth::NotInitialized => "idle",
        DirHealth::Unsafe => "unavailable",
        DirHealth::Private => {
            let marker = root.join("active-turn.json");
            match fs::symlink_metadata(&marker) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => "idle",
                Ok(_) => {
                    let s = state::State {
                        root: root.to_path_buf(),
                    };
                    if s.read_active().is_some() {
                        "active"
                    } else {
                        "corrupt"
                    }
                }
                Err(_) => "unavailable",
            }
        }
    }
}
fn check_pty_available() -> bool {
    native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .is_ok()
}

struct NativeNetworkProbe {
    status: CheckStatus,
    summary: String,
    details: Value,
    remediation: Option<String>,
    quota: Option<QuotaInfo>,
}

fn extract_reliable_quota(checks: &Value) -> Option<QuotaInfo> {
    let obj = checks.as_object()?;
    for key in [
        "quota",
        "credits",
        "usage",
        "account.quota",
        "billing.quota",
    ] {
        let Some(entry) = obj.get(key) else { continue };
        let raw_status = entry["status"].as_str().unwrap_or("");
        let summary = entry["summary"].as_str().map(str::trim).unwrap_or("");
        if summary.is_empty() || matches!(raw_status, "" | "not_applicable" | "skipped" | "unknown")
        {
            continue;
        }
        let status = match raw_status {
            "ok" | "pass" => CheckStatus::Pass,
            "warning" | "warn" => CheckStatus::Warn,
            "fail" | "error" => CheckStatus::Fail,
            _ => continue,
        };
        return Some(QuotaInfo {
            available: true,
            status,
            summary: summary.into(),
        });
    }
    None
}

/// Run the native CLI's read-only network diagnostic inside an ephemeral temp
/// CODEX_HOME so zero files are written to user HOME or state directories and
/// no user credentials are accessed.
fn probe_network(cli: &Path) -> NativeNetworkProbe {
    let Ok(temp) = tempfile::tempdir() else {
        return NativeNetworkProbe {
            status: CheckStatus::Warn,
            summary: "Could not allocate temporary directory for network probe".into(),
            details: json!({"probe": "unavailable"}),
            remediation: None,
            quota: None,
        };
    };
    let mut cmd = auth::base_command(cli, Some(temp.path()), true);
    cmd.args([
        "doctor",
        "--json",
        "--network-only",
        "-c",
        "cli_auth_credentials_store=\"file\"",
    ]);
    let captured = match auth::run_captured(&mut cmd, Duration::from_secs(20), 262_144) {
        Ok(Some(output)) => output,
        Ok(None) => {
            return NativeNetworkProbe {
                status: CheckStatus::Fail,
                summary: "Native network diagnostic timed out after 20s".into(),
                details: json!({"probe": "timeout"}),
                remediation: Some(
                    "Check internet connection, proxy, VPN, DNS, or firewall settings.".into(),
                ),
                quota: None,
            };
        }
        Err(_) => {
            return NativeNetworkProbe {
                status: CheckStatus::Warn,
                summary: "Could not launch native CLI network diagnostic".into(),
                details: json!({"probe": "spawn_error"}),
                remediation: None,
                quota: None,
            };
        }
    };
    let (_exit, stdout, _stderr) = captured;
    let Ok(parsed) = serde_json::from_slice::<Value>(&stdout) else {
        return NativeNetworkProbe {
            status: CheckStatus::Warn,
            summary: "Native CLI did not emit a structured network diagnostic".into(),
            details: json!({"probe": "unsupported"}),
            remediation: None,
            quota: None,
        };
    };
    let checks = &parsed["checks"];
    let quota = extract_reliable_quota(checks);
    let provider = &checks["network.provider_reachability"];
    let ws = &checks["network.websocket_reachability"];
    let env_check = &checks["network.env"];

    let provider_status = provider["status"].as_str().unwrap_or("unknown");
    let provider_summary = provider["summary"]
        .as_str()
        .unwrap_or("Provider HTTP reachability not reported");
    let ws_raw_status = ws["status"].as_str().unwrap_or("unknown");
    let ws_unauth_reachable = ws_raw_status == "warning"
        && ws["details"]["auth mode"].as_str() == Some("none")
        && ws["details"]["handshake transport error"]
            .as_str()
            .is_some_and(|e| e.contains("401"));
    let ws_status = if ws_raw_status == "ok" {
        "ok"
    } else if ws_unauth_reachable {
        "reachable_unauthenticated"
    } else {
        ws_raw_status
    };
    let ws_summary = if ws_unauth_reachable {
        "DNS and TLS endpoint reachable (unauthenticated probe)"
    } else {
        ws["summary"]
            .as_str()
            .unwrap_or("WebSocket reachability not reported")
    };
    let env_status = env_check["status"].as_str().unwrap_or("unknown");
    let proxy_vars = env_check["details"]["proxy env vars"]
        .as_str()
        .unwrap_or("unknown");
    let system_proxy = env_check["details"]["system proxy"]
        .as_str()
        .unwrap_or("unknown");

    let (status, summary, remediation) = match provider_status {
        "ok" => {
            if ws_status == "fail" || ws_status == "error" {
                (
                    CheckStatus::Warn,
                    format!("{provider_summary}; WebSocket degraded ({ws_summary})"),
                    Some("Check proxy, VPN, or firewall rules if streaming stalls.".into()),
                )
            } else {
                (
                    CheckStatus::Pass,
                    format!("{provider_summary}; WebSocket: {ws_summary}"),
                    None,
                )
            }
        }
        "warning" | "warn" => (
            CheckStatus::Warn,
            provider_summary.to_string(),
            Some("Check network proxy, VPN, or DNS configuration.".into()),
        ),
        "fail" | "error" => (
            CheckStatus::Fail,
            provider_summary.to_string(),
            Some("Check internet connection, proxy, VPN, DNS, or firewall settings.".into()),
        ),
        _ => (
            CheckStatus::Warn,
            "Network reachability status could not be determined".into(),
            None,
        ),
    };
    NativeNetworkProbe {
        status,
        summary,
        details: json!({
            "http_reachability": provider_status,
            "websocket_reachability": ws_status,
            "network_env": env_status,
            "proxy_env_vars": proxy_vars,
            "system_proxy": system_proxy,
        }),
        remediation,
        quota,
    }
}

pub fn status(ctx: &Context<'_>) -> StatusReport {
    let native_cli_present = auth::native_present(ctx.cli);
    let native_cli_version = auth::cli_version(ctx.cli);
    let profile_path = ctx.isolated.then(|| ctx.state_root.join("native-login"));
    let profile_safe = profile_path
        .as_ref()
        .is_none_or(|p| auth::validate_profile_readonly(p).is_ok());
    let login_status = if profile_safe {
        auth::check_login_status(ctx.cli, profile_path.as_deref())
    } else {
        "unknown"
    };
    let dir_health = inspect_state_dir(ctx.state_root);
    let state_directory = match dir_health {
        DirHealth::NotInitialized => "not_initialized",
        DirHealth::Private => "private",
        DirHealth::Unsafe => "unsafe",
    };
    let active_turn = inspect_active_turn(ctx.state_root, dir_health);
    let timeouts = TransportPolicy::from_env().map_err(|e| e.message);
    StatusReport {
        version: env!("CARGO_PKG_VERSION"),
        release_status: crate::RELEASE_STATUS,
        platform_supported: cfg!(target_os = "macos"),
        native_cli_present,
        native_cli_version,
        profile_mode: if ctx.isolated {
            "isolated"
        } else {
            "native-default"
        },
        login_status,
        profile_safe,
        state_directory,
        active_turn,
        t3_store_present: ctx.t3_database.map(Path::is_file),
        timeouts,
        quota: QuotaInfo::unavailable(),
    }
}

impl StatusReport {
    pub fn to_json(&self) -> Value {
        let timeouts = match self.timeouts {
            Ok(p) => json!({
                "turn": p.hard_limit.as_secs(),
                "idle_without_final": p.idle_without_final.as_secs(),
                "unknown_without_progress": p.unknown_without_progress.as_secs(),
            }),
            Err(msg) => json!({"error": msg}),
        };
        let mut report = json!({
            "version": self.version,
            "release_status": self.release_status,
            "platform_supported": self.platform_supported,
            "native_cli": {
                "present": self.native_cli_present,
                "version": self.native_cli_version,
            },
            "authentication": {
                "profile_mode": self.profile_mode,
                "profile_safe": self.profile_safe,
                "status": self.login_status,
                "dot_backend_access": "unverified",
            },
            "state": {
                "directory": self.state_directory,
                "active_turn": self.active_turn,
            },
            "transport_timeouts_s": timeouts,
            "quota": {
                "available": self.quota.available,
                "status": self.quota.status.as_str(),
                "summary": self.quota.summary,
            }
        });
        if let Some(present) = self.t3_store_present {
            report["t3_store_present"] = present.into();
        }
        report
    }

    pub fn render_human(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "dots-acp {} ({})\n",
            self.version, self.release_status
        ));
        let cli_label = match (self.native_cli_present, self.native_cli_version.as_deref()) {
            (true, Some(v)) => v.to_string(),
            (true, None) => "present (version unreadable)".into(),
            (false, _) => "not found".into(),
        };
        out.push_str(&format!("  Native CLI : {cli_label}\n"));
        let login_label = if !self.profile_safe {
            "unsafe credential permissions"
        } else {
            self.login_status
        };
        out.push_str(&format!(
            "  Login      : {login_label} (profile: {}; Dot access unverified)\n",
            self.profile_mode
        ));
        out.push_str(&format!(
            "  Platform   : {}\n",
            if self.platform_supported {
                "macOS (supported)"
            } else {
                "unsupported"
            }
        ));
        out.push_str(&format!(
            "  State      : {} (turn: {})\n",
            self.state_directory, self.active_turn
        ));
        if let Some(present) = self.t3_store_present {
            out.push_str(&format!(
                "  T3 Store   : {}\n",
                if present { "present" } else { "absent" }
            ));
        }
        match self.timeouts {
            Ok(p) => out.push_str(&format!(
                "  Timeouts   : turn={}s, idle={}s, unknown={}s\n",
                p.hard_limit.as_secs(),
                p.idle_without_final.as_secs(),
                p.unknown_without_progress.as_secs()
            )),
            Err(msg) => out.push_str(&format!("  Timeouts   : invalid ({msg})\n")),
        }
        if self.quota.available {
            out.push_str(&format!("  Quota      : {}\n", self.quota.summary));
        }
        out
    }
}

pub fn run(ctx: &Context<'_>) -> DoctorReport {
    let profile_mode = if ctx.isolated {
        "isolated"
    } else {
        "native-default"
    };
    let mut checks = Vec::new();
    let mut quota = QuotaInfo::unavailable();

    // 1. Dots / Codex CLI version
    let cli_present = auth::native_present(ctx.cli);
    let cli_version = auth::cli_version(ctx.cli);
    checks.push(match (cli_present, cli_version.as_ref()) {
        (true, Some(v)) => CheckItem {
            id: "native_cli",
            label: "Dots CLI Version",
            status: CheckStatus::Pass,
            summary: v.clone(),
            details: json!({"present": true, "version": v}),
            remediation: None,
        },
        (true, None) => CheckItem {
            id: "native_cli",
            label: "Dots CLI Version",
            status: CheckStatus::Warn,
            summary: "Native CLI binary is executable, but --version could not be read".into(),
            details: json!({"present": true, "version": Value::Null}),
            remediation: Some("Verify ChatGPT.app installation integrity.".into()),
        },
        (false, _) => CheckItem {
            id: "native_cli",
            label: "Dots CLI Version",
            status: CheckStatus::Fail,
            summary: "Native ChatGPT / Codex CLI not found or not executable".into(),
            details: json!({"present": false, "version": Value::Null}),
            remediation: Some("Install the macOS ChatGPT app with the bundled Codex CLI.".into()),
        },
    });

    // 2. Authentication / login status
    let profile_path = ctx.isolated.then(|| ctx.state_root.join("native-login"));
    let profile_check = profile_path
        .as_ref()
        .map(|p| auth::validate_profile_readonly(p));
    let login_cmd = if ctx.isolated {
        "dots-acp login --isolated-profile"
    } else {
        "dots-acp login"
    };
    checks.push(if !cli_present {
        CheckItem {
            id: "authentication",
            label: "Login Status",
            status: CheckStatus::Fail,
            summary: "Cannot verify login: native CLI unavailable".into(),
            details: json!({"profile_mode": profile_mode, "status": "unavailable", "dot_backend_access": "unverified"}),
            remediation: Some("Install the native CLI first.".into()),
        }
    } else if matches!(profile_check, Some(Err(_))) {
        CheckItem {
            id: "authentication",
            label: "Login Status",
            status: CheckStatus::Fail,
            summary: "Isolated credential directory or auth.json has unsafe permissions".into(),
            details: json!({"profile_mode": profile_mode, "status": "unsafe_credentials", "dot_backend_access": "unverified"}),
            remediation: Some(
                "Ensure the state/native-login directory is owner-only (0700) and auth.json is 0600."
                    .into(),
            ),
        }
    } else {
        let login = auth::check_login_status(ctx.cli, profile_path.as_deref());
        match login {
            "chatgpt" => CheckItem {
                id: "authentication",
                label: "Login Status",
                status: CheckStatus::Pass,
                summary: format!(
                    "Signed in with ChatGPT (profile: {profile_mode}; Dot room access not probed)"
                ),
                details: json!({"profile_mode": profile_mode, "status": login, "dot_backend_access": "unverified"}),
                remediation: None,
            },
            "signed_out" => CheckItem {
                id: "authentication",
                label: "Login Status",
                status: CheckStatus::Fail,
                summary: format!("Not signed in (profile: {profile_mode})"),
                details: json!({"profile_mode": profile_mode, "status": login, "dot_backend_access": "unverified"}),
                remediation: Some(format!("Run '{login_cmd}' in an interactive terminal.")),
            },
            "api_key_not_supported" => CheckItem {
                id: "authentication",
                label: "Login Status",
                status: CheckStatus::Fail,
                summary: "API key login detected; Dots requires ChatGPT authentication".into(),
                details: json!({"profile_mode": profile_mode, "status": login, "dot_backend_access": "unverified"}),
                remediation: Some(format!(
                    "Sign out with 'dots-acp logout{}' and run '{login_cmd}'.",
                    if ctx.isolated { " --isolated-profile" } else { "" }
                )),
            },
            _ => CheckItem {
                id: "authentication",
                label: "Login Status",
                status: CheckStatus::Warn,
                summary: format!("Unable to verify local login status (profile: {profile_mode})"),
                details: json!({"profile_mode": profile_mode, "status": login, "dot_backend_access": "unverified"}),
                remediation: Some(format!("Run '{login_cmd}' or verify native CLI state.")),
            },
        }
    });

    // 3. Network connectivity
    checks.push(if ctx.offline {
        CheckItem {
            id: "network",
            label: "Network",
            status: CheckStatus::Skip,
            summary: "Skipped (--offline)".into(),
            details: json!({"skipped": true}),
            remediation: None,
        }
    } else if !cli_present {
        CheckItem {
            id: "network",
            label: "Network",
            status: CheckStatus::Fail,
            summary: "Cannot probe network: native CLI unavailable".into(),
            details: json!({"probe": "unavailable"}),
            remediation: Some("Install the native CLI first.".into()),
        }
    } else {
        let probe = probe_network(ctx.cli);
        if let Some(found_quota) = probe.quota {
            quota = found_quota;
        }
        CheckItem {
            id: "network",
            label: "Network",
            status: probe.status,
            summary: probe.summary,
            details: probe.details,
            remediation: probe.remediation,
        }
    });

    // 4. Protocol compatibility (truthful dual-protocol ACP v1 + v2 status)
    let limitations = vec![
        "ACP cancellation stops local delivery. A dispatched native request may continue.",
        "Logical sessions share native Dot memory.",
        if ctx.t3_database.is_some() {
            "T3 Code manages its own bridge in compatibility mode."
        } else {
            "Standalone stdio MCP tools require client permission (ACP v1 and v2)."
        },
    ];
    checks.push(CheckItem {
        id: "protocol",
        label: "Protocol Compat",
        status: CheckStatus::Pass,
        summary: format!(
            "ACP v1 stable (default); experimental ACP v2 opt-in via --experimental-acp-v2 ({} known backend limitations)",
            limitations.len()
        ),
        details: json!({
            "default_protocol": 1,
            "supported_versions": [1, 2],
            "negotiation": "v1_default_v2_opt_in",
            "experimental_v2_flag": "--experimental-acp-v2",
            "acp_v1_status": "ready",
            "acp_v2_status": "opt_in_experimental",
            "conformance": "partial_backend",
            "capabilities": {
                "prompt_image": true,
                "prompt_embedded_context": true,
                "load_session": true,
                "list_sessions": "v2",
                "resume_session": true,
                "close_session": true,
                "delete_session": "v2",
                "archive_session": "v2",
                "session_status": "v2",
                "session_title": "v2",
                "auth_status": "v2",
                "mcp_stdio": "v1_and_v2_standalone",
                "terminal_auth": "opt_in_isolated_profile",
                "logical_sessions": "default"
            },
            "known_limitations": limitations,
        }),
        remediation: None,
    });

    // 5. Execution environment
    let platform_ok = cfg!(target_os = "macos");
    let pty_ok = check_pty_available();
    let dir_health = inspect_state_dir(ctx.state_root);
    let active_turn = inspect_active_turn(ctx.state_root, dir_health);
    let t3_present = ctx.t3_database.map(Path::is_file);
    let timeouts = TransportPolicy::from_env();

    let mut env_issues = Vec::new();
    let mut env_warns = Vec::new();
    if !platform_ok {
        env_issues.push("macOS is required");
    }
    if !pty_ok {
        env_issues.push("PTY allocation failed");
    }
    if dir_health == DirHealth::Unsafe {
        env_issues.push("state directory has unsafe permissions or is a symlink");
    }
    if timeouts.is_err() {
        env_issues.push("invalid transport timeout environment variable");
    }
    if active_turn == "active" {
        env_warns.push("active-turn marker present (turn in progress or awaiting 'dots recover')");
    } else if active_turn == "corrupt" {
        env_warns.push("unreadable active-turn marker in state directory");
    }
    let state_label = match dir_health {
        DirHealth::NotInitialized => "not_initialized",
        DirHealth::Private => "private_0700",
        DirHealth::Unsafe => "unsafe",
    };
    let timeouts_json = match &timeouts {
        Ok(p) => json!({
            "turn": p.hard_limit.as_secs(),
            "idle_without_final": p.idle_without_final.as_secs(),
            "unknown_without_progress": p.unknown_without_progress.as_secs(),
        }),
        Err(e) => json!({"error": e.message}),
    };
    let mut env_details = json!({
        "platform_supported": platform_ok,
        "pty_available": pty_ok,
        "state_directory": state_label,
        "active_turn": active_turn,
        "transport_timeouts_s": timeouts_json,
    });
    let mut summary = format!("macOS, PTY ok, state={state_label}");
    if let Some(present) = t3_present {
        env_details["t3_store_present"] = present.into();
        summary.push_str(if present {
            ", t3_store=present"
        } else {
            ", t3_store=absent"
        });
    }
    let (env_status, env_summary, env_remediation) = if !env_issues.is_empty() {
        (
            CheckStatus::Fail,
            env_issues.join("; "),
            Some("Fix permissions (0700), timeout env vars, or macOS PTY access.".into()),
        )
    } else if !env_warns.is_empty() {
        (
            CheckStatus::Warn,
            format!("{summary}; {}", env_warns.join("; ")),
            None,
        )
    } else {
        (CheckStatus::Pass, summary, None)
    };
    checks.push(CheckItem {
        id: "environment",
        label: "Environment",
        status: env_status,
        summary: env_summary,
        details: env_details,
        remediation: env_remediation,
    });

    // Optional Dots daily probe, independent of generic quota diagnostics.
    #[cfg(feature = "daily-usage")]
    checks.push(if ctx.offline {
        CheckItem {
            id: "dots_daily_usage",
            label: "Dots Daily",
            status: CheckStatus::Skip,
            summary: "Skipped (--offline)".into(),
            details: json!({"status": "skipped", "skipped": true}),
            remediation: None,
        }
    } else if !cli_present {
        CheckItem {
            id: "dots_daily_usage",
            label: "Dots Daily",
            status: CheckStatus::Skip,
            summary: "Native CLI unavailable".into(),
            details: json!({"status": "unavailable", "limitIds": []}),
            remediation: None,
        }
    } else if matches!(profile_check, Some(Err(_))) {
        CheckItem {
            id: "dots_daily_usage",
            label: "Dots Daily",
            status: CheckStatus::Warn,
            summary: "Unable to query: unsafe isolated credential permissions".into(),
            details: json!({"status": "probe_failed", "limitIds": []}),
            remediation: None,
        }
    } else {
        let daily = quota::probe_daily_usage(ctx.cli, profile_path.as_deref());
        match daily.status {
            UsageStatus::Available => {
                let used = daily.used_percent.unwrap_or(0.0);
                let rem = daily.remaining_percent.unwrap_or(0.0);
                let reset = daily.resets_at_hkt.as_deref().unwrap_or("Unknown");
                CheckItem {
                    id: "dots_daily_usage",
                    label: "Dots Daily",
                    status: CheckStatus::Pass,
                    summary: format!(
                        "Used {used:.0}%, Remaining {rem:.0}% (24h window; reset: {reset})"
                    ),
                    details: daily.to_json(),
                    remediation: None,
                }
            }
            UsageStatus::Unavailable => {
                let summary = if daily.limit_ids.is_empty() {
                    "Not exposed by native App Server".into()
                } else {
                    format!(
                        "Not exposed by native App Server (observed pools: {})",
                        daily.limit_ids.join(", ")
                    )
                };
                CheckItem {
                    id: "dots_daily_usage",
                    label: "Dots Daily",
                    status: CheckStatus::Skip,
                    summary,
                    details: daily.to_json(),
                    remediation: None,
                }
            }
            UsageStatus::ProbeFailed => CheckItem {
                id: "dots_daily_usage",
                label: "Dots Daily",
                status: CheckStatus::Warn,
                summary: "Unable to query native App Server rate limits".into(),
                details: daily.to_json(),
                remediation: None,
            },
        }
    });

    // Generic quota is shown only when provided by a reliable backend interface.
    checks.push(CheckItem {
        id: "quota",
        label: "Quota / Credits",
        status: quota.status,
        summary: quota.summary.clone(),
        details: json!({"available": quota.available}),
        remediation: None,
    });

    DoctorReport {
        version: env!("CARGO_PKG_VERSION"),
        release_status: crate::RELEASE_STATUS,
        profile_mode,
        checks,
        quota,
    }
}

impl DoctorReport {
    pub fn has_failures(&self) -> bool {
        self.checks.iter().any(|c| c.status == CheckStatus::Fail)
    }
    pub fn overall_status(&self) -> &'static str {
        if self.has_failures() {
            "fail"
        } else if self.checks.iter().any(|c| c.status == CheckStatus::Warn) {
            "warn"
        } else {
            "pass"
        }
    }
    pub fn to_json(&self) -> Value {
        let mut counts = (0usize, 0usize, 0usize, 0usize);
        for c in &self.checks {
            match c.status {
                CheckStatus::Pass => counts.0 += 1,
                CheckStatus::Warn => counts.1 += 1,
                CheckStatus::Fail => counts.2 += 1,
                CheckStatus::Skip => counts.3 += 1,
            }
        }
        let items: Vec<Value> = self
            .checks
            .iter()
            .map(|c| {
                json!({
                    "id": c.id,
                    "label": c.label,
                    "status": c.status.as_str(),
                    "summary": c.summary,
                    "details": c.details,
                    "remediation": c.remediation,
                })
            })
            .collect();
        json!({
            "version": self.version,
            "release_status": self.release_status,
            "profile_mode": self.profile_mode,
            "overall_status": self.overall_status(),
            "limits": crate::continuity::Limits::from_env().ok(),
            "counts": {
                "pass": counts.0,
                "warn": counts.1,
                "fail": counts.2,
                "skip": counts.3,
            },
            "quota": {
                "available": self.quota.available,
                "status": self.quota.status.as_str(),
                "summary": self.quota.summary,
            },
            "checks": items,
        })
    }
    pub fn render_human(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "dots-acp doctor — v{} ({}, profile: {})\n\n",
            self.version, self.release_status, self.profile_mode
        ));
        let mut counts = (0usize, 0usize, 0usize, 0usize);
        for c in &self.checks {
            match c.status {
                CheckStatus::Pass => counts.0 += 1,
                CheckStatus::Warn => counts.1 += 1,
                CheckStatus::Fail => counts.2 += 1,
                CheckStatus::Skip => counts.3 += 1,
            }
            out.push_str(&format!(
                "  [{}] {:<16} {}\n",
                c.status.badge(),
                c.label,
                c.summary
            ));
            if let Some(hint) = c.remediation.as_deref() {
                out.push_str(&format!("         -> {hint}\n"));
            }
        }
        out.push_str(&format!(
            "\nSummary: {} passed, {} warnings, {} failed, {} skipped\n",
            counts.0, counts.1, counts.2, counts.3
        ));
        out
    }
}
