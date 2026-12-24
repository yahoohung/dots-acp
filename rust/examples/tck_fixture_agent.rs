//! Offline ACP TCK transport fixture. Never invokes native Dot, T3, a model or network.
use dots_acp::{
    engine::{Backend, Execution},
    framing::Part,
    router::{serve_io, ProtocolMode, ServeConfig},
    rpc_io::BoundedStdout,
    server::Options,
    state::State,
};
use serde_json::{json, Value};
use std::{
    io,
    path::PathBuf,
    sync::{atomic::Ordering, Arc},
    thread,
    time::Duration,
};

struct OfflineFixture {
    history_path: PathBuf,
    isolated: bool,
}

impl Backend for OfflineFixture {
    fn auth_methods(&self, _: &Value) -> Value {
        json!([])
    }
    fn auth_status(&self) -> Option<&'static str> {
        if self.isolated {
            Some("chatgpt")
        } else {
            None
        }
    }
    fn known_session(&self, _: &str) -> bool {
        false
    }
    fn history_path(&self) -> Option<PathBuf> {
        Some(self.history_path.clone())
    }
    fn execute(
        &self,
        e: Execution<'_>,
        emit: &mut dyn FnMut(Part),
    ) -> Result<Option<String>, String> {
        if e.cancel.load(Ordering::Acquire) {
            return Err("cancelled".into());
        }
        e.dispatch.store(true, Ordering::Release);
        if e.prompt
            .text
            .contains("TCK synthetic slow cancellation marker")
        {
            for _ in 0..80 {
                if e.cancel.load(Ordering::Acquire) {
                    return Err("local cancellation".into());
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
        emit(Part {
            index: Some(1),
            final_part: true,
            body: format!("Fixture response to: {}", e.prompt.text),
        });
        Ok(None)
    }
}

fn main() {
    let mut mode = ProtocolMode::V1Only;
    let mut isolated = false;
    let mut state_dir: Option<PathBuf> = std::env::var_os("DOTS_ACP_STATE_DIR").map(PathBuf::from);
    let mut it = std::env::args_os().skip(1);
    while let Some(arg) = it.next() {
        match arg.to_str() {
            Some("--experimental-acp-v2") => mode = ProtocolMode::Auto,
            Some("--acp-v1") => mode = ProtocolMode::V1Only,
            Some("--acp-v2") => mode = ProtocolMode::V2Only,
            Some("--isolated-profile") => isolated = true,
            Some("--state-dir") => {
                state_dir = Some(PathBuf::from(it.next().expect("--state-dir requires path")));
            }
            other => panic!("unexpected fixture argument: {other:?}"),
        }
    }
    let _temp_guard = if state_dir.is_none() {
        let dir = tempfile::tempdir().unwrap();
        state_dir = Some(dir.path().join("state"));
        Some(dir)
    } else {
        None
    };
    let state = State::open(state_dir.unwrap()).unwrap();
    let backend = Arc::new(OfflineFixture {
        history_path: state.root.join("acp-v1-history.sqlite"),
        isolated,
    });
    serve_io(
        io::stdin(),
        BoundedStdout::new().unwrap(),
        backend,
        ServeConfig {
            mode,
            state: &state,
            isolated,
            v1_options: Options {
                logical: true,
                t3_compat: false,
            },
        },
        Arc::default(),
    )
    .unwrap()
}
