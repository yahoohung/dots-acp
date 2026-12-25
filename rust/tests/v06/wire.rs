//! Crash windows between the native journal and ACP history. Faults are
//! injected on disposable SQLite copies, without any native account.
use super::*;

fn v1(fx: &MultiSessionFixture) -> V1Client {
    let mut c = V1Client::start(Arc::new(fx.standalone_engine()), true, false);
    let response = c.call_collect(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
    );
    assert_eq!(response.last().unwrap()["result"]["protocolVersion"], 1);
    c
}
fn create(c: &mut V1Client, fx: &MultiSessionFixture) -> String {
    c.call_collect(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":fx.root.path(),"mcpServers":[]}})).pop().unwrap()["result"]["sessionId"].as_str().unwrap().to_owned()
}
fn prompt1(c: &mut V1Client, sid: &str, id: u8, text: &str) -> Vec<Value> {
    c.call_collect(json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":text}]}}))
}

#[test]
fn direct_work_is_native_only_on_each_turn_and_never_resubmitted_on_load() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({"turns":[
        {"parts":[{"part_index":1,"final":true,"body":"改好"}]},
        {"parts":[{"part_index":1,"final":true,"body":"已核對"}]}
    ]}));
    let mut client = v1(&fx);
    let sid = create(&mut client, &fx);
    let prompts = ["請改 notes.txt\n\n`state = 2`", "核對返上一個改動。"];
    for (i, text) in prompts.iter().enumerate() {
        let reply = prompt1(&mut client, &sid, 3 + i as u8, text);
        assert!(reply.last().unwrap()["result"].is_object(), "{reply:?}");
        assert!(!serde_json::to_string(&reply).unwrap().contains(DIRECT_WORK));
    }
    client.close();
    let mut client = v1(&fx);
    let replay = client.call_collect(json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":sid,"cwd":fx.root.path(),"mcpServers":[]}}));
    assert!(replay.last().unwrap()["result"].is_object());
    assert!(!serde_json::to_string(&replay)
        .unwrap()
        .contains(DIRECT_WORK));
    let original: Vec<_> = replay
        .iter()
        .map(|m| &m["params"]["update"])
        .filter(|u| u["sessionUpdate"] == "user_message_chunk")
        .map(|u| u["content"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(original, prompts);
    let sent = fx.captured_prompts();
    assert_eq!(sent.len(), 2);
    for (item, text) in sent.iter().zip(prompts) {
        let (body, _) = item["full_text"]
            .as_str()
            .unwrap()
            .rsplit_once("\n\n[DOTS reply framing:")
            .unwrap();
        assert_eq!(body, text);
    }
}

fn load(c: &mut V1Client, fx: &MultiSessionFixture, sid: &str) -> Vec<Value> {
    let events=c.call_collect(json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":sid,"cwd":fx.root.path(),"mcpServers":[]}}));
    assert!(events.last().unwrap()["result"].is_object(), "{events:?}");
    events
        .into_iter()
        .map(|v| v["params"]["update"].clone())
        .filter(|v| v["sessionUpdate"] == "agent_message_chunk")
        .collect()
}
fn v2_client(fx: &MultiSessionFixture) -> V2Client {
    V2Client::start(
        Arc::new(fx.standalone_engine()),
        fx.store.state.clone(),
        false,
    )
}
fn resume(fx: &MultiSessionFixture, sid: &str) -> (V2Client, Vec<Value>) {
    let mut c = v2_client(fx);
    c.init();
    c.send(json!({"jsonrpc":"2.0","id":2,"method":"session/resume","params":{"sessionId":sid,"cwd":fx.root.path(),"replayFrom":{"type":"start"}}}));
    let mut replies = Vec::new();
    loop {
        let m = c.recv();
        if m["id"] == 2 {
            assert!(m["result"].is_object(), "{m}");
            break;
        }
        let update = &m["params"]["update"];
        if update["sessionUpdate"] == "agent_message" {
            replies.push(update.clone())
        }
    }
    (c, replies)
}
fn prompt2(c: &mut V2Client, sid: &str, id: u8, text: &str, success: bool) -> Vec<Value> {
    c.send(json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{"sessionId":sid,"idempotencyKey":format!("test-key-{id}"),"prompt":[{"type":"text","text":text}]}}));
    let ack = c.recv();
    assert!(ack["result"]["messageId"].is_string(), "{ack}");
    let mut events = Vec::new();
    loop {
        let m = c.recv();
        let u = &m["params"]["update"];
        if u["state"] == "idle" {
            assert_eq!(u["stopReason"] == "end_turn", success, "{m}");
            break;
        }
        if u["sessionUpdate"] == "agent_message" {
            events.push(u.clone())
        }
    }
    events
}

#[test]
fn tc_node_10_v1_replay_repairs_a_committed_reply_after_event_failure() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(
        json!({"turns":[{"parts":[{"part_index":1,"final":true,"body":"durable answer"}]},
    {"parts":[{"part_index":1,"final":true,"body":"second answer"}]}]}),
    );
    let mut c = v1(&fx);
    let sid = create(&mut c, &fx);
    let db = Connection::open(fx.standalone_engine().history_path().unwrap()).unwrap();
    db.execute_batch("CREATE TRIGGER fail_history BEFORE INSERT ON events WHEN json_extract(NEW.payload,'$.sessionUpdate')='agent_message_chunk' BEGIN SELECT RAISE(ABORT,'test history failure'); END;").unwrap();
    let r = prompt1(&mut c, &sid, 3, "first");
    assert!(r.last().unwrap()["error"].is_object(), "{r:?}");
    c.close();
    db.execute_batch("DROP TRIGGER fail_history").unwrap();
    let first = fx.captured_prompts()[0]["reply_node"].clone();
    for i in 0..2 {
        let mut c = v1(&fx);
        let replies = load(&mut c, &fx, &sid);
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["content"]["text"], "durable answer");
        assert_eq!(replies[0]["_meta"]["dotsCli"]["nodeId"], first);
        if i == 1 {
            assert!(prompt1(&mut c, &sid, 4, "follow up").last().unwrap()["result"].is_object());
        }
        c.close();
    }
    let sent = fx.captured_prompts();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1]["parent"], first);
}

