use super::*;

// ============================================================================
// Suite B: Long-Reply Checkpoint & Controlled Continuation (`TC-CONT-01..11`)
// ============================================================================

/// TC-CONT-01: Configurable reply size & continuation policy + `--check` / `doctor` diagnostics.
#[test]
fn tc_cont_01_policy_env_bounds_and_cli_diagnostics() {
    if isolated_case() {
        return;
    }
    let bin = env!("CARGO_BIN_EXE_dots-acp");
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("state");

    let check = Command::new(bin)
        .args(["--check", "--state-dir", state_dir.to_str().unwrap()])
        .env("HOME", tmp.path())
        .env_remove("DOTS_ACP_MAX_REPLY_BYTES")
        .env_remove("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS")
        .output()
        .unwrap();
    assert!(check.status.success());
    let v: Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(
        v["max_reply_bytes"],
        json!(262_144),
        "--check must report default max_reply_bytes=262144: {v}"
    );
    assert_eq!(
        v["auto_continue_max_rounds"],
        json!(0),
        "--check must report default auto_continue_max_rounds=0: {v}"
    );

    // Doctor --offline --json reports effective limits inside existing check details (preserving check IDs).
    let doc = Command::new(bin)
        .args([
            "doctor",
            "--offline",
            "--json",
            "--state-dir",
            state_dir.to_str().unwrap(),
        ])
        .env("HOME", tmp.path())
        .env("DOTS_ACP_MAX_REPLY_BYTES", "524288")
        .env("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS", "0")
        .output()
        .unwrap();
    verify_doctor(&doc);
    let dv: Value = serde_json::from_slice(&doc.stdout).unwrap();
    assert_eq!(dv["limits"]["max_reply_bytes"], 524288);
    assert_eq!(dv["limits"]["auto_continue_max_rounds"], 0);
    let doc_text = dv.to_string();
    assert!(
        doc_text.contains("524288") && doc_text.contains("auto_continue_max_rounds"),
        "doctor --json must expose configured reply/continuation limits in details: {doc_text}"
    );
}

#[test]
fn tc_cont_01_invalid_values_rejected() {
    if isolated_case() {
        return;
    }

    // Valid bounds accepted & invalid bounds rejected before dispatch via TransportPolicy::from_env().
    for (k, good_vals, bad_vals) in [
        (
            "DOTS_ACP_MAX_REPLY_BYTES",
            &["64000", "1048576"][..],
            &["63999", "1048577", "abc"][..],
        ),
        (
            "DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS",
            &["0", "8"][..],
            &["9", "-1", "xyz"][..],
        ),
    ] {
        for good in good_vals {
            let _env = EnvGuard::set(&[(k, Some(good))]);
            assert!(
                TransportPolicy::from_env().is_ok(),
                "{k}={good} must be accepted"
            );
        }
        for bad in bad_vals {
            let _env = EnvGuard::set(&[(k, Some(bad))]);
            let err = TransportPolicy::from_env()
                .expect_err(&format!("{k}={bad} must be rejected before dispatch"));
            assert!(!err.may_have_sent && err.code == 41);
        }
    }
}

/// TC-CONT-02: Streaming long reply >64 KB succeeds under default 256 KB budget & `DOTS-PART` bound.
#[test]
fn tc_cont_02_streaming_long_reply_above_64kb_and_part_bound() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[
        ("DOTS_ACP_MAX_REPLY_BYTES", None),
        ("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS", None),
    ]);
    let fx = MultiSessionFixture::new();
    // Wrap lines <= 700 cols so vt100 (768 cols) never injects hard-wrap newlines.
    let chunk1 = format!(
        "廣東話第一段\n```rust\n{}\n```",
        wrapped_payload('a', 35_000)
    );
    let chunk2 = format!("廣東話第二段\n{}", wrapped_payload('b', 35_000));
    let chunk3 = format!("廣東話第三段\n{}", wrapped_payload('c', 35_000));
    fx.set_plan(json!({
        "turns": [{
            "mode": "reply",
            "parts": [
                {"part_index": 1, "final": false, "body": chunk1},
                {"part_index": 2, "final": false, "body": chunk2},
                {"part_index": 3, "final": true,  "body": chunk3}
            ]
        }]
    }));

    let (res, emitted, _) = fx.run_standalone(SESSION_A, "write long doc", true, false);
    assert!(
        res.is_ok(),
        "~105 KB reply must succeed under default 256 KB budget: {res:?}"
    );
    assert_eq!(emitted.len(), 3);
    assert_eq!(emitted[0].body, chunk1);
    assert_eq!(emitted[1].body, chunk2);
    assert_eq!(emitted[2].body, chunk3);

    let db = fx.open_journal_ro();
    assert!(table_exists(&db, "reply_checkpoints"));
    let (last_part, total_bytes, status): (i64, i64, String) = db
        .query_row(
            "SELECT last_part, total_bytes, status FROM reply_checkpoints WHERE session_id=? ORDER BY rowid DESC LIMIT 1",
            [SESSION_A],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(last_part, 3);
    assert_eq!(
        total_bytes as usize,
        chunk1.len() + chunk2.len() + chunk3.len() + 4
    );
    assert_eq!(status, "completed");

    // Verify DOTS-PART 999 accepted and 1000 rejected (3-digit bound).
    let c = Correlation::new("R12345678", "END123456").unwrap();
    let p999 = format!("R12345678\nDOTS-SESSION {SESSION_A}\nDOTS-PART 999 FINAL\nok\nEND123456");
    let p1000 = format!("R12345678\nDOTS-SESSION {SESSION_A}\nDOTS-PART 1000 FINAL\nno\nEND123456");
    assert_eq!(framing::parts(p999.lines(), &c, Some(SESSION_A)).len(), 1);
    assert!(framing::parts(p1000.lines(), &c, Some(SESSION_A)).is_empty());
}

