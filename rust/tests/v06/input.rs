use super::*;

// ============================================================================
// Suite C: Long-Input Resilience & Chunked Staged Input (`TC-INP-01..07`)
// ============================================================================

/// TC-INP-01: Dynamic PTY write & draft-confirm budget scaling + mid-write cancel.
#[test]
fn tc_inp_01_dynamic_pty_write_budget_and_large_folded_paste() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some("0"))]);
    let fx = MultiSessionFixture::new();
    // 6.0s fold delay exceeds v0.5.1's fixed 5s paste_verified timeout, exercising v0.6.0's scaled
    // draft-confirm timeout (5s..=15s) for large folded pastes!
    fx.set_plan(json!({
        "turns": [
            {
                "mode": "reply",
                "fold_delay_ms": 6000,
                "paste_timeout_s": 12.0,
                "parts": [{"part_index": 1, "final": true, "body": "folded ok"}]
            },
            {"mode": "stall_write", "hold_s": 5.0}
        ]
    }));

    let payload = format!("HEADER\n{}", "long-line-0123456789\n".repeat(750));
    assert!(payload.chars().count() > readiness::NATIVE_LARGE_PASTE_CHARS);
    let (res, emitted, _) = fx.run_standalone(SESSION_A, &payload, true, false);
    assert!(
        res.is_ok(),
        "15 KB folded paste with 6s render delay must succeed under v0.6.0 scaled draft timeout: {res:?}"
    );
    assert_eq!(emitted[0].body, "folded ok");

    // Mid-write cancel aborts promptly with may_have_sent = false.
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = cancel.clone();
    let write_started = fx.root.path().join("write-started");
    let bg = thread::spawn(move || {
        wait_until(|| write_started.exists());
        cancel_bg.store(true, Ordering::Release);
    });
    let started = Instant::now();
    let (r_cancel, _, dispatched) = fx.run_engine_with(
        &fx.standalone_engine(),
        SESSION_A,
        text_prompt(&payload),
        true,
        false,
        &cancel,
    );
    bg.join().unwrap();
    assert!(r_cancel.is_err() && !dispatched);
    assert!(started.elapsed() < Duration::from_secs(3));
}

/// TC-INP-02: T3 `prepare_body` graceful truncation over 64 KB prior same-run context,
/// non-owner exclusion, and attachment disclosure.
#[test]
fn tc_inp_02_prepare_body_graceful_truncation_over_64kb() {
    if isolated_case() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let store = common::db_fixture(root.path());
    let db = Connection::open(&store.database).unwrap();
    for (id, body, creator, has_att) in [
        ("m1", "A".repeat(45_000), "user", true),
        (
            "m-nonowner",
            "UNTRUSTED_ASSISTANT_TEXT".into(),
            "assistant",
            false,
        ),
        ("m2", "B".repeat(25_000), "user", true),
        ("m3", "C".repeat(12_000), "user", false),
    ] {
        let mut payload = json!({
            "text": body,
            "createdBy": creator,
            "creationSource": "mobile"
        });
        if has_att {
            payload["attachments"] = json!([{"id": format!("att-{id}"), "type": "image"}]);
        }
        db.execute(
            "INSERT INTO orchestration_v2_projection_messages(run_id,thread_id,role,message_id,payload_json) VALUES('run','thread','user',?,?)",
            params![id, payload.to_string()],
        )
        .unwrap();
    }
    common::message(&store, "m4", "final short instruction", "user");
    let latest = store
        .claim(common::S, &text_prompt("final short instruction"), true)
        .unwrap();
    let prepared = store
        .prepare_body(&latest, true)
        .expect("prepare_body must gracefully truncate >64 KB prior context instead of failing");
    assert!(prepared.ends_with("final short instruction"));
    assert!(prepared.contains("earlier same-run context truncated"));
    assert!(
        prepared.contains("prior attachments omitted"),
        "dropped prior message with attachment must be disclosed"
    );
    assert!(prepared.contains("priorAttachments"));
    assert!(!prepared.contains("UNTRUSTED_ASSISTANT_TEXT"));
    assert!(prepared.len() - "final short instruction".len() <= 64_000);
    assert!(
        prepared.find(&"B".repeat(25000)).unwrap() < prepared.find(&"C".repeat(12000)).unwrap()
    );
    assert!(!prepared.contains(&"A".repeat(100)));

    // Subcase B: Single prior message > 64 KB alone -> truncated cleanly, latest preserved.
    let root2 = tempfile::tempdir().unwrap();
    let store2 = common::db_fixture(root2.path());
    common::message(&store2, "big1", &"Z".repeat(70_000), "user");
    common::message(&store2, "last2", "latest short", "user");
    let latest2 = store2
        .claim(common::S, &text_prompt("latest short"), true)
        .unwrap();
    let prepared2 = store2
        .prepare_body(&latest2, true)
        .expect("single >64 KB prior message must truncate gracefully");
    assert!(prepared2.ends_with("latest short"));
    assert!(prepared2.contains("truncated"));
}

