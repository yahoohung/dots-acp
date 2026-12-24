use dots_acp::{
    engine::{Backend, Execution},
    framing::Part,
    server::{serve, Options},
};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::Path,
    sync::{atomic::Ordering, Arc},
    thread,
    time::Duration,
};

struct Fixture;
impl Backend for Fixture {
    fn has_remote_work(&self) -> bool {
        true
    }
    fn auth_methods(&self, _: &Value) -> Value {
        json!([])
    }
    fn auth_status(&self) -> Option<&'static str> {
        None
    }
    fn known_session(&self, id: &str) -> bool {
        id == "a".repeat(32)
    }
    fn execute(
        &self,
        execution: Execution<'_>,
        emit: &mut dyn FnMut(Part),
    ) -> Result<Option<String>, String> {
        let Execution {
            cwd,
            prompt,
            cancel,
            dispatch: dispatched,
            ..
        } = execution;
        if prompt.text == "review pre-submit" {
            emit(Part {
                index: Some(1),
                final_part: false,
                body: "preflight".into(),
            });
            for _ in 0..50 {
                if cancel.load(Ordering::Acquire) {
                    return Err("cancelled in preflight".into());
                }
                thread::sleep(Duration::from_millis(10));
            }
            std::fs::write(cwd.join("simulated-submit"), "sent").unwrap();
        }
        if prompt.text == "hold before dispatch" {
            while !cancel.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(10));
            }
            return Err("cancelled".into());
        }
        dispatched.store(true, Ordering::Release);
        if prompt.text == "hold after dispatch" {
            emit(Part {
                index: Some(1),
                final_part: false,
                body: "started".into(),
            });
            while !cancel.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(10));
            }
            return Err("cancelled".into());
        }
        emit(Part {
            index: Some(1),
            final_part: true,
            body: format!("{}|{}", cwd.display(), prompt.text),
        });
        Ok(None)
    }
}
struct Client {
    out: UnixStream,
    reader: BufReader<UnixStream>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Client {
    fn new(logical: bool, t3_compat: bool) -> Self {
        Self::with_backend(logical, t3_compat, Arc::new(Fixture))
    }
    fn with_backend(logical: bool, t3_compat: bool, backend: Arc<dyn Backend>) -> Self {
        let (a, b) = UnixStream::pair().unwrap();
        a.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let reader = BufReader::new(a.try_clone().unwrap());
        let worker = thread::spawn(move || {
            serve(
                BufReader::new(b.try_clone().unwrap()),
                b,
                backend,
                Options { logical, t3_compat },
            )
            .unwrap()
        });
        Self {
            out: a,
            reader,
            worker: Some(worker),
        }
    }
    fn raw(&mut self, s: &str) {
        writeln!(self.out, "{s}").unwrap();
    }
    fn request(&mut self, id: u32, method: &str, params: Value) {
        self.raw(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string())
    }
    fn read(&mut self) -> Value {
        let mut s = String::new();
        self.reader.read_line(&mut s).unwrap();
        serde_json::from_str(&s).unwrap()
    }
    fn init(&mut self, t3: bool) {
        self.request(
            1,
            "initialize",
            json!({"protocolVersion":2,"clientInfo":{"name":if t3{"t3-code"}else{"generic"}}}),
        );
        let r = self.read();
        assert_eq!(r["result"]["protocolVersion"], 1);
        assert_eq!(r["result"]["agentInfo"]["name"], "dots-acp");
        assert_eq!(r["result"]["agentInfo"]["title"], "Dots");
        assert_eq!(r["result"]["agentCapabilities"]["loadSession"], t3);
    }
    fn session(&mut self, cwd: &Path) -> String {
        self.request(2, "session/new", json!({"cwd":cwd,"mcpServers":[]}));
        self.read()["result"]["sessionId"].as_str().unwrap().into()
    }
    fn prompt(&mut self, id: u32, sid: &str, text: &str) {
        self.request(
            id,
            "session/prompt",
            json!({"sessionId":sid,"prompt":[{"type":"text","text":text}]}),
        )
    }
    fn cancel(&mut self, sid: &str) {
        self.raw(
            &json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}})
                .to_string(),
        )
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.out.shutdown(std::net::Shutdown::Write);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

