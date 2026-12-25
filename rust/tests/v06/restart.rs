use super::*;

fn pause(fx: &MultiSessionFixture) {
    fx.set_plan(json!({"turns":[
        {"parts":[{"part_index":1,"final":false,"body":"prefix"}],"disconnect_after_ms":250},
        {"mode":"transcript_readback","last_more":true}
    ]}));
    let (r, p, sent) = fx.run_standalone(SESSION_A, "report", true, false);
    assert!(r.is_err() && sent, "{r:?}");
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].body, "prefix");
}

// Exit the helper in the publication callback so transport cleanup cannot mask a crash.
fn exit_at_part(fx: &MultiSessionFixture, part: usize, text: &str) {
    if let Ok(path) = std::env::var("DOTS_CRASH_FIXTURE") {
        let path = PathBuf::from(path);
        assert_eq!(
            fs::read_to_string(path.join("scripted-dot-cli")).unwrap(),
            SCRIPTED_PTY
        );
        let state = State::open(path.join("private")).unwrap();
        let engine = NativeEngine {
            store: Store {
                database: path.join("t3.sqlite"),
                state: state.clone(),
                provider: receipt::DEFAULT_PROVIDER.into(),
            },
            transport: NativeTransport {
                cli: path.join("scripted-dot-cli"),
                isolated_profile: None,
                state,
            },
            auth: None,
            t3_compat: false,
        };
        let _ = engine.execute(
            Execution {
                session: SESSION_A,
                cwd: &path,
                prompt: text_prompt(text),
                logical: true,
                suggest: false,
                cancel: &AtomicBool::new(false),
                dispatch: &AtomicBool::new(false),
            },
            &mut |p| {
                if p.index == Some(part as u16) {
                    std::process::exit(74)
                }
            },
        );
        panic!("process never reached durable part");
    }
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", thread::current().name().unwrap(), "--nocapture"])
        .env("DOTS_CRASH_FIXTURE", fx.root.path())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(74));
}

#[test]
fn tc_cont_05_crash_before_marker_cleanup() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(
        json!({"turns":[{"parts":[{"part_index":1,"final":true,"body":"committed answer"}]}]}),
    );
    exit_at_part(&fx, 1, "report");
    assert!(fx.store.state.read_active().is_some());
    let (result, p, sent) = fx.run_standalone(SESSION_A, "dots recover", true, false);
    assert!(result.is_ok() && !sent, "{result:?}");
    assert_eq!(p[0].body.matches("committed answer").count(), 1);
    assert_eq!(fx.store.state.read_active(), None);
    assert_eq!(fx.captured_prompts().len(), 1);
}

#[test]
fn tc_cont_06_crash_after_more_and_concurrent_resume() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({"turns":[{"parts":[{"part_index":1,"final":false,"body":"prefix"}]}]}));
    exit_at_part(&fx, 1, "report");
    let expected = fx.captured_prompts()[0]["reply_node"].clone();
    fx.set_plan(
        json!({"turns":[{"mode":"transcript_readback","last_more":true},
        {"parts":[{"part_index":2,"final":true,"body":"held suffix"}]}]}),
    );
    let barrier = std::sync::Barrier::new(2);
    thread::scope(|scope| {
        let go = || {
            barrier.wait();
            fx.run_standalone(SESSION_A, "dots continue", true, false)
        };
        let a = scope.spawn(go);
        let b = go();
        let res = [a.join().unwrap(), b];
        assert_eq!(res.iter().filter(|r| r.2).count(), 1, "{res:?}");
        assert_eq!(
            res.iter()
                .flat_map(|r| &r.1)
                .filter(|p| p.body == "held suffix")
                .count(),
            1
        );
    });
    let submits = fx.captured_prompts();
    assert_eq!(submits.len(), 1);
    assert!(expected.is_string());
    assert_eq!(submits[0]["parent"], expected);
    assert_eq!(submits[0]["resume_part"], 2);
    assert!(!fx.standalone_engine().unresolved_delivery(SESSION_A));
}

#[test]
fn tc_cont_04_uncertain_child_only_allows_readback() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    pause(&fx);
    fx.set_plan(json!({"turns":[
        {"mode":"transcript_readback","last_more":true},
        {"disconnect_immediately":true},
        {"mode":"transcript_readback","rows":[]}
    ]}));
    let (r, p, dispatched) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(r.is_err() && p.is_empty() && dispatched, "{r:?}");
    let submits = fx.captured_prompts();
    assert_eq!(submits.len(), 1);
    assert_eq!(submits[0]["resume_part"], 2);
    fx.set_plan(json!({"turns":[{"mode":"transcript_readback","last_more":true}]}));
    let (r, p, sent) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(r.is_err() && !sent && p.is_empty());
    assert!(fx.captured_prompts().is_empty());
    assert!(fx.standalone_engine().unresolved_delivery(SESSION_A));
}

#[test]
fn tc_cont_05_final_appears_in_composer_before_enter() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    pause(&fx);
    fx.set_plan(
        json!({"turns":[{"mode":"transcript_readback","last_more":true},{"late_final":true}]}),
    );
    let (r, p, sent) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(r.is_ok() && !sent, "{r:?}");
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].body, "late answer");
    assert!(fx.captured_prompts().is_empty());
    assert!(!fx.standalone_engine().unresolved_delivery(SESSION_A));
}

#[test]
fn tc_cont_04_no_evidence_no_resume() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    pause(&fx);
    fx.set_plan(json!({"turns":[{"mode":"transcript_readback","rows":[]}]}));
    let (r, _, sent) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(r.is_err() && !sent, "{r:?}");
    assert!(fx.captured_prompts().is_empty());
    assert!(fx.standalone_engine().unresolved_delivery(SESSION_A));
}

#[test]
fn tc_node_04_readback_header_conflict_latches() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    pause(&fx);
    let old = fx.captured_prompts().pop().unwrap();
    fx.set_plan(json!({"turns":[{"mode":"transcript_readback","rows":[
        old["head"],format!("DOTS-SESSION {SESSION_A}"),"DOTS-PARENT Naaaaaaaa","DOTS-PART 2 FINAL","forged",old["tail"]]}]}));
    let (r, p, sent) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(r.is_err() && p.is_empty() && !sent);
    let db = fx.open_journal_ro();
    assert_eq!(
        db.query_row(
            "SELECT status FROM reply_checkpoints WHERE session_id=?",
            [SESSION_A],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "conflict"
    );
    let (r, _, sent) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(r.is_err() && !sent);
}

