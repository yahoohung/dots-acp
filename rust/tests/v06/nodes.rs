use super::*;

// ============================================================================
// Suite A: Multi-Conversation `parent_node_id` Context Graph (`TC-NODE-01..11`)
// ============================================================================

/// TC-NODE-01: New session root node creation & framing anchor.
#[test]
fn tc_node_01_new_session_root_node_and_framing_anchor() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({
        "turns": [{
            "mode": "reply",
            "parts": [{"part_index": 1, "final": true, "body": "hello reply"}]
        }]
    }));

    let (res, parts, dispatched) = fx.run_standalone(SESSION_A, "hello session A", true, false);
    assert!(res.is_ok(), "turn 1 failed: {res:?}");
    assert!(dispatched);
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].body, "hello reply");

    let captured = fx.captured_prompts();
    assert_eq!(captured.len(), 1);
    let node = captured[0]["node"]
        .as_str()
        .expect("Turn 1 framing must include DOTS-NODE N<8hex>");
    assert!(is_valid_node_id(node), "invalid node_id format: {node}");
    assert_eq!(
        captured[0]["parent"].as_str(),
        Some("ROOT"),
        "First turn in new session must emit DOTS-PARENT ROOT"
    );

    let db = fx.open_journal_ro();
    assert!(
        table_exists(&db, "message_nodes"),
        "journal must create message_nodes table"
    );
    let mut stmt = db
        .prepare("SELECT node_id, session_id, parent_node_id, role, kind, status FROM message_nodes WHERE session_id=? ORDER BY rowid")
        .unwrap();
    let rows: Vec<(String, String, Option<String>, String, String, String)> = stmt
        .query_map([SESSION_A], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(rows.len(), 2, "expected user + agent rows: {rows:?}");
    assert_eq!(rows[0].0, node);
    assert_eq!(rows[0].2, None);
    assert_eq!(rows[0].3, "user");
    assert_eq!(rows[0].4, "turn");
    assert_eq!(rows[0].5, "confirmed");
    assert!(is_valid_node_id(&rows[1].0));
    assert_eq!(captured[0]["reply_node"], rows[1].0);
    assert_ne!(rows[1].0, rows[0].0);
    assert_eq!(rows[1].2.as_deref(), Some(node));
    assert_eq!(rows[1].3, "agent");
    assert_eq!(rows[1].5, "confirmed");
}

/// TC-NODE-02: Linear multi-turn parent chain within a single session.
#[test]
fn tc_node_02_linear_multi_turn_parent_chain() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({
        "turns": [
            {"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "reply 1"}]},
            {"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "reply 2"}]}
        ]
    }));

    assert!(fx
        .run_standalone(SESSION_A, "turn 1", true, false)
        .0
        .is_ok());
    assert!(fx
        .run_standalone(SESSION_A, "turn 2", true, false)
        .0
        .is_ok());

    let db = fx.open_journal_ro();
    assert!(table_exists(&db, "message_nodes"));
    let agent1: String = db
        .query_row(
            "SELECT node_id FROM message_nodes WHERE session_id=? AND role='agent' ORDER BY rowid ASC LIMIT 1",
            [SESSION_A],
            |r| r.get(0),
        )
        .expect("confirmed agent1 node");

    let captured = fx.captured_prompts();
    assert_eq!(captured.len(), 2);
    let u1 = captured[0]["node"].as_str().expect("U1");
    let u2 = captured[1]["node"].as_str().expect("U2");
    assert_ne!(u1, u2);
    assert_ne!(u2, agent1);
    assert_eq!(
        captured[1]["parent"].as_str(),
        Some(agent1.as_str()),
        "Turn 2 must point DOTS-PARENT to Turn 1's confirmed agent node"
    );
    let edges: Vec<(String, Option<String>, String)> = db.prepare("SELECT node_id,parent_node_id,status FROM message_nodes WHERE session_id=? ORDER BY seq").unwrap().query_map([SESSION_A],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap().map(Result::unwrap).collect();
    let ids = [
        u1,
        agent1.as_str(),
        u2,
        captured[1]["reply_node"].as_str().unwrap(),
    ];
    assert_eq!(edges.len(), 4);
    for (i, row) in edges.iter().enumerate() {
        assert_eq!(row.0, ids[i]);
        assert_eq!(row.1.as_deref(), i.checked_sub(1).map(|j| ids[j]));
        assert_eq!(row.2, "confirmed");
    }
}

/// The peer can only look up a fact using identifiers it actually saw in the native room.
#[test]
fn tc_node_03_interleaved_context_peer() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({"turns":vec![json!({"context_peer":true});7]}));
    for (session, fact) in [
        (SESSION_A, "蘋果"),
        (SESSION_B, "piano"),
        (SESSION_C, "C++"),
    ] {
        let (r, p, _) = fx.run_standalone(session, &format!("set {fact}"), true, false);
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(p[0].body, fact);
    }
    for (session, fact) in [
        (SESSION_B, "piano"),
        (SESSION_A, "蘋果"),
        (SESSION_C, "C++"),
    ] {
        let (r, p, _) = fx.run_standalone(session, "recall", true, false);
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(p[0].body, fact);
    }
    let sent = fx.captured_prompts();
    for (first, next) in [(0, 4), (1, 3), (2, 5)] {
        assert_eq!(sent[first]["parent"], "ROOT");
        assert_eq!(sent[next]["parent"], sent[first]["reply_node"]);
    }
    fs::remove_file(fx.root.path().join("facts.json")).unwrap();
    let (_, p, _) = fx.run_standalone(SESSION_C, "recall", true, false);
    assert_eq!(p[0].body, "context missing");
}

/// TC-NODE-04: Reply-side optional node echo validation (full/partial/reversed), hard-conflict
/// detection (mismatched node/parent, ROOT mismatch, malformed tokens, duplicate node headers),
/// body literal preservation, non-logical mode, and `transcript_parts` gutter stripping.
#[test]
fn tc_node_04_reply_side_node_echo_stripping_conflict_and_transcript_gutter() {
    if isolated_case() {
        return;
    }
    let c = Correlation::new("R12345678", "END123456").unwrap();

    // Case 1: Backward-compatible v0.5.1 reply without node headers.
    let v051 = format!("R12345678\nT3-SESSION {SESSION_A}\nT3-PART 1 FINAL\nclean body\nEND123456");
    let parsed = framing::parts(v051.lines(), &c, Some(SESSION_A));
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].body, "clean body");

    // Case 2: Optional matching echo (full, reversed, only DOTS-NODE, only DOTS-PARENT) accepted & stripped.
    for (label, headers) in [
        ("full", "DOTS-NODE N11111111\nDOTS-PARENT N00000000"),
        ("reversed", "DOTS-PARENT N00000000\nDOTS-NODE N11111111"),
        ("only-node", "DOTS-NODE N11111111"),
        ("only-parent", "DOTS-PARENT N00000000"),
        ("root-parent", "DOTS-PARENT ROOT"),
    ] {
        let echoed = format!(
            "R12345678\nDOTS-SESSION {SESSION_A}\n{headers}\nDOTS-PART 1 FINAL\nbody-{label}\nEND123456"
        );
        let p = framing::parts(echoed.lines(), &c, Some(SESSION_A));
        assert_eq!(
            p.len(),
            1,
            "{label}: optional echoed node headers must be accepted"
        );
        assert_eq!(
            p[0].body,
            format!("body-{label}"),
            "{label}: echoed headers must be stripped from visible body"
        );

        // Verify transcript_parts handles localized speaker + Unicode vertical rule gutter too.
        let mut t_rows = vec![
            "/ T R A N S C R I P T".to_string(),
            "    助手          R12345678".to_string(),
            format!("                │ DOTS-SESSION {SESSION_A}"),
        ];
        for h in headers.lines() {
            t_rows.push(format!("                │ {h}"));
        }
        t_rows.extend([
            "                │ DOTS-PART 1 FINAL".to_string(),
            "                │ fn main() {".to_string(),
            "                │     ok();".to_string(),
            "                │ }".to_string(),
            "                │ END123456".to_string(),
        ]);
        let tp = framing::transcript_parts(&t_rows, &c, Some(SESSION_A));
        assert_eq!(
            tp.len(),
            1,
            "{label}: transcript_parts must strip optional node headers with gutter"
        );
        assert_eq!(tp[0].body, "fn main() {\n    ok();\n}");
    }

    // Case 4: Body quoting literal DOTS-PARENT inside Markdown code fence is preserved verbatim.
    let quoted = format!(
        "R12345678\nDOTS-SESSION {SESSION_A}\nDOTS-PART 1 FINAL\n```text\nDOTS-PARENT N99999999\n```\nEND123456"
    );
    let parsed_quoted = framing::parts(quoted.lines(), &c, Some(SESSION_A));
    assert_eq!(parsed_quoted.len(), 1);
    assert!(parsed_quoted[0].body.contains("DOTS-PARENT N99999999"));

    // Case 5: Legacy non-logical mode (`session = None`) does not crash on DOTS-NODE lines.
    let non_logical = "R12345678\nDOTS-NODE N11111111\nDOTS-PART 1 FINAL\nlegacy\nEND123456";
    let _ = framing::parts(non_logical.lines(), &c, None);
}

