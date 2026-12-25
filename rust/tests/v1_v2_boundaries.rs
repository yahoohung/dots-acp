//! Comprehensive TDD boundary tests for ACP v1 (`server.rs`, `mcp.rs`, `turn.rs`),
//! shared RPC/prompt normalization (`rpc.rs`, `prompt.rs`), and recovery/framing edge cases.

use base64::{engine::general_purpose::STANDARD, Engine};
use dots_acp::{
    engine::{Backend, Execution},
    framing::Part,
    prompt::{self, MAX_RPC},
    rpc,
    server::{serve, serve_with_shutdown, Options},
};
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Cursor, PipeReader, PipeWriter, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::Duration,
};

#[derive(Clone)]
enum Plan {
    Ok(String, Option<String>),
    ErrBefore(String),
}

struct FlexBackend {
    auth: Mutex<Option<&'static str>>,
    remote_work: AtomicBool,
    unresolved: AtomicBool,
    history: Option<PathBuf>,
    plan: Mutex<Plan>,
    gate: Mutex<Option<(mpsc::Sender<String>, mpsc::Receiver<()>)>>,
}

impl FlexBackend {
    fn new(history: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            auth: Mutex::new(None),
            remote_work: AtomicBool::new(false),
            unresolved: AtomicBool::new(false),
            history,
            plan: Mutex::new(Plan::Ok("reply".into(), None)),
            gate: Mutex::new(None),
        })
    }

    fn arm_gate(&self) -> (mpsc::Receiver<String>, mpsc::Sender<()>) {
        let (stx, srx) = mpsc::channel();
        let (gtx, grx) = mpsc::channel();
        *self.gate.lock().unwrap() = Some((stx, grx));
        (srx, gtx)
    }
}

impl Backend for FlexBackend {
    fn auth_methods(&self, _: &Value) -> Value {
        json!([{"id":"chatgpt","name":"ChatGPT"}])
    }
    fn auth_status(&self) -> Option<&'static str> {
        *self.auth.lock().unwrap()
    }
    fn known_session(&self, _: &str) -> bool {
        false
    }
    fn history_path(&self) -> Option<PathBuf> {
        self.history.clone()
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
        if let Some((stx, grx)) = self.gate.lock().unwrap().take() {
            let _ = stx.send(e.prompt.text.clone());
            loop {
                if e.cancel.load(Ordering::Acquire) {
                    if self.remote_work.load(Ordering::Acquire) {
                        e.dispatch.store(true, Ordering::Release);
                    }
                    return Err("cancelled in gate".into());
                }
                match grx.recv_timeout(Duration::from_millis(10)) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                }
            }
        }
        match self.plan.lock().unwrap().clone() {
            Plan::Ok(body, suggestion) => {
                e.dispatch.store(true, Ordering::Release);
                emit(Part {
                    index: Some(1),
                    final_part: true,
                    body,
                });
                Ok(suggestion)
            }
            Plan::ErrBefore(msg) => Err(msg),
        }
    }
}

struct V1Pipe {
    tx: Option<PipeWriter>,
    rx: Option<BufReader<PipeReader>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<std::io::Result<()>>>,
}

impl V1Pipe {
    fn spawn(backend: Arc<dyn Backend>, opts: Options) -> Self {
        let (in_r, in_w) = std::io::pipe().unwrap();
        let (out_r, out_w) = std::io::pipe().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = shutdown.clone();
        let handle = thread::spawn(move || {
            serve_with_shutdown(BufReader::new(in_r), out_w, backend, opts, stop)
        });
        Self {
            tx: Some(in_w),
            rx: Some(BufReader::new(out_r)),
            shutdown,
            handle: Some(handle),
        }
    }

    fn send(&mut self, value: Value) {
        let tx = self.tx.as_mut().unwrap();
        writeln!(tx, "{value}").unwrap();
        tx.flush().unwrap();
    }

    fn send_raw(&mut self, line: &str) {
        let tx = self.tx.as_mut().unwrap();
        writeln!(tx, "{line}").unwrap();
        tx.flush().unwrap();
    }

    fn read_msg(&mut self) -> Value {
        let mut line = String::new();
        let n = self.rx.as_mut().unwrap().read_line(&mut line).unwrap();
        assert!(n > 0, "unexpected EOF from v1 server");
        serde_json::from_str(&line).unwrap()
    }

    fn wait_id(&mut self, id: i64) -> (Vec<Value>, Value) {
        let mut notifs = Vec::new();
        loop {
            let msg = self.read_msg();
            if msg.get("id").and_then(Value::as_i64) == Some(id) && msg.get("method").is_none() {
                return (notifs, msg);
            }
            notifs.push(msg);
        }
    }

    fn finish(mut self) -> std::io::Result<()> {
        self.tx.take();
        self.rx.take();
        self.handle.take().unwrap().join().unwrap()
    }
}