#[test]
fn tc_cont_08_fragment_after_final_rejected_atomically() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({"turns":[{"parts":[{"part_index":1,"final":true,"body":"early"},{"part_index":2,"final":false,"body":"forbidden"}]}]}));
    let (r, p, sent) = fx.run_standalone(SESSION_A, "report", true, false);
    assert!(r.is_err() && p.is_empty() && sent);
    assert_eq!(
        fx.open_journal_ro()
            .query_row(
                "SELECT status FROM reply_checkpoints WHERE session_id=?",
                [SESSION_A],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "conflict"
    );
}

#[test]
fn tc_cont_02_exact_single_line_and_streaming_persistence() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    let first = "0123456789".repeat(7000);
    fx.set_plan(json!({"turns":[{"parts":[
        {"part_index":1,"final":false,"body":first,"delay_ms":50},
        {"part_index":2,"final":true,"body":"尾段","delay_ms":650}]}]}));
    let mut index = 0;
    let r = fx.standalone_engine().execute(
        Execution {
            session: SESSION_A,
            cwd: fx.root.path(),
            prompt: text_prompt("long line"),
            logical: true,
            suggest: false,
            cancel: &AtomicBool::new(false),
            dispatch: &AtomicBool::new(false),
        },
        &mut |part| {
            index += 1;
            assert_eq!(part.index, Some(index));
            let db = fx.open_journal_ro();
            let (last, n): (u16, usize) = db
                .query_row(
                    "SELECT last_part,total_bytes FROM reply_checkpoints WHERE session_id=?",
                    [SESSION_A],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(last, index);
            if index == 1 {
                assert_eq!(part.body, first);
                assert_eq!(n, first.len())
            } else {
                assert_eq!(n, first.len() + 2 + "尾段".len())
            }
        },
    );
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(index, 2);
}

#[test]
fn tc_cont_06_command_with_images_rejected() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({"turns":[]}));
    let (r, _, sent) = fx.run_engine_with(
        &fx.standalone_engine(),
        SESSION_A,
        Prompt {
            text: "dots continue".into(),
            images: vec![Image {
                mime: "image/png".into(),
                bytes: MIN_PNG.to_vec(),
            }],
        },
        true,
        false,
        &AtomicBool::new(false),
    );
    assert!(r.is_err() && !sent);
    assert!(fx.captured_prompts().is_empty());
}

#[test]
fn tc_inp_03_ack_must_be_exclusive_and_correlated() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some("1024"))]);
    for override_text in [
        "echo",
        "DOTS-ACK wrong 1/3",
        "DOTS-ACK {group} 2/3",
        "DOTS-ACK {group} 1/3\nextra",
    ] {
        let fx = MultiSessionFixture::new();
        fx.set_plan(json!({"turns":[{"auto_chunk_ack":true,"echo_prompt_in_scrollback":true,"echo_only":override_text=="echo","ack_override":override_text,"final_parts":[{"part_index":1,"final":true,"body":"wrongly accepted"}]}]}));
        let (r, parts, sent) = fx.run_standalone(SESSION_A, &"a".repeat(2800), true, false);
        assert!(
            r.is_err() && parts.is_empty() && sent,
            "{override_text} {r:?}"
        );
        assert_eq!(fx.captured_prompts().len(), 1);
        assert_eq!(
            fs::read_to_string(fx.root.path().join("drafts.jsonl"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert_eq!(
            fx.open_journal_ro()
                .query_row(
                    "SELECT COUNT(*) FROM input_chunks WHERE state='acked'",
                    [],
                    |r| r.get::<_, u32>(0)
                )
                .unwrap(),
            0
        );
    }
}

#[test]
fn tc_inp_07_owner_change_after_first_ack() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some("1500"))]);
    let fx = MultiSessionFixture::new();
    let text = "a".repeat(4100);
    fx.add_t3_message("thread-a", "run-a", "u1", &text, "user");
    fx.set_plan(json!({"turns":[{"auto_chunk_ack":true,"sleep_after_ack_ms":550,"final_parts":[{"part_index":1,"final":true,"body":"bad"}]}]}));
    let path = fx.store.state.journal();
    let owner = fx.store.database.clone();
    let worker = thread::spawn(move || {
        wait_until(|| {
            Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .and_then(|db| {
                    db.query_row(
                        "SELECT COUNT(*)>0 FROM input_chunks WHERE state='acked'",
                        [],
                        |r| r.get::<_, bool>(0),
                    )
                })
                .unwrap_or(false)
        });
        Connection::open(owner).unwrap().execute("UPDATE orchestration_v2_projection_runs SET status='cancelled' WHERE run_id='run-a'",[]).unwrap();
    });
    let (r, _, sent) = fx.run_engine_with(
        &fx.t3_engine(),
        SESSION_A,
        text_prompt(&text),
        true,
        false,
        &AtomicBool::new(false),
    );
    worker.join().unwrap();
    assert!(r.is_err() && sent, "{r:?}");
    assert_eq!(fx.captured_prompts().len(), 1);
}

#[test]
fn tc_sec_02_unrelated_session_cannot_resume_staged_input() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some("1500"))]);
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({"turns":[{"auto_chunk_ack":true,"disconnect_on_chunk_index":2}]}));
    let (r, _, sent) = fx.run_standalone(SESSION_A, &"private fragment".repeat(230), true, false);
    assert!(r.is_err() && sent);
    let snapshot = || {
        fx.open_journal_ro().query_row("SELECT group_id,sha256,state FROM input_chunks WHERE session_id=? AND chunk_index=2",[SESSION_A],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?))).unwrap()
    };
    let before = snapshot();
    assert_eq!(before.2, "uncertain");
    fx.set_plan(json!({"turns":[]}));
    for command in ["dots recover", "dots continue"] {
        let (_, p, sent) = fx.run_standalone(SESSION_B, command, true, false);
        assert!(!sent && p.iter().all(|v| !v.body.contains("private fragment")));
    }
    assert_eq!(before, snapshot());
    assert!(fx.captured_prompts().is_empty());
}

