// Independent regression expectations for local reliability inspection. No native account.
mod common;
use common::{db_fixture, message, S};
use dots_acp::{
    engine::{Backend, Execution, NativeEngine},
    framing::Part,
    prompt::Prompt,
    receipt::{self, Receipt},
    transport::{NativeTransport, SendRequest, TransportPolicy},
};
use rusqlite::Connection;
use std::{
    cell::Cell,
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
fn p(text: &str) -> Prompt {
    Prompt {
        text: text.into(),
        images: vec![],
    }
}
fn engine(root: &Path, mode: &str) -> NativeEngine {
    let store = db_fixture(root);
    let cli = root.join("synthetic");
    fs::write(&cli, include_str!("deep_cli.py")).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(root.join("mode"), mode).unwrap();
    NativeEngine {
        transport: NativeTransport {
            cli,
            state: store.state.clone(),
            isolated_profile: None,
        },
        store,
        auth: None,
        t3_compat: true,
    }
}
fn wait(root: &Path, f: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !root.join(f).exists() {
        assert!(Instant::now() < deadline, "fixture timeout {f}");
        thread::sleep(Duration::from_millis(10));
    }
}
fn reserve(e: &NativeEngine, body: &str) -> Receipt {
    message(&e.store, "one", body, "user");
    e.store.claim(S, &p(body), true).unwrap()
}
fn policy() -> TransportPolicy {
    TransportPolicy {
        hard_limit: Duration::from_secs(3),
        idle_without_final: Duration::from_secs(1),
        unknown_without_progress: Duration::from_millis(650),
    }
}
fn trial(mode: &str, expect_enter: bool) {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let e = engine(root, mode);
    let body = if mode == "folded" {
        "b".repeat(1280)
    } else if mode == "multiline" {
        "line123456\n".repeat(80)
    } else {
        "sample owner".into()
    };
    let r = reserve(&e, &body);
    let img = root.join("0.png");
    fs::write(&img, []).unwrap();
    let images = if mode == "chip" || mode == "chip_control" || mode == "chip_no_frame" {
        vec![img]
    } else {
        vec![]
    };
    let (dispatch, cancel) = (AtomicBool::new(false), AtomicBool::new(false));
    let calls = Cell::new(0);
    let mut replies = vec![];
    let result = e.transport.send_with_policy(
        SendRequest {
            cwd: root,
            receipt: &r,
            images: &images,
            suggest: false,
            logical: true,
            cancel: &cancel,
            dispatch: &dispatch,
        },
        || {
            calls.set(calls.get() + 1);
            if calls.get() == 3
                && ["redraw", "chip", "cancel", "denied", "owner", "unchanged"].contains(&mode)
            {
                fs::write(root.join("recheck"), "ok").unwrap();
                wait(root, "changed");
                if mode == "cancel" {
                    cancel.store(true, Ordering::Release);
                }
                if mode == "owner" {
                    return Ok("new owner message".into());
                }
            }
            Ok(body.clone())
        },
        |v| {
            replies.push(v.body);
            Ok(())
        },
        policy(),
    );
    let sent = dispatch.load(Ordering::Acquire);
    let enter = root.join("entered").exists();
    let active = e.store.state.read_active().is_some();
    let persisted: i64 = Connection::open(&r.journal)
        .unwrap()
        .query_row("select count(*) from dispatched", [], |r| r.get(0))
        .unwrap();
    println!("OBS {mode} enter={enter} dispatched={sent} journal={persisted} active={active} calls={} replies={} result={result:?}",calls.get(),replies.len());
    assert_eq!(
        enter, expect_enter,
        "{mode} unexpected native submit decision"
    );
    assert_eq!(sent, expect_enter);
    assert_eq!(persisted, i64::from(expect_enter));
    if mode == "unchanged" {
        assert!(calls.get() >= 4);
    }
    if mode == "denied" {
        assert_eq!(result.as_ref().unwrap_err().code, 62);
    }
    if !expect_enter {
        assert!(result.is_err());
        assert!(!active);
    } else if mode == "wrong_reply" || mode == "conflict" {
        assert!(result.is_err());
        assert!(replies.is_empty());
        assert!(active);
    } else {
        assert!(result.is_ok());
        assert_eq!(replies, vec!["ok"]);
        assert!(!active);
    }
}
macro_rules! cases {($($k:ident=$s:literal),*)=>{$(#[test] fn $k(){trial(stringify!($k),$s)})*}}
cases!(
    normal = true,
    unchanged = true,
    wrong_reply = true,
    conflict = true,
    duplicate = true,
    chip_control = true,
    owner = false,
    cancel = false,
    redraw = false,
    denied = false,
    chip = false,
    chip_no_frame = false,
    restored = false,
    missing_body = false,
    wrong_scope = false,
    folded = false,
    multiline = false
);

fn check_markers(simulate_failure: bool) {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let e = engine(root, "journal_failure");
    let first = reserve(&e, "first");
    let sql = Connection::open(&first.journal).unwrap();
    if simulate_failure {
        sql.execute_batch("CREATE TRIGGER fail_dispatch BEFORE INSERT ON dispatched BEGIN SELECT RAISE(ABORT,'simulated dispatch write error'); END;").unwrap();
    }
    let cancel = AtomicBool::new(false);
    let dispatch = AtomicBool::new(false);
    let result = e.transport.send_with_policy(
        SendRequest {
            cwd: root,
            receipt: &first,
            images: &[],
            suggest: false,
            logical: true,
            cancel: &cancel,
            dispatch: &dispatch,
        },
        || Ok(first.body.clone()),
        |_| Ok(()),
        policy(),
    );
    assert!(result.unwrap_err().may_have_sent);
    assert!(dispatch.load(Ordering::Acquire));
    wait(root, "entered");
    assert!(e.unresolved_delivery(S));
    message(&e.store, "two", "dots recover", "user");
    let request = e.store.claim(S, &p("dots recover"), true).unwrap();
    assert_eq!(
        receipt::recover(&request, false).unwrap().unwrap().0.run,
        first.run
    );
    if simulate_failure {
        sql.execute_batch("DROP TRIGGER fail_dispatch;").unwrap();
    }
    // Next unrelated session successfully submits and clears the global marker.
    let b = "b".repeat(32);
    let other = e.store.claim_standalone(&b, &p("second"), true).unwrap();
    fs::write(root.join("mode"), "normal").unwrap();
    e.transport
        .send_with_policy(
            SendRequest {
                cwd: root,
                receipt: &other,
                images: &[],
                suggest: false,
                logical: true,
                cancel: &cancel,
                dispatch: &AtomicBool::new(false),
            },
            || Ok(other.body.clone()),
            |part| {
                receipt::record(&other, &part).unwrap();
                Ok(())
            },
            policy(),
        )
        .unwrap();
    assert!(!e.unresolved_delivery(&b));
    let known = e.unresolved_delivery(S);
    let found = receipt::recover(&request, false)
        .unwrap()
        .map(|(r, _)| r.run)
        == Some(first.run);
    println!("OBS journal_failure={simulate_failure} original_entered=true unresolved_after_second={known} original_recoverable={found}");
    assert!(
        known && found,
        "uncertain first turn must remain recoverable after other session"
    );
}
#[test]
fn journal_write_fault() {
    check_markers(true)
}
#[test]
fn journal_success_control() {
    check_markers(false)
}
fn check_size(final_size: usize) {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let e = engine(root, "recover_size");
    let first = reserve(&e, "first");
    let c = first.correlation.as_ref().unwrap();
    e.store.state.mark_active(c).unwrap();
    let sql = Connection::open(&first.journal).unwrap();
    sql.execute("insert into dispatched values (?)", [&first.run])
        .unwrap();
    receipt::record(
        &first,
        &Part {
            index: Some(1),
            final_part: false,
            body: "a".repeat(dots_acp::framing::MAX_REPLY_BYTES - 20),
        },
    )
    .unwrap();
    fs::write(
        root.join("meta"),
        format!("{} {} {S} {final_size}", c.head, c.tail),
    )
    .unwrap();
    message(&e.store, "two", "dots recover", "user");
    let mut responses = vec![];
    let result = e.execute(
        Execution {
            cwd: root,
            session: S,
            prompt: p("dots recover"),
            logical: true,
            suggest: false,
            cancel: &AtomicBool::new(false),
            dispatch: &AtomicBool::new(false),
        },
        &mut |p| responses.push(p.body),
    );
    let marked = e.store.state.read_active().is_some();
    let unresolved = e.unresolved_delivery(S);
    let count: i32 = sql
        .query_row("select count(*) from reply_parts", [], |r| r.get(0))
        .unwrap();
    println!("OBS combined_bytes={} result={result:?} marker={marked} unresolved={unresolved} persisted={count} responses={}",dots_acp::framing::MAX_REPLY_BYTES - 18 + final_size,responses.len());
    if final_size == 18 {
        assert!(result.is_ok() && !marked && !unresolved && count == 2 && responses.len() == 1);
    } else {
        assert!(result.is_err());
        assert!(
            marked && unresolved && count == 1,
            "must not commit unreadable sequence then clear marker"
        );
    }
}
#[test]
fn merged_exact_limit() {
    check_size(18)
}
#[test]
fn merged_over_limit() {
    check_size(19)
}
#[test]
fn unknown_spinner() {
    watchdog("spinner")
}
#[test]
fn stationary() {
    watchdog("stationary")
}
#[test]
fn working_slow() {
    trial("working_slow", true)
}
fn watchdog(mode: &str) {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let e = engine(root, mode);
    let r = reserve(&e, "sample");
    let now = Instant::now();
    let failed = e
        .transport
        .send_with_policy(
            SendRequest {
                cwd: root,
                receipt: &r,
                images: &[],
                suggest: false,
                logical: true,
                cancel: &AtomicBool::new(false),
                dispatch: &AtomicBool::new(false),
            },
            || Ok(r.body.clone()),
            |_| Ok(()),
            policy(),
        )
        .unwrap_err();
    println!(
        "OBS {mode} unknown_ms=650 hard_ms=3000 elapsed_ms={} result={}",
        now.elapsed().as_millis(),
        failed.message
    );
    assert!(
        failed.message.contains("no progress"),
        "spinner alone should not count as progress"
    );
}
#[test]
fn expired_reservation() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let e = engine(root, "never");
    let r = reserve(&e, "first");
    let sql = Connection::open(&r.journal).unwrap();
    sql.execute("update receipts set created=created-8*86400", [])
        .unwrap();
    e.store
        .state
        .mark_active(r.correlation.as_ref().unwrap())
        .unwrap();
    message(&e.store, "two", "dots recover", "user");
    let req = e.store.claim(S, &p("dots recover"), true).unwrap();
    let known = e.unresolved_delivery(S);
    let selected = receipt::recover(&req, false).unwrap().is_some();
    println!("OBS active_marker_8days unresolved={known} recovery_available={selected}");
    assert!(known && selected);
    e.store
        .claim_standalone(&"b".repeat(32), &p("other"), true)
        .unwrap();
    assert_eq!(receipt::recover(&req, false).unwrap().unwrap().0.run, r.run);
    // Once displaced, uncertainty keeps a separate bounded recovery window.
    fs::write(root.join("mode"), "normal").unwrap();
    message(&e.store, "next", "later", "user");
    let (sent, res, _) = invoke(&e, root, S, "later");
    assert!(sent && res.is_ok());
    assert!(e.unresolved_delivery(S));
    assert_eq!(receipt::recover(&req, false).unwrap().unwrap().0.run, r.run);
    sql.execute("UPDATE uncertain SET saved=saved-8*86400", [])
        .unwrap();
    assert!(!e.unresolved_delivery(S));
    assert_ne!(receipt::recover(&req, false).unwrap().unwrap().0.run, r.run);
    e.store
        .claim_standalone(&"b".repeat(32), &p("another"), true)
        .unwrap();
    let old: i64 = sql
        .query_row(
            "select count(*) from receipts where run_id=?",
            [&r.run],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(old, 0);
}

// Use NativeEngine::execute end to end with the actual T3 authorization callback.
// A temporary SQLite lock delays the last read until after the screen transition.
fn t3_engine(mode: &str, should_submit: bool) {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let e = engine(root, mode);
    message(&e.store, "one", "sample owner", "user");
    let dispatch = AtomicBool::new(false);
    let mut responses = vec![];
    let result = e.execute(
        Execution {
            cwd: root,
            session: S,
            prompt: p("sample owner"),
            logical: true,
            suggest: false,
            cancel: &AtomicBool::new(false),
            dispatch: &dispatch,
        },
        &mut |p| responses.push(p.body),
    );
    let changed = root.join("changed").exists();
    let entered = root.join("entered").exists();
    let sent = dispatch.load(Ordering::Acquire);
    let evidence: i64 = Connection::open(e.store.state.journal())
        .unwrap()
        .query_row("SELECT COUNT(*) FROM dispatched", [], |r| r.get(0))
        .unwrap();
    println!("OBS t3={mode} redraw_done={changed} entered={entered} sent={sent} dispatched_rows={evidence} replies={} success={}",responses.len(),result.is_ok());
    assert!(changed);
    assert_eq!(entered, should_submit);
    assert_eq!(sent, should_submit);
    assert_eq!(evidence, i64::from(should_submit));
    assert_eq!(result.is_ok(), should_submit);
    if should_submit {
        assert_eq!(responses, vec!["ok"]);
    } else {
        assert!(responses.is_empty());
    }
}
#[test]
fn db_control() {
    t3_engine("db_control", true)
}
#[test]
fn db_revoked() {
    t3_engine("db_revoked", false)
}
#[test]
fn db_draft() {
    t3_engine("db_draft", false)
}
#[test]
fn db_working() {
    t3_engine("db_working", false)
}
#[test]
fn db_rejected() {
    t3_engine("db_rejected", false)
}
#[test]
fn db_lost_session() {
    t3_engine("db_lost_session", false)
}
fn invoke(
    e: &NativeEngine,
    root: &Path,
    session: &str,
    body: &str,
) -> (bool, Result<Option<String>, String>, Vec<String>) {
    let dispatch = AtomicBool::new(false);
    let mut chunks = Vec::new();
    let result = e.execute(
        Execution {
            cwd: root,
            session,
            prompt: p(body),
            logical: true,
            suggest: false,
            cancel: &AtomicBool::new(false),
            dispatch: &dispatch,
        },
        &mut |p| chunks.push(p.body),
    );
    (dispatch.load(Ordering::Acquire), result, chunks)
}
fn after_readback_failure(inject: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let e = engine(root, "lost_auto");
    let state = e.store.state.clone();
    message(&e.store, "one", "first", "user");
    if inject {
        fs::write(root.join("inject"), "yes").unwrap();
    }
    let (sent, res, msg) = invoke(&e, root, S, "first");
    assert!(
        sent && res.is_err() && msg.is_empty(),
        "sent={sent} result={res:?} reply count={}",
        msg.len()
    );
    assert!(root.join("entered").exists() && root.join("attempted_readback").exists());
    assert!(e.unresolved_delivery(S));
    let journal = Connection::open(state.journal()).unwrap();
    let submitted: i32 = journal
        .query_row("SELECT count(*) FROM dispatched", [], |r| r.get(0))
        .unwrap();
    assert_eq!(submitted, i32::from(!inject));
    if inject {
        journal.execute_batch("DROP TRIGGER fail_insert;").unwrap();
    }
    // The next T3 operation shares the exact same adapter state. Its projection, provider run and thread are independent.
    let bdir = root.join("b");
    fs::create_dir(&bdir).unwrap();
    let mut other = engine(&bdir, "normal");
    other.transport.state = state.clone();
    other.store.state = state.clone();
    message(&other.store, "two", "second", "user");
    let subs = Connection::open(&other.store.database).unwrap();
    let sid = "b".repeat(32);
    subs.execute("UPDATE orchestration_v2_projection_provider_threads SET thread_id='thread-b',payload_json=json_set(payload_json,'$.nativeThreadRef.nativeId',?)",[&sid]).unwrap();
    subs.execute_batch("UPDATE orchestration_v2_projection_runs SET thread_id='thread-b',run_id='run-b'; UPDATE orchestration_v2_projection_messages SET thread_id='thread-b',run_id='run-b';").unwrap();
    let (sent, resp, body) = invoke(&other, &bdir, &sid, "second");
    assert!(sent && resp.is_ok() && body == vec!["ok"]);
    let pending = e.unresolved_delivery(S);
    message(&e.store, "three", "dots recover", "user");
    fs::write(root.join("mode"), "recover_previous").unwrap();
    let (resent, result, replies) = invoke(&e, root, S, "dots recover");
    let read = root.join("read_only_recover").exists();
    let matched = replies.len() == 1 && replies[0].ends_with("found-first");
    let missing = replies.len() == 1 && replies[0].contains("no recoverable request");
    println!("OBS T3 lost_auto inject={inject} first_entered=true dispatched_rows={submitted} automatic_readback_empty=true B_completed=true A_unresolved={pending} explicit_readback_started={read} matched_first={matched} no_recoverable_request={missing} resent={resent}");
    assert!(!resent && result.is_ok());
    assert!(pending && read && matched);
}
#[test]
fn engine_journal_failed() {
    after_readback_failure(true)
}
#[test]
fn engine_journal_control() {
    after_readback_failure(false)
}

// Isolate environment settings from all parallel test cases.
#[test]
fn configured_range_cycle() {
    if std::env::var_os("DOTS_WATCHDOG_TEST_CHILD").is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "configured_range_cycle", "--nocapture"])
            .env("DOTS_WATCHDOG_TEST_CHILD", "1")
            .env("DOTS_ACP_UNKNOWN_TIMEOUT_S", "5")
            .env("DOTS_ACP_TURN_TIMEOUT_S", "30")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("no progress"));
        return;
    }

    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let e = engine(root, "spinner");
    let r = reserve(&e, "sample");
    let dispatch = AtomicBool::new(false);
    let cancel = AtomicBool::new(false);
    let policy = dots_acp::transport::TransportPolicy::from_env().unwrap();
    assert_eq!(policy.unknown_without_progress, Duration::from_secs(5));
    assert_eq!(policy.hard_limit, Duration::from_secs(30));
    let now = Instant::now();
    let failure = e
        .transport
        .send(
            SendRequest {
                cwd: root,
                receipt: &r,
                images: &[],
                suggest: false,
                logical: true,
                cancel: &cancel,
                dispatch: &dispatch,
            },
            || Ok(r.body.clone()),
            |_| panic!("no reply expected"),
        )
        .unwrap_err();
    assert!(failure.may_have_sent && dispatch.load(Ordering::Acquire));
    assert!(e.store.state.read_active().is_some());
    println!(
        "OBS supported timeout unknown_s=5 hard_s=30 total_ms={} marker=true result={}",
        now.elapsed().as_millis(),
        failure.message
    );
    assert!(failure.message.contains("no progress"));
}