#[test]
fn handshake_errors_prompt_and_local_cancel() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    let mut c = Client::new(false, false);
    c.request(1, "session/new", json!({"cwd":cwd,"mcpServers":[]}));
    assert_eq!(c.read()["error"]["code"], -32600);
    c.raw("{");
    assert_eq!(c.read()["error"]["code"], -32700);
    c.raw(r#"{"jsonrpc":"2.0","id":1,"id":2,"method":"initialize"}"#);
    assert_eq!(c.read()["error"]["code"], -32700);
    c.request(1, "initialize", json!({"protocolVersion":true}));
    assert_eq!(c.read()["error"]["code"], -32602);
    c.init(false);
    c.request(2, "session/new", json!({"cwd":"relative","mcpServers":[]}));
    assert_eq!(c.read()["error"]["code"], -32602);
    let s = c.session(&cwd);
    c.request(2, "session/new", json!({"cwd":cwd,"mcpServers":[]}));
    assert_eq!(c.read()["error"]["code"], -32603);
    c.prompt(3, "missing", "hello");
    assert_eq!(c.read()["error"]["code"], -32002);
    c.prompt(3, &s, "廣東話");
    assert_eq!(
        c.read()["params"]["update"]["content"]["text"],
        format!("{}|廣東話", cwd.display())
    );
    assert_eq!(c.read()["result"]["stopReason"], "end_turn");
    c.prompt(4, &s, "hold before dispatch");
    c.cancel(&s);
    assert_eq!(c.read()["result"]["stopReason"], "cancelled");
    c.prompt(5, &s, "hold after dispatch");
    assert_eq!(c.read()["params"]["update"]["content"]["text"], "started");
    c.cancel(&s);
    let r = c.read();
    assert_eq!(r["result"]["stopReason"], "cancelled");
    assert_eq!(
        r["result"]["_meta"]["dotsCli"]["remoteCancellation"],
        "unconfirmed"
    );
    assert_eq!(r["result"]["_meta"]["dotsCli"]["retrySafe"], false);
    c.request(6, "session/cancel", json!({"sessionId":s}));
    assert_eq!(c.read()["error"]["code"], -32600);
}
#[test]
fn t3_rebind_and_unattached_mcp() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    let mut c = Client::new(true, true);
    c.init(true);
    let a = c.session(&cwd);
    let b = c.session(&cwd);
    assert_ne!(a, b);
    c.request(
        3,
        "session/load",
        json!({"cwd":cwd,"mcpServers":[],"sessionId":"a".repeat(32)}),
    );
    assert!(c.read().get("result").is_some());
    c.request(
        4,
        "session/load",
        json!({"cwd":cwd,"mcpServers":[],"sessionId":"b".repeat(32)}),
    );
    assert_eq!(c.read()["error"]["code"], -32002);
    c.request(5,"session/new",json!({"cwd":cwd,"mcpServers":[{"name":"t3-code","command":"/test","args":["acp-mcp-bridge"],"env":[{"name":"T3_ACP_MCP_ENDPOINT","value":"fixture"},{"name":"T3_ACP_MCP_AUTHORIZATION","value":"fixture-secret"}]}]}));
    let r = c.read();
    assert_eq!(
        r["result"]["_meta"]["dotsCli"]["unattachedMcpServers"],
        json!(["t3-code"])
    );
    assert!(!r.to_string().contains("fixture-secret"));
    c.request(
        6,
        "session/new",
        json!({"cwd":cwd,"mcpServers":[{"name":"other","args":[]}]}),
    );
    assert_eq!(c.read()["error"]["code"], -32602);
}