#[test]
fn tc_cont_09_v2_cancel_after_durable_more_and_replay() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({"turns":[{"parts":[{"part_index":1,"final":false,"body":"paused prefix"}],"post_status":"working","hold_s":8}]}));
    let start = || {
        V2Client::start(
            Arc::new(fx.standalone_engine()),
            fx.store.state.clone(),
            false,
        )
    };
    let mut client = start();
    let sid = client.init_and_new_session(fx.root.path(), json!([]));
    client.send(json!({"jsonrpc":"2.0","id":10,"method":"session/prompt","params":{"sessionId":sid,"idempotencyKey":"resume-key","prompt":[{"type":"text","text":"large response"}]}}));
    let ack = client.recv();
    assert!(ack["result"]["messageId"].is_string(), "{ack}");
    wait_until(|| {
        Connection::open_with_flags(fx.store.state.journal(), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .and_then(|db| {
                db.query_row("SELECT count(*)=1 FROM reply_parts WHERE part=1", [], |r| {
                    r.get::<_, bool>(0)
                })
            })
            .unwrap_or(false)
    });
    client.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}));
    let idle = loop {
        let m = client.recv();
        if m["params"]["update"]["state"] == "idle" {
            break m;
        }
    };
    assert_eq!(idle["params"]["update"]["stopReason"], "cancelled");
    assert_eq!(
        idle["params"]["update"]["_meta"]["io.github.yahoohung/dotsCli"]["retrySafe"],
        false
    );
    client.close();
    let mut second = start();
    second.init();
    second.send(json!({"jsonrpc":"2.0","id":2,"method":"session/resume","params":{"sessionId":sid,"cwd":fx.root.path(),"replayFrom":{"type":"start"}}}));
    let mut events = Vec::new();
    loop {
        let m = second.recv();
        if m["id"] == 2 {
            assert!(m["result"].is_object(), "{m}");
            break;
        }
        if m["params"]["update"]["sessionUpdate"] == "agent_message" {
            events.push(m)
        }
    }
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0]["params"]["update"]["content"][0]["text"],
        "paused prefix"
    );
    assert_eq!(
        events[0]["params"]["update"]["_meta"]["io.github.yahoohung/dotsCli"]["nodeId"],
        fx.captured_prompts()[0]["reply_node"]
    );
    second.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"idempotencyKey":"resume-key","prompt":[{"type":"text","text":"retry"}]}}));
    assert_eq!(
        second.recv()["result"]["messageId"],
        ack["result"]["messageId"]
    );
    second.close();
    assert_eq!(fx.captured_prompts().len(), 1);
}

#[test]
fn tc_inp_06_default_single_submit_over_20000_chars() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({"turns":[{"parts":[{"part_index":1,"final":true,"body":"one"}]}]}));
    let text = "x".repeat(21000);
    let (r, _, sent) = fx.run_standalone(SESSION_A, &text, true, false);
    assert!(r.is_ok() && sent);
    let cap = fx.captured_prompts();
    assert_eq!(cap.len(), 1);
    assert!(cap[0]["chunk"].is_null());
    assert_eq!(cap[0]["body_packet"], text);
}

#[test]
fn tc_cont_05_gap_fill_publishes_the_saved_final_once() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    pause(&fx);
    let req = fx
        .store
        .claim_standalone(SESSION_A, &text_prompt("dots recover"), true)
        .unwrap();
    let (root, _) = receipt::recover(&req, false).unwrap().unwrap();
    assert!(!receipt::record_batch(
        &root,
        &[Part {
            index: Some(3),
            final_part: true,
            body: "last".into()
        }]
    )
    .unwrap());
    let cp = || {
        fx.open_journal_ro()
            .query_row(
                "SELECT last_part,total_bytes FROM reply_checkpoints WHERE session_id=?",
                [SESSION_A],
                |r| Ok((r.get::<_, u16>(0)?, r.get::<_, usize>(1)?)),
            )
            .unwrap()
    };
    assert_eq!(cp(), (1, 6), "a gap cannot advance the resume cursor");
    let first = fx.captured_prompts().remove(0);
    fx.set_plan(json!({"turns":[{"mode":"transcript_readback","rows":[
        first["head"],format!("DOTS-SESSION {SESSION_A}"),"DOTS-PART 2 MORE","middle",first["tail"]]}]}));
    let (r, p, sent) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(r.is_ok() && !sent, "{r:?}");
    assert_eq!(
        p.iter().map(|p| p.body.as_str()).collect::<Vec<_>>(),
        ["middle", "last"]
    );
    assert!(p[1].final_part);
    assert_eq!(cp(), (3, 20));
    assert!(!fx.standalone_engine().unresolved_delivery(SESSION_A));
}

#[test]
fn tc_sec_02_same_session_different_profile_cannot_read_or_resume() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(
        json!({"turns":[{"parts":[{"part_index":1,"final":true,"body":"sensitive response"}]}]}),
    );
    assert!(fx
        .run_standalone(SESSION_A, "private work", true, false)
        .0
        .is_ok());
    let mut other = fx.standalone_engine();
    other.transport.isolated_profile = Some(fx.root.path().join("separate"));
    fs::create_dir_all(other.transport.isolated_profile.as_ref().unwrap()).unwrap();
    for command in ["dots recover", "dots continue"] {
        let (r, p, sent) = fx.run_engine_with(
            &other,
            SESSION_A,
            text_prompt(command),
            true,
            false,
            &AtomicBool::new(false),
        );
        assert!(!sent);
        assert!(p.iter().all(|v| !v.body.contains("sensitive response")));
        if command == "dots recover" {
            assert!(
                r.is_ok() && p.len() == 1 && p[0].body.contains("no recoverable request"),
                "{r:?}"
            );
        } else {
            assert!(r.is_err())
        }
    }
    assert_eq!(fx.captured_prompts().len(), 1);
    let (r, p, sent) = fx.run_standalone(SESSION_A, "dots recover", true, false);
    assert!(r.is_ok() && !sent && p[0].body.contains("sensitive response"));
}

#[test]
fn tc_cont_11_new_turn_retires_old_pause_from_readback_selection() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    pause(&fx);
    fx.set_plan(
        json!({"turns":[{"parts":[{"part_index":1,"final":true,"body":"new confirmed result"}]}]}),
    );
    let (r, _, sent) = fx.run_standalone(SESSION_A, "new turn", true, false);
    assert!(r.is_ok() && sent);
    assert!(!fx.standalone_engine().unresolved_delivery(SESSION_A));
    let (r, p, sent) = fx.run_standalone(SESSION_A, "dots recover", true, false);
    assert!(r.is_ok() && !sent && p.len() == 1 && p[0].body.contains("new confirmed result"));
    assert_eq!(fx.captured_prompts().len(), 1);
}