#[test]
fn preservation_failure_does_not_replace_marker_or_submit() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let e = engine(root, "normal");
    let first = reserve(&e, "first");
    e.store
        .state
        .mark_active(first.correlation.as_ref().unwrap())
        .unwrap();
    let db = Connection::open(&first.journal).unwrap();
    db.execute_batch("CREATE TRIGGER deny_archive BEFORE INSERT ON uncertain BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
    message(&e.store, "two", "later", "user");
    let (sent, res, _) = invoke(&e, root, S, "later");
    assert!(!sent && res.unwrap_err().contains("previous native turn"));
    assert!(!root.join("entered").exists());
    assert_eq!(e.store.state.read_active(), first.correlation);
    assert!(e.unresolved_delivery(S));
}

#[test]
fn unreadable_marker_blocks_replacement() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path(), "normal");
    let first = reserve(&e, "first");
    e.store
        .state
        .mark_active(first.correlation.as_ref().unwrap())
        .unwrap();
    let path = e.store.state.root.join("active-turn.json");
    fs::write(&path, "truncated").unwrap();
    assert!(e.unresolved_delivery(S));
    message(&e.store, "next", "later", "user");
    let (sent, res, _) = invoke(&e, d.path(), S, "later");
    assert!(!sent && res.is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "truncated");
}

