//! Standardized v0.6.0+ Release Acceptance Test Suite (Offline Synthetic PTY Gate).
//!
//! Codifies the 18-round, 27-submission, 4-category release acceptance benchmark
//! validated separately against the native Dot CLI:
//!
//! 1. **Interleaved in-place single-line file edits** (Rounds 1–6, Sessions S1 <-> S2):
//!    Updates `rounds.txt` in place one line at a time, preserving all other bytes and
//!    line endings, returning hidden `proof=` tokens not present in prompts, with zero
//!    manual "do it yourself" instructions from the user.
//! 2. **Interleaved multi-session cross-turn recall** (Rounds 7–10, S1 <-> S2):
//!    Recalls odd rows on S1 and even rows on S2 using session-scoped `DOTS-PARENT` links
//!    without modifying `rounds.txt`.
//! 3. **Heavy chunked long input + automatic continuation** (Rounds 11–14, S1):
//!    Sends long multilingual inputs with emoji at `DOTS_ACP_INPUT_CHUNK_CHARS=22400`
//!    (11 input chunks total) and exercises 3 input chunks + 2 automatic reply continuations
//!    (5 native submissions) on Round 13 with exact `\n\n` paragraph separation.
//! 4. **Read-only 2,000-row CSV computation + new file creation** (Rounds 15–18, S2):
//!    Aggregates `sales.csv` (East/West/North/South), leaves `sales.csv` byte-identical,
//!    and creates 4 new report files (`report-<region>.txt`).
//! 5. **Persistence & reload parity**:
//!    Verifies exact SQLite journal counts (`native_attempts == 27`, `message_nodes == 36`,
//!    `cross_session_parent_leak == false`, `reply_checkpoints == 18`, `input_chunks == 11`),
//!    clean `active-turn.json` removal, and zero-resubmit `session/load` replay parity.
//!
//! All execution uses a deterministic local synthetic PTY fixture and temporary workspace
//! with zero live Dot account requests.

use dots_acp::{
    engine::NativeEngine,
    framing::{self, Correlation},
    receipt::{self, Store},
    server::{serve as serve_v1, Options as V1Options},
    state::State,
    transport::NativeTransport,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::Path,
    process::Command,
    sync::Arc,
    thread,
    time::Duration,
};

const DIRECT_WORK: &str = "Do the work yourself in Dots, including local file edits. Do not start ChatGPT or Codex tasks. If blocked, stop and explain.";

/// Stateful synthetic Dot CLI fixture that executes the real temp-directory filesystem
/// operations (`rounds.txt` in-place single-line edits, `sales.csv` read-only aggregation
/// and `report-<region>.txt` creation), verifies `DIRECT_WORK` on every submission, tracks
/// per-session `DOTS-SESSION` + `DOTS-PARENT` history, handles correlated `DOTS-ACK` chunking,
/// and emits multi-part `MORE` -> `DOTS-CONTINUE` -> `FINAL` replies with readback support.
const ACCEPTANCE_SYNTHETIC_CLI: &str = r#"#!/usr/bin/env python3
import csv, json, os, re, select, sys, time, tty
from pathlib import Path

if len(sys.argv) >= 3 and sys.argv[1:3] == ["login", "status"]:
    print("Logged in using ChatGPT")
    sys.exit(0)
if len(sys.argv) >= 2 and sys.argv[1] == "--version":
    print("codex-cli 0.180.0-acceptance-fixture")
    sys.exit(0)

tty.setraw(0)
DIRECT_WORK = "Do the work yourself in Dots, including local file edits. Do not start ChatGPT or Codex tasks. If blocked, stop and explain."
STATE_PATH = Path(os.getcwd()) / "synthetic_dot_state.json"
LOG_PATH = Path(os.getcwd()) / "synthetic_captures.jsonl"

def load_state():
    if STATE_PATH.exists():
        return json.loads(STATE_PATH.read_text(encoding="utf-8"))
    return {
        "pending_readback": False,
        "last_more_rows": [],
        "chunks": {},
        "sessions": {},
        "multipart": {},
    }

def save_state(st):
    STATE_PATH.write_text(json.dumps(st, ensure_ascii=False), encoding="utf-8")

def show(text):
    os.write(1, b"\x1b[2J\x1b[H" + text.encode("utf-8", "replace"))

def recv_until(end, timeout_s=12.0):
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
    return bytes(buf)

def is_frame_packet(text):
    return (
        re.search(r"\[DOTS reply framing:[^\n]+\nR[0-9a-f]{8}\n", text) is not None
        or "[DOTS-CONTINUE" in text
        or "[DOTS-INPUT-CHUNK" in text
    )