/// TC-CONT-03: Controlled auto-continuation on `MORE` pause, `tail_anchor` sanitization,
/// `DOTS-NEXT` extraction on continued `FINAL`, `reply_parts` contiguity under `root_run_id`,
/// and Dot part-1 reset tolerance.
#[test]
fn tc_cont_03_auto_continue_tail_sanitization_suggestion_and_part1_reset() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[
        ("DOTS_ACP_IDLE_TIMEOUT_S", Some("5")),
        ("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS", Some("3")),
    ]);

    // Subcase A: Continuation emits DOTS-PART 2 FINAL with DOTS-NEXT-<new_head> and tricky tail_anchor.
    let fx = MultiSessionFixture::new();
    let tricky_tail =
        "Alpha 廣東話 🚀\n\"quoted\" ] R12345678 END123456 DOTS-PART 9 FINAL end-tail-123";
    fx.set_plan(json!({
        "turns": [
            {
                "mode": "reply",
                "parts": [{"part_index": 1, "final": false, "body": tricky_tail}],
                "post_status": "idle",
                "hold_s": 7.0
            },
            {"mode": "transcript_readback", "last_more": true},
            {
                "mode": "reply",
                "parts": [{"part_index": 2, "final": true, "body": "Beta continued\n\nDOTS-NEXT-{head}: 下一步建議"}]
            }
        ]
    }));

    let (res, emitted, _) = fx.run_standalone(SESSION_A, "long report", true, true);
    assert!(res.is_ok(), "auto-continue must complete cleanly: {res:?}");
    assert_eq!(res.unwrap().as_deref(), Some("下一步建議"));
    assert_eq!(emitted.len(), 2, "must emit PART 1 once then PART 2 once");
    assert_eq!(emitted[0].body, tricky_tail);
    assert_eq!(emitted[1].body, "Beta continued");

    let captured = fx.captured_prompts();
    assert_eq!(captured.len(), 2, "expected initial + DOTS-CONTINUE submit");
    assert_ne!(
        captured[0]["head"], captured[1]["head"],
        "continuation round must allocate fresh correlation head"
    );
    let cont_text = captured[1]["full_text"].as_str().unwrap();
    assert!(cont_text.contains("DOTS-CONTINUE"), "{cont_text}");
    assert_eq!(captured[1]["parent"], captured[0]["reply_node"]);
    assert_eq!(captured[1]["reply_node"], captured[0]["reply_node"]);
    assert_eq!(captured[1]["resume_part"], json!(2));
    assert!(
        captured[1]["parent"].as_str().is_some_and(is_valid_node_id),
        "DOTS-CONTINUE must reference paused parent node id"
    );
    assert!(
        !cont_text.contains("DOTS-PART 9 FINAL"),
        "tail_anchor must sanitize embedded framing tokens: {cont_text}"
    );
    assert!(framing::paste_packet(cont_text).is_ok());

    let db = fx.open_journal_ro();
    let (root_run, status, rounds): (String, String, i64) = db
        .query_row(
            "SELECT root_run_id, status, continuation_round FROM reply_checkpoints WHERE session_id=? ORDER BY rowid DESC LIMIT 1",
            [SESSION_A],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, "completed");
    assert_eq!(rounds, 1);
    let saved_parts: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM reply_parts WHERE run_id=?",
            [&root_run],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        saved_parts, 2,
        "reply_parts must stay contiguous 1..=2 under root_run_id"
    );
    assert!(!fx.standalone_engine().unresolved_delivery(SESSION_A));
}

#[test]
fn tc_cont_03_reset_numbering() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[
        ("DOTS_ACP_IDLE_TIMEOUT_S", Some("5")),
        ("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS", Some("3")),
    ]);

    // Subcase B: Dot resets to DOTS-PART 1 FINAL under fresh continuation correlation -> remapped to part 2.
    let fx_b = MultiSessionFixture::new();
    fx_b.set_plan(json!({
        "turns": [
            {
                "mode": "reply",
                "parts": [{"part_index": 1, "final": false, "body": "Part one unique body content for reset test"}],
                "post_status": "idle",
                "hold_s": 7.0
            },
            {"mode": "transcript_readback", "last_more": true},
            {
                "mode": "reply",
                "parts": [{"part_index": 1, "final": true, "body": "Part two reset-to-1 body"}]
            }
        ]
    }));
    let (res_b, emitted_b, _) = fx_b.run_standalone(SESSION_A, "long reset test", true, false);
    assert!(
        res_b.is_ok(),
        "continuation emitting DOTS-PART 1 FINAL under new correlation must remap to part 2: {res_b:?}"
    );
    assert_eq!(emitted_b.len(), 2);
    assert_eq!(emitted_b[1].body, "Part two reset-to-1 body");
    let db_b = fx_b.open_journal_ro();
    let root_b: String = db_b
        .query_row(
            "SELECT root_run_id FROM reply_checkpoints WHERE session_id=? ORDER BY rowid DESC LIMIT 1",
            [SESSION_A],
            |r| r.get(0),
        )
        .unwrap();
    let parts_b: Vec<(i64, bool)> = db_b
        .prepare("SELECT part, final FROM reply_parts WHERE run_id=? ORDER BY part")
        .unwrap()
        .query_map([&root_b], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(parts_b, vec![(1, false), (2, true)]);
}