#[test]
fn tc_cont_07_auto_continuation_shares_the_original_deadline() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[
        ("DOTS_ACP_TURN_TIMEOUT_S", Some("30")),
        ("DOTS_ACP_IDLE_TIMEOUT_S", Some("5")),
        ("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS", Some("2")),
    ]);
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({"turns":[
        {"parts":[{"part_index":1,"final":false,"body":"durable"}],"post_status":"idle","hold_s":9},
        {"mode":"transcript_readback","last_more":true},
        {"parts":[],"post_status":"working","hold_s":43}
    ]}));
    let start = Instant::now();
    let (r, p, sent) = fx.run_standalone(SESSION_A, "large task", true, false);
    let elapsed = start.elapsed();
    assert!(sent && r.is_err() && p.len() == 1, "{r:?}");
    assert_eq!(fx.captured_prompts().len(), 2);
    assert!(
        elapsed >= Duration::from_secs(29) && elapsed < Duration::from_secs(35),
        "{elapsed:?}"
    );
    assert!(fx.standalone_engine().unresolved_delivery(SESSION_A));
}

#[test]
fn tc_inp_03_ack_rejects_foreign_session_head_or_tail() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some("1024"))]);
    for (key, value) in [
        ("ack_session", SESSION_B),
        ("ack_head", "Rbbbbbbbb"),
        ("ack_tail", "ENDcccccc"),
    ] {
        let fx = MultiSessionFixture::new();
        fx.set_plan(json!({"turns":[{"auto_chunk_ack":true,(key):value,"final_parts":[{"part_index":1,"final":true,"body":"wrongly accepted"}]}]}));
        let (r, p, sent) = fx.run_standalone(SESSION_A, &"u".repeat(2400), true, false);
        assert!(r.is_err() && sent && p.is_empty());
        assert_eq!(fx.captured_prompts().len(), 1);
        assert_eq!(
            fx.open_journal_ro()
                .query_row(
                    "SELECT count(*) FROM input_chunks WHERE state='acked'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
    }
}

#[test]
fn tc_inp_07_rejects_replaced_staged_image_before_enter() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({"turns":[{"expect_images":1,"replace_staged":true,"parts":[{"part_index":1,"final":true,"body":"incorrect"}]}]}));
    let prompt = Prompt {
        text: "read image".into(),
        images: vec![Image {
            mime: "image/png".into(),
            bytes: MIN_PNG.to_vec(),
        }],
    };
    let (r, p, sent) = fx.run_engine_with(
        &fx.standalone_engine(),
        SESSION_A,
        prompt,
        true,
        false,
        &AtomicBool::new(false),
    );
    assert!(!sent && p.is_empty() && r.unwrap_err().to_lowercase().contains("attachment"));
    assert!(fx.captured_prompts().is_empty());
    assert_eq!(fx.store.state.read_active(), None);
}

#[test]
fn tc_inp_04_restore_image_and_next_chunk_in_a_fresh_process() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some("1024"))]);
    let text = "x".repeat(2600);
    if let Some(path) = std::env::var_os("DOTS_TEST_STAGING_DIR") {
        let path = PathBuf::from(path);
        let cli = path.join("scripted-dot-cli");
        assert_eq!(fs::read_to_string(&cli).unwrap(), SCRIPTED_PTY);
        let state = State::open(path.join("private")).unwrap();
        let engine = NativeEngine {
            store: Store {
                provider: receipt::DEFAULT_PROVIDER.into(),
                state: state.clone(),
                database: path.join("t3.sqlite"),
            },
            transport: NativeTransport {
                cli,
                state,
                isolated_profile: None,
            },
            auth: None,
            t3_compat: false,
        };
        let sent = AtomicBool::new(false);
        let r = engine.execute(
            Execution {
                session: SESSION_A,
                cwd: &path,
                prompt: Prompt {
                    text,
                    images: vec![Image {
                        mime: "image/png".into(),
                        bytes: MIN_PNG.to_vec(),
                    }],
                },
                logical: true,
                suggest: false,
                cancel: &AtomicBool::new(false),
                dispatch: &sent,
            },
            &mut |_| panic!("exposed ACK"),
        );
        assert!(r.is_err() && sent.load(Ordering::Acquire));
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({"turns":[{"auto_chunk_ack":true,"disconnect_on_chunk_index":2}]}));
    let result = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", thread::current().name().unwrap(), "--nocapture"])
        .env("DOTS_TEST_STAGING_DIR", fx.root.path())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let before = fx.captured_prompts();
    assert_eq!(before.len(), 2);
    assert!(before.iter().all(|v| v["images"] == json!([])));
    let second = &before[1];
    let group = second["chunk"]["group"].as_str().unwrap();
    fx.set_plan(json!({"turns":[{"mode":"transcript_readback","rows":[second["head"],format!("DOTS-SESSION {SESSION_A}"),"DOTS-PART 1 FINAL",format!("DOTS-ACK {group} 2/3"),second["tail"]]},
        {"expect_images":1,"parts":[{"part_index":1,"final":true,"body":"all together"}]}]}));
    let (r, p, sent) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(r.is_ok() && sent && p.len() == 1, "{r:?}");
    let after = fx.captured_prompts();
    assert_eq!(after.len(), 1);
    assert_eq!(
        after[0]["chunk"],
        json!({"group":group,"index":3,"total":3})
    );
    use sha2::{Digest, Sha256};
    assert_eq!(
        after[0]["image_digests"],
        json!([format!("{:x}", Sha256::digest(MIN_PNG))])
    );
    assert_eq!(
        before
            .iter()
            .chain(&after)
            .map(|v| v["body_packet"].as_str().unwrap())
            .collect::<String>(),
        text
    );
    assert_eq!(
        fx.open_journal_ro()
            .query_row("SELECT COUNT(*) FROM input_groups", [], |r| r
                .get::<_, usize>(0))
            .unwrap(),
        0
    );
}

