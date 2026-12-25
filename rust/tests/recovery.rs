//! End-to-end receipt recovery through the NativeEngine, without native submission.
mod common;
use common::{db_fixture, message, S};
use dots_acp::{
    engine::{Backend, Execution, NativeEngine},
    framing::Part,
    prompt::Prompt,
    receipt,
    transport::NativeTransport,
};
use std::sync::atomic::{AtomicBool, Ordering};
fn prompt(s: &str) -> Prompt {
    Prompt {
        text: s.into(),
        images: vec![],
    }
}
fn recover_saved(parts: &[(u16, bool, &str)]) -> String {
    let root = tempfile::tempdir().unwrap();
    let store = db_fixture(root.path());
    message(&store, "one", "original work", "user");
    let original = store.claim(S, &prompt("original work"), true).unwrap();
    for (i, final_part, body) in parts {
        receipt::record(
            &original,
            &Part {
                index: Some(*i),
                final_part: *final_part,
                body: (*body).into(),
            },
        )
        .unwrap();
    }
    message(&store, "two", "dots recover", "user");
    let engine = NativeEngine {
        transport: NativeTransport {
            cli: root.path().join("must-not-launch"),
            state: store.state.clone(),
            isolated_profile: None,
        },
        store,
        auth: None,
        t3_compat: true,
    };
    let cancel = AtomicBool::new(false);
    let dispatch = AtomicBool::new(false);
    let mut replies = vec![];
    engine
        .execute(
            Execution {
                session: S,
                cwd: root.path(),
                prompt: prompt("dots recover"),
                logical: true,
                suggest: false,
                cancel: &cancel,
                dispatch: &dispatch,
            },
            &mut |p| replies.push(p),
        )
        .unwrap();
    assert!(!dispatch.load(Ordering::Acquire));
    assert_eq!(replies.len(), 1);
    replies.remove(0).body
}
#[test]
fn explicit_recovery_preserves_all_received_parts_in_order() {
    let reply = recover_saved(&[
        (1, false, "FIRST-RECEIPT"),
        (2, false, "SECOND-RECEIPT"),
        (3, true, "FINAL-RECEIPT"),
    ]);
    assert!(
        reply.contains("FIRST-RECEIPT\n\nSECOND-RECEIPT\n\nFINAL-RECEIPT"),
        "{reply}"
    );
}
#[test]
fn explicit_recovery_identifies_missing_intermediate_parts() {
    let reply = recover_saved(&[(1, false, "FIRST-RECEIPT"), (3, true, "FINAL-RECEIPT")]);
    assert!(reply.contains("FIRST-RECEIPT"));
    assert!(reply.contains("Missing reply part 2"));
    assert!(reply.contains("FINAL-RECEIPT"));
}

const DISCONNECT_FIXTURE: &str = r#"#!/usr/bin/env python3
import os, re, tty, time
tty.setraw(0)
def show(text):os.write(1,b"\x1b[2J\x1b[H"+text.encode())
def receive(end):
 d=b""
 while not d.endswith(end):
  c=os.read(0,1)
  if not c:raise EOFError()
  d+=c
 return d
show("model: fixture\r\ndirectory: .\r\n────────\r\n› Ask Codex to do anything\r\n────────\r\n? for shortcuts")
assert receive(b"/dot")==b"/dot"
show("model: fixture\r\ndirectory: .\r\n› /dot  open your Dot conversation\r\n────────\r\n› /dot\r\n────────")
assert receive(b"\r")==b"\r"
if os.path.exists("submitted.fixture"):
 head,tail,sid=open("submitted.fixture").read().splitlines()
 final=3 if os.path.exists("gap.fixture") else 2
 middle=[head,"T3-SESSION "+sid,"T3-PART 2 MORE","LATE-SECOND",tail] if os.path.exists("filled.fixture") else []
 show("\r\n".join([head,"T3-SESSION "+sid,"T3-PART 1 MORE","FIRST-PROGRESS",tail,*middle,head,"T3-SESSION "+sid,f"T3-PART {final} FINAL","FINAL-RESULT",tail]))
 # Readback must never submit another request.
 time.sleep(10)
 raise SystemExit(0)
footer="Dot · idle · ⌃/ to switch · ⌃c to close"
show("? for shortcuts · "+footer)
frame=receive(b"\x1b[201~")[6:-6].decode()
head=re.search(r"\n(R[0-9a-f]{8})\n",frame)[1]
tail=re.search(r"\n(END[0-9a-f]{6})\n",frame)[1]
sid=re.search(r"\nDOTS-SESSION ([0-9a-f]{32})\n",frame)[1]
show(frame.replace("\n","\r\n")+"\r\n"+footer)
assert receive(b"\r")==b"\r"
with open("submitted.fixture","x") as f:f.write("\n".join([head,tail,sid]))
show("\r\n".join([head,"T3-SESSION "+sid,"T3-PART 1 MORE","FIRST-PROGRESS",tail]))
time.sleep(0.5)
# Transport disappears after a real local submit and one progress fragment.
"#;

