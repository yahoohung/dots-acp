//! Unit and fault-path tests for Dots Daily Usage parsing and isolated app-server RPC.

use dots_acp::{
    doctor::{self, CheckStatus, Context},
    quota::{self, UsageStatus},
    state::State,
};
use serde_json::json;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    time::{Duration, Instant},
};

#[test]
fn codex_only_even_with_1440_window_is_unavailable() {
    let result = json!({
        "rateLimits": {
            "limitId": "codex",
            "primary": {"windowDurationMins": 1440, "usedPercent": 10}
        },
        "rateLimitsByLimitId": {
            "codex": {
                "limitId": "codex",
                "primary": {"windowDurationMins": 1440, "usedPercent": 10, "resetsAt": 1800000000}
            }
        }
    });
    let parsed = quota::parse_rate_limits(&result).unwrap();
    assert_eq!(parsed.status, UsageStatus::Unavailable);
    assert_eq!(parsed.limit_ids, vec!["codex"]);
    assert!(parsed.used_percent.is_none());
    assert!(parsed.remaining_percent.is_none());
}

#[test]
fn dots_secondary_25_without_reset_and_dot_primary_0_and_100() {
    let secondary = json!({
        "rateLimitsByLimitId": {
            "codex": {"limitId": "codex", "primary": {"windowDurationMins": 300, "usedPercent": 80}},
            "pool_d": {
                "limitId": "Dots",
                "primary": {"windowDurationMins": 300, "usedPercent": 10},
                "secondary": {"windowDurationMins": 1440, "usedPercent": 25}
            }
        }
    });
    let parsed = quota::parse_rate_limits(&secondary).unwrap();
    assert_eq!(parsed.status, UsageStatus::Available);
    assert_eq!(parsed.used_percent, Some(25.0));
    assert_eq!(parsed.remaining_percent, Some(75.0));
    assert_eq!(parsed.window_duration_mins, Some(1440));
    assert_eq!(parsed.resets_at, None);
    assert_eq!(parsed.resets_at_hkt, None);
    let human = parsed.render_human();
    assert!(human.contains("Used           25%"));
    assert!(human.contains("Remaining      75%"));
    assert!(human.contains("Window         24 hours"));
    assert!(human.contains("Reset          Unknown"));

    for (used, expected_rem) in [(0, 100.0), (100, 0.0)] {
        let primary = json!({
            "rateLimitsByLimitId": {
                "dot": {
                    "limitId": "dot",
                    "primary": {"windowDurationMins": 1440, "usedPercent": used, "resetsAt": 1766592000}
                }
            }
        });
        let p = quota::parse_rate_limits(&primary).unwrap();
        assert_eq!(p.status, UsageStatus::Available);
        assert_eq!(p.used_percent, Some(used as f64));
        assert_eq!(p.remaining_percent, Some(expected_rem));
        // 1766592000 UTC = 2025-12-24 16:00 UTC = 2025-12-25 00:00 HKT
        assert_eq!(p.resets_at_hkt.as_deref(), Some("2025-12-25 00:00 HKT"));
    }
}

