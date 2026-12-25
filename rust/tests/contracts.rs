use dots_acp::{
    framing::{self, Capture, Correlation},
    prompt, readiness,
    receipt::{self},
    rpc,
    state::State,
};
use rusqlite::Connection;
use serde_json::json;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

fn c() -> Correlation {
    Correlation::new("R12345678", "END123456").unwrap()
}
mod common;
use common::{db_fixture, message, S};

#[test]
fn strict_rpc() {
    for (text, code) in [
        ("{", -32700),
        (
            r#"{"jsonrpc":"2.0","id":1,"id":2,"method":"initialize"}"#,
            -32700,
        ),
        (
            r#"{"jsonrpc":"2.0","method":"a","params":{"nested":{"x":1,"x":2}}}"#,
            -32700,
        ),
        (
            r#"{"jsonrpc":"2.0","id":true,"method":"initialize"}"#,
            -32600,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1.5,"method":"initialize"}"#,
            -32600,
        ),
        (r#"{"jsonrpc":"1.0","id":7,"method":"initialize"}"#, -32600),
        (
            r#"{"jsonrpc":"2.0","id":7,"method":"initialize","result":null}"#,
            -32600,
        ),
        ("[]", -32600),
    ] {
        assert_eq!(
            rpc::decode(text.as_bytes()).unwrap_err().code,
            code,
            "{text}"
        );
    }
    let req =
        rpc::decode(br#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":[]}"#).unwrap();
    assert_eq!(req.object_params().unwrap_err().code, -32602);
}
#[test]
fn native_frame_scoping_and_order() {
    let body=format!("R12345678\nT3-SESSION {S}\nT3-PART 1 MORE\n文字\nEND123456\nR12345678\nT3-SESSION {S}\nT3-PART 2 FINAL\n```rust\nfn main() {{}}\n```\nEND123456");
    let p = framing::parts(body.lines(), &c(), Some(S));
    assert_eq!(p.len(), 2);
    assert!(p[1].body.contains("fn main"));
    assert!(
        framing::parts(body.lines(), &c(), Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")).is_empty()
    );
    assert!(framing::parts(body.lines(), &c(), None).is_empty());
    let mut capture = Capture::default();
    assert_eq!(capture.consume(p.clone()).unwrap().len(), 2);
    assert!(capture.done());
    assert!(capture.consume(p).unwrap().is_empty());
    assert!(framing::paste_packet("a\x1bb").is_err());
    assert!(framing::paste_packet("你好\nhello\t").is_ok());
}
#[test]
fn malformed_reply_cannot_finish_a_scoped_turn() {
    let mut capture = Capture::default();
    for bad in [
        "T3-PART 1 FINAL\n   ",
        "T3-PART 1 DONE\nwrong status",
        "unframed text",
    ] {
        let frame = format!("R12345678\nT3-SESSION {S}\n{bad}\nEND123456");
        let parts = framing::parts(frame.lines(), &c(), Some(S));
        assert!(parts.is_empty(), "{bad}");
        assert!(capture.consume(parts).unwrap().is_empty());
        assert!(!capture.done());
    }
    let valid = format!("R12345678\nT3-SESSION {S}\nT3-PART 1 FINAL\ncorrect\nEND123456");
    let accepted = capture
        .consume(framing::parts(valid.lines(), &c(), Some(S)))
        .unwrap();
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].body, "correct");
    assert!(capture.done());
}

#[test]
fn continuation_and_recovery_reject_images_in_either_position() {
    let image = json!({"type":"image","mimeType":"image/jpeg","data":"/9j/2Q=="});
    for command in ["dots continue", "  DOTS RECOVER\n"] {
        let text = json!({"type":"text","text":command});
        for parts in [json!([text, image]), json!([image, text])] {
            assert_eq!(
                prompt::extract(&parts).unwrap_err(),
                "Recovery and continuation require text alone. Nothing was sent."
            );
        }
    }
    let ordinary = json!([image, {"type":"text","text":"Explain dots continue"}]);
    let p = prompt::extract(&ordinary).unwrap();
    assert_eq!(p.text, "[Attached image #1]\nExplain dots continue");
    assert_eq!(p.images[0].bytes, b"\xff\xd8\xff\xd9");
}