#[test]
fn tc_node_10_v2_replay_repairs_a_committed_reply_after_event_failure() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({"turns":[{"parts":[{"part_index":1,"final":false,"body":"first part"},{"part_index":2,"final":true,"body":"last part"}]},
        {"parts":[{"part_index":1,"final":true,"body":"next"}]}]}));
    let mut c = v2_client(&fx);
    let sid = c.init_and_new_session(fx.root.path(), json!([]));
    let db = Connection::open(fx.store.state.root.join("acp-v2-history.sqlite")).unwrap();
    db.execute_batch("CREATE TRIGGER fail_history BEFORE UPDATE ON messages WHEN NEW.role='agent' AND NEW.delivery='finished' BEGIN SELECT RAISE(ABORT,'test history failure'); END;").unwrap();
    let before = prompt2(&mut c, &sid, 3, "first", false);
    assert_eq!(before.len(), 1);
    c.close();
    db.execute_batch("DROP TRIGGER fail_history").unwrap();
    let first = fx.captured_prompts()[0]["reply_node"].clone();
    for i in 0..2 {
        let (mut c, events) = resume(&fx, &sid);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["messageId"], before[0]["messageId"]);
        assert_eq!(events[0]["content"][0]["text"], "first part\n\nlast part");
        assert_eq!(
            events[0]["_meta"]["io.github.yahoohung/dotsCli"]["nodeId"],
            first
        );
        if i == 1 {
            assert_eq!(prompt2(&mut c, &sid, 4, "next", true).len(), 1)
        }
        c.close()
    }
    let sent = fx.captured_prompts();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1]["parent"], first);
}

