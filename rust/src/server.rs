//! ACP v1 stdio session lifecycle. Backend work is isolated from RPC framing.

use crate::{
    engine::Backend,
    history::History,
    mcp::Servers,
    prompt::{self, Prompt, MAX_RPC},
    rpc::{self, Fault},
    rpc_io::{self, Output},
    turn::{Job, Permissions, Session, Turn},
};
use serde_json::{json, Map, Value};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, BufRead, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::RecvTimeoutError,
        Arc, Condvar, Mutex,
    },
    thread,
    time::Duration,
};

pub struct Options {
    pub logical: bool,
    pub t3_compat: bool,
}
type Active = Arc<(Mutex<HashMap<String, VecDeque<Arc<Turn>>>>, Condvar)>;
type Sink<W> = Arc<Output<W>>;
fn send<W: Write>(out: &Sink<W>, value: Value) {
    let _ = out.send(value);
}
fn response<W: Write>(out: &Sink<W>, id: Option<Value>, result: Value) {
    if let Some(id) = id {
        send(out, json!({"id":id,"result":result}));
    }
}
fn error<W: Write>(out: &Sink<W>, id: Option<Value>, code: i32, msg: &str, data: Option<Value>) {
    if let Some(id) = id {
        let mut v = json!({"id":id,"error":{"code":code,"message":msg}});
        if let Some(data) = data {
            v["error"]["data"] = data;
        }
        send(out, v);
    }
}
fn fault<W: Write>(out: &Sink<W>, f: Fault) {
    error(out, Some(f.id), f.code, f.message, None)
}
fn check_auth<W: Write>(
    backend: &dyn Backend,
    out: &Sink<W>,
    id: Option<Value>,
    methods: &Value,
) -> bool {
    match backend.auth_status() {
        None | Some("chatgpt") => true,
        Some("signed_out" | "api_key_not_supported") => {
            error(
                out,
                id,
                -32000,
                "ChatGPT authentication required; API keys are not supported",
                Some(json!({"authMethods":methods})),
            );
            false
        }
        _ => {
            error(
                out,
                id,
                -32603,
                "Unable to verify native ChatGPT authentication",
                None,
            );
            false
        }
    }
}
fn bridge_names(servers: &[Value], t3: bool) -> Option<Vec<Value>> {
    if servers.is_empty() {
        return Some(vec![]);
    }
    if !t3 {
        return None;
    }
    servers
        .iter()
        .map(|s| {
            let name = s["name"].as_str()?;
            if s.get("type").and_then(Value::as_str).unwrap_or("stdio") != "stdio" {
                return None;
            }
            if !s["args"]
                .as_array()?
                .iter()
                .any(|v| v.as_str() == Some("acp-mcp-bridge"))
            {
                return None;
            }
            let env = s["env"].as_array()?;
            if !["T3_ACP_MCP_ENDPOINT", "T3_ACP_MCP_AUTHORIZATION"]
                .iter()
                .all(|n| env.iter().any(|v| v["name"].as_str() == Some(*n)))
            {
                return None;
            }
            Some(json!(name))
        })
        .collect()
}
fn accepts_suggestions(p: &Map<String, Value>) -> bool {
    ["clientCapabilities", "capabilities"].iter().any(|key| {
        p.get(*key)
            .is_some_and(|v| v["session"]["promptSuggestions"].is_object())
    })
}

// Bind a notification to the current queue head once. A finishing head
// consumes the notification too, so it cannot cancel the next turn.
fn cancel_current(active: &Active, sid: &str) -> bool {
    let turns = active.0.lock().unwrap();
    let Some(turn) = turns.get(sid).and_then(VecDeque::front) else {
        return false;
    };
    if !turn.finishing.load(Ordering::Acquire) {
        turn.cancel.store(true, Ordering::Release);
    }
    true
}