#[test]
fn tc_node_04_conflicting_headers_fail_immediately() {
    if isolated_case() {
        return;
    }

    // Case 3: Contradictory / malformed / duplicate node headers under matching R + DOTS-SESSION
    // MUST fail fast as hard integrity conflict (code 46), never idle-timeout or emit to client.
    let _env = EnvGuard::set(&[("DOTS_ACP_IDLE_TIMEOUT_S", Some("5"))]);
    for (case_name, bad_headers) in [
        (
            "mismatched-parent",
            json!(["DOTS-NODE {node}", "DOTS-PARENT N99999999"]),
        ),
        (
            "mismatched-node",
            json!(["DOTS-NODE N88888888", "DOTS-PARENT ROOT"]),
        ),
        ("wrong-reply", json!(["DOTS-REPLY-NODE Nzzzzzzzz"])),
        ("malformed-short", json!(["DOTS-NODE N123"])),
        ("malformed-no-space", json!(["DOTS-NODE{node}"])),
        ("missing-reply-node", json!(["DOTS-REPLY-NODE"])),
        (
            "duplicate-reply",
            json!([
                "DOTS-REPLY-NODE {reply_node}",
                "DOTS-REPLY-NODE {reply_node}"
            ]),
        ),
        ("malformed-upper", json!(["DOTS-NODE NABCDEF01"])),
        ("malformed-nonhex", json!(["DOTS-PARENT Nzzzzzzzz"])),
        (
            "duplicate-node",
            json!(["DOTS-NODE {node}", "DOTS-NODE N77777777"]),
        ),
    ] {
        let fx = MultiSessionFixture::new();
        fx.set_plan(json!({
            "turns": [{
                "mode": "reply",
                "parts": [{
                    "part_index": 1,
                    "final": true,
                    "extra_headers": bad_headers,
                    "body": "must not emit"
                }],
                "hold_s": 7.0
            }]
        }));
        let (res, emitted, _) = fx.run_standalone(SESSION_A, "check conflict", true, false);
        // Measure from the synthetic peer receiving Enter, excluding startup.
        let elapsed = fs::metadata(fx.root.path().join("captured_prompts.jsonl"))
            .unwrap()
            .modified()
            .unwrap()
            .elapsed()
            .unwrap();
        let err = res.expect_err(&format!("{case_name}: must fail as integrity conflict"));
        assert!(
            emitted.is_empty(),
            "{case_name}: conflicting reply must never be emitted"
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "{case_name}: expected immediate integrity conflict after Enter (took {elapsed:?}; err={err})"
        );
        assert!(
            err.to_lowercase().contains("conflict") || err.to_lowercase().contains("mismatch"),
            "{case_name}: error must identify node/fragment conflict, got: {err}"
        );
    }
}

