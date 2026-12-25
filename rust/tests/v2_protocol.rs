//! Comprehensive TDD integration tests for the ACP v2 protocol runtime (`v2.rs`).
//! Covers session setup, listing, resuming, replay, ordered queueing, idempotency
//! retry coalescing, cancellation, closing while active, uncertain delivery,
//! queue limits, auth gating, and shutdown handling over in-memory pipes.

use dots_acp::{
    engine::{Backend, Execution},
    framing::Part,
    prompt::MAX_RPC,
    state::State,
    v2,
};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, PipeReader, PipeWriter, Write},
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::Duration,
};

#[derive(Clone)]
enum ReplyPlan {
    OkText(String),
    Empty,
    ErrBeforeDispatch(String),
    ErrAfterDispatch(String),
}

struct ScriptedBackend {
    auth: Mutex<Option<&'static str>>,
    remote_work: AtomicBool,
    unresolved: AtomicBool,
    dispatches: AtomicUsize,
    gate: Mutex<Option<mpsc::Receiver<()>>>,
    started_tx: Mutex<Option<mpsc::Sender<String>>>,
    plan: Mutex<ReplyPlan>,
}

impl ScriptedBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            auth: Mutex::new(None),
            remote_work: AtomicBool::new(false),
            unresolved: AtomicBool::new(false),
            dispatches: AtomicUsize::new(0),
            gate: Mutex::new(None),
            started_tx: Mutex::new(None),
            plan: Mutex::new(ReplyPlan::OkText("ok".into())),
        })
    }

    fn set_plan(&self, plan: ReplyPlan) {
        *self.plan.lock().unwrap() = plan;
    }

    fn set_gate(&self) -> (mpsc::Receiver<String>, mpsc::Sender<()>) {
        let (stx, srx) = mpsc::channel();
        let (gtx, grx) = mpsc::channel();
        *self.started_tx.lock().unwrap() = Some(stx);
        *self.gate.lock().unwrap() = Some(grx);
        (srx, gtx)
    }
}

impl Backend for ScriptedBackend {
    fn auth_methods(&self, _: &Value) -> Value {
        json!([])
    }
    fn auth_status(&self) -> Option<&'static str> {
        *self.auth.lock().unwrap()
    }
    fn known_session(&self, _: &str) -> bool {
        false
    }
    fn has_remote_work(&self) -> bool {
        self.remote_work.load(Ordering::Acquire)
    }
    fn unresolved_delivery(&self, _: &str) -> bool {
        self.unresolved.load(Ordering::Acquire)
    }
    fn execute(
        &self,
        e: Execution<'_>,
        emit: &mut dyn FnMut(Part),
    ) -> Result<Option<String>, String> {
        self.dispatches.fetch_add(1, Ordering::AcqRel);
        if let Some(tx) = self.started_tx.lock().unwrap().take() {
            let _ = tx.send(e.prompt.text.clone());
        }
        if let Some(rx) = self.gate.lock().unwrap().take() {
            loop {
                if e.cancel.load(Ordering::Acquire) {
                    return Err("cancelled while waiting".into());
                }
                match rx.recv_timeout(Duration::from_millis(10)) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                }
            }
        }
        if e.cancel.load(Ordering::Acquire) {
            return Err("cancelled".into());
        }
        match self.plan.lock().unwrap().clone() {
            ReplyPlan::OkText(prefix) => {
                e.dispatch.store(true, Ordering::Release);
                emit(Part {
                    index: Some(1),
                    final_part: true,
                    body: format!("{prefix}: {}", e.prompt.text),
                });
                Ok(None)
            }
            ReplyPlan::Empty => {
                e.dispatch.store(true, Ordering::Release);
                Ok(None)
            }
            ReplyPlan::ErrBeforeDispatch(msg) => Err(msg),
            ReplyPlan::ErrAfterDispatch(msg) => {
                e.dispatch.store(true, Ordering::Release);
                Err(msg)
            }
        }
    }
}

struct V2Harness {
    tx: Option<PipeWriter>,
    rx: Option<BufReader<PipeReader>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<Result<(), String>>>,
}

impl V2Harness {
    fn spawn(state: &State, isolated: bool, backend: Arc<dyn Backend>) -> Self {
        let (in_r, in_w) = std::io::pipe().unwrap();
        let (out_r, out_w) = std::io::pipe().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = shutdown.clone();
        let st = state.clone();
        let handle = thread::spawn(move || v2::serve_io(in_r, out_w, &st, isolated, backend, stop));
        Self {
            tx: Some(in_w),
            rx: Some(BufReader::new(out_r)),
            shutdown,
            handle: Some(handle),
        }
    }

    fn send(&mut self, msg: Value) {
        let tx = self.tx.as_mut().unwrap();
        writeln!(tx, "{msg}").unwrap();
        tx.flush().unwrap();
    }

    fn read_msg(&mut self) -> Value {
        let mut line = String::new();
        let n = self.rx.as_mut().unwrap().read_line(&mut line).unwrap();
        assert!(n > 0, "unexpected EOF reading from v2 server");
        serde_json::from_str(&line).unwrap()
    }

    /// Read messages until a response matching `id` arrives; returns `(notifications, response)`.
    fn wait_response(&mut self, id: i64) -> (Vec<Value>, Value) {
        let mut notifs = Vec::new();
        loop {
            let msg = self.read_msg();
            if msg.get("id").and_then(Value::as_i64) == Some(id) && msg.get("method").is_none() {
                return (notifs, msg);
            }
            notifs.push(msg);
        }
    }

    /// Read updates until a `state_update` with `state == "idle"` arrives.
    fn wait_idle(&mut self) -> Vec<Value> {
        let mut updates = Vec::new();
        loop {
            let msg = self.read_msg();
            let is_idle = msg["method"] == "session/update"
                && msg["params"]["update"]["sessionUpdate"] == "state_update"
                && msg["params"]["update"]["state"] == "idle";
            updates.push(msg);
            if is_idle {
                return updates;
            }
        }
    }

    fn initialize(&mut self, id: i64, terminal_auth: bool) -> Value {
        let caps = if terminal_auth {
            json!({"auth": {"terminal": {}}})
        } else {
            json!({})
        };
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "protocolVersion": 2,
                "info": {"name": "v2-test", "version": "1.0"},
                "capabilities": caps
            }
        }));
        self.wait_response(id).1
    }

    fn new_session(&mut self, id: i64, cwd: &Path) -> String {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/new",
            "params": {"cwd": cwd}
        }));
        let (_, resp) = self.wait_response(id);
        let sid = resp["result"]["sessionId"].as_str().unwrap().to_string();
        // Wait for the initial idle snapshot emitted right after session/new response.
        let idle = self.wait_idle();
        assert_eq!(idle[0]["params"]["sessionId"], sid);
        sid
    }

    fn close_stdin(mut self) -> Result<(), String> {
        self.tx.take();
        self.rx.take();
        self.handle.take().unwrap().join().unwrap()
    }
}