/// TC-CONT-04: SAFETY INVARIANT — 0 observed parts NEVER auto-continues or resends.
#[test]
fn tc_cont_04_zero_parts_never_auto_continues_or_resends() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[
        ("DOTS_ACP_IDLE_TIMEOUT_S", Some("5")),
        ("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS", Some("3")),
    ]);

    for disconnect in [false, true] {
        let fx = MultiSessionFixture::new();
        fx.set_plan(json!({
            "turns": [
                {
                    "mode": "reply",
                    "parts": [],
                    "post_status": "idle",
                    "disconnect_immediately": disconnect,
                    "hold_s": 7.0
                },
                {"mode": "transcript_readback", "rows": []}
            ]
        }));
        let (res, emitted, dispatched) =
            fx.run_standalone(SESSION_A, "never resend this", true, false);
        assert!(res.is_err(), "0-part turn must return delivery unconfirmed");
        assert!(emitted.is_empty());
        assert!(dispatched);
        assert_eq!(
            fx.captured_prompts().len(),
            1,
            "0 observed parts MUST NEVER trigger DOTS-CONTINUE or resend (disconnect={disconnect})"
        );
        assert!(fx.standalone_engine().unresolved_delivery(SESSION_A));
        if fx.store.state.journal().exists() {
            let db = fx.open_journal_ro();
            if table_exists(&db, "reply_checkpoints") {
                let paused: i64 = db
                    .query_row(
                        "SELECT COUNT(*) FROM reply_checkpoints WHERE status='paused_more'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    paused, 0,
                    "0-part failure must never create paused_more checkpoint"
                );
            }
        }
    }
}

/// TC-CONT-05: Read-only-before-continue avoids duplicate generation (Round 0 AND Round 1 disconnect).
#[test]
fn tc_cont_05_read_only_before_continue_avoids_duplicate_generation() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[
        ("DOTS_ACP_IDLE_TIMEOUT_S", Some("5")),
        ("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS", Some("0")),
    ]);

    // Subcase A: Disconnect after Round 0 PART 1 MORE; transcript already has PART 2 FINAL.
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({
        "turns": [
            {
                "mode": "reply",
                "parts": [{"part_index": 1, "final": false, "body": "Saved Part 1"}],
                "disconnect_after_ms": 300
            },
            {"mode": "transcript_readback", "rows": []}
        ]
    }));
    let (r1, e1, _) = fx.run_standalone(SESSION_A, "long work", true, false);
    assert!(r1.is_err());
    assert_eq!(e1.len(), 1);
    let head0 = fx.captured_prompts()[0]["head"]
        .as_str()
        .unwrap()
        .to_string();
    let tail0 = fx.captured_prompts()[0]["tail"]
        .as_str()
        .unwrap()
        .to_string();

    fx.set_plan(json!({
        "turns": [{
            "mode": "transcript_readback",
            "rows": [
                head0,
                format!("DOTS-SESSION {SESSION_A}"),
                "DOTS-PART 1 MORE",
                "Saved Part 1",
                tail0,
                head0,
                format!("DOTS-SESSION {SESSION_A}"),
                "DOTS-PART 2 FINAL",
                "Already Finished Part 2",
                tail0
            ]
        }]
    }));
    let (r2, e2, dispatched2) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(
        r2.is_ok(),
        "Subcase A read-only-before-continue failed: {r2:?}"
    );
    assert!(!dispatched2 && fx.captured_prompts().is_empty());
    assert!(!fx
        .root
        .path()
        .join("unexpected_submit_in_readback.txt")
        .exists());
    assert_eq!(e2.len(), 1);
    assert_eq!(e2[0].body, "Already Finished Part 2");
    assert!(!fx.standalone_engine().unresolved_delivery(SESSION_A));
}

#[test]
fn tc_cont_05_late_final_second_correlation() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[
        ("DOTS_ACP_IDLE_TIMEOUT_S", Some("5")),
        ("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS", Some("0")),
    ]);

    // Subcase B: Disconnect after Round 1 PART 2 MORE (child correlation R<round1_head> in active-turn.json);
    // transcript already has R<round1_head> PART 3 FINAL -> readback scans latest_run_id first, zero new submit.
    let fx_b = MultiSessionFixture::new();
    fx_b.set_plan(json!({
        "turns": [
            {
                "mode": "reply",
                "parts": [{"part_index": 1, "final": false, "body": "Round 0 Part 1"}],
                "post_status": "idle",
                "hold_s": 7.0
            },
            {"mode": "transcript_readback", "rows": []}
        ]
    }));
    assert!(fx_b
        .run_standalone(SESSION_A, "multi round", true, false)
        .0
        .is_err());

    // Round 1 via `dots continue`: emits PART 2 MORE then disconnects!
    fx_b.set_plan(json!({
        "turns": [
            {"mode": "transcript_readback", "last_more": true},
            {
                "mode": "reply",
                "parts": [{"part_index": 2, "final": false, "body": "Round 1 Part 2"}],
                "disconnect_after_ms": 300
            },
            {"mode": "transcript_readback", "rows": []}
        ]
    }));
    let (rb1, eb1, _) = fx_b.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(rb1.is_err());
    assert_eq!(eb1.len(), 1);
    let head1 = fx_b.captured_prompts()[0]["head"]
        .as_str()
        .unwrap()
        .to_string();
    let tail1 = fx_b.captured_prompts()[0]["tail"]
        .as_str()
        .unwrap()
        .to_string();

    // Now native transcript already has Round 1's PART 3 FINAL under R<head1>.
    fx_b.set_plan(json!({
        "turns": [{
            "mode": "transcript_readback",
            "rows": [
                head1,
                format!("DOTS-SESSION {SESSION_A}"),
                "DOTS-PART 2 MORE",
                "Round 1 Part 2",
                tail1,
                head1,
                format!("DOTS-SESSION {SESSION_A}"),
                "DOTS-PART 3 FINAL",
                "Round 1 Already Final Part 3",
                tail1
            ]
        }]
    }));
    let (rb2, eb2, disp_b2) = fx_b.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(
        rb2.is_ok(),
        "Subcase B Round-1 readback must finish cleanly: {rb2:?}"
    );
    assert!(!disp_b2 && fx_b.captured_prompts().is_empty());
    assert_eq!(eb2.len(), 1);
    assert_eq!(eb2[0].body, "Round 1 Already Final Part 3");
    assert!(!fx_b.standalone_engine().unresolved_delivery(SESSION_A));
}