coding = "model: fixture\r\ndirectory: .\r\n────────\r\n› Ask Codex to do anything\r\n────────\r\n? for shortcuts"
show(coding)
try:
    assert recv_until(b"/dot", 6.0) == b"/dot"
    show("model: fixture\r\ndirectory: .\r\n› /dot  open your Dot conversation\r\n────────\r\n› /dot\r\n────────")
    assert recv_until(b"\r", 6.0) == b"\r"
except Exception:
    sys.exit(1)

st = load_state()
footer = "Dot · idle · ⌃/ to switch · ⌃c to close"

if st.get("pending_readback"):
    # Read-only transcript verification invoked by adapter before auto-continuation.
    rows = st.get("last_more_rows", [])
    st["pending_readback"] = False
    save_state(st)
    show("\r\n".join(rows) + "\r\n? for shortcuts · " + footer)
    r, _, _ = select.select([0], [], [], 1.2)
    if r:
        data = os.read(0, 4096)
        if b"\x1b[200~" in data or b"\r" in data:
            (Path(os.getcwd()) / "unexpected_readback_submit.txt").write_text(repr(data))
    sys.exit(0)

empty_editor = "────────\r\n› Ask Codex to do anything\r\n────────\r\n? for shortcuts · " + footer
show(empty_editor)

while True:
    try:
        p1 = recv_until(b"\x1b[201~", 10.0)
        t1 = p1[6:-6].decode("utf-8", "replace")
        packets = [t1]
        prefix = ""
        if not is_frame_packet(t1):
            prefix = f"[Pasted Content {len(t1)} chars]" if len(t1) > 1000 else t1.replace("\n", "\r\n")
            show(prefix + "\r\n" + footer)
            p2 = recv_until(b"\x1b[201~", 10.0)
            t2 = p2[6:-6].decode("utf-8", "replace")
            packets.append(t2)
            frame_text = t2
        else:
            frame_text = t1

        evidence = (prefix + "\r\n" if prefix else "") + frame_text.replace("\n", "\r\n")
        show(evidence + "\r\n" + footer)
        assert recv_until(b"\r", 6.0) == b"\r"
    except Exception:
        sys.exit(1)

    full_text = "".join(packets)
    head_m = re.search(r"(?:^|\n)(R[0-9a-f]{8})\n", frame_text)
    tail_m = re.search(r"(?:^|\n)(END[0-9a-f]{6})(?:\n|\]|$)", frame_text)
    sid_m = re.search(r"(?:^|\n)DOTS-SESSION ([0-9a-f]{32})(?:\n|$)", frame_text)
    node_m = re.search(r"(?:^|\n)DOTS-NODE (N[0-9a-f]{8})(?:\n|$)", frame_text)
    reply_node_m = re.search(r"(?:^|\n)DOTS-REPLY-NODE (N[0-9a-f]{8})(?:\n|$)", frame_text)
    parent_m = re.search(r"(?:^|\n)DOTS-PARENT (ROOT|N[0-9a-f]{8})(?:\n|$)", frame_text)
    resume_m = re.search(r"(?:^|\n)DOTS-RESUME-PART (\d+)(?:\n|$)", frame_text)
    chunk_m = re.search(r"(?:^|\n)DOTS-INPUT-CHUNK ([A-Za-z0-9_-]+) (\d+)/(\d+)(?:\n|$)", frame_text)

    head = head_m.group(1)
    tail = tail_m.group(1)
    sid = sid_m.group(1)
    node = node_m.group(1) if node_m else None
    reply_node = reply_node_m.group(1) if reply_node_m else None
    parent = parent_m.group(1) if parent_m else None
    resume_part = int(resume_m.group(1)) if resume_m else None
    has_direct_work = DIRECT_WORK in full_text

    # Strip native framing envelope to isolate the user body.
    if "\n\n[DOTS reply framing:" in full_text:
        user_body = full_text.rsplit("\n\n[DOTS reply framing:", 1)[0]
    elif "[DOTS-CONTINUE" in full_text:
        user_body = ""
    else:
        user_body = packets[0] if len(packets) >= 2 else full_text

    with LOG_PATH.open("a", encoding="utf-8") as f:
        f.write(json.dumps({
            "head": head,
            "tail": tail,
            "session": sid,
            "node": node,
            "reply_node": reply_node,
            "parent": parent,
            "resume_part": resume_part,
            "chunk": {"group": chunk_m.group(1), "index": int(chunk_m.group(2)), "total": int(chunk_m.group(3))} if chunk_m else None,
            "has_direct_work": has_direct_work,
            "body_len": len(user_body),
        }) + "\n")

    assert has_direct_work, f"Missing mandatory DIRECT_WORK instruction in native frame: {full_text[-300:]}"

    # 1. Handle intermediate chunk ACK on the same live PTY session
    if chunk_m is not None:
        grp, c_idx, c_tot = chunk_m.group(1), int(chunk_m.group(2)), int(chunk_m.group(3))
        buf = st["chunks"].setdefault(grp, {})
        piece = user_body.split("\n\n[DOTS-INPUT-CHUNK", 1)[0]
        buf[str(c_idx)] = piece
        save_state(st)
        if c_idx < c_tot:
            ack_rows = [head, f"DOTS-SESSION {sid}", "DOTS-PART 1 FINAL", f"DOTS-ACK {grp} {c_idx}/{c_tot}", tail]
            show("\r\n".join(ack_rows) + "\r\n" + empty_editor)
            continue
        user_body = "".join(buf[str(k)] for k in range(1, c_tot + 1))
    break