struct FailingWriter {
    remaining: usize,
}
impl Write for FailingWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "fixture output closed",
            ));
        }
        self.remaining -= 1;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
struct OutputFailureBackend {
    executed: Arc<std::sync::atomic::AtomicBool>,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}
impl Backend for OutputFailureBackend {
    fn auth_methods(&self, _: &Value) -> Value {
        json!([])
    }
    fn auth_status(&self) -> Option<&'static str> {
        None
    }
    fn known_session(&self, _: &str) -> bool {
        true
    }
    fn execute(
        &self,
        e: Execution<'_>,
        emit: &mut dyn FnMut(Part),
    ) -> Result<Option<String>, String> {
        self.executed.store(true, Ordering::Release);
        e.dispatch.store(true, Ordering::Release);
        emit(Part {
            index: Some(1),
            final_part: false,
            body: "fixture progress".into(),
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !e.cancel.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        self.cancelled
            .store(e.cancel.load(Ordering::Acquire), Ordering::Release);
        Err("stopped".into())
    }
}
fn output_failure_requests() -> Vec<Value> {
    vec![
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientInfo":{"name":"t3-code"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"a".repeat(32),"cwd":"/tmp","mcpServers":[]}}),
        json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"a".repeat(32),"prompt":[{"type":"text","text":"fixture"}]}}),
    ]
}
#[test]
fn broken_output_before_dispatch_never_runs_backend() {
    use std::sync::atomic::AtomicBool;
    let executed = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(AtomicBool::new(false));
    let input = output_failure_requests()
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let result = serve(
        std::io::Cursor::new(input),
        FailingWriter { remaining: 0 },
        Arc::new(OutputFailureBackend {
            executed: executed.clone(),
            cancelled,
        }),
        Options {
            logical: true,
            t3_compat: true,
        },
    );
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
    assert!(!executed.load(Ordering::Acquire));
}
#[test]
fn output_disconnect_cancels_active_transport_with_input_open() {
    use std::sync::atomic::AtomicBool;
    let executed = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(AtomicBool::new(false));
    let (mut writer, reader) = UnixStream::pair().unwrap();
    let backend = Arc::new(OutputFailureBackend {
        executed: executed.clone(),
        cancelled: cancelled.clone(),
    });
    let start = std::time::Instant::now();
    let worker = thread::spawn(move || {
        serve(
            BufReader::new(reader),
            FailingWriter { remaining: 2 },
            backend,
            Options {
                logical: true,
                t3_compat: true,
            },
        )
    });
    for r in output_failure_requests() {
        writeln!(writer, "{r}").unwrap();
    }
    // Keep the input open: only stdout failure can terminate this connection.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !worker.is_finished() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let done = worker.is_finished();
    drop(writer);
    let result = worker.join().unwrap();
    assert!(done, "connection hung after output broke");
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
    assert!(executed.load(Ordering::Acquire));
    assert!(cancelled.load(Ordering::Acquire));
    assert!(start.elapsed() < Duration::from_secs(3));
}

