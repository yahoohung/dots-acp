//! Exercise the packaged entry point with an empty, isolated profile.
//! No credential is supplied and no native prompt is requested.
use dots_acp::{state::State, v2_history::History};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Command, Stdio},
};

#[test]
fn signed_out_client_cannot_read_existing_private_history() {
    let tmp = tempfile::tempdir().unwrap();
    let state = State::open(tmp.path().join("private")).unwrap();
    let history = History::open_profile(&state, true).unwrap();
    let sid = history.new_session(tmp.path()).unwrap();
    history
        .insert(
            &sid,
            Some("first"),
            &json!([{"type":"text","text":"private-test-value"}]),
        )
        .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_dots-acp"))
        .args(["--acp-v2", "--isolated-profile", "--state-dir"])
        .arg(&state.root)
        .env("HOME", tmp.path())
        .env_remove("CODEX_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let requests = [
        (
            "initialize",
            json!({"protocolVersion":2,"info":{"name":"test","version":"1"},"capabilities":{"auth":{"terminal":{}}}}),
        ),
        ("session/list", json!({})),
        (
            "session/resume",
            json!({"sessionId":sid,"cwd":tmp.path(),"replayFrom":{"type":"start"}}),
        ),
        ("session/new", json!({"cwd":tmp.path()})),
    ];
    for (id, (method, params)) in requests.into_iter().enumerate() {
        writeln!(
            input,
            "{}",
            json!({"id":id,"jsonrpc":"2.0","method":method,"params":params})
        )
        .unwrap();
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], id);
        assert!(!line.contains("private-test-value"));
        if id == 0 {
            let r = &reply["result"];
            assert_eq!(r["protocolVersion"], 2);
            assert_eq!(r["info"]["version"], env!("CARGO_PKG_VERSION"));
            assert_eq!(r["authMethods"].as_array().unwrap().len(), 1);
            assert_eq!(r["authMethods"][0]["type"], "terminal");
            assert_eq!(r["authMethods"][0]["methodId"], "chatgpt-terminal");
            assert_eq!(r["authMethods"][0]["args"], json!(["--login"]));
        } else {
            assert_eq!(reply["error"]["code"], -32000);
        }
    }
    drop(input);
    assert!(child.wait().unwrap().success());
    assert!(!state.journal().exists());
}

#[test]
fn t3_cannot_be_mixed_with_v2() {
    let r = Command::new(env!("CARGO_BIN_EXE_dots-acp"))
        .args(["--logical-sessions", "--t3-compat", "--acp-v2"])
        .output()
        .unwrap();
    assert!(!r.status.success());
    assert!(r.stdout.is_empty());
}