#[test]
fn tc_cont_06_v2_pause_resume_keeps_one_message_and_parent() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({"turns":[
        {"parts":[{"part_index":1,"final":false,"body":"prefix"}],"disconnect_after_ms":260},
        {"mode":"transcript_readback","last_more":true},
        {"mode":"transcript_readback","last_more":true},
        {"parts":[{"part_index":2,"final":true,"body":"suffix"}]},
        {"parts":[{"part_index":1,"final":true,"body":"followup"}]}
    ]}));
    let mut c = v2_client(&fx);
    let sid = c.init_and_new_session(fx.root.path(), json!([]));
    let first = prompt2(&mut c, &sid, 3, "first", false);
    assert_eq!(first.len(), 1);
    c.close();
    let (mut c, events) = resume(&fx, &sid);
    assert_eq!(events, first);
    let updated = prompt2(&mut c, &sid, 4, "dots continue", true);
    assert_eq!(updated.len(), 1);
    assert!(first[0]["messageId"].is_string());
    assert!(first[0]["_meta"].get("dotsCli").is_none());
    assert!(first[0]["_meta"]["io.github.yahoohung/dotsCli"]["nodeId"].is_string());
    assert_eq!(first[0]["messageId"], updated[0]["messageId"]);
    assert_eq!(first[0]["_meta"], updated[0]["_meta"]);
    assert_eq!(updated[0]["content"][0]["text"], "prefix\n\nsuffix");
    c.close();
    let (mut c, events) = resume(&fx, &sid);
    assert_eq!(events, updated);
    assert_eq!(
        V2History::open(&fx.store.state)
            .unwrap()
            .resume(&sid, false)
            .unwrap()
            .0,
        ResumeState::Idle
    );
    assert_eq!(prompt2(&mut c, &sid, 5, "third", true).len(), 1);
    c.close();
    let sent = fx.captured_prompts();
    assert_eq!(sent.len(), 3);
    for next in &sent[1..] {
        assert_eq!(next["parent"], sent[0]["reply_node"])
    }
    assert_eq!(sent[1]["reply_node"], sent[0]["reply_node"]);
}

#[test]
fn tc_cont_06_v1_pause_resume_replay_keeps_both_parts_once() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({"turns":[
        {"parts":[{"part_index":1,"final":false,"body":"prefix"}],"disconnect_after_ms":260},
        {"mode":"transcript_readback","last_more":true},
        {"mode":"transcript_readback","last_more":true},
        {"parts":[{"part_index":2,"final":true,"body":"suffix"}]},
        {"parts":[{"part_index":1,"final":true,"body":"followup"}]}
    ]}));
    let mut c = v1(&fx);
    let sid = create(&mut c, &fx);
    let r = prompt1(&mut c, &sid, 3, "first");
    assert!(r.last().unwrap()["error"].is_object());
    c.close();
    let mut c = v1(&fx);
    assert_eq!(load(&mut c, &fx, &sid).len(), 1);
    let r = prompt1(&mut c, &sid, 4, "dots continue");
    assert!(r.last().unwrap()["result"].is_object(), "{r:?}");
    let suffix = &r[0]["params"]["update"];
    assert_eq!(suffix["content"]["text"], "\n\nsuffix");
    c.close();
    let mut c = v1(&fx);
    let events = load(&mut c, &fx, &sid);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["content"]["text"], "prefix");
    assert_eq!(&events[1], suffix);
    assert_eq!(events[1]["content"]["text"], "\n\nsuffix");
    assert_eq!(events[0]["_meta"], events[1]["_meta"]);
    let third = prompt1(&mut c, &sid, 5, "third");
    assert!(third.last().unwrap()["result"].is_object());
    assert_eq!(third[0]["params"]["update"]["content"]["text"], "followup");
    c.close();
    let sent = fx.captured_prompts();
    assert_eq!(sent.len(), 3);
    for next in &sent[1..] {
        assert_eq!(next["parent"], sent[0]["reply_node"])
    }
    assert_eq!(sent[1]["reply_node"], sent[0]["reply_node"]);
}