/// TC-NODE-05: Steer DAG lineage & pre-submit steer failure safety + Turn 3 chaining to A2.
#[test]
fn tc_node_05_steer_dag_lineage_and_pre_submit_steer_failure() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    // Turn 0 confirms A0.
    // Turn 1 (U1) disconnects immediately -> engine auto-readback consumes slot 2.
    // Turn 2b (steer) hits `non_empty_composer` (code 50, NOT retried by connect_ready) -> must NOT mark U1 superseded.
    // Turn 2a (steer) succeeds -> U2.parent = A0, U2.steered_from = U1, U1.status = superseded, A2.parent = U2.
    // Turn 3 verifies DOTS-PARENT == A2.
    fx.set_plan(json!({
        "turns": [
            {"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "A0 done"}]},
            {"mode": "reply", "parts": [], "disconnect_immediately": true},
            {"mode": "transcript_readback", "rows": []},
            {"mode": "non_empty_composer"},
            {"mode": "reply", "initial_status": "working", "parts": [{"part_index": 1, "final": true, "body": "A2 steered"}]},
            {"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "A3 after steer"}]}
        ]
    }));

    fx.add_t3_message("thread-a", "run-a", "m0", "initial question", "user");
    assert!(fx
        .run_engine_with(
            &fx.t3_engine(),
            SESSION_A,
            text_prompt("initial question"),
            true,
            false,
            &AtomicBool::new(false)
        )
        .0
        .is_ok());

    {
        let conn = Connection::open(&fx.store.database).unwrap();
        conn.execute(
            "UPDATE orchestration_v2_projection_runs SET status='completed' WHERE run_id='run-a'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_runs VALUES('pt-a',?,'thread-a','run-a2','running',?)",
            params![receipt::DEFAULT_PROVIDER, json!({"userMessageId":"m1"}).to_string()],
        )
        .unwrap();
    }
    fx.add_t3_message("thread-a", "run-a2", "m1", "first active", "user");
    let (r1, _, _) = fx.run_engine_with(
        &fx.t3_engine(),
        SESSION_A,
        text_prompt("first active"),
        true,
        false,
        &AtomicBool::new(false),
    );
    assert!(r1.is_err());

    // Pre-submit failing steer (code 50 -> may_have_sent = false).
    fx.add_t3_message("thread-a", "run-a2", "m2-fail", "steer fail", "user");
    let (r2_fail, _, disp_fail) = fx.run_engine_with(
        &fx.t3_engine(),
        SESSION_A,
        text_prompt("steer fail"),
        true,
        false,
        &AtomicBool::new(false),
    );
    assert!(
        r2_fail.is_err() && !disp_fail,
        "pre-submit steer must fail before dispatch"
    );

    let db = fx.open_journal_ro();
    assert!(
        table_exists(&db, "message_nodes"),
        "journal must create message_nodes table"
    );
    let a0: String = db
        .query_row(
            "SELECT node_id FROM message_nodes WHERE session_id=? AND role='agent' AND status='confirmed' ORDER BY rowid DESC LIMIT 1",
            [SESSION_A],
            |r| r.get(0),
        )
        .expect("A0 confirmed");
    let u1_status_before: String = db
        .query_row(
            "SELECT status FROM message_nodes WHERE session_id=? AND role='user' AND status!='cancelled' ORDER BY rowid DESC LIMIT 1",
            [SESSION_A],
            |r| r.get(0),
        )
        .expect("U1 row");
    assert_ne!(
        u1_status_before, "superseded",
        "pre-submit steer failure must NOT mark U1 superseded"
    );

    // Succeeding steer.
    fx.add_t3_message("thread-a", "run-a2", "m2-ok", "steer succeed", "user");
    let (r2_ok, _, _) = fx.run_engine_with(
        &fx.t3_engine(),
        SESSION_A,
        text_prompt("steer succeed"),
        true,
        false,
        &AtomicBool::new(false),
    );
    assert!(r2_ok.is_ok(), "steer turn should succeed: {r2_ok:?}");

    let captured = fx.captured_prompts();
    let steer_cap = captured.last().unwrap();
    assert_eq!(steer_cap["steer"], captured[1]["head"]);
    assert_eq!(
        steer_cap["parent"].as_str(),
        Some(a0.as_str()),
        "steer turn must set DOTS-PARENT to last confirmed node A0"
    );
    let u2_node = steer_cap["node"].as_str().unwrap();
    let (u2_parent, u2_steered_from): (Option<String>, Option<String>) = db
        .query_row(
            "SELECT parent_node_id, steered_from_node_id FROM message_nodes WHERE node_id=?",
            [u2_node],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(u2_parent.as_deref(), Some(a0.as_str()));
    let u1_id = u2_steered_from.expect("steered_from_node_id must point to U1");
    assert_eq!(u1_id, captured[1]["node"]);
    let u1_status_after: String = db
        .query_row(
            "SELECT status FROM message_nodes WHERE node_id=?",
            [&u1_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(u1_status_after, "superseded");
    let (a2_node, a2_parent): (String, Option<String>) = db
        .query_row(
            "SELECT node_id, parent_node_id FROM message_nodes WHERE session_id=? AND role='agent' AND status='confirmed' ORDER BY rowid DESC LIMIT 1",
            [SESSION_A],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(a2_parent.as_deref(), Some(u2_node));

    // Turn 3 after steer must anchor to A2.
    {
        let conn = Connection::open(&fx.store.database).unwrap();
        conn.execute(
            "UPDATE orchestration_v2_projection_runs SET status='completed' WHERE run_id='run-a2'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_runs VALUES('pt-a',?,'thread-a','run-a3','running',?)",
            params![receipt::DEFAULT_PROVIDER, json!({"userMessageId":"m3"}).to_string()],
        )
        .unwrap();
    }
    fx.add_t3_message("thread-a", "run-a3", "m3", "turn 3 after steer", "user");
    assert!(fx
        .run_engine_with(
            &fx.t3_engine(),
            SESSION_A,
            text_prompt("turn 3 after steer"),
            true,
            false,
            &AtomicBool::new(false)
        )
        .0
        .is_ok());
    assert_eq!(
        fx.captured_prompts().last().unwrap()["parent"].as_str(),
        Some(a2_node.as_str()),
        "Turn 3 must anchor DOTS-PARENT to A2"
    );
}

/// TC-NODE-06: Uncertain delivery is never promoted to confirmed parent.
#[test]
fn tc_node_06_uncertain_delivery_never_promoted_to_confirmed_parent() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({
        "turns": [
            {"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "A1 ok"}]},
            {"mode": "reply", "parts": [], "disconnect_immediately": true},
            {"mode": "transcript_readback", "rows": []},
            {"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "A3 ok"}]}
        ]
    }));

    assert!(fx
        .run_standalone(SESSION_A, "turn 1", true, false)
        .0
        .is_ok());
    let (r2, _, dispatched2) = fx.run_standalone(SESSION_A, "turn 2 uncertain", true, false);
    assert!(r2.is_err());
    assert!(dispatched2);
    assert!(fx.standalone_engine().unresolved_delivery(SESSION_A));

    let db = fx.open_journal_ro();
    assert!(table_exists(&db, "message_nodes"));
    let a1: String = db
        .query_row(
            "SELECT node_id FROM message_nodes WHERE session_id=? AND role='agent' AND status='confirmed' ORDER BY rowid DESC LIMIT 1",
            [SESSION_A],
            |r| r.get(0),
        )
        .expect("A1 confirmed");
    let u2_status: String = db
        .query_row(
            "SELECT status FROM message_nodes WHERE session_id=? AND role='user' ORDER BY rowid DESC LIMIT 1",
            [SESSION_A],
            |r| r.get(0),
        )
        .expect("U2 row");
    assert_eq!(u2_status, "uncertain");

    assert!(fx
        .run_standalone(SESSION_A, "turn 3", true, false)
        .0
        .is_ok());
    assert_eq!(
        fx.captured_prompts().last().unwrap()["parent"].as_str(),
        Some(a1.as_str()),
        "Turn 3 must point to last confirmed A1, never the uncertain U2 node"
    );
}

/// TC-NODE-07: Queue cancellation (pre-dispatch head cancel with queued follower & ACP v2 `$/cancel_request`).
#[test]
fn tc_node_07_queue_cancellation_v2_and_pre_dispatch_head_cancel() {
    if isolated_case() {
        return;
    }
    // Subcase A: Engine pre-dispatch cancel of U2 while A1 is confirmed, followed by U3.
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({
        "turns": [
            {"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "A1 ok"}]},
            {"mode": "stall_write", "hold_s": 3.0},
            {"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "A3 ok"}]}
        ]
    }));

    assert!(fx
        .run_standalone(SESSION_A, "turn 1", true, false)
        .0
        .is_ok());

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_trigger = cancel.clone();
    let write_started = fx.root.path().join("write-started");
    let bg = thread::spawn(move || {
        wait_until(|| write_started.exists());
        cancel_trigger.store(true, Ordering::Release);
    });
    let (r2, _, dispatched2) = fx.run_engine_with(
        &fx.standalone_engine(),
        SESSION_A,
        text_prompt("turn 2 cancelled pre-dispatch"),
        true,
        false,
        &cancel,
    );
    bg.join().unwrap();
    assert!(r2.is_err() && !dispatched2);

    assert!(fx
        .run_standalone(SESSION_A, "turn 3", true, false)
        .0
        .is_ok());
    let db = fx.open_journal_ro();
    assert!(table_exists(&db, "message_nodes"));
    let a1: String = db
        .query_row(
            "SELECT node_id FROM message_nodes WHERE session_id=? AND role='agent' AND status='confirmed' ORDER BY rowid ASC LIMIT 1",
            [SESSION_A],
            |r| r.get(0),
        )
        .expect("A1 node");
    assert_eq!(
        fx.captured_prompts().last().unwrap()["parent"].as_str(),
        Some(a1.as_str()),
        "U3 after pre-dispatch cancelled U2 must resolve DOTS-PARENT to A1"
    );
    let cancelled_count: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM message_nodes WHERE session_id=? AND status='cancelled'",
            [SESSION_A],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        cancelled_count, 1,
        "pre-dispatch cancelled U2 must be recorded with status='cancelled'"
    );
}

#[test]
fn tc_node_07_v2_cancel_before_insertion() {
    if isolated_case() {
        return;
    }

    // Subcase B: ACP v2 `$/cancel_request` cancels queued U2 while Turn 1 holds head; U2 never dispatched; U3 -> A1, A3 -> U3.
    let tmp = tempfile::tempdir().unwrap();
    let state = State::open(tmp.path().join("v2-state")).unwrap();
    let (gate_started_tx, gate_started_rx) = mpsc::channel();
    let (gate_release_tx, gate_release_rx) = mpsc::channel();
    let seen_prompts = Arc::new(Mutex::new(Vec::<String>::new()));

    struct GatedBackend {
        started: Mutex<Option<mpsc::Sender<()>>>,
        release: Mutex<Option<mpsc::Receiver<()>>>,
        seen: Arc<Mutex<Vec<String>>>,
    }
    impl Backend for GatedBackend {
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
            self.seen.lock().unwrap().push(e.prompt.text.clone());
            if e.prompt.text == "u1" {
                if let Some(tx) = self.started.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release.lock().unwrap().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(3));
                }
            }
            emit(Part {
                index: Some(1),
                final_part: true,
                body: format!("reply:{}", e.prompt.text),
            });
            Ok(None)
        }
    }

    let backend = Arc::new(GatedBackend {
        started: Mutex::new(Some(gate_started_tx)),
        release: Mutex::new(Some(gate_release_rx)),
        seen: seen_prompts.clone(),
    });
    let mut client = V2Client::start(backend, state, false);
    let sid = client.init_and_new_session(tmp.path(), json!([]));

    client.send(json!({"jsonrpc":"2.0","id":10,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"u1"}]}}));
    gate_started_rx
        .recv_timeout(Duration::from_secs(3))
        .unwrap();
    client.send(json!({"jsonrpc":"2.0","id":11,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"u2-cancel-me"}]}}));
    client.send(json!({"jsonrpc":"2.0","id":12,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"u3"}]}}));
    client.send(json!({"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":11}}));
    client.send(json!({"jsonrpc":"2.0","id":13,"method":"session/list","params":{}}));
    let mut msgs = Vec::new();
    loop {
        let v = client.recv();
        if v["id"] == 13 {
            assert!(v["result"].is_object(), "{v}");
            break;
        }
        msgs.push(v);
    }
    gate_release_tx.send(()).unwrap();
    for _ in 0..40 {
        let v = client.recv();
        let done = v["params"]["update"]["sessionUpdate"] == "agent_message"
            && v["params"]["update"]["content"][0]["text"] == "reply:u3";
        msgs.push(v);
        if done {
            break;
        }
    }
    client.close();
    assert!(
        msgs.iter()
            .any(|m| m["id"] == 11 && m["error"]["code"] == -32800),
        "{msgs:?}"
    );

    assert!(
        !seen_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p == "u2-cancel-me"),
        "cancelled queued U2 must never reach backend.execute()"
    );
    let a1_node = msgs
        .iter()
        .find(|m| {
            m["params"]["update"]["sessionUpdate"] == "agent_message"
                && m["params"]["update"]["content"][0]["text"] == "reply:u1"
        })
        .and_then(|m| {
            m["params"]["update"]["_meta"]["io.github.yahoohung/dotsCli"]["nodeId"].as_str()
        })
        .expect(
            "v2 agent_message for u1 must expose _meta[\"io.github.yahoohung/dotsCli\"].nodeId",
        );
    let u3_msg = msgs
        .iter()
        .find(|m| {
            m["params"]["update"]["sessionUpdate"] == "user_message"
                && m["params"]["update"]["content"][0]["text"] == "u3"
        })
        .unwrap();
    let u3_node = u3_msg["params"]["update"]["_meta"]["io.github.yahoohung/dotsCli"]["nodeId"]
        .as_str()
        .expect("u3 nodeId");
    let u3_parent = u3_msg["params"]["update"]["_meta"]["io.github.yahoohung/dotsCli"]
        ["parentNodeId"]
        .as_str()
        .expect("u3 parentNodeId");
    let a3_parent = msgs
        .iter()
        .find(|m| {
            m["params"]["update"]["sessionUpdate"] == "agent_message"
                && m["params"]["update"]["content"][0]["text"] == "reply:u3"
        })
        .and_then(|m| {
            m["params"]["update"]["_meta"]["io.github.yahoohung/dotsCli"]["parentNodeId"].as_str()
        })
        .expect("a3 parentNodeId");
    assert_eq!(u3_parent, a1_node);
    assert_eq!(a3_parent, u3_node);
}

