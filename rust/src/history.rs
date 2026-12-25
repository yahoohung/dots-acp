//! Durable, ordered ACP v1 events. Native delivery evidence stays in the receipt journal.
use crate::continuity::NodePair;
use crate::{framing::valid_session, state::private_open};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs::File,
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

pub struct History {
    path: Option<PathBuf>,
    db: Mutex<Connection>,
}

impl History {
    pub fn open(path: Option<PathBuf>) -> io::Result<Self> {
        // Resolve macOS /var -> /private/var without following the database itself.
        let path = path
            .map(|p| -> io::Result<PathBuf> {
                let dir = p
                    .parent()
                    .ok_or(io::ErrorKind::InvalidInput)?
                    .canonicalize()?;
                Ok(dir.join(p.file_name().ok_or(io::ErrorKind::InvalidInput)?))
            })
            .transpose()?;
        let db = if let Some(p) = &path {
            private_open(p, true, true, false)?;
            Connection::open_with_flags(
                p,
                OpenFlags::SQLITE_OPEN_READ_WRITE
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX
                    | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
        } else {
            Connection::open_in_memory()
        }
        .map_err(io::Error::other)?;
        db.busy_timeout(Duration::from_secs(2))
            .map_err(io::Error::other)?;
        db.execute_batch("PRAGMA synchronous=FULL;
            PRAGMA foreign_keys=ON;
            CREATE TABLE IF NOT EXISTS sessions(id TEXT PRIMARY KEY,cwd BLOB NOT NULL,state TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS events(seq INTEGER PRIMARY KEY, session TEXT REFERENCES sessions(id),payload TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS event_order ON events(session,seq);
            CREATE TABLE IF NOT EXISTS event_nodes(
                seq INTEGER PRIMARY KEY,session TEXT NOT NULL REFERENCES sessions(id),
                node_id TEXT NOT NULL UNIQUE,parent_node_id TEXT,reply_node_id TEXT NOT NULL,
                status TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS latest_event_node ON event_nodes(session,status,seq DESC);
            CREATE INDEX IF NOT EXISTS event_reply_node ON event_nodes(reply_node_id);").map_err(io::Error::other)?;
        Ok(Self {
            path,
            db: Mutex::new(db),
        })
    }

    // Only one live adapter can own a given session. A crash releases this
    // advisory lock without turning an interrupted turn into a completed one.
    pub fn lease(&self, id: &str) -> io::Result<Option<File>> {
        if !valid_session(id) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let Some(path) = &self.path else {
            return Ok(None);
        };
        let file = private_open(
            &path.with_extension(format!("{id}.lock")),
            true,
            true,
            false,
        )?;
        file.try_lock().map_err(io::Error::from)?;
        Ok(Some(file))
    }
    pub fn state(&self, id: &str, cwd: &Path) -> rusqlite::Result<Option<String>> {
        self.db
            .lock()
            .unwrap()
            .query_row(
                "SELECT state FROM sessions WHERE id=? AND cwd=?",
                params![id, cwd.as_os_str().as_bytes()],
                |row| row.get(0),
            )
            .optional()
    }
    pub fn create(&self, id: &str, cwd: &Path, initial: &str) -> rusqlite::Result<()> {
        self.db.lock().unwrap().execute(
            "INSERT INTO sessions VALUES(?,?,?)",
            params![id, cwd.as_os_str().as_bytes(), initial],
        )?;
        Ok(())
    }
    pub fn begin(
        &self,
        id: &str,
        parts: &[Value],
        logical: bool,
        resume: Option<NodePair>,
    ) -> rusqlite::Result<Option<NodePair>> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        tx.execute("UPDATE sessions SET state='unknown' WHERE id=?", [id])?;
        let nodes = if logical {
            let parent = if let Some(old) = &resume {
                Some(old.reply.clone())
            } else {
                tx.query_row("SELECT reply_node_id FROM event_nodes WHERE session=? AND status='confirmed' ORDER BY seq DESC LIMIT 1",[id],|r|r.get(0)).optional()?
            };
            Some(NodePair::fresh(
                &tx,
                parent,
                "SELECT EXISTS(SELECT 1 FROM event_nodes WHERE node_id=?1 OR reply_node_id=?1)",
            )?)
        } else {
            None
        };
        for (i, part) in parts.iter().enumerate() {
            let mut update = json!({"sessionUpdate":"user_message_chunk","content":part});
            if let Some(pair) = &nodes {
                update["_meta"]["dotsCli"] = pair.meta(true)
            }
            tx.execute(
                "INSERT INTO events(session,payload) VALUES(?,?)",
                params![id, update.to_string()],
            )?;
            if let Some(n) = &nodes {
                if i == 0 {
                    tx.execute(
                        "INSERT INTO event_nodes VALUES(?,?,?,?,?,'open')",
                        params![tx.last_insert_rowid(), id, n.user, n.parent, n.reply],
                    )?;
                }
            }
        }
        tx.commit()?;
        Ok(resume.or(nodes))
    }
    pub fn confirm(&self, id: &str, pair: &NodePair) -> rusqlite::Result<()> {
        self.db.lock().unwrap().execute("UPDATE event_nodes SET status='confirmed' WHERE session=? AND node_id=? AND reply_node_id=?",params![id,pair.user,pair.reply])?;
        Ok(())
    }
    pub fn append(&self, id: &str, update: &Value) -> rusqlite::Result<()> {
        self.db.lock().unwrap().execute(
            "INSERT INTO events(session,payload) VALUES(?,?)",
            params![id, update.to_string()],
        )?;
        Ok(())
    }
    pub fn finish(&self, id: &str, state: &str) -> rusqlite::Result<()> {
        self.db
            .lock()
            .unwrap()
            .execute("UPDATE sessions SET state=? WHERE id=?", params![state, id])?;
        Ok(())
    }
    pub fn replay(
        &self,
        id: &str,
        mut emit: impl FnMut(Value) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut seq = 0i64;
        let mut replies = HashSet::new();
        loop {
            // Release the database before writing to a potentially slow client.
            let next: Option<(i64, String)> = self
                .db
                .lock()
                .unwrap()
                .query_row(
                    "SELECT seq,payload FROM events WHERE session=? AND seq>? ORDER BY seq LIMIT 1",
                    params![id, seq],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(io::Error::other)?;
            let Some((n, raw)) = next else { return Ok(()) };
            let mut event: Value = serde_json::from_str(&raw)?;
            // rc.1 omitted the separator on the first chunk after manual
            // continuation. Only repair the replay view of a repeated reply
            // pair in this session. Control replies have their own nodes.
            if event["sessionUpdate"] == "agent_message_chunk" {
                let link = &event["_meta"]["dotsCli"];
                if let (Some(node), Some(parent), Some(text)) = (
                    link["nodeId"].as_str(),
                    link["parentNodeId"].as_str(),
                    event["content"]["text"].as_str(),
                ) {
                    if !replies.insert((node.to_owned(), parent.to_owned()))
                        && !text.starts_with("\n\n")
                    {
                        event["content"]["text"] = json!(format!("\n\n{text}"));
                    }
                }
            }
            emit(event)?;
            seq = n;
        }
    }
}

impl History {
    /// The journal and ACP history are separate stores. Repair only the
    /// missing suffix of the exact user/reply pair. Never synthesize a user.
    pub(crate) fn reconcile(
        &self,
        id: &str,
        saved: &crate::continuity::SavedReply,
    ) -> rusqlite::Result<bool> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let n = &saved.nodes;
        let Some(start)=tx.query_row(
            "SELECT seq FROM event_nodes WHERE session=? AND node_id=? AND reply_node_id=? AND status='open'",
            params![id,n.user,n.reply],|r|r.get::<_,i64>(0)).optional()? else{return Ok(false)};
        let seen = {
            let mut stmt=tx.prepare("SELECT json_extract(payload,'$.content.text') FROM events
                 WHERE session=? AND seq>? AND json_extract(payload,'$.sessionUpdate')='agent_message_chunk'
                 AND json_extract(payload,'$._meta.dotsCli.nodeId')=?
                 AND json_extract(payload,'$._meta.dotsCli.parentNodeId')=? ORDER BY seq")?;
            let mut rows = stmt.query(params![id, start, n.reply, n.user])?;
            let mut count = 0;
            while let Some(row) = rows.next()? {
                let text: String = row.get(0)?;
                if !saved.parts.get(count).is_some_and(|part| {
                    text == *part || (count > 0 && text.strip_prefix("\n\n") == Some(part))
                }) {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                count += 1;
            }
            count
        };
        for (i, body) in saved.parts.iter().enumerate().skip(seen) {
            let text = if i == 0 {
                body.clone()
            } else {
                format!("\n\n{body}")
            };
            let update = json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text},"_meta":{"dotsCli":n.meta(false)}});
            tx.execute(
                "INSERT INTO events(session,payload) VALUES(?,?)",
                params![id, update.to_string()],
            )?;
        }
        if saved.complete {
            tx.execute(
                "UPDATE event_nodes SET status='confirmed' WHERE seq=?",
                [start],
            )?;
        }
        tx.commit()?;
        Ok(saved.complete)
    }
}