#[test]
fn tc_cont_06_v1_recover_then_resume_preserves_exact_paragraphs() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({"turns":[
        {"parts":[{"part_index":1,"final":false,"body":"36 | 第一段"}],"disconnect_after_ms":260},
        {"mode":"transcript_readback","last_more":true},
        {"mode":"transcript_readback","last_more":true},
        {"mode":"transcript_readback","last_more":true},
        {"parts":[{"part_index":1,"final":false,"body":"37 | 第二段"},
                  {"part_index":2,"final":true,"body":"38 | 尾段"}]}
    ]}));
    let mut c = v1(&fx);
    let sid = create(&mut c, &fx);
    let start = prompt1(&mut c, &sid, 3, "rows");
    assert!(start.last().unwrap()["error"].is_object());
    let prefix = &start[0]["params"]["update"];
    assert_eq!(prefix["content"]["text"], "36 | 第一段");
    c.close();
    let mut c = v1(&fx);
    assert_eq!(load(&mut c, &fx, &sid), std::slice::from_ref(prefix));
    let read = prompt1(&mut c, &sid, 4, "dots recover");
    assert!(read.last().unwrap()["result"].is_object(), "{read:?}");
    assert_eq!(fx.captured_prompts().len(), 1);
    c.close();
    let mut c = v1(&fx);
    assert_eq!(load(&mut c, &fx, &sid).len(), 2);
    let resumed = prompt1(&mut c, &sid, 5, "dots continue");
    assert!(resumed.last().unwrap()["result"].is_object(), "{resumed:?}");
    let chunks = [
        prefix,
        &resumed[0]["params"]["update"],
        &resumed[1]["params"]["update"],
    ];
    let joined: String = chunks
        .iter()
        .map(|u| u["content"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(joined, "36 | 第一段\n\n37 | 第二段\n\n38 | 尾段");
    let full = prompt1(&mut c, &sid, 6, "dots recover");
    assert!(full[0]["params"]["update"]["content"]["text"]
        .as_str()
        .unwrap()
        .ends_with(&joined));
    c.close();
    let mut c = v1(&fx);
    let events = load(&mut c, &fx, &sid);
    let replay: Vec<_> = events
        .iter()
        .filter(|u| u["_meta"] == prefix["_meta"])
        .collect();
    assert_eq!(replay, chunks);
    assert_eq!(fx.captured_prompts().len(), 2);
    c.close();
}

#[test]
fn tc_cont_06_t3_v1_replays_old_continuation_without_rewriting_history() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    let connect = || {
        let mut c = V1Client::start(Arc::new(fx.t3_engine()), true, true);
        let init = c.call_collect(json!({"jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":1,"clientInfo":{"name":"t3-code"}}}));
        assert_eq!(init.last().unwrap()["result"]["protocolVersion"], 1);
        c
    };
    interrupt_after_first(&fx);
    fx.add_t3_message("thread-a", "run-a", "first", "report", "user");
    let mut c = connect();
    assert!(load(&mut c, &fx, SESSION_A).is_empty());
    let first = prompt1(&mut c, SESSION_A, 3, "report");
    assert_eq!(first[0]["params"]["update"]["content"]["text"], "prefix");
    assert!(first.last().unwrap()["error"].is_object());
    c.close();
    let original = late_suffix(&fx, SESSION_A);
    let runs = Connection::open(&fx.store.database).unwrap();
    runs.execute(
        "UPDATE orchestration_v2_projection_runs SET status='completed' WHERE run_id='run-a'",
        [],
    )
    .unwrap();
    runs.execute("INSERT INTO orchestration_v2_projection_runs VALUES('pt-a',?,'thread-a','next','running',?)",
        params![receipt::DEFAULT_PROVIDER, json!({"userMessageId":"resume"}).to_string()]).unwrap();
    fx.add_t3_message("thread-a", "next", "resume", "dots continue", "user");
    let mut c = connect();
    assert_eq!(load(&mut c, &fx, SESSION_A).len(), 1);
    let late = prompt1(&mut c, SESSION_A, 4, "dots continue");
    assert!(late.last().unwrap()["result"].is_object(), "{late:?}");
    assert_eq!(
        late[0]["params"]["update"]["_meta"]["dotsCli"]["nodeId"],
        original
    );
    assert!(fx.captured_prompts().is_empty());
    c.close();

    // Simulate the rc.1 event in this disposable database only. Its bytes
    // must stay intact when a newer reader presents the missing separator.
    let db = Connection::open(fx.t3_engine().history_path().unwrap()).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE events SET payload=json_set(payload,'$.content.text','suffix')
        WHERE session=? AND seq=(SELECT MAX(seq) FROM events WHERE session=?)",
            [SESSION_A, SESSION_A]
        )
        .unwrap(),
        1
    );
    for _ in 0..2 {
        let mut c = connect();
        let replay = load(&mut c, &fx, SESSION_A);
        assert_eq!(replay.len(), 2);
        assert_eq!(replay[0]["content"]["text"], "prefix");
        assert_eq!(replay[1]["content"]["text"], "\n\nsuffix");
        assert_eq!(replay[1], late[0]["params"]["update"]);
        c.close();
    }
    let raw: String = db
        .query_row(
            "SELECT json_extract(payload,'$.content.text') FROM events
        WHERE session=? ORDER BY seq DESC LIMIT 1",
            [SESSION_A],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(raw, "suffix");
    assert!(fx.captured_prompts().is_empty());
}