/// TC-CONT-06: Manual `dots continue` across restart, `AUTO_CONTINUE_MAX_ROUNDS=0`,
/// T3 compat owner auth & dedupe, attachment exclusion, and v1 + v2 MCP catalog exemption.
#[test]
fn tc_cont_06_manual_dots_continue_restart_t3_auth_and_mcp_exemption() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[
        ("DOTS_ACP_IDLE_TIMEOUT_S", Some("5")),
        ("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS", Some("0")),
    ]);

    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({
        "turns": [
            {
                "mode": "reply",
                "parts": [{"part_index": 1, "final": false, "body": "First half saved"}],
                "post_status": "idle",
                "hold_s": 7.0
            },
            {"mode": "transcript_readback", "rows": []}
        ]
    }));
    fx.add_t3_message("thread-a", "run-a", "m-orig", "write essay", "user");
    let (r1, e1, _) = fx.run_engine_with(
        &fx.t3_engine(),
        SESSION_A,
        text_prompt("write essay"),
        true,
        false,
        &AtomicBool::new(false),
    );
    assert!(
        r1.is_err(),
        "paused_more turn with AUTO_CONTINUE_MAX_ROUNDS=0 must return error, NEVER Ok/end_turn"
    );
    assert_eq!(e1.len(), 1);
    assert_eq!(fx.captured_prompts().len(), 1);
    assert!(fx.t3_engine().unresolved_delivery(SESSION_A));

    // Restart with fresh engine; Session B `dots continue` must NOT submit or pollute `sent`/`receipts`.
    let fresh = fx.t3_engine();
    fx.add_t3_message("thread-b", "run-b", "m-b-cont", "dots continue", "user");
    let (rb, eb, disp_b) = fx.run_engine_with(
        &fresh,
        SESSION_B,
        text_prompt("dots continue"),
        true,
        false,
        &AtomicBool::new(false),
    );
    assert!(
        !disp_b,
        "Session B dots continue must make zero native submit"
    );
    let b_msg = match rb {
        Ok(_) => eb.first().map(|p| p.body.clone()).unwrap_or_default(),
        Err(e) => e,
    };
    assert!(
        b_msg.to_lowercase().contains("no paused")
            || b_msg.to_lowercase().contains("nothing to continue"),
        "Session B must report truthful no-paused-reply message, got: {b_msg}"
    );
    let db = fx.open_journal_ro();
    let b_sent: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sent WHERE message_id='m-b-cont')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    let b_receipts: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM receipt_session_scopes WHERE session_id=?",
            [SESSION_B],
            |r| r.get(0),
        )
        .unwrap_or(0);
    assert!(
        !b_sent && b_receipts == 0,
        "Session B no-op continue must not pollute sent/receipts"
    );
    drop(db);

    // Session A valid T3 owner `dots continue` resumes from PART 2 and completes; replaying same message_id is deduped.
    fx.set_plan(json!({
        "turns": [
            {"mode": "transcript_readback", "last_more": true},
            {"mode": "reply", "parts": [{"part_index": 2, "final": true, "body": "Second half completed"}]}
        ]
    }));
    {
        let conn = Connection::open(&fx.store.database).unwrap();
        conn.execute(
            "UPDATE orchestration_v2_projection_runs SET status='completed' WHERE run_id='run-a'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_runs VALUES('pt-a',?,'thread-a','run-a-cont','running',?)",
            params![receipt::DEFAULT_PROVIDER, json!({"userMessageId":"m-a-cont"}).to_string()],
        )
        .unwrap();
    }
    fx.add_t3_message(
        "thread-a",
        "run-a-cont",
        "m-a-cont",
        "dots continue",
        "user",
    );
    let (ra, ea, _) = fx.run_engine_with(
        &fx.t3_engine(),
        SESSION_A,
        text_prompt("dots continue"),
        true,
        false,
        &AtomicBool::new(false),
    );
    assert!(ra.is_ok(), "Session A dots continue must complete: {ra:?}");
    assert_eq!(ea.len(), 1);
    assert_eq!(ea[0].body, "Second half completed");
    let cap_a = fx.captured_prompts();
    assert_eq!(cap_a.len(), 1);
    assert!(cap_a[0]["full_text"]
        .as_str()
        .unwrap()
        .contains("DOTS-CONTINUE"));
    assert_eq!(cap_a[0]["resume_part"], json!(2));
    assert!(cap_a[0]["parent"].as_str().is_some_and(is_valid_node_id));

    // Replaying exact same T3 message_id must be rejected by `sent` deduplication.
    let (ra_dup, _, disp_dup) = fx.run_engine_with(
        &fx.t3_engine(),
        SESSION_A,
        text_prompt("dots continue"),
        true,
        false,
        &AtomicBool::new(false),
    );
    assert!(
        ra_dup.is_err() && !disp_dup,
        "replayed T3 dots continue must be deduped"
    );
}

