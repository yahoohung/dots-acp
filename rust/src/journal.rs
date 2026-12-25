//! Compatible receipt persistence and idempotent final evidence.

mod continuation;
mod input;
use crate::{
    framing::{Correlation, Part},
    receipt::{Failure, Receipt},
    state::private_open,
};
pub(crate) use continuation::{
    arm, attach, disarm, lookup, offset, pending, saved_reply, stop, Attempt, Checkpoint,
};
pub(crate) use input::InputPlan;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::{
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

fn err(_: impl std::fmt::Display) -> Failure {
    "Could not persist or read Dot receipt.".into()
}
const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS sent(message_id TEXT PRIMARY KEY) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS receipts(run_id TEXT PRIMARY KEY,thread_id TEXT,head TEXT,tail TEXT,created INTEGER);
CREATE TABLE IF NOT EXISTS receipt_session_scopes(run_id TEXT PRIMARY KEY,session_id TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS dispatched(run_id TEXT PRIMARY KEY REFERENCES receipts(run_id) ON DELETE CASCADE);
CREATE TABLE IF NOT EXISTS uncertain(run_id TEXT PRIMARY KEY REFERENCES receipts(run_id) ON DELETE CASCADE,saved INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS receipts_thread ON receipts(thread_id,created DESC);
CREATE TABLE IF NOT EXISTS reply_parts(run_id TEXT,part INTEGER,final INTEGER,body TEXT,PRIMARY KEY(run_id,part)) WITHOUT ROWID;
"#;
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
fn read_db(db: &Path) -> Result<Connection, Failure> {
    let connection =
        Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(err)?;
    connection
        .busy_timeout(Duration::from_millis(250))
        .map_err(err)?;
    Ok(connection)
}
pub(crate) fn message_sent(path: &Path, message_id: &str) -> bool {
    if !path.exists() {
        return false;
    }
    let Ok(db) = read_db(path) else {
        return false;
    };
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='sent')",
        [],
        |r| r.get::<_, bool>(0),
    )
    .ok()
    .filter(|exists| *exists)
    .and_then(|_| {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sent WHERE message_id=?)",
            [message_id],
            |r| r.get::<_, bool>(0),
        )
        .ok()
    })
    .unwrap_or(false)
}
fn journal_db(path: &Path) -> Result<Connection, Failure> {
    private_open(path, true, true, false).map_err(err)?;
    let db = Connection::open(path).map_err(err)?;
    db.busy_timeout(Duration::from_millis(1000)).map_err(err)?;
    db.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")
        .map_err(err)?;
    Ok(db)
}
const RETENTION: i64 = 7 * 86400;

fn active_marker(receipt: &Receipt) -> Result<Option<Correlation>, Failure> {
    let root = receipt
        .journal
        .parent()
        .ok_or("Invalid receipt path")?
        .to_owned();
    crate::state::State { root }.checked_active().map_err(err)
}

// Never prune the only evidence during a concurrent reservation. The live
// marker has no time limit. A displaced marker gets its own recovery window.
fn prune(tx: &Connection, result: &Receipt) -> Result<(), Failure> {
    let marker = active_marker(result)?;
    tx.execute(
        "DELETE FROM receipts WHERE created < ?1 AND run_id != ?2
         AND NOT (head IS ?3 AND tail IS ?4)
         AND NOT EXISTS (SELECT 1 FROM uncertain u WHERE u.run_id=receipts.run_id AND u.saved>=?1)
         AND NOT EXISTS (SELECT 1 FROM reply_checkpoints p WHERE p.root_run_id=receipts.run_id AND p.updated>=?1
                            AND p.status NOT IN ('completed','conflict','cancelled','superseded','tool'))",
        params![
            now() - RETENTION,
            result.run,
            marker.as_ref().map(|m| &m.head),
            marker.as_ref().map(|m| &m.tail)
        ],
    )
    .map_err(err)?;
    tx.execute(
        "DELETE FROM reply_parts WHERE run_id NOT IN (SELECT run_id FROM receipts)",
        [],
    )
    .map_err(err)?;
    tx.execute(
        "DELETE FROM receipt_session_scopes WHERE run_id NOT IN (SELECT run_id FROM receipts)",
        [],
    )
    .map_err(err)?;
    continuation::cleanup(tx, now() - RETENTION)
}

// The pre-Enter marker is durable even if the subsequent dispatch INSERT
// fails. Under the physical lock, transfer its uncertainty before replacing
// it. Never attribute a successful local write to a possible crash window.
pub(crate) fn preserve_active(path: &Path, previous: &Correlation) -> Result<(), Failure> {
    let db = journal_db(path)?;
    let found = db
        .execute(
            "INSERT OR REPLACE INTO uncertain(run_id,saved)
         SELECT run_id,? FROM receipts WHERE head=? AND tail=?",
            params![now(), previous.head, previous.tail],
        )
        .map_err(err)?;
    if found != 1 {
        return Err("Active receipt missing or ambiguous.".into());
    }
    Ok(())
}