struct CompletionBarrier {
    at_final: Arc<std::sync::atomic::AtomicBool>,
    release: Arc<std::sync::atomic::AtomicBool>,
}
impl Write for CompletionBarrier {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
            if value["id"] == 3 && value["result"]["stopReason"] == "end_turn" {
                self.at_final.store(true, Ordering::Release);
                let deadline = std::time::Instant::now() + Duration::from_secs(3);
                while !self.release.load(Ordering::Acquire) && std::time::Instant::now() < deadline
                {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
struct CountingBackend(Arc<std::sync::atomic::AtomicUsize>);
impl Backend for CountingBackend {
    fn auth_methods(&self, _: &Value) -> Value {
        json!([])
    }
    fn auth_status(&self) -> Option<&'static str> {
        None
    }
    fn known_session(&self, _: &str) -> bool {
        true
    }
    fn execute(
        &self,
        _: Execution<'_>,
        emit: &mut dyn FnMut(Part),
    ) -> Result<Option<String>, String> {
        self.0.fetch_add(1, Ordering::AcqRel);
        emit(Part {
            index: Some(1),
            final_part: true,
            body: "fixture".into(),
        });
        Ok(None)
    }
}
#[test]
fn next_turn_waits_until_previous_end_turn_written() {
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    let at = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let (mut writer, reader) = UnixStream::pair().unwrap();
    let barrier = CompletionBarrier {
        at_final: at.clone(),
        release: release.clone(),
    };
    let backend = Arc::new(CountingBackend(calls.clone()));
    let worker = thread::spawn(move || {
        serve(
            BufReader::new(reader),
            barrier,
            backend,
            Options {
                logical: true,
                t3_compat: true,
            },
        )
        .unwrap()
    });
    for req in output_failure_requests() {
        writeln!(writer, "{req}").unwrap();
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !at.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(at.load(Ordering::Acquire));
    writeln!(writer,"{}",json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"a".repeat(32),"prompt":[{"type":"text","text":"second"}]}})).unwrap();
    thread::sleep(Duration::from_millis(200));
    let before = calls.load(Ordering::Acquire);
    release.store(true, Ordering::Release);
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while calls.load(Ordering::Acquire) < 2 && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    drop(writer);
    worker.join().unwrap();
    assert_eq!(before, 1);
    assert_eq!(calls.load(Ordering::Acquire), 2);
}

#[test]
fn cancel_racing_after_completed_turn_still_returns_end_turn() {
    use std::sync::atomic::AtomicBool;
    struct DispatchingBackend;
    impl Backend for DispatchingBackend {
        fn auth_methods(&self, _: &Value) -> Value {
            json!([])
        }
        fn auth_status(&self) -> Option<&'static str> {
            None
        }
        fn known_session(&self, _: &str) -> bool {
            true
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
                body: "done".into(),
            });
            Ok(None)
        }
    }
    struct CaptureWriter {
        at_final: Arc<AtomicBool>,
        release: Arc<AtomicBool>,
        lines: Arc<std::sync::Mutex<Vec<Value>>>,
    }
    impl Write for CaptureWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
                if value["id"] == 3 && value["result"]["stopReason"] == "end_turn" {
                    self.at_final.store(true, Ordering::Release);
                    let deadline = std::time::Instant::now() + Duration::from_secs(3);
                    while !self.release.load(Ordering::Acquire)
                        && std::time::Instant::now() < deadline
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                self.lines.lock().unwrap().push(value);
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let at = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (mut writer, reader) = UnixStream::pair().unwrap();
    let capture = CaptureWriter {
        at_final: at.clone(),
        release: release.clone(),
        lines: lines.clone(),
    };
    let worker = thread::spawn(move || {
        serve(
            BufReader::new(reader),
            capture,
            Arc::new(DispatchingBackend),
            Options {
                logical: true,
                t3_compat: true,
            },
        )
        .unwrap()
    });
    for req in output_failure_requests() {
        writeln!(writer, "{req}").unwrap();
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !at.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(at.load(Ordering::Acquire));
    // Cancel arrives while the already-completed turn is writing end_turn.
    writeln!(
        writer,
        "{}",
        json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"a".repeat(32)}})
    )
    .unwrap();
    thread::sleep(Duration::from_millis(50));
    release.store(true, Ordering::Release);
    drop(writer);
    worker.join().unwrap();
    let recorded = lines.lock().unwrap();
    let terminal = recorded.iter().find(|v| v["id"] == 3).unwrap();
    assert_eq!(terminal["result"]["stopReason"], "end_turn");
    assert!(terminal.get("error").is_none());
}

#[test]
fn t3_compat_without_logical_does_not_advertise_load_session() {
    let mut c = Client::new(false, true);
    c.request(
        1,
        "initialize",
        json!({"protocolVersion":1,"clientInfo":{"name":"t3-code"}}),
    );
    let r = c.read();
    assert_eq!(r["result"]["agentCapabilities"]["loadSession"], false);
}