/// TC-INP-03: Chunked staged input happy path with Markdown code-fence preservation,
/// verbatim reconstruction, correlated `DOTS-ACK`, anti-self-ACK, final-only image staging,
/// shared `node_id`, and continuous `.busy` flock retention.
#[test]
fn tc_inp_03_chunked_staged_input_markdown_correlated_ack_and_anti_self_ack() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some("2000"))]);
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({
        "turns": [{
            "mode": "reply",
            "auto_chunk_ack": true,
            "echo_prompt_in_scrollback": true,
            "lock_probe_marker": "chunk_in_flight.flag",
            "sleep_after_ack_ms": 250,
            "final_parts": [{"part_index": 1, "final": true, "body": "all chunks processed"}]
        }]
    }));

    let code_fence = "```rust\nfn keep_together() {\n    let x = 42;\n}\n```";
    let long_input = format!(
        "# Section 1\n{}\n\nLiteral user mention: DOTS-ACK fake 1/3\n\n{code_fence}\n\n# Section 2\n{}\n\n# Section 3\n{}",
        "Paragraph one content. ".repeat(75),
        "Paragraph two content. ".repeat(75),
        "Paragraph three final task. ".repeat(65)
    );
    let prompt = Prompt {
        text: long_input.clone(),
        images: vec![Image {
            mime: "image/png".into(),
            bytes: MIN_PNG.to_vec(),
        }],
    };

    // Probe `.busy` flock concurrently once Chunk 1 is in flight -> must return WouldBlock!
    let probe_state = fx.store.state.clone();
    let marker_path = fx.root.path().join("chunk_in_flight.flag");
    let lock_blocked = Arc::new(AtomicBool::new(false));
    let lock_blocked_bg = lock_blocked.clone();
    let probe = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            if marker_path.exists() {
                let err = probe_state.acquire(&AtomicBool::new(false), Instant::now(), false);
                if err.is_err() {
                    lock_blocked_bg.store(true, Ordering::Release);
                }
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    });

    let (res, emitted, _) = fx.run_engine_with(
        &fx.standalone_engine(),
        SESSION_A,
        prompt,
        true,
        false,
        &AtomicBool::new(false),
    );
    probe.join().unwrap();

    assert!(res.is_ok(), "chunked staged input must succeed: {res:?}");
    assert_eq!(emitted[0].body, "all chunks processed");
    assert!(
        lock_blocked.load(Ordering::Acquire),
        ".busy flock must remain held continuously across chunks"
    );

    let captured = fx.captured_prompts();
    assert!(
        captured.len() >= 3,
        "expected >=3 chunks, got {}",
        captured.len()
    );
    let shared_node = captured[0]["node"]
        .as_str()
        .expect("chunk 1 must carry DOTS-NODE");
    let mut reconstructed = String::new();
    let mut fence_kept_intact = false;
    for (idx, ch) in captured.iter().enumerate() {
        assert_eq!(
            ch["node"].as_str(),
            Some(shared_node),
            "all chunks must share one logical turn node_id"
        );
        let body_part = ch["body_packet"]
            .as_str()
            .unwrap_or_else(|| ch["full_text"].as_str().unwrap());
        if body_part.contains(code_fence) {
            fence_kept_intact = true;
        }
        reconstructed.push_str(body_part);
        if idx + 1 < captured.len() {
            assert!(ch["chunk"].is_object());
            assert!(ch["images"].as_array().unwrap().is_empty());
            assert!(
                !ch["full_text"].as_str().unwrap().contains("DOTS-ACK ")
                    || ch["full_text"]
                        .as_str()
                        .unwrap()
                        .contains("<index>/<total>"),
                "prompt must not embed literal self-ACK string"
            );
        }
    }
    assert!(
        fence_kept_intact,
        "small fenced Rust block must not be bisected across chunks"
    );
    assert!(
        reconstructed == long_input,
        "concatenating chunk payloads must reconstruct original prompt verbatim"
    );
    assert_eq!(
        captured.last().unwrap()["images"].as_array().unwrap().len(),
        1
    );

    let db = fx.open_journal_ro();
    assert!(table_exists(&db, "input_chunks"));
    let acked: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM input_chunks WHERE session_id=? AND state='acked' AND length(sha256)=64",
            [SESSION_A],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(acked as usize, captured.len() - 1);
    use sha2::{Digest, Sha256};
    for (i, ch) in captured.iter().enumerate() {
        let digest: String = db
            .query_row(
                "SELECT sha256 FROM input_chunks WHERE group_id=? AND chunk_index=?",
                params![captured[0]["chunk"]["group"].as_str().unwrap(), i + 1],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            format!(
                "{:x}",
                Sha256::digest(ch["body_packet"].as_str().unwrap().as_bytes())
            ),
            digest
        );
    }
}