impl Drop for V1Pipe {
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
fn v1_server_validation_auth_suggestions_cancel_errors_and_queue_limits() {
    let dir = tempfile::tempdir().unwrap();
    let other_dir = tempfile::tempdir().unwrap();
    let backend = FlexBackend::new(Some(dir.path().join("h.sqlite")));
    let mut s = V1Pipe::spawn(
        backend.clone(),
        Options {
            logical: true,
            t3_compat: false,
        },
    );

    // Pre-init errors: notification ignored, non-object params, request before init, invalid protocolVersion.
    s.send(json!({"jsonrpc":"2.0","method":"custom/notify","params":{}}));
    s.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":[]}));
    assert_eq!(s.wait_id(1).1["error"]["code"], -32602);
    s.send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":[]}}));
    assert_eq!(s.wait_id(2).1["error"]["code"], -32600);
    s.send(json!({"jsonrpc":"2.0","id":3,"method":"initialize","params":{"protocolVersion":0}}));
    assert_eq!(s.wait_id(3).1["error"]["code"], -32602);

    // Initialize with promptSuggestions enabled; repeated initialize rejected (-32600).
    s.send(json!({
        "jsonrpc":"2.0","id":4,"method":"initialize",
        "params":{"protocolVersion":1,"clientCapabilities":{"session":{"promptSuggestions":{}}}}
    }));
    assert_eq!(s.wait_id(4).1["result"]["protocolVersion"], 1);
    s.send(json!({"jsonrpc":"2.0","id":5,"method":"initialize","params":{"protocolVersion":1}}));
    assert_eq!(s.wait_id(5).1["error"]["code"], -32600);

    // Unknown method -> -32601; session/close missing sessionId -> -32602.
    s.send(json!({"jsonrpc":"2.0","id":6,"method":"unknown/method","params":{}}));
    assert_eq!(s.wait_id(6).1["error"]["code"], -32601);
    s.send(json!({"jsonrpc":"2.0","id":7,"method":"session/close","params":{}}));
    assert_eq!(s.wait_id(7).1["error"]["code"], -32602);

    // Auth checks on session/new: signed_out (-32000), api_key (-32000), unknown (-32603).
    *backend.auth.lock().unwrap() = Some("signed_out");
    s.send(json!({"jsonrpc":"2.0","id":8,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":[]}}));
    let r8 = s.wait_id(8).1;
    assert_eq!(r8["error"]["code"], -32000);
    assert!(r8["error"]["data"]["authMethods"].is_array());

    *backend.auth.lock().unwrap() = Some("unknown");
    s.send(json!({"jsonrpc":"2.0","id":9,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":[]}}));
    assert_eq!(s.wait_id(9).1["error"]["code"], -32603);
    *backend.auth.lock().unwrap() = Some("chatgpt");

    // session/new validation: bad cwd, systemPrompt, additionalDirectories.
    s.send(json!({"jsonrpc":"2.0","id":10,"method":"session/new","params":{"cwd":"rel","mcpServers":[]}}));
    assert_eq!(s.wait_id(10).1["error"]["code"], -32602);
    s.send(json!({"jsonrpc":"2.0","id":11,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":[],"systemPrompt":"x"}}));
    assert_eq!(s.wait_id(11).1["error"]["code"], -32602);
    s.send(json!({"jsonrpc":"2.0","id":12,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":[],"additionalDirectories":["/tmp"]}}));
    assert_eq!(s.wait_id(12).1["error"]["code"], -32602);

    // Create valid session.
    s.send(json!({"jsonrpc":"2.0","id":13,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":[]}}));
    let sid = s.wait_id(13).1["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    // session/resume validation: missing sessionId, unknown sessionId, cwd mismatch.
    s.send(json!({"jsonrpc":"2.0","id":14,"method":"session/resume","params":{"cwd":dir.path(),"mcpServers":[]}}));
    assert_eq!(s.wait_id(14).1["error"]["code"], -32602);
    s.send(json!({"jsonrpc":"2.0","id":15,"method":"session/resume","params":{"sessionId":"nope","cwd":dir.path(),"mcpServers":[]}}));
    assert_eq!(s.wait_id(15).1["error"]["code"], -32002);
    s.send(json!({"jsonrpc":"2.0","id":16,"method":"session/resume","params":{"sessionId":sid,"cwd":other_dir.path(),"mcpServers":[]}}));
    assert_eq!(s.wait_id(16).1["error"]["code"], -32002);

    // Prompt with suggestion -> emits prompt_suggestions_update before end_turn!
    *backend.plan.lock().unwrap() = Plan::Ok("answer".into(), Some("Try follow-up".into()));
    s.send(json!({"jsonrpc":"2.0","id":17,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"hi"}]}}));
    let (notifs, r17) = s.wait_id(17);
    assert_eq!(r17["result"]["stopReason"], "end_turn");
    assert!(notifs
        .iter()
        .any(|n| n["params"]["update"]["sessionUpdate"] == "prompt_suggestions_update"));

    // Prompt returning backend error (not cancelled) -> -32603.
    *backend.plan.lock().unwrap() = Plan::ErrBefore("backend error".into());
    s.send(json!({"jsonrpc":"2.0","id":18,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"fail"}]}}));
    assert_eq!(s.wait_id(18).1["error"]["code"], -32603);

    // Prompt & cancel validation errors: missing sessionId, unknown session, missing prompt, invalid prompt, cancel as request.
    s.send(json!({"jsonrpc":"2.0","id":19,"method":"session/prompt","params":{"prompt":[{"type":"text","text":"x"}]}}));
    assert_eq!(s.wait_id(19).1["error"]["code"], -32602);
    s.send(json!({"jsonrpc":"2.0","id":20,"method":"session/prompt","params":{"sessionId":"missing","prompt":[{"type":"text","text":"x"}]}}));
    assert_eq!(s.wait_id(20).1["error"]["code"], -32002);
    s.send(json!({"jsonrpc":"2.0","id":21,"method":"session/prompt","params":{"sessionId":sid}}));
    assert_eq!(s.wait_id(21).1["error"]["code"], -32602);
    s.send(json!({"jsonrpc":"2.0","id":22,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"   "}]}}));
    assert_eq!(s.wait_id(22).1["error"]["code"], -32602);
    s.send(json!({"jsonrpc":"2.0","id":23,"method":"session/cancel","params":{"sessionId":sid}}));
    assert_eq!(s.wait_id(23).1["error"]["code"], -32600);
    // Idle session/cancel notification is silently ignored.
    s.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}));

    // Uncertain cancel: remote_work + dispatched + cancelled -> _meta.dotsCli.remoteCancellation == "unconfirmed".
    backend.remote_work.store(true, Ordering::Release);
    let (started, _release) = backend.arm_gate();
    s.send(json!({"jsonrpc":"2.0","id":24,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"remote-cancel"}]}}));
    assert_eq!(
        started.recv_timeout(Duration::from_secs(3)).unwrap(),
        "remote-cancel"
    );

    // While busy, session/resume rejects with -32603 ("Session has work in progress").
    s.send(json!({"jsonrpc":"2.0","id":25,"method":"session/resume","params":{"sessionId":sid,"cwd":dir.path(),"mcpServers":[]}}));
    assert_eq!(s.wait_id(25).1["error"]["code"], -32603);

    // Fill queue to 64 total (1 active + 63 queued) -> 65th fails with -32603.
    for i in 0..63 {
        s.send(json!({"jsonrpc":"2.0","id":100 + i,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":format!("q{i}")}]}}));
    }
    s.send(json!({"jsonrpc":"2.0","id":199,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"overflow"}]}}));
    assert_eq!(s.wait_id(199).1["error"]["code"], -32603);

    // session/close cancels active + all 63 queued turns and responds {}.
    s.send(json!({"jsonrpc":"2.0","id":200,"method":"session/close","params":{"sessionId":sid}}));
    let mut saw_24_meta = false;
    let mut saw_200 = false;
    while !saw_200 {
        let msg = s.read_msg();
        if msg.get("id") == Some(&json!(24)) {
            assert_eq!(msg["result"]["stopReason"], "cancelled");
            assert_eq!(
                msg["result"]["_meta"]["dotsCli"]["remoteCancellation"],
                "unconfirmed"
            );
            saw_24_meta = true;
        } else if msg.get("id") == Some(&json!(200)) {
            assert!(msg.get("result").is_some());
            saw_200 = true;
        }
    }
    assert!(saw_24_meta);

    // Resume with unresolved_delivery reports state == "unknown".
    backend.unresolved.store(true, Ordering::Release);
    s.send(json!({"jsonrpc":"2.0","id":201,"method":"session/resume","params":{"sessionId":sid,"cwd":dir.path(),"mcpServers":[]}}));
    let r201 = s.wait_id(201).1;
    assert_eq!(r201["result"]["_meta"]["dotsCli"]["state"], "unknown");

    // Oversized frame > MAX_RPC -> -32600.
    let huge = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":202,\"method\":\"session/prompt\",\"params\":{{\"pad\":\"{}\"}}}}",
        "z".repeat(MAX_RPC + 32)
    );
    s.send_raw(&huge);
    let big_err = s.read_msg();
    assert_eq!(big_err["error"]["code"], -32600);

    assert!(s.finish().is_ok());
}

#[derive(Clone, Default)]
struct SharedOut(Arc<Mutex<Vec<u8>>>);
impl Write for SharedOut {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn v1_non_logical_single_session_and_t3_bridge_filters() {
    let dir = tempfile::tempdir().unwrap();
    let backend = FlexBackend::new(None);