struct Persistent(std::path::PathBuf);
impl Backend for Persistent {
    fn auth_methods(&self, _: &Value) -> Value {
        json!([])
    }
    fn auth_status(&self) -> Option<&'static str> {
        None
    }
    fn history_path(&self) -> Option<std::path::PathBuf> {
        Some(self.0.clone())
    }
    fn known_session(&self, _: &str) -> bool {
        false
    }
    fn execute(
        &self,
        e: Execution<'_>,
        emit: &mut dyn FnMut(Part),
    ) -> Result<Option<String>, String> {
        Fixture.execute(e, emit)
    }
}
#[test]
fn ordered_queue_restart_lease_load_and_resume() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("history.sqlite");
    let cwd = tmp.path().canonicalize().unwrap();
    let connect = || {
        let mut c = Client::with_backend(true, false, Arc::new(Persistent(path.clone())));
        c.request(1, "initialize", json!({"protocolVersion":1}));
        let caps = c.read()["result"]["agentCapabilities"].clone();
        assert_eq!(caps["loadSession"], true);
        assert!(caps["sessionCapabilities"]["resume"].is_object());
        c
    };
    let mut a = connect();
    let first = a.session(&cwd);
    let other = a.session(&cwd);
    let params = json!({"sessionId":first,"cwd":cwd,"mcpServers":[]});
    assert_ne!(first, other);
    let mut b = connect();
    b.request(2, "session/load", params.clone());
    assert_eq!(b.read()["error"]["code"], -32603);
    a.prompt(3, &first, "hold after dispatch");
    assert_eq!(a.read()["params"]["sessionId"], first);
    a.prompt(4, &first, "same");
    a.prompt(5, &first, "same");
    a.prompt(6, &other, "independent");
    assert_eq!(a.read()["params"]["sessionId"], other);
    assert_eq!(a.read()["id"], 6);
    a.cancel(&first);
    assert_eq!(a.read()["result"]["stopReason"], "cancelled");
    for id in [4, 5] {
        let chunk = a.read();
        assert_eq!(chunk["params"]["sessionId"], first);
        assert!(chunk["params"]["update"]["content"]["text"]
            .as_str()
            .unwrap()
            .ends_with("|same"));
        assert_eq!(a.read()["id"], id);
    }
    drop(a);
    b.request(7, "session/resume", params.clone());
    let r = b.read();
    assert_eq!(r["id"], 7);
    assert_eq!(r["result"]["_meta"]["dotsCli"]["state"], "idle");
    b.request(8, "session/load", params.clone());
    for expected in [
        "hold after dispatch",
        "started",
        "same",
        "|same",
        "same",
        "|same",
    ] {
        let chunk = b.read();
        assert_eq!(chunk["params"]["sessionId"], first);
        assert!(chunk["params"]["update"]["content"]["text"]
            .as_str()
            .unwrap()
            .ends_with(expected));
    }
    assert_eq!(b.read()["id"], 8);
    b.request(9, "session/close", json!({"sessionId":first}));
    assert_eq!(b.read()["result"], json!({}));
    b.prompt(10, &first, "closed");
    assert_eq!(b.read()["error"]["code"], -32002);
    let mut wrong = params;
    wrong["cwd"] = json!("/");
    b.request(11, "session/load", wrong);
    assert_eq!(b.read()["error"]["code"], -32002);
}