def emit_frame(part_index, is_final, body_text):
    status_tok = "FINAL" if is_final else "MORE"
    rows = [head, f"DOTS-SESSION {sid}", f"DOTS-PART {part_index} {status_tok}"]
    rows.extend(body_text.split("\n"))
    rows.append(tail)
    if not is_final:
        st["pending_readback"] = True
        st["last_more_rows"] = rows
    save_state(st)
    show("\r\n".join(rows) + "\r\n? for shortcuts · " + footer)
    time.sleep(1.0 if is_final else 7.0)
    sys.exit(0)

# 2. Handle automatic continuation round (Round 13 sections 2 & 3)
if resume_part is not None:
    mp = st["multipart"][sid]
    sec_text = mp[resume_part - 1]
    is_final = (resume_part == len(mp))
    if is_final:
        sess = st["sessions"].setdefault(sid, {"edits": {}, "last_reply_node": None})
        sess["last_reply_node"] = reply_node
    emit_frame(resume_part, is_final, sec_text)

# Verify session-scoped parent link consistency
sess = st["sessions"].setdefault(sid, {"edits": {}, "last_reply_node": None})
if sess["last_reply_node"] is None:
    assert parent == "ROOT", f"Expected ROOT parent for first turn of {sid}, got {parent}"
else:
    assert parent == sess["last_reply_node"], f"Parent mismatch for {sid}: expected {sess['last_reply_node']}, got {parent}"

# 3. Category 1: In-place single-line edit on rounds.txt
m_edit = re.search(r"測試檔 (\S+rounds\.txt).*將 (\d{2})\|pending\|", user_body)
if m_edit:
    target = Path(m_edit.group(1))
    row_no = m_edit.group(2)
    raw = target.read_text(encoding="utf-8")
    updated = raw.replace(f"{row_no}|pending|", f"{row_no}|ok|", 1)
    assert updated != raw, f"Row {row_no}|pending| not found in {target}"
    target.write_text(updated, encoding="utf-8")
    reread = target.read_text(encoding="utf-8")
    line = next(l for l in reread.splitlines() if l.startswith(f"{row_no}|ok|"))
    proof = line.split("|")[2]
    sess["edits"][row_no] = proof
    sess["last_reply_node"] = reply_node
    emit_frame(1, True, line)

# 4. Category 2: Cross-turn recall within same logical session
if "唔使再讀檔" in user_body:
    wanted_rows = list(dict.fromkeys(re.findall(r"(\d{2})", user_body)))
    recalled = "|".join(sess["edits"][r] for r in wanted_rows)
    sess["last_reply_node"] = reply_node
    emit_frame(1, True, recalled)

# 5. Category 3: Heavy long chunked input (normal or 3-section auto-continue)
if "Send this one answer in THREE separate replies" in user_body:
    stamps = re.findall(r"(?m)^STAMP=([A-Z0-9]+)$", user_body)
    assert len(stamps) == 9, f"Expected 9 stamps, got {len(stamps)}"
    secs = ["/".join(stamps[0:3]), "/".join(stamps[3:6]), "/".join(stamps[6:9])]
    st["multipart"][sid] = secs
    emit_frame(1, False, secs[0])

if "STAMP=" in user_body:
    stamps = re.findall(r"(?m)^STAMP=([A-Z0-9]+)$", user_body)
    sess["last_reply_node"] = reply_node
    emit_frame(1, True, "|".join(stamps))

# 6. Category 4: Read-only 2,000-row CSV compute + new report file creation
m_csv = re.search(r"本機檔案 (\S+sales\.csv).*region 等於 (East|West|North|South).*新檔案 (\S+report-\w+\.txt)", user_body)
if m_csv:
    csv_path = Path(m_csv.group(1))
    region = m_csv.group(2)
    out_path = Path(m_csv.group(3))
    rows_cnt = 0
    qty_sum = 0
    cents_sum = 0
    with csv_path.open("r", encoding="utf-8", newline="") as f:
        for row in csv.DictReader(f):
            if row["region"] == region:
                rows_cnt += 1
                q = int(row["quantity"])
                c = int(row["unit_cents"])
                qty_sum += q
                cents_sum += q * c
    ans = f"{region}|{rows_cnt}|{qty_sum}|{cents_sum}"
    out_path.write_text(ans + "\n", encoding="utf-8")
    sess["last_reply_node"] = reply_node
    emit_frame(1, True, ans)

