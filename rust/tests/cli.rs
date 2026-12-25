use dots_acp::{
    auth::{self, LogoutOutcome, NativeAuth},
    doctor::{self, CheckStatus, Context},
    framing::Correlation,
    state::State,
};
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
};
#[test]
fn passive_check_and_generic_prompt_denied() {
    let home = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_dots-acp");
    let check = Command::new(bin)
        .args(["--check"])
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(check.status.success());
    let v: Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(v["dot_authentication"], "unverified");
    assert!(v.get("t3_store_present").is_none());
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    let bad = Command::new(bin)
        .args(["--login"])
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    let mut child = Command::new(bin)
        .args(["--logical-sessions", "--t3-compat"])
        .env("HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    fn rpc(input: &mut impl Write, output: &mut impl BufRead, request: Value) -> Value {
        writeln!(input, "{request}").unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }
    let v = rpc(
        &mut input,
        &mut output,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
    );
    assert_eq!(v["result"]["protocolVersion"], 1);
    assert_eq!(v["result"]["agentInfo"]["name"], dots_acp::ADAPTER_ID);
    assert_eq!(
        v["result"]["agentInfo"]["title"],
        dots_acp::ADAPTER_DISPLAY_NAME
    );
    assert_eq!(v["result"]["authMethods"], json!([]));
    let v = rpc(
        &mut input,
        &mut output,
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":home.path(),"mcpServers":[]}}),
    );
    let sid = v["result"]["sessionId"].as_str().unwrap();
    let v = rpc(
        &mut input,
        &mut output,
        json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"must never submit"}]}}),
    );
    assert_eq!(v["error"]["code"], -32603);
    drop(input);
    assert!(child.wait().unwrap().success());
    assert!(!home
        .path()
        .join(".local/state/dots-acp/composer-sends.sqlite")
        .exists());
}

