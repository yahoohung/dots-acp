//! Offline acceptance cases for durable reply recovery, parent links and staged input.
//! - Suite A (`tc_node_01`..`tc_node_11`): Multi-conversation `parent_node_id` context graph,
//!   framing anchors, hard-conflict detection, steer/uncertain/queue/prune/migration/rollback,
//!   version-specific metadata, idempotency, and MCP multi-round interactions.
//! - Suite B (`tc_cont_01`..`tc_cont_11`): Long-reply durable checkpoint & controlled continuation,
//!   0-part no-resend safety invariant, read-only-before-continue (Round 0 & Round 1),
//!   manual `dots continue` (T3 auth + v1/v2 MCP exemption + restart), loop/dup/byte/hard_limit
//!   brakes, conflicts, v1/v2 cancellation metadata, `dots recover` & state guards.
//! - Suite C (`tc_inp_01`..`tc_inp_07`): Dynamic PTY write/draft-confirm budget, `prepare_body`
//!   graceful truncation + attachment disclosure, Markdown chunked staged input with correlated
//!   `DOTS-ACK` & anti-self-ACK + `.busy` lock, disconnect/resume (ACK present vs missing),
//!   premature-answer abort, config bounds, and mid-chunk `verify_current`/cancel/UTF-8 safety.
//! - Suite D (`tc_sec_01`..`tc_sec_02`): Owner-private permissions, sanitized diagnostics/errors
//!   for both `reply_checkpoints` and `input_chunks`, and strict cross-session isolation.
//!
//! Each case runs in a separate process to isolate transport settings and native processes.
//! Native processes run in temporary directories with bounded waits. No live Dot prompts.

mod common;

use dots_acp::{
    engine::{Backend, Execution, NativeEngine},
    framing::{self, Correlation, Part},
    prompt::{Image, Prompt},
    readiness,
    receipt::{self, Store},
    server::{serve as serve_v1, Options as V1Options},
    state::State,
    transport::{NativeTransport, TransportPolicy},
    v2,
    v2_history::{History as V2History, ResumeState},
};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const DIRECT_WORK: &str = "Do the work yourself in Dots, including local file edits. Do not start ChatGPT or Codex tasks. If blocked, stop and explain.";
const SESSION_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SESSION_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SESSION_C: &str = "cccccccccccccccccccccccccccccccc";
const SESSION_D: &str = "dddddddddddddddddddddddddddddddd";
const MIN_PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 4, 0,
    0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 100, 248, 15, 0, 1, 5, 1, 1,
    39, 24, 227, 102, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

// Cargo can run unrelated cases in parallel without changing their environment.
fn isolated_case() -> bool {
    let thread = thread::current();
    let name = thread.name().unwrap();
    if std::env::var("DOTS_TEST_CASE").as_deref() == Ok(name) {
        return false;
    }
    let result = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env("DOTS_TEST_CASE", name)
        .env_remove("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS")
        .env_remove("DOTS_ACP_MAX_REPLY_BYTES")
        .env_remove("DOTS_ACP_INPUT_CHUNK_CHARS")
        .env_remove("DOTS_ACP_IDLE_TIMEOUT_S")
        .env_remove("DOTS_ACP_TURN_TIMEOUT_S")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{name}\n{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
    true
}

fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(6);
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "fixture event was not observed before the deadline"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    saved: Vec<(String, Option<std::ffi::OsString>)>,
}