struct ToolFixture;
impl Backend for ToolFixture {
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
        let p = e.prompt.text;
        let body = if p.starts_with("Continue the same request") {
            if !p.contains("VALUE42") {
                return Err("missing tool result".into());
            }
            "received result".to_string()
        } else if let Some((_, rest)) = p.split_once("put ONLY ") {
            let marker = rest.split_whitespace().next().unwrap();
            format!(
                "{marker} {}",
                json!({"server":"sample","tool":"lookup","arguments":{"n":42}})
            )
        } else {
            "no tools".into()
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
fn mcp_discovery_call_permission_denial_cancel_and_close() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    let script = r#"
import json,sys,os,time
assert os.environ['TEST_VALUE']=='fixture-secret'
open('pid','w').write(str(os.getpid()))
ready=False
for raw in sys.stdin:
    msg=json.loads(raw)
    method=msg['method']
    if method=='initialize':
        result={'protocolVersion':msg['params']['protocolVersion'],'capabilities':{'tools':{}},'serverInfo':{'name':'sample','version':'1'}}
    elif method=='notifications/initialized':
        ready=True
        continue
    elif method=='tools/list':
        assert ready
        result={'tools':[{'name':'lookup','inputSchema':{'type':'object'}}]}
    elif method=='tools/call':
        assert msg['params']=={'name':'lookup','arguments':{'n':42}}
        open('calls','a').write('1')
        if os.path.exists('hang'):time.sleep(30)
        result={'content':[{'type':'text','text':'VALUE42 '+os.environ['TEST_VALUE']}]}
    else:raise RuntimeError()
    print(json.dumps({'jsonrpc':'2.0','id':msg['id'],'result':result}),flush=True)
"#;
    let mut c = Client::with_backend(true, false, Arc::new(ToolFixture));
    c.request(1, "initialize", json!({"protocolVersion":1}));
    c.read();
    let cfg = json!({"cwd":cwd,"mcpServers":[{"name":"sample","command":"/usr/bin/python3","args":["-c",script],"env":[{"name":"TEST_VALUE","value":"fixture-secret"}]}]});
    c.request(2, "session/new", cfg.clone());
    let s = c.read()["result"]["sessionId"].as_str().unwrap().to_owned();
    let other = c.session(&cwd);
    c.prompt(3, &other, "hello");
    assert_eq!(c.read()["params"]["update"]["content"]["text"], "no tools");
    c.read();
    for (id, choice) in [(4, "deny"), (5, "allow"), (6, "cancel"), (7, "allow")] {
        if id == 7 {
            std::fs::write(cwd.join("hang"), "").unwrap();
        }
        c.prompt(id, &s, "use a tool");
        let call = c.read();
        assert_eq!(call["params"]["update"]["sessionUpdate"], "tool_call");
        let perm = c.read();
        assert_eq!(perm["method"], "session/request_permission");
        assert!(!perm.to_string().contains("fixture-secret"));
        if choice == "cancel" {
            c.cancel(&s)
        } else {
            c.raw(&json!({"jsonrpc":"2.0","id":perm["id"],"result":{"outcome":{"outcome":"selected","optionId":choice}}}).to_string())
        }
        if choice == "allow" {
            assert_eq!(c.read()["params"]["update"]["status"], "in_progress");
            if id == 7 {
                let start = std::time::Instant::now();
                while std::fs::read_to_string(cwd.join("calls")).unwrap() != "11" {
                    assert!(start.elapsed() < Duration::from_secs(2));
                    thread::sleep(Duration::from_millis(10));
                }
                c.cancel(&s);
            }
        }
        let status = c.read();
        if id == 5 {
            assert_eq!(status["params"]["update"]["status"], "completed");
            assert!(!status.to_string().contains("fixture-secret"));
            assert!(status.to_string().contains("[redacted]"));
            assert_eq!(
                c.read()["params"]["update"]["content"]["text"],
                "received result"
            );
            assert_eq!(c.read()["result"]["stopReason"], "end_turn");
        } else {
            assert_eq!(status["params"]["update"]["status"], "failed");
            let r = c.read();
            if id == 4 {
                assert_eq!(r["error"]["code"], -32603);
                assert!(!cwd.join("calls").exists());
            } else {
                assert_eq!(r["result"]["stopReason"], "cancelled");
            }
        }
    }
    let gone = || {
        let pid = std::fs::read_to_string(cwd.join("pid"))
            .unwrap()
            .parse::<i32>()
            .unwrap();
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    };
    gone();
    c.request(
        8,
        "session/resume",
        json!({"sessionId":s,"cwd":cwd,"mcpServers":cfg["mcpServers"]}),
    );
    assert_eq!(c.read()["id"], 8);
    c.request(9, "session/close", json!({"sessionId":s}));
    assert_eq!(c.read()["result"], json!({}));
    gone();
}

#[test]
fn close_drains_queue_without_hiding_uncertain_delivery() {
    let tmp = tempfile::tempdir().unwrap();
    let mut c = Client::new(true, false);
    c.request(1, "initialize", json!({"protocolVersion":1}));
    c.read();
    let sid = c.session(tmp.path());
    c.prompt(3, &sid, "hold after dispatch");
    assert_eq!(c.read()["params"]["update"]["content"]["text"], "started");
    c.prompt(4, &sid, "must never run");
    c.request(5, "session/close", json!({"sessionId":sid}));
    for id in [3, 4] {
        let r = c.read();
        assert_eq!(r["id"], id);
        assert_eq!(r["result"]["stopReason"], "cancelled");
        assert_eq!(
            r["result"]["_meta"]["dotsCli"]["remoteCancellation"].is_string(),
            id == 3
        );
    }
    assert_eq!(c.read()["id"], 5);
    c.request(
        6,
        "session/resume",
        json!({"sessionId":sid,"cwd":tmp.path(),"mcpServers":[]}),
    );
    assert_eq!(c.read()["result"]["_meta"]["dotsCli"]["state"], "unknown");
}

#[test]
fn replay_preserves_order_without_client_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("history.sqlite");
    let connect = || {
        let mut c = Client::with_backend(true, false, Arc::new(Persistent(path.clone())));
        c.request(1, "initialize", json!({"protocolVersion":1}));
        c.read();
        c
    };
    let mut c = connect();
    let sid = c.session(tmp.path());
    let parts = json!([
        {"type":"text","text":"左","_meta":{"private":"do-not-save"}},
        {"type":"image","mimeType":"image/png","data":"iVBORw0KGgo="},
        {"type":"text","text":"右"}
    ]);
    c.request(3, "session/prompt", json!({"sessionId":sid,"prompt":parts}));
    assert_eq!(c.read()["params"]["sessionId"], sid);
    assert_eq!(c.read()["result"]["stopReason"], "end_turn");
    drop(c);
    let mut c = connect();
    c.request(
        4,
        "session/load",
        json!({"sessionId":sid,"cwd":tmp.path(),"mcpServers":[]}),
    );
    for mut part in parts.as_array().unwrap().clone() {
        part.as_object_mut().unwrap().remove("_meta");
        assert_eq!(c.read()["params"]["update"]["content"], part);
    }
    assert_eq!(
        c.read()["params"]["update"]["sessionUpdate"],
        "agent_message_chunk"
    );
    assert_eq!(c.read()["id"], 4);
    assert!(!std::fs::read(path)
        .unwrap()
        .windows(11)
        .any(|w| w == b"do-not-save"));
}

