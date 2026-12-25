//! CLI entry point. No state writes in passive diagnostics.

#[cfg(feature = "daily-usage")]
use dots_acp::quota::{self, UsageStatus};
use dots_acp::{
    auth::{self, LogoutOutcome, NativeAuth},
    doctor,
    engine::NativeEngine,
    receipt::{Store, DEFAULT_PROVIDER},
    router::{self, ProtocolMode, ServeConfig},
    server::Options,
    state::State,
    transport::{NativeTransport, TransportPolicy},
};
use serde_json::json;
use std::{
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

fn help_text() -> String {
    #[cfg(feature = "daily-usage")]
    let usage_help = "  dots-acp usage [OPTIONS]              Query Dots daily usage (read-only)\n";
    #[cfg(not(feature = "daily-usage"))]
    let usage_help = "";
    format!("\
dots-acp — Standalone macOS ACP adapter for the native ChatGPT Dot

Usage:
  dots-acp [SERVER_OPTIONS]             Start the ACP v1 stdio server (stable default)
  dots-acp login [OPTIONS]              Sign in to ChatGPT via the native CLI
  dots-acp logout [OPTIONS]             Sign out via the native CLI
  dots-acp status [OPTIONS]             Show adapter, native CLI, and login status
{usage_help}  dots-acp doctor [OPTIONS]             Run comprehensive health & compatibility diagnostics
  dots-acp --version | -V               Print adapter version
  dots-acp --help | -h                  Show this help message

Command Options:
  --device-auth                         Use device authorization flow (with 'login')
  --json                                Emit machine-readable JSON for diagnostics
  --offline                             Skip network reachability probe ('doctor')
  --isolated-profile                    Use an adapter-private native login profile
  --state-dir PATH                      Absolute path for private adapter state

Server Options:
  --experimental-acp-v2                 Enable experimental ACP v1/v2 auto-negotiation (preview)
  --acp-v1                              Pin server to ACP v1 only (default)
  --acp-v2                              Pin server to experimental ACP v2 only (preview)
  --logical-sessions                    Logical session framing (default)

Optional Client Integrations:
  --t3-compat                           T3 Code diagnostics (status, doctor, --check)
                                        or ACP v1 server (requires --logical-sessions)
  --t3-provider-id ID                   T3 provider instance identifier (requires --t3-compat)

Legacy Compatibility Flags:
  --check                               Passive JSON environment check
  --login | --login-status              Isolated-profile login commands")
}

fn print_help() {
    println!("{}", help_text());
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Command {
    #[default]
    Serve,
    Login,
    Logout,
    Status,
    #[cfg(feature = "daily-usage")]
    Usage,
    Doctor,
}

#[derive(Default)]
struct Args {
    command: Command,
    check: bool,
    version: bool,
    help: bool,
    isolated: bool,
    legacy_login: bool,
    legacy_login_status: bool,
    device: bool,
    json: bool,
    offline: bool,
    v1: bool,
    v2: bool,
    experimental_v2: bool,
    logical: bool,
    t3: bool,
    state: Option<PathBuf>,
    provider: Option<String>,
}

fn parse() -> Result<Args, String> {
    parse_from(std::env::args_os().skip(1))
}

fn parse_from<I, S>(iter: I) -> Result<Args, String>
where
    I: IntoIterator<Item = S>,
    S: Into<std::ffi::OsString>,
{
    let mut args = Args::default();
    let mut it = iter.into_iter().map(Into::into).peekable();
    if let Some(first) = it.peek().and_then(|v| v.to_str()) {
        match first {
            "login" => {
                args.command = Command::Login;
                it.next();
            }
            "logout" => {
                args.command = Command::Logout;
                it.next();
            }
            "status" => {
                args.command = Command::Status;
                it.next();
            }
            #[cfg(feature = "daily-usage")]
            "usage" => {
                args.command = Command::Usage;
                it.next();
            }
            "doctor" => {
                args.command = Command::Doctor;
                it.next();
            }
            s if !s.starts_with('-') => {
                return Err(format!("Unknown command '{s}'. Run 'dots-acp --help'."));
            }
            _ => {}
        }
    }
    while let Some(arg) = it.next() {
        match arg.to_str() {
            Some("--check") => args.check = true,
            Some("--version" | "-V") => args.version = true,
            Some("--help" | "-h") => args.help = true,
            Some("--isolated-profile") => args.isolated = true,
            Some("--login") => args.legacy_login = true,
            Some("--login-status") => args.legacy_login_status = true,
            Some("--device-auth") => args.device = true,
            Some("--json") => args.json = true,
            Some("--offline") => args.offline = true,
            Some("--acp-v1") => args.v1 = true,
            Some("--acp-v2") => args.v2 = true,
            Some("--experimental-acp-v2") => args.experimental_v2 = true,
            Some("--logical-sessions") => args.logical = true,
            Some("--t3-compat") => args.t3 = true,
            Some("--t3-provider-id") => {
                args.provider = Some(
                    it.next()
                        .and_then(|v| v.into_string().ok())
                        .ok_or("--t3-provider-id requires an identifier")?,
                )
            }
            Some("--state-dir") => {
                args.state = Some(PathBuf::from(
                    it.next().ok_or("--state-dir requires a path")?,
                ))
            }
            _ => return Err("Unknown argument. Run 'dots-acp --help'.".into()),
        }
    }
    if args.help {
        return Ok(args);
    }
    if args.command != Command::Serve {
        if args.version || args.check || args.legacy_login || args.legacy_login_status {
            return Err("Cannot combine subcommand with legacy action flags".into());
        }
        if args.v1
            || args.v2
            || args.experimental_v2
            || args.logical
            || (args.t3 && !matches!(args.command, Command::Status | Command::Doctor))
            || args.provider.is_some()
        {
            return Err("Server options cannot be used with this subcommand".into());
        }
    }
    if args.json
        && matches!(
            args.command,
            Command::Serve | Command::Login | Command::Logout
        )
    {
        return Err("--json is only supported with diagnostic commands".into());
    }
    if args.offline && args.command != Command::Doctor {
        return Err("--offline is only supported with 'doctor'".into());
    }
    let proto_flags =
        usize::from(args.v1) + usize::from(args.v2) + usize::from(args.experimental_v2);
    if proto_flags > 1 {
        return Err(
            "Choose at most one protocol mode (--acp-v1, --experimental-acp-v2, or --acp-v2)"
                .into(),
        );
    }
    if (args.v2 || args.experimental_v2) && args.t3 {
        return Err("ACP v2 requires standalone mode".into());
    }
    if args.t3 && !args.logical && args.command == Command::Serve && !args.check {
        return Err("--t3-compat requires --logical-sessions".into());
    }
    if args.provider.as_ref().is_some_and(|id| {
        !args.t3
            || id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
    }) {
        return Err("Invalid T3 provider identifier; requires --t3-compat".into());
    }
    if args.device && args.command != Command::Login && !args.legacy_login {
        return Err("--device-auth requires 'login' or --login".into());
    }
    if args.legacy_login && args.legacy_login_status {
        return Err("Choose login or login-status".into());
    }
    if (args.legacy_login || args.legacy_login_status) && !args.isolated {
        return Err("Legacy --login/--login-status require --isolated-profile (or use 'dots-acp login' / 'dots-acp status')".into());
    }
    if args.check && (args.legacy_login || args.legacy_login_status) {
        return Err("Choose passive check or login command".into());
    }
    if args.state.as_ref().is_some_and(|p| !p.is_absolute()) {
        return Err("--state-dir must be absolute".into());
    }
    Ok(args)
}

enum Outcome {
    Ok,
    SilentFail,
    Error(String),
}

fn state_root(args: &Args, home: &Path) -> PathBuf {
    args.state
        .clone()
        .or_else(|| std::env::var_os("DOTS_ACP_STATE_DIR").map(PathBuf::from))
        .unwrap_or_else(|| {
            // Keep existing profiles, locks and pending turns together. Never copy
            // live SQLite files. Let State::open reject unsafe paths as usual.
            let base = home.join(".local/state");
            let current = base.join("dots-acp");
            let legacy = base.join("t3-dots-acp");
            let missing = |path: &Path| {
                path.symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            };
            if missing(&current) && !missing(&legacy) {
                legacy
            } else {
                current
            }
        })
}

fn protocol_mode(args: &Args) -> ProtocolMode {
    if args.v2 {
        ProtocolMode::V2Only
    } else if args.experimental_v2 {
        ProtocolMode::Auto
    } else {
        ProtocolMode::V1Only
    }
}

fn run() -> Outcome {
    let args = match parse() {
        Ok(a) => a,
        Err(e) => return Outcome::Error(e),
    };
    if args.help {
        print_help();
        return Outcome::Ok;
    }
    if args.version {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Outcome::Ok;
    }
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Outcome::Error("HOME is unavailable".into());
    };
    let cli = PathBuf::from(auth::CLI);
    let database = args.t3.then(|| home.join(".t3/userdata/statev2.sqlite"));
    let root = state_root(&args, &home);

    if args.check {
        let policy = match TransportPolicy::from_env() {
            Ok(p) => p,
            Err(e) => return Outcome::Error(e.message.to_string()),
        };
        let limits = match dots_acp::continuity::Limits::from_env() {
            Ok(l) => l,
            Err(e) => return Outcome::Error(e.into()),
        };
        let mut check = json!({
            "max_reply_bytes":limits.max_reply_bytes,
            "auto_continue_max_rounds":limits.auto_continue_max_rounds,
            "input_chunk_chars":limits.input_chunk_chars,
            "version":env!("CARGO_PKG_VERSION"),
            "platform_supported":cfg!(target_os="macos"),
            "native_cli_present":auth::native_present(&cli),
            "terminal_dependency_present":true,
            "dot_authentication":"unverified",
            "release_status":dots_acp::RELEASE_STATUS,
            "transport_timeouts_s":{
                "turn":policy.hard_limit.as_secs(),
                "idle_without_final":policy.idle_without_final.as_secs(),
                "unknown_without_progress":policy.unknown_without_progress.as_secs()
            }
        });
        if let Some(db) = database {
            check["t3_store_present"] = db.is_file().into();
        }
        println!("{check}");
        return Outcome::Ok;
    }

    match args.command {
        Command::Status => {
            let ctx = doctor::Context {
                cli: &cli,
                state_root: &root,
                t3_database: database.as_deref(),
                isolated: args.isolated,
                offline: true,
            };
            let report = doctor::status(&ctx);
            if args.json {
                println!("{}", report.to_json());
            } else {
                print!("{}", report.render_human());
            }
            return Outcome::Ok;
        }
        #[cfg(feature = "daily-usage")]
        Command::Usage => {
            let profile = args.isolated.then(|| root.join("native-login"));
            let daily = quota::probe_daily_usage(&cli, profile.as_deref());
            if args.json {
                println!("{}", daily.to_json());
            } else {
                print!("{}", daily.render_human());
            }
            return if daily.status == UsageStatus::ProbeFailed {
                Outcome::SilentFail
            } else {
                Outcome::Ok
            };
        }
        Command::Doctor => {
            let ctx = doctor::Context {
                cli: &cli,
                state_root: &root,
                t3_database: database.as_deref(),
                isolated: args.isolated,
                offline: args.offline,
            };
            let report = doctor::run(&ctx);
            if args.json {
                println!("{}", report.to_json());
            } else {
                print!("{}", report.render_human());
            }
            return if report.has_failures() {
                Outcome::SilentFail
            } else {
                Outcome::Ok
            };
        }
        Command::Login => {
            if !cfg!(target_os = "macos") {
                return Outcome::Error(
                    "This adapter requires macOS and the native ChatGPT app".into(),
                );
            }
            if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
                return Outcome::Error("Open an interactive terminal for login".into());
            }
            unsafe {
                libc::umask(0o077);
            }
            let result = if args.isolated {
                let state = match State::open(root) {
                    Ok(s) => s,
                    Err(_) => return Outcome::Error("Unsafe Dots ACP state directory".into()),
                };
                let auth = NativeAuth::new(state, cli);
                auth.login(args.device).map_err(|e| e.to_string())
            } else {
                auth::login_interactive(&cli, None, args.device).map_err(|e| e.to_string())
            };
            return match result {
                Ok(true) => {
                    println!("Native ChatGPT login configured; Dot backend access not verified.");
                    Outcome::Ok
                }
                Ok(false) => Outcome::Error("Native ChatGPT login did not complete.".into()),
                Err(e) => Outcome::Error(e),
            };
        }
        Command::Logout => {
            if !cfg!(target_os = "macos") {
                return Outcome::Error(
                    "This adapter requires macOS and the native ChatGPT app".into(),
                );
            }
            let profile = args.isolated.then(|| root.join("native-login"));
            return match auth::logout_profile(&cli, profile.as_deref()) {
                Ok(LogoutOutcome::SignedOut) => {
                    println!("Signed out of native ChatGPT CLI.");
                    Outcome::Ok
                }
                Ok(LogoutOutcome::AlreadySignedOut) => {
                    println!("Already signed out.");
                    Outcome::Ok
                }
                Ok(LogoutOutcome::Failed) => {
                    Outcome::Error("Native ChatGPT logout did not complete.".into())
                }
                Err(e) => Outcome::Error(e.to_string()),
            };
        }
        Command::Serve => {}
    }

    if !cfg!(target_os = "macos") {
        return Outcome::Error("This adapter requires macOS and the native ChatGPT app".into());
    }
    if !args.legacy_login && !args.legacy_login_status {
        if let Err(e) = TransportPolicy::from_env() {
            return Outcome::Error(e.message.to_string());
        }
    }
    unsafe {
        libc::umask(0o077);
    }
    let state = match State::open(root) {
        Ok(s) => s,
        Err(_) => return Outcome::Error("Unsafe Dots ACP state directory".into()),
    };
    let auth = args
        .isolated
        .then(|| NativeAuth::new(state.clone(), cli.clone()));
    if let Some(auth) = auth.as_ref() {
        if args.legacy_login_status {
            println!(
                "{}",
                json!({"native_login":auth.status(),"dot_access":"unverified"})
            );
            return Outcome::Ok;
        }
        if args.legacy_login {
            return match auth.login(args.device) {
                Ok(true) => {
                    println!("Native ChatGPT login configured; Dot backend access not verified.");
                    Outcome::Ok
                }
                Ok(false) => Outcome::Error("Native ChatGPT login did not complete.".into()),
                Err(e) => Outcome::Error(e.to_string()),
            };
        }
    }
    let isolated_profile = match auth.as_ref().map(NativeAuth::profile).transpose() {
        Ok(p) => p,
        Err(_) => return Outcome::Error("Unsafe native credential directory".into()),
    };
    let transport = NativeTransport {
        cli,
        state: state.clone(),
        isolated_profile,
    };
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for sig in [
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGHUP,
    ] {
        if let Err(e) = signal_hook::flag::register(sig, shutdown.clone()) {
            return Outcome::Error(e.to_string());
        }
    }
    let mode = protocol_mode(&args);
    let backend = Arc::new(NativeEngine {
        store: Store {
            database: database.unwrap_or_default(),
            state,
            provider: args.provider.unwrap_or_else(|| DEFAULT_PROVIDER.into()),
        },
        transport,
        auth,
        t3_compat: args.t3,
    });
    let out = match dots_acp::rpc_io::BoundedStdout::new() {
        Ok(out) => out,
        Err(e) => return Outcome::Error(e.to_string()),
    };
    let state_ref = backend.store.state.clone();
    match router::serve_io(
        io::stdin(),
        out,
        backend,
        ServeConfig {
            mode,
            state: &state_ref,
            isolated: args.isolated,
            v1_options: Options {
                logical: true,
                t3_compat: args.t3,
            },
        },
        shutdown,
    ) {
        Ok(()) => Outcome::Ok,
        Err(e) => Outcome::Error(e),
    }
}

fn main() -> ExitCode {
    match run() {
        Outcome::Ok => ExitCode::SUCCESS,
        Outcome::SilentFail => ExitCode::FAILURE,
        Outcome::Error(msg) => {
            eprintln!("{msg}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_server_mode_is_stable_acp_v1() {
        let args = parse_from(["--isolated-profile"]).unwrap();
        assert_eq!(args.command, Command::Serve);
        assert!(args.isolated);
        assert_eq!(protocol_mode(&args), ProtocolMode::V1Only);
    }

    #[test]
    fn acp_v2_flags_select_expected_protocol_modes() {
        let auto = parse_from(["--experimental-acp-v2", "--isolated-profile"]).unwrap();
        assert_eq!(protocol_mode(&auto), ProtocolMode::Auto);
        assert!(auto.isolated);

        let v2_only = parse_from(["--acp-v2"]).unwrap();
        assert_eq!(protocol_mode(&v2_only), ProtocolMode::V2Only);

        let v1_only = parse_from(["--acp-v1"]).unwrap();
        assert_eq!(protocol_mode(&v1_only), ProtocolMode::V1Only);
    }

    #[test]
    fn conflicting_and_unsupported_acp_v2_flag_combinations_fail_closed() {
        for bad in [
            vec!["--acp-v1", "--acp-v2"],
            vec!["--acp-v1", "--experimental-acp-v2"],
            vec!["--experimental-acp-v2", "--acp-v2"],
            vec!["--experimental-acp-v2", "--logical-sessions", "--t3-compat"],
            vec!["--acp-v2", "--logical-sessions", "--t3-compat"],
            vec!["doctor", "--experimental-acp-v2"],
            vec!["status", "--acp-v2"],
        ] {
            assert!(
                parse_from(bad.clone()).is_err(),
                "expected parse failure for {bad:?}"
            );
        }
    }

    #[test]
    fn help_text_documents_acp_v2_preview_flags() {
        let help = help_text();
        for needle in ["--experimental-acp-v2", "--acp-v1", "--acp-v2"] {
            assert!(help.contains(needle), "missing {needle} in help text");
        }
    }
}