pub(crate) fn reserve(
    mut result: Receipt,
    message_id: &str,
    session: &str,
    logical: bool,
) -> Result<Receipt, Failure> {
    let mut journal = journal_db(&result.journal)?;
    let tx = journal.transaction().map_err(err)?;
    tx.execute_batch(SCHEMA).map_err(err)?;
    tx.execute_batch(continuation::SCHEMA).map_err(err)?;
    if tx
        .execute("INSERT OR IGNORE INTO sent VALUES (?)", [message_id])
        .map_err(err)?
        != 1
    {
        return Err("This T3 message was already attempted; it will not be sent again.".into());
    }
    let prefix = format!("{}:message:", result.run);
    let priors = {
        let mut stmt=tx.prepare("SELECT r.run_id,EXISTS(SELECT 1 FROM reply_parts p WHERE p.run_id=r.run_id AND p.final=1),r.head,r.tail,s.session_id FROM receipts r LEFT JOIN receipt_session_scopes s ON s.run_id=r.run_id WHERE r.thread_id=? AND (r.run_id=? OR substr(r.run_id,1,?)=?) ORDER BY r.created DESC,r.rowid DESC").map_err(err)?;
        let items = stmt
            .query_map(
                params![result.thread, result.run, prefix.len(), prefix],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, bool>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .map_err(err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(err)?;
        items
    };
    if priors.first().is_some_and(|p| !p.1) && !logical {
        return Err(
            "Dots cannot steer an active turn here; this instruction was not sent or queued."
                .into(),
        );
    }
    let delivery = if priors.is_empty() {
        result.run.clone()
    } else {
        format!("{prefix}{message_id}")
    };
    prune(&tx, &result)?;
    let c = Correlation::random();
    if logical {
        result.session = Some(session.to_string());
        result.lineage = priors
            .iter()
            .filter(|p| p.4.as_deref() == Some(session))
            .filter_map(|p| Correlation::new(&p.2, &p.3))
            .collect();
        result.steer_from = result.lineage.first().cloned();
    }
    tx.execute(
        "INSERT INTO receipts VALUES(?,?,?,?,?)",
        params![delivery, result.thread, c.head, c.tail, now()],
    )
    .map_err(err)?;
    if logical {
        tx.execute(
            "INSERT INTO receipt_session_scopes VALUES(?,?)",
            params![delivery, session],
        )
        .map_err(err)?;
    }
    tx.commit().map_err(err)?;
    result.run = delivery;
    result.correlation = Some(c);
    Ok(result)
}
pub(crate) fn reserve_standalone(
    mut result: Receipt,
    session: &str,
    logical: bool,
) -> Result<Receipt, Failure> {
    let mut journal = journal_db(&result.journal)?;
    let tx = journal.transaction().map_err(err)?;
    tx.execute_batch(SCHEMA).map_err(err)?;
    tx.execute_batch(continuation::SCHEMA).map_err(err)?;
    prune(&tx, &result)?;
    let c = Correlation::random();
    if logical {
        result.session = Some(session.to_string());
    }
    tx.execute(
        "INSERT INTO receipts VALUES(?,?,?,?,?)",
        params![result.run, result.thread, c.head, c.tail, now()],
    )
    .map_err(err)?;
    if logical {
        tx.execute(
            "INSERT INTO receipt_session_scopes VALUES(?,?)",
            params![result.run, session],
        )
        .map_err(err)?;
    }
    tx.commit().map_err(err)?;
    result.correlation = Some(c);
    Ok(result)
}
// Only a successful submit write creates this evidence. It does not prove
// remote delivery. The active marker also covers a crash before this commit.
pub(crate) fn record_dispatch(receipt: &Receipt) -> Result<(), Failure> {
    let mut db = journal_db(&receipt.journal)?;
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(err)?;
    tx.execute(
        "INSERT OR IGNORE INTO dispatched(run_id) VALUES (?)",
        [&receipt.run],
    )
    .map_err(err)?;
    continuation::submitted(&tx, receipt)?;
    tx.commit().map_err(err)
}
pub fn record(receipt: &Receipt, part: &Part) -> Result<(), Failure> {
    record_batch(receipt, std::slice::from_ref(part)).map(|_| ())
}

/// Persist one coherent snapshot in a single transaction. A contradiction
/// rolls back the entire snapshot, including a possible terminal fragment.
pub fn record_batch(receipt: &Receipt, parts: &[Part]) -> Result<bool, Failure> {
    let mut db = journal_db(&receipt.journal)?;
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(err)?;
    for part in parts {
        let index = part
            .index
            .filter(|i| *i > 0)
            .ok_or("Invalid reply number")?;
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO reply_parts VALUES(?,?,?,?)",
                params![receipt.run, index, part.final_part, part.body],
            )
            .map_err(err)?;
        if inserted == 0 {
            let saved = tx
                .query_row(
                    "SELECT final,body FROM reply_parts WHERE run_id=? AND part=?",
                    params![receipt.run, index],
                    |r| Ok((r.get::<_, bool>(0)?, r.get::<_, String>(1)?)),
                )
                .map_err(err)?;
            if saved != (part.final_part, part.body.clone()) {
                return Err(
                    "Conflicting reply part; original receipt preserved; delivery unconfirmed."
                        .into(),
                );
            }
        }
    }
    let (last, final_index, finals, count, first): (Option<u16>, Option<u16>, u32, u32, Option<u16>) = tx
        .query_row(
            "SELECT MAX(part),MAX(CASE WHEN final=1 THEN part END),COUNT(CASE WHEN final=1 THEN 1 END),COUNT(*),MIN(part) FROM reply_parts WHERE run_id=?",
            [&receipt.run],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .map_err(err)?;
    if finals > 1 || (finals == 1 && last != final_index) {
        return Err(
            "Conflicting terminal reply order; original receipt preserved; delivery unconfirmed."
                .into(),
        );
    }
    // Part bodies are UTF-8. SQLite length(TEXT) counts characters, not
    // bytes. Include the separators added when merging persisted snapshots.
    let bytes: i64 = tx
        .query_row(
            "SELECT COALESCE(SUM(length(CAST(body AS BLOB))),0) + 2*MAX(COUNT(*)-1,0)
         FROM reply_parts WHERE run_id=?",
            [&receipt.run],
            |row| row.get(0),
        )
        .map_err(err)?;
    if bytes > crate::continuity::reply_limit() as i64 {
        return Err(
            "Combined reply exceeds the transport limit. Original receipt preserved.".into(),
        );
    }
    let complete = finals == 1 && first == Some(1) && last.map(u32::from) == Some(count);
    // An out-of-order FINAL is evidence, never a resume cursor. Keep the
    // byte limit on all stored evidence, and advance only the contiguous prefix.
    let (cursor, prefix_bytes) = if last.map_or(0, u32::from) == count {
        (last.unwrap_or(0), bytes)
    } else {
        tx.query_row(
            "WITH numbered AS (SELECT part,length(CAST(body AS BLOB)) AS len,
            row_number() OVER(ORDER BY part) AS expected FROM reply_parts WHERE run_id=?)
            SELECT COALESCE(MAX(part),0), COALESCE(SUM(len),0)+2*MAX(COUNT(*)-1,0)
            FROM numbered WHERE part=expected",
            [&receipt.run],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(err)?
    };
    continuation::update_progress(&tx, receipt, cursor, prefix_bytes, complete)?;
    tx.commit().map_err(err)?;
    Ok(complete)
}
// A terminal fragment on its own is insufficient when earlier parts
// are missing. Use the same completion rule for selection and resume.
const INCOMPLETE: &str = "NOT EXISTS(SELECT 1 FROM reply_parts p WHERE p.run_id=r.run_id
    GROUP BY p.run_id HAVING MIN(part)=1 AND COUNT(*)=MAX(part)
    AND SUM(final)=1 AND MAX(CASE WHEN final=1 THEN part END)=MAX(part))";

fn archived(db: &Connection) -> Result<&'static str, Failure> {
    Ok(if has_table(db, "uncertain")? {
        "uncertain"
    } else {
        "(SELECT NULL AS run_id,NULL AS saved WHERE 0)"
    })
}