impl EnvGuard {
    fn set(vars: &[(&str, Option<&str>)]) -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut saved = Vec::with_capacity(vars.len());
        for (k, v) in vars {
            saved.push(((*k).to_string(), std::env::var_os(k)));
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
        Self { _lock: lock, saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in self.saved.drain(..).rev() {
            match v {
                Some(val) => std::env::set_var(&k, val),
                None => std::env::remove_var(&k),
            }
        }
    }
}

/// Build a multi-KB body wrapped at `<= 700` columns/line so `vt100` (768 cols) never injects
/// hard-wrap newlines during PTY rendering.
fn wrapped_payload(ch: char, total_bytes: usize) -> String {
    let line_len = 700usize;
    let mut out = String::with_capacity(total_bytes + total_bytes / line_len + 8);
    let mut rem = total_bytes;
    while rem > 0 {
        let take = rem.min(line_len);
        for _ in 0..take {
            out.push(ch);
        }
        rem -= take;
        if rem > 0 {
            out.push('\n');
        }
    }
    out
}

/// JSON-driven synthetic native Dot CLI PTY fixture.
/// - Handles `login status` and `--version` cleanly.
/// - Fails loudly (`unexpected_extra_attempt.txt` + exit 1) when `attempt >= len(turns)` instead
///   of silently replaying `turns[-1]`.
/// - Supports `non_empty_composer` (returns code 50 immediately without `connect_ready` retry),
///   per-part staged redraws (`delay_ms`), `auto_chunk_ack` with bounded empty editor between
///   chunks, and finite `select` deadlines.
const SCRIPTED_PTY: &str = r#"#!/usr/bin/env python3
import hashlib, json, os, re, select, sys, time, tty

if len(sys.argv) >= 3 and sys.argv[1:3] == ["login", "status"]:
    print("Logged in using ChatGPT")
    sys.exit(0)
if len(sys.argv) >= 2 and sys.argv[1] == "--version":
    print("codex-cli 0.180.0-fixture")
    sys.exit(0)

tty.setraw(0)

def show(text):
    os.write(1, b"\x1b[2J\x1b[H" + text.encode("utf-8", "replace"))

def recv_until(end, timeout_s=8.0):
    deadline = time.monotonic() + timeout_s
    buf = bytearray()
    while not buf.endswith(end):
        rem = deadline - time.monotonic()
        if rem <= 0:
            raise TimeoutError(f"timed out waiting for {end!r}")
        r, _, _ = select.select([0], [], [], min(0.2, rem))
        if not r:
            continue
        ch = os.read(0, 1)
        if not ch:
            raise EOFError("stdin closed")
        buf.extend(ch)
    return buf

def is_frame_packet(text):
    return re.search(r"\[DOTS reply framing:[^\n]+\nR[0-9a-f]{8}\n", text) is not None

plan_path = os.path.join(os.getcwd(), "pty_plan.json")
plan = json.load(open(plan_path)) if os.path.exists(plan_path) else {"turns": []}
counter_path = os.path.join(os.getcwd(), "attempt_counter.txt")
attempt = int(open(counter_path).read().strip()) if os.path.exists(counter_path) else 0
open(counter_path, "w").write(str(attempt + 1))

turns = plan.get("turns", [])
if attempt >= len(turns):
    open(os.path.join(os.getcwd(), "unexpected_extra_attempt.txt"), "a").write(
        f"attempt={attempt} len={len(turns)}\n"
    )
    sys.exit(1)

cfg = turns[attempt]
mode = cfg.get("mode", "reply")

coding = "model: fixture\r\ndirectory: .\r\n────────\r\n› Ask Codex to do anything\r\n────────\r\n? for shortcuts"
show(coding)
try:
    assert recv_until(b"/dot", 6.0) == b"/dot"
    show("model: fixture\r\ndirectory: .\r\n› /dot  open your Dot conversation\r\n────────\r\n› /dot\r\n────────")
    assert recv_until(b"\r", 6.0) == b"\r"
except Exception:
    sys.exit(1)

if mode == "fail_before_enter":
    sys.exit(1)

if mode == "non_empty_composer":
    # Triggers wait_ready code 50 immediately without connect_ready reconnect retry.
    show("────────\r\n› stale leftover draft\r\n────────\r\nDot · idle · ⌃/ to switch · ⌃c to close")
    time.sleep(0.5)
    sys.exit(0)

if mode == "transcript_readback":
    rows = cfg.get("rows", [])
    if cfg.get("last_more"):
        rows = json.load(open("last_more.json"))
    footer = "Dot · idle · ⌃/ to switch · ⌃c to close"
    show("\r\n".join(rows) + "\r\n? for shortcuts · " + footer)
    r, _, _ = select.select([0], [], [], cfg.get("hold_s", 1.2))
    if r:
        data = os.read(0, 4096)
        if b"\x1b[200~" in data or b"\r" in data:
            open(os.path.join(os.getcwd(), "unexpected_submit_in_readback.txt"), "a").write(repr(data) + "\n")
    sys.exit(0)

if mode == "stall_write":
    show("? for shortcuts · Dot · idle · + react to latest · ⌃/ to switch · ⌃c to close")
    if select.select([0], [], [], 3)[0] and os.read(0, 1):
        open("write-started", "w").close()
    time.sleep(cfg.get("hold_s", 5.0))
    sys.exit(0)

status = cfg.get("initial_status", "idle")
footer = f"Dot · {status} · ⌃/ to switch · ⌃c to close"
empty_editor = "────────\r\n› Ask Codex to do anything\r\n────────\r\n? for shortcuts · " + footer
show(empty_editor)

auto_chunk_ack = cfg.get("auto_chunk_ack", False)
submits_limit = cfg.get("max_submits", 12 if auto_chunk_ack else 1)

def render_part_lines(part, head, tail, sid, record):
    p_head = part.get("head", head)
    p_tail = part.get("tail", tail)
    p_sid = part.get("session", sid)
    lines = [p_head]
    if p_sid is not None:
        lines.append(f"DOTS-SESSION {p_sid}")
    for hdr in part.get("extra_headers", []):
        hdr = hdr.replace("{node}", record["node"] or "").replace("{parent}", record["parent"] or "")
        lines.append(hdr.replace("{reply_node}", record["reply_node"] or ""))
    if part.get("part_index") is not None:
        st = "FINAL" if part.get("final", False) else "MORE"
        lines.append(f"DOTS-PART {part['part_index']} {st}")
    body = part.get("body", "")
    body = body.replace("{head}", p_head).replace("{node}", record["node"] or "")
    lines.extend(body.split("\n"))
    lines.append(p_tail)
    return lines

for sub_idx in range(submits_limit):
    step_cfg = cfg["submits"][sub_idx] if "submits" in cfg and sub_idx < len(cfg["submits"]) else cfg
    expected_images = step_cfg.get("expect_images", 0)
    image_labels = ""
    images_seen = []
    try:
        # In auto_chunk_ack mode, images may arrive on the final chunk before text.
        if auto_chunk_ack:
            first_pkt = recv_until(b"\x1b[201~", step_cfg.get("paste_timeout_s", 8.0))
            first_text = first_pkt[6:-6].decode("utf-8", "replace")
            while first_text.endswith((".png", ".jpg")) and os.path.isabs(first_text):
                images_seen.append(first_text)
                image_labels += f"[Image #{len(images_seen)}]\r\n"
                show(image_labels + footer)
                first_pkt = recv_until(b"\x1b[201~", step_cfg.get("paste_timeout_s", 8.0))
                first_text = first_pkt[6:-6].decode("utf-8", "replace")
            t1 = first_text
        else:
            for i in range(expected_images):
                raw_img = recv_until(b"\x1b[201~", 6.0)
                images_seen.append(raw_img[6:-6].decode("utf-8", "replace"))
                image_labels += f"[Image #{i+1}]\r\n"
                show(image_labels + footer)
            p1 = recv_until(b"\x1b[201~", step_cfg.get("paste_timeout_s", 8.0))
            t1 = p1[6:-6].decode("utf-8", "replace")