#[test]
fn tc_inp_04_v1_resumed_input_starts_without_reply_separator() {
    if isolated_case() {
        return;
    }
    let _env = EnvGuard::set(&[("DOTS_ACP_INPUT_CHUNK_CHARS", Some("1024"))]);
    let fx = MultiSessionFixture::new();
    fx.set_plan(json!({"turns":[{"auto_chunk_ack":true,"disconnect_on_chunk_index":1}]}));
    let mut c = v1(&fx);
    let sid = create(&mut c, &fx);
    let start = prompt1(&mut c, &sid, 3, &"x".repeat(1600));
    assert!(start.last().unwrap()["error"].is_object());
    let first = fx.captured_prompts().remove(0);
    let group = first["chunk"]["group"].as_str().unwrap();
    fx.set_plan(json!({"turns":[
        {"mode":"transcript_readback","rows":[first["head"],format!("DOTS-SESSION {sid}"),
          "DOTS-PART 1 FINAL",format!("DOTS-ACK {group} 1/2"),first["tail"]]},
        {"parts":[{"part_index":1,"final":true,"body":"first answer"}]}
    ]}));
    let resumed = prompt1(&mut c, &sid, 4, "dots continue");
    assert!(resumed.last().unwrap()["result"].is_object(), "{resumed:?}");
    assert_eq!(
        resumed[0]["params"]["update"]["content"]["text"],
        "first answer"
    );
    c.close();
    let mut c = v1(&fx);
    assert_eq!(
        load(&mut c, &fx, &sid),
        [resumed[0]["params"]["update"].clone()]
    );
    c.close();
}