#[test]
fn rejects_non_daily_duplicate_or_invalid_percent_values() {
    let cases = [
        // Only 300-minute window
        json!({"rateLimitsByLimitId": {"dots": {"limitId": "dots", "primary": {"windowDurationMins": 300, "usedPercent": 20}}}}),
        // Duplicate 1440-minute windows in primary & secondary
        json!({"rateLimitsByLimitId": {"dots": {"limitId": "dots", "primary": {"windowDurationMins": 1440, "usedPercent": 20}, "secondary": {"windowDurationMins": 1440, "usedPercent": 40}}}}),
        // Duplicate 1440-minute windows across dot and dots pools
        json!({"rateLimitsByLimitId": {"a": {"limitId": "dot", "primary": {"windowDurationMins": 1440, "usedPercent": 20}}, "b": {"limitId": "dots", "primary": {"windowDurationMins": 1440, "usedPercent": 30}}}}),
        // Missing usedPercent
        json!({"rateLimitsByLimitId": {"dots": {"limitId": "dots", "primary": {"windowDurationMins": 1440}}}}),
        // String usedPercent
        json!({"rateLimitsByLimitId": {"dots": {"limitId": "dots", "primary": {"windowDurationMins": 1440, "usedPercent": "25"}}}}),
        // Boolean usedPercent
        json!({"rateLimitsByLimitId": {"dots": {"limitId": "dots", "primary": {"windowDurationMins": 1440, "usedPercent": true}}}}),
        // Out of range negative
        json!({"rateLimitsByLimitId": {"dots": {"limitId": "dots", "primary": {"windowDurationMins": 1440, "usedPercent": -1}}}}),
        // Out of range > 100
        json!({"rateLimitsByLimitId": {"dots": {"limitId": "dots", "primary": {"windowDurationMins": 1440, "usedPercent": 100.5}}}}),
        // Non-integer windowDurationMins
        json!({"rateLimitsByLimitId": {"dots": {"limitId": "dots", "primary": {"windowDurationMins": "1440", "usedPercent": 25}}}}),
    ];
    for (idx, input) in cases.iter().enumerate() {
        let parsed = quota::parse_rate_limits(input).unwrap();
        assert_eq!(
            parsed.status,
            UsageStatus::Unavailable,
            "case {idx}: {input}"
        );
    }

    // Invalid resetsAt types are ignored cleanly without invalidating a valid usedPercent.
    for bad_reset in [
        json!(0),
        json!(-10),
        json!(123.5),
        json!("1766592000"),
        json!(true),
    ] {
        let input = json!({
            "rateLimitsByLimitId": {
                "dots": {
                    "limitId": "dots",
                    "primary": {"windowDurationMins": 1440, "usedPercent": 40, "resetsAt": bad_reset}
                }
            }
        });
        let parsed = quota::parse_rate_limits(&input).unwrap();
        assert_eq!(parsed.status, UsageStatus::Available);
        assert_eq!(parsed.resets_at, None);
    }

    // Non-object rateLimitsByLimitId is a protocol error.
    assert!(quota::parse_rate_limits(&json!({"rateLimitsByLimitId": []})).is_err());
    assert!(quota::parse_rate_limits(&json!("not-an-object")).is_err());
}

const APP_SERVER_FIXTURE: &str = r#"#!/usr/bin/env python3
import json, os, sys, time
mode_path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "mode.txt")
pid_path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "child.pid")
mode = open(mode_path).read().strip() if os.path.exists(mode_path) else "dots"
if sys.argv[1:4] == ["app-server", "--listen", "stdio://"]:
    open(pid_path, "w").write(str(os.getpid()))
    if mode == "timeout":
        time.sleep(30)
        sys.exit(0)
    if mode == "early_eof":
        sys.exit(0)
    for line in sys.stdin:
        msg = json.loads(line)
        mid = msg.get("id")
        if mid == 1:
            # Emit a notification before id 1 response; parser must ignore notifications.
            print(json.dumps({"method": "account/updated", "params": {}}), flush=True)
            print(json.dumps({"id": 1, "result": {"userAgent": "fixture"}}), flush=True)
        elif mid == 2:
            if mode == "rpc_error":
                print(json.dumps({"id": 2, "error": {"code": -32000, "message": "not signed in"}}), flush=True)
            elif mode == "codex_only":
                print(json.dumps({"id": 2, "result": {
                    "rateLimitsByLimitId": {
                        "codex": {"limitId": "codex", "primary": {"windowDurationMins": 10080, "usedPercent": 15}}
                    }
                }}), flush=True)
            else:
                print(json.dumps({"method": "noise/event", "params": {}}), flush=True)
                print(json.dumps({"id": 2, "result": {
                    "rateLimitsByLimitId": {
                        "codex": {"limitId": "codex", "primary": {"windowDurationMins": 300, "usedPercent": 50}},
                        "dots": {"limitId": "dots", "secondary": {"windowDurationMins": 1440, "usedPercent": 25, "resetsAt": 1766592000}}
                    }
                }}), flush=True)
            break
    sys.exit(0)
if sys.argv[1:] == ["--version"]:
    print("codex-cli 0.180.0-fixture")
    sys.exit(0)
if sys.argv[1:3] == ["login", "status"]:
    print("Logged in using ChatGPT")
    sys.exit(0)
