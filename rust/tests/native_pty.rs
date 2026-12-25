//! Production Rust transport exercised through a real PTY and a synthetic native CLI.
use dots_acp::{
    framing::Correlation,
    prompt::Prompt,
    receipt::Receipt,
    state::State,
    transport::{NativeTransport, SendRequest},
};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
mod common;
use common::{db_fixture, message, S};
const FIXTURE: &str = r#"#!/usr/bin/env python3
import os, sys, time, tty, re
tty.setraw(0)
def show(text):
    os.write(1, b"\x1b[2J\x1b[H" + text.encode())
def receive(end):
    data=b""
    while not data.endswith(end):
        chunk=os.read(0,1)
        if not chunk:raise EOFError()
        data+=chunk
    return data
if os.path.exists("startup-race.fixture"):
    import select
    open("launches.fixture","a").write("start\n")
    show("loading\r\n? for shortcuts")
    if select.select([0],[],[],0.7)[0]:
        open("premature.fixture","w").close()
        sys.exit(1)
mode=open("mode").read() if os.path.exists("mode") else ""
warning="• Wait for the coding thread to start, then use /dot.\r\n"
coding="model: fixture\r\ndirectory: .\r\n────────\r\n› Ask Codex to do anything\r\n────────\r\n? for shortcuts"
show((warning if mode=="stale" else "")+coding)
for _ in range(2 if mode=="rejected_twice" else 1):
    assert receive(b"/dot")==b"/dot"
    show("model: fixture\r\ndirectory: .\r\n› /dot  open your Dot conversation\r\n────────\r\n› /dot\r\n────────")
    assert receive(b"\r")==b"\r"
    if mode:
        show(warning+coding+(" · Dot · working · ⌃/ to switch · ⌃c to close" if mode=="history" else ""))
if mode:
    import select
    if select.select([0],[],[],0.85)[0]:
        open("unexpected","w").close()
if os.path.exists("startup-race.fixture"):
    show("• Wait for the coding thread to start, then use /dot.\r\n? for shortcuts")
    if select.select([0],[],[],0.6)[0]:
        open("premature.fixture","w").close()
        sys.exit(1)
    show(coding)
    assert receive(b"/dot")==b"/dot"
    show("model: fixture\r\ndirectory: .\r\n› /dot  open your Dot conversation\r\n────────\r\n› /dot\r\n────────")
    assert receive(b"\r")==b"\r"
if os.path.exists("stale-snapshot.fixture") and not os.path.exists("stale-opened.fixture"):
    open("stale-opened.fixture","w").close()
    show("Loading conversation")
    # A stale snapshot must be closed without any draft or submit.
    unexpected=os.read(0,1)
    if unexpected:open("unexpected-stale-input.fixture","w").close()
    sys.exit(0)
status="working" if os.path.exists("working.fixture") else "idle"
show(f"? for shortcuts · Dot · {status} · + react to latest · ⌃/ to switch · ⌃c to close")
open("native-started.fixture","w").close()
if os.path.exists("stall.fixture"):
    time.sleep(20)
    sys.exit(0)
image_count=2 if os.path.exists("two-images.fixture") else (1 if os.path.exists("image.fixture") else 0)
image_labels=""
for i in range(image_count):
    assert f"{i}.png".encode() in receive(b"\x1b[201~")
    image_labels+=f"[Image #{i+1}]\r\n"
    show(image_labels+"Dot · "+status+" · ⌃/ to switch · ⌃c to close")
body=receive(b"\x1b[201~")
assert b"fixture message" in body or b"Earlier owner messages" in body
frame=body[6:-6].decode()
prefix=""
if not re.search(r"\n(R[0-9a-f]{8})\n",frame):
    prefix=("[Pasted Content %d chars]"%len(frame) if len(frame)>1000 else frame.replace("\n","\r\n"))
    show(prefix+"\r\nDot · "+status+" · ⌃/ to switch · ⌃c to close")
    frame=receive(b"\x1b[201~")[6:-6].decode()
head=re.search(r"\n(R[0-9a-f]{8})\n",frame)[1]
tail=re.search(r"\n(END[0-9a-f]{6})\n",frame)[1]
sid=re.search(r"\nDOTS-SESSION ([0-9a-f]{32})\n",frame)[1]
if status=="working":
    assert "DOTS-STEER R11111111" in frame
show("redraw")
if os.path.exists("barrier.fixture"):
    open("draft-staged.fixture","w").close()
    until=time.monotonic()+4
    while not os.path.exists("continue.fixture") and time.monotonic()<until:
        time.sleep(.02)
if os.path.exists("failure.fixture"):
    receive(b"\r")
    open("unexpected-submit.fixture","w").close()
    sys.exit(1)
time.sleep(0.35)
if os.path.exists("dropped-paste.fixture"):
    evidence=""
else:
    # The native editor does not prepend an empty row for a single paste.
    evidence=(prefix+"\r\n" if prefix else "")+frame.replace("\n","\r\n")
if os.path.exists("image-drop.fixture"):
    image_labels=""