// A response can reach the client just before the worker releases its slot.
// Wait only for that handoff, never for a running or queued prompt.
fn busy(active: &Active, sid: &str) -> bool {
    let mut turns = active.0.lock().unwrap();
    while let Some(queue) = turns.get(sid) {
        if queue.len() > 1 || !queue[0].finishing.load(Ordering::Acquire) {
            return true;
        }
        turns = active.1.wait(turns).unwrap();
    }
    false
}

fn run_turn<W: Write>(
    active: Active,
    job: Job<W>,
    id: Option<Value>,
    prompt: Prompt,
    parts: Vec<Value>,
    methods: Value,
) {
    let sid = job.sid.clone();
    let turn = &job.turn;
    {
        let mut turns = active.0.lock().unwrap();
        while !Arc::ptr_eq(turn, &turns[&sid][0]) {
            turns = active.1.wait(turns).unwrap();
        }
    }
    if !turn.cancel.load(Ordering::Acquire)
        && !check_auth(job.backend.as_ref(), &job.out, id.clone(), &methods)
    {
        finish_turn(&active, &sid);
        return;
    }
    let result = job.execute(prompt, &parts);
    turn.finishing.store(true, Ordering::Release);
    let cancelled = turn.cancel.load(Ordering::Acquire) && result.is_err();
    let unknown =
        result.is_err() && job.backend.has_remote_work() && turn.dispatched.load(Ordering::Acquire);
    let state = if unknown || job.backend.unresolved_delivery(&sid) {
        "unknown"
    } else if cancelled {
        "cancelled"
    } else if result.is_err() {
        "failed"
    } else {
        "idle"
    };
    // A queued job cancelled by close never owned a history entry. In
    // particular it must not overwrite an earlier uncertain delivery.
    if turn.begun.load(Ordering::Acquire) && job.history.finish(&sid, state).is_err() {
        error(
            &job.out,
            id,
            -32603,
            "Could not persist terminal state. Check delivery before retrying.",
            None,
        );
    } else if cancelled {
        let mut answer = json!({"stopReason":"cancelled"});
        if unknown {
            answer["_meta"] = json!({"dotsCli":{
                "scope":"local", "remoteCancellation":"unconfirmed",
                "delivery":"unconfirmed", "retrySafe":false
            }});
        }
        response(&job.out, id, answer);
    } else {
        match result {
            Ok(next) => {
                if let Some(text) =
                    next.filter(|_| job.suggest && !turn.cancel.load(Ordering::Acquire))
                {
                    let update = json!({"sessionUpdate":"prompt_suggestions_update",
                        "suggestions":[{"prompt":[{"type":"text","text":text}]}]});
                    send(
                        &job.out,
                        json!({"method":"session/update","params":{"sessionId":sid,"update":update}}),
                    );
                }
                response(&job.out, id, json!({"stopReason":"end_turn"}));
            }
            Err(msg) => error(&job.out, id, -32603, &msg, None),
        }
    }
    drop(job);
    finish_turn(&active, &sid);
}

fn finish_turn(active: &Active, sid: &str) {
    let mut turns = active.0.lock().unwrap();
    let queue = turns.get_mut(sid).unwrap();
    queue.pop_front();
    if queue.is_empty() {
        turns.remove(sid);
    }
    active.1.notify_all();
}

pub fn serve<R: BufRead + Send + 'static, W: Write + Send + 'static>(
    input: R,
    output: W,
    backend: Arc<dyn Backend>,
    opts: Options,
) -> io::Result<()> {
    serve_with_shutdown(
        input,
        output,
        backend,
        opts,
        Arc::new(AtomicBool::new(false)),
    )
}

