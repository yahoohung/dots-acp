use dots_acp::{
    state::State,
    v2_history::{CancelOutcome, History, ResumeState},
};
use serde_json::json;
fn input(s: &str) -> serde_json::Value {
    json!([{"type":"text","text":s}])
}
#[test]
fn input_is_inserted_before_ack_and_native_dispatch_is_separate() {
    let root = tempfile::tempdir().unwrap();
    let state = State::open(root.path().join("state")).unwrap();
    let h = History::open(&state).unwrap();
    let s = h.new_session(root.path()).unwrap();
    let a = h.insert(&s, Some("key"), &input("first")).unwrap();
    let history = h.resume(&s, true).unwrap();
    assert_eq!(history.0, ResumeState::Running);
    assert_eq!(history.1[0].id, a.message_id);
    drop(h);
    let h = History::open(&state).unwrap();
    assert_eq!(h.insert(&s, Some("key"), &input("changed")).unwrap(), a);
    assert_eq!(h.claim_dispatch(&s).unwrap(), Some(a.clone()));
    drop(h);
    let h = History::open(&state).unwrap();
    assert_eq!(h.resume(&s, false).unwrap(), (ResumeState::Unknown, vec![]));
    assert!(h.claim_dispatch(&s).unwrap().is_none());
    assert_eq!(h.insert(&s, Some("key"), &input("first")).unwrap(), a);
    let id = h
        .finish_confirmed(&s, &a.message_id, &input("reply"))
        .unwrap();
    let (status, entries) = h.resume(&s, true).unwrap();
    assert_eq!(status, ResumeState::Idle);
    assert_eq!(entries[1].id, id);
    assert!(h
        .finish_confirmed(&s, &a.message_id, &input("duplicate"))
        .is_err());
}
#[test]
fn separate_sessions_and_distinct_keys_never_share_history() {
    let root = tempfile::tempdir().unwrap();
    let state = State::open(root.path().join("state")).unwrap();
    let h = History::open(&state).unwrap();
    let a = h.new_session(root.path()).unwrap();
    let b = h.new_session(root.path()).unwrap();
    let one = h.insert(&a, Some("same"), &input("a")).unwrap();
    let two = h.insert(&b, Some("same"), &input("b")).unwrap();
    let three = h.insert(&a, Some("different"), &input("a")).unwrap();
    assert_ne!(one.message_id, two.message_id);
    assert_ne!(one.message_id, three.message_id);
    assert_eq!(h.resume(&a, true).unwrap().1.len(), 2);
    assert_eq!(h.resume(&b, true).unwrap().1.len(), 1);
    assert_eq!(h.claim_dispatch(&a).unwrap(), Some(one));
    assert!(h.claim_dispatch(&a).unwrap().is_none());
    assert_eq!(h.claim_dispatch(&b).unwrap(), Some(two));
    assert_eq!(h.cancel(&a).unwrap(), CancelOutcome::RemoteUnconfirmed);
    assert_eq!(h.resume(&a, false).unwrap().0, ResumeState::Unknown);
    assert!(h.claim_dispatch(&a).unwrap().is_none());
}
#[test]
fn cancellation_before_dispatch_keeps_inserted_history_and_no_send() {
    let root = tempfile::tempdir().unwrap();
    let state = State::open(root.path().join("state")).unwrap();
    let h = History::open(&state).unwrap();
    let s = h.new_session(root.path()).unwrap();
    let a = h.insert(&s, Some("k"), &input("x")).unwrap();
    assert_eq!(h.cancel(&s).unwrap(), CancelOutcome::LocalOnly);
    assert!(h.claim_dispatch(&s).unwrap().is_none());
    assert_eq!(h.resume(&s, true).unwrap().1[0].id, a.message_id);
    assert_eq!(h.insert(&s, Some("k"), &input("x")).unwrap(), a);
    assert_eq!(h.resume(&s, false).unwrap().0, ResumeState::Idle);
}

#[test]
fn profile_separation_timestamps_exclusive_lease_and_crash_replay() {
    let root = tempfile::tempdir().unwrap();
    let state = State::open(root.path().join("state")).unwrap();
    let local = History::open(&state).unwrap();
    let isolated = History::open_profile(&state, true).unwrap();
    let sid = local.new_session(root.path()).unwrap();
    assert!(isolated.list().unwrap().is_empty());
    assert!(isolated.session_cwd(&sid).unwrap().is_none());
    let peer = History::open(&state).unwrap();
    let lease = local.lease(&sid).unwrap();
    assert!(peer.lease(&sid).is_err());
    let inserted = local.insert(&sid, Some("same"), &input("durable")).unwrap();
    let listing = local.list().unwrap();
    assert_eq!(listing[0].id, sid);
    assert!(listing[0].updated.as_ref().unwrap().ends_with('Z'));
    assert_eq!(listing[0].updated, local.last_activity(&sid).unwrap());
    drop(lease);
    let _new_owner = peer.lease(&sid).unwrap();
    peer.detach_interrupted(&sid).unwrap();
    assert_eq!(peer.resume(&sid, false).unwrap().0, ResumeState::Unknown);
    assert_eq!(
        peer.retained(&sid, "same").unwrap(),
        Some(inserted.message_id)
    );
    assert!(peer.claim_dispatch(&sid).unwrap().is_none());
}