#[test]
fn automatic_recovery_only_emits_missing_suffix_and_refuses_gaps() {
    use std::{fs, os::unix::fs::PermissionsExt};
    for gap in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let cli = root.path().join("fixture-cli");
        fs::write(&cli, DISCONNECT_FIXTURE).unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        if gap {
            fs::write(root.path().join("gap.fixture"), "").unwrap();
        }
        let store = db_fixture(root.path());
        message(&store, "one", "original work", "user");
        let engine = NativeEngine {
            transport: NativeTransport {
                cli,
                state: store.state.clone(),
                isolated_profile: None,
            },
            store,
            auth: None,
            t3_compat: true,
        };
        let cancel = AtomicBool::new(false);
        let dispatch = AtomicBool::new(false);
        let mut replies = vec![];
        let result = engine.execute(
            Execution {
                session: S,
                cwd: root.path(),
                prompt: prompt("original work"),
                logical: true,
                suggest: false,
                cancel: &cancel,
                dispatch: &dispatch,
            },
            &mut |p| replies.push(p.body),
        );
        assert!(dispatch.load(Ordering::Acquire));
        assert_eq!(result.is_ok(), !gap);
        assert_eq!(
            replies,
            if gap {
                vec!["FIRST-PROGRESS"]
            } else {
                vec!["FIRST-PROGRESS", "FINAL-RESULT"]
            }
        );
        assert!(root.path().join("submitted.fixture").exists());
        if gap {
            assert!(
                engine.store.state.read_active().is_some(),
                "Missing part 2, yet active marker removed"
            );
            message(&engine.store, "two", "dots recover", "user");
            let mut recovered = vec![];
            engine
                .execute(
                    Execution {
                        session: S,
                        cwd: root.path(),
                        prompt: prompt("dots recover"),
                        logical: true,
                        suggest: false,
                        cancel: &cancel,
                        dispatch: &AtomicBool::new(false),
                    },
                    &mut |p| recovered.push(p.body),
                )
                .unwrap();
            assert!(recovered[0].contains("Missing reply part 2"));
            assert!(recovered[0].contains("FINAL-RESULT"));
            assert!(engine.store.state.read_active().is_some());
            fs::write(root.path().join("filled.fixture"), "").unwrap();
            message(&engine.store, "three", "dots recover", "user");
            let dispatched = AtomicBool::new(false);
            recovered.clear();
            engine
                .execute(
                    Execution {
                        session: S,
                        cwd: root.path(),
                        prompt: prompt("dots recover"),
                        logical: true,
                        suggest: false,
                        cancel: &cancel,
                        dispatch: &dispatched,
                    },
                    &mut |p| recovered.push(p.body),
                )
                .unwrap();
            assert!(!dispatched.load(Ordering::Acquire));
            assert_eq!(recovered.len(), 1);
            assert!(
                recovered[0].contains("FIRST-PROGRESS\n\nLATE-SECOND\n\nFINAL-RESULT"),
                "{recovered:?}"
            );
            assert!(engine.store.state.read_active().is_none());
            assert!(!engine.unresolved_delivery(S));
        }
    }
}

#[test]
fn recovered_batch_is_atomic_across_existing_journal_evidence() {
    let root = tempfile::tempdir().unwrap();
    let store = db_fixture(root.path());
    message(&store, "one", "original work", "user");
    let r = store.claim(S, &prompt("original work"), true).unwrap();
    let part = |i, final_part, body: &str| Part {
        index: Some(i),
        final_part,
        body: body.into(),
    };
    receipt::record(&r, &part(2, false, "ORIGINAL")).unwrap();
    assert!(receipt::record_batch(
        &r,
        &[
            part(1, false, "NEW"),
            part(2, false, "CONFLICT"),
            part(3, true, "FINAL")
        ]
    )
    .is_err());
    let (_, saved) = receipt::recover(&r, true).unwrap().unwrap();
    assert_eq!(saved, vec![part(2, false, "ORIGINAL")]);
    assert!(receipt::record_batch(
        &r,
        &[
            part(1, false, "FIRST"),
            part(2, false, "ORIGINAL"),
            part(3, true, "FINAL")
        ]
    )
    .unwrap());
    assert!(receipt::record_batch(&r, &[part(4, false, "LATE")]).is_err());
    assert!(receipt::record_batch(&r, &[part(4, true, "SECOND FINAL")]).is_err());
    let (_, saved) = receipt::recover(&r, true).unwrap().unwrap();
    assert_eq!(
        saved,
        vec![
            part(1, false, "FIRST"),
            part(2, false, "ORIGINAL"),
            part(3, true, "FINAL")
        ]
    );
}