#[test]
fn multibyte_limit_rolls_back_whole_recovery_batch() {
    let d = tempfile::tempdir().unwrap();
    let e = engine(d.path(), "normal");
    let r = reserve(&e, "first");
    let chunk = |i, body: String| Part {
        index: Some(i),
        final_part: i == 3,
        body,
    };
    receipt::record(
        &r,
        &chunk(1, "a".repeat(dots_acp::framing::MAX_REPLY_BYTES - 10)),
    )
    .unwrap();
    assert!(receipt::record_batch(&r, &[chunk(2, "字".into()), chunk(3, "字x".into())]).is_err());
    assert_eq!(receipt::recover(&r, true).unwrap().unwrap().1.len(), 1);
    assert!(receipt::record_batch(&r, &[chunk(2, "字".into()), chunk(3, "字".into())]).unwrap());
}

#[test]
fn review_bordered_control() {
    trial("bordered", true)
}
#[test]
fn review_changed_editor() {
    trial("changed_editor", false)
}
#[test]
fn review_empty_footer() {
    trial("empty_footer", false)
}
#[test]
fn review_unexpected_label() {
    trial("unexpected_label", false)
}
#[test]
fn review_edge_newline() {
    trial("edge_newline", false)
}
#[test]
fn review_idle_unknown() {
    watchdog("toggle")
}