/// TC-INP-04: Chunked input disconnect & read-only ACK verification via `dots continue`
/// (Subcase A: ACK present -> sends ONLY Chunk 3; Subcase B: ACK missing -> refuses to resend/advance).
#[test]
fn tc_inp_04_chunked_input_disconnect_and_readonly_ack_resume() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some("2000"))]);
    let long_input = format!(
        "PartA {}\n\nPartB {}\n\nPartC {}",
        "a".repeat(1850),
        "b".repeat(1850),
        "c".repeat(1500)
    );

    // Recover either generation of chunk acknowledgements. Only chunk 3 may be sent.
    for prefix in ["T3", "DOTS"] {
        let fx = MultiSessionFixture::new();
        fx.set_plan(json!({
            "turns": [
                {
                    "mode": "reply",
                    "auto_chunk_ack": true,
                    "disconnect_on_chunk_index": 2
                },
                {"mode": "transcript_readback", "rows": []}
            ]
        }));
        let (r1, _, disp1) = fx.run_standalone(SESSION_A, &long_input, true, false);
        assert!(r1.is_err() && disp1);
        assert!(fx.standalone_engine().unresolved_delivery(SESSION_A));

        let captured = fx.captured_prompts();
        assert_eq!(captured.len(), 2, "Chunk 1 acked, Chunk 2 disconnected");
        let group_id = captured[1]["chunk"]["group"]
            .as_str()
            .expect("group_id")
            .to_string();
        let total = captured[1]["chunk"]["total"].as_i64().unwrap();
        let c2_head = captured[1]["head"].as_str().unwrap().to_string();
        let c2_tail = captured[1]["tail"].as_str().unwrap().to_string();

        fx.set_plan(json!({
            "turns": [
                {
                    "mode": "transcript_readback",
                    "rows": [
                        c2_head,
                        format!("{prefix}-SESSION {SESSION_A}"),
                        format!("{prefix}-PART 1 FINAL"),
                        format!("{prefix}-ACK {group_id} 2/{total}"),
                        c2_tail
                    ]
                },
                {
                    "mode": "reply",
                    "parts": [{"part_index": 1, "final": true, "body": "chunk 3 resumed done"}]
                }
            ]
        }));
        let (r2, e2, _) = fx.run_standalone(SESSION_A, "dots continue", true, false);
        assert!(r2.is_ok(), "Subcase A dots continue must complete: {r2:?}");
        assert_eq!(e2[0].body, "chunk 3 resumed done");
        let resumed = fx.captured_prompts();
        assert_eq!(resumed.len(), 1, "must send ONLY Chunk 3");
        assert_eq!(resumed[0]["chunk"]["group"], group_id);
        assert_eq!(resumed[0]["chunk"]["index"], 3);
        let text = captured
            .iter()
            .chain(&resumed)
            .map(|v| v["body_packet"].as_str().unwrap())
            .collect::<String>();
        assert_eq!(text, long_input);
        assert!(!fx.standalone_engine().unresolved_delivery(SESSION_A));
    }
}

#[test]
fn tc_inp_04_missing_ack() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some("2000"))]);
    let long_input = format!(
        "PartA {}\n\nPartB {}\n\nPartC {}",
        "a".repeat(1850),
        "b".repeat(1850),
        "c".repeat(1500)
    );

    // Subcase B: Transcript does NOT contain Chunk 2's ACK -> refuses to resend Chunk 2 or send Chunk 3.
    {
        let fx = MultiSessionFixture::new();
        fx.set_plan(json!({
            "turns": [
                {
                    "mode": "reply",
                    "auto_chunk_ack": true,
                    "disconnect_on_chunk_index": 2
                },
                {"mode": "transcript_readback", "rows": []}
            ]
        }));
        assert!(fx
            .run_standalone(SESSION_A, &long_input, true, false)
            .0
            .is_err());

        fx.set_plan(json!({
            "turns": [{"mode": "transcript_readback", "rows": []}]
        }));
        let (rb, _, disp_b) = fx.run_standalone(SESSION_A, "dots continue", true, false);
        assert!(
            rb.is_err() && !disp_b,
            "Subcase B must refuse to resend Chunk 2 or advance to Chunk 3"
        );
        assert!(fx.captured_prompts().is_empty());
        let db = fx.open_journal_ro();
        let c2_state: String = db
            .query_row(
                "SELECT state FROM input_chunks WHERE session_id=? AND chunk_index=2 ORDER BY rowid DESC LIMIT 1",
                [SESSION_A],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(c2_state, "uncertain");
    }
}