#[test]
fn tc_cont_06_mcp_exemption() {
    if isolated_case() {
        return;
    }

    // Standalone ACP v1 AND v2 MCP catalog exemption for `dots continue`.
    let tmp = tempfile::tempdir().unwrap();
    let mcp_script = write_mcp_echo_script(tmp.path());
    struct CaptureBackend(Arc<Mutex<String>>);
    impl Backend for CaptureBackend {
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
            *self.0.lock().unwrap() = e.prompt.text;
            emit(Part {
                index: Some(1),
                final_part: true,
                body: "ok".into(),
            });
            Ok(None)
        }
    }

    // v1 MCP exemption
    let seen_v1 = Arc::new(Mutex::new(String::new()));
    let mut v1c = V1Client::start(Arc::new(CaptureBackend(seen_v1.clone())), true, false);
    let _ = v1c.call_collect(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
    );
    let sid1 = v1c
        .call_collect(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":tmp.path(),"mcpServers":[{"name":"demo","command":mcp_script,"args":[],"env":[]}]}}))
        .pop()
        .unwrap()["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = v1c.call_collect(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid1,"prompt":[{"type":"text","text":"dots continue"}]}}));
    v1c.close();
    assert_eq!(
        seen_v1.lock().unwrap().as_str(),
        "dots continue",
        "v1 MCP tool catalog must NOT be appended to `dots continue`"
    );

    // v2 MCP exemption
    let seen_v2 = Arc::new(Mutex::new(String::new()));
    let v2_state = State::open(tmp.path().join("v2-mcp-cont")).unwrap();
    let mut v2c = V2Client::start(Arc::new(CaptureBackend(seen_v2.clone())), v2_state, false);
    let sid2 = v2c.init_and_new_session(
        tmp.path(),
        json!([{"type":"stdio","name":"demo","command":mcp_script,"args":[],"env":[]}]),
    );
    v2c.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid2,"prompt":[{"type":"text","text":"dots continue"}]}}));
    for _ in 0..20 {
        let m = v2c.recv();
        if m["params"]["update"]["sessionUpdate"] == "state_update"
            && m["params"]["update"]["state"] == "idle"
        {
            break;
        }
    }
    v2c.close();
    assert_eq!(
        seen_v2.lock().unwrap().as_str(),
        "dots continue",
        "v2 MCP tool catalog must NOT be appended to `dots continue`"
    );
}

