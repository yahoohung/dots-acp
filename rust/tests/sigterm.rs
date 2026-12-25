//! Actual signal-driven shutdown of a fixture PTY, without running native Dot.
use dots_acp::{
    engine::{Backend, Execution},
    framing::{Correlation, Part},
    receipt::Receipt,
    server::{self, Options},
    state::State,
    transport::{NativeTransport, SendRequest},
};
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufReader, Write},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{atomic::AtomicBool, Arc},
    thread,
    time::{Duration, Instant},
};

struct SignalBackend {
    root: PathBuf,
    transport: NativeTransport,
}
impl Backend for SignalBackend {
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
        _emit: &mut dyn FnMut(Part),
    ) -> Result<Option<String>, String> {
        let r = Receipt {
            body: "fixture".into(),
            thread: "thread".into(),
            run: "run".into(),
            correlation: Correlation::new("R12345678", "END123456"),
            session: Some("a".repeat(32)),
            steer_from: None,
            lineage: vec![],
            recover: false,
            journal: self.transport.state.journal(),
            authorization: None,
        };
        self.transport
            .send(
                SendRequest {
                    cwd: &self.root,
                    receipt: &r,
                    images: &[],
                    suggest: false,
                    logical: true,
                    cancel: e.cancel,
                    dispatch: e.dispatch,
                },
                || Ok(r.body.clone()),
                |_| Ok(()),
            )
            .map_err(|f| f.message.to_string())?;
        Ok(None)
    }
}
#[test]
#[ignore = "subprocess fixture harness only"]
fn termination_child_harness() {
    let root =
        PathBuf::from(std::env::var_os("DOTS_ACP_SIGTERM_FIXTURE").expect("fixture directory"));
    let state = State::open(root.join("state")).unwrap();
    let cli = root.join("fake-cli");
    fs::write(&cli,"#!/usr/bin/env python3\nimport os,signal,time\nsignal.signal(signal.SIGHUP,signal.SIG_IGN)\nsignal.signal(signal.SIGTERM,signal.SIG_IGN)\nwith open('child.pid.tmp','x') as pid: pid.write(str(os.getpid()))\nos.replace('child.pid.tmp','child.pid')\ntime.sleep(20)\n").unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let shutdown = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, shutdown.clone()).unwrap();
    let backend = Arc::new(SignalBackend {
        root,
        transport: NativeTransport {
            cli,
            state,
            isolated_profile: None,
        },
    });
    server::serve_with_shutdown(
        BufReader::new(std::io::stdin()),
        std::io::sink(),
        backend,
        Options {
            logical: true,
            t3_compat: true,
        },
        shutdown,
    )
    .unwrap();
}
#[test]
fn sigterm_cancels_and_reaps_native_process_even_if_it_ignores_hup() {
    let root = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut p = Command::new(exe)
        .args([
            "--ignored",
            "--exact",
            "termination_child_harness",
            "--nocapture",
        ])
        .env("DOTS_ACP_SIGTERM_FIXTURE", root.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = p.stdin.take().unwrap();
    for r in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientInfo":{"name":"t3-code"}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"a".repeat(32),"cwd":root.path(),"mcpServers":[]}}),
        json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"a".repeat(32),"prompt":[{"type":"text","text":"fixture"}]}}),
    ] {
        writeln!(input, "{r}").unwrap();
    }
    let pidfile = root.path().join("child.pid");
    let deadline = Instant::now() + Duration::from_secs(4);
    while !pidfile.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    if !pidfile.exists() {
        let _ = p.kill();
        let _ = p.wait();
        panic!("fixture child not started");
    }
    let child: i32 = fs::read_to_string(&pidfile).unwrap().parse().unwrap();
    // SAFETY: p and child are two processes created exclusively by this fixture.
    unsafe {
        libc::kill(p.id() as i32, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut exited = false;
    while Instant::now() < deadline {
        if p.try_wait().unwrap().is_some() {
            exited = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let child_alive = unsafe { libc::kill(child, 0) } == 0;
    // Test cleanup only, even if the regression fails.
    if child_alive {
        unsafe {
            libc::kill(child, libc::SIGKILL);
        }
    }
    if !exited {
        let _ = p.kill();
    }
    let _ = p.wait();
    drop(input);
    assert!(exited, "ACP process failed to terminate");
    assert!(!child_alive, "fixture native child survived");
}