/// TC-NODE-08: Persistence across restart & transactionally consistent 7-day prune policy.
#[test]
fn tc_node_08_restart_persistence_and_transactional_7_day_prune() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({
        "turns": [
            {"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "A0"}]},
            {"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "A1"}]},
            {"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "B1 triggers prune"}]},
            {"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "A2 after restart"}]}
        ]
    }));

    assert!(fx.run_standalone(SESSION_A, "a0", true, false).0.is_ok());
    assert!(fx.run_standalone(SESSION_A, "a1", true, false).0.is_ok());

    let db_rw = Connection::open(fx.store.state.journal()).unwrap();
    assert!(table_exists(&db_rw, "message_nodes"));
    assert!(table_exists(&db_rw, "reply_checkpoints"));
    assert!(table_exists(&db_rw, "input_chunks"));

    let old_ts: i64 = 1_000_000;
    let a1_node: String = db_rw
        .query_row(
            "SELECT node_id FROM message_nodes WHERE session_id=? AND role='agent' AND status='confirmed' ORDER BY rowid DESC LIMIT 1",
            [SESSION_A],
            |r| r.get(0),
        )
        .unwrap();
    db_rw
        .execute("UPDATE receipts SET created=?", [old_ts])
        .unwrap();
    db_rw
        .execute("UPDATE message_nodes SET created=?", [old_ts])
        .unwrap();

    // Seed expired Session C paused_more checkpoint + input_chunks + reply_parts + receipts (>7d, NOT active),
    // and live active-turn.json for Session D (>7d, MUST survive).
    let active_corr = Correlation::new("Rdddddddd", "ENDdddddd").unwrap();
    fx.store.state.mark_active(&active_corr).unwrap();
    db_rw
        .execute(
            "INSERT INTO receipts VALUES('run-c-exp',?,?,?,?)",
            params![SESSION_C, "Rcccccccc", "ENDcccccc", old_ts],
        )
        .unwrap();
    db_rw
        .execute(
            "INSERT INTO reply_parts VALUES('run-c-exp',1,0,'stale partial')",
            [],
        )
        .unwrap();
    db_rw
        .execute(
            "INSERT INTO reply_checkpoints(root_run_id,latest_run_id,session_id,node_id,last_part,total_bytes,tail_sha256,tail_anchor,continuation_round,status,updated) VALUES('run-c-exp','run-c-exp',?,'Ncccccccc',1,13,'abc','stale anchor',0,'paused_more',?)",
            params![SESSION_C, old_ts],
        )
        .unwrap();
    db_rw
        .execute(
            "INSERT INTO input_chunks(group_id,session_id,node_id,chunk_index,total_chunks,sha256,state,updated) VALUES('grp-exp',?,'Ncccccccc',1,2,'deadbeef','uncertain',?)",
            params![SESSION_C, old_ts],
        )
        .unwrap();
    db_rw
        .execute(
            "INSERT INTO receipts VALUES('run-d-live',?,?,?,?)",
            params![SESSION_D, active_corr.head, active_corr.tail, old_ts],
        )
        .unwrap();
    db_rw
        .execute(
            "INSERT INTO message_nodes(node_id,session_id,parent_node_id,run_id,role,kind,status,created) VALUES('Ndddddddd',?,NULL,'run-d-live','user','turn','dispatched',?)",
            params![SESSION_D, old_ts],
        )
        .unwrap();
    db_rw
        .execute(
            "INSERT INTO receipt_session_scopes VALUES('run-d-live',?)",
            [SESSION_D],
        )
        .unwrap();
    db_rw
        .execute("INSERT INTO dispatched VALUES('run-d-live')", [])
        .unwrap();
    db_rw.execute_batch("CREATE TRIGGER fail_prune BEFORE DELETE ON input_chunks BEGIN SELECT RAISE(ABORT,'prune rollback'); END;").unwrap();
    assert!(fx
        .run_standalone(SESSION_B, "injected rollback", true, false)
        .0
        .is_err());
    assert_eq!(fx.captured_prompts().len(), 2);
    for table in [
        "receipts",
        "reply_parts",
        "reply_checkpoints",
        "input_chunks",
    ] {
        let key = match table {
            "reply_checkpoints" => "root_run_id='run-c-exp'",
            "input_chunks" => "group_id='grp-exp'",
            _ => "run_id='run-c-exp'",
        };
        let n: i64 = db_rw
            .query_row(
                &format!("SELECT count(*) FROM {table} WHERE {key}"),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "{table} changed after rollback");
    }
    db_rw.execute_batch("DROP TRIGGER fail_prune").unwrap();
    drop(db_rw);

    // Trigger prune via Session B reservation.
    assert!(fx.run_standalone(SESSION_B, "b1", true, false).0.is_ok());

    let db = fx.open_journal_ro();
    let a1_kept: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM message_nodes WHERE node_id=?)",
            [&a1_node],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        a1_kept,
        "Session A latest confirmed head must survive prune indefinitely"
    );
    let d_kept: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM message_nodes WHERE node_id='Ndddddddd')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(d_kept, "Live active-turn.json node must survive prune");

    for (label, sql) in [
        (
            "receipts",
            "SELECT NOT EXISTS(SELECT 1 FROM receipts WHERE run_id='run-c-exp')",
        ),
        (
            "reply_parts",
            "SELECT NOT EXISTS(SELECT 1 FROM reply_parts WHERE run_id='run-c-exp')",
        ),
        (
            "reply_checkpoints",
            "SELECT NOT EXISTS(SELECT 1 FROM reply_checkpoints WHERE root_run_id='run-c-exp')",
        ),
        (
            "input_chunks",
            "SELECT NOT EXISTS(SELECT 1 FROM input_chunks WHERE group_id='grp-exp')",
        ),
    ] {
        let gone: bool = db.query_row(sql, [], |r| r.get(0)).unwrap();
        assert!(
            gone,
            "Expired >7d non-active {label} must be pruned atomically"
        );
    }
    drop(db);

    // Simulate restart by creating a fresh engine on same state dir and sending Session A Turn 2.
    fx.store.state.clear_active(&active_corr).unwrap();
    let fresh = fx.standalone_engine();
    assert!(fx
        .run_engine_with(
            &fresh,
            SESSION_A,
            text_prompt("a2 after restart"),
            true,
            false,
            &AtomicBool::new(false)
        )
        .0
        .is_ok());
    assert_eq!(
        fx.captured_prompts().last().unwrap()["parent"].as_str(),
        Some(a1_node.as_str()),
        "After prune + restart, Session A Turn 2 must still anchor DOTS-PARENT to A1"
    );
}