/// TC-CONT-07: Continuation safety brakes (max rounds, duplicate tail + short-suffix negative
/// boundary, max reply bytes + continue refusal at cap, shared overall `hard_limit`).
#[test]
fn tc_cont_07_continuation_safety_brakes_max_rounds_dup_tail_and_max_bytes() {
    if isolated_case() {
        return;
    }
    // Subcase A: Max rounds = 2 -> stops after 2 auto-continue rounds (3 total submits), status='budget_reached',
    // and remains resumable via manual `dots continue`.
    {
        let _env = EnvGuard::set(&[
            ("DOTS_ACP_IDLE_TIMEOUT_S", Some("5")),
            ("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS", Some("2")),
        ]);
        let fx = MultiSessionFixture::new();
        fx.set_plan(json!({
            "turns": [
                {"mode": "reply", "parts": [{"part_index": 1, "final": false, "body": "unique section one body text 11111111111111111111111111111111"}], "post_status": "idle", "hold_s": 7.0},
                {"mode": "transcript_readback", "last_more": true},
                {"mode": "reply", "parts": [{"part_index": 2, "final": false, "body": "unique section two body text 22222222222222222222222222222222"}], "post_status": "idle", "hold_s": 7.0},
                {"mode": "transcript_readback", "last_more": true},
                {"mode": "reply", "parts": [{"part_index": 3, "final": false, "body": "unique section three body text 333333333333333333333333333333"}], "post_status": "idle", "hold_s": 7.0},
                {"mode": "transcript_readback", "rows": []}
            ]
        }));
        let (res, emitted, _) = fx.run_standalone(SESSION_A, "never ends", true, false);
        assert!(
            res.is_err(),
            "exhausted auto-continue budget must return error, not end_turn"
        );
        assert_eq!(emitted.len(), 3);
        assert_eq!(
            fx.captured_prompts().len(),
            3,
            "1 initial + 2 auto-continue rounds"
        );
        let db = fx.open_journal_ro();
        let (status, rounds, last_part): (String, i64, i64) = db
            .query_row(
                "SELECT status, continuation_round, last_part FROM reply_checkpoints WHERE session_id=? ORDER BY rowid DESC LIMIT 1",
                [SESSION_A],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(status, "budget_reached");
        assert_eq!(rounds, 2);
        assert_eq!(last_part, 3);
        drop(db);

        // Manual `dots continue` resumes cleanly from part 4.
        fx.set_plan(json!({
            "turns": [
                {"mode": "transcript_readback", "last_more": true},
                {"mode": "reply", "parts": [{"part_index": 4, "final": true, "body": "manual finish part 4"}]}
            ]
        }));
        let (rm, em, _) = fx.run_standalone(SESSION_A, "dots continue", true, false);
        assert!(
            rm.is_ok(),
            "manual dots continue after budget_reached must succeed: {rm:?}"
        );
        assert_eq!(em[0].body, "manual finish part 4");
    }
}

#[test]
fn tc_cont_07_duplicate_tail() {
    if isolated_case() {
        return;
    }

    // Subcase B: Duplicate long tail halts immediately (`status='paused_more'`); short common suffix on FINAL succeeds.
    {
        let _env = EnvGuard::set(&[
            ("DOTS_ACP_IDLE_TIMEOUT_S", Some("5")),
            ("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS", Some("3")),
        ]);
        let fx = MultiSessionFixture::new();
        let dup_tail = "repeated-long-tail-segment-0123456789-abcdef";
        fx.set_plan(json!({
            "turns": [
                {"mode": "reply", "parts": [{"part_index": 1, "final": false, "body": format!("Intro\n{dup_tail}")}], "post_status": "idle", "hold_s": 7.0},
                {"mode": "transcript_readback", "last_more": true},
                {"mode": "reply", "parts": [{"part_index": 2, "final": false, "body": format!("Again\n{dup_tail}")}], "post_status": "idle", "hold_s": 7.0},
                {"mode": "transcript_readback", "rows": []}
            ]
        }));
        let (res, published, _) = fx.run_standalone(SESSION_A, "dup tail test", true, false);
        assert_eq!(published.len(), 1);
        assert!(res.is_err());
        assert_eq!(
            fx.captured_prompts().len(),
            2,
            "duplicate tail brake must halt before round 2"
        );
        let db = fx.open_journal_ro();
        let status: String = db
            .query_row(
                "SELECT status FROM reply_checkpoints WHERE session_id=? ORDER BY rowid DESC LIMIT 1",
                [SESSION_A],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "paused_more");

        // Negative boundary: short common suffix "```" (<32 chars) on FINAL must NOT trip dup brake.
        let fx_ok = MultiSessionFixture::new();
        fx_ok.set_plan(json!({
            "turns": [
                {"mode": "reply", "parts": [{"part_index": 1, "final": false, "body": "```rust\nfn a() {}\n```"}], "post_status": "idle", "hold_s": 7.0},
                {"mode": "transcript_readback", "last_more": true},
                {"mode": "reply", "parts": [{"part_index": 2, "final": true, "body": "```rust\nfn b() {}\n```"}]}
            ]
        }));
        let (res_ok, emitted_ok, _) =
            fx_ok.run_standalone(SESSION_A, "short suffix ok", true, false);
        assert!(
            res_ok.is_ok(),
            "legitimate FINAL ending with ``` must not trip dup brake: {res_ok:?}"
        );
        assert_eq!(emitted_ok.len(), 2);
    }
}

#[test]
fn tc_cont_07_byte_budget() {
    if isolated_case() {
        return;
    }

    // Subcase C: Max reply bytes cap (64_000) with staged redraw (PART 1 committed before PART 2 overflows);
    // preserves PART 1, marks `budget_reached`, and subsequent `dots continue` without raising limit refuses pre-launch.
    {
        let _env = EnvGuard::set(&[
            ("DOTS_ACP_MAX_REPLY_BYTES", Some("64000")),
            ("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS", Some("3")),
        ]);
        let fx = MultiSessionFixture::new();
        fx.set_plan(json!({
            "turns": [{
                "mode": "reply",
                "parts": [
                    {"part_index": 1, "final": false, "body": wrapped_payload('x', 40_000), "delay_ms": 100},
                    {"part_index": 2, "final": false, "body": wrapped_payload('y', 30_000), "delay_ms": 500}
                ]
            }]
        }));
        let (res, emitted, _) = fx.run_standalone(SESSION_A, "too big", true, false);
        assert!(res.is_err());
        assert_eq!(
            emitted.len(),
            1,
            "PART 1 must be committed before PART 2 overflows 64 KB"
        );
        assert_eq!(
            fx.captured_prompts().len(),
            1,
            "must not auto-continue past byte limit"
        );
        let db = fx.open_journal_ro();
        let status: String = db
            .query_row(
                "SELECT status FROM reply_checkpoints WHERE session_id=? ORDER BY rowid DESC LIMIT 1",
                [SESSION_A],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "budget_reached");
        drop(db);

        // Subsequent `dots continue` without raising max_reply_bytes refuses BEFORE native launch.
        let (rc, _, disp_c) = fx.run_standalone(SESSION_A, "dots continue", true, false);
        assert!(rc.is_err() && !disp_c);
        assert_eq!(fx.captured_prompts().len(), 1);
    }
}

/// TC-CONT-08: Conflicting fragment (staged same-correlation mutation AND post-FINAL part)
/// aborts, marks `conflict`, preserves original `reply_parts`, and makes zero further continuations.
#[test]
fn tc_cont_08_conflicting_fragment_marks_conflict_and_preserves_evidence() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[
        ("DOTS_ACP_IDLE_TIMEOUT_S", Some("5")),
        ("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS", Some("3")),
    ]);
    let fx = MultiSessionFixture::new();
    // Staged redraw: PART 1 commits first (`delay_ms: 100`), then mutated PART 1 arrives (`delay_ms: 500`).
    fx.set_plan(json!({
        "turns": [{
            "mode": "reply",
            "parts": [
                {"part_index": 1, "final": false, "body": "original-1", "delay_ms": 100},
                {"part_index": 1, "final": false, "body": "mutated-1",  "delay_ms": 500}
            ]
        }]
    }));
    let (res, emitted, _) = fx.run_standalone(SESSION_A, "conflict test", true, false);
    assert!(res.is_err());
    assert_eq!(emitted.len(), 1);
    assert_eq!(
        fx.captured_prompts().len(),
        1,
        "must not continue after conflict"
    );

    let db = fx.open_journal_ro();
    assert!(table_exists(&db, "reply_checkpoints"));
    let status: String = db
        .query_row(
            "SELECT status FROM reply_checkpoints WHERE session_id=? ORDER BY rowid DESC LIMIT 1",
            [SESSION_A],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "conflict");
    let saved_body: String = db
        .query_row(
            "SELECT body FROM reply_parts WHERE part=1 LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(saved_body, "original-1");
}

