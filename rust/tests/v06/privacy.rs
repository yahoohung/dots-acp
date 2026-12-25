use super::*;

// ============================================================================
// Suite D: Privacy, Security & Cross-Session Isolation (`TC-SEC-01..02`)
// ============================================================================

/// TC-SEC-01: Owner-private permissions & sanitized diagnostics / error strings for both
/// `reply_checkpoints.tail_anchor` and `input_chunks`.
#[test]
fn tc_sec_01_owner_private_storage_and_sanitized_diagnostics() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[
        ("DOTS_ACP_IDLE_TIMEOUT_S", Some("5")),
        ("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS", Some("0")),
        ("DOTS_ACP_INPUT_CHUNK_CHARS", Some("2000")),
    ]);
    let fx = MultiSessionFixture::new();
    let secret_tail = "TOP_SECRET_TAIL_ANCHOR_XYZ_987654";
    let secret_chunk = "TOP_SECRET_CHUNK_BODY_ABC_123456";
    fx.set_plan(json!({
        "turns": [
            {
                "mode": "reply",
                "parts": [{"part_index": 1, "final": false, "body": format!("prefix {secret_tail}")}],
                "post_status": "idle",
                "hold_s": 7.0
            },
            {
                "mode": "reply",
                "max_submits": 3,
                "submits": [{"parts": [{"part_index": 1, "final": true, "body": "premature abort"}]}]
            }
        ]
    }));

    let (res, _, _) = fx.run_standalone(SESSION_A, "secret turn", true, false);
    let err_msg = res.unwrap_err();
    assert!(!err_msg.contains(secret_tail));

    let chunk_body = format!(
        "{secret_chunk}\n{}\n\n{}",
        "x".repeat(2100),
        "y".repeat(2100)
    );
    let (res_c, _, _) = fx.run_standalone(SESSION_B, &chunk_body, true, false);
    let err_c = res_c.unwrap_err();
    assert!(!err_c.contains(secret_chunk));

    let db = fx.open_journal_ro();
    assert!(
        table_exists(&db, "reply_checkpoints") && table_exists(&db, "input_chunks"),
        "both reply_checkpoints and input_chunks tables must exist"
    );
    let stored_anchor: String = db
        .query_row(
            "SELECT tail_anchor FROM reply_checkpoints WHERE session_id=? ORDER BY rowid DESC LIMIT 1",
            [SESSION_A],
            |r| r.get(0),
        )
        .unwrap();
    assert!(stored_anchor.contains(secret_tail));
    assert!(db
        .query_row(
            "SELECT COUNT(*)>0 FROM input_chunks WHERE session_id=?",
            [SESSION_B],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());
    drop(db);

    assert_eq!(
        fs::metadata(&fx.store.state.root)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(fx.store.state.journal())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    let bin = env!("CARGO_BIN_EXE_dots-acp");
    for args in [
        vec![
            "--check",
            "--state-dir",
            fx.store.state.root.to_str().unwrap(),
        ],
        vec![
            "doctor",
            "--offline",
            "--json",
            "--state-dir",
            fx.store.state.root.to_str().unwrap(),
        ],
    ] {
        let out = Command::new(bin)
            .args(&args)
            .env("HOME", fx.root.path())
            .output()
            .unwrap();
        if args[0] == "doctor" {
            verify_doctor(&out)
        } else {
            assert!(out.status.success())
        }
        assert!(serde_json::from_slice::<Value>(&out.stdout)
            .unwrap()
            .is_object());
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!combined.contains(secret_tail));
        assert!(!combined.contains(secret_chunk));
    }
}

/// TC-SEC-02: Strict cross-session isolation for checkpoints and `input_chunks`.
#[test]
fn tc_sec_02_strict_cross_session_isolation_for_checkpoints_and_chunks() {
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
            {"mode": "reply", "parts": [{"part_index": 1, "final": false, "body": "Session A secret partial"}], "post_status": "idle", "hold_s": 7.0},
            {"mode": "reply", "parts": [{"part_index": 1, "final": true, "body": "Session B normal ok"}]},
            {"mode": "transcript_readback", "last_more": true},
            {"mode": "reply", "parts": [{"part_index": 2, "final": true, "body": "Session A resumed ok"}]}
        ]
    }));

    // Session A pauses at MORE.
    assert!(fx
        .run_standalone(SESSION_A, "A work", true, false)
        .0
        .is_err());

    // Session B runs normal prompt, dots recover, and dots continue -> zero bleed from Session A.
    let (rb1, eb1, _) = fx.run_standalone(SESSION_B, "B work", true, false);
    assert!(rb1.is_ok(), "Session B normal turn must succeed: {rb1:?}");
    assert_eq!(eb1[0].body, "Session B normal ok");
    let b_cap = fx
        .captured_prompts()
        .into_iter()
        .find(|c| c["session"].as_str() == Some(SESSION_B))
        .unwrap();
    assert_eq!(
        b_cap["parent"].as_str(),
        Some("ROOT"),
        "Session B must start at ROOT, never Session A's paused node"
    );

    let (rb_rec, eb_rec, _) = fx.run_standalone(SESSION_B, "dots recover", true, false);
    assert!(rb_rec.is_ok());
    assert!(
        !eb_rec[0].body.contains("Session A secret partial"),
        "Session B dots recover must never leak Session A partial reply"
    );

    let (_, eb_cont, disp_b_cont) = fx.run_standalone(SESSION_B, "dots continue", true, false);
    assert!(!disp_b_cont);
    assert!(eb_cont
        .iter()
        .all(|p| !p.body.contains("Session A secret partial")));

    // Session A's checkpoint remains intact and resumable afterwards.
    let (ra2, ea2, _) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(
        ra2.is_ok(),
        "Session A checkpoint must remain intact after Session B activity: {ra2:?}"
    );
    assert_eq!(ea2[0].body, "Session A resumed ok");
}