    // 1. Non-logical mode rejects second session/new and rejects session/load.
    let out = SharedOut::default();
    let input = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":[]}}),
        json!({"jsonrpc":"2.0","id":3,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":[]}}),
        json!({"jsonrpc":"2.0","id":4,"method":"session/load","params":{"sessionId":"x","cwd":dir.path(),"mcpServers":[]}}),
    ]
    .iter()
    .map(Value::to_string)
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";
    serve(
        Cursor::new(input.into_bytes()),
        out.clone(),
        backend.clone(),
        Options {
            logical: false,
            t3_compat: false,
        },
    )
    .unwrap();
    let bytes = out.0.lock().unwrap().clone();
    let replies: Vec<Value> = String::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(replies[1]["result"]["sessionId"].is_string());
    assert_eq!(replies[2]["error"]["code"], -32603);
    assert_eq!(replies[3]["error"]["code"], -32601);

    // 2. T3 compat rejects non-bridge MCP servers (wrong type, missing arg, missing env).
    let mut s = V1Pipe::spawn(
        backend,
        Options {
            logical: true,
            t3_compat: true,
        },
    );
    s.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientInfo":{"name":"t3-code","version":"1"}}}));
    assert_eq!(s.wait_id(1).1["result"]["protocolVersion"], 1);
    for (id, srv) in [
        (
            2,
            json!({"name":"bad-type","type":"http","command":"x","args":["acp-mcp-bridge"],"env":[]}),
        ),
        (
            3,
            json!({"name":"no-bridge-arg","type":"stdio","command":"x","args":["other"],"env":[{"name":"T3_ACP_MCP_ENDPOINT","value":"u"},{"name":"T3_ACP_MCP_AUTHORIZATION","value":"k"}]}),
        ),
        (
            4,
            json!({"name":"no-env","type":"stdio","command":"x","args":["acp-mcp-bridge"],"env":[{"name":"T3_ACP_MCP_ENDPOINT","value":"u"}]}),
        ),
    ] {
        s.send(json!({"jsonrpc":"2.0","id":id,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":[srv]}}));
        assert_eq!(s.wait_id(id).1["error"]["code"], -32602, "id={id}");
    }
    assert!(s.finish().is_ok());
}

const PAGINATED_MCP_SERVER: &str = r#"#!/usr/bin/env python3
import json, os, sys
mode = os.environ.get("MCP_MODE", "ok")
for raw in sys.stdin:
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        if mode == "bad_proto":
            print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":"1999-01-01","capabilities":{},"serverInfo":{"name":"f","version":"1"}}}), flush=True)
            continue
        print(json.dumps({
            "jsonrpc":"2.0","id":mid,
            "result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}
        }), flush=True)
    elif method == "tools/list":
        if mode == "dup_cursor":
            print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"tools":[],"nextCursor":"loop"}}), flush=True)
            continue
        if mode == "bad_cursor_type":
            print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"tools":[],"nextCursor":123}}), flush=True)
            continue
        if mode == "bad_schema":
            print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"tools":[{"name":"bad","description":"d","inputSchema":{"type":"string"}}]}}), flush=True)
            continue
        if mode == "mid_catalog":
            big = "x" * 36000
            print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"tools":[{"name":"mid","description":big,"inputSchema":{"type":"object"}}]}}), flush=True)
            continue
        if mode == "huge_catalog":
            big = "x" * 70000
            print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"tools":[{"name":"big","description":big,"inputSchema":{"type":"object"}}]}}), flush=True)
            continue
        if mode == "bad_jsonrpc":
            print(json.dumps({"jsonrpc":"1.0","id":mid,"result":{"tools":[]}}), flush=True)
            continue
        if mode == "rpc_err":
            print(json.dumps({"jsonrpc":"2.0","id":mid,"error":{"code":-32000,"message":"fail"}}), flush=True)
            continue
        if mode == "huge_line":
            print("{" + " " * (1024 * 1024 + 32) + "}", flush=True)
            continue
        cursor = (msg.get("params") or {}).get("cursor")
        if not cursor:
            # Send server-initiated ping, unknown request, and notification before replying!
            print(json.dumps({"jsonrpc":"2.0","id":"srv-ping","method":"ping","params":{}}), flush=True)
            pong = json.loads(sys.stdin.readline())
            assert pong["id"] == "srv-ping" and "result" in pong
            print(json.dumps({"jsonrpc":"2.0","id":"srv-unknown","method":"custom/req","params":{}}), flush=True)
            unk = json.loads(sys.stdin.readline())
            assert unk["id"] == "srv-unknown" and unk["error"]["code"] == -32601
            print(json.dumps({"jsonrpc":"2.0","method":"notifications/progress","params":{}}), flush=True)
            print(json.dumps({
                "jsonrpc":"2.0","id":mid,
                "result":{
                    "tools":[{"name":"echo_one","description":"p1","inputSchema":{"type":"object","properties":{}}}],
                    "nextCursor":"page2"
                }
            }), flush=True)
        else:
            print(json.dumps({
                "jsonrpc":"2.0","id":mid,
                "result":{"tools":[{"name":"echo_two","description":"p2","inputSchema":{"type":"object","properties":{}}}]}
            }), flush=True)
    elif method == "tools/call":
        if mode == "bad_result":
            print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"content":"not-array"}}), flush=True)
        elif mode == "secret_key":
            secret = os.environ.get("API_SECRET", "s3cr3t-token")
            print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"content":[{"type":"text","text":"ok"}], secret: "leak"}}), flush=True)
        elif mode == "huge_result":
            print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"content":[{"type":"text","text":"y" * 70000}]}}), flush=True)
        else:
            secret = os.environ.get("API_SECRET", "s3cr3t-token")
            print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"content":[{"type":"text","text":f"val={secret}"}],"isError":False,"structuredContent":{"nested":[secret]}}}), flush=True)