#[test]
fn unsupported_prompt_blocks_never_degrade_to_text_only() {
    let text = json!({"type":"text","text":"Review this"});
    for block in [
        json!({"type":"audio","mimeType":"audio/wav","data":"AAAA"}),
        json!({"type":"resource","resource":{"uri":"file:///sample","blob":"AAAA","text":"partial"}}),
        json!({"type":"resource","resource":{"uri":"file:///sample","mimeType":"text/plain"}}),
    ] {
        let error = prompt::extract(&json!([text, block])).unwrap_err();
        assert!(error.ends_with("nothing was sent."), "{error}");
    }
    let image_only = json!([{"type":"image","mimeType":"image/png","data":"iVBORw0KGgo="}]);
    assert_eq!(
        prompt::extract(&image_only).unwrap_err(),
        "Dots CLI requires supported text blocks."
    );
}

#[test]
fn verified_consecutive_steer() {
    let first = c();
    assert_eq!(
        framing::resolve_steer(Some(&first), &[], None, false),
        Some(first.clone())
    );
    assert_eq!(framing::resolve_steer(Some(&first), &[], None, true), None);
    let second = Correlation::new("R22222222", "END222222").unwrap();
    let other = Correlation::new("R33333333", "END333333").unwrap();
    assert_eq!(
        framing::resolve_steer(
            Some(&second),
            &[first.clone(), second.clone()],
            Some(&first),
            false
        ),
        Some(first.clone())
    );
    assert!(
        framing::resolve_steer(Some(&second), &[first, second.clone()], Some(&other), false)
            .is_none()
    );
    let frame = framing::reply_frame(&second, Some(S), true, Some(&c())).unwrap();
    assert!(frame.contains("DOTS-STEER R12345678"));
    assert!(frame.contains("DOTS-NEXT-R22222222:"));
}
#[test]
fn native_footer_no_personal_name() {
    let empty = vec![
        "? for shortcuts · Dot · idle · + react to latest · ⌃/ to switch · ⌃c to close".into(),
    ];
    let draft = vec!["Dot · idle · ⌃/ to switch · ⌃c to close".into()];
    let busy = vec!["Dot · working · ⌃/ to switch · ⌃c to close".into()];
    let unknown = vec!["⌃/ to switch · ⌃c to close".into()];
    assert!(readiness::empty_ready(&empty, false));
    assert!(readiness::draft_ready(&draft, false));
    assert!(!readiness::composer_visible(&draft, false));
    assert!(readiness::draft_ready(&busy, true));
    assert!(!readiness::draft_ready(&busy, false));
    assert!(readiness::draft_ready(&unknown, true));
    assert!(!readiness::draft_ready(&unknown, false));
    assert!(!readiness::draft_ready(&["? for shortcuts".into()], true));
}
#[test]
fn prompt_envelopes_images_and_uris() {
    let p=prompt::extract(&json!([{"type":"text","text":"<t3_code_instructions>transport</t3_code_instructions>\n\n<user_request>\n原文\n</user_request>"},{"type":"text","text":"<runtime_info>In case you're asked: you are running in T3 Code"}])).unwrap();
    assert_eq!(p.text, "原文");
    let p=prompt::extract(&json!([{"type":"text","text":"甲"},{"type":"resource_link","name":"example","uri":"file:///tmp/example"}])).unwrap();
    assert_eq!(
        p.text,
        "甲\nResource link: {\"name\": \"example\", \"uri\": \"file:///tmp/example\"}"
    );
    assert!(prompt::extract(
        &json!([{"type":"resource_link","name":"example","uri":"relative/file"}])
    )
    .is_err());
    let p=prompt::extract(&json!([{"type":"text","text":"look"},{"type":"image","mimeType":"image/png","data":"iVBORw0KGgo="}])).unwrap();
    assert_eq!(p.images.len(), 1);
    assert_eq!(p.images[0].bytes, b"\x89PNG\r\n\x1a\n");
    assert!(prompt::extract(&json!([{"type":"text","text":"look"},{"type":"image","mimeType":"image/png","data":"AAAA"}])).is_err());
}
#[test]
fn private_state_and_lock_cancel() {
    let tmp = tempfile::tempdir().unwrap();
    let state = State::open(tmp.path().join("state")).unwrap();
    state.mark_active(&c()).unwrap();
    assert_eq!(state.read_active(), Some(c()));
    let other = Correlation::new("R22222222", "END222222").unwrap();
    state.clear_active(&other).unwrap();
    assert_eq!(state.read_active(), Some(c()));
    state.clear_active(&c()).unwrap();
    assert!(state.read_active().is_none());
    let no = AtomicBool::new(false);
    let yes = AtomicBool::new(true);
    let lock = state
        .acquire(&no, Instant::now() + Duration::from_secs(1), true)
        .unwrap();
    assert!(state.acquire(&no, Instant::now(), false).is_err());
    assert!(state.acquire(&yes, Instant::now(), true).is_err());
    drop(lock);
    assert!(state.acquire(&no, Instant::now(), false).is_ok());
    fs::set_permissions(&state.root, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(State::open(state.root).is_err());
}
fn text(s: &str) -> prompt::Prompt {
    prompt::Prompt {
        text: s.into(),
        images: vec![],
    }
}
#[test]
fn owner_dedupe_three_steers_and_recovery() {
    let root = tempfile::tempdir().unwrap();
    let store = db_fixture(root.path());
    assert!(store.known_session(S));
    assert!(!store.known_session("unknown"));
    message(&store, "one", "first", "user");
    assert!(store.claim(S, &text("different"), true).is_err());
    let first = store.claim(S, &text("first"), true).unwrap();
    assert!(first.steer_from.is_none());
    assert!(store.claim(S, &text("first"), true).is_err());
    message(&store, "two", "second", "user");
    let second = store.claim(S, &text("second"), true).unwrap();
    assert_eq!(second.steer_from, first.correlation);
    message(&store, "three", "third", "user");
    let third = store.claim(S, &text("third"), true).unwrap();
    assert_eq!(third.steer_from, second.correlation);
    assert_eq!(third.lineage.len(), 2);
    let p = framing::Part {
        index: Some(1),
        final_part: true,
        body: "final".into(),
    };
    receipt::record(&third, &p).unwrap();
    message(&store, "four", "dots recover", "user");
    let recover = store.claim(S, &text("dots recover"), true).unwrap();
    assert!(recover.recover);
    let (recovered, parts) = receipt::recover(&recover, false).unwrap().unwrap();
    assert_eq!(recovered.correlation, third.correlation);
    assert_eq!(parts, vec![p]);
    message(&store, "five", "not owner", "agent");
    assert!(store.claim(S, &text("not owner"), true).is_err());
}

#[test]
fn provider_identity_isolated_by_configured_instance() {
    let root = tempfile::tempdir().unwrap();
    let mut store = db_fixture(root.path());
    message(&store, "one", "first", "user");
    store.provider = "acp_dots_rust_preview".into();
    assert!(!store.known_session(S));
    let db = Connection::open(&store.database).unwrap();
    db.execute(
        "UPDATE orchestration_v2_projection_provider_threads SET provider_instance_id=?",
        [&store.provider],
    )
    .unwrap();
    db.execute(
        "UPDATE orchestration_v2_projection_runs SET provider_instance_id=?",
        [&store.provider],
    )
    .unwrap();
    assert!(store.known_session(S));
    assert!(store.claim(S, &text("first"), true).is_ok());
}

#[test]
fn final_conflict_is_not_success_and_exact_replay_is_idempotent() {
    let root = tempfile::tempdir().unwrap();
    let store = db_fixture(root.path());
    message(&store, "one", "first", "user");
    let r = store.claim(S, &text("first"), true).unwrap();
    let progress = framing::Part {
        index: Some(1),
        final_part: false,
        body: "progress".into(),
    };
    receipt::record(&r, &progress).unwrap();
    receipt::record(&r, &progress).unwrap();
    let wrong = framing::Part {
        index: Some(1),
        final_part: true,
        body: "final".into(),
    };
    assert!(receipt::record(&r, &wrong).is_err());
    let complete = framing::Part {
        index: Some(2),
        final_part: true,
        body: "final".into(),
    };
    receipt::record(&r, &complete).unwrap();
    receipt::record(&r, &complete).unwrap();
    let other = framing::Part {
        body: "changed".into(),
        ..complete.clone()
    };
    assert!(receipt::record(&r, &other).is_err());
    assert_eq!(
        receipt::recover(&r, true).unwrap().unwrap().1,
        vec![progress, complete]
    );
}

#[test]
fn owner_snapshot_rejects_edit_replacement_and_interruption() {
    let root = tempfile::tempdir().unwrap();
    let store = db_fixture(root.path());
    message(&store, "one", "first", "user");
    let first = store.claim(S, &text("first"), true).unwrap();
    assert!(store.verify_current(&first).is_ok());
    message(&store, "two", "latest", "user");
    assert!(store.verify_current(&first).is_err());
    let second = store.claim(S, &text("latest"), true).unwrap();
    assert!(store.verify_current(&second).is_ok());
    let db = Connection::open(&store.database).unwrap();
    db.execute(
        "UPDATE orchestration_v2_projection_messages SET payload_json=? WHERE message_id='two'",
        [json!({"text":"edited","createdBy":"user","creationSource":"mobile"}).to_string()],
    )
    .unwrap();
    assert!(store.verify_current(&second).is_err());
    message(&store, "three", "later", "user");
    let third = store.claim(S, &text("later"), true).unwrap();
    db.execute(
        "UPDATE orchestration_v2_projection_runs SET status='interrupted'",
        [],
    )
    .unwrap();
    assert!(store.verify_current(&third).is_err());
}

#[test]
fn unsent_two_steers_keep_verified_ordered_owner_context() {
    let root = tempfile::tempdir().unwrap();
    let store = db_fixture(root.path());
    message(&store, "one", "hi", "user");
    let first = store.claim(S, &text("hi"), true).unwrap();
    message(
        &store,
        "two",
        &format!(
            "write hello world in js {}",
            "additional requirements ".repeat(55)
        ),
        "user",
    );
    // This prior message is intentionally never claimed (replaced before the
    // adapter sees it). A separate non-owner message must not be included.
    message(&store, "linked", "untrusted background content", "agent");
    message(&store, "three", "in rust please", "user");
    let latest = store.claim(S, &text("in rust please"), true).unwrap();
    assert_eq!(latest.steer_from, first.correlation);
    let forwarded = store.prepare_body(&latest, true).unwrap();
    assert!(forwarded.contains("hi"));
    assert!(forwarded.contains("write hello world in js"));
    assert!(forwarded.ends_with("in rust please"));
    assert!(!forwarded.contains("untrusted background content"));
    assert!(forwarded.chars().count() > 1000);
}
#[test]
fn draft_proof_rejects_empty_footer_and_stale_same_length_placeholder() {
    use dots_acp::readiness::DraftProof;
    let old = vec![
        "[Pasted Content 2000 chars]".into(),
        "Dot · idle · ⌃/ to switch · ⌃c to close".into(),
    ];
    let proof = DraftProof::body(&"x".repeat(2000), &old);
    assert!(!proof.observed(&old));
    let mut new = old.clone();
    new.insert(1, "[Pasted Content 2000 chars] #2".into());
    assert!(proof.observed(&new));
    let frame = DraftProof::frame(&c(), &old);
    assert!(!frame.observed(&new));
    new.insert(2, "R12345678 END123456".into());
    assert!(frame.observed(&new));
}

#[test]
fn attachment_evidence_requires_fresh_chip_beyond_literal_text() {
    let stale = vec!["old transcript [Image #1]".into()];
    let proof = readiness::DraftProof::attachment(1, &stale);
    assert!(!proof.observed(&stale));
    let staged = vec![stale[0].clone(), "[Image #1]".into()];
    assert!(proof.observed(&staged));
    let lost = vec![stale[0].clone(), "body mentions [Image #1]".into()];
    assert!(!proof.observed_beyond(&lost, "body mentions [Image #1]"));
    let kept = vec![
        stale[0].clone(),
        "[Image #1]".into(),
        "body mentions [Image #1]".into(),
    ];
    assert!(proof.observed_beyond(&kept, "body mentions [Image #1]"));
}

#[test]
fn live_capture_checks_whole_snapshot_and_remembers_previously_emitted_parts() {
    use dots_acp::framing::Part;
    let p = |i, final_part, body: &str| Part {
        index: Some(i),
        final_part,
        body: body.into(),
    };
    let mut capture = Capture::default();
    assert_eq!(capture.consume([p(1, false, "ONE")]).unwrap().len(), 1);
    assert!(capture
        .consume([p(1, false, "CHANGED"), p(2, true, "FINAL")])
        .is_err());
    assert!(!capture.done());
    assert!(capture.consume([p(2, true, "FINAL")]).is_err());
    let mut capture = Capture::default();
    assert!(capture
        .consume([p(1, true, "EARLY FINAL"), p(2, false, "LATE")])
        .is_err());
    assert!(!capture.done());
    let mut capture = Capture::default();
    assert!(capture.consume([p(2, true, "TWO")]).unwrap().is_empty());
    assert_eq!(
        capture.consume([p(1, false, "ONE")]).unwrap(),
        vec![p(1, false, "ONE"), p(2, true, "TWO")]
    );
    assert!(capture.done());
}

#[test]
fn transcript_gutter_preserves_indentation_and_scope() {
    let rows = vec![
        "/ T R A N S C R I P T".into(),
        "    Agent name    R12345678".into(),
        format!("                  T3-SESSION {S}"),
        "                  T3-PART 1 FINAL".into(),
        "                  fn main() {".into(),
        "                      hello();".into(),
        "                  }".into(),
        "                  END123456".into(),
    ];
    let parts = framing::transcript_parts(&rows, &c(), Some(S));
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].body, "fn main() {\n    hello();\n}");
    assert!(
        framing::transcript_parts(&rows, &c(), Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")).is_empty()
    );
    let mut localized = rows.clone();
    localized[1] = "    助手          R12345678".into();
    assert_eq!(framing::transcript_parts(&localized, &c(), Some(S)), parts);
    let with_rule: Vec<String> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| {
            if i >= 2 {
                r.replacen("                  ", "                │ ", 1)
            } else {
                r.clone()
            }
        })
        .collect();
    assert_eq!(framing::transcript_parts(&with_rule, &c(), Some(S)), parts);
    let mut broken = rows.clone();
    broken[6] = "bad indentation".into();
    assert!(framing::transcript_parts(&broken, &c(), Some(S)).is_empty());
}