/// TC-CONT-09: Deterministic local cancellation during `MORE` pause prevents continuation submit
/// & verifies truthful ACP v1 `_meta.dotsCli` and ACP v2 `StopReason::Cancelled` reporting.
#[test]
fn tc_cont_09_local_cancel_during_more_pause_prevents_continuation() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[
        ("DOTS_ACP_IDLE_TIMEOUT_S", Some("5")),
        ("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS", Some("3")),
    ]);
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({
        "turns": [{
            "mode": "reply",
            "parts": [{"part_index": 1, "final": false, "body": "Part 1 before cancel"}],
            "post_status": "idle",
            "hold_s": 8.0
        }]
    }));

    // Deterministically trigger cancel right after PART 1 MORE is emitted (zero timing flakiness!).
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let cancel_bg = cancel.clone();
    let bg = thread::spawn(move || {
        if rx.recv_timeout(Duration::from_secs(6)).is_ok() {
            thread::sleep(Duration::from_millis(100));
            cancel_bg.store(true, Ordering::Release);
        }
    });
    let dispatch = AtomicBool::new(false);
    let mut emitted = Vec::new();
    let engine = fx.standalone_engine();
    let res = engine.execute(
        Execution {
            session: SESSION_A,
            cwd: fx.root.path(),
            prompt: text_prompt("cancel during pause"),
            logical: true,
            suggest: false,
            cancel: &cancel,
            dispatch: &dispatch,
        },
        &mut |p| {
            emitted.push(p);
            let _ = tx.send(());
        },
    );
    bg.join().unwrap();

    assert!(res.is_err());
    assert_eq!(emitted.len(), 1);
    assert_eq!(
        fx.captured_prompts().len(),
        1,
        "local cancel during MORE pause must prevent DOTS-CONTINUE submit"
    );
    let db = fx.open_journal_ro();
    assert!(table_exists(&db, "reply_checkpoints"));
    let status: String = db
        .query_row(
            "SELECT status FROM reply_checkpoints WHERE session_id=? ORDER BY rowid DESC LIMIT 1",
            [SESSION_A],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "paused_more");
}

#[test]
fn tc_cont_09_v1_cancel_metadata() {
    if isolated_case() {
        return;
    }

    // Verify ACP v1 cancel response reports exact `_meta.dotsCli` fields.
    struct HoldAfterMoreBackend(Mutex<Option<mpsc::Sender<()>>>);
    impl Backend for HoldAfterMoreBackend {
        fn has_remote_work(&self) -> bool {
            true
        }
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
            e.dispatch.store(true, Ordering::Release);
            emit(Part {
                index: Some(1),
                final_part: false,
                body: "partial".into(),
            });
            if let Some(tx) = self.0.lock().unwrap().take() {
                let _ = tx.send(());
            }
            while !e.cancel.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(20));
            }
            Err("Cancelled".into())
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let (stx, srx) = mpsc::channel();
    let mut v1c = V1Client::start(
        Arc::new(HoldAfterMoreBackend(Mutex::new(Some(stx)))),
        true,
        false,
    );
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
    v1c.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"hold"}]}}));
    srx.recv_timeout(Duration::from_secs(3)).unwrap();
    v1c.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}));
    let mut cancel_resp = None;
    for _ in 0..10 {
        let v = v1c.recv();
        if v.get("id") == Some(&json!(3)) {
            cancel_resp = Some(v);
            break;
        }
    }
    v1c.close();
    let cr = cancel_resp.expect("v1 cancel response");
    assert_eq!(cr["result"]["stopReason"], json!("cancelled"));
    assert_eq!(
        cr["result"]["_meta"]["dotsCli"],
        json!({"scope":"local","remoteCancellation":"unconfirmed","delivery":"unconfirmed","retrySafe":false})
    );
}