#[test]
fn tc_sec_01_wire_error_hides_request_anchor_image_and_paths() {
    if isolated_case() {
        return;
    }
    use base64::Engine;
    let fx = MultiSessionFixture::new();
    let secret = "only the owner can read this synthetic text";
    let anchor = "private marker - do not copy to error or metadata";
    let data = base64::engine::general_purpose::STANDARD.encode(MIN_PNG);
    fx.set_plan(json!({"turns":[{"expect_images":1,"parts":[
        {"part_index":1,"final":false,"body":anchor,"delay_ms":50},
        {"part_index":1,"final":false,"body":"conflicting data","delay_ms":450}]}]}));
    let mut c = v1(&fx);
    let sid = create(&mut c, &fx);
    let events=c.call_collect(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":secret},{"type":"image","mimeType":"image/png","data":data}]}}));
    let err = events.last().unwrap()["error"].clone();
    assert!(
        err["message"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("conflict"),
        "{err}"
    );
    assert!(events
        .iter()
        .any(|m| m["params"]["update"]["content"]["text"] == anchor));
    let diagnostics = std::iter::once(err.to_string())
        .chain(
            events
                .iter()
                .map(|m| m["params"]["update"]["_meta"].to_string()),
        )
        .collect::<String>();
    for private in [secret, anchor, &data, fx.root.path().to_str().unwrap()] {
        assert!(!diagnostics.contains(private));
    }
    c.close();
    assert_eq!(fx.captured_prompts().len(), 1);
}

fn interrupt_after_first(fx: &MultiSessionFixture) {
    fx.set_plan(json!({"turns":[
        {"parts":[{"part_index":1,"final":false,"body":"prefix"}],"disconnect_after_ms":260},
        {"mode":"transcript_readback","last_more":true}
    ]}));
}

fn late_suffix(fx: &MultiSessionFixture, sid: &str) -> Value {
    let prior = fx.captured_prompts().remove(0);
    assert!(prior["reply_node"].is_string());
    fx.set_plan(json!({"turns":[
        {"mode":"transcript_readback","rows":[prior["head"],format!("DOTS-SESSION {sid}"),
         "DOTS-PART 2 FINAL","suffix",prior["tail"]]},
        {"parts":[{"part_index":1,"final":true,"body":"followup"}]}
    ]}));
    prior["reply_node"].clone()
}

#[test]
fn tc_cont_10_v1_recover_then_followup_keeps_original_head() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    interrupt_after_first(&fx);
    let mut c = v1(&fx);
    let sid = create(&mut c, &fx);
    let first = prompt1(&mut c, &sid, 3, "report");
    assert!(first.last().unwrap()["error"].is_object());
    let original = late_suffix(&fx, &sid);
    let recovery = prompt1(&mut c, &sid, 4, "dots recover");
    assert!(
        recovery.last().unwrap()["result"].is_object(),
        "{recovery:?}"
    );
    assert!(
        recovery
            .iter()
            .any(|m| m["params"]["update"]["content"]["text"]
                .as_str()
                .is_some_and(|s| s.ends_with("prefix\n\nsuffix"))),
        "{recovery:?}"
    );
    assert!(fx.captured_prompts().is_empty());
    assert!(prompt1(&mut c, &sid, 5, "next").last().unwrap()["result"].is_object());
    c.close();
    let sent = fx.captured_prompts();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["parent"], original);
    let mut c = v1(&fx);
    let events = load(&mut c, &fx, &sid);
    let text = events
        .iter()
        .filter(|e| e["_meta"]["dotsCli"]["nodeId"] == original)
        .map(|e| e["content"]["text"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(text, ["prefix", "\n\nsuffix"]);
    c.close();
}

#[test]
fn tc_cont_10_v2_recover_then_followup_keeps_original_head() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    interrupt_after_first(&fx);
    let mut c = v2_client(&fx);
    let sid = c.init_and_new_session(fx.root.path(), json!([]));
    let before = prompt2(&mut c, &sid, 3, "report", false);
    assert_eq!(before.len(), 1);
    let original = late_suffix(&fx, &sid);
    let recovery = prompt2(&mut c, &sid, 4, "dots recover", true);
    assert_eq!(recovery.len(), 1);
    assert!(
        recovery[0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .ends_with("prefix\n\nsuffix"),
        "{recovery:?}"
    );
    assert!(fx.captured_prompts().is_empty());
    assert_eq!(prompt2(&mut c, &sid, 5, "next", true).len(), 1);
    c.close();
    let sent = fx.captured_prompts();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["parent"], original);
    let (c, events) = resume(&fx, &sid);
    let stored = events
        .iter()
        .filter(|e| e["_meta"]["io.github.yahoohung/dotsCli"]["nodeId"] == original)
        .collect::<Vec<_>>();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0]["messageId"], before[0]["messageId"]);
    assert_eq!(stored[0]["content"][0]["text"], "prefix\n\nsuffix");
    c.close();
}

