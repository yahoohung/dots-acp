//! One immutable logical root owns a sequence of physical submissions.
//! Only the latest correlation is eligible for new native evidence.
use super::*;
use crate::continuity::{digest, NodePair};
use rusqlite::TransactionBehavior;

pub(super) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS message_nodes(
 seq INTEGER PRIMARY KEY,node_id TEXT NOT NULL UNIQUE,session_id TEXT NOT NULL,
 parent_node_id TEXT,run_id TEXT NOT NULL,role TEXT NOT NULL,kind TEXT NOT NULL,
 status TEXT NOT NULL,steered_from_node_id TEXT,created INTEGER NOT NULL,
 profile TEXT NOT NULL DEFAULT '',UNIQUE(run_id,role));
CREATE INDEX IF NOT EXISTS session_head ON message_nodes(session_id,profile,role,status,seq DESC);
CREATE TABLE IF NOT EXISTS reply_checkpoints(
 root_run_id TEXT PRIMARY KEY,latest_run_id TEXT NOT NULL,session_id TEXT NOT NULL,node_id TEXT NOT NULL,
 last_part INTEGER NOT NULL,total_bytes INTEGER NOT NULL,tail_sha256 TEXT NOT NULL,tail_anchor TEXT NOT NULL,
 continuation_round INTEGER NOT NULL,status TEXT NOT NULL,updated INTEGER NOT NULL,byte_limit INTEGER);
CREATE INDEX IF NOT EXISTS checkpoint_session ON reply_checkpoints(session_id,status);
CREATE TABLE IF NOT EXISTS native_attempts(
 id TEXT PRIMARY KEY,root_run_id TEXT NOT NULL,head TEXT NOT NULL,tail TEXT NOT NULL,
 start_part INTEGER NOT NULL,number_offset INTEGER,kind TEXT NOT NULL,stage INTEGER,
 state TEXT NOT NULL,created INTEGER NOT NULL, UNIQUE(head,tail));