/// Graceful termination is observed independently of stdin, including the
/// SIGTERM used when clients replace or stop an ACP process.
pub fn serve_with_shutdown<R: BufRead + Send + 'static, W: Write + Send + 'static>(
    input: R,
    output: W,
    backend: Arc<dyn Backend>,
    opts: Options,
    shutdown: Arc<AtomicBool>,
) -> io::Result<()> {
    let out = Arc::new(Output::new(output));
    let mut input_error = None;
    let active: Active = Arc::new((Mutex::new(HashMap::new()), Condvar::new()));
    let mut sessions: HashMap<String, Arc<Session>> = HashMap::new();
    let history = Arc::new(
        History::open(backend.history_path())
            .map_err(|_| io::Error::other("Cannot open private ACP history"))?,
    );
    let permissions = Arc::new(Permissions::default());
    // Session setup can block on authentication or an MCP handshake.
    // Resolve live controls on the reader, retaining FIFO for notifications
    // that may follow a prompt the dispatcher has not registered yet.
    let controls = active.clone();
    let pending = permissions.clone();
    let frames = rpc_io::input_frames(input, MAX_RPC, move |raw| {
        if raw.len() > MAX_RPC {
            return Some(Err(Fault::new(
                -32600,
                "ACP message exceeds transport limit",
                Value::Null,
            )));
        }
        let value = match rpc::unique_json(&raw) {
            Ok(v) => v,
            Err(f) => return Some(Err(f)),
        };
        if pending.resolve(&value) {
            return None;
        }
        let request = rpc::request(value);
        if let Ok(r) = &request {
            if r.method == "session/cancel"
                && r.id.is_none()
                && r.object_params()
                    .ok()
                    .and_then(|p| p.get("sessionId"))
                    .and_then(Value::as_str)
                    .is_some_and(|sid| cancel_current(&controls, sid))
            {
                return None;
            }
        }
        Some(request)
    });
    let mut workers: Vec<thread::JoinHandle<()>> = Vec::new();
    let mut initialized = false;
    let mut t3 = false;
    let mut suggest = false;
    let mut methods = json!([]);
    loop {
        workers.retain(|worker| !worker.is_finished());
        if out.failed() || shutdown.load(Ordering::Acquire) {
            break;
        }
        let frame = match frames.recv_timeout(Duration::from_millis(100)) {
            Ok((Ok(frame), _)) => frame,
            Ok((Err(error), _)) => {
                input_error = Some(error);
                break;
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if out.failed() || shutdown.load(Ordering::Acquire) {
            break;
        }
        let req = match frame {
            Ok(r) => r,
            Err(f) => {
                fault(&out, f);
                continue;
            }
        };
        if req.id.is_none() && req.method != "session/cancel" {
            continue;
        }
        let p = match req.object_params() {
            Ok(p) => p,
            Err(f) => {
                fault(&out, f);
                continue;
            }
        };
        let id = req.id.clone();
        if req.method == "initialize" {
            if p.get("protocolVersion")
                .and_then(Value::as_u64)
                .filter(|n| *n >= 1)
                .is_none()
            {
                error(&out, id, -32602, "Invalid protocolVersion", None);
                continue;
            }
            if initialized {
                error(&out, id, -32600, "Connection is already initialized", None);
                continue;
            }
            initialized = true;
            t3 = opts.logical
                && opts.t3_compat
                && p.get("clientInfo")
                    .is_some_and(|c| c["name"].as_str() == Some("t3-code"));
            suggest = accepts_suggestions(p);
            methods = backend.auth_methods(&req.params);
            response(
                &out,
                id,
                json!({"protocolVersion":1,"agentCapabilities":{"loadSession":opts.logical,"sessionCapabilities":if opts.logical{json!({"resume":{},"close":{}})}else{json!({})},"promptCapabilities":{"image":true,"embeddedContext":true}},"agentInfo":{"name":crate::ADAPTER_ID,"title":crate::ADAPTER_DISPLAY_NAME,"version":env!("CARGO_PKG_VERSION")},"authMethods":methods}),
            );
            continue;
        }
        if !initialized {
            error(&out, id, -32600, "Initialize first", None);
            continue;
        }
        match req.method.as_str() {
            "session/close" if opts.logical => {
                let Some(sid) = p.get("sessionId").and_then(Value::as_str) else {
                    error(&out, id, -32602, "Invalid sessionId", None);
                    continue;
                };
                let mut turns = active.0.lock().unwrap();
                if let Some(queue) = turns.get(sid) {
                    for turn in queue {
                        turn.cancel.store(true, Ordering::Release);
                    }
                }
                while turns.contains_key(sid) {
                    turns = active.1.wait(turns).unwrap();
                }
                drop(turns);
                sessions.remove(sid);
                response(&out, id, json!({}));
            }
            "session/new" | "session/load" | "session/resume" => {
                let load = req.method == "session/load";
                let restore = req.method != "session/new";
                if restore && !opts.logical {
                    error(&out, id, -32601, "Method not supported", None);
                    continue;
                }
                let cwd = match rpc::session_directory(p) {
                    Ok(c) => c,
                    Err(e) => {
                        error(&out, id, -32602, e, None);
                        continue;
                    }
                };
                if !check_auth(backend.as_ref(), &out, id.clone(), &methods) {
                    continue;
                }
                if p.get("systemPrompt").is_some_and(|v| !v.is_null())
                    || p.get("additionalDirectories")
                        .is_some_and(|v| !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty()))
                {
                    error(
                        &out,
                        id,
                        -32602,
                        "Dots CLI cannot apply session system prompts or extra directories",
                        None,
                    );
                    continue;
                }
                let sid = if restore {
                    let Some(s) = p.get("sessionId").and_then(Value::as_str) else {
                        error(&out, id, -32602, "Invalid sessionId", None);
                        continue;
                    };
                    if busy(&active, s) {
                        error(&out, id, -32603, "Session has work in progress", None);
                        continue;
                    }
                    s.to_owned()
                } else {
                    if !opts.logical && !sessions.is_empty() {
                        error(&out, id, -32603, "Single-session connection", None);
                        continue;
                    }
                    uuid::Uuid::new_v4().simple().to_string()
                };
                let mut previous = match history.state(&sid, &cwd) {
                    Ok(v) => v,
                    Err(_) => {
                        error(&out, id, -32603, "Cannot read session history", None);
                        continue;
                    }
                };
                if restore && previous.is_none() && !(t3 && backend.known_session(&sid)) {
                    error(
                        &out,
                        id,
                        -32002,
                        "Resource not found",
                        Some(json!({"sessionId":sid})),
                    );
                    continue;
                }
                let lease = if let Some(bound) = sessions.get(&sid) {
                    if bound.cwd != cwd {
                        error(&out, id, -32602, "Session cwd mismatch", None);
                        continue;
                    }
                    bound.lease.clone()
                } else {
                    match history.lease(&sid) {
                        Ok(f) => f.map(Arc::new),
                        Err(_) => {
                            error(&out, id, -32603, "Cannot acquire session", None);
                            continue;
                        }
                    }
                };
                // The previous holder may have finished between lookup and lease.
                if restore && previous.is_some() {
                    match history.state(&sid, &cwd) {
                        Ok(Some(latest)) => previous = Some(latest),
                        _ => {
                            error(&out, id, -32603, "Cannot read current session state", None);
                            continue;
                        }
                    }
                }
                let servers = p["mcpServers"].as_array().unwrap();
                let mut unattached = Vec::new();
                let mut config = Vec::new();
                for srv in servers {
                    if let Some(names) = bridge_names(std::slice::from_ref(srv), t3) {
                        unattached.extend(names)
                    } else {
                        config.push(srv.clone())
                    }
                }
                if opts.t3_compat && !config.is_empty() {
                    error(
                        &out,
                        id,
                        -32602,
                        "Use standalone mode for session MCP tools",
                        None,
                    );
                    continue;
                }
                let peers = match Servers::connect(&config, &cwd, &shutdown) {
                    Ok(peers) => peers,
                    Err(msg) => {
                        error(&out, id, -32602, msg, None);
                        continue;
                    }
                };
                if previous.is_none() {
                    let initial = if restore { "unknown" } else { "idle" };
                    if history.create(&sid, &cwd, initial).is_err() {
                        error(&out, id, -32603, "Cannot create session history", None);
                        continue;
                    }
                    previous = Some(initial.into());
                }
                let mut result = json!({});
                if t3 {
                    result["_meta"] = json!({"dotsCli":{"unattachedMcpServers":unattached,"contextOwner":"t3-code"}});
                }
                if !restore {
                    result["sessionId"] = json!(sid);
                } else {
                    let repaired = backend.saved_reply(&sid).and_then(|saved| match saved {
                        Some(saved) => history
                            .reconcile(&sid, &saved)
                            .map_err(|_| "Cannot repair ACP history.".to_owned()),
                        None => Ok(false),
                    });
                    match repaired {
                        Ok(true) => previous = Some("idle".into()),
                        Ok(false) => {}
                        Err(_) => {
                            error(
                                &out,
                                id,
                                -32603,
                                "Cannot reconcile recorded ACP reply",
                                None,
                            );
                            continue;
                        }
                    }
                    if backend.unresolved_delivery(&sid) {
                        previous = Some("unknown".into());
                    }
                    result["_meta"]["dotsCli"]["state"] = json!(previous);
                    if load {
                        let replay = history.replay(&sid, |update| {
                            out.send(json!({"method":"session/update","params":{"sessionId":sid,"update":update}}))
                        });
                        if replay.is_err() {
                            error(&out, id, -32603, "Cannot replay full session history", None);
                            continue;
                        }
                    }
                }
                sessions.insert(
                    sid,
                    Arc::new(Session {
                        cwd,
                        lease,
                        peers: Mutex::new(peers),
                    }),
                );
                response(&out, id, result);
            }
            "session/prompt" | "session/cancel" => {
                let Some(session) = p.get("sessionId").and_then(Value::as_str) else {
                    error(&out, id, -32602, "Invalid sessionId", None);
                    continue;
                };
                let Some(bound) = sessions.get(session).cloned() else {
                    error(
                        &out,
                        id,
                        -32002,
                        "Resource not found",
                        Some(json!({"sessionId":session})),
                    );
                    continue;
                };
                if req.method == "session/cancel" {
                    if id.is_some() {
                        error(&out, id, -32600, "session/cancel is a notification", None);
                    } else {
                        cancel_current(&active, session);
                    }
                    continue;
                }
                if active
                    .0
                    .lock()
                    .unwrap()
                    .values()
                    .map(VecDeque::len)
                    .sum::<usize>()
                    >= 64
                {
                    error(&out, id, -32603, "Too many active or queued turns", None);
                    continue;
                }
                let prompt = match p.get("prompt").map(prompt::extract) {
                    Some(Ok(p)) => p,
                    Some(Err(e)) => {
                        error(&out, id, -32602, e, None);
                        continue;
                    }
                    None => {
                        error(&out, id, -32602, "Invalid request", None);
                        continue;
                    }
                };
                let turn = Arc::new(Turn::default());
                if out.failed() || shutdown.load(Ordering::Acquire) {
                    break;
                }
                let session = session.to_owned();
                let parts = prompt::history_parts(&p["prompt"], opts.t3_compat);
                active
                    .0
                    .lock()
                    .unwrap()
                    .entry(session.clone())
                    .or_default()
                    .push_back(turn.clone());
                let job = Job {
                    sid: session,
                    session: bound,
                    history: history.clone(),
                    backend: backend.clone(),
                    turn,
                    out: out.clone(),
                    permissions: permissions.clone(),
                    logical: opts.logical,
                    suggest,
                    t3: opts.t3_compat,
                };
                let active = active.clone();
                let methods = methods.clone();
                workers.push(thread::spawn(move || {
                    run_turn(active, job, id, prompt, parts, methods)
                }));
            }
            _ => error(&out, id, -32601, "Method not supported", None),
        }
    }
    for turn in active.0.lock().unwrap().values().flatten() {
        turn.cancel.store(true, Ordering::Release);
    }
    for worker in workers {
        let _ = worker.join();
    }
    if let Some(error) = input_error {
        Err(error)
    } else if out.failed() {
        Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "ACP output disconnected",
        ))
    } else {
        Ok(())
    }
}