impl Drop for V2Harness {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.tx.take();
        self.rx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn v2_session_lifecycle_list_resume_replay_and_validation() {
    let dir = tempfile::tempdir().unwrap();
    let other_dir = tempfile::tempdir().unwrap();
    let state = State::open(dir.path().join("state")).unwrap();
    let backend = ScriptedBackend::new();
    let mut h = V2Harness::spawn(&state, false, backend.clone());

    let init = h.initialize(1, true);
    assert_eq!(init["result"]["protocolVersion"], 2);
    assert_eq!(init["result"]["info"]["name"], "dots-acp");
    assert_eq!(init["result"]["info"]["title"], "Dots");
    // Non-isolated profile does not advertise terminal auth even when client supports it.
    assert!(
        init["result"].get("authMethods").is_none()
            || init["result"]["authMethods"].as_array().unwrap().is_empty()
    );

    // Invalid session/new params: relative cwd, missing dir, MCP servers, systemPrompt.
    for (req_id, params) in [
        (2, json!({"cwd": "relative/path"})),
        (3, json!({"cwd": dir.path().join("does-not-exist")})),
        (
            4,
            json!({"cwd": dir.path(), "mcpServers": [{"type":"http","name":"x","url":"https://example.invalid"}]}),
        ),
        (
            5,
            json!({"cwd": dir.path(), "systemPrompt": {"mode": "append", "content": "hi"}}),
        ),
    ] {
        h.send(json!({"jsonrpc":"2.0","id":req_id,"method":"session/new","params":params}));
        let (_, resp) = h.wait_response(req_id);
        assert_eq!(resp["error"]["code"], -32602, "req_id={req_id} resp={resp}");
    }

    // Create a valid session and run a prompt turn.
    let sid = h.new_session(10, dir.path());
    h.send(json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "session/prompt",
        "params": {
            "sessionId": sid,
            "idempotencyKey": "turn-1",
            "prompt": [{"type": "text", "text": "hello v2"}]
        }
    }));
    let (_, prompt_resp) = h.wait_response(11);
    let msg_id = prompt_resp["result"]["messageId"]
        .as_str()
        .unwrap()
        .to_string();
    let updates = h.wait_idle();
    assert!(updates
        .iter()
        .any(|u| u["params"]["update"]["sessionUpdate"] == "user_message"
            && u["params"]["update"]["messageId"] == msg_id));
    assert!(updates
        .iter()
        .any(|u| u["params"]["update"]["sessionUpdate"] == "state_update"
            && u["params"]["update"]["state"] == "running"));
    assert!(updates.iter().any(
        |u| u["params"]["update"]["sessionUpdate"] == "agent_message"
            && u["params"]["update"]["content"][0]["text"] == "ok: hello v2"
    ));
    assert_eq!(
        updates.last().unwrap()["params"]["update"]["stopReason"],
        "end_turn"
    );

    // Retained idempotency key returns original messageId with zero new dispatches.
    let dispatches_before = backend.dispatches.load(Ordering::Acquire);
    h.send(json!({
        "jsonrpc": "2.0",
        "id": 12,
        "method": "session/prompt",
        "params": {
            "sessionId": sid,
            "idempotencyKey": "turn-1",
            "prompt": [{"type": "text", "text": "hello v2"}]
        }
    }));
    let (_, dup_resp) = h.wait_response(12);
    assert_eq!(dup_resp["result"]["messageId"], msg_id);
    assert_eq!(
        backend.dispatches.load(Ordering::Acquire),
        dispatches_before
    );

    // session/list: invalid cursor, relative cwd, filtered cwd (miss & hit), unfiltered.
    h.send(json!({"jsonrpc":"2.0","id":13,"method":"session/list","params":{"cursor":"bad"}}));
    assert_eq!(h.wait_response(13).1["error"]["code"], -32602);
    h.send(json!({"jsonrpc":"2.0","id":14,"method":"session/list","params":{"cwd":"rel"}}));
    assert_eq!(h.wait_response(14).1["error"]["code"], -32602);
    h.send(
        json!({"jsonrpc":"2.0","id":15,"method":"session/list","params":{"cwd":other_dir.path()}}),
    );
    assert_eq!(
        h.wait_response(15).1["result"]["sessions"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    h.send(json!({"jsonrpc":"2.0","id":16,"method":"session/list","params":{"cwd":dir.path()}}));
    let listed = h.wait_response(16).1;
    assert_eq!(listed["result"]["sessions"][0]["sessionId"], sid);
    assert!(listed["result"]["sessions"][0]["updatedAt"].is_string());

    // session/resume validation: unknown session, cwd mismatch, unsupported replayFrom cursor.
    h.send(json!({"jsonrpc":"2.0","id":17,"method":"session/resume","params":{"sessionId":"missing","cwd":dir.path()}}));
    assert_eq!(h.wait_response(17).1["error"]["code"], -32002);
    h.send(json!({"jsonrpc":"2.0","id":18,"method":"session/resume","params":{"sessionId":sid,"cwd":other_dir.path()}}));
    assert_eq!(h.wait_response(18).1["error"]["code"], -32602);
    h.send(json!({"jsonrpc":"2.0","id":19,"method":"session/resume","params":{"sessionId":sid,"cwd":dir.path(),"replayFrom":{"type":"cursor","cursor":"c1"}}}));
    assert_eq!(h.wait_response(19).1["error"]["code"], -32602);

    // session/resume WITHOUT replayFrom: sends session_info_update + idle snapshot (no replay_complete).
    h.send(json!({"jsonrpc":"2.0","id":20,"method":"session/resume","params":{"sessionId":sid,"cwd":dir.path()}}));
    let (notifs, resp) = h.wait_response(20);
    assert!(resp.get("result").is_some());
    assert!(!notifs
        .iter()
        .any(|u| u["params"]["update"]["sessionUpdate"] == "replay_complete"));
    assert!(notifs
        .iter()
        .any(|u| u["params"]["update"]["sessionUpdate"] == "session_info_update"));
    assert!(notifs
        .iter()
        .any(|u| u["params"]["update"]["sessionUpdate"] == "state_update"
            && u["params"]["update"]["state"] == "idle"));

    // session/resume WITH replayFrom: start -> replays user + agent + replay_complete + info + state.
    h.send(json!({"jsonrpc":"2.0","id":21,"method":"session/resume","params":{"sessionId":sid,"cwd":dir.path(),"replayFrom":{"type":"start"}}}));
    let (notifs, resp) = h.wait_response(21);
    assert!(resp.get("result").is_some());
    let kinds: Vec<&str> = notifs
        .iter()
        .filter_map(|u| u["params"]["update"]["sessionUpdate"].as_str())
        .collect();
    assert_eq!(
        kinds,
        vec![
            "user_message",
            "agent_message",
            "replay_complete",
            "session_info_update",
            "state_update"
        ]
    );

    // Prompt validation: unknown session, invalid prompt, oversized prompt.
    h.send(json!({"jsonrpc":"2.0","id":22,"method":"session/prompt","params":{"sessionId":"nope","prompt":[{"type":"text","text":"x"}]}}));
    assert_eq!(h.wait_response(22).1["error"]["code"], -32002);
    h.send(json!({"jsonrpc":"2.0","id":23,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"   "}]}}));
    assert_eq!(h.wait_response(23).1["error"]["code"], -32602);
    let huge = "a".repeat(MAX_RPC + 64);
    h.send(json!({"jsonrpc":"2.0","id":24,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":huge}]}}));
    assert_eq!(h.wait_response(24).1["error"]["code"], -32602);

    // Close idle session cleanly.
    h.send(json!({"jsonrpc":"2.0","id":25,"method":"session/close","params":{"sessionId":sid}}));
    assert!(h.wait_response(25).1.get("result").is_some());

    // After close, session is detached from live map (prompts get -32002 until resumed).
    h.send(json!({"jsonrpc":"2.0","id":26,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"after close"}]}}));
    assert_eq!(h.wait_response(26).1["error"]["code"], -32002);

    // Resume on a fresh connection re-binds the session and replays across restart.
    let _ = h.close_stdin();
    let mut h2 = V2Harness::spawn(&state, false, backend);
    h2.initialize(1, false);
    h2.send(json!({"jsonrpc":"2.0","id":2,"method":"session/resume","params":{"sessionId":sid,"cwd":dir.path(),"replayFrom":{"type":"start"}}}));
    let (notifs, resp) = h2.wait_response(2);
    assert!(resp.get("result").is_some());
    assert!(notifs
        .iter()
        .any(|u| u["params"]["update"]["sessionUpdate"] == "replay_complete"));
    let _ = h2.close_stdin();
}