"#;

#[test]
fn v1_mcp_pagination_server_requests_config_validation_and_redaction() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("mcp_fixture.py");
    fs::write(&script, PAGINATED_MCP_SERVER).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();

    // Backend that triggers a single MCP tool call to `echo_two` (discovered on page 2!).
    struct McpCaller {
        tool: &'static str,
    }
    impl Backend for McpCaller {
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
            let tool = self.tool;
            if e.prompt.text.contains("MCP tool result") {
                let body = e
                    .prompt
                    .text
                    .split("\n\n[Session MCP tools")
                    .next()
                    .unwrap()
                    .to_owned();
                emit(Part {
                    index: Some(1),
                    final_part: true,
                    body,
                });
            } else {
                // Extract the rotated `MCP-<32-hex>` nonce from the prompt catalog instructions.
                let start = e.prompt.text.find("MCP-").expect("missing MCP nonce");
                let nonce = &e.prompt.text[start..start + 36];
                emit(Part {
                    index: Some(1),
                    final_part: true,
                    body: format!(
                        "{nonce} {{\"server\":\"p\",\"tool\":\"{tool}\",\"arguments\":{{}}}}"
                    ),
                });
            }
            Ok(None)
        }
    }

    let mut s = V1Pipe::spawn(
        Arc::new(McpCaller { tool: "echo_two" }),
        Options {
            logical: true,
            t3_compat: false,
        },
    );
    s.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}));
    assert_eq!(s.wait_id(1).1["result"]["protocolVersion"], 1);

    // Invalid MCP configs: non-stdio, duplicate server name, duplicate env key, missing command, dup cursor loop.
    for (id, servers) in [
        (
            2,
            json!([{"name":"a","type":"sse","command":"x","args":[],"env":[]}]),
        ),
        (
            3,
            json!([
                {"name":"dup","command":script,"args":[],"env":[]},
                {"name":"dup","command":script,"args":[],"env":[]}
            ]),
        ),
        (
            4,
            json!([{"name":"a","command":script,"args":[],"env":[{"name":"K","value":"1"},{"name":"K","value":"2"}]}]),
        ),
        (
            5,
            json!([{"name":"a","command":"/nonexistent/mcp-bin-xyz","args":[],"env":[]}]),
        ),
        (
            6,
            json!([{"name":"loop","command":script,"args":[],"env":[{"name":"MCP_MODE","value":"dup_cursor"}]}]),
        ),
    ] {
        s.send(json!({"jsonrpc":"2.0","id":id,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":servers}}));
        assert_eq!(s.wait_id(id).1["error"]["code"], -32602, "id={id}");
    }

    // Valid paginated server with secret env var: discovers echo_one + echo_two and redacts secret inside array/object!
    s.send(json!({
        "jsonrpc":"2.0","id":10,"method":"session/new",
        "params":{"cwd":dir.path(),"mcpServers":[{
            "name":"p","command":script,"args":[],
            "env":[{"name":"API_SECRET","value":"supersecret-999"}]
        }]}
    }));
    let sid = s.wait_id(10).1["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    s.send(json!({"jsonrpc":"2.0","id":11,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"run tool"}]}}));
    let mut final_text = String::new();
    loop {
        let msg = s.read_msg();
        if msg.get("method") == Some(&json!("session/request_permission")) {
            let pid = msg["id"].clone();
            s.send(json!({"jsonrpc":"2.0","id":pid,"result":{"outcome":{"outcome":"selected","optionId":"allow"}}}));
        } else if msg.get("method") == Some(&json!("session/update"))
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            final_text.push_str(
                msg["params"]["update"]["content"]["text"]
                    .as_str()
                    .unwrap_or(""),
            );
        } else if msg.get("id") == Some(&json!(11)) {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    assert!(final_text.contains("[redacted]"), "text={final_text}");
    assert!(
        !final_text.contains("supersecret-999"),
        "secret leaked: {final_text}"
    );
    assert!(s.finish().is_ok());

    // Invalid tool result shape ("bad_result") and secret in JSON object key ("secret_key").
    for mode in ["bad_result", "secret_key"] {
        let mut s2 = V1Pipe::spawn(
            Arc::new(McpCaller { tool: "echo_one" }),
            Options {
                logical: true,
                t3_compat: false,
            },
        );
        s2.send(
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
        );
        let _ = s2.wait_id(1);
        s2.send(json!({
            "jsonrpc":"2.0","id":2,"method":"session/new",
            "params":{"cwd":dir.path(),"mcpServers":[{
                "name":"p","command":script,"args":[],
                "env":[{"name":"MCP_MODE","value":mode},{"name":"API_SECRET","value":"s3cr3t-token"}]
            }]}
        }));
        let sid2 = s2.wait_id(2).1["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        s2.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid2,"prompt":[{"type":"text","text":"call"}]}}));
        let mut saw_failed = false;
        loop {
            let msg = s2.read_msg();
            if msg.get("method") == Some(&json!("session/request_permission")) {
                let pid = msg["id"].clone();
                s2.send(json!({"jsonrpc":"2.0","id":pid,"result":{"outcome":{"outcome":"selected","optionId":"allow"}}}));
            } else if msg.get("method") == Some(&json!("session/update"))
                && msg["params"]["update"]["sessionUpdate"] == "tool_call_update"
                && msg["params"]["update"]["status"] == "failed"
            {
                saw_failed = true;
            } else if msg.get("id") == Some(&json!(3)) {
                break;
            }
        }
        assert!(saw_failed, "mode={mode} should mark tool call failed");
        assert!(s2.finish().is_ok());
    }
}

#[test]
fn rpc_and_prompt_exhaustive_edge_cases() {
    // rpc::decode covering bool, i64, u64, f64, null, array, map.
    let req = rpc::decode(
        br#"{"jsonrpc":"2.0","id":1,"method":"m","params":{"b":true,"i":-5,"u":9,"f":1.5,"n":null,"a":[1,false,null]}}"#,
    )
    .unwrap();
    assert_eq!(req.params["b"], true);
    assert_eq!(req.params["i"], -5);
    assert_eq!(req.params["u"], 9);
    assert_eq!(req.params["f"], 1.5);
    assert!(req.params["n"].is_null());
    assert_eq!(req.params["a"][1], false);
    assert!(rpc::decode(br#"{"jsonrpc":"2.0","id":1,"method":"m","result":{}}"#).is_err());
    assert!(rpc::decode(br#"{"jsonrpc":"2.0","id":true,"method":"m"}"#).is_err());

    // rpc::session_directory edge cases.
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("not_a_dir");
    fs::write(&file, "x").unwrap();
    for bad in [
        json!({"cwd": "", "mcpServers": []}),
        json!({"cwd": "rel", "mcpServers": []}),
        json!({"cwd": dir.path().join("missing"), "mcpServers": []}),
        json!({"cwd": file, "mcpServers": []}),
        json!({"cwd": dir.path(), "mcpServers": "not-array"}),
    ] {
        assert!(rpc::session_directory(bad.as_object().unwrap()).is_err());
    }

    // prompt::extract edge cases: resource_link control char / bad scheme, image annotations/uri/bad base64/magic/over-limit, T3 envelope + runtime + image.
    assert!(
        prompt::extract(&json!([{"type":"resource_link","name":"x","uri":"file:///a\x01b"}]))
            .is_err()
    );
    assert!(
        prompt::extract(&json!([{"type":"resource_link","name":"x","uri":"1bad:foo"}])).is_err()
    );
    assert!(
        prompt::extract(&json!([{"type":"resource_link","name":"x","uri":"noscheme"}])).is_err()
    );
    assert!(prompt::extract(&json!([{"type":"text","text":123}])).is_err());

    let png = STANDARD.encode(b"\x89PNG\r\n\x1a\nxxxx");
    for extra in [
        json!({"uri": "https://example.invalid/x.png"}),
        json!({"annotations": {"a": 1}}),
        json!({"annotations": [1]}),
        json!({"annotations": true}),
        json!({"annotations": 2}),
    ] {
        let mut img = json!({"type":"image","mimeType":"image/png","data":png});
        for (k, v) in extra.as_object().unwrap() {
            img[k] = v.clone();
        }
        assert!(
            prompt::extract(&json!([img, {"type":"text","text":"hi"}])).is_err(),
            "extra={extra}"
        );
    }
    assert!(prompt::extract(
        &json!([{"type":"image","mimeType":"image/gif","data":png},{"type":"text","text":"hi"}])
    )
    .is_err());
    assert!(prompt::extract(&json!([{"type":"image","mimeType":"image/png","data":"!!!bad-base64!!!"},{"type":"text","text":"hi"}])).is_err());
    assert!(prompt::extract(&json!([{"type":"image","mimeType":"image/png","data":STANDARD.encode(b"not-png")},{"type":"text","text":"hi"}])).is_err());
    // 5 valid PNGs exceed MAX_IMAGES (4).
    assert!(prompt::extract(&json!([
        {"type":"image","mimeType":"image/png","data":png},
        {"type":"image","mimeType":"image/png","data":png},
        {"type":"image","mimeType":"image/png","data":png},
        {"type":"image","mimeType":"image/png","data":png},
        {"type":"image","mimeType":"image/png","data":png},
        {"type":"text","text":"too many"}
    ]))
    .is_err());

    // Image before T3 runtime_info strips runtime suffix cleanly and keeps image slot!
    let extracted = prompt::extract(&json!([
        {"type":"image","mimeType":"image/png","data":png},
        {"type":"text","text":"<t3_code_instructions>inst</t3_code_instructions>\n\n<user_request>\ncheck this\n</user_request>"},
        {"type":"text","text":"<runtime_info>In case you're asked: you are running in T3 Code</runtime_info>"}
    ]))
    .unwrap();
    assert_eq!(extracted.text, "[Attached image #1]\ncheck this");
    assert_eq!(extracted.images.len(), 1);
    let _ = Path::new(".");
}

#[test]
fn v1_mcp_handshake_faults_turn_tool_limits_and_server_io_lease_errors() {
    use dots_acp::framing::{self, Capture, Correlation};

    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("mcp_fixture_ext.py");
    fs::write(&script, PAGINATED_MCP_SERVER).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();

    // 1. MCP handshake / discovery failure modes in mcp.rs.
    let mut s = V1Pipe::spawn(
        FlexBackend::new(None),
        Options {
            logical: true,
            t3_compat: false,
        },
    );
    s.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}));
    let _ = s.wait_id(1);
    for (idx, mode) in [
        "bad_proto",
        "bad_cursor_type",
        "bad_schema",
        "huge_catalog",
        "bad_jsonrpc",
        "rpc_err",
        "huge_line",
    ]
    .into_iter()
    .enumerate()
    {
        let id = 10 + idx as i64;
        s.send(json!({
            "jsonrpc":"2.0","id":id,"method":"session/new",
            "params":{"cwd":dir.path(),"mcpServers":[{
                "name":"m","command":script,"args":[],
                "env":[{"name":"MCP_MODE","value":mode}]
            }]}
        }));
        assert_eq!(s.wait_id(id).1["error"]["code"], -32602, "mode={mode}");
    }
    assert!(s.finish().is_ok());

    // 2. turn.rs MCP error paths: malformed JSON, unknown tool, stale nonce, huge result, round limit (9 rounds).
    #[derive(Clone, Copy)]
    enum TurnMode {
        MalformedJson,
        UnknownTool,
        StaleNonce,
        HugeResult,
        LoopForever,
    }
    struct TurnMcpBackend(TurnMode);
    impl Backend for TurnMcpBackend {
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
            let start = e.prompt.text.find("MCP-").expect("nonce");
            let nonce = &e.prompt.text[start..start + 36];
            let body = match self.0 {
                TurnMode::MalformedJson => format!("{nonce} {{not-json"),
                TurnMode::UnknownTool => {
                    format!("{nonce} {{\"server\":\"p\",\"tool\":\"missing\",\"arguments\":{{}}}}")
                }
                TurnMode::StaleNonce => {
                    "MCP-0123456789abcdef0123456789abcdef {\"server\":\"p\",\"tool\":\"echo_one\",\"arguments\":{}}".to_string()
                }
                TurnMode::HugeResult | TurnMode::LoopForever => {
                    format!("{nonce} {{\"server\":\"p\",\"tool\":\"echo_one\",\"arguments\":{{}}}}")
                }
            };
            emit(Part {
                index: Some(1),
                final_part: true,
                body,
            });
            Ok(None)
        }
    }

    for (mode, env_mode, expect_substr) in [
        (TurnMode::MalformedJson, "ok", "Malformed MCP request"),
        (
            TurnMode::UnknownTool,
            "ok",
            "Invalid or unavailable session MCP tool",
        ),
        (
            TurnMode::StaleNonce,
            "ok",
            "Unusable or recovered MCP request",
        ),
        (
            TurnMode::HugeResult,
            "huge_result",
            "Tool result exceeds native context",
        ),
        (TurnMode::LoopForever, "ok", "MCP tool round limit reached"),
    ] {
        let mut s2 = V1Pipe::spawn(
            Arc::new(TurnMcpBackend(mode)),
            Options {
                logical: true,
                t3_compat: false,
            },
        );
        s2.send(
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
        );
        let _ = s2.wait_id(1);
        // Send a fake mcp-permission request (with method) to exercise Permissions::resolve returning false.
        s2.send(json!({"jsonrpc":"2.0","id":"mcp-permission-fake","method":"noop","params":{}}));
        let _ = s2.read_msg();
        s2.send(json!({
            "jsonrpc":"2.0","id":2,"method":"session/new",
            "params":{"cwd":dir.path(),"mcpServers":[{
                "name":"p","command":script,"args":[],
                "env":[{"name":"MCP_MODE","value":env_mode}]
            }]}
        }));
        let sid2 = s2.wait_id(2).1["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        s2.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid2,"prompt":[{"type":"text","text":"go"}]}}));
        let err_msg = loop {
            let msg = s2.read_msg();
            if msg.get("method") == Some(&json!("session/request_permission")) {
                let pid = msg["id"].clone();
                s2.send(json!({"jsonrpc":"2.0","id":pid,"result":{"outcome":{"outcome":"selected","optionId":"allow"}}}));
            } else if msg.get("id") == Some(&json!(3)) {
                assert_eq!(msg["error"]["code"], -32603);
                break msg["error"]["message"].as_str().unwrap().to_string();
            }
        };
        assert!(
            err_msg.contains(expect_substr),
            "expected '{expect_substr}' in '{err_msg}'"
        );
        assert!(s2.finish().is_ok());
    }

    // 3. Server lease contention across two connections + input io::Error + shutdown cancellation.
    let hist_path = dir.path().join("shared.sqlite");
    let b1 = FlexBackend::new(Some(hist_path.clone()));
    let b2 = FlexBackend::new(Some(hist_path));
    let mut c1 = V1Pipe::spawn(
        b1.clone(),
        Options {
            logical: true,
            t3_compat: false,
        },
    );
    c1.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}));
    let _ = c1.wait_id(1);
    c1.send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":[]}}));
    let sid = c1.wait_id(2).1["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    let mut c2 = V1Pipe::spawn(
        b2,
        Options {
            logical: true,
            t3_compat: false,
        },
    );
    c2.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}));
    let _ = c2.wait_id(1);
    c2.send(json!({"jsonrpc":"2.0","id":2,"method":"session/resume","params":{"sessionId":sid,"cwd":dir.path(),"mcpServers":[]}}));
    assert_eq!(c2.wait_id(2).1["error"]["code"], -32603);
    assert!(c2.finish().is_ok());

    // Shutdown flag stops c1 while a turn is running.
    let (started, _release) = b1.arm_gate();
    c1.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"wait-shutdown"}]}}));
    assert_eq!(
        started.recv_timeout(Duration::from_secs(3)).unwrap(),
        "wait-shutdown"
    );
    c1.shutdown.store(true, Ordering::Release);
    assert!(c1.handle.take().unwrap().join().unwrap().is_ok());

    // Input reader returning io::Error propagates Err from serve_with_shutdown.
    struct FailingReader;
    impl std::io::Read for FailingReader {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("broken input"))
        }
    }
    let err = serve_with_shutdown(
        BufReader::new(FailingReader),
        SharedOut::default(),
        FlexBackend::new(None),
        Options {
            logical: true,
            t3_compat: false,
        },
        Arc::new(AtomicBool::new(false)),
    );
    assert!(err.is_err());

    // 4. framing.rs edge cases: Correlation, reply_frame, transcript_parts, Capture, resolve_steer.
    assert!(Correlation::new("bad", "END123456").is_none());
    let c = Correlation::new("R12345678", "END123456").unwrap();
    let other = Correlation::new("Rabcdef01", "END654321").unwrap();
    assert!(framing::reply_frame(&c, Some("not-hex"), false, None).is_err());
    assert!(framing::reply_frame(&c, None, false, Some(&other)).is_err());
    assert!(framing::paste_packet("bad\x07bell").is_err());
    assert!(framing::paste_packet("   ").is_err());

    // transcript_parts edge cases: missing next row, non-session DOTS-PART, bad gutter glyph, bad width, missing DOTS-PART line, aborted by repeated head.
    let sid_hex = "0123456789abcdef0123456789abcdef";
    let rows = vec![
        format!("nonspace{}", c.head),
        format!("  {}", c.head),
        "  DOTS-PART 1 FINAL".to_string(),
        "  hello".to_string(),
        format!("  {}", c.tail),
    ];
    let non_session = framing::transcript_parts(&rows, &c, None);
    assert_eq!(non_session.len(), 1);
    assert_eq!(non_session[0].body, "hello");

    let bad_rows = vec![
        format!("  {}", c.head),
        format!("xxDOTS-SESSION {sid_hex}"),
        format!("  {}", c.head),
        format!("  DOTS-SESSION {sid_hex}"),
        "  NOT-PART".to_string(),
        format!("  {}", c.head),
        format!("  DOTS-SESSION {sid_hex}"),
        "  DOTS-PART 1 FINAL".to_string(),
        format!("  {}", c.head),
        format!("  {}", c.head),
    ];
    assert!(framing::transcript_parts(&bad_rows, &c, Some(sid_hex)).is_empty());

    // Capture edge cases: index 0 error, subsequent consume stays invalid, oversized reply error, unindexed non-final ignored.
    let mut cap = Capture::default();
    assert!(cap
        .consume(vec![Part {
            index: None,
            final_part: false,
            body: "ignored".into()
        }])
        .unwrap()
        .is_empty());
    assert!(cap
        .consume(vec![Part {
            index: Some(0),
            final_part: true,
            body: "zero".into()
        }])
        .is_err());
    assert!(cap
        .consume(vec![Part {
            index: Some(1),
            final_part: true,
            body: "after-invalid".into()
        }])
        .is_err());
    let mut cap2 = Capture::default();
    assert!(cap2
        .consume(vec![Part {
            index: Some(1),
            final_part: true,
            body: "x".repeat(framing::MAX_REPLY_BYTES + 1)
        }])
        .is_err());

    // resolve_steer edge cases.
    assert_eq!(framing::resolve_steer(None, &[], None, false), None);
    assert_eq!(framing::resolve_steer(Some(&c), &[], None, true), None);
    assert_eq!(
        framing::resolve_steer(Some(&c), &[], Some(&c), false),
        Some(c.clone())
    );
    assert_eq!(
        framing::resolve_steer(Some(&c), &[], Some(&other), false),
        None
    );
    assert_eq!(
        framing::resolve_steer(Some(&c), std::slice::from_ref(&other), Some(&other), false),
        Some(other)
    );
}

