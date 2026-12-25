//! Dual-protocol ACP v1 / v2 negotiation and pre-initialization contract tests.
use dots_acp::{
    engine::{Backend, Execution},
    framing::Part,
    router::{serve_io, ProtocolMode, ServeConfig},
    server::Options,
    state::State,
};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Cursor, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{atomic::Ordering, Arc, Mutex},
};

struct SyntheticBackend {
    history_path: PathBuf,
}

impl Backend for SyntheticBackend {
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
        Some(self.history_path.clone())
    }
    fn execute(
        &self,
        e: Execution<'_>,
        emit: &mut dyn FnMut(Part),
    ) -> Result<Option<String>, String> {
        if e.cancel.load(Ordering::Acquire) {
            return Err("cancelled".into());
        }
        e.dispatch.store(true, Ordering::Release);
        emit(Part {
            index: Some(1),
            final_part: true,
            body: format!("echo: {}", e.prompt.text),
        });
        Ok(None)
    }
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

fn run_lines(lines: &[&str], mode: ProtocolMode) -> Vec<Value> {
    let dir = tempfile::tempdir().unwrap();
    let state = State::open(dir.path().join("state")).unwrap();
    let backend = Arc::new(SyntheticBackend {
        history_path: state.root.join("v1-history.sqlite"),
    });
    let mut payload = String::new();
    for line in lines {
        payload.push_str(line);
        payload.push('\n');
    }
    let out = SharedOut::default();
    let res = serve_io(
        Cursor::new(payload.into_bytes()),
        out.clone(),
        backend,
        ServeConfig {
            mode,
            state: &state,
            isolated: false,
            v1_options: Options {
                logical: true,
                t3_compat: false,
            },
        },
        Arc::default(),
    );
    assert!(res.is_ok(), "serve_io failed: {res:?}");
    let bytes = out.0.lock().unwrap().clone();
    String::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .collect()
}

#[test]
fn auto_mode_negotiates_v1_and_preserves_pipelined_requests() {
    let dir = tempfile::tempdir().unwrap();
    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {"protocolVersion": 1, "clientCapabilities": {}}
    })
    .to_string();
    let new_sess = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/new",
        "params": {"cwd": dir.path(), "mcpServers": []}
    })
    .to_string();
    let replies = run_lines(&[&init, &new_sess], ProtocolMode::Auto);
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["id"], 1);
    assert_eq!(replies[0]["result"]["protocolVersion"], 1);
    assert_eq!(replies[0]["result"]["agentInfo"]["name"], "dots-acp");
    assert_eq!(replies[0]["result"]["agentInfo"]["title"], "Dots");
    assert!(replies[0]["result"].get("agentCapabilities").is_some());
    assert!(replies[0]["result"].get("info").is_none());
    assert!(replies[0]["result"].get("capabilities").is_none());
    assert_eq!(replies[1]["id"], 2);
    assert!(replies[1]["result"]["sessionId"].as_str().is_some());
}

#[test]
fn auto_mode_negotiates_v2_and_clamps_future_version_65535() {
    for requested in [2u64, 65535u64] {
        let init = json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "initialize",
            "params": {
                "protocolVersion": requested,
                "info": {"name": "test-client", "version": "1.0"},
                "capabilities": if requested == 65535 { json!(42) } else { json!({}) }
            }
        })
        .to_string();
        let replies = run_lines(&[&init], ProtocolMode::Auto);
        assert_eq!(replies.len(), 1, "requested={requested}");
        assert_eq!(replies[0]["id"], 10);
        assert_eq!(replies[0]["result"]["protocolVersion"], 2);
        assert_eq!(replies[0]["result"]["info"]["name"], "dots-acp");
        assert_eq!(replies[0]["result"]["info"]["title"], "Dots");
        assert_eq!(
            replies[0]["result"]["info"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        assert!(replies[0]["result"]["capabilities"]["session"].is_object());
        assert!(replies[0]["result"].get("agentInfo").is_none());
    }
}