#[test]
fn v2_queue_retry_coalescing_running_resume_and_queue_limits() {
    let dir = tempfile::tempdir().unwrap();
    let state = State::open(dir.path().join("state")).unwrap();
    let backend = ScriptedBackend::new();
    let (started_rx, release_tx) = backend.set_gate();
    let mut h = V2Harness::spawn(&state, false, backend.clone());
    h.initialize(1, false);
    let sid = h.new_session(2, dir.path());

    // Start Prompt 1 (blocks on gate).
    h.send(json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "session/prompt",
        "params": {"sessionId": sid, "prompt": [{"type": "text", "text": "first"}]}
    }));
    let (_, p1) = h.wait_response(10);
    assert!(p1["result"]["messageId"].is_string());
    assert_eq!(
        started_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
        "first"
    );

    // Resume while active must report state == "running".
    h.send(json!({"jsonrpc":"2.0","id":11,"method":"session/resume","params":{"sessionId":sid,"cwd":dir.path()}}));
    let (notifs, resp) = h.wait_response(11);
    assert!(resp.get("result").is_some());
    assert!(notifs
        .iter()
        .any(|u| u["params"]["update"]["sessionUpdate"] == "state_update"
            && u["params"]["update"]["state"] == "running"));

    // Queue Prompt 2 with key "k2" and send an in-flight retry with the SAME key "k2".
    h.send(json!({
        "jsonrpc": "2.0",
        "id": 12,
        "method": "session/prompt",
        "params": {"sessionId": sid, "idempotencyKey": "k2", "prompt": [{"type": "text", "text": "second"}]}
    }));
    h.send(json!({
        "jsonrpc": "2.0",
        "id": 13,
        "method": "session/prompt",
        "params": {"sessionId": sid, "idempotencyKey": "k2", "prompt": [{"type": "text", "text": "second"}]}
    }));

    // Release Prompt 1 -> Prompt 1 finishes, then Prompt 2 advances and answers BOTH id 12 and id 13 with the SAME messageId.
    release_tx.send(()).unwrap();
    let mut seen_12 = None;
    let mut seen_13 = None;
    let mut idles = 0;
    while idles < 2 || seen_12.is_none() || seen_13.is_none() {
        let msg = h.read_msg();
        if msg.get("id") == Some(&json!(12)) {
            seen_12 = Some(msg["result"]["messageId"].as_str().unwrap().to_string());
        } else if msg.get("id") == Some(&json!(13)) {
            seen_13 = Some(msg["result"]["messageId"].as_str().unwrap().to_string());
        } else if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "state_update"
            && msg["params"]["update"]["state"] == "idle"
        {
            idles += 1;
        }
    }
    assert_eq!(seen_12, seen_13);
    assert_eq!(backend.dispatches.load(Ordering::Acquire), 2);

    // Queue-full (64) and retry-limit (64) protections.
    let (started2, release2) = backend.set_gate();
    h.send(json!({
        "jsonrpc": "2.0",
        "id": 100,
        "method": "session/prompt",
        "params": {"sessionId": sid, "prompt": [{"type": "text", "text": "blocker"}]}
    }));
    assert!(h.wait_response(100).1["result"]["messageId"].is_string());
    assert_eq!(
        started2.recv_timeout(Duration::from_secs(3)).unwrap(),
        "blocker"
    );

    // 64 retries on the first held key: 1 original + 63 retries succeed (held), 65th fails with -32603.
    for i in 0..64 {
        h.send(json!({
            "jsonrpc": "2.0",
            "id": 200 + i,
            "method": "session/prompt",
            "params": {"sessionId": sid, "idempotencyKey": "retry-flood", "prompt": [{"type": "text", "text": "dup"}]}
        }));
    }
    h.send(json!({
        "jsonrpc": "2.0",
        "id": 299,
        "method": "session/prompt",
        "params": {"sessionId": sid, "idempotencyKey": "retry-flood", "prompt": [{"type": "text", "text": "dup"}]}
    }));
    let (_, retry_err) = h.wait_response(299);
    assert_eq!(retry_err["error"]["code"], -32603);

    // Fill the remaining 63 slots of the 64-entry queue, then the 65th entry fails with -32603.
    for i in 1..64 {
        h.send(json!({
            "jsonrpc": "2.0",
            "id": 300 + i,
            "method": "session/prompt",
            "params": {"sessionId": sid, "prompt": [{"type": "text", "text": format!("q{i}")}]}
        }));
    }
    h.send(json!({
        "jsonrpc": "2.0",
        "id": 399,
        "method": "session/prompt",
        "params": {"sessionId": sid, "prompt": [{"type": "text", "text": "overflow"}]}
    }));
    let (_, full_err) = h.wait_response(399);
    assert_eq!(full_err["error"]["code"], -32603);

    // Cancel clears all held requests with -32800 and cancels the blocker.
    h.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}));
    let mut cancelled_replies = 0;
    let mut saw_cancelled_idle = false;
    while cancelled_replies < 127 || !saw_cancelled_idle {
        let msg = h.read_msg();
        if msg.get("error").and_then(|e| e["code"].as_i64()) == Some(-32800) {
            cancelled_replies += 1;
        } else if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "state_update"
            && msg["params"]["update"]["state"] == "idle"
            && msg["params"]["update"]["stopReason"] == "cancelled"
        {
            saw_cancelled_idle = true;
        }
    }
    drop(release2);
    assert_eq!(cancelled_replies, 127);
    let _ = h.close_stdin();
}

#[test]
fn v2_close_while_running_backend_errors_uncertain_delivery_and_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let state = State::open(dir.path().join("state")).unwrap();
    let backend = ScriptedBackend::new();
    let mut h = V2Harness::spawn(&state, false, backend.clone());
    h.initialize(1, false);
    let sid = h.new_session(2, dir.path());

    // 1. Backend emits 0 fragments -> StopReason::Error ("No confirmed response").
    backend.set_plan(ReplyPlan::Empty);
    h.send(json!({"jsonrpc":"2.0","id":10,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"empty"}]}}));
    let _ = h.wait_response(10);
    let idle = h.wait_idle();
    let final_empty = &idle.last().unwrap()["params"]["update"];
    assert_eq!(final_empty["stopReason"], "error");
    assert_eq!(final_empty["error"]["code"], -32603);
    assert!(final_empty.get("_meta").is_none());

    // 2. Backend fails BEFORE dispatch -> StopReason::Error, NOT uncertain, resume stays idle.
    backend.set_plan(ReplyPlan::ErrBeforeDispatch("pre-submit".into()));
    h.send(json!({"jsonrpc":"2.0","id":11,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"pre"}]}}));
    let _ = h.wait_response(11);
    let idle = h.wait_idle();
    let final_pre = &idle.last().unwrap()["params"]["update"];
    assert_eq!(final_pre["stopReason"], "error");
    assert!(final_pre.get("_meta").is_none());

    // 3. Backend fails AFTER dispatch with remote work -> uncertain delivery metadata + resume state unknown!
    backend.remote_work.store(true, Ordering::Release);
    backend.set_plan(ReplyPlan::ErrAfterDispatch("lost after submit".into()));
    h.send(json!({"jsonrpc":"2.0","id":12,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"post"}]}}));
    let _ = h.wait_response(12);
    let idle = h.wait_idle();
    let final_update = &idle.last().unwrap()["params"]["update"];
    assert_eq!(final_update["stopReason"], "error");
    assert_eq!(
        final_update["_meta"]["io.github.yahoohung/dotsCli"]["delivery"],
        "unconfirmed"
    );
    assert_eq!(
        final_update["_meta"]["io.github.yahoohung/dotsCli"]["retrySafe"],
        false
    );

    // Resume now reports state == "unknown".
    h.send(json!({"jsonrpc":"2.0","id":13,"method":"session/resume","params":{"sessionId":sid,"cwd":dir.path()}}));
    let (notifs, resp) = h.wait_response(13);
    assert!(resp.get("result").is_some());
    assert!(notifs
        .iter()
        .any(|u| u["params"]["update"]["sessionUpdate"] == "state_update"
            && u["params"]["update"]["state"] == "unknown"));

    // 4. Close while a turn is actively running: rejects new prompt/resume during close, then responds once turn finishes.
    backend.remote_work.store(false, Ordering::Release);
    backend.set_plan(ReplyPlan::OkText("ok".into()));
    let (started, _release) = backend.set_gate();
    h.send(json!({"jsonrpc":"2.0","id":14,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"closing-turn"}]}}));
    assert!(h.wait_response(14).1["result"]["messageId"].is_string());
    assert_eq!(
        started.recv_timeout(Duration::from_secs(3)).unwrap(),
        "closing-turn"
    );

    // Queue a held prompt, then issue session/close.
    h.send(json!({"jsonrpc":"2.0","id":15,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"held-during-close"}]}}));
    h.send(json!({"jsonrpc":"2.0","id":16,"method":"session/close","params":{"sessionId":sid}}));
    // While close is pending, both session/resume and session/prompt must fail with -32002.
    h.send(json!({"jsonrpc":"2.0","id":17,"method":"session/resume","params":{"sessionId":sid,"cwd":dir.path()}}));
    h.send(json!({"jsonrpc":"2.0","id":18,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"while-closing"}]}}));
    let mut got_held_cancelled = false;
    let mut got_close_ok = false;
    let mut got_17 = false;
    let mut got_18 = false;
    while !got_held_cancelled || !got_close_ok || !got_17 || !got_18 {
        let msg = h.read_msg();
        if msg.get("id") == Some(&json!(15)) {
            assert_eq!(msg["error"]["code"], -32800);
            got_held_cancelled = true;
        } else if msg.get("id") == Some(&json!(16)) {
            assert!(msg.get("result").is_some());
            got_close_ok = true;
        } else if msg.get("id") == Some(&json!(17)) {
            assert_eq!(msg["error"]["code"], -32002);
            got_17 = true;
        } else if msg.get("id") == Some(&json!(18)) {
            assert_eq!(msg["error"]["code"], -32002);
            got_18 = true;
        }
    }

    // 5. Request-level cancellation ($/cancel_request) withdraws a held prompt before insertion!
    let sid_req_cancel = h.new_session(19, dir.path());
    let (started_rc, release_rc) = backend.set_gate();
    h.send(json!({"jsonrpc":"2.0","id":190,"method":"session/prompt","params":{"sessionId":sid_req_cancel,"prompt":[{"type":"text","text":"hold-head"}]}}));
    assert!(h.wait_response(190).1["result"]["messageId"].is_string());
    assert_eq!(
        started_rc.recv_timeout(Duration::from_secs(3)).unwrap(),
        "hold-head"
    );
    h.send(json!({"jsonrpc":"2.0","id":191,"method":"session/prompt","params":{"sessionId":sid_req_cancel,"prompt":[{"type":"text","text":"withdrawn-by-cancel-request"}]}}));
    h.send(json!({"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":191}}));
    // Synchronize stdin processing before releasing the head turn so $/cancel_request is observed first.
    h.send(json!({"jsonrpc":"2.0","id":192,"method":"session/list","params":{}}));
    assert!(h.wait_response(192).1.get("result").is_some());
    release_rc.send(()).unwrap();
    let mut saw_191_cancelled = false;
    let mut saw_head_idle = false;
    while !saw_191_cancelled || !saw_head_idle {
        let msg = h.read_msg();
        if msg.get("id") == Some(&json!(191)) {
            assert_eq!(msg["error"]["code"], -32800);
            saw_191_cancelled = true;
        } else if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "state_update"
            && msg["params"]["update"]["state"] == "idle"
        {
            saw_head_idle = true;
        }
    }

    // 6. Shutdown flag cancels an active turn and stops serve_io cleanly.
    let sid2 = h.new_session(20, dir.path());
    let (started2, _release2) = backend.set_gate();
    h.send(json!({"jsonrpc":"2.0","id":21,"method":"session/prompt","params":{"sessionId":sid2,"prompt":[{"type":"text","text":"shutdown-turn"}]}}));
    assert!(h.wait_response(21).1["result"]["messageId"].is_string());
    assert_eq!(
        started2.recv_timeout(Duration::from_secs(3)).unwrap(),
        "shutdown-turn"
    );
    h.shutdown.store(true, Ordering::Release);
    let res = h.handle.take().unwrap().join().unwrap();
    assert!(res.is_ok(), "shutdown returned error: {res:?}");
}