#[test]
fn invalid_or_secret_bearing_mcp_handshake_fails_without_disclosure() {
    let tmp = tempfile::tempdir().unwrap();
    let mut c = Client::new(true, false);
    c.request(1, "initialize", json!({"protocolVersion":1}));
    c.read();
    for reply in [
        r#"{"jsonrpc":"2.0","id":1,"id":1,"result":{}}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"not-supported","capabilities":{},"serverInfo":{"name":"x","version":"1"}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","capabilities":{"fixture-secret":{}},"serverInfo":{"name":"x","version":"1"}}}"#,
    ] {
        c.request(
            2,
            "session/new",
            json!({"cwd":tmp.path(),"mcpServers":[{
                "name":"test","command":"/usr/bin/python3",
                "args":["-c","import sys; input(); print(sys.argv[1],flush=True); input()",reply],
                "env":[{"name":"TEST_VALUE","value":"fixture-secret"}]
            }]}),
        );
        let r = c.read();
        assert_eq!(r["error"]["code"], -32602);
        assert!(!r.to_string().contains("fixture-secret"));
    }
    assert!(!c.session(tmp.path()).is_empty());
}
#[test]
fn review_ordinary_marker_as_text() {
    let mut c = Client::new(true, false);
    c.request(1, "initialize", json!({"protocolVersion":1}));
    c.read();
    let s = c.session(Path::new("/"));
    c.prompt(
        2,
        &s,
        "Example identifier MCP-0123456789abcdef0123456789abcdef in docs",
    );
    let r = c.read();
    assert_eq!(r["method"], "session/update", "{r}");
    assert!(r["params"]["update"]["content"]["text"]
        .as_str()
        .unwrap()
        .contains("MCP-0123456789abcdef0123456789abcdef in docs"));
    assert_eq!(c.read()["result"]["stopReason"], "end_turn");
    c.prompt(
        3,
        &s,
        r#"MCP-0123456789abcdef0123456789abcdef {"server":"stale","tool":"lookup","arguments":{}}"#,
    );
    let r = c.read();
    assert_eq!(r["error"]["code"], -32603);
    assert!(!r.to_string().contains("0123456789abcdef"));
}
#[test]
fn review_cancel_while_connecting_unrelated_session() {
    let tmp = tempfile::tempdir().unwrap();
    let mut c = Client::new(true, false);
    c.request(1, "initialize", json!({"protocolVersion":1}));
    c.read();
    let s = c.session(tmp.path());
    c.prompt(3, &s, "review pre-submit");
    c.read();
    let start = std::time::Instant::now();
    c.request(4,"session/new",json!({"cwd":"/","mcpServers":[{"name":"slow","command":"/bin/sleep","args":["1"],"env":[]}]}));
    for id in 5..10 {
        c.request(id, "unknown/queued", json!({}));
    }
    c.cancel(&s);
    let mut elapsed = None;
    for _ in 0..3 {
        let r = c.read();
        if r["id"] == 3 {
            assert_eq!(r["result"]["stopReason"], "cancelled");
            elapsed = Some(start.elapsed());
            break;
        }
    }
    assert!(elapsed.is_some_and(|d| d < Duration::from_millis(900)));
    assert!(
        !tmp.path().join("simulated-submit").exists(),
        "cancel was sent at preflight but mock reached dispatch; result at {:?}",
        elapsed
    );
}