#[test]
fn tc_inp_04_finishing_input_does_not_enable_auto_continue() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[
        ("DOTS_ACP_IDLE_TIMEOUT_S", Some("5")),
        ("DOTS_ACP_INPUT_CHUNK_CHARS", Some("1024")),
    ]);
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({"turns":[{"auto_chunk_ack":true,"disconnect_on_chunk_index":1}]}));
    let (r, _, sent) = fx.run_standalone(SESSION_A, &"x".repeat(1600), true, false);
    assert!(r.is_err() && sent);
    let first = fx.captured_prompts().remove(0);
    let group = first["chunk"]["group"].as_str().unwrap();
    fx.set_plan(json!({"turns":[{"mode":"transcript_readback","rows":[first["head"],format!("DOTS-SESSION {SESSION_A}"),"DOTS-PART 1 FINAL",format!("DOTS-ACK {group} 1/2"),first["tail"]]},
        {"parts":[{"part_index":1,"final":false,"body":"paused answer"}],"post_status":"idle","hold_s":9},
        {"mode":"transcript_readback","last_more":true},
        {"parts":[{"part_index":2,"final":true,"body":"must require explicit consent"}]}
    ]}));
    let (r, p, sent) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(r.is_err() && sent && p.len() == 1, "{r:?}");
    assert_eq!(p[0].body, "paused answer");
    assert_eq!(fx.captured_prompts().len(), 1);
    assert_eq!(
        fs::read_to_string(fx.root.path().join("attempt_counter.txt")).unwrap(),
        "2"
    );
    let (r, p, sent) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(r.is_ok() && sent && p.len() == 1, "{r:?}");
    assert_eq!(p[0].index, Some(2));
    assert_eq!(fx.captured_prompts().len(), 2);
}

#[test]
fn tc_inp_04_corrupt_staging_proof_cannot_advance() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some("1024"))]);
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({"turns":[{"auto_chunk_ack":true,"disconnect_on_chunk_index":2}]}));
    let (r, _, sent) = fx.run_standalone(SESSION_A, &"w".repeat(2500), true, false);
    assert!(r.is_err() && sent);
    let db = Connection::open(fx.store.state.journal()).unwrap();
    db.execute_batch("CREATE TEMP TABLE prior AS SELECT * FROM input_groups; CREATE TEMP TABLE prior_chunks AS SELECT * FROM input_chunks;").unwrap();
    for sql in [
        "UPDATE input_groups SET body='altered'",
        "UPDATE input_groups SET images=x'01'",
        "UPDATE input_groups SET chunk_limit=2048",
        "UPDATE input_chunks SET sha256='damaged' WHERE chunk_index=3",
        "UPDATE input_chunks SET state='acked' WHERE chunk_index=3",
        "UPDATE input_chunks SET state='pending' WHERE chunk_index=2",
        "DELETE FROM input_chunks WHERE chunk_index=3",
        "UPDATE input_chunks SET session_id='other'",
        "INSERT INTO input_chunks SELECT group_id,session_id,node_id,4,total_chunks,sha256,state,updated FROM input_chunks WHERE chunk_index=3",
    ]{
        db.execute(sql,[]).unwrap();
        let (r,p,sent)=fx.run_standalone(SESSION_A,"dots continue",true,false);
        assert!(r.is_err() && !sent && p.is_empty(),"{sql}: {r:?}");
        assert_eq!(fx.captured_prompts().len(),2);
        db.execute_batch("DELETE FROM input_groups; INSERT INTO input_groups SELECT * FROM prior; DELETE FROM input_chunks; INSERT INTO input_chunks SELECT * FROM prior_chunks;").unwrap();
    }
}

#[test]
fn tc_cont_07_repeated_tail_remains_rejected_on_history_readback() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    let text = "repeat this exactly once - a long boundary of text";
    fx.set_plan(json!({"turns":[
        {"parts":[{"part_index":1,"final":false,"body":text}],"disconnect_after_ms":250},
        {"mode":"transcript_readback","last_more":true},
        {"mode":"transcript_readback","last_more":true},
        {"parts":[{"part_index":2,"final":false,"body":text}]},
        {"mode":"transcript_readback","last_more":true}
    ]}));
    let (r, p, _) = fx.run_standalone(SESSION_A, "first", true, false);
    assert!(r.is_err() && p.len() == 1);
    for _ in 0..2 {
        let (r, p, _) = fx.run_standalone(SESSION_A, "dots continue", true, false);
        assert!(r.unwrap_err().contains("Repeated reply ending"));
        assert!(p.is_empty());
        assert_eq!(
            fx.open_journal_ro()
                .query_row("SELECT count(*) FROM reply_parts", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
    assert_eq!(fx.captured_prompts().len(), 2);
}

#[test]
fn tc_cont_03_reset_numbering_visible_at_the_next_submit() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    pause(&fx);
    fx.set_plan(json!({"turns":[
        {"mode":"transcript_readback","last_more":true},
        {"parts":[{"part_index":1,"final":false,"body":"middle"}],"disconnect_after_ms":250},
        {"mode":"transcript_readback","last_more":true},
        {"mode":"transcript_readback","last_more":true},
        {"previous_visible":true,"parts":[{"part_index":1,"final":true,"body":"ending"}]}
    ]}));
    let (r, p, sent) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(r.is_err() && sent && p.len() == 1, "{r:?}");
    assert_eq!(p[0].index, Some(2));
    let (r, p, sent) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(r.is_ok() && sent && p.len() == 1, "{r:?}");
    assert_eq!(p[0].index, Some(3));
    let seen = fx.captured_prompts();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1]["resume_part"], 3);
}

#[test]
fn tc_node_06_late_older_final_never_overwrites_newer_head() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({"turns":[
        {"disconnect_immediately":true},{"mode":"transcript_readback","rows":[]},
        {"parts":[{"part_index":1,"final":true,"body":"newer"}]},
        {"parts":[{"part_index":1,"final":true,"body":"third"}]}
    ]}));
    let (r, p, sent) = fx.run_standalone(SESSION_A, "earlier", true, false);
    assert!(r.is_err() && p.is_empty() && sent);
    let query = fx
        .store
        .claim_standalone(SESSION_A, &text_prompt("dots recover"), true)
        .unwrap();
    let (old, _) = receipt::recover(&query, false).unwrap().unwrap();
    assert!(fx.run_standalone(SESSION_A, "next", true, false).0.is_ok());
    assert!(receipt::record_batch(
        &old,
        &[Part {
            index: Some(1),
            final_part: true,
            body: "late older answer".into()
        }]
    )
    .unwrap());
    assert!(fx
        .run_standalone(SESSION_A, "follow up", true, false)
        .0
        .is_ok());
    let sent = fx.captured_prompts();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[2]["parent"], sent[1]["reply_node"]);
    assert_ne!(sent[2]["parent"], sent[0]["reply_node"]);
}