#[test]
fn history_validation_errors_stop_states_and_unknown_sessions() {
    use dots_acp::prompt::MAX_RPC;
    use std::path::Path;

    let root = tempfile::tempdir().unwrap();
    let state = State::open(root.path().join("state")).unwrap();
    let h = History::open(&state).unwrap();

    // Relative cwd rejected; invalid session ID rejected by lease.
    assert!(h.new_session(Path::new("relative/dir")).is_err());
    assert!(h.lease("bad/session!").is_err());

    let sid = h.new_session(root.path()).unwrap();

    // Invalid idempotency keys (empty and > 255 chars), oversized prompt, unknown session.
    assert!(h.insert(&sid, Some(""), &input("ok")).is_err());
    let long_key = "k".repeat(256);
    assert!(h.insert(&sid, Some(&long_key), &input("ok")).is_err());
    let huge = "x".repeat(MAX_RPC + 16);
    assert!(h.insert(&sid, None, &input(&huge)).is_err());
    assert!(h.insert("unknown-session", None, &input("ok")).is_err());

    // claim_dispatch & resume on unknown session fail; empty session claims None.
    assert!(h.claim_dispatch("unknown-session").is_err());
    assert!(h.resume("unknown-session", false).is_err());
    assert_eq!(h.claim_dispatch(&sid).unwrap(), None);

    // stop() transitions dispatching -> stopped (Idle) or unknown (Unknown), and rejects non-active.
    let m1 = h.insert(&sid, Some("s1"), &input("one")).unwrap();
    let _ = h.claim_dispatch(&sid).unwrap().unwrap();
    h.stop(&sid, &m1.message_id, false).unwrap();
    assert_eq!(h.resume(&sid, false).unwrap().0, ResumeState::Idle);
    assert!(h.stop(&sid, &m1.message_id, false).is_err());

    let m2 = h.insert(&sid, Some("s2"), &input("two")).unwrap();
    let _ = h.claim_dispatch(&sid).unwrap().unwrap();
    h.stop(&sid, &m2.message_id, true).unwrap();
    assert_eq!(h.resume(&sid, false).unwrap().0, ResumeState::Unknown);
}

#[test]
fn title_delete_and_schema_migration_from_pre_title_db() {
    let root = tempfile::tempdir().unwrap();
    let state = State::open(root.path().join("state")).unwrap();

    // Create a legacy v2 SQLite database without the `title` column to verify automatic migration.
    let db_path = state.root.join("acp-v2-history.sqlite");
    let legacy = rusqlite::Connection::open(&db_path).unwrap();
    legacy
        .execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, cwd TEXT NOT NULL, closed INTEGER NOT NULL DEFAULT 0);",
        )
        .unwrap();
    drop(legacy);
    std::fs::set_permissions(
        &db_path,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();

    let h = History::open(&state).unwrap();
    let sid = h.new_session(root.path()).unwrap();
    assert_eq!(h.session_title(&sid).unwrap(), None);
    assert!(!h.set_title("nonexistent", "Title").unwrap());
    assert!(h.set_title(&sid, "Migrated Title").unwrap());
    assert_eq!(
        h.session_title(&sid).unwrap().as_deref(),
        Some("Migrated Title")
    );
    assert_eq!(
        h.list().unwrap()[0].title.as_deref(),
        Some("Migrated Title")
    );
    assert!(!h.list().unwrap()[0].archived);
    assert!(!h.set_archived("nonexistent", true).unwrap());
    assert!(h.set_archived(&sid, true).unwrap());
    assert!(h.list().unwrap()[0].archived);
    assert!(h.set_archived(&sid, false).unwrap());
    assert!(!h.list().unwrap()[0].archived);

    // Delete removes session, messages, and activity; repeating delete is a silent no-op.
    let _ = h.insert(&sid, Some("k"), &input("hello")).unwrap();
    h.delete(&sid).unwrap();
    assert!(h.list().unwrap().is_empty());
    assert!(h.session_cwd(&sid).unwrap().is_none());
    h.delete(&sid).unwrap();
    h.delete("never-existed").unwrap();
}