/// TC-INP-05: Premature non-ACK answer aborts chunked staging immediately and leaves Chunk 1 unacked.
#[test]
fn tc_inp_05_premature_non_ack_answer_aborts_chunked_staging() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some("2000"))]);
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({
        "turns": [{
            "mode": "reply",
            "max_submits": 3,
            "submits": [
                {"parts": [{"part_index": 1, "final": true, "body": "Here is my premature answer!"}]}
            ]
        }]
    }));
    let long_input = format!(
        "{}\n\n{}\n\n{}",
        "a".repeat(1850),
        "b".repeat(1850),
        "c".repeat(1500)
    );
    let (res, _, _) = fx.run_standalone(SESSION_A, &long_input, true, false);
    assert!(
        res.is_err(),
        "premature non-ACK response must abort chunk staging"
    );
    assert_eq!(fx.captured_prompts().len(), 1);
    let db = fx.open_journal_ro();
    assert!(table_exists(&db, "input_chunks"));
    let c1_state: String = db
        .query_row(
            "SELECT state FROM input_chunks WHERE session_id=? AND chunk_index=1 ORDER BY rowid DESC LIMIT 1",
            [SESSION_A],
            |r| r.get(0),
        )
        .unwrap();
    assert!(res.unwrap_err().contains("ACK"));
    assert_eq!(
        fs::read_to_string(fx.root.path().join("drafts.jsonl"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert_ne!(
        c1_state, "acked",
        "aborted Chunk 1 must NOT be marked acked"
    );
}

/// TC-INP-06: Chunking default (`20_000`), disable switch (`0`) & bounds validation + CLI diagnostics.
#[test]
fn tc_inp_06_chunking_config_default_disable_bounds_and_diagnostics() {
    if isolated_case() {
        return;
    }
    let bin = env!("CARGO_BIN_EXE_dots-acp");
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("state");

    let check = Command::new(bin)
        .args(["--check", "--state-dir", state_dir.to_str().unwrap()])
        .env("HOME", tmp.path())
        .env_remove("DOTS_ACP_INPUT_CHUNK_CHARS")
        .output()
        .unwrap();
    assert!(check.status.success());
    let v: Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(
        v["input_chunk_chars"],
        json!(0),
        "--check must report default input_chunk_chars=0: {v}"
    );

    let doc = Command::new(bin)
        .args([
            "doctor",
            "--offline",
            "--json",
            "--state-dir",
            state_dir.to_str().unwrap(),
        ])
        .env("HOME", tmp.path())
        .env("DOTS_ACP_INPUT_CHUNK_CHARS", "16384")
        .output()
        .unwrap();
    verify_doctor(&doc);
    assert!(
        serde_json::from_slice::<Value>(&doc.stdout).unwrap()["limits"]["input_chunk_chars"]
            == 16384,
        "doctor --json must report effective input_chunk_chars"
    );
}

#[test]
fn tc_inp_06_bounds() {
    if isolated_case() {
        return;
    }

    for good in ["0", "1024", "262144"] {
        let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some(good))]);
        assert!(
            TransportPolicy::from_env().is_ok(),
            "{good} must be accepted"
        );
    }
    for bad in ["1023", "262145", "-1", "bad"] {
        let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some(bad))]);
        let err = TransportPolicy::from_env()
            .expect_err(&format!("DOTS_ACP_INPUT_CHUNK_CHARS={bad} must fail"));
        assert!(!err.may_have_sent && err.code == 41);
    }
}

#[test]
fn tc_inp_06_disabled() {
    if isolated_case() {
        return;
    }

    // `0` disables chunking and submits a 21,000-char prompt as a single folded paste.
    let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some("0"))]);
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({
        "turns": [{"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "single folded"}]}]
    }));
    let (res, emitted, _) = fx.run_standalone(SESSION_A, &"q".repeat(21000), true, false);
    assert!(res.is_ok());
    assert_eq!(emitted[0].body, "single folded");
    assert_eq!(fx.captured_prompts().len(), 1);
    assert!(fx.captured_prompts()[0]["chunk"].is_null());
}