#[test]
fn recovered_final_is_not_acknowledged_when_journal_contradicts_native() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let root = tempfile::tempdir().unwrap();
    let cli = root.path().join("fixture-cli");
    fs::write(&cli, DISCONNECT_FIXTURE).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let store = db_fixture(root.path());
    message(&store, "one", "original work", "user");
    let original = store.claim(S, &prompt("original work"), true).unwrap();
    let c = original.correlation.as_ref().unwrap();
    store.state.mark_active(c).unwrap();
    // The native fixture follows this correlation, but its first part differs
    // from the previously persisted response.
    fs::write(
        root.path().join("submitted.fixture"),
        format!("{}\n{}\n{}", c.head, c.tail, S),
    )
    .unwrap();
    receipt::record(
        &original,
        &Part {
            index: Some(1),
            final_part: false,
            body: "PERSISTED-ORIGINAL".into(),
        },
    )
    .unwrap();
    message(&store, "two", "dots recover", "user");
    let engine = NativeEngine {
        transport: NativeTransport {
            cli,
            state: store.state.clone(),
            isolated_profile: None,
        },
        store,
        auth: None,
        t3_compat: true,
    };
    let mut replies = Vec::new();
    let outcome = engine.execute(
        Execution {
            session: S,
            cwd: root.path(),
            prompt: prompt("dots recover"),
            logical: true,
            suggest: false,
            cancel: &AtomicBool::new(false),
            dispatch: &AtomicBool::new(false),
        },
        &mut |part| replies.push(part),
    );
    assert!(outcome.is_err());
    assert!(replies.is_empty());
    assert_eq!(engine.store.state.read_active(), original.correlation);
    let (_, saved) = receipt::recover(&original, true).unwrap().unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].body, "PERSISTED-ORIGINAL");
}

#[test]
fn committed_final_reconciles_only_its_own_stale_marker() {
    use dots_acp::framing::Correlation;
    for same in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let store = db_fixture(root.path());
        message(&store, "one", "original work", "user");
        let original = store.claim(S, &prompt("original work"), true).unwrap();
        receipt::record(
            &original,
            &Part {
                index: Some(1),
                final_part: true,
                body: "COMMITTED".into(),
            },
        )
        .unwrap();
        let marker = if same {
            original.correlation.clone().unwrap()
        } else {
            Correlation::random()
        };
        store.state.mark_active(&marker).unwrap();
        message(&store, "two", "dots recover", "user");
        let engine = NativeEngine {
            transport: NativeTransport {
                cli: root.path().join("must-not-launch"),
                state: store.state.clone(),
                isolated_profile: None,
            },
            store,
            auth: None,
            t3_compat: true,
        };
        let mut replies = Vec::new();
        engine
            .execute(
                Execution {
                    session: S,
                    cwd: root.path(),
                    prompt: prompt("dots recover"),
                    logical: true,
                    suggest: false,
                    cancel: &AtomicBool::new(false),
                    dispatch: &AtomicBool::new(false),
                },
                &mut |part| replies.push(part),
            )
            .unwrap();
        assert!(replies[0].body.contains("COMMITTED"));
        assert_eq!(
            engine.store.state.read_active(),
            if same { None } else { Some(marker) }
        );
    }
}

#[test]
fn exact_64000_byte_reply_recovers_cleanly() {
    let single = "a".repeat(dots_acp::framing::MAX_REPLY_BYTES);
    let recovered = recover_saved(&[(1, true, &single)]);
    assert!(recovered.contains(&single));
    let first = "b".repeat(30_000);
    let second = "c".repeat(33_998); // 30_000 + 2 ("\n\n") + 33_998 = 64_000
    let recovered_multi = recover_saved(&[(1, false, &first), (2, true, &second)]);
    assert!(recovered_multi.contains(&first));
    assert!(recovered_multi.contains(&second));
}

#[test]
fn recovery_reports_busy_terminal_instead_of_false_unknown() {
    let root = tempfile::tempdir().unwrap();
    let store = db_fixture(root.path());
    message(&store, "one", "original work", "user");
    let _original = store.claim(S, &prompt("original work"), true).unwrap();
    message(&store, "two", "dots recover", "user");
    let cancel = AtomicBool::new(false);
    let _lock = store
        .state
        .acquire(&cancel, std::time::Instant::now(), false)
        .unwrap();
    let engine = NativeEngine {
        transport: NativeTransport {
            cli: root.path().join("must-not-launch"),
            state: store.state.clone(),
            isolated_profile: None,
        },
        store,
        auth: None,
        t3_compat: true,
    };
    let cancel_req = AtomicBool::new(false);
    let err = engine
        .execute(
            Execution {
                session: S,
                cwd: root.path(),
                prompt: prompt("dots recover"),
                logical: true,
                suggest: false,
                cancel: &cancel_req,
                dispatch: &AtomicBool::new(false),
            },
            &mut |_| panic!("unexpected emit while terminal busy"),
        )
        .unwrap_err();
    assert!(err.contains("busy"), "{err}");
}

