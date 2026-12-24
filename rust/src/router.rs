//! Dual-protocol ACP v1 / v2 stdio router.
//!
//! In `ProtocolMode::Auto`, the first valid `initialize` request selects ACP v1
//! (`protocolVersion == 1`) or ACP v2 (`protocolVersion >= 2`), and hands the
//! exact initial frame plus remaining buffered input to that protocol server.
//! Pre-initialization errors leave the connection uninitialized so a client can
//! retry `initialize` without reconnecting.

use crate::{engine::Backend, prompt::MAX_RPC, rpc, server, state::State, v2};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Cursor, Read, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
        Arc,
    },
    thread,
    time::Duration,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtocolMode {
    Auto,
    V1Only,
    V2Only,
}

pub struct ServeConfig<'a> {
    pub mode: ProtocolMode,
    pub state: &'a State,
    pub isolated: bool,
    pub v1_options: server::Options,
}

fn write_error<W: Write>(
    output: &mut W,
    id: Value,
    code: i32,
    message: &str,
    data: Option<Value>,
) -> Result<(), String> {
    let mut payload = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    });
    if let Some(data) = data {
        payload["error"]["data"] = data;
    }
    let mut bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    output
        .write_all(&bytes)
        .and_then(|_| output.flush())
        .map_err(|e| e.to_string())
}

pub fn serve_io<R, W>(
    input: R,
    mut output: W,
    backend: Arc<dyn Backend>,
    config: ServeConfig<'_>,
    shutdown: Arc<AtomicBool>,
) -> Result<(), String>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    match config.mode {
        ProtocolMode::V1Only => {
            return server::serve_with_shutdown(
                BufReader::new(input),
                output,
                backend,
                config.v1_options,
                shutdown,
            )
            .map_err(|e| e.to_string());
        }
        ProtocolMode::V2Only => {
            return v2::serve_io(
                input,
                output,
                config.state,
                config.isolated,
                backend,
                shutdown,
            );
        }
        ProtocolMode::Auto => {}
    }

    if shutdown.load(Ordering::Acquire) {
        return Ok(());
    }

    // Read pre-initialization lines on a helper thread so shutdown signals
    // (SIGTERM/SIGINT/SIGHUP) are observed promptly even while stdin is idle.
    // On protocol selection, the helper returns the BufReader intact and exits.
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<bool>(1);
    let (line_tx, line_rx) = mpsc::sync_channel::<Result<Vec<u8>, String>>(1);
    let (handoff_tx, handoff_rx) = mpsc::sync_channel::<BufReader<R>>(1);
    thread::spawn(move || {
        let mut reader = BufReader::new(input);
        while let Ok(read_next) = cmd_rx.recv() {
            if !read_next {
                let _ = handoff_tx.send(reader);
                return;
            }
            let mut raw = Vec::new();
            let res = (&mut reader)
                .take((MAX_RPC + 1) as u64)
                .read_until(b'\n', &mut raw)
                .map(|_| raw)
                .map_err(|e| e.to_string());
            let stop = match &res {
                Ok(b) => b.is_empty() || b.len() > MAX_RPC,
                Err(_) => true,
            };
            if line_tx.send(res).is_err() || stop {
                return;
            }
        }
    });

    loop {
        if shutdown.load(Ordering::Acquire) {
            return Ok(());
        }
        if cmd_tx.send(true).is_err() {
            return Ok(());
        }
        let raw = loop {
            if shutdown.load(Ordering::Acquire) {
                return Ok(());
            }
            match line_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Ok(bytes)) => break bytes,
                Ok(Err(e)) => return Err(e),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        };
        if raw.is_empty() {
            return Ok(());
        }
        if raw.len() > MAX_RPC {
            let _ = write_error(
                &mut output,
                Value::Null,
                -32600,
                "ACP message exceeds transport limit",
                None,
            );
            return Ok(());
        }
        let value = match rpc::unique_json(&raw) {
            Ok(v) => v,
            Err(f) => {
                write_error(&mut output, f.id, f.code, f.message, None)?;
                continue;
            }
        };
        if value.is_array() {
            write_error(
                &mut output,
                Value::Null,
                -32600,
                "Batch requests are not supported",
                None,
            )?;
            continue;
        }
        let req = match rpc::request(value) {
            Ok(r) => r,
            Err(f) => {
                write_error(&mut output, f.id, f.code, f.message, None)?;
                continue;
            }
        };
        if req.id.is_none() {
            // Notifications before initialization are ignored silently.
            continue;
        }
        if req.method != "initialize" {
            write_error(
                &mut output,
                req.response_id(),
                -32600,
                "Initialize first",
                None,
            )?;
            continue;
        }
        let params = match req.object_params() {
            Ok(p) => p,
            Err(f) => {
                write_error(&mut output, f.id, f.code, f.message, None)?;
                continue;
            }
        };
        let Some(version) = params
            .get("protocolVersion")
            .and_then(Value::as_u64)
            .filter(|v| *v <= u16::MAX as u64)
        else {
            write_error(
                &mut output,
                req.response_id(),
                -32602,
                "Invalid protocolVersion",
                None,
            )?;
            continue;
        };
        match version {
            0 => {
                write_error(
                    &mut output,
                    req.response_id(),
                    -32022,
                    "Unsupported protocol version",
                    Some(json!({"requested": 0, "supported": [1, 2]})),
                )?;
            }
            1 => {
                let _ = cmd_tx.send(false);
                let reader = handoff_rx
                    .recv()
                    .map_err(|_| "ACP input reader closed".to_string())?;
                let chained = BufReader::new(Cursor::new(raw).chain(reader));
                return server::serve_with_shutdown(
                    chained,
                    output,
                    backend,
                    config.v1_options,
                    shutdown,
                )
                .map_err(|e| e.to_string());
            }
            2..=65535 => {
                if req.id == Some(Value::Null) {
                    write_error(&mut output, Value::Null, -32600, "Invalid request", None)?;
                    continue;
                }
                let _ = cmd_tx.send(false);
                let reader = handoff_rx
                    .recv()
                    .map_err(|_| "ACP input reader closed".to_string())?;
                let chained = Cursor::new(raw).chain(reader);
                return v2::serve_io(
                    chained,
                    output,
                    config.state,
                    config.isolated,
                    backend,
                    shutdown,
                );
            }
            _ => unreachable!(),
        }
    }
}