show(image_labels+evidence+"\r\nDot · "+status+" · ⌃/ to switch · ⌃c to close")
assert receive(b"\r")==b"\r"
open("submitted.fixture","w").close()
reply=("fixture reply" if not os.path.exists("long.fixture") else "\r\n".join("line %d"%i for i in range(250)))
show("\r\n".join([head,"DOTS-SESSION "+sid,"DOTS-PART 1 FINAL",reply,tail]))
time.sleep(10)
"#;
fn receipt(root: &Path, head: &str, tail: &str) -> Receipt {
    Receipt {
        body: "fixture message".into(),
        thread: "thread".into(),
        run: "run".into(),
        correlation: Correlation::new(head, tail),
        session: Some("a".repeat(32)),
        steer_from: None,
        lineage: vec![],
        recover: false,
        journal: root.join("journal"),
        authorization: None,
    }
}
#[test]
fn actual_pty_normal_and_third_steer() {
    let temp = tempfile::tempdir().unwrap();
    let cli = temp.path().join("fixture-cli");
    fs::write(&cli, FIXTURE).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let state = State::open(temp.path().join("state")).unwrap();
    let transport = NativeTransport {
        cli,
        state: state.clone(),
        isolated_profile: None,
    };
    let cancel = AtomicBool::new(false);
    let dispatch = AtomicBool::new(false);
    let mut replies = vec![];
    transport
        .send(
            SendRequest {
                cwd: temp.path(),
                receipt: &receipt(&state.root, "R12345678", "END123456"),
                images: &[],
                suggest: false,
                logical: true,
                cancel: &cancel,
                dispatch: &dispatch,
            },
            || Ok("fixture message".into()),
            |p| {
                replies.push(p);
                Ok(())
            },
        )
        .unwrap();
    assert!(dispatch.load(Ordering::Acquire));
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].body, "fixture reply");
    assert!(state.read_active().is_none());
    fs::write(temp.path().join("working.fixture"), "").unwrap();
    let first = Correlation::new("R11111111", "END111111").unwrap();
    let second = Correlation::new("R22222222", "END222222").unwrap();
    state.mark_active(&first).unwrap();
    let mut third = receipt(&state.root, "R33333333", "END333333");
    third.steer_from = Some(second.clone());
    third.lineage = vec![second, first];
    dispatch.store(false, Ordering::Release);
    replies.clear();
    transport
        .send(
            SendRequest {
                cwd: temp.path(),
                receipt: &third,
                images: &[],
                suggest: false,
                logical: true,
                cancel: &cancel,
                dispatch: &dispatch,
            },
            || Ok("fixture message".into()),
            |p| {
                replies.push(p);
                Ok(())
            },
        )
        .unwrap();
    assert!(dispatch.load(Ordering::Acquire));
    assert_eq!(replies[0].body, "fixture reply");
    assert!(state.read_active().is_none());
}

#[test]
fn draft_failure_never_submits_or_marks_active() {
    let temp = tempfile::tempdir().unwrap();
    let cli = temp.path().join("fixture-cli");
    fs::write(&cli, FIXTURE).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(temp.path().join("failure.fixture"), "").unwrap();
    let state = State::open(temp.path().join("state")).unwrap();
    let transport = NativeTransport {
        cli,
        state: state.clone(),
        isolated_profile: None,
    };
    let cancel = AtomicBool::new(false);
    let dispatch = AtomicBool::new(false);
    let failure = transport
        .send(
            SendRequest {
                cwd: temp.path(),
                receipt: &receipt(&state.root, "R12345678", "END123456"),
                images: &[],
                suggest: false,
                logical: true,
                cancel: &cancel,
                dispatch: &dispatch,
            },
            || Ok("fixture message".into()),
            |_| panic!("unexpected reply"),
        )
        .unwrap_err();
    assert_eq!(failure.code, 50);
    assert!(!failure.may_have_sent);
    assert!(!dispatch.load(Ordering::Acquire));
    assert!(state.read_active().is_none());
    assert!(!temp.path().join("unexpected-submit.fixture").exists());
}

const READBACK_FIXTURE: &str = r#"#!/usr/bin/env python3
import os, time, tty
tty.setraw(0)
def show(text):
    os.write(1,b"\x1b[2J\x1b[H"+text.encode())
def receive(end):
    data=b""
    while not data.endswith(end):
        c=os.read(0,1)
        if not c:raise EOFError()
        data+=c
    return data
show("model: fixture\r\ndirectory: .\r\n────────\r\n› Ask Codex to do anything\r\n────────\r\n? for shortcuts")
assert receive(b"/dot")==b"/dot"
show("model: fixture\r\ndirectory: .\r\n› /dot  open your Dot conversation\r\n────────\r\n› /dot\r\n────────")
assert receive(b"\r")==b"\r"
if not os.path.exists("readback-first.fixture"):
    open("readback-first.fixture","w").close()
    # First native snapshot is unavailable; process closes without a prompt.
    time.sleep(0.5)
    raise SystemExit(0)
show("\r\n".join(["R12345678","DOTS-SESSION "+"a"*32,"DOTS-PART 1 FINAL","fixture final","END123456"]))
time.sleep(10)
"#;

#[test]
fn readback_reconnect_recovers_original_without_submitting() {
    let temp = tempfile::tempdir().unwrap();
    let cli = temp.path().join("fixture-cli");
    fs::write(&cli, READBACK_FIXTURE).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let state = State::open(temp.path().join("state")).unwrap();
    let transport = NativeTransport {
        cli,
        state: state.clone(),
        isolated_profile: None,
    };
    let receipt = receipt(&state.root, "R12345678", "END123456");
    let result = transport
        .readback(temp.path(), &receipt, &AtomicBool::new(false))
        .unwrap();
    assert!(temp.path().join("readback-first.fixture").exists());
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].body, "fixture final");
    assert!(state.read_active().is_none());
}