#[test]
fn v2_isolated_auth_gating_and_lease_contention() {
    let dir = tempfile::tempdir().unwrap();
    let state = State::open(dir.path().join("state")).unwrap();
    let backend = ScriptedBackend::new();
    *backend.auth.lock().unwrap() = Some("chatgpt");

    let mut h1 = V2Harness::spawn(&state, true, backend.clone());
    // Without capabilities.auth.terminal -> no authMethods.
    let init_no_term = h1.initialize(1, false);
    assert!(
        init_no_term["result"].get("authMethods").is_none()
            || init_no_term["result"]["authMethods"]
                .as_array()
                .unwrap()
                .is_empty()
    );
    let sid = h1.new_session(2, dir.path());

    // Second connection cannot resume the leased session (exclusive lease returns -32603).
    let mut h2 = V2Harness::spawn(&state, true, backend.clone());
    let init_term = h2.initialize(1, true);
    assert_eq!(init_term["result"]["authMethods"][0]["type"], "terminal");
    h2.send(json!({"jsonrpc":"2.0","id":2,"method":"session/resume","params":{"sessionId":sid,"cwd":dir.path()}}));
    assert_eq!(h2.wait_response(2).1["error"]["code"], -32603);

    // Revoking auth blocks session/new, session/list, session/resume with -32000.
    *backend.auth.lock().unwrap() = Some("signed_out");
    h2.send(json!({"jsonrpc":"2.0","id":3,"method":"session/new","params":{"cwd":dir.path()}}));
    assert_eq!(h2.wait_response(3).1["error"]["code"], -32000);
    h2.send(json!({"jsonrpc":"2.0","id":4,"method":"session/list","params":{}}));
    assert_eq!(h2.wait_response(4).1["error"]["code"], -32000);

    let _ = h2.close_stdin();
    let _ = h1.close_stdin();
}