        packets = [t1]
        prefix = ""
        if not is_frame_packet(t1):
            delay_ms = step_cfg.get("fold_delay_ms", 0)
            if delay_ms:
                time.sleep(delay_ms / 1000.0)
            prefix = f"[Pasted Content {len(t1)} chars]" if len(t1) > 1000 else t1.replace("\n", "\r\n")
            show(image_labels + prefix + "\r\n" + footer)
            p2 = recv_until(b"\x1b[201~", step_cfg.get("paste_timeout_s", 8.0))
            t2 = p2[6:-6].decode("utf-8", "replace")
            packets.append(t2)
            frame_text = t2
        else:
            frame_text = t1

        evidence = (prefix + "\r\n" if prefix else "") + frame_text.replace("\n", "\r\n")
        if step_cfg.get("change_context") or step_cfg.get("revoke_run"):
            import sqlite3
            with sqlite3.connect("t3.sqlite") as db:
                if step_cfg.get("change_context"):
                    changed = db.execute("UPDATE orchestration_v2_projection_messages SET payload_json=json_set(payload_json,'$.text','revised context') WHERE message_id='prior'")
                else:
                    changed = db.execute("UPDATE orchestration_v2_projection_runs SET status='cancelled' WHERE run_id='run-a'")
                assert changed.rowcount == 1
            db.close()
        show(image_labels + evidence + "\r\n" + footer)