fn fixture_transport(root: &Path, state: State) -> NativeTransport {
    let cli = root.join("fixture-cli");
    fs::write(&cli, FIXTURE).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    NativeTransport {
        cli,
        state,
        isolated_profile: None,
    }
}
fn wait_file(path: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    false
}
#[test]
fn waiting_receipt_revalidated_before_native_launch() {
    let root = tempfile::tempdir().unwrap();
    let store = db_fixture(root.path());
    message(&store, "one", "fixture message", "user");
    let old = store
        .claim(
            S,
            &Prompt {
                text: "fixture message".into(),
                images: vec![],
            },
            true,
        )
        .unwrap();
    let state = store.state.clone();
    let transport = fixture_transport(root.path(), state.clone());
    let cancel = AtomicBool::new(false);
    let dispatch = AtomicBool::new(false);
    let lock = state
        .acquire(&cancel, Instant::now() + Duration::from_secs(1), true)
        .unwrap();
    let db = rusqlite::Connection::open(&store.database).unwrap();
    thread::scope(|scope| {
        let handle = scope.spawn(|| {
            transport.send(
                SendRequest {
                    cwd: root.path(),
                    receipt: &old,
                    images: &[],
                    suggest: false,
                    logical: true,
                    cancel: &cancel,
                    dispatch: &dispatch,
                },
                || {
                    store
                        .prepare_body(&old, true)
                        .map_err(|_| dots_acp::transport::Failure {
                            code: 41,
                            message: "stale",
                            may_have_sent: false,
                        })
                },
                |_| panic!("unexpected reply"),
            )
        });
        db.execute(
            "UPDATE orchestration_v2_projection_runs SET status='interrupted'",
            [],
        )
        .unwrap();
        drop(lock);
        assert_eq!(handle.join().unwrap().unwrap_err().code, 41);
    });
    assert!(!dispatch.load(Ordering::Acquire));
    assert!(!root.path().join("native-started.fixture").exists());
}
#[test]
fn replacement_during_draft_cannot_commit() {
    let root = tempfile::tempdir().unwrap();
    let store = db_fixture(root.path());
    message(&store, "one", "fixture message", "user");
    let old = store
        .claim(
            S,
            &Prompt {
                text: "fixture message".into(),
                images: vec![],
            },
            true,
        )
        .unwrap();
    let transport = fixture_transport(root.path(), store.state.clone());
    fs::write(root.path().join("barrier.fixture"), "").unwrap();
    let cancel = AtomicBool::new(false);
    let dispatch = AtomicBool::new(false);
    thread::scope(|scope| {
        let h = scope.spawn(|| {
            transport.send(
                SendRequest {
                    cwd: root.path(),
                    receipt: &old,
                    images: &[],
                    suggest: false,
                    logical: true,
                    cancel: &cancel,
                    dispatch: &dispatch,
                },
                || {
                    store
                        .prepare_body(&old, true)
                        .map_err(|_| dots_acp::transport::Failure {
                            code: 41,
                            message: "stale",
                            may_have_sent: false,
                        })
                },
                |_| panic!("unexpected reply"),
            )
        });
        assert!(wait_file(&root.path().join("draft-staged.fixture")));
        message(&store, "new", "latest replacement", "user");
        fs::write(root.path().join("continue.fixture"), "").unwrap();
        assert_eq!(h.join().unwrap().unwrap_err().code, 41);
    });
    assert!(!dispatch.load(Ordering::Acquire));
    assert!(!root.path().join("submitted.fixture").exists());
    assert!(store.state.read_active().is_none());
}
#[test]
fn blocked_large_paste_is_cancellable() {
    let root = tempfile::tempdir().unwrap();
    let state = State::open(root.path().join("state")).unwrap();
    let transport = fixture_transport(root.path(), state.clone());
    fs::write(root.path().join("stall.fixture"), "").unwrap();
    let mut receipt = receipt(&state.root, "R12345678", "END123456");
    receipt.body = "x".repeat(2 * 1024 * 1024);
    let cancel = Arc::new(AtomicBool::new(false));
    let other = cancel.clone();
    let dispatch = AtomicBool::new(false);
    let start = Instant::now();
    thread::scope(|scope| {
        scope.spawn(|| {
            assert!(wait_file(&root.path().join("native-started.fixture")));
            thread::sleep(Duration::from_millis(700));
            other.store(true, Ordering::Release);
        });
        let failure = transport
            .send(
                SendRequest {
                    cwd: root.path(),
                    receipt: &receipt,
                    images: &[],
                    suggest: false,
                    logical: true,
                    cancel: &cancel,
                    dispatch: &dispatch,
                },
                || Ok(receipt.body.clone()),
                |_| panic!("unexpected reply"),
            )
            .unwrap_err();
        assert!(!failure.may_have_sent);
    });
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(!dispatch.load(Ordering::Acquire));
    assert!(state.read_active().is_none());
}

