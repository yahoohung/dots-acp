//! Native CLI authentication. Credential contents are never opened.

use crate::state::{private_dir, State};
use serde_json::{json, Value};
use std::{
    fs,
    io::{self, IsTerminal, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

pub const CLI: &str =
    "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex";
const STORE: &str = "cli_auth_credentials_store=\"file\"";
pub fn native_present(cli: &Path) -> bool {
    fs::metadata(cli).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogoutOutcome {
    SignedOut,
    AlreadySignedOut,
    Failed,
}
#[derive(Clone)]
pub struct NativeAuth {
    pub cli: PathBuf,
    pub state: State,
}
fn drain_pipe(
    pipe: Option<impl Read + Send + 'static>,
    limit: usize,
) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut reader) = pipe {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = reader.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                if buf.len() < limit {
                    let take = (limit - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..take]);
                }
            }
        }
        buf
    })
}
pub(crate) type CapturedOutput = (ExitStatus, Vec<u8>, Vec<u8>);
pub(crate) fn run_captured(
    cmd: &mut Command,
    timeout: Duration,
    limit: usize,
) -> io::Result<Option<CapturedOutput>> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout_reader = drain_pipe(child.stdout.take(), limit);
    let stderr_reader = drain_pipe(child.stderr.take(), limit);
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(exit) = child.try_wait()? {
            break exit;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(50));
    };
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    Ok(Some((status, stdout, stderr)))
}
fn own_private_meta(m: &fs::Metadata) -> bool {
    m.uid() == unsafe { libc::getuid() } && m.mode() & 0o077 == 0
}
/// Inspect an isolated credential profile without creating directories.
/// Returns `Ok(false)` when the profile does not exist yet.
pub fn validate_profile_readonly(profile: &Path) -> io::Result<bool> {
    if !profile.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unsafe credential directory",
        ));
    }
    let meta = match fs::symlink_metadata(profile) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if !meta.is_dir() || !own_private_meta(&meta) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unsafe credential directory",
        ));
    }
    match fs::symlink_metadata(profile.join("auth.json")) {
        Ok(m) if !m.is_file() || !own_private_meta(&m) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unsafe credential file",
        )),
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(true),
    }
}
pub(crate) fn base_command(
    cli: &Path,
    isolated_profile: Option<&Path>,
    keep_proxy: bool,
) -> Command {
    let mut cmd = Command::new(cli);
    cmd.env_clear();
    for key in ["HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "TERM"] {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    if keep_proxy {
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "NO_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "no_proxy",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
        ] {
            if let Some(v) = std::env::var_os(key) {
                cmd.env(key, v);
            }
        }
    }
    cmd.env("PATH", "/opt/homebrew/bin:/usr/bin:/bin");
    if let Some(profile) = isolated_profile {
        cmd.env("CODEX_HOME", profile).current_dir(profile);
    }
    cmd
}
pub fn cli_version(cli: &Path) -> Option<String> {
    if !native_present(cli) {
        return None;
    }
    let mut cmd = base_command(cli, None, false);
    cmd.arg("--version");
    let (status, stdout, stderr) = run_captured(&mut cmd, Duration::from_secs(5), 4096).ok()??;
    if !status.success() {
        return None;
    }
    let text = if !stdout.is_empty() { stdout } else { stderr };
    let line = String::from_utf8_lossy(&text)
        .lines()
        .find(|l| !l.trim().is_empty())?
        .trim()
        .to_string();
    if line.is_empty() || line.len() > 128 || line.chars().any(char::is_control) {
        None
    } else {
        Some(line)
    }
}
fn parse_login_status(status: ExitStatus, stdout: &[u8], stderr: &[u8]) -> &'static str {
    let lines = format!(
        "{}\n{}",
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr)
    );
    if status.success() && lines.lines().any(|l| l == "Logged in using ChatGPT") {
        "chatgpt"
    } else if !status.success() && lines.lines().any(|l| l == "Not logged in") {
        "signed_out"
    } else if lines
        .lines()
        .any(|l| l.starts_with("Logged in using API key"))
    {
        "api_key_not_supported"
    } else {
        "unknown"
    }
}
/// Passive login status check. Never creates an isolated credential directory.
pub fn check_login_status(cli: &Path, isolated_profile: Option<&Path>) -> &'static str {
    if !native_present(cli) {
        return "unavailable";
    }
    if let Some(profile) = isolated_profile {
        match validate_profile_readonly(profile) {
            Ok(false) => return "signed_out",
            Ok(true) => {}
            Err(_) => return "unknown",
        }
    }
    let mut cmd = base_command(cli, isolated_profile, false);
    cmd.args(["login", "status"]);
    if isolated_profile.is_some() {
        cmd.args(["-c", STORE]);
    }
    match run_captured(&mut cmd, Duration::from_secs(10), 65_536) {
        Ok(Some((status, stdout, stderr))) => parse_login_status(status, &stdout, &stderr),
        _ => "unknown",
    }
}
pub fn login_interactive(
    cli: &Path,
    isolated_profile: Option<&Path>,
    device: bool,
) -> io::Result<bool> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Open an interactive terminal for login",
        ));
    }
    if !native_present(cli) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Native ChatGPT / Codex CLI not found",
        ));
    }
    if check_login_status(cli, isolated_profile) == "chatgpt" {
        return Ok(true);
    }
    let mut cmd = base_command(cli, isolated_profile, true);
    cmd.arg("login");
    if isolated_profile.is_some() {
        cmd.args(["-c", STORE]);
    }
    if device {
        cmd.arg("--device-auth");
    }
    Ok(cmd.status()?.success() && check_login_status(cli, isolated_profile) == "chatgpt")
}
pub fn logout_profile(cli: &Path, isolated_profile: Option<&Path>) -> io::Result<LogoutOutcome> {
    if !native_present(cli) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Native ChatGPT / Codex CLI not found",
        ));
    }
    if let Some(profile) = isolated_profile {
        if !validate_profile_readonly(profile)? {
            return Ok(LogoutOutcome::AlreadySignedOut);
        }
    }
    if check_login_status(cli, isolated_profile) == "signed_out" {
        return Ok(LogoutOutcome::AlreadySignedOut);
    }
    let mut cmd = base_command(cli, isolated_profile, false);
    cmd.arg("logout");
    if isolated_profile.is_some() {
        cmd.args(["-c", STORE]);
    }
    let Some((status, _, _)) = run_captured(&mut cmd, Duration::from_secs(10), 16_384)? else {
        return Ok(LogoutOutcome::Failed);
    };
    if status.success() && check_login_status(cli, isolated_profile) == "signed_out" {
        Ok(LogoutOutcome::SignedOut)
    } else {
        Ok(LogoutOutcome::Failed)
    }
}