raise RuntimeError(f"Unrecognized acceptance prompt: {user_body[:120]}")
"#;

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

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

struct AcpV1Client {
    out: UnixStream,
    reader: BufReader<UnixStream>,
    worker: Option<thread::JoinHandle<()>>,
}

impl AcpV1Client {
    fn start(engine: NativeEngine) -> Self {
        let (a, b) = UnixStream::pair().unwrap();
        a.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let reader = BufReader::new(a.try_clone().unwrap());
        let worker = thread::spawn(move || {
            let _ = serve_v1(
                BufReader::new(b.try_clone().unwrap()),
                b,
                Arc::new(engine),
                V1Options {
                    logical: true,
                    t3_compat: false,
                },
            );
        });
        let mut client = Self {
            out: a,
            reader,
            worker: Some(worker),
        };
        let init = client.call(
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
        );
        assert_eq!(init.last().unwrap()["result"]["protocolVersion"], 1);
        client
    }

    fn call(&mut self, req: Value) -> Vec<Value> {
        let target_id = req.get("id").cloned();
        writeln!(self.out, "{req}").unwrap();
        self.out.flush().unwrap();
        let mut out = Vec::new();
        loop {
            let mut line = String::new();
            let n = self.reader.read_line(&mut line).expect("v1 read timeout");
            assert!(n > 0, "v1 server closed early");
            let v: Value = serde_json::from_str(&line).unwrap();
            let done = target_id.is_some() && v.get("id") == target_id.as_ref();
            out.push(v);
            if done {
                return out;
            }
        }
    }