#[test]
fn final_frame_spanning_visible_terminal_uses_retained_scrollback() {
    let root = tempfile::tempdir().unwrap();
    let state = State::open(root.path().join("state")).unwrap();
    let transport = fixture_transport(root.path(), state.clone());
    fs::write(root.path().join("long.fixture"), "").unwrap();
    let receipt = receipt(&state.root, "R12345678", "END123456");
    let cancel = AtomicBool::new(false);
    let dispatch = AtomicBool::new(false);
    let mut replies = vec![];
    transport
        .send(
            SendRequest {
                cwd: root.path(),
                receipt: &receipt,
                images: &[],
                suggest: false,
                logical: true,
                cancel: &cancel,
                dispatch: &dispatch,
            },
            || Ok(receipt.body.clone()),
            |p| {
                replies.push(p);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(replies[0].body.lines().count(), 250);
    assert!(replies[0].body.starts_with("line 0\n"));
    assert!(replies[0].body.ends_with("line 249"));
}

#[test]
fn dropped_paste_never_submits_even_if_footer_looks_ready() {
    let root = tempfile::tempdir().unwrap();
    let state = State::open(root.path().join("state")).unwrap();
    let transport = fixture_transport(root.path(), state.clone());
    fs::write(root.path().join("dropped-paste.fixture"), "").unwrap();
    let receipt = receipt(&state.root, "R12345678", "END123456");
    let cancel = AtomicBool::new(false);
    let dispatch = AtomicBool::new(false);
    let f = transport
        .send(
            SendRequest {
                cwd: root.path(),
                receipt: &receipt,
                images: &[],
                suggest: false,
                logical: true,
                cancel: &cancel,
                dispatch: &dispatch,
            },
            || Ok(receipt.body.clone()),
            |_| panic!("unexpected reply"),
        )
        .unwrap_err();
    assert_eq!(f.code, 50);
    assert!(!dispatch.load(Ordering::Acquire));
    assert!(!root.path().join("submitted.fixture").exists());
}
#[test]
fn long_context_requires_fresh_placeholder_and_unique_frame() {
    let root = tempfile::tempdir().unwrap();
    let state = State::open(root.path().join("state")).unwrap();
    let transport = fixture_transport(root.path(), state.clone());
    let mut r = receipt(&state.root, "R12345678", "END123456");
    r.body = format!("fixture message {}", "additional context ".repeat(100));
    let cancel = AtomicBool::new(false);
    let dispatch = AtomicBool::new(false);
    let mut replies = vec![];
    transport
        .send(
            SendRequest {
                cwd: root.path(),
                receipt: &r,
                images: &[],
                suggest: false,
                logical: true,
                cancel: &cancel,
                dispatch: &dispatch,
            },
            || Ok(r.body.clone()),
            |p| {
                replies.push(p);
                Ok(())
            },
        )
        .unwrap();
    assert!(dispatch.load(Ordering::Acquire));
    assert_eq!(replies[0].body, "fixture reply");
}

#[test]
fn startup_race_waits_and_reopens_once_in_same_process() {
    let root = tempfile::tempdir().unwrap();
    let state = State::open(root.path().join("state")).unwrap();
    let transport = fixture_transport(root.path(), state.clone());
    fs::write(root.path().join("startup-race.fixture"), "").unwrap();
    let r = receipt(&state.root, "R12345678", "END123456");
    let cancel = AtomicBool::new(false);
    let dispatch = AtomicBool::new(false);
    let mut replies = vec![];
    transport
        .send(
            SendRequest {
                cwd: root.path(),
                receipt: &r,
                images: &[],
                suggest: false,
                logical: true,
                cancel: &cancel,
                dispatch: &dispatch,
            },
            || Ok(r.body.clone()),
            |p| {
                replies.push(p);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(
        fs::read_to_string(root.path().join("launches.fixture")).unwrap(),
        "start\n"
    );
    assert!(!root.path().join("premature.fixture").exists());
    assert!(root.path().join("submitted.fixture").exists());
    assert!(dispatch.load(Ordering::Acquire));
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].body, "fixture reply");
    assert!(state.read_active().is_none());
}

#[test]
fn startup_warning_in_dot_history_or_after_retry_never_reopens_again() {
    for mode in ["history", "rejected_twice", "stale"] {
        let root = tempfile::tempdir().unwrap();
        let state = State::open(root.path().join("state")).unwrap();
        let transport = fixture_transport(root.path(), state.clone());
        fs::write(root.path().join("mode"), mode).unwrap();
        let r = receipt(&state.root, "R12345678", "END123456");
        let dispatch = AtomicBool::new(false);
        transport
            .send(
                SendRequest {
                    cwd: root.path(),
                    receipt: &r,
                    images: &[],
                    suggest: false,
                    logical: true,
                    cancel: &AtomicBool::new(false),
                    dispatch: &dispatch,
                },
                || Ok(r.body.clone()),
                |_| Ok(()),
            )
            .unwrap();
        assert!(!root.path().join("unexpected").exists(), "{mode}");
        assert!(dispatch.load(Ordering::Acquire));
    }
}

#[test]
fn stale_first_snapshot_reconnects_before_staging() {
    let root = tempfile::tempdir().unwrap();
    let state = State::open(root.path().join("state")).unwrap();
    let transport = fixture_transport(root.path(), state.clone());
    fs::write(root.path().join("stale-snapshot.fixture"), "").unwrap();
    let r = receipt(&state.root, "R12345678", "END123456");
    let cancel = AtomicBool::new(false);
    let dispatch = AtomicBool::new(false);
    let mut replies = vec![];
    transport
        .send(
            SendRequest {
                cwd: root.path(),
                receipt: &r,
                images: &[],
                suggest: false,
                logical: true,
                cancel: &cancel,
                dispatch: &dispatch,
            },
            || Ok(r.body.clone()),
            |p| {
                replies.push(p);
                Ok(())
            },
        )
        .unwrap();
    assert!(root.path().join("stale-opened.fixture").exists());
    assert!(!root.path().join("unexpected-stale-input.fixture").exists());
    assert!(root.path().join("submitted.fixture").exists());
    assert!(dispatch.load(Ordering::Acquire));
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].body, "fixture reply");
    assert!(state.read_active().is_none());
}

#[test]
fn cancellation_during_stale_snapshot_never_reconnects_or_submits() {
    let root = tempfile::tempdir().unwrap();
    let state = State::open(root.path().join("state")).unwrap();
    let transport = fixture_transport(root.path(), state.clone());
    fs::write(root.path().join("stale-snapshot.fixture"), "").unwrap();
    let r = receipt(&state.root, "R12345678", "END123456");
    let cancel = AtomicBool::new(false);
    let dispatch = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            assert!(wait_file(&root.path().join("stale-opened.fixture")));
            cancel.store(true, Ordering::Release);
        });
        let failure = transport
            .send(
                SendRequest {
                    cwd: root.path(),
                    receipt: &r,
                    images: &[],
                    suggest: false,
                    logical: true,
                    cancel: &cancel,
                    dispatch: &dispatch,
                },
                || Ok(r.body.clone()),
                |_| panic!("unexpected reply"),
            )
            .unwrap_err();
        assert_eq!(failure.code, 41);
    });
    assert!(!root.path().join("native-started.fixture").exists());
    assert!(!root.path().join("unexpected-stale-input.fixture").exists());
    assert!(!root.path().join("submitted.fixture").exists());
    assert!(!dispatch.load(Ordering::Acquire));
    assert!(state.read_active().is_none());
}

