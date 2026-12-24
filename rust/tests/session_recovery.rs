mod common;
use common::{db_fixture, message, S};
use dots_acp::{
    engine::{Backend, Execution, NativeEngine},
    framing::Part,
    prompt::{extract, Prompt},
    receipt,
    transport::NativeTransport,
};
use serde_json::json;
use std::sync::atomic::AtomicBool;
fn prompt(s: &str) -> Prompt {
    Prompt {
        text: s.into(),
        images: vec![],
    }
}
#[test]
fn recovery_does_not_cross_session_after_thread_rebind() {
    let tmp = tempfile::tempdir().unwrap();
    let store = db_fixture(tmp.path());
    message(&store, "one", "original", "user");
    let r = store.claim(S, &prompt("original"), true).unwrap();
    receipt::record(
        &r,
        &Part {
            index: Some(1),
            body: "SESSION_A_ONLY".into(),
            final_part: true,
        },
    )
    .unwrap();
    let b = "b".repeat(32);
    let conn = rusqlite::Connection::open(&store.database).unwrap();
    conn.execute(
        "UPDATE orchestration_v2_projection_provider_threads SET payload_json=?",
        [json!({"nativeThreadRef":{"nativeId":b}}).to_string()],
    )
    .unwrap();
    message(&store, "two", "dots recover", "user");
    let e = NativeEngine {
        transport: NativeTransport {
            cli: tmp.path().join("absent"),
            state: store.state.clone(),
            isolated_profile: None,
        },
        store,
        auth: None,
        t3_compat: true,
    };
    let mut replies = vec![];
    e.execute(
        Execution {
            session: &b,
            cwd: tmp.path(),
            prompt: prompt("dots recover"),
            logical: true,
            suggest: false,
            cancel: &AtomicBool::new(false),
            dispatch: &AtomicBool::new(false),
        },
        &mut |p| replies.push(p.body),
    )
    .unwrap();
    assert!(
        !replies.join("").contains("SESSION_A_ONLY"),
        "B received A's reply"
    );
}
#[test]
fn new_unsent_reservation_does_not_hide_pending_delivery() {
    let tmp = tempfile::tempdir().unwrap();
    let store = db_fixture(tmp.path());
    let a = store.claim_standalone(S, &prompt("first"), true).unwrap();
    store
        .state
        .mark_active(a.correlation.as_ref().unwrap())
        .unwrap();
    let b = store
        .claim_standalone(S, &prompt("cancelled before submit"), true)
        .unwrap();
    let req = store
        .claim_standalone(S, &prompt("dots recover"), true)
        .unwrap();
    let (selected, _) = receipt::recover(&req, false).unwrap().unwrap();
    assert_eq!(selected.run, a.run);
    assert_ne!(
        selected.run, b.run,
        "recovery selected a reservation with no submit"
    );
}
#[test]
fn interleaved_images_keep_their_position() {
    let a = json!({"type":"text","text":"A"});
    let b = json!({"type":"text","text":"B"});
    let img = json!({"type":"image","mimeType":"image/png","data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="});
    let p = extract(&json!([a, img, b])).unwrap();
    assert_eq!(p.text, "A\n[Attached image #1]\nB");
    let multiple = extract(&json!([img, a, img, b])).unwrap();
    assert_eq!(
        multiple.text,
        "[Attached image #1]\nA\n[Attached image #2]\nB"
    );
    let q = extract(&json!([img, a, b])).unwrap();
    assert!(
        p.text != q.text || p.images[0].bytes != q.images[0].bytes,
        "both orders collapse to the same native prompt"
    );
}

#[test]
fn dispatched_receipt_survives_marker_replacement_and_later_reservation() {
    let tmp = tempfile::tempdir().unwrap();
    let store = db_fixture(tmp.path());
    let sent = store.claim_standalone(S, &prompt("pending"), true).unwrap();
    let db = rusqlite::Connection::open(&sent.journal).unwrap();
    db.execute("INSERT INTO dispatched VALUES (?)", [&sent.run])
        .unwrap();
    let other = store
        .claim_standalone(&"b".repeat(32), &prompt("other"), true)
        .unwrap();
    store
        .state
        .mark_active(other.correlation.as_ref().unwrap())
        .unwrap();
    store.claim_standalone(S, &prompt("unsent"), true).unwrap();
    let req = store
        .claim_standalone(S, &prompt("dots recover"), true)
        .unwrap();
    assert_eq!(
        receipt::recover(&req, false).unwrap().unwrap().0.run,
        sent.run
    );
    let engine = NativeEngine {
        transport: NativeTransport {
            cli: tmp.path().join("absent"),
            state: store.state.clone(),
            isolated_profile: None,
        },
        store,
        auth: None,
        t3_compat: false,
    };
    assert!(engine.unresolved_delivery(S));
    receipt::record(
        &sent,
        &Part {
            index: Some(1),
            final_part: true,
            body: "complete".into(),
        },
    )
    .unwrap();
    assert!(!engine.unresolved_delivery(S));
    assert_eq!(engine.store.state.read_active(), other.correlation);
}

#[test]
fn legacy_receipts_cannot_be_adopted_by_a_logical_session() {
    let tmp = tempfile::tempdir().unwrap();
    let store = db_fixture(tmp.path());
    let old = store.claim_standalone(S, &prompt("legacy"), false).unwrap();
    receipt::record(
        &old,
        &Part {
            index: Some(1),
            final_part: true,
            body: "legacy".into(),
        },
    )
    .unwrap();
    let db = rusqlite::Connection::open(&old.journal).unwrap();
    db.execute_batch("DROP TABLE dispatched; DROP TABLE receipt_session_scopes;")
        .unwrap();
    for logical in [false, true] {
        let req = store
            .claim_standalone(S, &prompt("dots recover"), logical)
            .unwrap();
        assert_eq!(receipt::recover(&req, false).unwrap().is_some(), !logical);
    }
}
