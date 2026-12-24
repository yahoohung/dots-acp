//! Durable, ordered ACP v1 events. Native delivery evidence stays in the receipt journal.
use crate::{framing::valid_session, state::private_open};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use std::{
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
            CREATE INDEX IF NOT EXISTS event_order ON events(session,seq);").map_err(io::Error::other)?;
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
    pub fn begin(&self, id: &str, parts: &[Value]) -> rusqlite::Result<()> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        tx.execute("UPDATE sessions SET state='unknown' WHERE id=?", [id])?;
        for part in parts {
            let update = json!({"sessionUpdate":"user_message_chunk","content":part});
            tx.execute(
                "INSERT INTO events(session,payload) VALUES(?,?)",
                params![id, update.to_string()],
            )?;
        }
        tx.commit()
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
            emit(serde_json::from_str(&raw)?)?;
            seq = n;
        }
    }
}