#[test]
fn tc_inp_04_t3_resume_rechecks_original_owner_before_readback() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some("1024"))]);
    let fx = MultiSessionFixture::new();
    let text = "a".repeat(1600);
    let run = |s: &str| {
        fx.run_engine_with(
            &fx.t3_engine(),
            SESSION_A,
            text_prompt(s),
            true,
            false,
            &AtomicBool::new(false),
        )
    };
    fx.add_t3_message("thread-a", "run-a", "initial", &text, "user");
    fx.set_plan(json!({"turns":[{"auto_chunk_ack":true,"disconnect_on_chunk_index":1}]}));
    let (r, _, sent) = run(&text);
    assert!(r.is_err() && sent, "{r:?}");
    let first = fx.captured_prompts().remove(0);
    let group = first["chunk"]["group"].as_str().unwrap();
    fx.add_t3_message("thread-a", "run-a", "resume", "dots continue", "user");
    let db = Connection::open(&fx.store.database).unwrap();
    let change = |value: &str| {
        assert_eq!(db.execute(
        "UPDATE orchestration_v2_projection_messages SET payload_json=json_set(payload_json,'$.text',?) WHERE message_id='initial'",[value]).unwrap(),1)
    };
    change("changed");
    let (r, p, sent) = run("dots continue");
    assert!(r.is_err() && p.is_empty() && !sent, "{r:?}");
    assert_eq!(fx.captured_prompts().len(), 1);
    change(&text);
    fx.set_plan(json!({"turns":[{"mode":"transcript_readback","rows":[first["head"],format!("DOTS-SESSION {SESSION_A}"),"DOTS-PART 1 FINAL",format!("DOTS-ACK {group} 1/2"),first["tail"]]},
        {"parts":[{"part_index":1,"final":true,"body":"restored"}]}]}));
    let (r, p, sent) = run("dots continue");
    assert!(r.is_ok() && sent, "{r:?}");
    assert_eq!(p[0].body, "restored");
    let later = fx.captured_prompts();
    assert_eq!(later.len(), 1);
    assert_eq!(later[0]["chunk"]["group"], group);
    assert_eq!(later[0]["chunk"]["index"], 2);
    assert_eq!(later[0]["node"], first["node"]);
    assert_eq!(later[0]["body_packet"], &text[1024..]);
    let (r, p, sent) = run("dots continue");
    assert!(r.is_err() && p.is_empty() && !sent);
    assert_eq!(fx.captured_prompts().len(), 1);
}

#[test]
fn tc_cont_08_readback_cannot_replace_a_published_prefix() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    pause(&fx);
    let first = fx.captured_prompts().remove(0);
    fx.set_plan(json!({"turns":[{"mode":"transcript_readback","rows":[first["head"],format!("DOTS-SESSION {SESSION_A}"),"DOTS-PART 1 MORE","forged prefix",first["tail"]]}]}));
    for _ in 0..2 {
        let (r, p, sent) = fx.run_standalone(SESSION_A, "dots continue", true, false);
        assert!(r.is_err() && p.is_empty() && !sent, "{r:?}");
    }
    assert!(fx.captured_prompts().is_empty());
    let db = fx.open_journal_ro();
    let snapshot: (String, usize, usize) = db
        .query_row(
            "SELECT status,last_part,total_bytes FROM reply_checkpoints WHERE session_id=?",
            [SESSION_A],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(snapshot, ("conflict".to_owned(), 1, 6));
    assert_eq!(
        db.query_row("SELECT body FROM reply_parts", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "prefix"
    );
}

#[test]
fn tc_cont_07_raise_byte_limit_recovers_exact_suffix_without_resubmission() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    let mut suffix = wrapped_payload('b', 64_000);
    suffix.truncate(63_993);
    assert_eq!("prefix\n\n".len() + suffix.len(), 64_001);
    {
        let _env = EnvGuard::set(&[("DOTS_ACP_MAX_REPLY_BYTES", Some("64000"))]);
        pause(&fx);
        let first = fx.captured_prompts().remove(0);
        let latest = json!({"mode":"transcript_readback","rows":[first["head"],format!("DOTS-SESSION {SESSION_A}"),"DOTS-PART 2 FINAL",suffix.replace('\n',"\r\n"),first["tail"]]});
        fx.set_plan(json!({"turns":[latest,latest]}));
        let (r, p, sent) = fx.run_standalone(SESSION_A, "dots continue", true, false);
        assert!(r.is_err() && p.is_empty() && !sent, "{r:?}");
        let status: (String, usize, usize) = fx
            .open_journal_ro()
            .query_row(
                "SELECT status,last_part,byte_limit FROM reply_checkpoints WHERE session_id=?",
                [SESSION_A],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(status, ("budget_reached".to_owned(), 1, 64_000));
        let (r, p, sent) = fx.run_standalone(SESSION_A, "dots continue", true, false);
        assert!(r.is_err() && p.is_empty() && !sent);
        assert_eq!(
            fs::read_to_string(fx.root.path().join("attempt_counter.txt")).unwrap(),
            "1"
        );
    }
    let _env = EnvGuard::set(&[("DOTS_ACP_MAX_REPLY_BYTES", Some("64001"))]);
    let (r, p, sent) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(r.is_ok() && !sent, "{r:?}");
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].index, Some(2));
    assert!(p[0].final_part);
    assert_eq!(p[0].body.len(), suffix.len());
    assert!(p[0].body == suffix);
    assert!(fx.captured_prompts().is_empty());
    assert!(!fx.standalone_engine().unresolved_delivery(SESSION_A));
}