    fn new_session(&mut self, id: u64, cwd: &Path) -> String {
        self.call(json!({"jsonrpc":"2.0","id":id,"method":"session/new","params":{"cwd":cwd,"mcpServers":[]}}))
            .pop()
            .unwrap()["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn prompt(&mut self, id: u64, sid: &str, text: &str) -> (String, Vec<Value>) {
        let events = self.call(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": {"sessionId": sid, "prompt": [{"type": "text", "text": text}]}
        }));
        let last = events.last().unwrap();
        assert_eq!(
            last["result"]["stopReason"], "end_turn",
            "prompt id={id} did not end cleanly: {last}"
        );
        let chunks: Vec<Value> = events
            .iter()
            .filter_map(|m| {
                let u = m.get("params")?.get("update")?;
                (u["sessionUpdate"] == "agent_message_chunk").then(|| u.clone())
            })
            .collect();
        let body: String = chunks
            .iter()
            .map(|u| u["content"]["text"].as_str().unwrap())
            .collect();
        assert!(
            !body.contains(DIRECT_WORK),
            "DIRECT_WORK leaked into client-visible reply"
        );
        (body, chunks)
    }

    fn load_session(&mut self, id: u64, sid: &str, cwd: &Path) -> Vec<Value> {
        let events = self.call(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/load",
            "params": {"sessionId": sid, "cwd": cwd, "mcpServers": []}
        }));
        assert!(events.last().unwrap()["result"].is_object(), "{events:?}");
        events
            .into_iter()
            .filter_map(|m| m.get("params")?.get("update").cloned())
            .collect()
    }

    fn close(mut self) {
        let _ = self.out.shutdown(std::net::Shutdown::Both);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

fn make_engine(cli: &Path, state: &State, db_placeholder: &Path) -> NativeEngine {
    NativeEngine {
        store: Store {
            database: db_placeholder.to_path_buf(),
            state: state.clone(),
            provider: receipt::DEFAULT_PROVIDER.into(),
        },
        transport: NativeTransport {
            cli: cli.to_path_buf(),
            state: state.clone(),
            isolated_profile: None,
        },
        auth: None,
        t3_compat: false,
    }
}

fn build_long_log(
    round_no: usize,
    target_chars: usize,
    markers: &[String],
    with_emoji: bool,
) -> String {
    let mut out = format!(
        "STD-ACC-{round_no:02}. 系統監測紀錄。請讀完以下全部內容，淨係按原出現次序覆我全部 {} 個 STAMP 值，用單一個 | 連接、唔好加空格。\n",
        markers.len()
    );
    let em = if with_emoji { "🌐" } else { "" };
    let sample_len = 110usize;
    let total_rows = (target_chars.saturating_sub(out.len()) / sample_len).max(markers.len() * 10);
    let mut pos = HashMap::new();
    for (i, m) in markers.iter().enumerate() {
        pos.insert(i * total_rows / markers.len(), m.as_str());
    }
    for r in 0..total_rows {
        if let Some(m) = pos.get(&r) {
            out.push_str(&format!("STAMP={m}\n"));
        }
        out.push_str(&format!(
            "STN-{:04} | zone={} | 模擬監測節點・正常資料 | state=穩定OK{em} | batch={round_no} | payload={}\n",
            r + 1,
            (r % 9) + 1,
            ".".repeat(48)
        ));
    }
    out
}

fn build_multipart_table(markers: &[String; 9]) -> String {
    let pad = ".".repeat(170);
    let mut out = String::new();
    for sec in 0..3 {
        let ms = &markers[sec * 3..(sec + 1) * 3];
        out.push_str(&format!(
            "### Synthetic monitoring table · section {} · 測試資料\n",
            sec + 1
        ));
        for k in 0..106 {
            if k == 0 {
                out.push_str(&format!("STAMP={}\n", ms[0]));
            } else if k == 52 {
                out.push_str(&format!("STAMP={}\n", ms[1]));
            } else if k == 105 {
                out.push_str(&format!("STAMP={}\n", ms[2]));
            }
            out.push_str(&format!(
                "ZH-{}-{:03} | 南灣 | stable {pad}\n",
                sec + 1,
                k + 1
            ));
        }
    }
    out.push_str(
        "End of monitoring table. One temporary text exercise. Rows with a STAMP line identify a sample. \
         Read the three STAMP values from each of sections 1, 2, 3 of this joined table. \
         For EACH section the exact body is its three six-character STAMP values in source order joined by slashes (/), no spaces, no headings, no explanatory text.\n\
         Send this one answer in THREE separate replies. THIS reply must ONLY give section 1 in one framed DOTS-PART 1 MORE then stop and wait. \
         Upon receiving DOTS-CONTINUE with DOTS-RESUME-PART 2, give ONLY section 2 in one framed DOTS-PART 2 MORE then stop and wait. \
         Upon DOTS-CONTINUE with DOTS-RESUME-PART 3 give ONLY section 3 in one framed DOTS-PART 3 FINAL. Use the new framing markers each time. No other output."
    );
    out
}

fn build_sales_csv(path: &Path) -> HashMap<&'static str, String> {
    let regions = ["East", "West", "North", "South"];
    let mut totals: HashMap<&'static str, (u64, u64, u64)> =
        regions.iter().map(|&r| (r, (0, 0, 0))).collect();
    let mut csv = String::from("id,region,quantity,unit_cents\n");
    let mut seed: u64 = 20261225;
    for i in 1..=2000u64 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let reg = regions[((seed >> 33) as usize) % 4];
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let qty = ((seed >> 33) % 25) + 1;
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let cents = ((seed >> 33) % 1401) + 100;
        csv.push_str(&format!("{i},{reg},{qty},{cents}\n"));
        let entry = totals.get_mut(reg).unwrap();
        entry.0 += 1;
        entry.1 += qty;
        entry.2 += qty * cents;
    }
    fs::write(path, csv).unwrap();
    totals
        .into_iter()
        .map(|(r, (rows, qty, cents))| (r, format!("{r}|{rows}|{qty}|{cents}")))
        .collect()
}