/// TC-INP-07: Chunking boundary safety (pre-Chunk-1 control-char validation, mid-chunk
/// `verify_current` change & cancel, multi-byte UTF-8 / oversized single-line & code-block splitting).
#[test]
fn tc_inp_07_chunking_pre_validation_mid_cancel_and_utf8_boundaries() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some("2000"))]);

    // Subcase A: Control char `\x1b` inside Chunk 3/3 fails BEFORE submitting Chunk 1/3.
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({
        "turns": [{"mode": "reply", "auto_chunk_ack": true}]
    }));
    let bad_chunk3 = format!("{}\n\n{}\n\nbad\x1bseq", "a".repeat(2100), "b".repeat(2100));
    let (res, _, dispatched) = fx.run_standalone(SESSION_A, &bad_chunk3, true, false);
    assert!(res.is_err() && !dispatched);
    assert!(
        fx.captured_prompts().is_empty(),
        "invalid control char in later chunk must reject BEFORE submitting Chunk 1"
    );
}

#[test]
fn tc_inp_07_cancel_after_ack() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some("2000"))]);

    // Subcase B: Mid-chunk cancel after Chunk 1 ACK aborts BEFORE Chunk 2 Enter (`dispatched == true`).
    let fx_cancel = MultiSessionFixture::new();
    fx_cancel.set_plan(json!({
        "turns": [{
            "mode": "reply",
            "auto_chunk_ack": true,
            "lock_probe_marker": "chunk1_acked.flag",
            "sleep_after_ack_ms": 400,
            "final_parts": [{"part_index": 1, "final": true, "body": "must not finish"}]
        }]
    }));
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = cancel.clone();
    let path = fx_cancel.store.state.journal();
    let bg = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            if Connection::open_with_flags(&path,OpenFlags::SQLITE_OPEN_READ_ONLY).and_then(|db|db.query_row("SELECT COUNT(*)>0 FROM input_chunks WHERE chunk_index=1 AND state=\'acked\'",[],|r|r.get::<_,bool>(0))).unwrap_or(false) {
                cancel_bg.store(true, Ordering::Release);
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
    });
    let chunked_body = format!(
        "{}\n\n{}\n\n{}",
        "a".repeat(1850),
        "b".repeat(1850),
        "c".repeat(1500)
    );
    let (rc, _, disp_c) = fx_cancel.run_engine_with(
        &fx_cancel.standalone_engine(),
        SESSION_A,
        text_prompt(&chunked_body),
        true,
        false,
        &cancel,
    );
    bg.join().unwrap();
    assert!(
        rc.is_err() && disp_c,
        "mid-chunk cancel after Chunk 1 must report dispatched=true"
    );
    assert_eq!(
        fx_cancel.captured_prompts().len(),
        1,
        "Chunk 2 must NOT be submitted after cancel following Chunk 1 ACK"
    );
}

#[test]
fn tc_inp_07_unicode() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some("2000"))]);

    // Subcase C: Indivisible 4,400-char multi-byte UTF-8 line + oversized 5,000-char code block split cleanly.
    let fx_utf8 = MultiSessionFixture::new();
    fx_utf8.set_plan(json!({
        "turns": [
            {"mode": "reply", "auto_chunk_ack": true, "final_parts": [{"part_index": 1, "final": true, "body": "utf8 chunks ok"}]},
            {"mode": "reply", "auto_chunk_ack": true, "final_parts": [{"part_index": 1, "final": true, "body": "big fence ok"}]}
        ]
    }));
    let dense_utf8 = "廣東話🚀".repeat(1100);
    let (r_utf8, e_utf8, _) = fx_utf8.run_standalone(SESSION_A, &dense_utf8, true, false);
    assert!(
        r_utf8.is_ok(),
        "indivisible multi-byte UTF-8 line must split cleanly: {r_utf8:?}"
    );
    assert_eq!(e_utf8[0].body, "utf8 chunks ok");
    assert!(fx_utf8.captured_prompts().len() >= 3);

    assert_eq!(
        fx_utf8
            .captured_prompts()
            .iter()
            .map(|v| v["body_packet"].as_str().unwrap())
            .collect::<String>(),
        dense_utf8
    );
    let big_fence = format!("```text\n{}\n```", "z".repeat(5000));
    let (r_fence, e_fence, _) = fx_utf8.run_standalone(SESSION_A, &big_fence, true, false);
    assert!(
        r_fence.is_ok(),
        "oversized code block must split gracefully without loop: {r_fence:?}"
    );
    assert_eq!(e_fence[0].body, "big fence ok");
}