/// TC-CONT-10: `dots recover` interaction with `paused_more` (>64 KB) and multi-round `FINAL` completion.
#[test]
fn tc_cont_10_dots_recover_on_paused_more_and_above_64kb() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[
        ("DOTS_ACP_IDLE_TIMEOUT_S", Some("5")),
        ("DOTS_ACP_MAX_REPLY_BYTES", Some("262144")),
        ("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS", Some("1")),
    ]);
    let fx = MultiSessionFixture::new();
    let p1 = wrapped_payload('A', 40_000);
    let p2 = wrapped_payload('B', 40_000);
    fx.set_plan(json!({
        "turns": [
            {
                "mode": "reply",
                "parts": [
                    {"part_index": 1, "final": false, "body": p1}], "hold_s":7.0},
            {"mode":"transcript_readback","last_more":true},
            {"parts":[
                    {"part_index": 2, "final": false, "body": p2}
                ],
                "post_status": "idle",
                "hold_s": 7.0
            },
            {"mode": "transcript_readback", "rows": []},
            {"mode": "transcript_readback", "rows": []}
        ]
    }));
    let (r1, e1, _) = fx.run_standalone(SESSION_A, "big paused", true, false);
    assert!(r1.is_err());
    assert_eq!(e1.len(), 2);
    assert_ne!(
        fx.captured_prompts()[0]["head"],
        fx.captured_prompts()[1]["head"]
    );
    let head = fx.captured_prompts()[1]["head"]
        .as_str()
        .unwrap()
        .to_string();
    let tail = fx.captured_prompts()[1]["tail"]
        .as_str()
        .unwrap()
        .to_string();

    // Subcase A: `dots recover` renders 80 KB (honoring 256 KB limit) and keeps checkpoint `paused_more`.
    let (r_rec, e_rec, disp_rec) = fx.run_standalone(SESSION_A, "dots recover", true, false);
    assert!(
        r_rec.is_ok(),
        "dots recover must honor configured >64 KB limit: {r_rec:?}"
    );
    assert!(!disp_rec, "dots recover must remain strictly read-only");
    assert_eq!(e_rec.len(), 1);
    assert!(e_rec[0].body.contains(&p1));
    assert!(e_rec[0].body.contains(&p2));
    assert!(e_rec[0].body.contains("[Final reply not confirmed yet]"));

    let db = fx.open_journal_ro();
    let status: String = db
        .query_row(
            "SELECT status FROM reply_checkpoints WHERE session_id=? ORDER BY rowid DESC LIMIT 1",
            [SESSION_A],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "budget_reached");
    drop(db);

    // Subcase B: Now native transcript contains PART 3 FINAL -> `dots recover` completes checkpoint and clears active marker.
    fx.set_plan(json!({
        "turns": [{
            "mode": "transcript_readback",
            "rows": [
                head,
                format!("DOTS-SESSION {SESSION_A}"),
                "DOTS-PART 3 FINAL",
                "Part 3 Late Final",
                tail
            ]
        }]
    }));
    let (r_rec2, e_rec2, disp_rec2) = fx.run_standalone(SESSION_A, "dots recover", true, false);
    assert!(r_rec2.is_ok() && !disp_rec2);
    assert!(e_rec2[0].body.contains("Part 3 Late Final"));
    let db2 = fx.open_journal_ro();
    let status2: String = db2
        .query_row(
            "SELECT status FROM reply_checkpoints WHERE session_id=? ORDER BY rowid DESC LIMIT 1",
            [SESSION_A],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status2, "completed");
    assert!(!fx.standalone_engine().unresolved_delivery(SESSION_A));
}

/// TC-CONT-11: `dots continue` state guards (`completed`/`conflict`/`0-part uncertain`) &
/// new normal turn superseding `paused_more`.
#[test]
fn tc_cont_11_dots_continue_guards_and_new_turn_supersedes_paused_more() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[
        ("DOTS_ACP_IDLE_TIMEOUT_S", Some("5")),
        ("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS", Some("0")),
    ]);
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({
        "turns": [
            {"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "A0 confirmed"}]},
            {"mode": "reply", "parts": [{"part_index": 1, "final": false, "body": "A1 paused"}], "post_status": "idle", "hold_s": 7.0},
            {"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "new topic answer"}]}
        ]
    }));

    // 1. Completed turn guard: `dots continue` makes ZERO native submit.
    assert!(fx
        .run_standalone(SESSION_A, "topic 0", true, false)
        .0
        .is_ok());
    let before = fx.captured_prompts().len();
    let (_, _, disp) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(!disp);
    assert_eq!(fx.captured_prompts().len(), before);

    // 2. Turn 1 pauses at MORE -> new normal turn arrives while paused_more.
    assert!(fx
        .run_standalone(SESSION_A, "topic 1 paused", true, false)
        .0
        .is_err());

    let db = fx.open_journal_ro();
    assert!(table_exists(&db, "message_nodes"));
    let a0_node: String = db
        .query_row(
            "SELECT node_id FROM message_nodes WHERE session_id=? AND role='agent' AND status='confirmed' ORDER BY rowid DESC LIMIT 1",
            [SESSION_A],
            |r| r.get(0),
        )
        .unwrap();
    drop(db);

    assert!(fx
        .run_standalone(SESSION_A, "start something else", true, false)
        .0
        .is_ok());
    assert_eq!(
        fx.captured_prompts().last().unwrap()["parent"].as_str(),
        Some(a0_node.as_str()),
        "new normal turn during paused_more must anchor to last confirmed A0"
    );
    let db = fx.open_journal_ro();
    let old_ckpt_status: String = db
        .query_row(
            "SELECT status FROM reply_checkpoints WHERE session_id=? AND root_run_id=(SELECT run_id FROM receipts WHERE head=?)",
            params![SESSION_A,fx.captured_prompts()[1]["head"].as_str().unwrap()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(old_ckpt_status, "superseded");
    drop(db);

    // Subsequent `dots continue` must NOT resume the superseded checkpoint.
    let count_before = fx.captured_prompts().len();
    let (_, _, disp_sup) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(!disp_sup && fx.captured_prompts().len() == count_before);

    // 3. 0-part uncertain guard in Session B: `dots continue` makes ZERO native submit.
    let fx_u = MultiSessionFixture::new();
    fx_u.set_plan(json!({
        "turns": [
            {"mode": "reply", "parts": [], "disconnect_immediately": true},
            {"mode": "transcript_readback", "rows": []}
        ]
    }));
    assert!(fx_u
        .run_standalone(SESSION_B, "uncertain 0 part", true, false)
        .0
        .is_err());
    let (ru, _, disp_u) = fx_u.run_standalone(SESSION_B, "dots continue", true, false);
    assert!(!disp_u && fx_u.captured_prompts().len() == 1);
    assert!(
        ru.is_err()
            && !fx_u
                .root
                .path()
                .join("unexpected_extra_attempt.txt")
                .exists(),
        "0-part uncertain continue guard must not launch native CLI"
    );
}