#[test]
fn tc_inp_07_t3_reverifies_the_original_image_after_draft() {
    if isolated_case() {
        return;
    }
    for change in [true, false] {
        let fx = MultiSessionFixture::new();
        let text = "before ![photo](t3-context://v1/image/ref1) after";
        fx.add_t3_message("thread-a", "run-a", "img-msg", text, "user");
        let dir = fx.root.path().join("attachments");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("img1.png"), MIN_PNG).unwrap();
        let payload = json!({
            "text":text,"createdBy":"user","creationSource":"mobile",
            "attachments":[{"id":"img1","type":"image","name":"photo.png","mimeType":"image/png","sizeBytes":MIN_PNG.len()}],
            "context":{"version":1,"records":[{"kind":"image","version":1,"contextId":"ref1","attachmentId":"img1","name":"photo.png","mimeType":"image/png","sizeBytes":MIN_PNG.len()}]}
        });
        Connection::open(&fx.store.database).unwrap().execute(
            "UPDATE orchestration_v2_projection_messages SET payload_json=? WHERE message_id='img-msg'",[payload.to_string()]).unwrap();
        fx.set_plan(json!({"turns":[{"expect_images":1,"replace_original":change,"parts":[{"part_index":1,"final":true,"body":"read image"}]}]}));
        let prompt = Prompt {
            text: text.into(),
            images: vec![Image {
                mime: "image/png".into(),
                bytes: MIN_PNG.to_vec(),
            }],
        };
        let (r, p, sent) = fx.run_engine_with(
            &fx.t3_engine(),
            SESSION_A,
            prompt,
            true,
            false,
            &AtomicBool::new(false),
        );
        if change {
            assert!(!sent && p.is_empty(), "{r:?}");
            let err = r.unwrap_err().to_ascii_lowercase();
            assert!(err.contains("attachment"), "{err}");
            assert!(fx.captured_prompts().is_empty());
            assert_eq!(
                fs::metadata(dir.join("img1.png")).unwrap().len() as usize,
                MIN_PNG.len()
            );
            assert_ne!(fs::read(dir.join("img1.png")).unwrap(), MIN_PNG);
        } else {
            assert!(r.is_ok() && sent, "{r:?}");
            assert_eq!(p[0].body, "read image");
            assert_eq!(fx.captured_prompts().len(), 1);
        }
        assert_eq!(fx.store.state.read_active(), None);
    }
}

#[test]
fn tc_inp_04_draft_failure_after_ack_overrides_neither_input_nor_receipt() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some("1024"))]);
    let fx = MultiSessionFixture::new();
    let text = "z".repeat(1600);
    fx.set_plan(
        json!({"turns":[{"auto_chunk_ack":true,"submits":[{},{"drop_before_enter":true}]}]}),
    );
    let (r, p, sent) = fx.run_standalone(SESSION_A, &text, true, false);
    assert!(r.is_err() && p.is_empty() && sent, "{r:?}");
    let submitted = fx.captured_prompts();
    assert_eq!(submitted.len(), 1);
    let original = &submitted[0];
    let db = fx.open_journal_ro();
    assert_eq!(
        db.query_row(
            "SELECT state FROM input_chunks WHERE chunk_index=1",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "acked"
    );
    assert_eq!(
        db.query_row(
            "SELECT state FROM input_chunks WHERE chunk_index=2",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "pending"
    );
    drop(db);
    fx.set_plan(json!({"turns":[{"parts":[{"part_index":1,"final":true,"body":"complete"}]}]}));
    let (r, p, sent) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(r.is_ok() && sent, "{r:?}");
    assert_eq!(p[0].body, "complete");
    let later = fx.captured_prompts();
    assert_eq!(later.len(), 1);
    assert_eq!(later[0]["chunk"]["index"], 2);
    assert_eq!(later[0]["chunk"]["group"], original["chunk"]["group"]);
    assert_eq!(later[0]["body_packet"], &text[1024..]);
}

#[test]
fn tc_cont_08_recover_latches_conflicts_before_another_command() {
    if isolated_case() {
        return;
    }
    for bad_header in [false, true] {
        let fx = MultiSessionFixture::new();
        pause(&fx);
        let first = fx.captured_prompts().remove(0);
        let mut rows = vec![
            first["head"].clone(),
            json!(format!("DOTS-SESSION {SESSION_A}")),
        ];
        if bad_header {
            rows.push(json!("DOTS-PARENT Naaaaaaaa"));
        }
        rows.extend([
            json!("DOTS-PART 1 FINAL"),
            json!("altered"),
            first["tail"].clone(),
        ]);
        fx.set_plan(json!({"turns":[{"mode":"transcript_readback","rows":rows}]}));
        let marker = fx.store.state.read_active();
        let (r, p, sent) = fx.run_standalone(SESSION_A, "dots recover", true, false);
        assert!(r.is_err() && p.is_empty() && !sent, "{r:?}");
        let db = fx.open_journal_ro();
        assert_eq!(
            db.query_row(
                "SELECT status FROM reply_checkpoints WHERE session_id=?",
                [SESSION_A],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "conflict"
        );
        assert_eq!(
            db.query_row("SELECT body FROM reply_parts", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "prefix"
        );
        assert_eq!(fx.store.state.read_active(), marker);
        for cmd in ["dots continue", "dots recover"] {
            let (r, p, sent) = fx.run_standalone(SESSION_A, cmd, true, false);
            assert!(r.is_err() && !sent && p.is_empty(), "{r:?}");
        }
        assert!(fx.captured_prompts().is_empty());
        assert_eq!(
            fs::read_to_string(fx.root.path().join("attempt_counter.txt")).unwrap(),
            "1"
        );
    }
}

#[test]
fn tc_cont_04_stale_readback_cannot_adjust_the_new_attempt_numbering() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    pause(&fx);
    let req = fx
        .store
        .claim_standalone(SESSION_A, &text_prompt("dots recover"), true)
        .unwrap();
    let (old, _) = receipt::recover(&req, false).unwrap().unwrap();
    let first = fx.captured_prompts().remove(0);
    fx.set_plan(json!({"turns":[
        {"mode":"transcript_readback","last_more":true},
        {"disconnect_immediately":true},{"mode":"transcript_readback","rows":[]}
    ]}));
    let (r, p, sent) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(r.is_err() && sent && p.is_empty());
    let latest = fx.captured_prompts().remove(0);
    let current = fx.store.state.read_active();
    assert_ne!(current, old.correlation);
    let offset = || {
        fx.open_journal_ro()
            .query_row(
                "SELECT number_offset FROM native_attempts WHERE head=? AND tail=?",
                params![
                    latest["head"].as_str().unwrap(),
                    latest["tail"].as_str().unwrap()
                ],
                |r| r.get::<_, Option<u16>>(0),
            )
            .unwrap()
    };
    assert_eq!(offset(), None);
    fx.set_plan(json!({"turns":[{"mode":"transcript_readback","rows":[first["head"],format!("DOTS-SESSION {SESSION_A}"),"DOTS-PART 1 FINAL","old",first["tail"]]}]}));
    let result =
        fx.standalone_engine()
            .transport
            .readback(fx.root.path(), &old, &AtomicBool::new(false));
    assert_eq!(
        offset(),
        None,
        "a stale read must leave the latest attempt untouched"
    );
    assert!(result.is_err(), "{result:?}");
    assert_eq!(current, fx.store.state.read_active());
    assert!(!fx.root.path().join("attempt_counter.txt").exists());
    fx.set_plan(json!({"turns":[{"mode":"transcript_readback","rows":[latest["head"],format!("DOTS-SESSION {SESSION_A}"),"DOTS-PART 2 FINAL","latest",latest["tail"]]}]}));
    let (r, p, sent) = fx.run_standalone(SESSION_A, "dots recover", true, false);
    assert!(r.is_ok() && !sent, "{r:?}");
    assert!(p[0].body.ends_with("prefix\n\nlatest"));
    assert_eq!(offset(), Some(0));
    assert!(fx.captured_prompts().is_empty());
}

#[test]
fn tc_inp_02_t3_context_change_during_draft_prevents_enter() {
    if isolated_case() {
        return;
    }
    for limit in ["0", "1024"] {
        let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some(limit))]);
        let fx = MultiSessionFixture::new();
        let text = "current".repeat(170);
        fx.add_t3_message("thread-a", "run-a", "prior", "original context", "user");
        fx.add_t3_message("thread-a", "run-a", "current", &text, "user");
        fx.set_plan(json!({"turns":[{"change_context":true}]}));
        let (r, p, sent) = fx.run_engine_with(
            &fx.t3_engine(),
            SESSION_A,
            text_prompt(&text),
            true,
            false,
            &AtomicBool::new(false),
        );
        assert!(!sent && p.is_empty(), "{r:?}");
        let error = r.unwrap_err().to_lowercase();
        assert!(error.contains("changed"), "{error}");
        let db = Connection::open(&fx.store.database).unwrap();
        assert_eq!(db.query_row("SELECT json_extract(payload_json,'$.text') FROM orchestration_v2_projection_messages WHERE message_id='prior'",[],|r| r.get::<_,String>(0)).unwrap(),"revised context");
        assert!(fx.captured_prompts().is_empty());
        assert_eq!(fx.store.state.read_active(), None);
        let journal = fx.open_journal_ro();
        for table in ["native_attempts", "dispatched", "input_groups"] {
            assert_eq!(
                journal
                    .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                        .get::<_, usize>(0))
                    .unwrap(),
                0
            );
        }
    }
}