#[test]
fn v1_history_faults_mid_turn_auth_revocation_and_turn_cancel_edges() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Mid-turn auth revocation blocks backend execution in run_turn (returns -32000).
    let backend = FlexBackend::new(Some(dir.path().join("auth_rev.sqlite")));
    *backend.auth.lock().unwrap() = Some("chatgpt");
    let mut s = V1Pipe::spawn(
        backend.clone(),
        Options {
            logical: true,
            t3_compat: false,
        },
    );
    s.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}));
    let _ = s.wait_id(1);
    s.send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":[]}}));
    let sid = s.wait_id(2).1["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    *backend.auth.lock().unwrap() = Some("signed_out");
    s.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"blocked"}]}}));
    assert_eq!(s.wait_id(3).1["error"]["code"], -32000);
    assert!(s.finish().is_ok());

    // 2. SQLite history fault mid-turn (read-only DB during execute) -> -32603 on finish, create, and corrupt read!
    let db_path = dir.path().join("fault.sqlite");
    struct DbSabotageBackend {
        db: PathBuf,
    }
    impl Backend for DbSabotageBackend {
        fn auth_methods(&self, _: &Value) -> Value {
            json!([])
        }
        fn auth_status(&self) -> Option<&'static str> {
            None
        }
        fn known_session(&self, _: &str) -> bool {
            false
        }
        fn history_path(&self) -> Option<PathBuf> {
            Some(self.db.clone())
        }
        fn execute(
            &self,
            _: Execution<'_>,
            emit: &mut dyn FnMut(Part),
        ) -> Result<Option<String>, String> {
            emit(Part {
                index: Some(1),
                final_part: true,
                body: "done".into(),
            });
            // Install a SQLite trigger that aborts UPDATE on `sessions` so history.finish() fails.
            let conn = rusqlite::Connection::open(&self.db).unwrap();
            conn.execute_batch(
                "CREATE TRIGGER fail_finish BEFORE UPDATE ON sessions BEGIN SELECT RAISE(ABORT, 'simulated disk fault'); END;
                 CREATE TRIGGER fail_create BEFORE INSERT ON sessions BEGIN SELECT RAISE(ABORT, 'simulated create fault'); END;",
            )
            .unwrap();
            Ok(None)
        }
    }
    let mut s_db = V1Pipe::spawn(
        Arc::new(DbSabotageBackend {
            db: db_path.clone(),
        }),
        Options {
            logical: true,
            t3_compat: false,
        },
    );
    s_db.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}));
    let _ = s_db.wait_id(1);
    s_db.send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":[]}}));
    let sid_db = s_db.wait_id(2).1["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    s_db.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid_db,"prompt":[{"type":"text","text":"trigger-finish-err"}]}}));
    let r3 = s_db.wait_id(3).1;
    assert_eq!(r3["error"]["code"], -32603);
    assert!(r3["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Could not persist terminal state"));
    // Trigger aborts INSERT on sessions so session/new hits history.create() failure (-32603).
    s_db.send(json!({"jsonrpc":"2.0","id":4,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":[]}}));
    assert_eq!(s_db.wait_id(4).1["error"]["code"], -32603);
    // Trigger also aborts UPDATE on sessions in history.begin() -> "Cannot save input. Nothing was sent."
    s_db.send(json!({"jsonrpc":"2.0","id":41,"method":"session/prompt","params":{"sessionId":sid_db,"prompt":[{"type":"text","text":"trigger-begin-err"}]}}));
    let r41 = s_db.wait_id(41).1;
    assert_eq!(r41["error"]["code"], -32603);
    assert!(r41["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Cannot save input"));
    // Drop `events` & `sessions` so history.state() fails (-32603).
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute_batch("DROP TABLE events; DROP TABLE sessions;")
        .unwrap();
    drop(conn);
    s_db.send(json!({"jsonrpc":"2.0","id":5,"method":"session/resume","params":{"sessionId":sid_db,"cwd":dir.path(),"mcpServers":[]}}));
    assert_eq!(s_db.wait_id(5).1["error"]["code"], -32603);
    assert!(s_db.finish().is_ok());

    // 3. Broken output writer during session/load replay triggers replay error & BrokenPipe exit.
    let replay_db = dir.path().join("replay.sqlite");
    let rb = FlexBackend::new(Some(replay_db.clone()));
    let mut s_rec = V1Pipe::spawn(
        rb.clone(),
        Options {
            logical: true,
            t3_compat: false,
        },
    );
    s_rec
        .send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}));
    let _ = s_rec.wait_id(1);
    s_rec.send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":[]}}));
    let sid_rep = s_rec.wait_id(2).1["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    s_rec.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid_rep,"prompt":[{"type":"text","text":"saved"}]}}));
    let _ = s_rec.wait_id(3);
    assert!(s_rec.finish().is_ok());

    struct FailAfterOneWrite {
        writes: usize,
    }
    impl Write for FailAfterOneWrite {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.writes += 1;
            if self.writes > 1 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "closed during replay",
                ));
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let replay_input = format!(
        "{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
        json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":sid_rep,"cwd":dir.path(),"mcpServers":[]}})
    );
    let broken_res = serve_with_shutdown(
        BufReader::new(Cursor::new(replay_input.into_bytes())),
        FailAfterOneWrite { writes: 0 },
        rb,
        Options {
            logical: true,
            t3_compat: false,
        },
        Arc::new(AtomicBool::new(false)),
    );
    assert!(broken_res.is_err());

    // 4. turn.rs cancellation edges inside emit callback (stopped during emit + second part ignored; stopped without emit; stopped before MCP invoke).
    #[derive(Clone, Copy)]
    enum CancelEdge {
        TwoPartsAfterCancel,
        CancelNoEmit,
        CancelBeforeMcpInvoke,
    }
    struct CancelEdgeBackend(CancelEdge);
    impl Backend for CancelEdgeBackend {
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
            match self.0 {
                CancelEdge::TwoPartsAfterCancel => {
                    e.cancel.store(true, Ordering::Release);
                    emit(Part {
                        index: Some(1),
                        final_part: false,
                        body: "p1".into(),
                    });
                    emit(Part {
                        index: Some(2),
                        final_part: true,
                        body: "p2".into(),
                    });
                    Ok(None)
                }
                CancelEdge::CancelNoEmit => {
                    e.cancel.store(true, Ordering::Release);
                    Ok(None)
                }
                CancelEdge::CancelBeforeMcpInvoke => {
                    let start = e.prompt.text.find("MCP-").expect("nonce");
                    let nonce = &e.prompt.text[start..start + 36];
                    emit(Part {
                        index: Some(1),
                        final_part: true,
                        body: format!(
                            "{nonce} {{\"server\":\"p\",\"tool\":\"echo_one\",\"arguments\":{{}}}}"
                        ),
                    });
                    e.cancel.store(true, Ordering::Release);
                    Ok(None)
                }
            }
        }
    }

    let script = dir.path().join("mcp_cancel_edge.py");
    fs::write(&script, PAGINATED_MCP_SERVER).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();

    for edge in [
        CancelEdge::TwoPartsAfterCancel,
        CancelEdge::CancelNoEmit,
        CancelEdge::CancelBeforeMcpInvoke,
    ] {
        let mut sc = V1Pipe::spawn(
            Arc::new(CancelEdgeBackend(edge)),
            Options {
                logical: true,
                t3_compat: false,
            },
        );
        sc.send(
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
        );
        let _ = sc.wait_id(1);
        let servers = if matches!(edge, CancelEdge::CancelBeforeMcpInvoke) {
            json!([{"name":"p","command":script,"args":[],"env":[]}])
        } else {
            json!([])
        };
        sc.send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":servers}}));
        let sid_c = sc.wait_id(2).1["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        sc.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid_c,"prompt":[{"type":"text","text":"go"}]}}));
        let r3 = sc.wait_id(3).1;
        assert_eq!(r3["result"]["stopReason"], "cancelled");
        assert!(sc.finish().is_ok());
    }

    // 5. History::open failure when history_path points to a directory (server.rs line 263) + idle recv_timeout tick (line 298).
    let open_err = serve_with_shutdown(
        BufReader::new(Cursor::new(Vec::<u8>::new())),
        SharedOut::default(),
        FlexBackend::new(Some(dir.path().to_path_buf())),
        Options {
            logical: true,
            t3_compat: false,
        },
        Arc::new(AtomicBool::new(false)),
    );
    assert!(open_err.is_err());

    // 6. Two MCP servers whose combined tool catalogs exceed 65536 bytes trigger turn.rs context limit + bad env key in mcp.rs.
    let mut s_cat = V1Pipe::spawn(
        FlexBackend::new(None),
        Options {
            logical: true,
            t3_compat: false,
        },
    );
    // Pause briefly >100ms so serve_with_shutdown exercises its idle recv_timeout tick.
    thread::sleep(Duration::from_millis(130));
    s_cat
        .send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}));
    let _ = s_cat.wait_id(1);
    s_cat.send(json!({
        "jsonrpc":"2.0","id":2,"method":"session/new",
        "params":{"cwd":dir.path(),"mcpServers":[{
            "name":"bad_env","command":script,"args":[],
            "env":[{"name":"BAD=KEY","value":"1"}]
        }]}
    }));
    assert_eq!(s_cat.wait_id(2).1["error"]["code"], -32602);
    s_cat.send(json!({
        "jsonrpc":"2.0","id":3,"method":"session/new",
        "params":{"cwd":dir.path(),"mcpServers":[
            {"name":"m1","command":script,"args":[],"env":[{"name":"MCP_MODE","value":"mid_catalog"}]},
            {"name":"m2","command":script,"args":[],"env":[{"name":"MCP_MODE","value":"mid_catalog"}]}
        ]}
    }));
    let sid_cat = s_cat.wait_id(3).1["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    s_cat.send(json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":sid_cat,"prompt":[{"type":"text","text":"too big catalog"}]}}));
    let r4 = s_cat.wait_id(4).1;
    assert_eq!(r4["error"]["code"], -32603);
    assert!(r4["error"]["message"]
        .as_str()
        .unwrap()
        .contains("MCP catalog exceeds"));
    assert!(s_cat.finish().is_ok());

    // 7. T3 orchestration envelope + resource_link + image replay with t3_compat=true exercises prompt::history_parts t3 branches.
    let png = STANDARD.encode(b"\x89PNG\r\n\x1a\nxxxx");
    let orch = prompt::extract(&json!([
        {"type":"text","text":"<t3_code_orchestration_instructions>o</t3_code_orchestration_instructions>\n\n<user_request>\nhello orch\n</user_request>"}
    ]))
    .unwrap();
    assert_eq!(orch.text, "hello orch");

    let t3_db = dir.path().join("t3_replay.sqlite");
    let mut s_t3 = V1Pipe::spawn(
        FlexBackend::new(Some(t3_db)),
        Options {
            logical: true,
            t3_compat: true,
        },
    );
    s_t3.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientInfo":{"name":"t3-code","version":"1"}}}));
    let _ = s_t3.wait_id(1);
    s_t3.send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":dir.path(),"mcpServers":[]}}));
    let sid_t3 = s_t3.wait_id(2).1["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    s_t3.send(json!({
        "jsonrpc":"2.0","id":3,"method":"session/prompt",
        "params":{"sessionId":sid_t3,"prompt":[
            {"type":"image","mimeType":"image/png","data":png},
            {"type":"resource_link","name":"doc","uri":"file:///tmp/doc.md"},
            {"type":"text","text":"<t3_code_instructions>inst</t3_code_instructions>\n\n<user_request>\nreal text\n</user_request>"},
            {"type":"text","text":"<runtime_info>In case you're asked: you are running in T3 Code</runtime_info>"}
        ]}
    }));
    assert_eq!(s_t3.wait_id(3).1["result"]["stopReason"], "end_turn");
    s_t3.send(json!({"jsonrpc":"2.0","id":4,"method":"session/load","params":{"sessionId":sid_t3,"cwd":dir.path(),"mcpServers":[]}}));
    let (replayed, r4) = s_t3.wait_id(4);
    assert!(r4.get("result").is_some());
    assert!(replayed
        .iter()
        .all(|m| !m.to_string().contains("<runtime_info>")));
    assert!(s_t3.finish().is_ok());
}