#[test]
fn v2_title_delete_auth_status_and_embedded_context() {
    let dir = tempfile::tempdir().unwrap();
    let state = State::open(dir.path().join("state")).unwrap();
    let backend = ScriptedBackend::new();
    let mut h = V2Harness::spawn(&state, false, backend.clone());

    // 1. Capabilities advertised truthfully in initialize response.
    let init = h.initialize(1, false);
    let caps = &init["result"]["capabilities"];
    assert!(caps["session"]["title"].is_object());
    assert!(caps["session"]["delete"].is_object());
    assert!(caps["session"]["prompt"]["embeddedContext"].is_object());
    assert!(caps["auth"]["status"].is_object());

    // 2. auth/status works before login and never returns -32000.
    for (raw, expected) in [
        (None, "unknown"),
        (Some("signed_out"), "unauthenticated"),
        (Some("api_key_not_supported"), "unauthenticated"),
        (Some("unknown"), "unknown"),
        (Some("chatgpt"), "authenticated"),
    ] {
        *backend.auth.lock().unwrap() = raw;
        h.send(json!({"jsonrpc":"2.0","id":10,"method":"auth/status","params":{}}));
        let resp = h.wait_response(10).1;
        assert_eq!(resp["result"]["state"], expected, "raw={raw:?} resp={resp}");
    }

    // 3. session/set_title: unknown (-32002), empty/whitespace (-32602), active rename + normalization + idempotency + list + resume.
    let sid = h.new_session(11, dir.path());
    h.send(json!({"jsonrpc":"2.0","id":12,"method":"session/set_title","params":{"sessionId":"never-created","title":"Valid"}}));
    let r12 = h.wait_response(12).1;
    assert_eq!(r12["error"]["code"], -32002);
    assert_eq!(r12["error"]["data"]["sessionId"], "never-created");

    for bad_title in ["", "   \n\t  "] {
        h.send(json!({"jsonrpc":"2.0","id":13,"method":"session/set_title","params":{"sessionId":sid,"title":bad_title}}));
        assert_eq!(h.wait_response(13).1["error"]["code"], -32602);
    }

    h.send(json!({"jsonrpc":"2.0","id":14,"method":"session/set_title","params":{"sessionId":sid,"title":"  My\nSession  "}}));
    let (notifs14, r14) = h.wait_response(14);
    assert_eq!(r14["result"]["title"], "My Session");
    assert!(notifs14.iter().any(|u| {
        u["params"]["update"]["sessionUpdate"] == "session_info_update"
            && u["params"]["update"]["title"] == "My Session"
    }));

    // Idempotent repeat returns identical stored title.
    h.send(json!({"jsonrpc":"2.0","id":15,"method":"session/set_title","params":{"sessionId":sid,"title":"My Session"}}));
    assert_eq!(h.wait_response(15).1["result"]["title"], "My Session");

    // session/list and session/resume both report the stored title.
    h.send(json!({"jsonrpc":"2.0","id":16,"method":"session/list","params":{"cwd":dir.path()}}));
    assert_eq!(
        h.wait_response(16).1["result"]["sessions"][0]["title"],
        "My Session"
    );
    h.send(json!({"jsonrpc":"2.0","id":17,"method":"session/resume","params":{"sessionId":sid,"cwd":dir.path()}}));
    let (notifs17, r17) = h.wait_response(17);
    assert!(r17.get("result").is_some());
    assert!(notifs17.iter().any(|u| {
        u["params"]["update"]["sessionUpdate"] == "session_info_update"
            && u["params"]["update"]["title"] == "My Session"
    }));

    // 4. Mid-turn session/set_title succeeds without cancelling the active turn.
    let (started, release) = backend.set_gate();
    h.send(json!({"jsonrpc":"2.0","id":18,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"mid-turn-work"}]}}));
    assert!(h.wait_response(18).1["result"]["messageId"].is_string());
    assert_eq!(
        started.recv_timeout(Duration::from_secs(3)).unwrap(),
        "mid-turn-work"
    );
    h.send(json!({"jsonrpc":"2.0","id":19,"method":"session/set_title","params":{"sessionId":sid,"title":"Renamed Mid-Turn"}}));
    assert_eq!(h.wait_response(19).1["result"]["title"], "Renamed Mid-Turn");
    release.send(()).unwrap();
    let idle18 = h.wait_idle();
    assert_eq!(
        idle18.last().unwrap()["params"]["update"]["stopReason"],
        "end_turn"
    );

    // 5. Rename on a closed-but-listed session succeeds (never -32002).
    h.send(json!({"jsonrpc":"2.0","id":20,"method":"session/close","params":{"sessionId":sid}}));
    assert!(h.wait_response(20).1.get("result").is_some());
    h.send(json!({"jsonrpc":"2.0","id":21,"method":"session/set_title","params":{"sessionId":sid,"title":"Closed Renamed"}}));
    assert_eq!(h.wait_response(21).1["result"]["title"], "Closed Renamed");
    h.send(json!({"jsonrpc":"2.0","id":22,"method":"session/list","params":{"cwd":dir.path()}}));
    assert_eq!(
        h.wait_response(22).1["result"]["sessions"][0]["title"],
        "Closed Renamed"
    );

    // 6. embeddedContext (type: "resource"): valid text resource accepted & replayed; invalid rejected (-32602).
    let sid_ctx = h.new_session(30, dir.path());
    h.send(json!({
        "jsonrpc":"2.0","id":31,"method":"session/prompt",
        "params":{"sessionId":sid_ctx,"prompt":[
            {"type":"text","text":"use this"},
            {"type":"resource","resource":{"uri":"file:///tmp/context.txt","text":"embedded body","mimeType":"text/plain"}}
        ]}
    }));
    assert!(h.wait_response(31).1["result"]["messageId"].is_string());
    let idle_ctx = h.wait_idle();
    assert!(idle_ctx.iter().any(|u| {
        u["params"]["update"]["sessionUpdate"] == "agent_message"
            && u["params"]["update"]["content"][0]["text"]
                .as_str()
                .is_some_and(|t| t.contains("embedded body"))
    }));
    // Replay keeps the resource block intact.
    h.send(json!({"jsonrpc":"2.0","id":32,"method":"session/resume","params":{"sessionId":sid_ctx,"cwd":dir.path(),"replayFrom":{"type":"start"}}}));
    let (replayed, r32) = h.wait_response(32);
    assert!(r32.get("result").is_some());
    assert!(replayed.iter().any(|u| {
        u["params"]["update"]["sessionUpdate"] == "user_message"
            && u["params"]["update"]["content"][1]["type"] == "resource"
            && u["params"]["update"]["content"][1]["resource"]["text"] == "embedded body"
    }));
    // Binary blob resource or bad URI rejected with -32602.
    h.send(json!({
        "jsonrpc":"2.0","id":33,"method":"session/prompt",
        "params":{"sessionId":sid_ctx,"prompt":[
            {"type":"text","text":"bad"},
            {"type":"resource","resource":{"uri":"file:///tmp/bin","blob":"AAAA"}}
        ]}
    }));
    assert_eq!(h.wait_response(33).1["error"]["code"], -32602);
    h.send(json!({
        "jsonrpc":"2.0","id":34,"method":"session/prompt",
        "params":{"sessionId":sid_ctx,"prompt":[
            {"type":"text","text":"bad"},
            {"type":"resource","resource":{"uri":"relative/no-scheme","text":"x"}}
        ]}
    }));
    assert_eq!(h.wait_response(34).1["error"]["code"], -32602);

    // 7. session/delete: unknown succeeds silently, closed session deleted, active running session cancels before delete response!
    h.send(json!({"jsonrpc":"2.0","id":40,"method":"session/delete","params":{"sessionId":"never-created"}}));
    assert!(h.wait_response(40).1.get("result").is_some());

    // Delete closed session `sid`.
    h.send(json!({"jsonrpc":"2.0","id":41,"method":"session/delete","params":{"sessionId":sid}}));
    assert!(h.wait_response(41).1.get("result").is_some());
    // Deleting already-deleted session succeeds silently.
    h.send(json!({"jsonrpc":"2.0","id":42,"method":"session/delete","params":{"sessionId":sid}}));
    assert!(h.wait_response(42).1.get("result").is_some());
    // Deleted session is gone from session/list and session/resume returns -32002.
    h.send(json!({"jsonrpc":"2.0","id":43,"method":"session/resume","params":{"sessionId":sid,"cwd":dir.path()}}));
    let r43 = h.wait_response(43).1;
    assert_eq!(r43["error"]["code"], -32002);
    assert_eq!(r43["error"]["data"]["sessionId"], sid);

    // Delete active running session `sid_ctx`: held prompt -> -32800, cancelled idle arrives BEFORE delete response!
    let (started_del, _release_del) = backend.set_gate();
    h.send(json!({"jsonrpc":"2.0","id":44,"method":"session/prompt","params":{"sessionId":sid_ctx,"prompt":[{"type":"text","text":"active-before-delete"}]}}));
    assert!(h.wait_response(44).1["result"]["messageId"].is_string());
    assert_eq!(
        started_del.recv_timeout(Duration::from_secs(3)).unwrap(),
        "active-before-delete"
    );
    h.send(json!({"jsonrpc":"2.0","id":45,"method":"session/prompt","params":{"sessionId":sid_ctx,"prompt":[{"type":"text","text":"held-before-delete"}]}}));
    h.send(
        json!({"jsonrpc":"2.0","id":46,"method":"session/delete","params":{"sessionId":sid_ctx}}),
    );
    let mut saw_45_cancelled = false;
    let mut saw_idle_cancelled = false;
    let mut saw_delete_resp = false;
    while !saw_45_cancelled || !saw_idle_cancelled || !saw_delete_resp {
        let msg = h.read_msg();
        if msg.get("id") == Some(&json!(45)) {
            assert_eq!(msg["error"]["code"], -32800);
            saw_45_cancelled = true;
        } else if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "state_update"
            && msg["params"]["update"]["state"] == "idle"
            && msg["params"]["update"]["stopReason"] == "cancelled"
        {
            assert!(
                !saw_delete_resp,
                "cancelled idle state_update must arrive before session/delete response"
            );
            saw_idle_cancelled = true;
        } else if msg.get("id") == Some(&json!(46)) {
            assert!(msg.get("result").is_some());
            assert!(
                saw_idle_cancelled,
                "session/delete responded before cancelled idle state_update"
            );
            saw_delete_resp = true;
        }
    }
    // Deleted active session is absent from session/list and cannot be resumed.
    h.send(json!({"jsonrpc":"2.0","id":47,"method":"session/list","params":{"cwd":dir.path()}}));
    assert_eq!(
        h.wait_response(47).1["result"]["sessions"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    h.send(json!({"jsonrpc":"2.0","id":48,"method":"session/resume","params":{"sessionId":sid_ctx,"cwd":dir.path()}}));
    assert_eq!(h.wait_response(48).1["error"]["code"], -32002);

    // 8. Auth-gated when signed out (-32000 for set_title and delete; auth/status still succeeds!).
    *backend.auth.lock().unwrap() = Some("signed_out");
    h.send(json!({"jsonrpc":"2.0","id":50,"method":"session/set_title","params":{"sessionId":sid,"title":"Denied"}}));
    assert_eq!(h.wait_response(50).1["error"]["code"], -32000);
    h.send(json!({"jsonrpc":"2.0","id":51,"method":"session/delete","params":{"sessionId":sid}}));
    assert_eq!(h.wait_response(51).1["error"]["code"], -32000);
    h.send(json!({"jsonrpc":"2.0","id":52,"method":"auth/status","params":{}}));
    assert_eq!(h.wait_response(52).1["result"]["state"], "unauthenticated");

    let _ = h.close_stdin();
}

#[test]
fn v2_review_fixes_auth_on_prompt_title_controls_and_complete_db_fault() {
    let dir = tempfile::tempdir().unwrap();
    let state = State::open(dir.path().join("state")).unwrap();
    let backend = ScriptedBackend::new();
    *backend.auth.lock().unwrap() = Some("chatgpt");
    let mut h = V2Harness::spawn(&state, false, backend.clone());
    h.initialize(1, false);
    let sid = h.new_session(2, dir.path());

    // 1. Control chars (ANSI escape, NUL) in session/set_title must be rejected with -32602;
    //    tab/newline normalize to spaces cleanly.
    for bad in ["esc\x1b[31mred", "nul\0byte", "bell\x07"] {
        h.send(json!({"jsonrpc":"2.0","id":10,"method":"session/set_title","params":{"sessionId":sid,"title":bad}}));
        assert_eq!(
            h.wait_response(10).1["error"]["code"],
            -32602,
            "control title should be rejected: {bad:?}"
        );
    }
    h.send(json!({"jsonrpc":"2.0","id":11,"method":"session/set_title","params":{"sessionId":sid,"title":"\tClean\nTitle\r"}}));
    assert_eq!(h.wait_response(11).1["result"]["title"], "Clean Title");

    // 2. Mid-session auth revocation blocks session/prompt with -32000 and zero backend dispatch.
    *backend.auth.lock().unwrap() = Some("signed_out");
    let dispatches_before = backend.dispatches.load(Ordering::Acquire);
    h.send(json!({"jsonrpc":"2.0","id":12,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"must-not-run"}]}}));
    assert_eq!(h.wait_response(12).1["error"]["code"], -32000);
    assert_eq!(
        backend.dispatches.load(Ordering::Acquire),
        dispatches_before
    );
    *backend.auth.lock().unwrap() = Some("chatgpt");

    // 3. SQLite persistence fault inside complete() must STILL emit an error IdleStateUpdate
    //    with uncertain dotsCli metadata AND answer pending session/close without hanging!
    let db_path = state.root.join("acp-v2-history.sqlite");
    struct DbFailFinishBackend {
        db: std::path::PathBuf,
    }
    impl Backend for DbFailFinishBackend {
        fn auth_methods(&self, _: &Value) -> Value {
            json!([])
        }
        fn auth_status(&self) -> Option<&'static str> {
            Some("chatgpt")
        }
        fn known_session(&self, _: &str) -> bool {
            false
        }
        fn execute(
            &self,
            e: Execution<'_>,
            emit: &mut dyn FnMut(Part),
        ) -> Result<Option<String>, String> {
            e.dispatch.store(true, Ordering::Release);
            emit(Part {
                index: Some(1),
                final_part: true,
                body: "delivered".into(),
            });
            // Install trigger so finish_confirmed's UPDATE on messages fails.
            let conn = rusqlite::Connection::open(&self.db).unwrap();
            conn.execute_batch(
                "CREATE TRIGGER fail_v2_finish BEFORE UPDATE ON messages BEGIN SELECT RAISE(ABORT, 'disk fault'); END;",
            )
            .unwrap();
            Ok(None)
        }
    }

    let _ = h.close_stdin();
    let mut h_db = V2Harness::spawn(&state, false, Arc::new(DbFailFinishBackend { db: db_path }));
    h_db.initialize(1, false);
    let sid_db = h_db.new_session(2, dir.path());
    h_db.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid_db,"prompt":[{"type":"text","text":"persist-fault"}]}}));
    assert!(h_db.wait_response(3).1["result"]["messageId"].is_string());
    let idle = h_db.wait_idle();
    let final_update = &idle.last().unwrap()["params"]["update"];
    assert_eq!(final_update["stopReason"], "error");
    assert_eq!(final_update["error"]["code"], -32603);
    assert_eq!(
        final_update["_meta"]["io.github.yahoohung/dotsCli"]["delivery"],
        "unconfirmed"
    );
    assert_eq!(
        final_update["_meta"]["io.github.yahoohung/dotsCli"]["retrySafe"],
        false
    );
    // Connection remains responsive after storage error.
    h_db.send(
        json!({"jsonrpc":"2.0","id":4,"method":"session/close","params":{"sessionId":sid_db}}),
    );
    assert!(h_db.wait_response(4).1.get("result").is_some());
    let _ = h_db.close_stdin();
}