#[test]
fn isolated_native_auth_status_and_unsafe_credentials() {
    let root = tempfile::tempdir().unwrap();
    let state = State::open(root.path().join("state")).unwrap();
    let cli = root.path().join("fixture");
    fs::write(
        &cli,
        "#!/bin/sh\nprintf '%s\\n' 'Logged in using ChatGPT'\n",
    )
    .unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let a = NativeAuth::new(state, cli);
    assert_eq!(a.status(), "chatgpt");
    let profile = a.profile().unwrap();
    let credentials = profile.join("auth.json");
    fs::write(&credentials, "synthetic").unwrap();
    fs::set_permissions(&credentials, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(a.status(), "unknown");
    assert!(a.profile().is_err());
}

#[test]
fn auth_status_drains_large_output_without_pipe_deadlock() {
    let root = tempfile::tempdir().unwrap();
    let state = State::open(root.path().join("state")).unwrap();
    let cli = root.path().join("noisy-fixture");
    fs::write(
        &cli,
        "#!/usr/bin/env python3\nimport sys\nsys.stderr.write('x' * 131072 + '\\n')\nsys.stderr.flush()\nprint('Logged in using ChatGPT')\n",
    )
    .unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let a = NativeAuth::new(state, cli);
    let start = std::time::Instant::now();
    assert_eq!(a.status(), "chatgpt");
    assert!(start.elapsed() < std::time::Duration::from_secs(3));
}

#[test]
fn timeout_options_are_validated_and_visible_without_sending() {
    let home = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_dots-acp");
    let good = Command::new(bin)
        .args(["--check"])
        .env("HOME", home.path())
        .env("DOTS_ACP_TURN_TIMEOUT_S", "7200")
        .env("DOTS_ACP_IDLE_TIMEOUT_S", "45")
        .env("DOTS_ACP_UNKNOWN_TIMEOUT_S", "120")
        .output()
        .unwrap();
    assert!(good.status.success());
    let v: Value = serde_json::from_slice(&good.stdout).unwrap();
    assert_eq!(
        v["transport_timeouts_s"],
        json!({"turn":7200,"idle_without_final":45,"unknown_without_progress":120})
    );
    let bad = Command::new(bin)
        .env("HOME", home.path())
        .env("DOTS_ACP_TURN_TIMEOUT_S", "0")
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr)
        .contains("Invalid Dot transport timeout configuration"));
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn productized_cli_help_version_and_passive_subcommands() {
    let home = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_dots-acp");
    for flag in ["--help", "-h"] {
        let out = Command::new(bin)
            .arg(flag)
            .env("HOME", home.path())
            .output()
            .unwrap();
        assert!(out.status.success());
        let text = String::from_utf8_lossy(&out.stdout);
        for cmd in [
            "dots-acp login",
            "dots-acp logout",
            "dots-acp status",
            "dots-acp doctor",
            "dots-acp --version",
            "dots-acp --help",
            "--experimental-acp-v2",
            "--acp-v1",
            "--acp-v2",
        ] {
            assert!(text.contains(cmd), "missing {cmd} in help:\n{text}");
        }
        assert_eq!(
            text.contains("dots-acp usage"),
            cfg!(feature = "daily-usage")
        );
    }
    for flag in ["--version", "-V"] {
        let out = Command::new(bin)
            .arg(flag)
            .env("HOME", home.path())
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            env!("CARGO_PKG_VERSION")
        );
    }
    for sub in [
        "login",
        "logout",
        "status",
        #[cfg(feature = "daily-usage")]
        "usage",
        "doctor",
    ] {
        let out = Command::new(bin)
            .args([sub, "--help"])
            .env("HOME", home.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{sub} --help failed");
    }
    // Isolated passive status and offline doctor must never create files in HOME.
    let status = Command::new(bin)
        .args(["status", "--isolated-profile", "--json"])
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(status.status.success());
    let sv: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(sv["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(sv["authentication"]["profile_mode"], "isolated");
    assert_eq!(sv["state"]["directory"], "not_initialized");
    assert_eq!(sv["quota"]["available"], false);

    #[cfg(feature = "daily-usage")]
    {
        let usage = Command::new(bin)
            .args(["usage", "--isolated-profile", "--json"])
            .env("HOME", home.path())
            .output()
            .unwrap();
        assert!(usage.status.success());
        let uv: Value = serde_json::from_slice(&usage.stdout).unwrap();
        assert_eq!(uv["status"], "unavailable");
    }

    let doc = Command::new(bin)
        .args(["doctor", "--isolated-profile", "--offline", "--json"])
        .env("HOME", home.path())
        .output()
        .unwrap();
    // Signed out in empty isolated profile => doctor reports fail (exit 1).
    assert!(!doc.status.success());
    let dv: Value = serde_json::from_slice(&doc.stdout).unwrap();
    assert_eq!(dv["overall_status"], "fail");
    let ids: Vec<&str> = dv["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec![
            "native_cli",
            "authentication",
            "network",
            "protocol",
            "environment",
            #[cfg(feature = "daily-usage")]
            "dots_daily_usage",
            "quota"
        ]
    );
    assert_eq!(dv["quota"]["available"], false);
    let proto = dv["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "protocol")
        .unwrap();
    assert_eq!(proto["details"]["default_protocol"], 1);
    assert_eq!(proto["details"]["acp_v2_status"], "opt_in_experimental");
    assert_eq!(
        proto["details"]["experimental_v2_flag"],
        "--experimental-acp-v2"
    );

    // Invalid commands and flag combinations fail closed with zero state writes.
    for args in [
        vec!["unknown"],
        vec!["status", "--offline"],
        vec!["doctor", "--logical-sessions"],
        vec!["logout", "--device-auth"],
        vec!["login", "--isolated-profile"], // non-interactive stdin/stdout
    ] {
        let bad = Command::new(bin)
            .args(&args)
            .env("HOME", home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!bad.status.success(), "{args:?} unexpectedly succeeded");
    }
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[cfg(not(feature = "daily-usage"))]
#[test]
fn disabled_usage_is_rejected_before_accessing_home() {
    for args in [
        vec!["usage"],
        vec!["usage", "--json"],
        vec!["usage", "--help"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_dots-acp"))
            .args(args)
            .env_remove("HOME")
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("Unknown command 'usage'"));
    }
}

const DOCTOR_CLI_FIXTURE: &str = r#"#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
mode_file = os.path.join(os.path.dirname(os.path.abspath(__file__)), "mode.txt")
mode = open(mode_file).read().strip() if os.path.exists(mode_file) else "ok"
state_dir = os.environ.get("CODEX_HOME", "")
if args == ["--version"]:
    print("codex-cli 0.180.0-fixture.1")
    sys.exit(0)
if args[:2] == ["login", "status"]:
    marker = os.path.join(state_dir, "signed_in.flag") if state_dir else ""
    if mode == "api_key":
        print("Logged in using API key (sk-fixture)")
        sys.exit(0)
    if (marker and os.path.exists(marker)) or mode in ("ok", "net_fail", "with_quota"):
        if not marker or os.path.exists(marker):
            print("Logged in using ChatGPT")
            sys.exit(0)
    print("Not logged in")
    sys.exit(1)
if args[:1] == ["logout"]:
    marker = os.path.join(state_dir, "signed_in.flag")
    if os.path.exists(marker):
        os.remove(marker)
    sys.exit(0)
if args[:3] == ["app-server", "--listen", "stdio://"]:
    open(mode_file + ".app-server", "a").close()
    for line in sys.stdin:
        msg = json.loads(line)
        if msg.get("id") == 1:
            print(json.dumps({"id": 1, "result": {}}), flush=True)
        elif msg.get("id") == 2:
            print(json.dumps({"id": 2, "result": {
                "rateLimitsByLimitId": {
                    "codex": {"limitId": "codex", "primary": {"windowDurationMins": 10080, "usedPercent": 10}}
                }
            }}), flush=True)
            break
    sys.exit(0)
if args[:3] == ["doctor", "--json", "--network-only"]:
    checks = {
        "config.load": {
            "status": "ok",
            "summary": "config loaded",
            "details": {"CODEX_HOME": state_dir, "cwd": "/secret/local/path"}
        },
        "network.env": {
            "status": "ok",
            "summary": "network env ok",
            "details": {"proxy env vars": "none", "system proxy": "direct"}
        },
        "network.provider_reachability": {
            "status": "fail" if mode == "net_fail" else "ok",
            "summary": "provider unreachable" if mode == "net_fail" else "active provider endpoints are reachable over HTTP"
        },
        "network.websocket_reachability": {
            "status": "warning",
            "summary": "Responses WebSocket failed; HTTPS fallback may still work",
            "details": {"auth mode": "none", "handshake transport error": "http 401 Unauthorized: [redacted]"}
        }
    }
    if mode == "with_quota":
        checks["quota"] = {"status": "ok", "summary": "Pro tier healthy"}
    print(json.dumps({"schemaVersion": 1, "codexVersion": "0.180.0-fixture.1", "checks": checks}))
    sys.exit(0)
sys.exit(2)
"#;

#[test]
fn doctor_status_and_logout_with_synthetic_cli_fixture() {
    let root = tempfile::tempdir().unwrap();
    let cli = root.path().join("fake-codex");
    let mode_file = root.path().join("mode.txt");
    fs::write(&cli, DOCTOR_CLI_FIXTURE).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();

    let state = State::open(root.path().join("state")).unwrap();
    let profile = state.root.join("native-login");
    fs::create_dir_all(&profile).unwrap();
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(profile.join("signed_in.flag"), "1").unwrap();

    let db = root.path().join("statev2.sqlite");
    fs::write(&db, "").unwrap();

    // 1. Healthy signed-in doctor run: all checks pass, quota unavailable (never fabricated), no path leak.
    let ctx = Context {
        cli: &cli,
        state_root: &state.root,
        t3_database: Some(&db),
        isolated: true,
        offline: false,
    };
    let report = doctor::run(&ctx);
    assert!(!report.has_failures(), "{}", report.render_human());
    assert_eq!(report.overall_status(), "pass");
    assert!(!report.quota.available);
    let json_text = report.to_json().to_string();
    assert_eq!(
        root.path().join("mode.txt.app-server").exists(),
        cfg!(feature = "daily-usage")
    );
    assert_eq!(
        json_text.contains("dots_daily_usage"),
        cfg!(feature = "daily-usage")
    );
    assert!(json_text.contains("codex-cli 0.180.0-fixture.1"));
    assert!(json_text.contains("reachable_unauthenticated"));
    assert!(!json_text.contains("/secret/local/path"));
    let human = report.render_human();
    assert_eq!(human.contains("Dots Daily"), cfg!(feature = "daily-usage"));
    assert!(human.contains("[PASS] Dots CLI Version"));
    assert!(human.contains("[PASS] Login Status"));
    assert!(human.contains("[PASS] Network"));
    assert!(human.contains("[PASS] Protocol Compat"));
    assert!(human.contains("[PASS] Environment"));
    assert!(human.contains("[SKIP] Quota / Credits"));

    // 2. Network failure and reliable backend quota reporting.
    fs::write(&mode_file, "net_fail").unwrap();
    let net_fail = doctor::run(&ctx);
    assert!(net_fail.has_failures());
    assert_eq!(
        net_fail
            .checks
            .iter()
            .find(|c| c.id == "network")
            .unwrap()
            .status,
        CheckStatus::Fail
    );

    fs::write(&mode_file, "with_quota").unwrap();
    let with_quota = doctor::run(&ctx);
    assert!(!with_quota.has_failures());
    assert!(with_quota.quota.available);
    assert_eq!(with_quota.quota.status, CheckStatus::Pass);
    assert!(with_quota.render_human().contains("Pro tier healthy"));

    // 3. API-key login is explicitly rejected.
    fs::write(&mode_file, "api_key").unwrap();
    let api_key = doctor::run(&ctx);
    assert!(api_key.has_failures());
    assert_eq!(
        api_key
            .checks
            .iter()
            .find(|c| c.id == "authentication")
            .unwrap()
            .status,
        CheckStatus::Fail
    );
    fs::write(&mode_file, "ok").unwrap();

    // 4. Active-turn marker surfaces as environment warning (without leaking correlation IDs).
    let corr = Correlation::new("R12345678", "END123456").unwrap();
    state.mark_active(&corr).unwrap();
    let active_report = doctor::run(&ctx);
    assert_eq!(active_report.overall_status(), "warn");
    assert!(!active_report.to_json().to_string().contains("R12345678"));
    let st = doctor::status(&ctx);
    assert_eq!(st.active_turn, "active");
    assert_eq!(st.login_status, "chatgpt");
    state.clear_active(&corr).unwrap();

    // 5. Logout transitions SignedOut -> AlreadySignedOut cleanly.
    assert_eq!(
        auth::logout_profile(&cli, Some(&profile)).unwrap(),
        LogoutOutcome::SignedOut
    );
    assert_eq!(
        auth::logout_profile(&cli, Some(&profile)).unwrap(),
        LogoutOutcome::AlreadySignedOut
    );
    let after_logout = doctor::run(&ctx);
    assert!(after_logout.has_failures());
    assert_eq!(
        after_logout
            .checks
            .iter()
            .find(|c| c.id == "authentication")
            .unwrap()
            .status,
        CheckStatus::Fail
    );

    // 6. Missing CLI fails closed on native_cli, authentication, and network.
    let missing_ctx = Context {
        cli: &root.path().join("missing-cli"),
        state_root: &state.root,
        t3_database: Some(&db),
        isolated: true,
        offline: false,
    };
    let missing_report = doctor::run(&missing_ctx);
    assert!(missing_report.has_failures());
    assert_eq!(
        missing_report
            .checks
            .iter()
            .find(|c| c.id == "native_cli")
            .unwrap()
            .status,
        CheckStatus::Fail
    );
}

#[test]
fn staged_registry_manifest_matches_adapter_identity() {
    let manifest =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../registry/dots-acp/agent.json");
    if !manifest.exists() {
        return;
    }
    let parsed: Value = serde_json::from_str(&fs::read_to_string(&manifest).unwrap()).unwrap();
    assert_eq!(parsed["id"], dots_acp::ADAPTER_ID);
    assert_eq!(parsed["name"], dots_acp::ADAPTER_DISPLAY_NAME);
}

#[test]
fn standalone_diagnostics_only_probe_the_client_store_on_request() {
    let home = tempfile::tempdir().unwrap();
    let db = home.path().join(".t3/userdata/statev2.sqlite");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    fs::write(db, b"fixture").unwrap();
    for flags in [&["--check"][..], &["status"], &["doctor", "--offline"]] {
        for compat in [false, true] {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_dots-acp"));
            cmd.env("HOME", home.path())
                .env_remove("DOTS_ACP_STATE_DIR")
                .args(flags);
            if compat {
                cmd.arg("--t3-compat");
            }
            if flags[0] != "--check" {
                let raw = cmd.output().unwrap().stdout;
                let s = String::from_utf8(raw).unwrap().to_lowercase();
                assert!(!s.is_empty());
                assert_eq!(s.contains("t3"), compat);
                cmd.arg("--json");
            }
            let v: Value = serde_json::from_slice(&cmd.output().unwrap().stdout).unwrap();
            assert_eq!(v.to_string().contains("\"t3_store_present\":true"), compat);
            if !compat {
                assert!(!v.to_string().to_lowercase().contains("t3"));
            }
        }
    }
}

#[test]
fn state_defaults_keep_upgrades_and_explicit_paths_separate() {
    for legacy in [true, false] {
        let home = tempfile::tempdir().unwrap();
        let old = home.path().join(".local/state/t3-dots-acp");
        let new = home.path().join(".local/state/dots-acp");
        if legacy {
            State::open(old.clone()).unwrap();
        }
        let init = |env_path: Option<&std::path::Path>, arg: Option<&std::path::Path>| {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_dots-acp"));
            cmd.env("HOME", home.path())
                .env_remove("DOTS_ACP_STATE_DIR");
            if let Some(p) = env_path {
                cmd.env("DOTS_ACP_STATE_DIR", p);
            }
            if let Some(p) = arg {
                cmd.arg("--state-dir").arg(p);
            }
            assert!(cmd.output().unwrap().status.success());
        };
        let explicit = home.path().join("explicit");
        let from_env = home.path().join("env");
        init(Some(&from_env), Some(&explicit));
        assert!(explicit.is_dir() && !from_env.exists());
        init(Some(&from_env), None);
        assert!(from_env.is_dir() && !new.exists());
        init(None, None);
        assert_eq!(new.is_dir(), !legacy);
        assert_eq!(old.is_dir(), legacy);
        assert!(!home.path().join(".t3").exists());
    }
}