#[test]
fn standalone_generic_acp_mode_delivers_and_recovers_without_t3_database() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let root = tempfile::tempdir().unwrap();
    let cli = root.path().join("standalone-cli");
    let fixture = r#"#!/usr/bin/env python3
import os, re, sys, time, tty
if sys.argv[1:3] == ["login", "status"]:
    print("Logged in using ChatGPT")
    sys.exit(0)
tty.setraw(0)
def show(t): os.write(1, b"\x1b[2J\x1b[H" + t.encode())
def recv(end):
    d = b""
    while not d.endswith(end):
        c = os.read(0, 1)
        if not c: raise EOFError()
        d += c
    return d
show("model: fixture\r\ndirectory: .\r\n────────\r\n› Ask Codex to do anything\r\n────────\r\n? for shortcuts")
assert recv(b"/dot") == b"/dot"
show("model: fixture\r\ndirectory: .\r\n› /dot  open your Dot conversation\r\n────────\r\n› /dot\r\n────────")
assert recv(b"\r") == b"\r"
footer = "Dot · idle · ⌃/ to switch · ⌃c to close"
show("? for shortcuts · " + footer)
frame = recv(b"\x1b[201~")[6:-6].decode()
head = re.search(r"\n(R[0-9a-f]{8})\n", frame)[1]
tail = re.search(r"\n(END[0-9a-f]{6})\n", frame)[1]
show(frame.replace("\n", "\r\n") + "\r\n" + footer)
assert recv(b"\r") == b"\r"
show("\r\n".join([head, "T3-PART 1 FINAL", "STANDALONE-OK", tail]))
time.sleep(10)
"#;
    fs::write(&cli, fixture).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let state = dots_acp::state::State::open(root.path().join("state")).unwrap();
    let engine = NativeEngine {
        store: dots_acp::receipt::Store {
            provider: dots_acp::receipt::DEFAULT_PROVIDER.into(),
            // Deliberately absent: standalone ACP clients have no T3 SQLite database.
            database: root.path().join("nonexistent-t3.sqlite"),
            state: state.clone(),
        },
        transport: NativeTransport {
            cli,
            state,
            isolated_profile: None,
        },
        auth: None,
        t3_compat: false,
    };
    let cancel = AtomicBool::new(false);
    let dispatch = AtomicBool::new(false);
    let mut replies = Vec::new();
    engine
        .execute(
            Execution {
                session: S,
                cwd: root.path(),
                prompt: prompt("hello standalone"),
                logical: false,
                suggest: false,
                cancel: &cancel,
                dispatch: &dispatch,
            },
            &mut |p| replies.push(p.body),
        )
        .unwrap();
    assert!(dispatch.load(Ordering::Acquire));
    assert_eq!(replies, vec!["STANDALONE-OK"]);

    // Explicit recovery also works in standalone mode without T3 SQLite.
    let mut recovered = Vec::new();
    engine
        .execute(
            Execution {
                session: S,
                cwd: root.path(),
                prompt: prompt("dots recover"),
                logical: false,
                suggest: false,
                cancel: &cancel,
                dispatch: &AtomicBool::new(false),
            },
            &mut |p| recovered.push(p.body),
        )
        .unwrap();
    assert_eq!(recovered.len(), 1);
    assert!(recovered[0].contains("STANDALONE-OK"));
}

#[test]
fn unresolved_native_marker_is_scoped_to_its_session() {
    let root = tempfile::tempdir().unwrap();
    let state = dots_acp::state::State::open(root.path().join("state")).unwrap();
    let engine = NativeEngine {
        store: dots_acp::receipt::Store {
            provider: "test".into(),
            database: root.path().join("unused"),
            state: state.clone(),
        },
        transport: NativeTransport {
            cli: "unused".into(),
            state: state.clone(),
            isolated_profile: None,
        },
        auth: None,
        t3_compat: false,
    };
    let receipt = engine
        .store
        .claim_standalone(S, &prompt("fixture"), true)
        .unwrap();
    let marker = receipt.correlation.unwrap();
    state.mark_active(&marker).unwrap();
    assert!(engine.unresolved_delivery(S));
    assert!(!engine.unresolved_delivery("different"));
    state.clear_active(&marker).unwrap();
    assert!(!engine.unresolved_delivery(S));
}