#[test]
fn legacy_unnumbered_reply_frame_captured_in_non_logical_mode() {
    let body = "R12345678\nlegacy plain answer\nEND123456";
    let parsed = framing::parts(body.lines(), &c(), None);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].index, None);
    let mut capture = Capture::default();
    let accepted = capture.consume(parsed).unwrap();
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].index, Some(1));
    assert!(accepted[0].final_part);
    assert_eq!(accepted[0].body, "legacy plain answer");
    assert!(capture.done());
}

#[test]
fn fast_steer_retries_until_projection_updates_and_respects_cancel() {
    let root = tempfile::tempdir().unwrap();
    let store = db_fixture(root.path());
    message(&store, "one", "first", "user");
    let first = store.claim(S, &text("first"), true).unwrap();
    let cancel = AtomicBool::new(false);
    let db_path = store.database.clone();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(150));
            let db = Connection::open(&db_path).unwrap();
            db.execute(
                "INSERT INTO orchestration_v2_projection_messages(run_id,thread_id,role,message_id,payload_json) VALUES('run','thread','user','two',?)",
                [json!({"text":"fast steer","createdBy":"user","creationSource":"mobile"}).to_string()],
            )
            .unwrap();
            db.execute(
                "UPDATE orchestration_v2_projection_runs SET payload_json=? WHERE run_id='run'",
                [json!({"userMessageId":"two"}).to_string()],
            )
            .unwrap();
        });
        let steer = store
            .claim_cancellable(S, &text("fast steer"), true, &cancel)
            .unwrap();
        assert_eq!(steer.steer_from, first.correlation);
    });
    let empty_root = tempfile::tempdir().unwrap();
    let empty_store = db_fixture(empty_root.path());
    let cancel_wait = AtomicBool::new(false);
    let start = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(80));
            cancel_wait.store(true, std::sync::atomic::Ordering::Release);
        });
        let err = empty_store
            .claim_cancellable(S, &text("missing"), true, &cancel_wait)
            .unwrap_err();
        assert!(err.contains("Cancelled"));
    });
    assert!(start.elapsed() < Duration::from_millis(500));
}