#[test]
fn image_labels_must_survive_final_text_paste() {
    for drop_image in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let state = State::open(root.path().join("state")).unwrap();
        let transport = fixture_transport(root.path(), state.clone());
        fs::write(root.path().join("two-images.fixture"), "").unwrap();
        if drop_image {
            fs::write(root.path().join("image-drop.fixture"), "").unwrap();
        }
        let paths = [root.path().join("0.png"), root.path().join("1.png")];
        for path in &paths {
            fs::write(path, b"\x89PNG\r\n\x1a\n").unwrap();
        }
        let r = receipt(&state.root, "R12345678", "END123456");
        let cancel = AtomicBool::new(false);
        let dispatch = AtomicBool::new(false);
        let mut replies = vec![];
        let result = transport.send(
            SendRequest {
                cwd: root.path(),
                receipt: &r,
                images: &paths,
                suggest: false,
                logical: true,
                cancel: &cancel,
                dispatch: &dispatch,
            },
            // The literal text cannot substitute for the missing native chip.
            || Ok("fixture message mentions [Image #1]".into()),
            |p| {
                replies.push(p);
                Ok(())
            },
        );
        assert_eq!(result.is_ok(), !drop_image);
        assert_eq!(dispatch.load(Ordering::Acquire), !drop_image);
        assert_eq!(root.path().join("submitted.fixture").exists(), !drop_image);
        assert_eq!(replies.len(), if drop_image { 0 } else { 1 });
        assert!(state.read_active().is_none());
    }
}

#[test]
fn recovery_snapshot_conflict_never_accepts_final() {
    let root = tempfile::tempdir().unwrap();
    let cli = root.path().join("fixture-cli");
    let fixture = r#"#!/usr/bin/env python3
import os,tty,time
tty.setraw(0)
def show(t):os.write(1,b"\x1b[2J\x1b[H"+t.encode())
def recv(end):
 x=b""
 while not x.endswith(end):
  c=os.read(0,1)
  if not c:raise EOFError
  x+=c
 return x
show("model: fixture\r\ndirectory: .\r\n────────\r\n› Ask Codex to do anything\r\n────────\r\n? for shortcuts");assert recv(b"/dot")==b"/dot";show("model: fixture\r\ndirectory: .\r\n› /dot  open your Dot conversation\r\n────────\r\n› /dot\r\n────────");assert recv(b"\r")==b"\r"
def frame(n,status,body):return "\r\n".join(["R12345678","DOTS-SESSION "+"a"*32,f"DOTS-PART {n} {status}",body,"END123456"])
if not os.path.exists("first.fixture"):
 open("first.fixture","x").close();show(frame(1,"MORE","ORIGINAL"));time.sleep(.5);raise SystemExit(0)
show(frame(1,"MORE","CONFLICTING")+"\r\n"+frame(2,"FINAL","FINAL"));time.sleep(10)
"#;
    fs::write(&cli, fixture).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let state = State::open(root.path().join("state")).unwrap();
    let r = receipt(&state.root, "R12345678", "END123456");
    state.mark_active(r.correlation.as_ref().unwrap()).unwrap();
    let transport = NativeTransport {
        cli,
        state: state.clone(),
        isolated_profile: None,
    };
    let failure = transport
        .readback(root.path(), &r, &AtomicBool::new(false))
        .unwrap_err();
    assert!(failure
        .message
        .contains("Conflicting native reply fragments"));
    assert_eq!(state.read_active(), r.correlation);
}