impl NativeAuth {
    pub fn new(state: State, cli: PathBuf) -> Self {
        Self { state, cli }
    }
    pub fn profile(&self) -> io::Result<PathBuf> {
        let p = self.state.root.join("native-login");
        private_dir(&p)?;
        let _ = validate_profile_readonly(&p)?;
        Ok(p)
    }
    pub fn status(&self) -> &'static str {
        if !native_present(&self.cli) {
            return "unavailable";
        }
        let Ok(profile) = self.profile() else {
            return "unknown";
        };
        check_login_status(&self.cli, Some(&profile))
    }
    pub fn login(&self, device: bool) -> io::Result<bool> {
        let profile = self.profile()?;
        login_interactive(&self.cli, Some(&profile), device)
    }
    pub fn logout(&self) -> io::Result<LogoutOutcome> {
        let profile = self.state.root.join("native-login");
        logout_profile(&self.cli, Some(&profile))
    }
}
pub fn terminal_methods(params: &Value, enabled: bool) -> Value {
    if enabled && params["clientCapabilities"]["auth"]["terminal"].as_bool() == Some(true) {
        json!([{"id":"chatgpt-terminal","name":"Sign in with ChatGPT","description":"Sign in through the official CLI in a separate local profile.","type":"terminal","args":["--login"]}])
    } else {
        json!([])
    }
}