fn has_table(db: &Connection, table: &str) -> Result<bool, Failure> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
        [table],
        |r| r.get(0),
    )
    .map_err(err)
}

// Earlier releases have no per-profile checkpoints. These rows retain
// their original thread + session scope. New rows must match the profile.
fn checkpoints(db: &Connection) -> Result<&'static str, Failure> {
    Ok(
        if has_table(db, "reply_checkpoints")? && has_table(db, "message_nodes")? {
            "(SELECT p.root_run_id,p.updated,p.status,n.profile FROM reply_checkpoints p
          JOIN message_nodes n ON n.run_id=p.root_run_id AND n.role='user')"
        } else {
            "(SELECT NULL AS root_run_id,NULL AS updated,NULL AS status,NULL AS profile WHERE 0)"
        },
    )
}

/// The shared terminal marker may have moved to a different session since
/// the submit. Retain uncertainty until that session's own reply is complete.
pub(crate) fn unresolved(
    path: &Path,
    session: &str,
    marker: Option<&Correlation>,
    profile: &str,
) -> Result<bool, Failure> {
    if !path.exists() {
        return Ok(marker.is_some());
    }
    let db = read_db(path)?;
    if !has_table(&db, "receipt_session_scopes")? {
        return Ok(marker.is_some());
    }
    let archived = archived(&db)?;
    let checkpoints = checkpoints(&db)?;
    let pending = if has_table(&db, "dispatched")? {
        "EXISTS(SELECT 1 FROM dispatched d WHERE d.run_id=r.run_id)"
    } else {
        "0"
    };
    db.query_row(
        &format!(
        "SELECT EXISTS(SELECT 1 FROM receipts r JOIN receipt_session_scopes s ON r.run_id=s.run_id
         LEFT JOIN {archived} u ON u.run_id=r.run_id
         LEFT JOIN {checkpoints} cp ON cp.root_run_id=r.run_id
         WHERE s.session_id=?1 AND (cp.root_run_id IS NULL OR (cp.profile=?5 AND cp.status NOT IN ('superseded','cancelled','tool')))
           AND ((r.head=?2 AND r.tail=?3) OR
          ((u.saved>=?4 OR ((r.created>=?4 OR cp.updated>=?4) AND {pending})) AND {INCOMPLETE})))"),
        params![
            session,
            marker.map(|m| &m.head),
            marker.map(|m| &m.tail),
            now() - RETENTION,profile
        ],
        |r| r.get(0),
    )
    .map_err(err)
}