#[test]
fn cancellation_during_prompt_auth_prevents_backend_execution() {
    use std::sync::{atomic::AtomicUsize, mpsc};
    struct SlowAuth(AtomicUsize, mpsc::Sender<()>);
    impl Backend for SlowAuth {
        fn auth_methods(&self, _: &Value) -> Value {
            json!([])
        }
        fn auth_status(&self) -> Option<&'static str> {
            if self.0.fetch_add(1, Ordering::Relaxed) == 1 {
                self.1.send(()).unwrap();
                thread::sleep(Duration::from_millis(250));
            }
            Some("chatgpt")
        }
        fn known_session(&self, _: &str) -> bool {
            false
        }
        fn execute(
            &self,
            _: Execution<'_>,
            _: &mut dyn FnMut(Part),
        ) -> Result<Option<String>, String> {
            panic!("cancelled during auth, backend must not run")
        }
    }
    let (tx, rx) = mpsc::channel();
    let mut c = Client::with_backend(true, false, Arc::new(SlowAuth(AtomicUsize::new(0), tx)));
    c.request(1, "initialize", json!({"protocolVersion":1}));
    c.read();
    let s = c.session(Path::new("/"));
    c.prompt(3, &s, "cancel during login check");
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    c.cancel(&s);
    assert_eq!(c.read()["result"]["stopReason"], "cancelled");
}