#[test]
fn auto_mode_pre_init_errors_leave_connection_uninitialized_and_retryable() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        // 1. Duplicate JSON member -> -32700
        r#"{"jsonrpc":"2.0","id":1,"id":2,"method":"initialize","params":{"protocolVersion":2}}"#
            .to_string(),
        // 2. Batch array -> -32600
        r#"[{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":2}}]"#
            .to_string(),
        // 3. Notification before initialize -> ignored silently (no reply)
        json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"none"}}).to_string(),
        // 4. Non-initialize request before initialize -> -32600
        json!({"jsonrpc":"2.0","id":3,"method":"session/new","params":{"cwd":dir.path()}})
            .to_string(),
        // 5. Unsupported protocolVersion 0 -> -32022 with requested=0, supported=[1, 2]
        json!({"jsonrpc":"2.0","id":4,"method":"initialize","params":{"protocolVersion":0,"info":{"name":"t","version":"1"}}})
            .to_string(),
        // 6. Malformed protocolVersion -> -32602
        json!({"jsonrpc":"2.0","id":5,"method":"initialize","params":{"protocolVersion":"2"}})
            .to_string(),
        json!({"jsonrpc":"2.0","id":6,"method":"initialize","params":{"protocolVersion":65536}})
            .to_string(),
        json!({"jsonrpc":"2.0","id":7,"method":"initialize","params":{}}).to_string(),
        // 7. v2 initialize with null id -> -32600
        json!({"jsonrpc":"2.0","id":null,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"t","version":"1"}}})
            .to_string(),
        // 8. Still uninitialized -> session/new returns -32600
        json!({"jsonrpc":"2.0","id":8,"method":"session/new","params":{"cwd":dir.path()}})
            .to_string(),
        // 9. Corrected initialize(2) on the same connection succeeds!
        json!({"jsonrpc":"2.0","id":9,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"t","version":"1"}}})
            .to_string(),
    ];
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let replies = run_lines(&refs, ProtocolMode::Auto);
    // 10 replies total (notification #3 produced no reply)
    assert_eq!(replies.len(), 10, "replies: {replies:#?}");
    assert_eq!(replies[0]["error"]["code"], -32700);
    assert_eq!(replies[1]["error"]["code"], -32600);
    assert_eq!(replies[2]["id"], 3);
    assert_eq!(replies[2]["error"]["code"], -32600);
    assert_eq!(replies[3]["id"], 4);
    assert_eq!(replies[3]["error"]["code"], -32022);
    assert_eq!(replies[3]["error"]["data"]["requested"], 0);
    assert_eq!(replies[3]["error"]["data"]["supported"], json!([1, 2]));
    for (idx, id) in [(4, 5), (5, 6), (6, 7)] {
        assert_eq!(replies[idx]["id"], id);
        assert_eq!(replies[idx]["error"]["code"], -32602);
    }
    assert_eq!(replies[7]["id"], Value::Null);
    assert_eq!(replies[7]["error"]["code"], -32600);
    assert_eq!(replies[8]["id"], 8);
    assert_eq!(replies[8]["error"]["code"], -32600);
    assert_eq!(replies[9]["id"], 9);
    assert_eq!(replies[9]["result"]["protocolVersion"], 2);
}