#[test]
fn v2_archive_unarchive_list_filters_cancel_and_session_status() {
    let dir = tempfile::tempdir().unwrap();
    let state = State::open(dir.path().join("state")).unwrap();
    let backend = ScriptedBackend::new();
    *backend.auth.lock().unwrap() = Some("chatgpt");
    let mut h = V2Harness::spawn(&state, false, backend.clone());

    // 1. Capabilities advertise session.archive and session.status.
    let init = h.initialize(1, false);
    assert!(init["result"]["capabilities"]["session"]["archive"].is_object());
    assert!(init["result"]["capabilities"]["session"]["status"].is_object());

    // 2. session/status on unknown session -> -32002 with data.sessionId.
    h.send(json!({"jsonrpc":"2.0","id":2,"method":"session/status","params":{"sessionId":"never-created"}}));
    let r2 = h.wait_response(2).1;
    assert_eq!(r2["error"]["code"], -32002);
    assert_eq!(r2["error"]["data"]["sessionId"], "never-created");

    // 3. session/archive and session/unarchive on unknown session -> -32002 with data.sessionId.
    for (id, method) in [(3, "session/archive"), (4, "session/unarchive")] {
        h.send(
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":{"sessionId":"never-created"}}),
        );
        let resp = h.wait_response(id).1;
        assert_eq!(resp["error"]["code"], -32002, "method={method}");
        assert_eq!(resp["error"]["data"]["sessionId"], "never-created");
    }

    // 4. Unsupported archived filter in session/list -> -32602.
    h.send(json!({"jsonrpc":"2.0","id":5,"method":"session/list","params":{"archived":"_tck_unsupported"}}));
    assert_eq!(h.wait_response(5).1["error"]["code"], -32602);

    // 5. Create session -> status is open + idle; list carries archived: false.
    let sid = h.new_session(10, dir.path());
    h.send(json!({"jsonrpc":"2.0","id":11,"method":"session/status","params":{"sessionId":sid}}));
    let r11 = h.wait_response(11).1;
    assert_eq!(r11["result"]["status"], "open");
    assert_eq!(r11["result"]["state"]["state"], "idle");

    h.send(json!({"jsonrpc":"2.0","id":12,"method":"session/list","params":{"cwd":dir.path()}}));
    let listed = h.wait_response(12).1;
    assert_eq!(listed["result"]["sessions"][0]["sessionId"], sid);
    assert_eq!(listed["result"]["sessions"][0]["archived"], false);

    // 6. Archive while active & running: cancels held prompt (-32800), emits cancelled idle BEFORE archive response!
    let (started, _release) = backend.set_gate();
    h.send(json!({"jsonrpc":"2.0","id":13,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"work-before-archive"}]}}));
    assert!(h.wait_response(13).1["result"]["messageId"].is_string());
    assert_eq!(
        started.recv_timeout(Duration::from_secs(3)).unwrap(),
        "work-before-archive"
    );

    // While running, session/status reports open + running!
    h.send(json!({"jsonrpc":"2.0","id":14,"method":"session/status","params":{"sessionId":sid}}));
    let r14 = h.wait_response(14).1;
    assert_eq!(r14["result"]["status"], "open");
    assert_eq!(r14["result"]["state"]["state"], "running");

    // Queue a held prompt, then archive.
    h.send(json!({"jsonrpc":"2.0","id":15,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"held-before-archive"}]}}));
    h.send(json!({"jsonrpc":"2.0","id":16,"method":"session/archive","params":{"sessionId":sid}}));
    let mut saw_15_cancelled = false;
    let mut saw_idle_cancelled = false;
    let mut saw_archive_ok = false;
    while !saw_15_cancelled || !saw_idle_cancelled || !saw_archive_ok {
        let msg = h.read_msg();
        if msg.get("id") == Some(&json!(15)) {
            assert_eq!(msg["error"]["code"], -32800);
            saw_15_cancelled = true;
        } else if msg["method"] == "session/update"
            && msg["params"]["update"]["sessionUpdate"] == "state_update"
            && msg["params"]["update"]["state"] == "idle"
            && msg["params"]["update"]["stopReason"] == "cancelled"
        {
            assert!(
                !saw_archive_ok,
                "cancelled idle must precede archive response"
            );
            saw_idle_cancelled = true;
        } else if msg.get("id") == Some(&json!(16)) {
            assert!(msg.get("result").is_some());
            assert!(
                saw_idle_cancelled,
                "archive responded before cancelled idle"
            );
            saw_archive_ok = true;
        }
    }

    // 7. After archive: session/status reports saved; list views exclude/include/only work accurately; idempotent archive & unarchive!
    h.send(json!({"jsonrpc":"2.0","id":17,"method":"session/status","params":{"sessionId":sid}}));
    assert_eq!(h.wait_response(17).1["result"]["status"], "saved");

    h.send(json!({"jsonrpc":"2.0","id":18,"method":"session/list","params":{"cwd":dir.path()}}));
    assert_eq!(
        h.wait_response(18).1["result"]["sessions"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    h.send(json!({"jsonrpc":"2.0","id":19,"method":"session/list","params":{"cwd":dir.path(),"archived":"exclude"}}));
    assert_eq!(
        h.wait_response(19).1["result"]["sessions"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    h.send(json!({"jsonrpc":"2.0","id":20,"method":"session/list","params":{"cwd":dir.path(),"archived":"only"}}));
    let only = h.wait_response(20).1;
    assert_eq!(only["result"]["sessions"][0]["sessionId"], sid);
    assert_eq!(only["result"]["sessions"][0]["archived"], true);
    h.send(json!({"jsonrpc":"2.0","id":21,"method":"session/list","params":{"cwd":dir.path(),"archived":"include"}}));
    let inc = h.wait_response(21).1;
    assert_eq!(inc["result"]["sessions"][0]["sessionId"], sid);
    assert_eq!(inc["result"]["sessions"][0]["archived"], true);

    // Idempotent second archive succeeds.
    h.send(json!({"jsonrpc":"2.0","id":22,"method":"session/archive","params":{"sessionId":sid}}));
    assert!(h.wait_response(22).1.get("result").is_some());

    // Unarchive twice (idempotent) restores default view and removes from `only`.
    h.send(
        json!({"jsonrpc":"2.0","id":23,"method":"session/unarchive","params":{"sessionId":sid}}),
    );
    assert!(h.wait_response(23).1.get("result").is_some());
    h.send(
        json!({"jsonrpc":"2.0","id":24,"method":"session/unarchive","params":{"sessionId":sid}}),
    );
    assert!(h.wait_response(24).1.get("result").is_some());

    h.send(json!({"jsonrpc":"2.0","id":25,"method":"session/list","params":{"cwd":dir.path()}}));
    let restored = h.wait_response(25).1;
    assert_eq!(restored["result"]["sessions"][0]["sessionId"], sid);
    assert_eq!(restored["result"]["sessions"][0]["archived"], false);
    h.send(json!({"jsonrpc":"2.0","id":26,"method":"session/list","params":{"cwd":dir.path(),"archived":"only"}}));
    assert_eq!(
        h.wait_response(26).1["result"]["sessions"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // Archive idle active session cleanly.
    let sid_idle = h.new_session(27, dir.path());
    h.send(
        json!({"jsonrpc":"2.0","id":28,"method":"session/archive","params":{"sessionId":sid_idle}}),
    );
    assert!(h.wait_response(28).1.get("result").is_some());

    // Delete removes from all three archived views.
    h.send(
        json!({"jsonrpc":"2.0","id":29,"method":"session/delete","params":{"sessionId":sid_idle}}),
    );
    assert!(h.wait_response(29).1.get("result").is_some());
    for (id, filter) in [(30, "exclude"), (31, "include"), (32, "only")] {
        h.send(json!({"jsonrpc":"2.0","id":id,"method":"session/list","params":{"cwd":dir.path(),"archived":filter}}));
        let resp = h.wait_response(id).1;
        let ids: Vec<&str> = resp["result"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["sessionId"].as_str())
            .collect();
        assert!(!ids.contains(&sid_idle.as_str()));
    }

    // 8. Auth-gated when signed out (-32000 for archive, unarchive, status).
    *backend.auth.lock().unwrap() = Some("signed_out");
    for (id, method) in [
        (40, "session/archive"),
        (41, "session/unarchive"),
        (42, "session/status"),
    ] {
        h.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":{"sessionId":sid}}));
        assert_eq!(
            h.wait_response(id).1["error"]["code"],
            -32000,
            "method={method}"
        );
    }

    let _ = h.close_stdin();
}

struct V2ToolBackend;

impl Backend for V2ToolBackend {
    fn auth_methods(&self, _: &Value) -> Value {
        json!([])
    }
    fn auth_status(&self) -> Option<&'static str> {
        None
    }
    fn known_session(&self, _: &str) -> bool {
        false
    }
    fn execute(
        &self,
        e: Execution<'_>,
        emit: &mut dyn FnMut(Part),
    ) -> Result<Option<String>, String> {
        e.dispatch.store(true, Ordering::Release);
        let text = &e.prompt.text;
        let marker = text
            .split("put ONLY ")
            .nth(1)
            .and_then(|rest| rest.split('{').next())
            .unwrap_or("");
        if text.contains("Continue the same request with this MCP tool result") {
            if text.contains("LOOP_FOREVER") {
                emit(Part {
                    index: Some(1),
                    final_part: true,
                    body: format!(
                        r#"{marker}{{"server":"sample","tool":"lookup","arguments":{{"mode":"loop"}}}}"#
                    ),
                });
                return Ok(None);
            }
            let body = if text.contains("VALUE42") && text.contains("[redacted]") {
                "FINAL:VALUE42:[redacted]"
            } else if text.contains("\"isError\":true") {
                "FINAL:TOOL_ERR_HANDLED"
            } else {
                "FINAL:UNEXPECTED"
            };
            emit(Part {
                index: Some(1),
                final_part: true,
                body: body.into(),
            });
            return Ok(None);
        }
        let body = if text.starts_with("call-tool") {
            format!(r#"{marker}{{"server":"sample","tool":"lookup","arguments":{{"n":42}}}}"#)
        } else if text.starts_with("call-is-error") {
            format!(r#"{marker}{{"server":"sample","tool":"lookup","arguments":{{"mode":"err"}}}}"#)
        } else if text.starts_with("call-huge") {
            format!(
                r#"{marker}{{"server":"sample","tool":"lookup","arguments":{{"mode":"huge"}}}}"#
            )
        } else if text.starts_with("call-loop") {
            format!(
                r#"{marker}{{"server":"sample","tool":"lookup","arguments":{{"mode":"loop"}}}}"#
            )
        } else if text.starts_with("call-unknown") {
            format!(r#"{marker}{{"server":"sample","tool":"missing","arguments":{{}}}}"#)
        } else if text.starts_with("call-bad-json") {
            emit(Part {
                index: Some(1),
                final_part: true,
                body: format!("{marker}{{not-json}}"),
            });
            emit(Part {
                index: Some(2),
                final_part: false,
                body: "ignored after failure".into(),
            });
            return Ok(None);
        } else if text.starts_with("stale-nonce") {
            "MCP-0123456789abcdef0123456789abcdef {\"server\":\"sample\",\"tool\":\"lookup\",\"arguments\":{}}".into()
        } else {
            format!("plain:{text}")
        };
        emit(Part {
            index: Some(1),
            final_part: true,
            body,
        });
        Ok(None)
    }
}

#[test]
fn v2_stdio_mcp_validation_permissions_tool_lifecycle_and_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let state = State::open(dir.path().join("state")).unwrap();
    let backend = Arc::new(V2ToolBackend);
    let mut h = V2Harness::spawn(&state, false, backend);

    // 1. Capabilities advertise session.mcp.stdio (and NOT http).
    let init = h.initialize(1, false);
    assert!(
        init["result"]["capabilities"]["session"]["mcp"]["stdio"].is_object(),
        "expected capabilities.session.mcp.stdio in {init}"
    );
    assert!(init["result"]["capabilities"]["session"]["mcp"]
        .get("http")
        .is_none());

    // 2. Validation errors (-32602): unsupported transport, duplicate names, relative command, bad env.
    for (id, servers) in [
        (
            2,
            json!([{"type":"http","name":"h","url":"https://example.invalid"}]),
        ),
        (3, json!([{"type":"_tck_unsupported","name":"u"}])),
        (
            4,
            json!([
                {"type":"stdio","name":"dup","command":"/nonexistent/a","args":[]},
                {"type":"stdio","name":"dup","command":"/nonexistent/b","args":[]}
            ]),
        ),
        (
            5,
            json!([{"type":"stdio","name":"rel","command":"./relative-mcp","args":[]}]),
        ),
        (
            6,
            json!([{"type":"stdio","name":"badenv","command":"/nonexistent/a","args":[],"env":[{"name":"A=B","value":"1"}]}]),
        ),
        (
            8,
            Value::Array(
                (0..33)
                    .map(|i| json!({"type":"stdio","name":format!("s{i}"),"command":"/nonexistent/a","args":[]}))
                    .collect(),
            ),
        ),
    ] {
        h.send(json!({
            "jsonrpc":"2.0","id":id,"method":"session/new",
            "params":{"cwd":dir.path(),"mcpServers":servers}
        }));
        assert_eq!(
            h.wait_response(id).1["error"]["code"],
            -32602,
            "expected -32602 for case id={id}"
        );
    }

    // 3. ACP-MCP-201: well-formed absolute non-runnable stdio server is skipped, session/new succeeds!
    h.send(json!({
        "jsonrpc":"2.0","id":7,"method":"session/new",
        "params":{"cwd":dir.path(),"mcpServers":[
            {"type":"stdio","name":"unrunnable","command":"/nonexistent/tck-mcp-server","args":[]}
        ]}
    }));
    let r7 = h.wait_response(7).1;
    assert!(r7["result"]["sessionId"].is_string(), "ACP-MCP-201: {r7}");
    let _ = h.wait_idle();

    // 4. Launch real Python stdio MCP fixture with canary env secret.
    let canary = "canary-v2-secret-999";
    let script = r#"
import json, sys, os
assert os.environ["API_SECRET"] == "canary-v2-secret-999"
open("mcp_pid", "w").write(str(os.getpid()))
for raw in sys.stdin:
    msg = json.loads(raw)
    method = msg.get("method")
    if method == "initialize":
        result = {"protocolVersion": msg["params"]["protocolVersion"], "capabilities": {"tools": {}}, "serverInfo": {"name": "sample", "version": "1"}}
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        result = {"tools": [{"name": "lookup", "description": "Look up value", "inputSchema": {"type": "object"}}]}
    elif method == "tools/call":
        args = msg["params"].get("arguments") or {}
        mode = args.get("mode")
        if mode == "err":
            result = {"content": [{"type": "text", "text": "tool failed"}], "isError": True}
        elif mode == "huge":
            result = {"content": [{"type": "text", "text": "X" * 70000}]}
        elif mode == "loop":
            result = {"content": [{"type": "text", "text": "LOOP_FOREVER"}]}
        else:
            open("mcp_calls", "a").write("1")
            result = {"content": [{"type": "text", "text": "VALUE42 " + os.environ["API_SECRET"]}]}
    else:
        raise RuntimeError(method)
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
"#;
    let mcp_cfg = json!([{
        "type": "stdio",
        "name": "sample",
        "command": "/usr/bin/python3",
        "args": ["-c", script],
        "env": [{"name": "API_SECRET", "value": canary}]
    }]);
    h.send(json!({
        "jsonrpc":"2.0","id":10,"method":"session/new",
        "params":{"cwd":dir.path(),"mcpServers":mcp_cfg}
    }));
    let sid = h.wait_response(10).1["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = h.wait_idle();

    let wait_permission = |h: &mut V2Harness| -> (Vec<Value>, Value) {
        let mut seen = Vec::new();
        loop {
            let msg = h.read_msg();
            assert!(!msg.to_string().contains(canary), "canary leaked in {msg}");
            if msg.get("method").and_then(Value::as_str) == Some("session/request_permission") {
                return (seen, msg);
            }
            seen.push(msg);
        }
    };

    // 4a. ALLOW path.
    h.send(json!({"jsonrpc":"2.0","id":11,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"call-tool"}]}}));
    assert!(h.wait_response(11).1["result"]["messageId"].is_string());
    let (pre_perm, perm_req) = wait_permission(&mut h);
    assert!(pre_perm.iter().any(|m| {
        m["params"]["update"]["sessionUpdate"] == "tool_call_update"
            && m["params"]["update"]["status"] == "pending"
    }));
    assert!(pre_perm.iter().any(|m| {
        m["params"]["update"]["sessionUpdate"] == "state_update"
            && m["params"]["update"]["state"] == "requires_action"
    }));
    assert_eq!(perm_req["params"]["sessionId"], sid);
    assert_eq!(perm_req["params"]["subject"]["type"], "tool_call");
    let options = perm_req["params"]["options"].as_array().unwrap();
    assert_eq!(options.len(), 2);
    let allow_opt_1 = options[0]["optionId"].as_str().unwrap().to_string();
    let deny_opt_1 = options[1]["optionId"].as_str().unwrap().to_string();
    assert_ne!(allow_opt_1, deny_opt_1);

    h.send(json!({"jsonrpc":"2.0","id":12,"method":"session/status","params":{"sessionId":sid}}));
    let status_wait = h.wait_response(12).1;
    assert_eq!(status_wait["result"]["status"], "open");
    assert_eq!(status_wait["result"]["state"]["state"], "requires_action");

    h.send(json!({
        "jsonrpc":"2.0","id":perm_req["id"],
        "result":{"outcome":{"outcome":"selected","optionId":allow_opt_1}}
    }));
    let post_allow = h.wait_idle();
    for m in &post_allow {
        assert!(!m.to_string().contains(canary), "canary leaked in {m}");
    }
    assert!(post_allow.iter().any(|m| {
        m["params"]["update"]["sessionUpdate"] == "tool_call_update"
            && m["params"]["update"]["status"] == "in_progress"
    }));
    assert!(post_allow.iter().any(|m| {
        m["params"]["update"]["sessionUpdate"] == "tool_call_update"
            && m["params"]["update"]["status"] == "completed"
            && m["params"]["update"]["rawOutput"]
                .to_string()
                .contains("[redacted]")
    }));
    assert!(post_allow.iter().any(|m| {
        m["params"]["update"]["sessionUpdate"] == "agent_message"
            && m["params"]["update"]["content"][0]["text"] == "FINAL:VALUE42:[redacted]"
    }));
    assert_eq!(
        post_allow.last().unwrap()["params"]["update"]["stopReason"],
        "end_turn"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("mcp_calls")).unwrap(),
        "1"
    );

    // 4b. DENY, STALE optionId, UNKNOWN custom outcome, JSON-RPC error.
    for (req_id, mode) in [
        (20, "deny"),
        (21, "stale"),
        (22, "custom"),
        (23, "rpc_error"),
    ] {
        h.send(json!({"jsonrpc":"2.0","id":req_id,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"call-tool"}]}}));
        assert!(h.wait_response(req_id).1["result"]["messageId"].is_string());
        let (_, preq) = wait_permission(&mut h);
        let opts = preq["params"]["options"].as_array().unwrap();
        let deny_id = opts[1]["optionId"].as_str().unwrap();
        assert_ne!(opts[0]["optionId"].as_str().unwrap(), allow_opt_1);
        match mode {
            "deny" => h.send(json!({"jsonrpc":"2.0","id":preq["id"],"result":{"outcome":{"outcome":"selected","optionId":deny_id}}})),
            "stale" => h.send(json!({"jsonrpc":"2.0","id":preq["id"],"result":{"outcome":{"outcome":"selected","optionId":allow_opt_1}}})),
            "custom" => h.send(json!({"jsonrpc":"2.0","id":preq["id"],"result":{"outcome":{"outcome":"_tck_unknown"}}})),
            "rpc_error" => h.send(json!({"jsonrpc":"2.0","id":preq["id"],"error":{"code":-32603,"message":"denied by error"}})),
            _ => unreachable!(),
        }
        let updates = h.wait_idle();
        assert!(
            updates.iter().any(|m| {
                m["params"]["update"]["sessionUpdate"] == "tool_call_update"
                    && m["params"]["update"]["status"] == "failed"
            }),
            "mode={mode}: expected failed tool_call_update in {updates:?}"
        );
        assert!(
            !updates.iter().any(|m| {
                m["params"]["update"]["sessionUpdate"] == "tool_call_update"
                    && m["params"]["update"]["status"] == "completed"
            }),
            "mode={mode}: denied tool must never complete"
        );
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join("mcp_calls")).unwrap(),
        "1",
        "denied/stale/custom/error permissions must never execute MCP tool"
    );

    // 4c. Session cancel while permission is pending sends $/cancel_request and ends cancelled.
    h.send(json!({"jsonrpc":"2.0","id":30,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"call-tool"}]}}));
    assert!(h.wait_response(30).1["result"]["messageId"].is_string());
    let (_, preq_cancel) = wait_permission(&mut h);
    h.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}));
    let cancel_updates = h.wait_idle();
    assert!(
        cancel_updates.iter().any(|m| {
            m["method"] == "$/cancel_request" && m["params"]["requestId"] == preq_cancel["id"]
        }),
        "expected $/cancel_request in {cancel_updates:?}"
    );
    assert!(cancel_updates.iter().any(|m| {
        m["params"]["update"]["sessionUpdate"] == "tool_call_update"
            && m["params"]["update"]["status"] == "cancelled"
    }));
    assert_eq!(
        cancel_updates.last().unwrap()["params"]["update"]["stopReason"],
        "cancelled"
    );

    // 4d. Malformed tool JSON, unknown tool, and stale nonce never execute tools.
    for (id, text) in [
        (31, "call-unknown"),
        (32, "call-bad-json"),
        (33, "stale-nonce"),
    ] {
        h.send(json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":text}]}}));
        assert!(h.wait_response(id).1["result"]["messageId"].is_string());
        let updates = h.wait_idle();
        assert_eq!(
            updates.last().unwrap()["params"]["update"]["stopReason"],
            "error",
            "case={text}"
        );
    }

    // 4e. Tool returning isError:true emits failed tool_call_update with rawOutput and continues to final answer.
    h.send(json!({"jsonrpc":"2.0","id":34,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"call-is-error"}]}}));
    assert!(h.wait_response(34).1["result"]["messageId"].is_string());
    let (_, preq_err) = wait_permission(&mut h);
    let allow_err = preq_err["params"]["options"][0]["optionId"]
        .as_str()
        .unwrap()
        .to_string();
    h.send(json!({"jsonrpc":"2.0","id":preq_err["id"],"result":{"outcome":{"outcome":"selected","optionId":allow_err}}}));
    let err_updates = h.wait_idle();
    assert!(err_updates.iter().any(|m| {
        m["params"]["update"]["sessionUpdate"] == "tool_call_update"
            && m["params"]["update"]["status"] == "failed"
            && m["params"]["update"]["rawOutput"]["isError"] == true
    }));
    assert_eq!(
        err_updates.last().unwrap()["params"]["update"]["stopReason"],
        "end_turn"
    );

    // 4f. Oversized tool result (>65536 bytes) ends with error after reporting tool_call_update.
    h.send(json!({"jsonrpc":"2.0","id":35,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"call-huge"}]}}));
    assert!(h.wait_response(35).1["result"]["messageId"].is_string());
    let (_, preq_huge) = wait_permission(&mut h);
    let allow_huge = preq_huge["params"]["options"][0]["optionId"]
        .as_str()
        .unwrap()
        .to_string();
    h.send(json!({"jsonrpc":"2.0","id":preq_huge["id"],"result":{"outcome":{"outcome":"selected","optionId":allow_huge}}}));
    let huge_updates = h.wait_idle();
    assert_eq!(
        huge_updates.last().unwrap()["params"]["update"]["stopReason"],
        "error"
    );

    // 4g. Round limit (8 tool rounds) stops infinite tool loops cleanly.
    h.send(json!({"jsonrpc":"2.0","id":36,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"call-loop"}]}}));
    assert!(h.wait_response(36).1["result"]["messageId"].is_string());
    for _ in 0..8 {
        let (_, preq_loop) = wait_permission(&mut h);
        let allow_loop = preq_loop["params"]["options"][0]["optionId"]
            .as_str()
            .unwrap()
            .to_string();
        h.send(json!({"jsonrpc":"2.0","id":preq_loop["id"],"result":{"outcome":{"outcome":"selected","optionId":allow_loop}}}));
    }
    let loop_updates = h.wait_idle();
    assert_eq!(
        loop_updates.last().unwrap()["params"]["update"]["stopReason"],
        "error"
    );

    // 5. session/resume with mcpServers reconnects cleanly without leaking canary.
    h.send(json!({
        "jsonrpc":"2.0","id":40,"method":"session/resume",
        "params":{"sessionId":sid,"cwd":dir.path(),"mcpServers":mcp_cfg}
    }));
    let (res_notifs, res_resp) = h.wait_response(40);
    assert!(res_resp.get("result").is_some());
    for m in res_notifs.iter().chain(std::iter::once(&res_resp)) {
        assert!(!m.to_string().contains(canary));
    }

    // 6. session/close terminates MCP child process.
    let pid: i32 = std::fs::read_to_string(dir.path().join("mcp_pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    h.send(json!({"jsonrpc":"2.0","id":41,"method":"session/close","params":{"sessionId":sid}}));
    assert!(h.wait_response(41).1.get("result").is_some());
    assert_ne!(
        unsafe { libc::kill(pid, 0) },
        0,
        "MCP child must be reaped on session/close"
    );

    let _ = h.close_stdin();
}