#[test]
fn readback_paginates_only_confirmed_transcript_and_never_submits() {
    let root = tempfile::tempdir().unwrap();
    let cli = root.path().join("fixture-cli");
    let fixture = r#"#!/usr/bin/env python3
import os,tty,time
tty.setraw(0)
def show(t):os.write(1,b"\x1b[2J\x1b[H"+t.encode())
def recv(end):
 x=b""
 while not x.endswith(end):
  c=os.read(0,1)
  if not c:raise EOFError
  x+=c
 return x
show("model: fixture\r\ndirectory: .\r\n────────\r\n› Ask Codex to do anything\r\n────────\r\n? for shortcuts");assert recv(b"/dot")==b"/dot";show("model: fixture\r\ndirectory: .\r\n› /dot  open your Dot conversation\r\n────────\r\n› /dot\r\n────────");assert recv(b"\r")==b"\r"
if not os.path.exists("first.fixture"):
 open("first.fixture","x").close();time.sleep(.3);raise SystemExit(0)
show("Dot · idle · ⌃/ to switch · ⌃c to close")
assert recv(b"\x14")==b"\x14"
def frame(n,status,body):return "\r\n".join(["R12345678","DOTS-SESSION "+"a"*32,f"DOTS-PART {n} {status}",body,"END123456"])
show("/ T R A N S C R I P T\r\n"+frame(3,"FINAL","THREE"))
assert recv(b"\x15")==b"\x15"
show("/ T R A N S C R I P T\r\n"+frame(2,"MORE","TWO")+"\r\n"+frame(3,"FINAL","THREE"))
assert recv(b"\x15")==b"\x15"
show("/ T R A N S C R I P T\r\n"+frame(1,"MORE","ONE")+"\r\n"+frame(2,"MORE","TWO"))
open("paged.fixture","x").close()
time.sleep(10)
"#;
    fs::write(&cli, fixture).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let state = State::open(root.path().join("state")).unwrap();
    let r = receipt(&state.root, "R12345678", "END123456");
    state.mark_active(r.correlation.as_ref().unwrap()).unwrap();
    let transport = NativeTransport {
        cli,
        state: state.clone(),
        isolated_profile: None,
    };
    let parts = transport
        .readback(root.path(), &r, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(
        parts.iter().map(|p| p.body.as_str()).collect::<Vec<_>>(),
        vec!["ONE", "TWO", "THREE"]
    );
    assert!(parts[2].final_part);
    assert_eq!(state.read_active(), r.correlation);
    assert!(root.path().join("paged.fixture").exists());
}

const FAULT_FIXTURE: &str = r#"#!/usr/bin/env python3
import os,time,tty,re
tty.setraw(0)
mode=open("fault.fixture").read()
def show(text):os.write(1,b"\x1b[2J\x1b[H"+text.encode())
def recv(end):
 x=b""
 while not x.endswith(end):
  c=os.read(0,1)
  if not c:raise EOFError
  x+=c
 return x
open("launches.fixture","a").write("launch\n")
if mode.startswith("pre:"):
 show("Error: "+mode[4:]);time.sleep(10);raise SystemExit(0)
show("model: fixture\r\ndirectory: .\r\n────────\r\n› Ask Codex to do anything\r\n────────\r\n? for shortcuts");assert recv(b"/dot")==b"/dot";show("model: fixture\r\ndirectory: .\r\n› /dot  open your Dot conversation\r\n────────\r\n› /dot\r\n────────");assert recv(b"\r")==b"\r"
if mode.startswith("room:"):
 show("Error: "+mode[5:]);time.sleep(10);raise SystemExit(0)
def ready(status):return "? for shortcuts · Dot · "+status+" · ⌃/ to switch · ⌃c to close"
show(("Error: HTTP 403 Forbidden\r\n" if mode=="stale_error_then_final" else "")+ready("idle"))
draft=recv(b"\x1b[201~")[6:-6].decode()
head=re.search(r"\n(R[0-9a-f]{8})\n",draft)[1]
tail=re.search(r"\n(END[0-9a-f]{6})\n",draft)[1]
sid=re.search(r"\nDOTS-SESSION ([0-9a-f]{32})\n",draft)[1]
# A populated native editor no longer advertises the empty-input shortcut.
show(draft.replace("\n","\r\n")+"\r\nDot · idle · ⌃/ to switch · ⌃c to close")
assert recv(b"\r")==b"\r"
open("submitted.fixture","a").write("submit\n")
def frame(n,status,body):return "\r\n".join([head,"DOTS-SESSION "+sid,f"DOTS-PART {n} {status}",body,tail])
if mode.startswith("post:"):
 show("■ "+mode[5:]+". Your message is back in the composer.\r\n"+ready("idle"))
elif mode=="idle":
 show(ready("idle"))
elif mode=="unknown":
 show("No transport status available")
elif mode=="working":
 show(ready("working"))
elif mode in ("working_then_final","stale_error_then_final"):
 show(ready("working"));time.sleep(1.2);show(frame(1,"FINAL","DONE"))
elif mode=="model_error_text":
 show(frame(1,"MORE","■ Delivery unconfirmed. Your message is back in the composer.")+"\r\n"+ready("working"))
 time.sleep(.4);show(frame(2,"FINAL","DONE"))
elif mode=="disconnect":
 raise SystemExit(0)
time.sleep(10)
"#;

#[test]
fn native_faults_and_hangs_preserve_the_submit_boundary() {
    use dots_acp::transport::TransportPolicy;
    let cases = [
        ("pre:HTTP 401 Unauthorized", 61, false),
        ("pre:HTTP 403 Forbidden", 62, false),
        ("pre:insufficient_quota", 63, false),
        ("pre:HTTP 429", 64, false),
        ("room:HTTP 403 Forbidden", 62, false),
        ("room:Not logged in", 61, false),
        ("post:Delivery unconfirmed", 65, true),
        ("post:HTTP 403 Forbidden", 62, true),
        ("post:credit balance exhausted", 63, true),
        ("idle", 45, true),
        ("unknown", 45, true),
        ("working", 45, true),
        ("disconnect", 45, true),
    ];
    for (mode, code, submitted) in cases {
        let root = tempfile::tempdir().unwrap();
        let cli = root.path().join("fixture-cli");
        fs::write(&cli, FAULT_FIXTURE).unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(root.path().join("fault.fixture"), mode).unwrap();
        let state = State::open(root.path().join("state")).unwrap();
        let r = receipt(&state.root, "R12345678", "END123456");
        let t = NativeTransport {
            cli,
            state: state.clone(),
            isolated_profile: None,
        };
        let dispatch = AtomicBool::new(false);
        let cancel = AtomicBool::new(false);
        let start = Instant::now();
        let failure = t
            .send_with_policy(
                SendRequest {
                    cwd: root.path(),
                    receipt: &r,
                    images: &[],
                    suggest: false,
                    logical: true,
                    cancel: &cancel,
                    dispatch: &dispatch,
                },
                || Ok("fixture message".into()),
                |_| panic!("unexpected reply"),
                TransportPolicy {
                    hard_limit: Duration::from_secs(2),
                    idle_without_final: Duration::from_millis(500),
                    unknown_without_progress: Duration::from_millis(500),
                },
            )
            .unwrap_err();
        assert_eq!(failure.code, code, "{mode}: {}", failure.message);
        assert_eq!(failure.may_have_sent, submitted, "{mode}");
        assert_eq!(dispatch.load(Ordering::Acquire), submitted, "{mode}");
        assert_eq!(state.read_active().is_some(), submitted, "{mode}");
        assert_eq!(
            root.path().join("submitted.fixture").exists(),
            submitted,
            "{mode}"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("launches.fixture")).unwrap(),
            "launch\n",
            "{mode}"
        );
        assert!(start.elapsed() < Duration::from_secs(10), "{mode}");
    }
}