/// TC-NODE-09: Backward-compatible SQLite migration from v0.5.1 (v2 default + isolated,
/// journal, and v1 history) + simulated v0.5.1 rollback compatibility.
#[test]
fn tc_node_09_v051_sqlite_migration_rollback_and_isolated_profile() {
    if isolated_case() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let state = State::open(root.path().join("state")).unwrap();

    // 1. Authentic v0.5.1 acp-v2-history.sqlite & acp-v2-isolated.sqlite.
    let v051_v2_schema = "
        CREATE TABLE sessions (id TEXT PRIMARY KEY, cwd TEXT NOT NULL, closed INTEGER NOT NULL DEFAULT 0, title TEXT, archived INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE messages (position INTEGER PRIMARY KEY AUTOINCREMENT, session TEXT NOT NULL REFERENCES sessions(id), id TEXT NOT NULL UNIQUE, key TEXT, role TEXT NOT NULL, content TEXT NOT NULL, delivery TEXT NOT NULL, UNIQUE(session,key));
        CREATE INDEX messages_session ON messages(session,position);
        CREATE TABLE activity (session TEXT PRIMARY KEY REFERENCES sessions(id), updated TEXT NOT NULL);
    ";
    for file in ["acp-v2-history.sqlite", "acp-v2-isolated.sqlite"] {
        let p = state.root.join(file);
        let db = Connection::open(&p).unwrap();
        db.execute_batch(v051_v2_schema).unwrap();
        db.execute(
            "INSERT INTO sessions(id,cwd,closed,title,archived) VALUES(?,?,0,'legacy',0)",
            params![SESSION_A, root.path().to_str().unwrap()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages(session,id,key,role,content,delivery) VALUES(?,'legacy-m1','k0','user',?,'finished')",
            params![SESSION_A, json!([{"type":"text","text":"old msg"}]).to_string()],
        )
        .unwrap();
        drop(db);
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
    }

    for isolated in [false, true] {
        let h = V2History::open_profile(&state, isolated).unwrap();
        let (st, entries) = h.resume(SESSION_A, true).unwrap();
        assert_eq!(st, ResumeState::Idle);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "legacy-m1");

        let inserted = h
            .insert(
                SESSION_A,
                Some("k1"),
                &json!([{"type":"text","text":"new msg"}]),
            )
            .unwrap();

        let p = state.root.join(if isolated {
            "acp-v2-isolated.sqlite"
        } else {
            "acp-v2-history.sqlite"
        });
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let db = Connection::open(&p).unwrap();
        assert!(
            column_exists(&db, "messages", "node_id"),
            "messages table must be migrated with node_id column"
        );
        assert!(
            column_exists(&db, "messages", "parent_node_id"),
            "messages table must be migrated with parent_node_id column"
        );
        let (old_node, old_parent): (Option<String>, Option<String>) = db
            .query_row(
                "SELECT node_id, parent_node_id FROM messages WHERE id='legacy-m1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((old_node, old_parent), (None, None));
        let new_node: Option<String> = db
            .query_row(
                "SELECT node_id FROM messages WHERE id=?",
                [&inserted.message_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(new_node.as_deref().is_some_and(is_valid_node_id));

        // Simulated v0.5.1 rollback INSERT omitting node_id/parent_node_id must succeed.
        db.execute(
            "INSERT INTO messages(session,id,key,role,content,delivery) VALUES(?,'rollback-m2','k-rb','user',?,'queued')",
            params![SESSION_A, json!([{"type":"text","text":"rb"}]).to_string()],
        )
        .expect("v0.5.1 rollback INSERT must succeed on migrated v2 schema");
        drop(db);

        h.delete(SESSION_A).unwrap();
        assert!(h.list().unwrap().is_empty());
    }

    // 2. Authentic v0.5.1 journal (`composer-sends.sqlite`) migration & rollback check.
    let jpath = state.journal();
    {
        let jdb = Connection::open(&jpath).unwrap();
        jdb.execute_batch(
            "CREATE TABLE sent(message_id TEXT PRIMARY KEY) WITHOUT ROWID;
             CREATE TABLE receipts(run_id TEXT PRIMARY KEY,thread_id TEXT,head TEXT,tail TEXT,created INTEGER);
             CREATE TABLE receipt_session_scopes(run_id TEXT PRIMARY KEY,session_id TEXT NOT NULL);
             CREATE TABLE dispatched(run_id TEXT PRIMARY KEY REFERENCES receipts(run_id) ON DELETE CASCADE);
             CREATE TABLE uncertain(run_id TEXT PRIMARY KEY REFERENCES receipts(run_id) ON DELETE CASCADE,saved INTEGER NOT NULL);
             CREATE TABLE reply_parts(run_id TEXT,part INTEGER,final INTEGER,body TEXT,PRIMARY KEY(run_id,part)) WITHOUT ROWID;",
        )
        .unwrap();
        jdb.execute(
            "INSERT INTO receipts VALUES('old-run',?,'R11111111','END111111',1700000000)",
            [SESSION_A],
        )
        .unwrap();
        jdb.execute(
            "INSERT INTO reply_parts VALUES('old-run',1,1,'legacy part')",
            [],
        )
        .unwrap();
    }
    fs::set_permissions(&jpath, fs::Permissions::from_mode(0o600)).unwrap();
    let store = Store {
        provider: receipt::DEFAULT_PROVIDER.into(),
        database: root.path().join("unused.sqlite"),
        state: state.clone(),
    };
    let _claimed = store
        .claim_standalone(SESSION_A, &text_prompt("post-migration"), true)
        .unwrap();
    assert_eq!(
        fs::metadata(&jpath).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let jdb = Connection::open(&jpath).unwrap();
    assert!(table_exists(&jdb, "message_nodes"));
    assert!(table_exists(&jdb, "reply_checkpoints"));
    assert!(table_exists(&jdb, "input_chunks"));
    // Rollback check: legacy v0.5.1 INSERT into receipts/reply_parts still works.
    jdb.execute(
        "INSERT INTO receipts VALUES('rb-run',?,'R22222222','END222222',1700000001)",
        [SESSION_A],
    )
    .expect("v0.5.1 rollback INSERT into receipts must succeed");

    // 3. Authentic v0.5.1 ACP v1 history DB migration check.
    let v1_hist = state.root.join("acp-v1-history.sqlite");
    {
        let hdb = Connection::open(&v1_hist).unwrap();
        hdb.execute_batch(
            "CREATE TABLE sessions(id TEXT PRIMARY KEY,cwd BLOB NOT NULL,state TEXT NOT NULL);
             CREATE TABLE events(seq INTEGER PRIMARY KEY, session TEXT REFERENCES sessions(id),payload TEXT NOT NULL);
             CREATE INDEX event_order ON events(session,seq);",
        )
        .unwrap();
        hdb.execute(
            "INSERT INTO sessions VALUES(?,?,?)",
            params![
                SESSION_A,
                root.path()
                    .canonicalize()
                    .unwrap()
                    .as_os_str()
                    .as_encoded_bytes(),
                "idle"
            ],
        )
        .unwrap();
        hdb.execute(
            "INSERT INTO events(session,payload) VALUES(?,?)",
            params![
                SESSION_A,
                json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"old v1"}}).to_string()
            ],
        )
        .unwrap();
    }
    fs::set_permissions(&v1_hist, fs::Permissions::from_mode(0o600)).unwrap();
    struct V1HistBackend(PathBuf);
    impl Backend for V1HistBackend {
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
            Some(self.0.clone())
        }
        fn execute(
            &self,
            _: Execution<'_>,
            emit: &mut dyn FnMut(Part),
        ) -> Result<Option<String>, String> {
            emit(Part {
                index: Some(1),
                final_part: true,
                body: "ok".into(),
            });
            Ok(None)
        }
    }
    let mut v1c = V1Client::start(Arc::new(V1HistBackend(v1_hist.clone())), true, false);
    let _ = v1c.call_collect(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
    );
    let load_events = v1c.call_collect(json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":SESSION_A,"cwd":root.path(),"mcpServers":[]}}));
    assert!(
        load_events
            .iter()
            .any(|e| e["params"]["update"]["content"]["text"] == "old v1"),
        "legacy v1 history must remain readable after migration"
    );
    v1c.close();
    let hdb = Connection::open(&v1_hist).unwrap();
    assert!(
        table_exists(&hdb, "event_nodes"),
        "v1 history DB must migrate with event_nodes table"
    );
    assert_eq!(
        fs::metadata(&v1_hist).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

/// TC-NODE-10: ACP v1 and v2 vendor metadata, `session/load` & `session/resume` replay,
/// v2 `idempotencyKey` retry, and PTY framing parity.
#[test]
fn tc_node_10_acp_v1_v2_meta_dots_cli_idempotency_and_pty_parity() {
    if isolated_case() {
        return;
    }
    // Subcase A: ACP v1 live agent_message_chunk (no live user_message_chunk) + session/load replay.
    let tmp = tempfile::tempdir().unwrap();
    let hist_path = tmp.path().join("v1-history.sqlite");
    struct V1Backend(PathBuf);
    impl Backend for V1Backend {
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
            Some(self.0.clone())
        }
        fn execute(
            &self,
            e: Execution<'_>,
            emit: &mut dyn FnMut(Part),
        ) -> Result<Option<String>, String> {
            emit(Part {
                index: Some(1),
                final_part: true,
                body: format!("v1:{}", e.prompt.text),
            });
            Ok(None)
        }
    }

    let mut v1c = V1Client::start(Arc::new(V1Backend(hist_path.clone())), true, false);
    let _ = v1c.call_collect(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
    );
    let sid = v1c
        .call_collect(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":tmp.path(),"mcpServers":[]}}))
        .pop()
        .unwrap()["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let turn1 = v1c.call_collect(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"first"}]}}));
    assert!(
        !turn1
            .iter()
            .any(|m| m["params"]["update"]["sessionUpdate"] == "user_message_chunk"),
        "ACP v1 live turn must NOT emit user_message_chunk"
    );
    let live_a1 = turn1
        .iter()
        .find(|m| m["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .expect("live agent_message_chunk");
    let a1_node = live_a1["params"]["update"]["_meta"]["dotsCli"]["nodeId"]
        .as_str()
        .expect("v1 agent_message_chunk must include _meta.dotsCli.nodeId")
        .to_string();
    let u1_node = live_a1["params"]["update"]["_meta"]["dotsCli"]["parentNodeId"]
        .as_str()
        .expect("v1 agent_message_chunk must include _meta.dotsCli.parentNodeId")
        .to_string();
    assert!(is_valid_node_id(&a1_node) && is_valid_node_id(&u1_node) && a1_node != u1_node);

    let turn2 = v1c.call_collect(json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"second"}]}}));
    let live_a2 = turn2
        .iter()
        .find(|m| m["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .unwrap();
    let a2_node = live_a2["params"]["update"]["_meta"]["dotsCli"]["nodeId"]
        .as_str()
        .unwrap()
        .to_string();
    let u2_node = live_a2["params"]["update"]["_meta"]["dotsCli"]["parentNodeId"]
        .as_str()
        .unwrap()
        .to_string();
    v1c.close();

    // Replay via fresh v1 server `session/load` -> verify exact 4-message node chain.
    let mut v1_replay = V1Client::start(Arc::new(V1Backend(hist_path)), true, false);
    let _ = v1_replay.call_collect(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
    );
    let replayed = v1_replay.call_collect(json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":sid,"cwd":tmp.path(),"mcpServers":[]}}));
    v1_replay.close();
    let chunks: Vec<&Value> = replayed
        .iter()
        .filter(|m| m.get("method").and_then(Value::as_str) == Some("session/update"))
        .collect();
    assert_eq!(chunks.len(), 4, "expected 4 replayed chunks: {chunks:?}");
    assert_eq!(
        chunks[0]["params"]["update"]["_meta"]["dotsCli"]["nodeId"],
        json!(u1_node)
    );
    assert!(chunks[0]["params"]["update"]["_meta"]["dotsCli"]["parentNodeId"].is_null());
    assert_eq!(
        chunks[1]["params"]["update"]["_meta"]["dotsCli"]["nodeId"],
        json!(a1_node)
    );
    assert_eq!(
        chunks[1]["params"]["update"]["_meta"]["dotsCli"]["parentNodeId"],
        json!(u1_node)
    );
    assert_eq!(
        chunks[2]["params"]["update"]["_meta"]["dotsCli"]["nodeId"],
        json!(u2_node)
    );
    assert_eq!(
        chunks[2]["params"]["update"]["_meta"]["dotsCli"]["parentNodeId"],
        json!(a1_node)
    );
    assert_eq!(
        chunks[3]["params"]["update"]["_meta"]["dotsCli"]["nodeId"],
        json!(a2_node)
    );
    assert_eq!(
        chunks[3]["params"]["update"]["_meta"]["dotsCli"]["parentNodeId"],
        json!(u2_node)
    );
}

#[test]
fn tc_node_10_v2_retained_key_and_replay() {
    if isolated_case() {
        return;
    }

    // Subcase B + C: ACP v2 Turn 1 (with idempotencyKey retry), Turn 2, session/resume replay,
    // normal state_update untouched, and PTY DOTS-NODE/DOTS-PARENT parity.
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({
        "turns": [
            {"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "v2-reply-1"}]},
            {"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "v2-reply-2"}]}
        ]
    }));
    let mut v2c = V2Client::start(
        Arc::new(fx.standalone_engine()),
        fx.store.state.clone(),
        false,
    );
    let v2_sid = v2c.init_and_new_session(fx.root.path(), json!([]));

    v2c.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":v2_sid,"idempotencyKey":"idem-1","prompt":[{"type":"text","text":"parity 1"}]}}));
    let mut v2_t1 = Vec::new();
    for _ in 0..20 {
        let m = v2c.recv();
        let done = m["params"]["update"]["sessionUpdate"] == "state_update"
            && m["params"]["update"]["state"] == "idle";
        v2_t1.push(m);
        if done {
            break;
        }
    }

    // Retry same idempotencyKey -> identical messageId, zero extra native submit, zero duplicate node.
    v2c.send(json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":v2_sid,"idempotencyKey":"idem-1","prompt":[{"type":"text","text":"parity 1"}]}}));
    let retry_resp = v2c.recv();
    let first_resp = v2_t1
        .iter()
        .find(|m| m.get("id") == Some(&json!(3)))
        .unwrap();
    assert_eq!(
        retry_resp["result"]["messageId"],
        first_resp["result"]["messageId"]
    );

    // Turn 2
    v2c.send(json!({"jsonrpc":"2.0","id":5,"method":"session/prompt","params":{"sessionId":v2_sid,"prompt":[{"type":"text","text":"parity 2"}]}}));
    let mut v2_t2 = Vec::new();
    for _ in 0..20 {
        let m = v2c.recv();
        let done = m["params"]["update"]["sessionUpdate"] == "state_update"
            && m["params"]["update"]["state"] == "idle";
        v2_t2.push(m);
        if done {
            break;
        }
    }
    v2c.close();

    // Normal idle state_update must carry NO _meta.
    let idle1 = v2_t1
        .iter()
        .find(|m| {
            m["params"]["update"]["sessionUpdate"] == "state_update"
                && m["params"]["update"]["state"] == "idle"
        })
        .unwrap();
    assert!(
        idle1["params"]["update"].get("_meta").is_none(),
        "normal idle state_update must NOT carry _meta"
    );

    let v2_u1_node = v2_t1
        .iter()
        .find(|m| m["params"]["update"]["sessionUpdate"] == "user_message")
        .and_then(|m| {
            m["params"]["update"]["_meta"]["io.github.yahoohung/dotsCli"]["nodeId"].as_str()
        })
        .expect("v2 u1 nodeId");
    let v2_a1_node = v2_t1
        .iter()
        .find(|m| m["params"]["update"]["sessionUpdate"] == "agent_message")
        .and_then(|m| {
            m["params"]["update"]["_meta"]["io.github.yahoohung/dotsCli"]["nodeId"].as_str()
        })
        .expect("v2 a1 nodeId");
    let v2_u2_parent = v2_t2
        .iter()
        .find(|m| m["params"]["update"]["sessionUpdate"] == "user_message")
        .and_then(|m| {
            m["params"]["update"]["_meta"]["io.github.yahoohung/dotsCli"]["parentNodeId"].as_str()
        })
        .expect("v2 u2 parentNodeId");
    assert_eq!(v2_u2_parent, v2_a1_node);

    // PTY framing parity check: DOTS-NODE and DOTS-PARENT pasted to PTY match the v2 vendor metadata.
    let captured = fx.captured_prompts();
    assert_eq!(
        captured.len(),
        2,
        "idempotency retry must not cause 3rd submit"
    );
    assert_eq!(captured[0]["node"].as_str(), Some(v2_u1_node));
    assert_eq!(captured[0]["parent"].as_str(), Some("ROOT"));
    assert_eq!(captured[1]["parent"].as_str(), Some(v2_a1_node));
    assert_eq!(captured[0]["reply_node"], v2_a1_node);

    // Verify v2 session/resume replay preserves identical v2 metadata and no duplicate from retry.
    let mut v2_res = V2Client::start(
        Arc::new(fx.standalone_engine()),
        fx.store.state.clone(),
        false,
    );
    v2_res.init();
    v2_res.send(json!({"jsonrpc":"2.0","id":2,"method":"session/resume","params":{"sessionId":v2_sid,"cwd":fx.root.path(),"replayFrom":{"type":"start"}}}));
    let mut res_events = Vec::new();
    for _ in 0..20 {
        let m = v2_res.recv();
        let done = m.get("id") == Some(&json!(2));
        res_events.push(m);
        if done {
            break;
        }
    }
    assert!(
        res_events.last().unwrap()["result"].is_object(),
        "{res_events:?}"
    );
    v2_res.send(json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":v2_sid,"idempotencyKey":"idem-1","prompt":[{"type":"text","text":"retry after restart"}]}}));
    assert_eq!(
        v2_res.recv()["result"]["messageId"],
        first_resp["result"]["messageId"]
    );
    assert_eq!(fx.captured_prompts().len(), 2);
    v2_res.close();
    let msg_updates: Vec<&Value> = res_events
        .iter()
        .filter(|m| {
            matches!(
                m["params"]["update"]["sessionUpdate"].as_str(),
                Some("user_message" | "agent_message")
            )
        })
        .collect();
    assert_eq!(
        msg_updates.len(),
        4,
        "idempotency retry must not duplicate replayed messages"
    );
    for (i, entry) in msg_updates.iter().enumerate() {
        let prompt = &captured[i / 2];
        let meta = &entry["params"]["update"]["_meta"]["io.github.yahoohung/dotsCli"];
        let (node, parent) = if i % 2 == 0 {
            ("node", "parent")
        } else {
            ("reply_node", "node")
        };
        assert_eq!(meta["nodeId"], prompt[node]);
        assert_eq!(
            meta["parentNodeId"],
            if i == 0 {
                Value::Null
            } else {
                prompt[parent].clone()
            }
        );
    }
    assert_eq!(
        msg_updates[0]["params"]["update"]["_meta"]["io.github.yahoohung/dotsCli"]["nodeId"],
        json!(v2_u1_node)
    );
    assert_eq!(
        msg_updates[1]["params"]["update"]["_meta"]["io.github.yahoohung/dotsCli"]["nodeId"],
        json!(v2_a1_node)
    );
    assert_eq!(
        msg_updates[2]["params"]["update"]["_meta"]["io.github.yahoohung/dotsCli"]["parentNodeId"],
        json!(v2_a1_node)
    );
}

/// TC-NODE-11: MCP multi-round tool calls, `logical = false` compatibility, and pre-submit failure.
#[test]
fn tc_node_11_mcp_multi_round_non_logical_compat_and_pre_submit_failure() {
    if isolated_case() {
        return;
    }
    // Subcase B + C: logical = false omits DOTS-SESSION/NODE/PARENT; pre-submit failure leaves confirmed head intact.
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({
        "turns": [
            {"mode": "reply", "parts": [{"part_index": null, "final": true, "body": "legacy ok"}]},
            {"mode": "non_empty_composer"},
            {"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "first logical"}]},
            {"mode": "non_empty_composer"},
            {"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "second logical"}]}
        ]
    }));
    let (r_leg, p_leg, _) = fx.run_standalone(SESSION_A, "legacy prompt", false, false);
    assert!(r_leg.is_ok(), "legacy non-logical turn failed: {r_leg:?}");
    assert_eq!(p_leg[0].body, "legacy ok");
    let cap_leg = &fx.captured_prompts()[0];
    assert!(
        cap_leg["node"].is_null() && cap_leg["parent"].is_null() && cap_leg["session"].is_null(),
        "logical=false must NOT emit DOTS-SESSION/DOTS-NODE/DOTS-PARENT"
    );

    let (r_fail0, _, disp0) = fx.run_standalone(SESSION_B, "fail before root", true, false);
    assert!(
        r_fail0.is_err() && !disp0,
        "pre-submit failure must not dispatch"
    );
    assert!(fx
        .run_standalone(SESSION_B, "ok root", true, false)
        .0
        .is_ok());
    let (r_fail1, _, disp1) = fx.run_standalone(SESSION_B, "fail after root", true, false);
    assert!(r_fail1.is_err() && !disp1);
    assert!(fx
        .run_standalone(SESSION_B, "ok turn 2", true, false)
        .0
        .is_ok());

    let db = fx.open_journal_ro();
    assert!(table_exists(&db, "message_nodes"));
    let uncertain_b: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM message_nodes WHERE session_id=? AND status='uncertain'",
            [SESSION_B],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        uncertain_b, 0,
        "pre-submit failure must never mark node uncertain"
    );
    let all_caps = fx.captured_prompts();
    let b_prompts: Vec<&Value> = all_caps
        .iter()
        .filter(|c| c["session"].as_str() == Some(SESSION_B))
        .collect();
    assert_eq!(b_prompts.len(), 2);
    assert_eq!(b_prompts[0]["parent"].as_str(), Some("ROOT"));
    let b1_agent: String = db
        .query_row(
            "SELECT node_id FROM message_nodes WHERE session_id=? AND role='agent' AND status='confirmed' ORDER BY rowid ASC LIMIT 1",
            [SESSION_B],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        b_prompts[1]["parent"].as_str(),
        Some(b1_agent.as_str()),
        "pre-submit failure between turns must leave confirmed head intact"
    );
}

#[test]
fn tc_node_11_v2_mcp_only_final_becomes_head() {
    if isolated_case() {
        return;
    }

    // Subcase A: MCP multi-round tool call keeps intermediate MCP-<nonce> response out of confirmed conversation head.
    let tmp = tempfile::tempdir().unwrap();
    let mcp_script = write_mcp_echo_script(tmp.path());

    struct McpBackend {
        calls: AtomicUsize,
    }
    impl Backend for McpBackend {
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
            let n = self.calls.fetch_add(1, Ordering::AcqRel);
            if n == 0 {
                let marker = e
                    .prompt
                    .text
                    .split("put ONLY ")
                    .nth(1)
                    .unwrap()
                    .split('{')
                    .next()
                    .unwrap();
                emit(Part {
                    index: Some(1),
                    final_part: true,
                    body: format!(r#"{marker}{{"server":"demo","tool":"ping","arguments":{{}}}}"#),
                });
            } else {
                emit(Part {
                    index: Some(1),
                    final_part: true,
                    body: format!("final-after-mcp-{n}"),
                });
            }
            Ok(None)
        }
    }

    let state = State::open(tmp.path().join("mcp-v2-state")).unwrap();
    let mut client = V2Client::start(
        Arc::new(McpBackend {
            calls: AtomicUsize::new(0),
        }),
        state,
        false,
    );
    let sid = client.init_and_new_session(
        tmp.path(),
        json!([{"type":"stdio","name":"demo","command":mcp_script,"args":[],"env":[]}]),
    );
    client.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"use ping"}]}}));
    let mut events = Vec::new();
    for _ in 0..30 {
        let m = client.recv();
        if m.get("method").and_then(Value::as_str) == Some("session/request_permission") {
            let pid = m["id"].clone();
            let allow_id = m["params"]["options"][0]["optionId"].clone();
            client.send(json!({"jsonrpc":"2.0","id":pid,"result":{"outcome":{"outcome":"selected","optionId":allow_id}}}));
            continue;
        }
        let done = m["params"]["update"]["sessionUpdate"] == "state_update"
            && m["params"]["update"]["state"] == "idle";
        events.push(m);
        if done {
            break;
        }
    }
    client.send(json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"turn 2 after mcp"}]}}));
    for _ in 0..20 {
        let m = client.recv();
        let done = m["params"]["update"]["sessionUpdate"] == "state_update"
            && m["params"]["update"]["state"] == "idle";
        events.push(m);
        if done {
            break;
        }
    }
    client.close();

    let a1_node = events
        .iter()
        .find(|m| {
            m["params"]["update"]["sessionUpdate"] == "agent_message"
                && m["params"]["update"]["content"][0]["text"] == "final-after-mcp-1"
        })
        .and_then(|m| {
            m["params"]["update"]["_meta"]["io.github.yahoohung/dotsCli"]["nodeId"].as_str()
        })
        .expect("final MCP agent_message must carry _meta[\"io.github.yahoohung/dotsCli\"].nodeId");
    let u2_parent = events
        .iter()
        .find(|m| {
            m["params"]["update"]["sessionUpdate"] == "user_message"
                && m["params"]["update"]["content"][0]["text"] == "turn 2 after mcp"
        })
        .and_then(|m| {
            m["params"]["update"]["_meta"]["io.github.yahoohung/dotsCli"]["parentNodeId"].as_str()
        })
        .expect(
            "Turn 2 user_message must carry _meta[\"io.github.yahoohung/dotsCli\"].parentNodeId",
        );
    assert_eq!(u2_parent, a1_node);
}