        if step_cfg.get("replace_original"):
            assert images_seen
            with open("attachments/img1.png","r+b") as original:
                original.write(b"X")
        if step_cfg.get("replace_staged"):
            assert images_seen
            with open(images_seen[0],"wb") as changed:
                changed.write(b"replacement")
        if step_cfg.get("drop_before_enter"):
            sys.exit(1)

        with open("drafts.jsonl","a") as f:
            f.write(json.dumps(packets)+"\n")
        if step_cfg.get("previous_visible"):
            old = json.load(open("last_more.json"))
            show("\r\n".join(old)+"\r\n────────\r\n› "+evidence.replace("\r\n","\r\n  ")+"\r\n────────\r\n"+footer)
        if step_cfg.get("late_final"):
            old = json.load(open("last_more.json"))
            late = old[:2] + ["DOTS-PART 2 FINAL","late answer",old[-1]]
            show("\r\n".join(late)+"\r\n"+image_labels+evidence+"\r\n"+footer)
        assert recv_until(b"\r", 6.0) == b"\r"
    except Exception:
        sys.exit(1)

    full_text = "".join(packets)
    wire = frame_text[frame_text.rfind("[DOTS "):] if "[DOTS " in frame_text else frame_text
    head_m = re.search(r"(?:^|\n)(R[0-9a-f]{8})\n", wire)
    tail_m = re.search(r"(?:^|\n)(END[0-9a-f]{6})(?:\n|\]|$)", wire)
    sid_m = re.search(r"(?:^|\n)DOTS-SESSION ([0-9a-f]{32})(?:\n|$)", wire)
    node_m = re.search(r"(?:^|\n)DOTS-NODE (N[0-9a-f]{8})(?:\n|$)", wire)
    reply_m = re.search(r"(?:^|\n)DOTS-REPLY-NODE (N[0-9a-f]{8})(?:\n|$)", wire)
    parent_m = re.search(r"(?:^|\n)DOTS-PARENT (ROOT|N[0-9a-f]{8})(?:\n|$)", wire)
    steer_m = re.search(r"DOTS-STEER (R[0-9a-f]{8})", wire)
    cont_m = re.search(r"DOTS-RESUME-PART (\d+)", wire)
    chunk_m = re.search(r"DOTS-INPUT-CHUNK ([A-Za-z0-9_-]+) (\d+)/(\d+)", wire)

    record = {
        "attempt": attempt,
        "submit_index": sub_idx,
        "packets": packets,
        "body_packet": packets[0] if len(packets) >= 2 else None,
        "full_text": full_text,
        "images": images_seen,
        "image_digests": [hashlib.sha256(open(name,"rb").read()).hexdigest() for name in images_seen],
        "head": head_m.group(1) if head_m else None,
        "tail": tail_m.group(1) if tail_m else None,
        "session": sid_m.group(1) if sid_m else None,
        "node": node_m.group(1) if node_m else None,
        "reply_node": reply_m.group(1) if reply_m else None,
        "parent": parent_m.group(1) if parent_m else None,
        "steer": steer_m.group(1) if steer_m else None,
        "resume_part": int(cont_m.group(1)) if cont_m else None,
        "chunk": {"group": chunk_m.group(1), "index": int(chunk_m.group(2)), "total": int(chunk_m.group(3))} if chunk_m else None,
    }
    with open(os.path.join(os.getcwd(), "captured_prompts.jsonl"), "a") as f:
        f.write(json.dumps(record) + "\n")

    if step_cfg.get("lock_probe_marker"):
        open(os.path.join(os.getcwd(), step_cfg["lock_probe_marker"]), "w").write("acked\n")
        if step_cfg.get("lock_wait_ms"):
            time.sleep(step_cfg["lock_wait_ms"] / 1000.0)

    screen_lines = []
    if step_cfg.get("echo_prompt_in_scrollback"):
        screen_lines.append("You: " + full_text.replace("\n", "\r\n"))

    if step_cfg.get("disconnect_immediately"):
        sys.exit(0)

    head = record["head"] or "R00000000"
    tail = record["tail"] or "END000000"
    sid = record["session"]