#[test]
fn known_working_turn_and_model_error_text_do_not_trigger_false_stop() {
    use dots_acp::transport::TransportPolicy;
    for mode in [
        "working_then_final",
        "model_error_text",
        "stale_error_then_final",
    ] {
        let root = tempfile::tempdir().unwrap();
        let cli = root.path().join("fixture-cli");
        fs::write(&cli, FAULT_FIXTURE).unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(root.path().join("fault.fixture"), mode).unwrap();
        let state = State::open(root.path().join("state")).unwrap();
        let r = receipt(&state.root, "R12345678", "END123456");
        let t = NativeTransport {
            cli,
            state: state.clone(),
            isolated_profile: None,
        };
        let cancel = AtomicBool::new(false);
        let dispatch = AtomicBool::new(false);
        let mut replies = Vec::new();
        t.send_with_policy(
            SendRequest {
                cwd: root.path(),
                receipt: &r,
                images: &[],
                suggest: false,
                logical: true,
                cancel: &cancel,
                dispatch: &dispatch,
            },
            || Ok("fixture message".into()),
            |p| {
                replies.push(p);
                Ok(())
            },
            TransportPolicy {
                hard_limit: Duration::from_secs(4),
                idle_without_final: Duration::from_millis(500),
                unknown_without_progress: Duration::from_millis(500),
            },
        )
        .unwrap();
        assert_eq!(replies.last().unwrap().body, "DONE");
        assert!(state.read_active().is_none());
        assert_eq!(
            fs::read_to_string(root.path().join("submitted.fixture")).unwrap(),
            "submit\n"
        );
    }
}

#[test]
fn quoted_restored_draft_banner_in_folded_user_prompt_does_not_abort_turn() {
    let root = tempfile::tempdir().unwrap();
    let cli = root.path().join("fixture-cli");
    let fixture = r#"#!/usr/bin/env python3
import os,re,time,tty
tty.setraw(0)
def show(t):os.write(1,b"\x1b[2J\x1b[H"+t.encode())
def recv(end):
 x=b""
 while not x.endswith(end):
  c=os.read(0,1)
  if not c:raise EOFError
  x+=c
 return x
ready="? for shortcuts · Dot · idle · ⌃/ to switch · ⌃c to close"
show("model: fixture\r\ndirectory: .\r\n────────\r\n› Ask Codex to do anything\r\n────────\r\n? for shortcuts");assert recv(b"/dot")==b"/dot";show("model: fixture\r\ndirectory: .\r\n› /dot  open your Dot conversation\r\n────────\r\n› /dot\r\n────────");assert recv(b"\r")==b"\r"
show(ready)
body=recv(b"\x1b[201~")[6:-6].decode()
placeholder=f"[Pasted Content {len(body)} chars]"
show(placeholder+"\r\nDot · idle · ⌃/ to switch · ⌃c to close")
frame=recv(b"\x1b[201~")[6:-6].decode()
head=re.search(r"\n(R[0-9a-f]{8})\n",frame)[1]
tail=re.search(r"\n(END[0-9a-f]{6})\n",frame)[1]
sid=re.search(r"\nDOTS-SESSION ([0-9a-f]{32})\n",frame)[1]
show(placeholder+"\r\n"+frame.replace("\n","\r\n")+"\r\nDot · idle · ⌃/ to switch · ⌃c to close")
assert recv(b"\r")==b"\r"
# Native CLI expands the submitted >1000-char user message into transcript.
show(body.replace("\n","\r\n")+"\r\nDot · working · ⌃/ to switch · ⌃c to close")
time.sleep(0.4)
show(body.replace("\n","\r\n")+"\r\n"+"\r\n".join([head,"DOTS-SESSION "+sid,"DOTS-PART 1 FINAL","QUOTED-OK",tail]))
time.sleep(10)
"#;
    fs::write(&cli, fixture).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let state = State::open(root.path().join("state")).unwrap();
    let mut r = receipt(&state.root, "R12345678", "END123456");
    r.body = format!(
        "Why did I see this error earlier?\n■ Delivery unconfirmed. Your message is back in the composer.\n{}",
        "context line ".repeat(90)
    );
    let t = NativeTransport {
        cli,
        state: state.clone(),
        isolated_profile: None,
    };
    let mut replies = Vec::new();
    t.send(
        SendRequest {
            cwd: root.path(),
            receipt: &r,
            images: &[],
            suggest: false,
            logical: true,
            cancel: &AtomicBool::new(false),
            dispatch: &AtomicBool::new(false),
        },
        || Ok(r.body.clone()),
        |p| {
            replies.push(p);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].body, "QUOTED-OK");
    assert!(state.read_active().is_none());
}