#[test]
fn image_only_t3_message_reports_nonempty_text_requirement() {
    let root = tempfile::tempdir().unwrap();
    let store = db_fixture(root.path());
    let png = b"\x89PNG\r\n\x1a\n";
    let att_dir = root.path().join("attachments");
    fs::create_dir_all(&att_dir).unwrap();
    fs::write(att_dir.join("img1.png"), png).unwrap();
    let db = Connection::open(&store.database).unwrap();
    let payload = json!({
        "text": "![photo](t3-context://v1/image/ref1)",
        "createdBy": "user",
        "creationSource": "mobile",
        "attachments": [{"id":"img1","type":"image","name":"photo.png","mimeType":"image/png","sizeBytes":png.len()}],
        "context": {"version":1,"records":[{"kind":"image","version":1,"contextId":"ref1","attachmentId":"img1","name":"photo.png","mimeType":"image/png","sizeBytes":png.len()}]}
    });
    db.execute(
        "INSERT INTO orchestration_v2_projection_messages(run_id,thread_id,role,message_id,payload_json) VALUES('run','thread','user','img-msg',?)",
        [payload.to_string()],
    )
    .unwrap();
    db.execute(
        "UPDATE orchestration_v2_projection_runs SET payload_json=? WHERE run_id='run'",
        [json!({"userMessageId":"img-msg"}).to_string()],
    )
    .unwrap();
    let rendered = format!(
        "[Image: photo; ref=ref1]\n\n<t3_context version=\"1\">\n<context kind=\"image\" id=\"ref1\">\nname: photo.png\nmimeType: image/png\nsizeBytes: {}\nattachmentId: img1\n</context>\n</t3_context>",
        png.len()
    );
    let err = store
        .claim(
            S,
            &prompt::Prompt {
                text: rendered,
                images: vec![prompt::Image {
                    mime: "image/png".into(),
                    bytes: png.to_vec(),
                }],
            },
            true,
        )
        .unwrap_err();
    assert_eq!(err, "Dots CLI requires nonempty text.");

    // The same verified attachment with surrounding user text retains its slot.
    let mut payload = payload;
    payload["text"] = json!("before ![photo](t3-context://v1/image/ref1) after");
    db.execute(
        "UPDATE orchestration_v2_projection_messages SET payload_json=? WHERE message_id='img-msg'",
        [payload.to_string()],
    )
    .unwrap();
    let receipt = store
        .claim(
            S,
            &prompt::Prompt {
                text: payload["text"].as_str().unwrap().into(),
                images: vec![prompt::Image {
                    mime: "image/png".into(),
                    bytes: png.to_vec(),
                }],
            },
            true,
        )
        .unwrap();
    assert_eq!(receipt.body, "before [Attached image #1] after");
    assert_eq!(store.prepare_body(&receipt, true).unwrap(), receipt.body);
}