    is_intermediate_chunk = (
        record["chunk"] is not None and record["chunk"]["index"] < record["chunk"]["total"]
    )
    if (auto_chunk_ack and is_intermediate_chunk) or (step_cfg.get("chunk_ack") and record["chunk"]):
        c = record["chunk"]
        if step_cfg.get("disconnect_on_chunk_index") == c["index"]:
            sys.exit(0)
        lines = [step_cfg.get("ack_head",head)]
        if sid:
            lines.append("DOTS-SESSION " + step_cfg.get("ack_session",sid))
        if step_cfg.get("echo_only"):
            show("\r\n".join(screen_lines) + "\r\n" + empty_editor)
            if select.select([0],[],[],0.6)[0] and os.read(0,1024):
                open("advanced_without_ack","w").close()
            sys.exit(0)
        ack = f"DOTS-ACK {c['group']} {c['index']}/{c['total']}"
        ack = step_cfg.get("ack_override",ack).replace("{group}",c["group"])
        lines.extend(["DOTS-PART 1 FINAL", ack, step_cfg.get("ack_tail",tail)])
        screen_lines.extend(lines)
        # Render bounded empty editor so readiness::empty_ready succeeds for the next chunk!
        show("\r\n".join(screen_lines) + "\r\n" + empty_editor)
        if any(k in step_cfg for k in ("ack_head","ack_tail","ack_session")):
            time.sleep(0.6)
            sys.exit(0)
        if step_cfg.get("sleep_after_ack_ms"):
            time.sleep(step_cfg["sleep_after_ack_ms"] / 1000.0)
        continue

    parts_list = cfg.get("final_parts", step_cfg.get("parts", [])) if auto_chunk_ack else step_cfg.get("parts", [])
    if step_cfg.get("context_peer"):
        facts = json.load(open("facts.json")) if os.path.exists("facts.json") else {}
        prompt = full_text.split("[DOTS reply framing:")[0].strip()
        answer = prompt[4:] if prompt.startswith("set ") else facts.get((sid or "") + ":" + (record["parent"] or ""), "context missing")
        if record["reply_node"]:
            facts[sid + ":" + record["reply_node"]] = answer
            json.dump(facts,open("facts.json","w"))
        parts_list = [{"part_index":1, "final":True, "body":answer}]
    for candidate in parts_list:
        if not candidate.get("final"):
            json.dump(render_part_lines(candidate,head,tail,sid,record),open("last_more.json","w"))
    post_status = step_cfg.get("post_status", "idle")
    post_footer = f"? for shortcuts · Dot · {post_status} · + react to latest · ⌃/ to switch · ⌃c to close"

    has_staged_delay = any(p.get("delay_ms", 0) > 0 for p in parts_list)
    if has_staged_delay:
        for part in parts_list:
            delay = part.get("delay_ms", 0)
            if delay > 0:
                time.sleep(delay / 1000.0)
            screen_lines.extend(render_part_lines(part, head, tail, sid, record))
            p_status = part.get("status_after", "working" if not part.get("final", False) else post_status)
            p_footer = f"? for shortcuts · Dot · {p_status} · + react to latest · ⌃/ to switch · ⌃c to close"
            show("\r\n".join(screen_lines) + "\r\n" + p_footer)
    else:
        for part in parts_list:
            screen_lines.extend(render_part_lines(part, head, tail, sid, record))
        show("\r\n".join(screen_lines) + "\r\n" + post_footer)

    if step_cfg.get("disconnect_after_ms") is not None:
        time.sleep(step_cfg["disconnect_after_ms"] / 1000.0)
        sys.exit(0)

    if auto_chunk_ack:
        time.sleep(step_cfg.get("hold_s", 1.2))
        break
    if sub_idx + 1 < submits_limit:
        continue
    time.sleep(step_cfg.get("hold_s", 1.2))
"#;

/// Shared ACP v1 JSON-RPC client over `UnixStream` with finite read timeout (zero hangs).
struct V1Client {
    out: UnixStream,
    reader: BufReader<UnixStream>,
    worker: Option<thread::JoinHandle<()>>,
}

impl V1Client {
    fn start(backend: Arc<dyn Backend>, logical: bool, t3_compat: bool) -> Self {
        let (a, b) = UnixStream::pair().unwrap();
        a.set_read_timeout(Some(Duration::from_secs(6))).unwrap();
        let reader = BufReader::new(a.try_clone().unwrap());
        let worker = thread::spawn(move || {
            let _ = serve_v1(
                BufReader::new(b.try_clone().unwrap()),
                b,
                backend,
                V1Options { logical, t3_compat },
            );
        });
        Self {
            out: a,
            reader,
            worker: Some(worker),
        }
    }