pub fn recover(receipt: &Receipt, exact: bool) -> Result<Option<(Receipt, Vec<Part>)>, Failure> {
    recover_scoped(receipt, exact, None)
}

pub(crate) fn recover_scoped(
    receipt: &Receipt,
    exact: bool,
    profile: Option<&str>,
) -> Result<Option<(Receipt, Vec<Part>)>, Failure> {
    if !receipt.journal.exists() {
        return Ok(None);
    }
    let db = read_db(&receipt.journal)?;
    if !has_table(&db, "receipts")? {
        return Ok(None);
    }
    // Old journals may have no scope or dispatch table. Never infer a
    // logical session from a thread alone, even after a provider rebind.
    let scope = if has_table(&db, "receipt_session_scopes")? {
        "receipt_session_scopes"
    } else {
        "(SELECT NULL AS session_id,NULL AS run_id)"
    };
    let sent = if has_table(&db, "dispatched")? {
        "dispatched"
    } else {
        "(SELECT NULL AS run_id)"
    };
    let active = active_marker(receipt)?;
    let archived = archived(&db)?;
    let checkpoints = checkpoints(&db)?;
    // All interpolated table names and predicates are fixed schema constants.
    let sql = format!(
        "SELECT r.run_id,r.head,r.tail,s.session_id
        FROM receipts r LEFT JOIN {scope} s ON s.run_id=r.run_id
        LEFT JOIN {sent} d ON d.run_id=r.run_id
        LEFT JOIN {archived} u ON u.run_id=r.run_id
        LEFT JOIN {checkpoints} cp ON cp.root_run_id=r.run_id
        WHERE r.thread_id=?1 AND s.session_id IS ?3
          AND (cp.root_run_id IS NULL OR ((?8 IS NULL OR cp.profile=?8)
              AND (?4 OR cp.status NOT IN ('superseded','cancelled','tool'))))
          AND (r.created>=?2 OR cp.updated>=?2 OR u.saved>=?2 OR (r.head=?6 AND r.tail=?7))
          AND (?4=0 OR r.run_id=?5)
          AND (?4 OR u.saved>=?2 OR (r.head=?6 AND r.tail=?7) OR d.run_id IS NOT NULL
               OR EXISTS(SELECT 1 FROM reply_parts p WHERE p.run_id=r.run_id))
        ORDER BY (r.head=?6 AND r.tail=?7) DESC,
          {INCOMPLETE} DESC,
          r.created DESC,r.rowid DESC LIMIT 1"
    );
    let row = db
        .query_row(
            &sql,
            params![
                receipt.thread,
                now() - RETENTION,
                receipt.session,
                exact,
                receipt.run,
                active.as_ref().map(|c| &c.head),
                active.as_ref().map(|c| &c.tail),
                profile
            ],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()
        .map_err(err)?;
    let Some((run, head, tail, session)) = row else {
        return Ok(None);
    };
    let mut stmt = db
        .prepare("SELECT part,final,body FROM reply_parts WHERE run_id=? ORDER BY part")
        .map_err(err)?;
    let parts = stmt
        .query_map([&run], |r| {
            Ok(Part {
                index: Some(r.get(0)?),
                final_part: r.get(1)?,
                body: r.get(2)?,
            })
        })
        .map_err(err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(err)?;
    let mut original = receipt.clone();
    original.run = run;
    original.correlation = Correlation::new(&head, &tail);
    original.session = session;
    original.authorization = None;
    Ok(Some((original, parts)))
}