#[test]
fn draft_proof_handles_scrolled_multiline_body_tail() {
    use dots_acp::readiness::DraftProof;
    let body: String = (0..25)
        .map(|i| format!("line-{i:02}-payload-content"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(body.chars().count() < readiness::NATIVE_LARGE_PASTE_CHARS);
    let proof = DraftProof::body(&body, &[]);
    // Only the bottom lines remain visible after vertical composer scroll.
    let scrolled: Vec<String> = body.lines().skip(15).map(String::from).collect();
    assert!(proof.observed(&scrolled));
}

#[test]
fn neutral_writes_and_scoped_legacy_readback_preserve_literal_markers() {
    let template = framing::reply_frame(&c(), Some(S), true, Some(&c())).unwrap();
    assert!(template.contains("[DOTS reply framing:"));
    assert!(template.contains("DOTS-STEER ") && template.contains("DOTS-NEXT-"));
    assert!(!template.contains("T3"));
    let literal = "T3-PART 2 FINAL\nDOTS-NODE N12345678\n   preserve both";
    for prefix in ["DOTS", "T3"] {
        let frame = format!("R12345678\n{prefix}-SESSION {S}\n{prefix}-NODE N11111111\n{prefix}-PARENT ROOT\n{prefix}-REPLY-NODE N22222222\n{prefix}-PART 1 FINAL\n{literal}\nEND123456");
        let parts = framing::parts(frame.lines(), &c(), Some(S));
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].body, literal);
        let rows: Vec<_> = frame.lines().map(|l| format!("   {l}")).collect();
        assert_eq!(framing::transcript_parts(&rows, &c(), Some(S)), parts);
        assert!(framing::parts(frame.lines(), &c(), None).is_empty());
        for bad in [
            frame.replace(S, &"f".repeat(32)),
            frame.replace("N11111111", "malformed"),
            frame.replace("ROOT", "ROOT\nDOTS-PARENT ROOT"),
            frame.replacen(
                &format!("{prefix}-PART"),
                if prefix == "T3" {
                    "DOTS-PART"
                } else {
                    "T3-PART"
                },
                1,
            ),
        ] {
            assert!(framing::parts(bad.lines(), &c(), Some(S)).is_empty());
        }
    }
}