#[test]
fn lock_wait_honors_configured_turn_timeout() {
    use dots_acp::transport::TransportPolicy;
    let root = tempfile::tempdir().unwrap();
    let state = State::open(root.path().join("state")).unwrap();
    let cancel = AtomicBool::new(false);
    let _lock = state.acquire(&cancel, Instant::now(), false).unwrap();
    let t = NativeTransport {
        cli: root.path().join("must-not-launch"),
        state: state.clone(),
        isolated_profile: None,
    };
    let r = receipt(&state.root, "R12345678", "END123456");
    let start = Instant::now();
    let failure = t
        .send_with_policy(
            SendRequest {
                cwd: root.path(),
                receipt: &r,
                images: &[],
                suggest: false,
                logical: true,
                cancel: &cancel,
                dispatch: &AtomicBool::new(false),
            },
            || Ok("fixture message".into()),
            |_| panic!("unexpected reply"),
            TransportPolicy {
                hard_limit: Duration::from_millis(300),
                idle_without_final: Duration::from_millis(500),
                unknown_without_progress: Duration::from_millis(500),
            },
        )
        .unwrap_err();
    assert_eq!(failure.code, 52);
    assert!(!failure.may_have_sent);
    assert!(start.elapsed() < Duration::from_secs(2));
}

// A full terminal repaint can replace the warning before the coding thread
// finishes, or bring in history before a Dot footer. Record every extra byte.
const ENTRY_RECOVERY: &str = r#"#!/usr/bin/env python3
import os, select, time, tty
tty.setraw(0)
mode=open("mode").read()
open("launches","a").write("opened\n")
def show(s):
    os.write(1,b"\x1b[2J\x1b[H"+s.encode())
def expect(expected):
    for b in expected:
        assert os.read(0,1)==bytes([b])
def quiet(timeout):
    if select.select([0],[],[],timeout)[0]:
        b=os.read(0,1024)
        if b: open("unexpected","ab").write(b)
warning="• Wait for the coding thread to start, then use /dot."
coding="model: fixture\r\ndirectory: .\r\n────────\r\n› Ask Codex to do anything\r\n────────\r\n? for shortcuts"
picker="model: fixture\r\ndirectory: .\r\n› /dot  open your Dot conversation\r\n────────\r\n› /dot\r\n────────"
def frame(text,part="1 FINAL"):
    return "R12345678\r\nDOTS-SESSION "+"a"*32+"\r\nDOTS-PART "+part+"\r\n"+text+"\r\nEND123456"
show(coding)
expect(b"/dot")
show(picker)
expect(b"\r")
quote=warning+"\r\nopen your Dot conversation\r\n"+coding
if mode=="quoted":
    show(frame(quote))
    quiet(1.2)
elif mode=="partial":
    show(frame(quote,"1 MORE"))
    quiet(1.2)
    show(frame("done","2 FINAL"))
elif mode in ("entered","ambiguous","unrelated"):
    show({"entered":"Summoning your Dot…","ambiguous":"Loading...","unrelated":frame("other").replace("R12345678","R22222222")}[mode])
    time.sleep(.7)
    show(warning+"\r\n"+coding)
    quiet(.9)
    show(frame("done"))
elif mode=="stale":
    show(quote)
    quiet(1.1)
    show(frame("done"))
else:
    if mode=="native":
        os.write(1,b"\x1b[1;1r\x1b[1;1H\r\n\x1b[39;49m\x1b[K"+warning.encode()[:12])
        time.sleep(.02)
        os.write(1,warning.encode()[12:]+b"\x1b[39m\x1b[49m\x1b[0m\x1b[r")
        show(coding)
    else:
        show(warning+"\r\n? for shortcuts")
        quiet(.8)
        show(coding)
    if not select.select([0],[],[],1.7)[0]:raise SystemExit(1)
    expect(b"/dot")
    if mode=="late_reply":
        show(frame(quote))
        quiet(.85)
    else:
        if mode in ("draft","multiline"):
            show("model: fixture\r\ndirectory: .\r\n› /dot  open your Dot conversation\r\n────────\r\n› /dot"+(" extra text" if mode=="draft" else "\r\nextra text")+"\r\n────────")
            quiet(.85)
        else:
            show(picker)
            expect(b"\r")
        show(frame("done"))
quiet(1.2)
"#;

fn check_entry_recovery(mode: &str) {
    let root = tempfile::tempdir().unwrap();
    let state = State::open(root.path().join("state")).unwrap();
    let cli = root.path().join("fixture-cli");
    fs::write(&cli, ENTRY_RECOVERY).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(root.path().join("mode"), mode).unwrap();
    let r = receipt(&state.root, "R12345678", "END123456");
    let transport = NativeTransport {
        cli,
        state,
        isolated_profile: None,
    };
    let parts = transport
        .readback(root.path(), &r, &AtomicBool::new(false))
        .unwrap();
    assert!(
        !root.path().join("unexpected").exists(),
        "{mode}: unexpected PTY input"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("launches")).unwrap(),
        "opened\n",
        "{mode}"
    );
    assert_eq!(parts.len(), if mode == "partial" { 2 } else { 1 }, "{mode}");
    assert!(parts.last().unwrap().final_part);
    if matches!(mode, "quoted" | "partial" | "late_reply") {
        assert!(parts[0].body.contains("Wait for the coding thread"));
    } else {
        assert_eq!(parts[0].body, "done");
    }
}

#[test]
fn entry_recovery_captures_history_before_retry() {
    for mode in ["quoted", "partial", "late_reply"] {
        check_entry_recovery(mode);
    }
}

#[test]
fn entry_recovery_cancels_retry_on_room_or_ambiguous_transition() {
    for mode in ["entered", "ambiguous", "unrelated", "stale"] {
        check_entry_recovery(mode);
    }
}

#[test]
fn entry_recovery_requires_fresh_picker_and_exact_draft() {
    check_entry_recovery("multiline");
    check_entry_recovery("draft");
}

#[test]
fn entry_recovery_keeps_rejection_through_redraw() {
    for mode in ["transition", "native"] {
        check_entry_recovery(mode);
    }
}
