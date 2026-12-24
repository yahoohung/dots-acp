//! Compatible receipt persistence and idempotent final evidence.

use crate::{
    framing::{Correlation, Part},
    receipt::{Failure, Receipt},
    state::private_open,
};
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
pub(crate) fn reserve(
    mut result: Receipt,
    message_id: &str,
    session: &str,
    logical: bool,
) -> Result<Receipt, Failure> {
    let mut journal = journal_db(&result.journal)?;
    let tx = journal.transaction().map_err(err)?;
    tx.execute_batch(SCHEMA).map_err(err)?;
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
    tx.execute(
        "DELETE FROM receipts WHERE created < ? AND run_id != ?",
        params![now() - 7 * 86400, result.run],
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
    tx.execute(
        "DELETE FROM receipts WHERE created < ? AND run_id != ?",
        params![now() - 7 * 86400, result.run],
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
    let db = journal_db(&receipt.journal)?;
    db.execute(
        "INSERT OR IGNORE INTO dispatched(run_id) VALUES (?)",
        [&receipt.run],
    )
    .map_err(err)?;
    Ok(())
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
    tx.commit().map_err(err)?;
    Ok(finals == 1 && first == Some(1) && last.map(u32::from) == Some(count))
}
// A terminal fragment on its own is insufficient when earlier parts
// are missing. Use the same completion rule for selection and resume.
const INCOMPLETE: &str = "NOT EXISTS(SELECT 1 FROM reply_parts p WHERE p.run_id=r.run_id
    GROUP BY p.run_id HAVING MIN(part)=1 AND COUNT(*)=MAX(part)
    AND SUM(final)=1 AND MAX(CASE WHEN final=1 THEN part END)=MAX(part))";

fn has_table(db: &Connection, table: &str) -> Result<bool, Failure> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
        [table],
        |r| r.get(0),
    )
    .map_err(err)
}

/// The shared terminal marker may have moved to a different session since
/// the submit. Retain uncertainty until that session's own reply is complete.
pub(crate) fn unresolved(
    path: &Path,
    session: &str,
    marker: Option<&Correlation>,
) -> Result<bool, Failure> {
    if !path.exists() {
        return Ok(marker.is_some());
    }
    let db = read_db(path)?;
    if !has_table(&db, "receipt_session_scopes")? {
        return Ok(marker.is_some());
    }
    let pending = if has_table(&db, "dispatched")? {
        "EXISTS(SELECT 1 FROM dispatched d WHERE d.run_id=r.run_id)"
    } else {
        "0"
    };
    db.query_row(
        &format!(
        "SELECT EXISTS(SELECT 1 FROM receipts r JOIN receipt_session_scopes s ON r.run_id=s.run_id
         WHERE s.session_id=? AND ((r.head=? AND r.tail=?) OR
          (r.created>=? AND {pending} AND {INCOMPLETE})))"),
        params![
            session,
            marker.map(|m| &m.head),
            marker.map(|m| &m.tail),
            now() - 7 * 86400
        ],
        |r| r.get(0),
    )
    .map_err(err)
}

pub fn recover(receipt: &Receipt, exact: bool) -> Result<Option<(Receipt, Vec<Part>)>, Failure> {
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
    let state = crate::state::State {
        root: receipt
            .journal
            .parent()
            .ok_or("Invalid receipt path")?
            .to_owned(),
    };
    let active = state.read_active();
    // Both interpolated fragments are fixed schema constants. Only matching
    // receipts with evidence are eligible for a user-initiated readback.
    let sql = format!(
        "SELECT r.run_id,r.head,r.tail,s.session_id
        FROM receipts r LEFT JOIN {scope} s ON s.run_id=r.run_id
        LEFT JOIN {sent} d ON d.run_id=r.run_id
        WHERE r.thread_id=?1 AND r.created>=?2 AND s.session_id IS ?3
          AND (?4=0 OR r.run_id=?5)
          AND (?4 OR (r.head=?6 AND r.tail=?7) OR d.run_id IS NOT NULL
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
                now() - 7 * 86400,
                receipt.session,
                exact,
                receipt.run,
                active.as_ref().map(|c| &c.head),
                active.as_ref().map(|c| &c.tail)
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
