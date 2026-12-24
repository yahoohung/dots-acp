//! Session-owned stdio MCP connections. No shell, inherited credentials, or stderr relay.
use crate::rpc;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet},
    io::{self, Read, Write},
    os::unix::{io::AsRawFd, process::CommandExt},
    path::Path,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

const LIMIT: usize = 1024 * 1024;
const INVALID: &str = "Invalid stdio MCP server configuration";
const DOWN: &str = "MCP transport closed or invalid response";
const TIMEOUT: &str = "MCP request timed out or was cancelled";
type Result<T> = std::result::Result<T, &'static str>;

struct Peer {
    child: Child,
    buffer: Vec<u8>,
    sequence: u64,
    tools: BTreeMap<String, Value>,
    secrets: Vec<String>,
}

impl Drop for Peer {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        // The subprocess owns a new process group. Terminate any helpers
        // still holding pipes before reaping the group leader.
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn nonblocking(fd: i32) -> Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(DOWN);
    }
    Ok(())
}
fn check(until: Instant, cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Acquire) || Instant::now() >= until {
        Err(TIMEOUT)
    } else {
        Ok(())
    }
}

impl Peer {
    fn send(&mut self, msg: Value, until: Instant, cancel: &AtomicBool) -> Result<()> {
        let mut buf = serde_json::to_vec(&msg).map_err(|_| DOWN)?;
        if buf.len() > LIMIT {
            return Err("MCP message too large");
        }
        buf.push(b'\n');
        let mut rest = buf.as_slice();
        let input = self.child.stdin.as_mut().ok_or(DOWN)?;
        while !rest.is_empty() {
            check(until, cancel)?;
            match input.write(rest) {
                Ok(0) => return Err(DOWN),
                Ok(n) => rest = &rest[n..],
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(8))
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(DOWN),
            }
        }
        Ok(())
    }
    fn read(&mut self, until: Instant, cancel: &AtomicBool) -> Result<Value> {
        let mut block = [0; 8192];
        let output = self.child.stdout.as_mut().ok_or(DOWN)?;
        let mut checked = 0;
        loop {
            check(until, cancel)?;
            if let Some(n) = self.buffer[checked..].iter().position(|&c| c == b'\n') {
                let end = checked + n;
                if end > LIMIT {
                    return Err(DOWN);
                }
                let msg = rpc::unique_json(&self.buffer[..end]).map_err(|_| DOWN)?;
                self.buffer.drain(..=end);
                return Ok(msg);
            }
            checked = self.buffer.len();
            if checked > LIMIT {
                return Err(DOWN);
            }
            match output.read(&mut block) {
                Ok(0) => return Err(DOWN),
                Ok(n) => self.buffer.extend_from_slice(&block[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(8))
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(DOWN),
            }
        }
    }
    fn request(
        &mut self,
        method: &str,
        params: Value,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<Value> {
        self.sequence += 1;
        let id = self.sequence;
        self.send(
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
            until,
            cancel,
        )?;
        loop {
            let msg = self.read(until, cancel)?;
            if msg["jsonrpc"] != "2.0" {
                return Err(DOWN);
            }
            if let Some(name) = msg["method"].as_str() {
                if let Some(mid) = msg.get("id") {
                    let reply = if name == "ping" {
                        json!({"jsonrpc":"2.0","id":mid,"result":{}})
                    } else {
                        json!({"jsonrpc":"2.0","id":mid,"error":{"code":-32601,"message":"Unsupported MCP method"}})
                    };
                    self.send(reply, until, cancel)?;
                }
                continue;
            }
            if msg["id"] != id || msg.get("error").is_some() || !msg["result"].is_object() {
                return Err(DOWN);
            }
            let mut result = msg["result"].clone();
            self.redact(&mut result)?;
            return Ok(result);
        }
    }
    fn redact(&self, v: &mut Value) -> Result<()> {
        match v {
            Value::Object(obj) => {
                for (key, value) in obj.iter_mut() {
                    // Replacing keys could alias two properties or change a schema.
                    if self
                        .secrets
                        .iter()
                        .any(|s| key == s || (s.len() >= 6 && key.contains(s)))
                    {
                        return Err("MCP response contains private configuration");
                    }
                    self.redact(value)?;
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.redact(item)?;
                }
            }
            Value::String(s) => {
                for secret in &self.secrets {
                    if s == secret || (secret.len() >= 6 && s.contains(secret)) {
                        *s = s.replace(secret, "[redacted]");
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn start(config: &Value, cwd: &Path, until: Instant, cancel: &AtomicBool) -> Result<Self> {
        if config.get("type").is_some_and(|t| t != "stdio") {
            return Err(INVALID);
        }
        let executable = config["command"]
            .as_str()
            .filter(|s| !s.is_empty() && !s.contains('\0'))
            .ok_or(INVALID)?;
        let mut cmd = Command::new(executable);
        cmd.current_dir(cwd).env_clear().process_group(0);
        for key in ["HOME", "PATH", "LANG", "USER", "TMPDIR", "LC_ALL"] {
            if let Some(v) = std::env::var_os(key) {
                cmd.env(key, v);
            }
        }
        for arg in config["args"].as_array().ok_or(INVALID)? {
            cmd.arg(arg.as_str().ok_or(INVALID)?);
        }
        let mut secrets = vec![];
        let mut names = HashSet::new();
        for item in config["env"].as_array().ok_or(INVALID)? {
            let k = item["name"]
                .as_str()
                .filter(|k| !k.is_empty() && !k.contains(['=', '\0']))
                .ok_or(INVALID)?;
            if !names.insert(k) {
                return Err(INVALID);
            }
            let v = item["value"].as_str().ok_or(INVALID)?;
            if !v.is_empty() {
                secrets.push(v.to_owned());
            }
            cmd.env(k, v);
        }
        let child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "Cannot launch stdio MCP server")?;
        let mut peer = Self {
            child,
            buffer: vec![],
            sequence: 0,
            tools: BTreeMap::new(),
            secrets,
        };
        nonblocking(peer.child.stdout.as_ref().ok_or(DOWN)?.as_raw_fd())?;
        nonblocking(peer.child.stdin.as_ref().ok_or(DOWN)?.as_raw_fd())?;
        let params = json!({
            "protocolVersion":"2025-11-25","capabilities":{},
            "clientInfo":{"name":"dots-acp","version":env!("CARGO_PKG_VERSION")}
        });
        let r = peer.request("initialize", params, until, cancel)?;
        if !matches!(
            r["protocolVersion"].as_str(),
            Some("2025-11-25" | "2025-06-18" | "2025-03-26" | "2024-11-05")
        ) || !r["capabilities"].is_object()
            || !r["serverInfo"]["name"].is_string()
            || !r["serverInfo"]["version"].is_string()
        {
            return Err("Incompatible MCP handshake");
        }
        peer.send(
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            until,
            cancel,
        )?;
        if r["capabilities"]["tools"].is_object() {
            let mut params = json!({});
            let mut cursors = HashSet::new();
            let mut catalog_size = 0;
            loop {
                let page = peer.request("tools/list", params, until, cancel)?;
                for tool in page["tools"].as_array().ok_or(DOWN)? {
                    catalog_size += tool.to_string().len();
                    if catalog_size > 65536 {
                        return Err("MCP catalog exceeds the native context limit");
                    }
                    let name = tool["name"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
                        .ok_or(DOWN)?;
                    if tool["inputSchema"]["type"] != "object"
                        || peer.tools.len() >= 1024
                        || peer.tools.insert(name.to_string(), tool.clone()).is_some()
                    {
                        return Err(DOWN);
                    }
                }
                let Some(cursor) = page.get("nextCursor") else {
                    break;
                };
                let cursor = cursor.as_str().ok_or(DOWN)?;
                if cursors.len() >= 64 || !cursors.insert(cursor.to_owned()) {
                    return Err(DOWN);
                }
                params = json!({"cursor":cursor});
            }
        }
        Ok(peer)
    }
}

#[derive(Default)]
pub(crate) struct Servers(BTreeMap<String, Peer>);
impl Servers {
    pub fn connect(config: &[Value], cwd: &Path, cancel: &AtomicBool) -> Result<Self> {
        let until = Instant::now() + Duration::from_secs(8);
        let mut peers = BTreeMap::new();
        for item in config {
            let name = item["name"]
                .as_str()
                .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
                .ok_or(INVALID)?;
            if peers.contains_key(name) || peers.len() >= 32 {
                return Err(INVALID);
            }
            check(until, cancel)?;
            peers.insert(name.to_owned(), Peer::start(item, cwd, until, cancel)?);
        }
        Ok(Self(peers))
    }
    pub fn connect_best_effort(config: &[Value], cwd: &Path, cancel: &AtomicBool) -> Self {
        let until = Instant::now() + Duration::from_secs(8);
        let mut peers = BTreeMap::new();
        for item in config {
            if let (Some(name), Ok(peer)) =
                (item["name"].as_str(), Peer::start(item, cwd, until, cancel))
            {
                peers.insert(name.to_owned(), peer);
            }
        }
        Self(peers)
    }
    pub fn catalog(&self) -> Vec<Value> {
        let mut catalog = Vec::new();
        for (server, peer) in &self.0 {
            for tool in peer.tools.values() {
                catalog.push(json!({
                    "server":server,"tool":tool["name"],
                    "description":tool["description"],"inputSchema":tool["inputSchema"]
                }));
            }
        }
        catalog
    }
    pub fn contains(&self, server: &str, tool: &str) -> bool {
        self.0
            .get(server)
            .is_some_and(|p| p.tools.contains_key(tool))
    }
    pub fn call(
        &mut self,
        server: &str,
        tool: &str,
        args: &Value,
        cancel: &AtomicBool,
    ) -> Result<Value> {
        if !args.is_object() || !self.contains(server, tool) {
            return Err("Unknown session tool or invalid arguments");
        }
        let peer = self.0.get_mut(server).ok_or(INVALID)?;
        let response = peer.request(
            "tools/call",
            json!({"name":tool,"arguments":args}),
            Instant::now() + Duration::from_secs(60),
            cancel,
        );
        if response.is_err() {
            // A late reply or a partially written request must never be reused.
            self.0.remove(server);
        }
        let output = response?;
        if !output["content"].is_array()
            || output.get("isError").is_some_and(|v| !v.is_boolean())
            || output
                .get("structuredContent")
                .is_some_and(|v| !v.is_object())
        {
            return Err("Invalid MCP tool result");
        }
        Ok(output)
    }
}
