//! CLI entry point. No state writes in passive diagnostics.

#[cfg(feature = "daily-usage")]
use dots_acp::quota::{self, UsageStatus};
use dots_acp::{
    auth::{self, LogoutOutcome, NativeAuth},
    doctor,
    engine::NativeEngine,
    receipt::{Store, DEFAULT_PROVIDER},
    server::{self, Options},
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

fn print_help() {
    #[cfg(feature = "daily-usage")]
    let usage_help = "  dots-acp usage [OPTIONS]              Query Dots daily usage (read-only)\n";
    #[cfg(not(feature = "daily-usage"))]
    let usage_help = "";
    println!("\
dots-acp — Standalone macOS ACP adapter for the native ChatGPT Dot

Usage:
  dots-acp [SERVER_OPTIONS]             Start the ACP v1 stdio server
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
  --logical-sessions                    Logical session framing (default)
  --t3-compat                           Enable T3 compatibility mode (requires --logical-sessions)
  --t3-provider-id ID                   T3 provider instance identifier (requires --t3-compat)

Legacy Compatibility Flags:
  --check                               Passive JSON environment check
  --login | --login-status              Isolated-profile login commands");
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
    logical: bool,
    t3: bool,
    state: Option<PathBuf>,
    provider: Option<String>,
}

fn parse() -> Result<Args, String> {
    let mut args = Args::default();
    let mut it = std::env::args_os().skip(1).peekable();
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
        if args.logical || args.t3 || args.provider.is_some() {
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
    if args.t3 && !args.logical {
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
        .unwrap_or_else(|| home.join(".local/state/t3-dots-acp"))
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
    let database = home.join(".t3/userdata/statev2.sqlite");
    let root = state_root(&args, &home);

    if args.check {
        let policy = match TransportPolicy::from_env() {
            Ok(p) => p,
            Err(e) => return Outcome::Error(e.message.to_string()),
        };
        println!(
            "{}",
            json!({"version":env!("CARGO_PKG_VERSION"),"platform_supported":cfg!(target_os="macos"),"native_cli_present":auth::native_present(&cli),"terminal_dependency_present":true,"t3_store_present":database.is_file(),"dot_authentication":"unverified","release_status":dots_acp::RELEASE_STATUS,"transport_timeouts_s":{"turn":policy.hard_limit.as_secs(),"idle_without_final":policy.idle_without_final.as_secs(),"unknown_without_progress":policy.unknown_without_progress.as_secs()}})
        );
        return Outcome::Ok;
    }

    match args.command {
        Command::Status => {
            let ctx = doctor::Context {
                cli: &cli,
                state_root: &root,
                t3_database: &database,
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
                t3_database: &database,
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
    let backend = Arc::new(NativeEngine {
        store: Store {
            database,
            state,
            provider: args.provider.unwrap_or_else(|| DEFAULT_PROVIDER.into()),
        },
        transport,
        auth,
        t3_compat: args.t3,
    });
    match server::serve_with_shutdown(
        std::io::BufReader::new(io::stdin()),
        match dots_acp::rpc_io::BoundedStdout::new() {
            Ok(out) => out,
            Err(e) => return Outcome::Error(e.to_string()),
        },
        backend,
        Options {
            logical: true,
            t3_compat: args.t3,
        },
        shutdown,
    ) {
        Ok(()) => Outcome::Ok,
        Err(e) => Outcome::Error(e.to_string()),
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