#[test]
fn tc_cont_06_t3_revocation_during_resume_draft_preserves_the_original_attempt() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    let run = |s: &str| {
        fx.run_engine_with(
            &fx.t3_engine(),
            SESSION_A,
            text_prompt(s),
            true,
            false,
            &AtomicBool::new(false),
        )
    };
    fx.set_plan(json!({"turns":[
        {"parts":[{"part_index":1,"final":false,"body":"prefix"}],"disconnect_after_ms":260},
        {"mode":"transcript_readback","last_more":true},
        {"mode":"transcript_readback","last_more":true},
        {"revoke_run":true,"parts":[{"part_index":2,"final":true,"body":"must never appear"}]},
        {"mode":"transcript_readback","last_more":true},
        {"parts":[{"part_index":2,"final":true,"body":"suffix"}]}
    ]}));
    fx.add_t3_message("thread-a", "run-a", "prior", "report", "user");
    let (r, p, sent) = run("report");
    assert!(r.is_err() && sent && p.len() == 1);
    let initial = fx.store.state.read_active();
    fx.add_t3_message("thread-a", "run-a", "cmd1", "dots continue", "user");
    let (r, p, sent) = run("dots continue");
    assert!(!sent && p.is_empty(), "{r:?}");
    let err = r.unwrap_err().to_lowercase();
    assert!(err.contains("owner") && err.contains("changed"), "{err}");
    assert_eq!(fx.captured_prompts().len(), 1);
    assert_eq!(fx.store.state.read_active(), initial);
    let db = fx.open_journal_ro();
    assert_eq!(
        db.query_row("SELECT count(*) FROM native_attempts", [], |r| r
            .get::<_, usize>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sent WHERE message_id='cmd1'",
            [],
            |r| r.get::<_, usize>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT continuation_round FROM reply_checkpoints",
            [],
            |r| r.get::<_, usize>(0)
        )
        .unwrap(),
        0
    );
    drop(db);
    fx.add_t3_message("thread-a", "run-a", "cmd2", "dots continue", "user");
    let (r, p, sent) = run("dots continue");
    assert!(r.is_ok() && sent && p.len() == 1, "{r:?}");
    assert_eq!(p[0].body, "suffix");
    let actual = fx.captured_prompts();
    assert_eq!(actual.len(), 2);
    assert_eq!(actual[1]["parent"], actual[0]["reply_node"]);
}

#[test]
fn tc_cont_07_full_budget_does_not_authorize_an_empty_followup() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[("DOTS_ACP_MAX_REPLY_BYTES", Some("64000"))]);
    let fx = MultiSessionFixture::new();
    let mut first = wrapped_payload('x', 64_000);
    first.truncate(63_998);
    fx.set_plan(json!({"turns":[
        {"parts":[{"part_index":1,"final":false,"body":first}],"disconnect_after_ms":350},
        {"mode":"transcript_readback","last_more":true},
        {"mode":"transcript_readback","last_more":true}
    ]}));
    let (r, p, sent) = fx.run_standalone(SESSION_A, "report", true, false);
    assert!(r.is_err() && sent && p.len() == 1, "{r:?}");
    assert_eq!(p[0].body.len(), 63998);
    let (r, p, sent) = fx.run_standalone(SESSION_A, "dots continue", true, false);
    assert!(!sent && p.is_empty());
    assert!(r.unwrap_err().contains("byte limit"));
    assert_eq!(fx.captured_prompts().len(), 1);
    let db = fx.open_journal_ro();
    let cp: (String, usize, usize) = db
        .query_row(
            "SELECT status,byte_limit,total_bytes FROM reply_checkpoints",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(cp, ("budget_reached".into(), 64000, 63998));
}
