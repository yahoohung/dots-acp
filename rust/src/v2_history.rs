//! Adapter-owned ACP v2 conversation persistence.
//! No native account access, model execution, or provider routing here.
//! The ACP handler must validate client authorization before inserting input.
use crate::{
    continuity::NodePair,
    prompt,
    state::{private_open, State},
};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions (
 id TEXT PRIMARY KEY, cwd TEXT NOT NULL, closed INTEGER NOT NULL DEFAULT 0, title TEXT,
 archived INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS messages (
 position INTEGER PRIMARY KEY AUTOINCREMENT,
 session TEXT NOT NULL REFERENCES sessions(id),
 id TEXT NOT NULL UNIQUE, key TEXT, role TEXT NOT NULL, content TEXT NOT NULL,
 delivery TEXT NOT NULL, UNIQUE(session,key));
CREATE INDEX IF NOT EXISTS messages_session ON messages(session,position);
CREATE TABLE IF NOT EXISTS activity (
 session TEXT PRIMARY KEY REFERENCES sessions(id), updated TEXT NOT NULL);
CREATE TRIGGER IF NOT EXISTS session_created AFTER INSERT ON sessions BEGIN
 INSERT INTO activity VALUES(NEW.id,strftime('%Y-%m-%dT%H:%M:%fZ','now'));
END;
CREATE TRIGGER IF NOT EXISTS message_inserted AFTER INSERT ON messages BEGIN
 INSERT OR REPLACE INTO activity VALUES(NEW.session,strftime('%Y-%m-%dT%H:%M:%fZ','now'));
END;";

fn err(_: impl std::fmt::Display) -> String {
    "ACP history persistence failed".into()
}
fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

#[derive(Clone, Debug)]
pub struct History {
    path: PathBuf,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Input {
    pub message_id: String,
    pub position: i64,
    pub content: Value,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedSession {
    pub id: String,
    pub cwd: PathBuf,
    pub title: Option<String>,
    pub archived: bool,
    pub updated: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub(crate) link: Option<Value>,
    pub role: String,
    pub content: Value,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeState {
    Idle,
    Running,
    Unknown,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    LocalOnly,
    RemoteUnconfirmed,
}

impl History {
    pub fn open(state: &State) -> Result<Self, String> {
        Self::open_profile(state, false)
    }
    pub fn open_profile(state: &State, isolated: bool) -> Result<Self, String> {
        let h = Self {
            path: state.root.canonicalize().map_err(err)?.join(if isolated {
                "acp-v2-isolated.sqlite"
            } else {
                "acp-v2-history.sqlite"
            }),
        };
        let mut connection = h.connect()?;
        let db = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(err)?;
        db.execute_batch(SCHEMA).map_err(err)?;
        let mut stmt = db.prepare("PRAGMA table_info(sessions)").map_err(err)?;
        let cols: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .map_err(err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(err)?;
        drop(stmt);
        if !cols.iter().any(|c| c == "title") {
            db.execute("ALTER TABLE sessions ADD COLUMN title TEXT", [])
                .map_err(err)?;
        }
        if !cols.iter().any(|c| c == "archived") {
            db.execute(
                "ALTER TABLE sessions ADD COLUMN archived INTEGER NOT NULL DEFAULT 0",
                [],
            )
            .map_err(err)?;
        }
        for name in [
            "node_id",
            "parent_node_id",
            "reply_node_id",
            "reply_parent_id",
        ] {
            let exists: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('messages') WHERE name=?)",
                    [name],
                    |r| r.get(0),
                )
                .map_err(err)?;
            if !exists {
                db.execute(&format!("ALTER TABLE messages ADD COLUMN {name} TEXT"), [])
                    .map_err(err)?;
            }
        }
        db.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS message_node ON messages(node_id);
                          CREATE INDEX IF NOT EXISTS planned_reply ON messages(reply_node_id);",
        )
        .map_err(err)?;
        db.commit().map_err(err)?;
        Ok(h)
    }
    fn connect(&self) -> Result<Connection, String> {
        private_open(&self.path, true, true, false).map_err(err)?;
        let db = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(err)?;
        db.busy_timeout(Duration::from_secs(2)).map_err(err)?;
        db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;")
            .map_err(err)?;
        Ok(db)
    }
    pub fn lease(&self, session: &str) -> Result<std::fs::File, String> {
        if !crate::framing::valid_session(session) {
            return Err("Invalid session".into());
        }
        let file = private_open(
            &self.path.with_extension(format!("{session}.lock")),
            true,
            true,
            false,
        )
        .map_err(err)?;
        file.try_lock()
            .map_err(|_| "Session is attached to another connection".to_string())?;
        Ok(file)
    }

    pub fn last_activity(&self, sid: &str) -> Result<Option<String>, String> {
        self.connect()?
            .query_row("SELECT updated FROM activity WHERE session=?", [sid], |r| {
                r.get(0)
            })
            .optional()
            .map_err(err)
    }
    pub fn list(&self) -> Result<Vec<ListedSession>, String> {
        let db = self.connect()?;
        let mut stmt = db
            .prepare(
                "SELECT s.id,s.cwd,s.title,s.archived,a.updated FROM sessions s
            LEFT JOIN activity a ON a.session=s.id
            ORDER BY a.updated DESC,s.rowid DESC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(ListedSession {
                    id: r.get(0)?,
                    cwd: PathBuf::from(r.get::<_, String>(1)?),
                    title: r.get(2)?,
                    archived: r.get::<_, i64>(3)? != 0,
                    updated: r.get(4)?,
                })
            })
            .map_err(err)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(err)
    }

    pub fn set_archived(&self, sid: &str, archived: bool) -> Result<bool, String> {
        let changed = self
            .connect()?
            .execute(
                "UPDATE sessions SET archived=? WHERE id=?",
                params![i64::from(archived), sid],
            )
            .map_err(err)?;
        Ok(changed == 1)
    }

    pub fn session_title(&self, sid: &str) -> Result<Option<String>, String> {
        self.connect()?
            .query_row("SELECT title FROM sessions WHERE id=?", [sid], |r| r.get(0))
            .optional()
            .map_err(err)
            .map(Option::flatten)
    }

    pub fn set_title(&self, sid: &str, title: &str) -> Result<bool, String> {
        let changed = self
            .connect()?
            .execute(
                "UPDATE sessions SET title=? WHERE id=?",
                params![title, sid],
            )
            .map_err(err)?;
        Ok(changed == 1)
    }

    pub fn delete(&self, sid: &str) -> Result<(), String> {
        let mut db = self.connect()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(err)?;
        tx.execute("DELETE FROM activity WHERE session=?", [sid])
            .map_err(err)?;
        tx.execute("DELETE FROM messages WHERE session=?", [sid])
            .map_err(err)?;
        tx.execute("DELETE FROM sessions WHERE id=?", [sid])
            .map_err(err)?;
        tx.commit().map_err(err)?;
        if crate::framing::valid_session(sid) {
            let _ = std::fs::remove_file(self.path.with_extension(format!("{sid}.lock")));
        }
        Ok(())
    }

    pub fn retained(&self, sid: &str, key: &str) -> Result<Option<String>, String> {
        self.connect()?
            .query_row(
                "SELECT id FROM messages WHERE session=? AND key=?",
                params![sid, key],
                |r| r.get(0),
            )
            .optional()
            .map_err(err)
    }

    /// With the exclusive lease held, a previous process cannot still be
    /// driving these entries. Preserve possible delivery without a resend.
    pub fn detach_interrupted(&self, sid: &str) -> Result<(), String> {
        self.connect()?.execute("UPDATE messages SET delivery='unknown' WHERE session=? AND delivery IN ('queued','dispatching','running')",[sid]).map_err(err)?;
        Ok(())
    }

    pub fn stop(&self, sid: &str, id: &str, uncertain: bool) -> Result<(), String> {
        let state = if uncertain { "unknown" } else { "stopped" };
        let changed = self.connect()?.execute("UPDATE messages SET delivery=? WHERE session=? AND id=? AND delivery='dispatching'",params![state,sid,id]).map_err(err)?;
        if changed != 1 {
            return Err("No active message".into());
        }
        Ok(())
    }

    pub fn new_session(&self, cwd: &Path) -> Result<String, String> {
        if !cwd.is_absolute() {
            return Err("ACP cwd must be absolute".into());
        }
        let cwd = cwd.to_str().ok_or("Invalid ACP cwd")?;
        let id = new_id();
        self.connect()?
            .execute("INSERT INTO sessions(id,cwd) VALUES(?,?)", params![id, cwd])
            .map_err(err)?;
        Ok(id)
    }
    pub fn session_cwd(&self, session: &str) -> Result<Option<PathBuf>, String> {
        Ok(self
            .connect()?
            .query_row("SELECT cwd FROM sessions WHERE id=?", [session], |r| {
                r.get::<_, String>(0)
            })
            .optional()
            .map_err(err)?
            .map(PathBuf::from))
    }
    /// Insert the actual user message into the logical ACP history atomically.
    /// Only after this commit may the handler return a successful messageId.
    /// Native delivery is later and separate, not implied by acceptance.
    pub fn insert(
        &self,
        session: &str,
        key: Option<&str>,
        content: &Value,
    ) -> Result<Input, String> {
        self.insert_with_state(session, key, content, "queued", None)
    }
    pub(crate) fn start(
        &self,
        session: &str,
        key: Option<&str>,
        content: &Value,
        resume: Option<&NodePair>,
    ) -> Result<Input, String> {
        self.insert_with_state(session, key, content, "dispatching", resume)
    }
    fn insert_with_state(
        &self,
        session: &str,
        key: Option<&str>,
        content: &Value,
        delivery: &str,
        resume: Option<&NodePair>,
    ) -> Result<Input, String> {
        if key.is_some_and(|k| k.is_empty() || k.chars().count() > 255) {
            return Err("Invalid idempotency key".into());
        }
        let prompt = prompt::extract(content).map_err(str::to_owned)?;
        let body = serde_json::to_string(content).map_err(err)?;
        if body.len() > prompt::MAX_RPC {
            return Err("ACP prompt too large".into());
        }
        let mut db = self.connect()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(err)?;
        let exists: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=? AND closed=0)",
                [session],
                |r| r.get(0),
            )
            .map_err(err)?;
        if !exists {
            return Err("Unknown or closed ACP session".into());
        }
        if let Some(k) = key {
            if let Some((id, pos, stored)) = tx
                .query_row(
                    "SELECT id,position,content FROM messages WHERE session=? AND key=?",
                    params![session, k],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()
                .map_err(err)?
            {
                // Idempotency identifies the original retained insertion.
                return Ok(Input {
                    message_id: id,
                    position: pos,
                    content: serde_json::from_str(&stored).map_err(err)?,
                });
            }
        }
        let id = new_id();
        let parent = if let Some(prior) = resume {
            Some(prior.reply.clone())
        } else {
            Self::head(&tx, session)?
        };
        let pair = NodePair::fresh(
            &tx,
            parent,
            "SELECT EXISTS(SELECT 1 FROM messages WHERE node_id=?1 OR reply_node_id=?1)",
        )
        .map_err(err)?;
        let reply = resume.unwrap_or(&pair);
        let recovery = prompt.text.trim().eq_ignore_ascii_case("dots recover");
        tx.execute(
            "INSERT INTO messages(session,id,key,role,content,delivery,node_id,parent_node_id,reply_node_id,reply_parent_id)
             VALUES(?,?,?,'user',?,?,?,?,?,?)",
            params![session,id,key,body,delivery,pair.user,pair.parent,reply.reply,(!recovery).then_some(&reply.user)],
        ).map_err(err)?;
        let position = tx.last_insert_rowid();
        tx.commit().map_err(err)?;
        Ok(Input {
            message_id: id,
            position,
            content: content.clone(),
        })
    }
    fn head(tx: &Connection, session: &str) -> Result<Option<String>, String> {
        tx.query_row("SELECT node_id FROM messages WHERE session=? AND role='agent' AND delivery='finished' AND node_id IS NOT NULL ORDER BY position DESC LIMIT 1",[session],|r|r.get(0)).optional().map_err(err)
    }
    pub(crate) fn nodes(&self, id: &str) -> Result<NodePair, String> {
        self.connect()?
            .query_row(
                "SELECT node_id,parent_node_id,reply_node_id FROM messages WHERE id=?",
                [id],
                |r| {
                    Ok(NodePair {
                        user: r.get(0)?,
                        parent: r.get(1)?,
                        reply: r.get(2)?,
                    })
                },
            )
            .map_err(err)
    }
    pub(crate) fn link(&self, id: &str) -> Result<Option<Value>, String> {
        self.connect()?
            .query_row(
                "SELECT node_id,parent_node_id FROM messages WHERE id=?",
                [id],
                |r| {
                    let node: Option<String> = r.get(0)?;
                    let parent: Option<String> = r.get(1)?;
                    Ok(node.map(|n| serde_json::json!({"nodeId":n,"parentNodeId":parent})))
                },
            )
            .map_err(err)
    }
    pub(crate) fn prefix(&self, sid: &str, input: &str) -> Result<String, String> {
        let content:Option<String>=self.connect()?.query_row(
            "SELECT a.content FROM messages u JOIN messages a ON a.session=u.session AND a.node_id=u.reply_node_id
             WHERE u.session=? AND u.id=? AND a.role='agent' AND a.delivery='partial'",params![sid,input],|r|r.get(0)).optional().map_err(err)?;
        Ok(match content {
            Some(v) => serde_json::from_str::<Value>(&v).map_err(err)?[0]["text"]
                .as_str()
                .ok_or("Invalid partial response")?
                .to_owned(),
            None => String::new(),
        })
    }
    /// Claim the earliest queued message for execution. Commit the uncertain
    /// boundary *before* the native write. Restart never reclaims it.
    pub fn claim_dispatch(&self, session: &str) -> Result<Option<Input>, String> {
        let mut db = self.connect()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(err)?;
        let exists: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=? AND closed=0)",
                [session],
                |r| r.get(0),
            )
            .map_err(err)?;
        if !exists {
            return Err("Unknown or closed ACP session".into());
        }
        let unresolved:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM messages WHERE session=? AND delivery IN ('dispatching','running','unknown'))",[session],|r|r.get(0)).map_err(err)?;
        if unresolved {
            return Ok(None);
        }
        let Some((id,position,body))=tx.query_row("SELECT id,position,content FROM messages WHERE session=? AND delivery='queued' ORDER BY position LIMIT 1",[session],|r|Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?,r.get::<_,String>(2)?))).optional().map_err(err)? else {return Ok(None)};
        tx.execute(
            "UPDATE messages SET delivery='dispatching',parent_node_id=? WHERE id=?",
            params![Self::head(&tx, session)?, id],
        )
        .map_err(err)?;
        tx.commit().map_err(err)?;
        Ok(Some(Input {
            message_id: id,
            position,
            content: serde_json::from_str(&body).map_err(err)?,
        }))
    }
    /// Successful native completion is reported separately from prompt acceptance.
    pub fn finish_confirmed(
        &self,
        session: &str,
        input: &str,
        content: &Value,
    ) -> Result<String, String> {
        self.store_reply(session, input, content, true)
    }
    pub(crate) fn store_reply(
        &self,
        session: &str,
        input: &str,
        content: &Value,
        complete: bool,
    ) -> Result<String, String> {
        let body = serde_json::to_string(content).map_err(err)?;
        let mut db = self.connect()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(err)?;
        let (node,parent,owner):(Option<String>,Option<String>,Option<String>)=tx.query_row(
            "SELECT reply_node_id,reply_parent_id,node_id FROM messages WHERE session=? AND id=? AND role='user' AND delivery IN ('dispatching','running','unknown')",
            params![session,input],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(err)?.ok_or("No matching unresolved native dispatch")?;
        if complete {
            tx.execute("UPDATE messages SET delivery='finished' WHERE session=? AND (id=? OR (node_id=? AND delivery='unknown'))",
                params![session,input,parent]).map_err(err)?;
        }
        let status = if !complete {
            "partial"
        } else if parent.is_none() && owner.is_some() {
            "local"
        } else {
            "finished"
        };
        let id = new_id();
        let saved=tx.query_row("INSERT INTO messages(session,id,role,content,delivery,node_id,parent_node_id) VALUES(?,?,'agent',?,?,?,?)
          ON CONFLICT(node_id) DO UPDATE SET content=excluded.content,delivery=excluded.delivery
          WHERE messages.session=excluded.session AND messages.role='agent' AND messages.delivery='partial' AND messages.parent_node_id=excluded.parent_node_id
          RETURNING id",params![session,id,body,status,node,parent.or(owner)],|r|r.get(0)).map_err(err)?;
        tx.commit().map_err(err)?;
        Ok(saved)
    }
    /// Mark only a pre-dispatch cancellation as local certainty. Once a
    /// native write may have occurred, do not report remote stop.
    pub fn cancel(&self, session: &str) -> Result<CancelOutcome, String> {
        let mut db = self.connect()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(err)?;
        tx.execute(
            "UPDATE messages SET delivery='cancelled' WHERE session=? AND delivery='queued'",
            [session],
        )
        .map_err(err)?;
        let unresolved=tx.execute("UPDATE messages SET delivery='unknown' WHERE session=? AND delivery IN ('dispatching','running','unknown')",[session]).map_err(err)?;
        tx.commit().map_err(err)?;
        Ok(if unresolved == 0 {
            CancelOutcome::LocalOnly
        } else {
            CancelOutcome::RemoteUnconfirmed
        })
    }
    /// A resumed connection cannot infer remote working state from its old
    /// journal. Queued foreground work belongs to this adapter; unverified
    /// native activity is explicitly unknown.
    pub fn resume(&self, session: &str, replay: bool) -> Result<(ResumeState, Vec<Entry>), String> {
        let db = self.connect()?;
        if !db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?)",
                [session],
                |r| r.get::<_, bool>(0),
            )
            .map_err(err)?
        {
            return Err("Unknown ACP session".into());
        }
        let (unresolved,queued):(bool,bool)=db.query_row("SELECT EXISTS(SELECT 1 FROM messages WHERE session=? AND delivery IN ('dispatching','running','unknown')), EXISTS(SELECT 1 FROM messages WHERE session=? AND delivery='queued')",params![session,session],|r|Ok((r.get(0)?,r.get(1)?))).map_err(err)?;
        let state = if unresolved {
            ResumeState::Unknown
        } else if queued {
            ResumeState::Running
        } else {
            ResumeState::Idle
        };
        if !replay {
            return Ok((state, vec![]));
        }
        let mut stmt = db
            .prepare("SELECT id,role,content,node_id,parent_node_id FROM messages WHERE session=? ORDER BY position")
            .map_err(err)?;
        let mut entries = Vec::new();
        for row in stmt
            .query_map([session], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })
            .map_err(err)?
        {
            let (id, role, content, node, parent) = row.map_err(err)?;
            entries.push(Entry {
                id,
                role,
                link: node.map(|id| serde_json::json!({"nodeId":id,"parentNodeId":parent})),
                content: serde_json::from_str(&content).map_err(err)?,
            });
        }
        Ok((state, entries))
    }
}

impl History {
    /// A native FINAL can commit just before a process loses its ACP write.
    /// Bind repairs to the original input and retain an existing message ID.
    pub(crate) fn reconcile(
        &self,
        sid: &str,
        saved: &crate::continuity::SavedReply,
    ) -> Result<(), String> {
        let n = &saved.nodes;
        let input:Option<String>=self.connect()?.query_row("SELECT id FROM messages WHERE session=?
            AND node_id=? AND reply_node_id=? AND role='user' AND delivery IN ('dispatching','running','unknown')",
            params![sid,n.user,n.reply],|r|r.get(0)).optional().map_err(err)?;
        let Some(input) = input else { return Ok(()) };
        let old = self.prefix(sid, &input)?;
        let text = saved.parts.join("\n\n");
        if !old.is_empty()
            && old != text
            && !text
                .strip_prefix(&old)
                .is_some_and(|rest| rest.starts_with("\n\n"))
        {
            return Err("Stored ACP response conflicts with the native receipt.".into());
        }
        if text != old || saved.complete {
            self.store_reply(
                sid,
                &input,
                &serde_json::json!([{"type":"text","text":text}]),
                saved.complete,
            )?;
        }
        Ok(())
    }
}