CREATE INDEX IF NOT EXISTS attempt_root ON native_attempts(root_run_id);
CREATE TABLE IF NOT EXISTS input_groups(
 group_id TEXT PRIMARY KEY,run_id TEXT NOT NULL UNIQUE,body TEXT NOT NULL,images BLOB NOT NULL,
 digest TEXT NOT NULL,owner TEXT,chunk_limit INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS input_chunks(
 group_id TEXT NOT NULL,session_id TEXT NOT NULL,node_id TEXT NOT NULL,chunk_index INTEGER NOT NULL,
 total_chunks INTEGER NOT NULL,sha256 TEXT NOT NULL,state TEXT NOT NULL,updated INTEGER NOT NULL,
 UNIQUE(group_id,chunk_index));
CREATE INDEX IF NOT EXISTS chunk_node ON input_chunks(node_id);
"#;

pub(super) fn cleanup(tx: &Connection, cutoff: i64) -> Result<(), Failure> {
    tx.execute("DELETE FROM input_chunks WHERE updated<? AND NOT EXISTS(
       SELECT 1 FROM input_groups g JOIN receipts r ON r.run_id=g.run_id WHERE g.group_id=input_chunks.group_id)",[cutoff]).map_err(err)?;
    for (table, column) in [
        ("native_attempts", "root_run_id"),
        ("input_groups", "run_id"),
        ("reply_checkpoints", "root_run_id"),
    ] {
        tx.execute(
            &format!("DELETE FROM {table} WHERE {column} NOT IN (SELECT run_id FROM receipts)"),
            [],
        )
        .map_err(err)?;
    }
    tx.execute("DELETE FROM message_nodes WHERE created<? AND run_id NOT IN (SELECT run_id FROM receipts)
        AND seq NOT IN (SELECT MAX(seq) FROM message_nodes WHERE role='agent' AND status='confirmed' GROUP BY session_id,profile)",[cutoff]).map_err(err)?;
    Ok(())
}

pub(crate) fn attach(
    receipt: &Receipt,
    provided: Option<&NodePair>,
    profile: &str,
) -> Result<NodePair, Failure> {
    let session = receipt.session.as_ref().ok_or("Missing logical session.")?;
    let mut db = journal_db(&receipt.journal)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(err)?;
    let parent=tx.query_row("SELECT node_id FROM message_nodes WHERE session_id=? AND profile=? AND role='agent' AND status='confirmed' ORDER BY seq DESC LIMIT 1",params![session,profile],|r|r.get::<_,String>(0)).optional().map_err(err)?;
    let nodes = if let Some(provided) = provided {
        provided.clone()
    } else {
        NodePair::fresh(
            &tx,
            parent,
            "SELECT EXISTS(SELECT 1 FROM message_nodes WHERE node_id=?1)",
        )
        .map_err(err)?
    };
    let mut steer_from = None;
    for prior in &receipt.lineage {
        steer_from = tx
            .query_row(
                "SELECT n.node_id FROM message_nodes n JOIN receipts r ON r.run_id=n.run_id
            WHERE n.session_id=? AND n.profile=? AND r.head=? AND r.tail=? AND n.role='user'
              AND n.status IN ('uncertain','dispatched','paused_more')",
                params![session, profile, prior.head, prior.tail],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(err)?;
        if steer_from.is_some() {
            break;
        }
    }
    let kind = if steer_from.is_some() {
        "steer"
    } else {
        "turn"
    };
    for (role, id, parent) in [
        ("user", &nodes.user, nodes.parent.as_deref()),
        ("agent", &nodes.reply, Some(nodes.user.as_str())),
    ] {
        // A tool envelope is internal to this very same logical turn.
        let inserted=tx.execute("INSERT INTO message_nodes(node_id,session_id,parent_node_id,run_id,role,kind,status,steered_from_node_id,created,profile)
            VALUES(?,?,?,?,?,?,'reserved',?,?,?)
            ON CONFLICT(node_id) DO UPDATE SET run_id=excluded.run_id,status='reserved',created=excluded.created
             WHERE message_nodes.status='tool' AND message_nodes.session_id=excluded.session_id AND message_nodes.profile=excluded.profile
             AND message_nodes.role=excluded.role AND message_nodes.parent_node_id IS excluded.parent_node_id",
            params![id,session,parent,receipt.run,role,kind,if role=="user"{steer_from.as_ref()}else{None},now(),profile]).map_err(err)?;
        if inserted != 1 {
            return Err("Node identifier collision. Nothing was sent.".into());
        }
    }
    tx.execute("INSERT INTO reply_checkpoints(root_run_id,latest_run_id,session_id,node_id,last_part,total_bytes,tail_sha256,tail_anchor,continuation_round,status,updated)
        VALUES(?1,?1,?2,?3,0,0,'','',0,'reserved',?4)",params![receipt.run,session,nodes.reply,now()]).map_err(err)?;
    tx.commit().map_err(err)?;
    Ok(nodes)
}

#[derive(Debug, Clone)]
pub(crate) struct Checkpoint {
    pub run: String,
    pub nodes: NodePair,
    pub correlation: Correlation,
    pub last: u16,
    pub start: u16,
    pub offset: Option<u16>,
    pub anchor: String,
    pub status: String,
    pub blocked_at: Option<usize>,
    pub stage: Option<usize>,
    pub kind: String,
    pub attempt: String,
}
impl Checkpoint {
    pub fn wire_nodes(&self) -> NodePair {
        let mut nodes = self.nodes.clone();
        if self.kind == "continue" {
            nodes.parent = Some(nodes.reply.clone())
        }
        nodes
    }
    pub fn is_input(&self) -> bool {
        self.kind == "input"
    }
}

fn find(
    path: &Path,
    session: &str,
    profile: Option<&str>,
    root: Option<&str>,
    thread: Option<&str>,
) -> Result<Option<Checkpoint>, Failure> {
    if !path.exists() {
        return Ok(None);
    }
    let db = read_db(path)?;
    if !has_table(&db, "reply_checkpoints")? {
        return Ok(None);
    }
    let active = if root.is_none() {
        let dir = path.parent().ok_or("Invalid journal path.")?;
        crate::state::State {
            root: dir.to_owned(),
        }
        .checked_active()
        .map_err(err)?
    } else {
        None
    };
    db.query_row("SELECT c.root_run_id,u.node_id,u.parent_node_id,c.node_id,r.head,r.tail,c.last_part,
        COALESCE(a.start_part,1),a.number_offset,c.tail_anchor,c.status,c.byte_limit,a.stage,COALESCE(a.kind,'turn'),c.latest_run_id
        FROM reply_checkpoints c JOIN receipts r ON r.run_id=c.root_run_id
        JOIN message_nodes u ON u.run_id=r.run_id AND u.role='user' AND u.session_id=c.session_id
        LEFT JOIN native_attempts a ON a.id=c.latest_run_id AND a.root_run_id=c.root_run_id
        WHERE c.session_id=?1 AND (?2 IS NULL OR u.profile=?2) AND (?4 IS NULL OR r.thread_id=?4)
          AND ((?3 IS NOT NULL AND c.root_run_id=?3) OR (?3 IS NULL AND c.status NOT IN ('reserved','cancelled')
             AND (c.updated>=?5 OR (r.head=?6 AND r.tail=?7))))
        ORDER BY u.seq DESC LIMIT 1",params![session,profile,root,thread,now()-RETENTION,active.as_ref().map(|c|&c.head),active.as_ref().map(|c|&c.tail)],|r|Ok(Checkpoint{
            run:r.get(0)?,nodes:NodePair{user:r.get(1)?,parent:r.get(2)?,reply:r.get(3)?},
            correlation:Correlation::new(&r.get::<_,String>(4)?,&r.get::<_,String>(5)?).ok_or(rusqlite::Error::InvalidQuery)?,
            last:r.get(6)?,start:r.get(7)?,offset:r.get(8)?,anchor:r.get(9)?,status:r.get(10)?,
            blocked_at:r.get(11)?,stage:r.get(12)?,kind:r.get(13)?,attempt:r.get(14)?
        })).optional().map_err(err)
}
pub(crate) fn lookup(receipt: &Receipt) -> Result<Option<Checkpoint>, Failure> {
    let Some(session) = receipt.session.as_deref() else {
        return Ok(None);
    };
    find(
        &receipt.journal,
        session,
        None,
        Some(&receipt.run),
        Some(&receipt.thread),
    )
}
pub(crate) fn pending(
    path: &Path,
    session: &str,
    profile: &str,
    thread: Option<&str>,
) -> Result<Option<Checkpoint>, Failure> {
    Ok(
        find(path, session, Some(profile), None, thread)?.filter(|c| {
            !matches!(
                c.status.as_str(),
                "superseded" | "completed" | "tool" | "conflict"
            )
        }),
    )
}

pub(crate) struct Attempt<'a> {
    pub kind: &'a str,
    pub start: u16,
    pub stage: Option<usize>,
    pub command: Option<&'a str>,
}
// On a crash between arming and the submit write the adapter must err on
// the side of retaining uncertainty. The caller rolls back a proven non-write.
pub(crate) fn arm(receipt: &Receipt, attempt: &Attempt<'_>) -> Result<Checkpoint, Failure> {
    let prior = lookup(receipt)?.ok_or("Missing reply checkpoint.")?;
    let c = receipt.correlation.as_ref().ok_or("Missing correlation.")?;
    let mut db = journal_db(&receipt.journal)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(err)?;
    let id = if prior.status == "reserved" {
        receipt.run.clone()
    } else {
        uuid::Uuid::new_v4().simple().to_string()
    };
    if let Some(message) = attempt.command {
        if tx
            .execute("INSERT OR IGNORE INTO sent VALUES(?)", [message])
            .map_err(err)?
            != 1
        {
            return Err("Continuation already attempted.".into());
        }
    }
    tx.execute("INSERT INTO native_attempts(id,root_run_id,head,tail,start_part,kind,stage,state,created) VALUES(?,?,?,?,?,?,?,'armed',?)",
        params![id,receipt.run,c.head,c.tail,attempt.start,attempt.kind,attempt.stage,now()]).map_err(err)?;
    tx.execute(
        "UPDATE receipts SET head=?,tail=? WHERE run_id=?",
        params![c.head, c.tail, receipt.run],
    )
    .map_err(err)?;
    let changed=tx.execute("UPDATE reply_checkpoints SET latest_run_id=?,status='armed',updated=?,byte_limit=NULL,continuation_round=continuation_round+?
        WHERE root_run_id=? AND latest_run_id=? AND status NOT IN ('completed','conflict','superseded')",
        params![id,now(),attempt.kind=="continue",receipt.run,prior.attempt]).map_err(err)?;
    if changed != 1 {
        return Err("Stale continuation. Nothing was sent.".into());
    }
    if let Some(stage) = attempt.stage {
        if tx.execute("UPDATE input_chunks SET state='uncertain',updated=? WHERE node_id=? AND chunk_index=? AND state='pending'",params![now(),prior.nodes.user,stage]).map_err(err)?!=1{
            return Err("Input fragment is no longer pending.".into())
        }
    }
    tx.commit().map_err(err)?;
    Ok(prior)
}
pub(crate) fn disarm(
    receipt: &Receipt,
    attempt: &Attempt<'_>,
    prior: &Checkpoint,
) -> Result<(), Failure> {
    let c = receipt.correlation.as_ref().ok_or("Missing correlation.")?;
    let mut db = journal_db(&receipt.journal)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(err)?;
    if tx.execute("DELETE FROM native_attempts WHERE root_run_id=? AND head=? AND tail=? AND state='armed'",params![receipt.run,c.head,c.tail]).map_err(err)?!=1{return Err("Unknown submission status.".into())}
    tx.execute(
        "UPDATE receipts SET head=?,tail=? WHERE run_id=?",
        params![prior.correlation.head, prior.correlation.tail, prior.run],
    )
    .map_err(err)?;
    tx.execute("UPDATE reply_checkpoints SET latest_run_id=?,status=?,byte_limit=?,continuation_round=continuation_round-? WHERE root_run_id=?",
        params![prior.attempt,prior.status,prior.blocked_at,attempt.kind=="continue",prior.run]).map_err(err)?;
    if let Some(message) = attempt.command {
        tx.execute("DELETE FROM sent WHERE message_id=?", [message])
            .map_err(err)?;
    }
    if let Some(stage) = attempt.stage {
        tx.execute(
            "UPDATE input_chunks SET state='pending' WHERE node_id=? AND chunk_index=?",
            params![prior.nodes.user, stage],
        )
        .map_err(err)?;
    }
    tx.commit().map_err(err)
}

pub(super) fn submitted(tx: &Connection, receipt: &Receipt) -> Result<(), Failure> {
    if !has_table(tx, "native_attempts")? {
        return Ok(());
    }
    if tx
        .execute(
            "UPDATE native_attempts SET state='submitted' WHERE root_run_id=? AND state='armed'",
            [&receipt.run],
        )
        .map_err(err)?
        == 0
    {
        return Ok(());
    }
    tx.execute(
        "UPDATE reply_checkpoints SET status='submitted',updated=? WHERE root_run_id=?",
        params![now(), receipt.run],
    )
    .map_err(err)?;
    tx.execute(
        "UPDATE message_nodes SET status='dispatched' WHERE run_id=?",
        [&receipt.run],
    )
    .map_err(err)?;
    tx.execute("UPDATE reply_checkpoints SET status='superseded' WHERE root_run_id IN (
        SELECT older.run_id FROM message_nodes newer JOIN message_nodes older ON newer.session_id=older.session_id AND newer.profile=older.profile
        WHERE newer.run_id=? AND newer.role='user' AND older.role='user' AND older.seq<newer.seq)
        AND status IN ('paused_more','budget_reached','staging','streaming','input_uncertain')",[&receipt.run]).map_err(err)?;
    tx.execute("UPDATE reply_checkpoints SET status='superseded' WHERE root_run_id IN
        (SELECT steered_from.run_id FROM message_nodes n JOIN message_nodes steered_from ON steered_from.node_id=n.steered_from_node_id WHERE n.run_id=?)",[&receipt.run]).map_err(err)?;
    tx.execute(
        "UPDATE message_nodes SET status='superseded' WHERE status!='superseded'
        AND run_id IN (SELECT root_run_id FROM reply_checkpoints WHERE status='superseded')",
        [],
    )
    .map_err(err)?;
    tx.execute("DELETE FROM input_groups WHERE run_id IN (SELECT root_run_id FROM reply_checkpoints WHERE status='superseded')",[]).map_err(err)?;
    Ok(())
}
pub(crate) fn stop(receipt: &Receipt, status: &str, limit: Option<usize>) -> Result<(), Failure> {
    let mut db = journal_db(&receipt.journal)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(err)?;
    let changed=tx.execute("UPDATE reply_checkpoints SET status=?,updated=?,byte_limit=? WHERE root_run_id=? AND status NOT IN ('completed','superseded','conflict','tool')",params![status,now(),limit,receipt.run]).map_err(err)?;
    if changed != 0 {
        if status == "cancelled" {
            tx.execute(
                "DELETE FROM message_nodes WHERE run_id=? AND role='agent' AND status='reserved'",
                [&receipt.run],
            )
            .map_err(err)?;
            tx.execute("DELETE FROM input_groups WHERE run_id=?", [&receipt.run])
                .map_err(err)?;
        }
        let node_state = match status {
            "cancelled" | "paused_more" | "conflict" => status,
            _ => "uncertain",
        };
        tx.execute(
            "UPDATE message_nodes SET status=? WHERE run_id=? AND status!='superseded'",
            params![node_state, receipt.run],
        )
        .map_err(err)?;
    }
    tx.commit().map_err(err)
}
pub(crate) fn offset(receipt: &Receipt, value: u16) -> Result<(), Failure> {
    let db = journal_db(&receipt.journal)?;
    let c = receipt.correlation.as_ref().ok_or("Missing correlation.")?;
    if db
        .execute(
            "UPDATE native_attempts SET number_offset=?1
        WHERE id=(SELECT latest_run_id FROM reply_checkpoints WHERE root_run_id=?2)
          AND head=?3 AND tail=?4 AND (number_offset IS NULL OR number_offset=?1)",
            params![value, receipt.run, c.head, c.tail],
        )
        .map_err(err)?
        != 1
    {
        return Err("Conflicting continuation numbering.".into());
    }
    Ok(())
}

fn anchor(text: &str) -> String {
    let start = text.char_indices().rev().nth(119).map_or(0, |(i, _)| i);
    let raw = text[start..]
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '[' | ']' | '"' | '\'' | '`' | '\\') {
                ' '
            } else {
                ch
            }
        })
        .collect::<String>();
    static TOKENS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    TOKENS
        .get_or_init(|| {
            regex::Regex::new(r"(?i)((?:DOTS|T3)-[a-z0-9-]+|R[0-9a-f]{8}|END[0-9a-f]{6}|\p{Cf})")
                .unwrap()
        })
        .replace_all(&raw, " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
fn too_similar(prior: &str, body: &str) -> bool {
    let Some((i, _)) = prior.char_indices().rev().nth(31) else {
        return false;
    };
    let suffix = &prior[i..];
    body.ends_with(suffix) || body.starts_with(suffix) || body.starts_with(prior)
}

// Use the same overlap brake on live delivery, automatic readback and
// manual recovery. A repeated fragment cannot become durable on a retry.
fn verify_boundary(tx: &Connection, run: &str) -> Result<(), Failure> {
    let boundary = tx
        .query_row(
            "SELECT prev.body,next.body FROM reply_checkpoints p
      JOIN native_attempts a ON a.id=p.latest_run_id
      JOIN reply_parts prev ON prev.run_id=p.root_run_id AND prev.part=a.start_part-1
      JOIN reply_parts next ON next.run_id=p.root_run_id AND next.part=a.start_part
      WHERE p.root_run_id=? AND a.kind='continue' AND p.last_part<a.start_part",
            [run],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(err)?;
    if boundary.is_some_and(|(prev, next)| too_similar(&prev, &next)) {
        return Err("Repeated reply ending. Saved prefix preserved.".into());
    }
    Ok(())
}

pub(super) fn update_progress(
    tx: &Connection,
    receipt: &Receipt,
    cursor: u16,
    bytes: i64,
    complete: bool,
) -> Result<(), Failure> {
    if !has_table(tx, "reply_checkpoints")? {
        return Ok(());
    }
    let status: Option<String> = tx
        .query_row(
            "SELECT status FROM reply_checkpoints WHERE root_run_id=?",
            [&receipt.run],
            |r| r.get(0),
        )
        .optional()
        .map_err(err)?;
    let Some(status) = status else { return Ok(()) };
    if status == "conflict" {
        return Err("Conflicting reply evidence. Nothing was resent.".into());
    }
    if let Some(c) = &receipt.correlation {
        let same: bool = tx
            .query_row(
                "SELECT head=? AND tail=? FROM receipts WHERE run_id=?",
                params![c.head, c.tail, receipt.run],
                |r| r.get(0),
            )
            .map_err(err)?;
        if !same {
            return Err("Stale native correlation. Nothing was resent.".into());
        }
    }
    verify_boundary(tx, &receipt.run)?;
    let part = tx
        .query_row(
            "SELECT part,body FROM reply_parts WHERE run_id=? AND part=?",
            params![receipt.run, cursor],
            |r| Ok((r.get::<_, u16>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(err)?;
    let Some((n, body)) = part else { return Ok(()) };
    let kind = if complete && crate::turn::contains_tool_envelope(&body) {
        "tool"
    } else if complete {
        "completed"
    } else {
        "streaming"
    };
    tx.execute("UPDATE reply_checkpoints SET last_part=?,total_bytes=?,tail_sha256=?,tail_anchor=?,updated=?,
          status=CASE WHEN status='superseded' OR (last_part=? AND ?='streaming') THEN status ELSE ? END
          WHERE root_run_id=?",params![n,bytes,digest(&body),anchor(&body),now(),n,kind,kind,receipt.run]).map_err(err)?;
    if complete {
        tx.execute("UPDATE native_attempts SET state='completed' WHERE id=(SELECT latest_run_id FROM reply_checkpoints WHERE root_run_id=?)",[&receipt.run]).map_err(err)?;
        tx.execute(
            "UPDATE message_nodes SET status=? WHERE run_id=? AND status!='superseded'",
            params![
                if kind == "tool" { "tool" } else { "confirmed" },
                receipt.run
            ],
        )
        .map_err(err)?;
        tx.execute("UPDATE input_chunks SET state='completed',updated=? WHERE group_id IN (SELECT group_id FROM input_groups WHERE run_id=?) AND chunk_index=total_chunks",params![now(),receipt.run]).map_err(err)?;
        tx.execute("DELETE FROM input_groups WHERE run_id=?", [&receipt.run])
            .map_err(err)?;
    }
    Ok(())
}

/// Read a committed prefix for the last native turn. The destination ACP
/// store checks both preallocated node IDs before changing any history.
pub(crate) fn saved_reply(
    path: &Path,
    session: &str,
    profile: &str,
) -> Result<Option<crate::continuity::SavedReply>, Failure> {
    let Some(cp) = find(path, session, Some(profile), None, None)? else {
        return Ok(None);
    };
    if cp.last == 0 || matches!(cp.status.as_str(), "tool" | "superseded" | "conflict") {
        return Ok(None);
    }
    let db = read_db(path)?;
    let mut statement = db
        .prepare("SELECT part,final,body FROM reply_parts WHERE run_id=? AND part<=? ORDER BY part")
        .map_err(err)?;
    let mut rows = statement.query(params![cp.run, cp.last]).map_err(err)?;
    let mut parts = Vec::new();
    let complete = cp.status == "completed";
    while let Some(row) = rows.next().map_err(err)? {
        let n: u16 = row.get(0).map_err(err)?;
        let body: String = row.get(2).map_err(err)?;
        if usize::from(n) != parts.len() + 1
            || row.get::<_, bool>(1).map_err(err)? != (complete && n == cp.last)
            || crate::turn::contains_tool_envelope(&body)
        {
            return Ok(None);
        }
        parts.push(body);
    }
    if parts.len() != usize::from(cp.last) {
        return Ok(None);
    }
    Ok(Some(crate::continuity::SavedReply {
        nodes: cp.nodes,
        parts,
        complete,
    }))
}