#[test]
fn packaged_binary_auto_negotiates_both_v1_and_v2_and_validates_flags() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_dots-acp");
    let state = tmp.path().join("state");

    // Helper: send one JSON-RPC line to the packaged binary and read one reply.
    let probe = |args: &[&str], req: Value| -> Value {
        let mut child = Command::new(bin)
            .args(args)
            .args(["--state-dir"])
            .arg(&state)
            .env("HOME", tmp.path())
            .env_remove("CODEX_HOME")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        {
            let mut stdin = child.stdin.take().unwrap();
            writeln!(stdin, "{req}").unwrap();
            stdin.flush().unwrap();
        }
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        assert!(child.wait().unwrap().success());
        serde_json::from_str(&line).unwrap()
    };

    // Default command (no flags): stable ACP v1 only (even when client requests protocolVersion 2).
    let v1 = probe(
        &[],
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}),
    );
    assert_eq!(v1["result"]["protocolVersion"], 1);
    assert_eq!(v1["result"]["agentInfo"]["name"], "dots-acp");
    assert_eq!(v1["result"]["agentInfo"]["title"], "Dots");
    assert_eq!(
        v1["result"]["agentInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert!(v1["result"].get("info").is_none());

    let default_v2_req = probe(
        &[],
        json!({"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"t","version":"1"}}}),
    );
    assert_eq!(default_v2_req["result"]["protocolVersion"], 1);
    assert!(default_v2_req["result"].get("agentInfo").is_some());

    // Opt-in --experimental-acp-v2: auto-negotiates both v1 and v2.
    let exp_v1 = probe(
        &["--experimental-acp-v2"],
        json!({"jsonrpc":"2.0","id":3,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}),
    );
    assert_eq!(exp_v1["result"]["protocolVersion"], 1);
    assert!(exp_v1["result"].get("agentInfo").is_some());

    let exp_v2 = probe(
        &["--experimental-acp-v2"],
        json!({"jsonrpc":"2.0","id":4,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"t","version":"1"}}}),
    );
    assert_eq!(exp_v2["result"]["protocolVersion"], 2);
    assert_eq!(exp_v2["result"]["info"]["name"], "dots-acp");
    assert_eq!(exp_v2["result"]["info"]["title"], "Dots");
    assert_eq!(
        exp_v2["result"]["info"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert!(exp_v2["result"].get("agentInfo").is_none());

    // Explicit --acp-v2 rejects v1 with -32022.
    let v2_only_v1 = probe(
        &["--acp-v2"],
        json!({"jsonrpc":"2.0","id":5,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}),
    );
    assert_eq!(v2_only_v1["error"]["code"], -32022);

    // Explicit --acp-v1 negotiates v1 even when asked for 2.
    let v1_only_v2 = probe(
        &["--acp-v1"],
        json!({"jsonrpc":"2.0","id":6,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"t","version":"1"}}}),
    );
    assert_eq!(v1_only_v2["result"]["protocolVersion"], 1);
    assert!(v1_only_v2["result"].get("agentInfo").is_some());

    // Conflicting protocol flags or combining experimental v2 with --t3-compat must fail closed.
    for args in [
        vec!["--acp-v1", "--acp-v2"],
        vec!["--acp-v1", "--experimental-acp-v2"],
        vec!["--experimental-acp-v2", "--acp-v2"],
        vec!["--experimental-acp-v2", "--logical-sessions", "--t3-compat"],
    ] {
        let conflict = Command::new(bin)
            .args(&args)
            .env("HOME", tmp.path())
            .output()
            .unwrap();
        assert!(
            !conflict.status.success(),
            "expected failure for conflicting flags {args:?}"
        );
        assert!(conflict.stdout.is_empty());
    }
}

#[test]
fn router_direct_modes_oversized_frame_eof_and_shutdown_paths() {
    use dots_acp::prompt::MAX_RPC;
    use std::sync::atomic::AtomicBool;

    let dir = tempfile::tempdir().unwrap();
    let state = State::open(dir.path().join("state")).unwrap();
    let backend = Arc::new(SyntheticBackend {
        history_path: state.root.join("v1-history.sqlite"),
    });

    // 1. Pre-set shutdown flag exits immediately without writing.
    let out = SharedOut::default();
    let shutdown = Arc::new(AtomicBool::new(true));
    serve_io(
        Cursor::new(b"{}\n".to_vec()),
        out.clone(),
        backend.clone(),
        ServeConfig {
            mode: ProtocolMode::Auto,
            state: &state,
            isolated: false,
            v1_options: Options {
                logical: true,
                t3_compat: false,
            },
        },
        shutdown,
    )
    .unwrap();
    assert!(out.0.lock().unwrap().is_empty());

    // 2. Clean EOF before initialize exits Ok with no output.
    assert!(run_lines(&[], ProtocolMode::Auto).is_empty());

    // 3. Invalid JSON-RPC primitive & non-object initialize params -> -32600 / -32602.
    let replies = run_lines(
        &[
            "42",
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":[]}"#,
        ],
        ProtocolMode::Auto,
    );
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["error"]["code"], -32600);
    assert_eq!(replies[1]["id"], 1);
    assert_eq!(replies[1]["error"]["code"], -32602);

    // 4. Oversized pre-init frame > MAX_RPC -> -32600.
    let huge = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{\"pad\":\"{}\"}}}}",
        "a".repeat(MAX_RPC + 32)
    );
    let replies = run_lines(&[&huge], ProtocolMode::Auto);
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["error"]["code"], -32600);

    // 5. Explicit V1Only and V2Only modes directly via serve_io.
    let v1_init =
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":2}})
            .to_string();
    let v1_replies = run_lines(&[&v1_init], ProtocolMode::V1Only);
    assert_eq!(v1_replies[0]["result"]["protocolVersion"], 1);

    let v2_init = json!({"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"t","version":"1"}}}).to_string();
    let v2_replies = run_lines(&[&v2_init], ProtocolMode::V2Only);
    assert_eq!(v2_replies[0]["result"]["protocolVersion"], 2);
}

#[test]
fn router_auto_mode_exits_promptly_on_shutdown_while_idle_before_initialize() {
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        thread,
        time::{Duration, Instant},
    };

    let dir = tempfile::tempdir().unwrap();
    let state = State::open(dir.path().join("state")).unwrap();
    let backend = Arc::new(SyntheticBackend {
        history_path: state.root.join("v1-history.sqlite"),
    });
    let (in_r, _in_w) = std::io::pipe().unwrap();
    let shutdown = Arc::new(AtomicBool::new(false));
    let stop = shutdown.clone();
    let st = state.clone();
    let handle = thread::spawn(move || {
        serve_io(
            in_r,
            SharedOut::default(),
            backend,
            ServeConfig {
                mode: ProtocolMode::Auto,
                state: &st,
                isolated: false,
                v1_options: Options {
                    logical: true,
                    t3_compat: false,
                },
            },
            stop,
        )
    });

    thread::sleep(Duration::from_millis(40));
    let start = Instant::now();
    shutdown.store(true, Ordering::Release);
    // Must exit promptly on shutdown even while stdin remains open with zero input.
    let mut done = false;
    while start.elapsed() < Duration::from_secs(2) {
        if handle.is_finished() {
            done = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(done, "router stayed blocked on stdin after shutdown signal");
    assert!(handle.join().unwrap().is_ok());
}

#[test]
fn auto_router_reports_read_and_write_failures_before_negotiation() {
    struct BrokenPipe;
    impl std::io::Read for BrokenPipe {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("input disconnected"))
        }
    }
    impl Write for BrokenPipe {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("output disconnected"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let state = State::open(dir.path().join("state")).unwrap();
    let backend = Arc::new(SyntheticBackend {
        history_path: state.root.join("v1-history.sqlite"),
    });
    let config = || ServeConfig {
        mode: ProtocolMode::Auto,
        state: &state,
        isolated: false,
        v1_options: Options {
            logical: true,
            t3_compat: false,
        },
    };
    let out = SharedOut::default();
    assert_eq!(
        serve_io(
            BrokenPipe,
            out.clone(),
            backend.clone(),
            config(),
            Arc::default()
        ),
        Err("input disconnected".into())
    );
    assert!(out.0.lock().unwrap().is_empty());
    for request in [
        "[]",
        r#"{"jsonrpc":"2.0","id":1,"method":"session/new"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"initialize"}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"initialize","params":{"protocolVersion":0}}"#,
    ] {
        assert_eq!(
            serve_io(
                Cursor::new(format!("{request}\n")),
                BrokenPipe,
                backend.clone(),
                config(),
                Arc::default()
            ),
            Err("output disconnected".into())
        );
    }
    assert!(!backend.history_path.exists());
}

#[test]
fn auto_router_preserves_ids_on_missing_method_and_missing_version() {
    let replies = run_lines(
        &[
            r#"{"jsonrpc":"2.0","id":"missing"}"#,
            r#"{"jsonrpc":"2.0","method":"initialize","id":7}"#,
            r#"{"jsonrpc":"2.0","method":"initialize","id":8,"params":{"protocolVersion":1,"clientCapabilities":{}}}"#,
        ],
        ProtocolMode::Auto,
    );
    assert_eq!(replies.len(), 3);
    assert_eq!(replies[0]["id"], "missing");
    assert_eq!(replies[0]["error"]["code"], -32600);
    assert_eq!(replies[1]["id"], 7);
    assert_eq!(replies[1]["error"]["code"], -32602);
    assert_eq!(replies[2]["id"], 8);
    assert_eq!(replies[2]["result"]["protocolVersion"], 1);
}