if sys.argv[1:4] == ["doctor", "--json", "--network-only"]:
    print(json.dumps({"checks": {
        "network.env": {"status": "ok", "summary": "ok", "details": {"proxy env vars": "none", "system proxy": "direct"}},
        "network.provider_reachability": {"status": "ok", "summary": "reachable"},
        "network.websocket_reachability": {"status": "ok", "summary": "reachable"}
    }}))
    sys.exit(0)
sys.exit(1)
"#;

#[test]
fn subprocess_probe_handles_success_unavailable_rpc_error_eof_and_timeout_reap() {
    let root = tempfile::tempdir().unwrap();
    let cli = root.path().join("fake-codex");
    let mode_file = root.path().join("mode.txt");
    let pid_file = root.path().join("child.pid");
    fs::write(&cli, APP_SERVER_FIXTURE).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();

    // 1. Real Dots 24h daily window returned (with interleaved notifications ignored).
    fs::write(&mode_file, "dots").unwrap();
    let ok = quota::probe_daily_usage(&cli, None);
    assert_eq!(ok.status, UsageStatus::Available);
    assert_eq!(ok.used_percent, Some(25.0));
    assert_eq!(ok.remaining_percent, Some(75.0));
    assert_eq!(ok.resets_at_hkt.as_deref(), Some("2025-12-25 00:00 HKT"));

    // Doctor integrates Dots Daily cleanly without failing or overwriting generic quota.
    let state = State::open(root.path().join("state")).unwrap();
    let db = root.path().join("statev2.sqlite");
    fs::write(&db, "").unwrap();
    let ctx = Context {
        cli: &cli,
        state_root: &state.root,
        t3_database: Some(&db),
        isolated: false,
        offline: false,
    };
    let doc = doctor::run(&ctx);
    assert!(!doc.has_failures(), "{}", doc.render_human());
    let daily_check = doc
        .checks
        .iter()
        .find(|c| c.id == "dots_daily_usage")
        .unwrap();
    assert_eq!(daily_check.status, CheckStatus::Pass);
    assert!(daily_check.summary.contains("Remaining 75%"));

    // 2. Codex-only pool -> Unavailable (doctor marks Skip, NOT Fail).
    fs::write(&mode_file, "codex_only").unwrap();
    let unavail = quota::probe_daily_usage(&cli, None);
    assert_eq!(unavail.status, UsageStatus::Unavailable);
    assert_eq!(unavail.limit_ids, vec!["codex"]);
    let doc_unavail = doctor::run(&ctx);
    assert!(!doc_unavail.has_failures());
    assert_eq!(
        doc_unavail
            .checks
            .iter()
            .find(|c| c.id == "dots_daily_usage")
            .unwrap()
            .status,
        CheckStatus::Skip
    );

    // 3. RPC error -> ProbeFailed (doctor marks Warn, NOT Fail).
    fs::write(&mode_file, "rpc_error").unwrap();
    let rpc_err = quota::probe_daily_usage(&cli, None);
    assert_eq!(rpc_err.status, UsageStatus::ProbeFailed);
    let doc_warn = doctor::run(&ctx);
    assert!(!doc_warn.has_failures());
    assert_eq!(
        doc_warn
            .checks
            .iter()
            .find(|c| c.id == "dots_daily_usage")
            .unwrap()
            .status,
        CheckStatus::Warn
    );

    // 4. Early EOF -> ProbeFailed.
    fs::write(&mode_file, "early_eof").unwrap();
    assert_eq!(
        quota::probe_daily_usage(&cli, None).status,
        UsageStatus::ProbeFailed
    );

    // 5. Timeout -> ProbeFailed AND subprocess is killed & reaped.
    let _ = fs::remove_file(&pid_file);
    fs::write(&mode_file, "timeout").unwrap();
    let start = Instant::now();
    let timed_out = quota::probe_daily_usage_with_timeout(&cli, None, Duration::from_millis(350));
    assert_eq!(timed_out.status, UsageStatus::ProbeFailed);
    assert!(start.elapsed() < Duration::from_secs(3));
    if let Ok(pid_str) = fs::read_to_string(&pid_file) {
        let pid: i32 = pid_str.trim().parse().unwrap();
        // SAFETY: kill(pid, 0) checks process existence without sending a signal.
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "timed-out child survived");
    }
}