#[test]
fn tc_cont_08_v1_replay_rejects_contradictory_prior_event() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    interrupt_after_first(&fx);
    let mut c = v1(&fx);
    let sid = create(&mut c, &fx);
    let r = prompt1(&mut c, &sid, 3, "report");
    assert!(r.last().unwrap()["error"].is_object());
    c.close();
    let db = Connection::open(fx.standalone_engine().history_path().unwrap()).unwrap();
    let change = |s: &str| {
        assert_eq!(db.execute("UPDATE events SET payload=json_set(payload,'$.content.text',?) WHERE session=? AND json_extract(payload,'$.sessionUpdate')='agent_message_chunk'",rusqlite::params![s,sid]).unwrap(),1)
    };
    change("altered");
    let mut c = v1(&fx);
    let rejected=c.call_collect(json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":sid,"cwd":fx.root.path(),"mcpServers":[]}}));
    assert_eq!(rejected.len(), 1, "{rejected:?}");
    assert_eq!(rejected[0]["error"]["code"], -32603);
    assert!(!rejected[0].to_string().contains("altered"));
    c.close();
    change("prefix");
    let mut c = v1(&fx);
    let replies = load(&mut c, &fx, &sid);
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["content"]["text"], "prefix");
    c.close();
    assert_eq!(fx.captured_prompts().len(), 1);
}

#[test]
fn tc_cont_08_v2_replay_rejects_contradictory_prior_event() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    interrupt_after_first(&fx);
    let mut c = v2_client(&fx);
    let sid = c.init_and_new_session(fx.root.path(), json!([]));
    let first = prompt2(&mut c, &sid, 3, "report", false);
    assert_eq!(first.len(), 1);
    c.close();
    let db = Connection::open(fx.store.state.root.join("acp-v2-history.sqlite")).unwrap();
    let change = |s: &str| {
        assert_eq!(db.execute("UPDATE messages SET content=json_set(content,'$[0].text',?) WHERE session=? AND role='agent'",rusqlite::params![s,sid]).unwrap(),1)
    };
    change("altered");
    let mut c = v2_client(&fx);
    c.init();
    c.send(json!({"jsonrpc":"2.0","id":2,"method":"session/resume","params":{"sessionId":sid,"cwd":fx.root.path(),"replayFrom":{"type":"start"}}}));
    let rejected = c.recv();
    assert_eq!(rejected["error"]["code"], -32603, "{rejected}");
    assert!(!rejected.to_string().contains("altered"));
    c.close();
    change("prefix");
    let (c, events) = resume(&fx, &sid);
    assert_eq!(events, first);
    c.close();
    assert_eq!(fx.captured_prompts().len(), 1);
}

#[test]
fn tc_node_11_rejected_tool_payload_never_enters_the_visible_chain() {
    if isolated_case() {
        return;
    }
    let fx = MultiSessionFixture::new();
    let payload = format!("MCP-{} {{\"tool\":\"stale\"}}", "a".repeat(32));
    fx.set_plan(json!({"turns":[
        {"parts":[{"part_index":1,"final":true,"body":"first"}]},
        {"parts":[{"part_index":1,"final":true,"body":payload}]},
        {"parts":[{"part_index":1,"final":true,"body":"last"}]}
    ]}));
    let mut c = v1(&fx);
    let sid = create(&mut c, &fx);
    assert!(prompt1(&mut c, &sid, 3, "one").last().unwrap()["result"].is_object());
    let rejected = prompt1(&mut c, &sid, 4, "two");
    assert!(rejected.last().unwrap()["error"].is_object());
    assert!(!rejected
        .iter()
        .any(|e| e["params"]["update"]["sessionUpdate"] == "tool_call"
            || e["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
            || e.to_string().contains("MCP-aaaaaaaa")));
    c.close();
    let mut c = v1(&fx);
    let visible = load(&mut c, &fx, &sid);
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0]["content"]["text"], "first");
    assert!(prompt1(&mut c, &sid, 5, "three").last().unwrap()["result"].is_object());
    c.close();
    let prompts = fx.captured_prompts();
    assert_eq!(prompts.len(), 3);
    assert_eq!(prompts[2]["parent"], prompts[0]["reply_node"]);
    assert_ne!(prompts[2]["parent"], prompts[1]["reply_node"]);
}
