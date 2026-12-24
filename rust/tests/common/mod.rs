use dots_acp::{
    receipt::{self, Store},
    state::State,
};
use rusqlite::{params, Connection};
use serde_json::json;
pub const S: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
pub fn db_fixture(root: &std::path::Path) -> Store {
    let state = State::open(root.join("private")).unwrap();
    let database = root.join("t3.sqlite");
    let conn = Connection::open(&database).unwrap();
    conn.execute_batch("CREATE TABLE orchestration_v2_projection_provider_threads(provider_thread_id TEXT,provider_instance_id TEXT,thread_id TEXT,payload_json TEXT);
      CREATE TABLE orchestration_v2_projection_runs(provider_thread_id TEXT,provider_instance_id TEXT,thread_id TEXT,run_id TEXT,status TEXT,payload_json TEXT);
      CREATE TABLE orchestration_v2_projection_messages(run_id TEXT,thread_id TEXT,role TEXT,message_id TEXT,payload_json TEXT,created_at TEXT DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')));
      CREATE TABLE orchestration_v2_projection_context_handoffs(thread_id TEXT,target_run_id TEXT,to_provider_thread_id TEXT,status TEXT);").unwrap();
    conn.execute(
        "INSERT INTO orchestration_v2_projection_provider_threads VALUES(?,?,?,?)",
        params![
            "pt",
            "acp_dots_cli",
            "thread",
            json!({"nativeThreadRef":{"nativeId":S}}).to_string()
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO orchestration_v2_projection_runs VALUES(?,?,?,?,?,?)",
        params![
            "pt",
            "acp_dots_cli",
            "thread",
            "run",
            "running",
            json!({"userMessageId":"one"}).to_string()
        ],
    )
    .unwrap();
    Store {
        database,
        state,
        provider: receipt::DEFAULT_PROVIDER.into(),
    }
}
pub fn message(store: &Store, id: &str, body: &str, creator: &str) {
    let conn = Connection::open(&store.database).unwrap();
    conn.execute(
        "UPDATE orchestration_v2_projection_runs SET payload_json=?",
        params![json!({"userMessageId":id}).to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO orchestration_v2_projection_messages(run_id,thread_id,role,message_id,payload_json) VALUES(?,?,?,?,?)",
        params![
            "run",
            "thread",
            "user",
            id,
            json!({"text":body,"createdBy":creator,"creationSource":"mobile"}).to_string()
        ],
    )
    .unwrap();
}