    fn send(&mut self, msg: Value) {
        writeln!(self.out, "{msg}").unwrap();
        self.out.flush().unwrap();
    }

    fn recv(&mut self) -> Value {
        let mut line = String::new();
        let n = self
            .reader
            .read_line(&mut line)
            .expect("v1 read timeout/eof");
        assert!(n > 0, "v1 server closed prematurely");
        serde_json::from_str(&line).unwrap()
    }

    fn call_collect(&mut self, req: Value) -> Vec<Value> {
        let target_id = req.get("id").cloned();
        self.send(req);
        let mut out = Vec::new();
        loop {
            let v = self.recv();
            let done = target_id.is_some() && v.get("id") == target_id.as_ref();
            out.push(v);
            if done {
                return out;
            }
        }
    }

    fn close(mut self) {
        let _ = self.out.shutdown(std::net::Shutdown::Both);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

impl Drop for V1Client {
    fn drop(&mut self) {
        let _ = self.out.shutdown(std::net::Shutdown::Both);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

/// Shared ACP v2 JSON-RPC client over `UnixStream` with finite read timeout (zero hangs).
struct V2Client {
    out: UnixStream,
    reader: BufReader<UnixStream>,
    shutdown: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl V2Client {
    fn start(backend: Arc<dyn Backend>, state: State, isolated: bool) -> Self {
        let (a, b) = UnixStream::pair().unwrap();
        a.set_read_timeout(Some(Duration::from_secs(6))).unwrap();
        let reader = BufReader::new(a.try_clone().unwrap());
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = shutdown.clone();
        let worker = thread::spawn(move || {
            let _ = v2::serve_io(b.try_clone().unwrap(), b, &state, isolated, backend, stop);
        });
        Self {
            out: a,
            reader,
            shutdown,
            worker: Some(worker),
        }
    }

    fn send(&mut self, msg: Value) {
        writeln!(self.out, "{msg}").unwrap();
        self.out.flush().unwrap();
    }

    fn recv(&mut self) -> Value {
        let mut line = String::new();
        let n = self
            .reader
            .read_line(&mut line)
            .expect("v2 read timeout/eof");
        assert!(n > 0, "v2 server closed prematurely");
        serde_json::from_str(&line).unwrap()
    }

    fn init(&mut self) {
        self.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"v2-test","version":"1.0"},"capabilities":{}}}));
        let r = self.recv();
        assert_eq!(r["result"]["protocolVersion"], 2, "{r}");
    }
    fn init_and_new_session(&mut self, cwd: &Path, mcp_servers: Value) -> String {
        self.init();
        self.send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd,"mcpServers":mcp_servers}}));
        let new = self.recv();
        assert!(new["result"]["sessionId"].is_string(), "{new}");
        let idle = self.recv();
        assert_eq!(idle["params"]["sessionId"], new["result"]["sessionId"]);
        assert_eq!(idle["params"]["update"]["state"], "idle");
        new["result"]["sessionId"].as_str().unwrap().to_string()
    }
    fn close(mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = self.out.shutdown(std::net::Shutdown::Both);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

impl Drop for V2Client {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = self.out.shutdown(std::net::Shutdown::Both);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

struct MultiSessionFixture {
    root: tempfile::TempDir,
    cli: PathBuf,
    store: Store,
}

impl Drop for MultiSessionFixture {
    fn drop(&mut self) {
        if !thread::panicking() {
            self.verify_plan();
        }
    }
}
impl MultiSessionFixture {
    fn verify_plan(&self) {
        for file in [
            "unexpected_submit_in_readback.txt",
            "unexpected_extra_attempt.txt",
            "advanced_without_ack",
        ] {
            let path = self.root.path().join(file);
            assert!(
                !path.exists(),
                "unexpected operation {file}: {:?}",
                fs::read_to_string(path)
            );
        }
    }
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let cli = root.path().join("scripted-dot-cli");
        fs::write(&cli, SCRIPTED_PTY).unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();

        let state = State::open(root.path().join("private")).unwrap();
        let database = root.path().join("t3.sqlite");
        let conn = Connection::open(&database).unwrap();
        conn.execute_batch(
            "CREATE TABLE orchestration_v2_projection_provider_threads(provider_thread_id TEXT,provider_instance_id TEXT,thread_id TEXT,payload_json TEXT);
             CREATE TABLE orchestration_v2_projection_runs(provider_thread_id TEXT,provider_instance_id TEXT,thread_id TEXT,run_id TEXT,status TEXT,payload_json TEXT);
             CREATE TABLE orchestration_v2_projection_messages(run_id TEXT,thread_id TEXT,role TEXT,message_id TEXT,payload_json TEXT,created_at TEXT DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')));
             CREATE TABLE orchestration_v2_projection_context_handoffs(thread_id TEXT,target_run_id TEXT,to_provider_thread_id TEXT,status TEXT);",
        )
        .unwrap();

        for (pt, thread, sid, run) in [
            ("pt-a", "thread-a", SESSION_A, "run-a"),
            ("pt-b", "thread-b", SESSION_B, "run-b"),
            ("pt-c", "thread-c", SESSION_C, "run-c"),
            ("pt-d", "thread-d", SESSION_D, "run-d"),
        ] {
            conn.execute(
                "INSERT INTO orchestration_v2_projection_provider_threads VALUES(?,?,?,?)",
                params![
                    pt,
                    receipt::DEFAULT_PROVIDER,
                    thread,
                    json!({"nativeThreadRef":{"nativeId":sid}}).to_string()
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO orchestration_v2_projection_runs VALUES(?,?,?,?,?,?)",
                params![
                    pt,
                    receipt::DEFAULT_PROVIDER,
                    thread,
                    run,
                    "running",
                    json!({"userMessageId":"init"}).to_string()
                ],
            )
            .unwrap();
        }

        let store = Store {
            database,
            state,
            provider: receipt::DEFAULT_PROVIDER.into(),
        };
        Self { root, cli, store }
    }

    fn set_plan(&self, plan: Value) {
        self.verify_plan();
        fs::write(
            self.root.path().join("pty_plan.json"),
            serde_json::to_string_pretty(&plan).unwrap(),
        )
        .unwrap();
        let _ = fs::remove_file(self.root.path().join("attempt_counter.txt"));
        let _ = fs::remove_file(self.root.path().join("captured_prompts.jsonl"));
        let _ = fs::remove_file(self.root.path().join("unexpected_submit_in_readback.txt"));
        let _ = fs::remove_file(self.root.path().join("unexpected_extra_attempt.txt"));
    }

    fn captured_prompts(&self) -> Vec<Value> {
        let p = self.root.path().join("captured_prompts.jsonl");
        let Ok(raw) = fs::read_to_string(p) else {
            return vec![];
        };
        let sent: Vec<Value> = raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        // All actual submissions, including ACK-only fragments, resumed input,
        // continuations, steering and v2, must carry the instruction once.
        for item in &sent {
            let packet = item["packets"]
                .as_array()
                .unwrap()
                .last()
                .unwrap()
                .as_str()
                .unwrap();
            let (_, frame) = packet.rsplit_once("\n\n[DOTS reply framing:").unwrap();
            assert_eq!(
                frame
                    .lines()
                    .filter(|line| line.trim_end_matches(']') == DIRECT_WORK)
                    .count(),
                1,
                "missing or duplicated direct-work instruction in {frame}"
            );
            assert!(
                packet.chars().count() <= dots_acp::readiness::NATIVE_LARGE_PASTE_CHARS,
                "native CLI would fold the frame"
            );
        }
        sent
    }

    fn add_t3_message(&self, thread: &str, run: &str, msg_id: &str, text: &str, creator: &str) {
        let conn = Connection::open(&self.store.database).unwrap();
        conn.execute(
            "UPDATE orchestration_v2_projection_runs SET payload_json=?, status='running' WHERE thread_id=? AND run_id=?",
            params![json!({"userMessageId": msg_id}).to_string(), thread, run],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_messages(run_id,thread_id,role,message_id,payload_json) VALUES(?,?,?,?,?)",
            params![
                run,
                thread,
                "user",
                msg_id,
                json!({"text": text, "createdBy": creator, "creationSource": "mobile"}).to_string()
            ],
        )
        .unwrap();
    }

    fn standalone_engine(&self) -> NativeEngine {
        NativeEngine {
            store: Store {
                database: self.store.database.clone(),
                state: self.store.state.clone(),
                provider: self.store.provider.clone(),
            },
            transport: NativeTransport {
                cli: self.cli.clone(),
                state: self.store.state.clone(),
                isolated_profile: None,
            },
            auth: None,
            t3_compat: false,
        }
    }

    fn t3_engine(&self) -> NativeEngine {
        NativeEngine {
            t3_compat: true,
            ..self.standalone_engine()
        }
    }

    fn run_standalone(
        &self,
        session: &str,
        text: &str,
        logical: bool,
        suggest: bool,
    ) -> (Result<Option<String>, String>, Vec<Part>, bool) {
        self.run_engine_with(
            &self.standalone_engine(),
            session,
            text_prompt(text),
            logical,
            suggest,
            &AtomicBool::new(false),
        )
    }

    fn run_engine_with(
        &self,
        engine: &NativeEngine,
        session: &str,
        prompt: Prompt,
        logical: bool,
        suggest: bool,
        cancel: &AtomicBool,
    ) -> (Result<Option<String>, String>, Vec<Part>, bool) {
        let dispatch = AtomicBool::new(false);
        let mut emitted = Vec::new();
        let res = engine.execute(
            Execution {
                session,
                cwd: self.root.path(),
                prompt,
                logical,
                suggest,
                cancel,
                dispatch: &dispatch,
            },
            &mut |p| emitted.push(p),
        );
        (res, emitted, dispatch.load(Ordering::Acquire))
    }

    fn open_journal_ro(&self) -> Connection {
        Connection::open_with_flags(self.store.state.journal(), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("journal sqlite must exist")
    }
}

fn table_exists(db: &Connection, table: &str) -> bool {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
        [table],
        |r| r.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn column_exists(db: &Connection, table: &str, col: &str) -> bool {
    let mut stmt = db
        .prepare(&format!("PRAGMA table_info({table})"))
        .expect("pragma table_info");
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    cols.iter().any(|c| c == col)
}

fn is_valid_node_id(s: &str) -> bool {
    s.len() == 9
        && s.starts_with('N')
        && s[1..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn text_prompt(s: &str) -> Prompt {
    Prompt {
        text: s.into(),
        images: vec![],
    }
}

fn write_mcp_echo_script(dir: &Path) -> PathBuf {
    let script = dir.join("echo_mcp.py");
    fs::write(
        &script,
        r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    mid = req.get("id")
    m = req.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"demo","version":"1"}}}), flush=True)
    elif m == "tools/list":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"tools":[{"name":"ping","description":"ping","inputSchema":{"type":"object"}}]}}), flush=True)
    elif m == "tools/call":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"content":[{"type":"text","text":"pong"}]}}), flush=True)
"#,
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    script
}

#[path = "v06/input.rs"]
mod input;
#[path = "v06/nodes.rs"]
mod nodes;
#[path = "v06/privacy.rs"]
mod privacy;
#[path = "v06/replies.rs"]
mod replies;
#[path = "v06/restart.rs"]
mod restart;

// A temporary HOME is deliberately signed out. Doctor's exit status is a
// health result. The report must still parse and diagnose every failed check.
fn verify_doctor(out: &std::process::Output) {
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["checks"].as_array().is_some_and(|v| !v.is_empty()));
    assert!(out.stderr.is_empty());
    let failures = v["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| v["status"] == "fail")
        .collect::<Vec<_>>();
    assert_eq!(out.status.code(), Some(i32::from(!failures.is_empty())));
    assert_eq!(v["counts"]["fail"], failures.len());
    for f in failures {
        assert!(
            matches!(
                f["id"].as_str(),
                Some("authentication" | "native_cli" | "platform")
            ),
            "{f}"
        );
    }
}

#[path = "v06/wire.rs"]
mod wire;