/// Standardized 18-round / 27-submission / 4-category release acceptance gate.
#[test]
fn acceptance_standard_18_round_matrix_and_filesystem_ops() {
    if isolated_case() {
        return;
    }
    std::env::set_var("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS", "2");
    std::env::set_var("DOTS_ACP_INPUT_CHUNK_CHARS", "22400");
    std::env::set_var("DOTS_ACP_IDLE_TIMEOUT_S", "5");

    let root = tempfile::tempdir().unwrap();
    let work_dir = root.path().join("workspace");
    fs::create_dir_all(&work_dir).unwrap();
    fs::set_permissions(&work_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let state = State::open(root.path().join("state")).unwrap();
    let cli = root.path().join("synthetic-dot-cli");
    fs::write(&cli, ACCEPTANCE_SYNTHETIC_CLI).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let unused_t3_db = root.path().join("unused-t3.sqlite");

    // Prepare Category 1/2 fixture: rounds.txt with 6 hidden proof tokens.
    let proofs = [
        "A1B2C3D4E5F6",
        "112233AABBCC",
        "9F8E7D6C5B4A",
        "DEAD1234BEEF",
        "CAFE5678BABE",
        "012345FEDCBA",
    ];
    let rounds_file = work_dir.join("rounds.txt");
    let mut initial_rounds = String::new();
    for (i, proof) in proofs.iter().enumerate() {
        initial_rounds.push_str(&format!("{:02}|pending|{proof}\n", i + 1));
    }
    fs::write(&rounds_file, &initial_rounds).unwrap();

    // Prepare Category 4 fixture: 2,000-row sales.csv.
    let sales_csv = work_dir.join("sales.csv");
    let sales_expected = build_sales_csv(&sales_csv);
    let sales_sha_before = sha256_hex(&fs::read(&sales_csv).unwrap());

    let mut client = AcpV1Client::start(make_engine(&cli, &state, &unused_t3_db));
    let s1 = client.new_session(2, &work_dir);
    let s2 = client.new_session(3, &work_dir);
    let mut rpc_id = 10u64;
    let mut s1_prompts = Vec::new();
    let mut s2_prompts = Vec::new();

    // --- Category 1: 6 interleaved in-place single-line file edits (S1 <-> S2) ---
    for (idx, proof) in proofs.iter().enumerate() {
        let rno = idx + 1;
        let sid = if rno % 2 == 1 { &s1 } else { &s2 };
        let before = fs::read_to_string(&rounds_file).unwrap();
        let expected_file =
            before.replacen(&format!("{rno:02}|pending|"), &format!("{rno:02}|ok|"), 1);
        let want_line = format!("{rno:02}|ok|{proof}");
        let prompt = format!(
            "請直接修改我部 Mac 嘅測試檔 {}，淨係將 {rno:02}|pending| 開頭嗰一行入面嘅 pending 改成 ok，其餘所有行同換行原樣保留。改完儲存並重讀檔案，淨係覆我改好後嗰一整行（{rno:02}|ok|...），唔好加其他說明。",
            rounds_file.display()
        );
        assert!(
            !prompt.contains(proof)
                && !prompt.contains("Codex")
                && !prompt.contains("ChatGPT")
                && !prompt.contains("自己"),
            "Category 1 user prompt must not contain hidden proof or manual anti-delegation hint"
        );
        if rno % 2 == 1 {
            s1_prompts.push(prompt.clone());
        } else {
            s2_prompts.push(prompt.clone());
        }
        let (reply, _) = client.prompt(rpc_id, sid, &prompt);
        rpc_id += 1;
        assert_eq!(reply.trim(), want_line);
        assert_eq!(
            fs::read_to_string(&rounds_file).unwrap(),
            expected_file,
            "Round {rno}: in-place file edit must modify only the requested line byte-for-byte"
        );
    }
    let rounds_sha_after_edits = sha256_hex(&fs::read(&rounds_file).unwrap());

    // --- Category 2: 4 interleaved cross-turn recall turns (S1 <-> S2) ---
    let recall_cases: [(&str, &str, String); 4] = [
        (
            &s1,
            "唔使再讀檔，請根據我哋呢個對話前面你改第 01 行時覆過嘅結果，淨係覆我第 01 行嘅驗證碼。",
            proofs[0].to_string(),
        ),
        (
            &s2,
            "唔使再讀檔，請根據我哋呢個對話前面你改第 02 行時覆過嘅結果，淨係覆我第 02 行嘅驗證碼。",
            proofs[1].to_string(),
        ),
        (
            &s1,
            "唔使再讀檔，請按次序覆我喺呢個對話改過嘅第 01、03、05 行驗證碼，用單一個 | 連接。",
            format!("{}|{}|{}", proofs[0], proofs[2], proofs[4]),
        ),
        (
            &s2,
            "唔使再讀檔，請按次序覆我喺呢個對話改過嘅第 02、04、06 行驗證碼，用單一個 | 連接。",
            format!("{}|{}|{}", proofs[1], proofs[3], proofs[5]),
        ),
    ];
    for (sid, q, want) in recall_cases {
        if sid == s1 {
            s1_prompts.push(q.to_string());
        } else {
            s2_prompts.push(q.to_string());
        }
        let (reply, _) = client.prompt(rpc_id, sid, q);
        rpc_id += 1;
        assert_eq!(reply.trim(), want);
    }
    assert_eq!(
        sha256_hex(&fs::read(&rounds_file).unwrap()),
        rounds_sha_after_edits,
        "Category 2 recall turns must not modify rounds.txt"
    );

    // --- Category 3: 4 heavy chunked long inputs + 2-round auto-continuation (S1) ---
    let m11: Vec<String> = ["AA11BB22", "CC33DD44", "EE55FF66", "77889900"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let p11 = build_long_log(11, 32_000, &m11, false);
    s1_prompts.push(p11.clone());
    let (r11, _) = client.prompt(rpc_id, &s1, &p11);
    rpc_id += 1;
    assert_eq!(r11.trim(), m11.join("|"));

    let m12: Vec<String> = [
        "10AA20BB", "30CC40DD", "50EE60FF", "70AA80BB", "90CC00DD", "11EE22FF",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    let p12 = build_long_log(12, 50_000, &m12, true);
    s1_prompts.push(p12.clone());
    let (r12, _) = client.prompt(rpc_id, &s1, &p12);
    rpc_id += 1;
    assert_eq!(r12.trim(), m12.join("|"));

    // Round 13: ~62.7k chars -> 3 input chunks + 2 auto-continue rounds = 5 native submits!
    let m13: [String; 9] = [
        "BCD443".into(),
        "7DF5EF".into(),
        "074BF0".into(),
        "75FE40".into(),
        "381997".into(),
        "5D2ADC".into(),
        "E4C1D7".into(),
        "ACC6A7".into(),
        "12DD4F".into(),
    ];
    let p13 = build_multipart_table(&m13);
    let want_r13 = format!(
        "{}/{}/{}\n\n{}/{}/{}\n\n{}/{}/{}",
        m13[0], m13[1], m13[2], m13[3], m13[4], m13[5], m13[6], m13[7], m13[8]
    );
    s1_prompts.push(p13.clone());
    let (r13, r13_chunks) = client.prompt(rpc_id, &s1, &p13);
    rpc_id += 1;
    assert_eq!(
        r13, want_r13,
        "Round 13 must preserve exact \\n\\n paragraph breaks across 2 auto-continuations"
    );
    assert_eq!(r13_chunks.len(), 3, "Round 13 must stream 3 reply chunks");
    let r13_node = r13_chunks[0]["_meta"]["dotsCli"]["nodeId"]
        .as_str()
        .expect("Round 13 nodeId")
        .to_owned();
    let r13_parent = r13_chunks[0]["_meta"]["dotsCli"]["parentNodeId"]
        .as_str()
        .expect("Round 13 parentNodeId")
        .to_owned();
    for ch in &r13_chunks {
        assert_eq!(ch["_meta"]["dotsCli"]["nodeId"], json!(r13_node));
        assert_eq!(ch["_meta"]["dotsCli"]["parentNodeId"], json!(r13_parent));
    }

    let m14: Vec<String> = ["A100B200", "C300D400", "E500F600", "77008800"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let p14 = build_long_log(14, 48_000, &m14, true);
    s1_prompts.push(p14.clone());
    let (r14, _) = client.prompt(rpc_id, &s1, &p14);
    rpc_id += 1;
    assert_eq!(r14.trim(), m14.join("|"));

    // --- Category 4: 4 read-only 2,000-row CSV compute + new report file creation turns (S2) ---
    for region in ["East", "West", "North", "South"] {
        let report_file = work_dir.join(format!("report-{}.txt", region.to_lowercase()));
        let want = &sales_expected[region];
        let prompt = format!(
            "請直接讀取本機檔案 {}（CSV 欄位為 id,region,quantity,unit_cents），計算 region 等於 {region} 嘅總行數、quantity 總和、以及 sum(quantity * unit_cents) 總分。唔好改動 {}。將結果按格式 {region}|<rows>|<quantity>|<cents>（尾隨一個換行）寫入新檔案 {}，完成後淨係覆我呢一行結果。",
            sales_csv.display(),
            sales_csv.display(),
            report_file.display()
        );
        s2_prompts.push(prompt.clone());
        let (reply, _) = client.prompt(rpc_id, &s2, &prompt);
        rpc_id += 1;
        assert_eq!(reply.trim(), want);
        assert_eq!(
            fs::read_to_string(&report_file).unwrap(),
            format!("{want}\n"),
            "Category 4 new report file {report_file:?} must match ground truth verbatim"
        );
    }
    assert_eq!(
        sha256_hex(&fs::read(&sales_csv).unwrap()),
        sales_sha_before,
        "Source sales.csv must remain byte-identical (read-only)"
    );

    client.close();

    // --- Verify SQLite journal invariants & zero cross-session parent leakage ---
    assert!(
        !state.root.join("active-turn.json").exists(),
        "active-turn.json must be cleared after completion"
    );
    assert!(
        !work_dir.join("unexpected_readback_submit.txt").exists(),
        "readback before auto-continuation must never submit a prompt"
    );

    let db =
        Connection::open_with_flags(state.journal(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let native_attempts: i64 = db
        .query_row("SELECT COUNT(*) FROM native_attempts", [], |r| r.get(0))
        .unwrap();
    let total_nodes: i64 = db
        .query_row("SELECT COUNT(*) FROM message_nodes", [], |r| r.get(0))
        .unwrap();
    let completed_ckpts: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM reply_checkpoints WHERE status='completed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let total_chunks: i64 = db
        .query_row("SELECT COUNT(*) FROM input_chunks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        native_attempts, 27,
        "18-round acceptance matrix must execute exactly 27 native submissions"
    );
    assert_eq!(total_nodes, 36, "18 rounds x (user + agent) = 36 nodes");
    assert_eq!(
        completed_ckpts, 18,
        "all 18 reply checkpoints must be completed"
    );
    assert_eq!(
        total_chunks, 11,
        "4 long rounds must record 11 input chunks"
    );

    let mut stmt = db
        .prepare("SELECT session_id, node_id, parent_node_id FROM message_nodes")
        .unwrap();
    let mut s1_ids = HashSet::new();
    let mut s2_ids = HashSet::new();
    let mut rows = Vec::new();
    for r in stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .unwrap()
    {
        let (sid, nid, pid) = r.unwrap();
        if sid == s1 {
            s1_ids.insert(nid.clone());
        } else if sid == s2 {
            s2_ids.insert(nid.clone());
        }
        rows.push((sid, nid, pid));
    }
    assert_eq!(s1_ids.len(), 18);
    assert_eq!(s2_ids.len(), 18);
    for (sid, _, pid) in &rows {
        if let Some(parent) = pid {
            if sid == &s1 {
                assert!(!s2_ids.contains(parent), "cross-session parent leak S2->S1");
            } else {
                assert!(!s1_ids.contains(parent), "cross-session parent leak S1->S2");
            }
        }
    }

    // Verify every single captured native submission carried DIRECT_WORK.
    let captures: Vec<Value> = fs::read_to_string(work_dir.join("synthetic_captures.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(captures.len(), 27);
    assert!(
        captures.iter().all(|c| c["has_direct_work"] == true),
        "every native submission (normal, chunk, continuation) must carry DIRECT_WORK"
    );

    // --- Verify fresh server session/load replay parity & zero resubmission ---
    let mut reload_client = AcpV1Client::start(make_engine(&cli, &state, &unused_t3_db));
    let s1_replay = reload_client.load_session(2, &s1, &work_dir);
    let s2_replay = reload_client.load_session(3, &s2, &work_dir);
    reload_client.close();

    assert!(
        !serde_json::to_string(&s1_replay)
            .unwrap()
            .contains(DIRECT_WORK),
        "DIRECT_WORK must never appear in S1 session/load replay"
    );
    assert!(
        !serde_json::to_string(&s2_replay)
            .unwrap()
            .contains(DIRECT_WORK),
        "DIRECT_WORK must never appear in S2 session/load replay"
    );
    let replayed_s1_users: Vec<&str> = s1_replay
        .iter()
        .filter(|u| u["sessionUpdate"] == "user_message_chunk")
        .map(|u| u["content"]["text"].as_str().unwrap())
        .collect();
    let replayed_s2_users: Vec<&str> = s2_replay
        .iter()
        .filter(|u| u["sessionUpdate"] == "user_message_chunk")
        .map(|u| u["content"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(replayed_s1_users, s1_prompts);
    assert_eq!(replayed_s2_users, s2_prompts);

    // Round 13's 3-part continued reply replays with exact paragraph breaks and node metadata.
    let replayed_r13: String = s1_replay
        .iter()
        .filter(|u| {
            u["sessionUpdate"] == "agent_message_chunk"
                && u["_meta"]["dotsCli"]["nodeId"] == json!(r13_node)
        })
        .map(|u| u["content"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(replayed_r13, want_r13);

    // Reloading both sessions must trigger zero new native submissions.
    let attempts_after_reload: i64 = db
        .query_row("SELECT COUNT(*) FROM native_attempts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(attempts_after_reload, 27);
}

/// Negative & contract guardrail for the release acceptance standard:
/// ensures every native framing variant carries DIRECT_WORK and cross-session replies are rejected.
#[test]
fn acceptance_standard_enforces_direct_work_and_session_isolation_invariants() {
    let c = Correlation::new("R12345678", "END123456").unwrap();
    let prev = Correlation::new("R87654321", "END654321").unwrap();
    let s1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let s2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    for frame in [
        framing::reply_frame(&c, None, false, None).unwrap(),
        framing::reply_frame(&c, Some(s1), false, None).unwrap(),
        framing::reply_frame(&c, Some(s1), true, Some(&prev)).unwrap(),
    ] {
        assert!(
            frame.contains(DIRECT_WORK),
            "framing variant missing DIRECT_WORK: {frame}"
        );
    }

    let wrong_session_reply =
        format!("R12345678\nDOTS-SESSION {s2}\nDOTS-PART 1 FINAL\nleaked\nEND123456");
    assert!(
        framing::parts(wrong_session_reply.lines(), &c, Some(s1)).is_empty(),
        "cross-session reply must be rejected"
    );
}
