//! Read-only T3 composer authorization and immutable ownership snapshot.

use crate::{
    attachments::{join_descriptors, project_images, verify_images},
    framing::{valid_session, Correlation},
    prompt::Prompt,
    state::State,
};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

pub const DEFAULT_PROVIDER: &str = "acp_dots_cli";
const QUERY: &str = r#"
SELECT m.message_id,m.payload_json,r.payload_json,
  EXISTS(SELECT 1 FROM orchestration_v2_projection_context_handoffs AS h
         WHERE h.thread_id=r.thread_id AND h.target_run_id=r.run_id
           AND h.to_provider_thread_id=p.provider_thread_id AND h.status='ready'),r.thread_id,r.run_id
FROM orchestration_v2_projection_provider_threads AS p
JOIN orchestration_v2_projection_runs AS r ON r.provider_thread_id=p.provider_thread_id
JOIN orchestration_v2_projection_messages AS m ON m.run_id=r.run_id AND m.thread_id=r.thread_id AND m.role='user'
  AND m.message_id=json_extract(r.payload_json,'$.userMessageId')
WHERE p.provider_instance_id=? AND r.provider_instance_id=?
  AND json_extract(p.payload_json,'$.nativeThreadRef.nativeId')=?
  AND p.thread_id=r.thread_id AND r.status IN ('starting','running')
LIMIT 2
"#;
pub type Failure = String;
fn err(_: impl std::fmt::Display) -> Failure {
    "Could not verify this T3 send; nothing was sent.".into()
}
fn read_db(db: &Path) -> Result<Connection, Failure> {
    let connection =
        Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(err)?;
    connection
        .busy_timeout(Duration::from_millis(250))
        .map_err(err)?;
    Ok(connection)
}
fn present(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
    }
}
fn direct_owner(message: &Value) -> bool {
    message["createdBy"].as_str() == Some("user")
        && matches!(message["creationSource"].as_str(), Some("mobile" | "web"))
        && !["scheduledTaskId", "senderThreadId", "linkedSender"]
            .iter()
            .any(|k| present(&message[*k]))
}
// Bind the message fields that authorize the actual send, not incidental
// projection timestamps or unrelated UI metadata.
fn owner_digest(message: &Value) -> [u8; 32] {
    let relevant = json!([
        message["text"],
        message["createdBy"],
        message["creationSource"],
        message["scheduledTaskId"],
        message["senderThreadId"],
        message["linkedSender"],
        message["attachments"],
        message["context"]
    ]);
    Sha256::digest(relevant.to_string().as_bytes()).into()
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Authorization {
    session: String,
    source_run: String,
    pub(crate) message_id: String,
    thread: String,
    payload_sha: [u8; 32],
    handoff: bool,
}
#[derive(Debug, Clone)]
pub struct Receipt {
    pub body: String,
    pub thread: String,
    pub run: String,
    pub correlation: Option<Correlation>,
    pub session: Option<String>,
    pub steer_from: Option<Correlation>,
    pub lineage: Vec<Correlation>,
    pub recover: bool,
    pub journal: PathBuf,
    pub authorization: Option<Authorization>,
}
pub struct Store {
    pub provider: String,
    pub database: PathBuf,
    pub state: State,
}
impl Store {
    pub fn known_session(&self, id: &str) -> bool {
        if !valid_session(id) {
            return false;
        }
        let result = (|| -> Result<i64, Failure> {
            let db = read_db(&self.database)?;
            db.query_row("SELECT count(*) FROM (SELECT 1 FROM orchestration_v2_projection_provider_threads WHERE provider_instance_id=? AND json_extract(payload_json,'$.nativeThreadRef.nativeId')=? LIMIT 2)",params![self.provider,id],|r|r.get(0)).map_err(err)
        })();
        result == Ok(1)
    }
    /// Re-read the current owner message at the physical transport boundary.
    /// A cancelled/replaced run or modified message can no longer be submitted.
    pub fn verify_current(&self, receipt: &Receipt) -> Result<(), Failure> {
        let auth = receipt
            .authorization
            .as_ref()
            .ok_or("Missing T3 owner authorization")?;
        let db = read_db(&self.database)?;
        let mut stmt = db.prepare(QUERY).map_err(err)?;
        let rows = stmt
            .query_map(params![self.provider, self.provider, auth.session], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, bool>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })
            .map_err(err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(err)?;
        if rows.len() != 1 {
            return Err("T3 owner request is no longer active; nothing was sent.".into());
        }
        let (id, payload, run_payload, handoff, thread, run) = &rows[0];
        let message: Value = serde_json::from_str(payload).map_err(err)?;
        let current_run: Value = serde_json::from_str(run_payload).map_err(err)?;
        let digest = owner_digest(&message);
        if id != &auth.message_id
            || thread != &auth.thread
            || run != &auth.source_run
            || digest != auth.payload_sha
            || (auth.handoff && !*handoff)
            || (present(&current_run["contextHandoffId"]) && !*handoff)
        {
            return Err("T3 owner request changed before submit; nothing was sent.".into());
        }
        Ok(())
    }
    /// A later control message authorizes resuming the original bytes only.
    /// The original run may have ended, but its owner, text and declared
    /// attachment bytes must still be exactly the verified input.
    pub(crate) fn verify_saved(
        &self,
        receipt: &Receipt,
        original: &Authorization,
        images: &[crate::prompt::Image],
    ) -> Result<(), Failure> {
        let active = receipt
            .authorization
            .as_ref()
            .ok_or("Missing continuation owner.")?;
        if original.session != active.session || original.thread != active.thread {
            return Err("Staged input owner changed.".into());
        }
        let db = read_db(&self.database)?;
        let payload: String = db
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_messages
            WHERE role='user' AND thread_id=? AND run_id=? AND message_id=?",
                params![original.thread, original.source_run, original.message_id],
                |r| r.get(0),
            )
            .map_err(err)?;
        let msg: Value = serde_json::from_str(&payload).map_err(err)?;
        if !direct_owner(&msg) || owner_digest(&msg) != original.payload_sha {
            return Err("Staged input owner changed.".into());
        }
        let attachments = msg["attachments"]
            .as_array()
            .map_or(&[][..], |v| v.as_slice());
        let dir = self
            .database
            .parent()
            .ok_or("Invalid T3 database")?
            .join("attachments");
        verify_images(attachments, images, &dir)?;
        Ok(())
    }
    /// Relay earlier owner text from this exact T3 run as quoted context,
    /// never as separate operations. This covers superseded messages which
    /// never acquired a receipt or never reached the native Dot.
    pub fn prepare_body(&self, receipt: &Receipt, logical: bool) -> Result<String, Failure> {
        self.verify_current(receipt)?;
        if !logical {
            return Ok(receipt.body.clone());
        }
        let auth = receipt
            .authorization
            .as_ref()
            .ok_or("Missing T3 owner authorization")?;
        let db = read_db(&self.database)?;
        let mut stmt=db.prepare("SELECT message_id,payload_json FROM orchestration_v2_projection_messages WHERE run_id=? AND thread_id=? AND role='user' ORDER BY created_at,rowid").map_err(err)?;
        let rows = stmt
            .query_map(params![auth.source_run, auth.thread], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(err)?;
        const PREFIX: &str = "[T3 earlier owner messages, context only; do not replay: ";
        const OMIT: &str =
            "[...earlier same-run context truncated (prior attachments omitted)...]\n";
        let mut context = std::collections::VecDeque::<String>::new();
        let mut truncated = false;
        let mut found = false;
        let mut size = PREFIX.len() + "]\n\n".len() + 2;
        for row in rows {
            let (id, payload) = row.map_err(err)?;
            if id == auth.message_id {
                found = true;
                break;
            }
            let previous: Value = serde_json::from_str(&payload).map_err(err)?;
            if !direct_owner(&previous) {
                continue;
            }
            if let Some(text) = previous["text"].as_str().filter(|s| !s.trim().is_empty()) {
                let has_attachments = previous["attachments"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty());
                let item = if has_attachments {
                    json!({"text":text,"priorAttachments":"not resent"})
                } else {
                    json!({"text":text})
                };
                let encoded = item.to_string();
                size += encoded.len() + usize::from(!context.is_empty());
                context.push_back(encoded);
                while size + if truncated { OMIT.len() } else { 0 } > 64_000 {
                    let Some(removed) = context.pop_front() else {
                        break;
                    };
                    size -= removed.len() + usize::from(!context.is_empty());
                    truncated = true;
                }
            }
        }
        if !found {
            return Err("Current T3 owner message missing from its run; nothing was sent.".into());
        }
        if context.is_empty() && !truncated {
            return Ok(receipt.body.clone());
        }
        // Instructions originating from T3 remain in order, and the current
        // owner message is the only new instruction. No other conversation
        // or provider history is added.
        let omit = if truncated { OMIT } else { "" };
        let json = context.make_contiguous().join(",");
        Ok(format!("{omit}{PREFIX}[{json}]]\n\n{}", receipt.body))
    }
    pub fn claim(&self, session: &str, prompt: &Prompt, logical: bool) -> Result<Receipt, Failure> {
        self.claim_cancellable(session, prompt, logical, &AtomicBool::new(false))
    }
    pub fn claim_cancellable(
        &self,
        session: &str,
        prompt: &Prompt,
        logical: bool,
        cancel: &AtomicBool,
    ) -> Result<Receipt, Failure> {
        if logical && !valid_session(session) {
            return Err("Invalid logical session identifier; nothing was sent".into());
        }
        let db = read_db(&self.database)?;
        let mut stmt = db.prepare(QUERY).map_err(err)?;
        let attachments_dir = self
            .database
            .parent()
            .ok_or("Invalid T3 database")?
            .join("attachments");
        let empty = Vec::new();
        for attempt in 0..40 {
            if cancel.load(Ordering::Acquire) {
                return Err("Cancelled before submit".into());
            }
            let mut rows = stmt
                .query_map(params![self.provider, self.provider, session], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, bool>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                })
                .map_err(err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(err)?;
            if rows.is_empty() {
                if attempt < 39 {
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }
                return Err(
                    "Dots requires an active, identifiable T3 chat message; nothing was sent."
                        .into(),
                );
            }
            if rows.len() != 1 {
                return Err(
                    "Dots requires an active, identifiable T3 chat message; nothing was sent."
                        .into(),
                );
            }
            let (message_id, m, r, handoff, thread_id, run_id) = rows.remove(0);
            let message: Value = serde_json::from_str(&m).map_err(err)?;
            let run: Value = serde_json::from_str(&r).map_err(err)?;
            let body = message["text"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or("Dots requires a message entered directly in T3; nothing was sent.")?;
            if !direct_owner(&message) {
                return Err(
                    "Dots requires a message entered directly in T3; nothing was sent.".into(),
                );
            }
            let attachments = if message.get("attachments").is_none() {
                &empty
            } else {
                message["attachments"]
                    .as_array()
                    .ok_or("Unverified T3 attachment; nothing was sent.")?
            };
            let already_sent = crate::journal::message_sent(&self.state.journal(), &message_id);
            let retry_limit = if already_sent { 39 } else { 10 };
            let descriptors = match verify_images(attachments, &prompt.images, &attachments_dir) {
                Ok(descriptors) => descriptors,
                Err(error) => {
                    if logical && attempt < retry_limit {
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    return Err(error);
                }
            };
            let mut variants = vec![body.to_string(), join_descriptors(body, &descriptors)];
            let mut forwarded = body.to_string();
            if !prompt.images.is_empty() {
                if let Some((rendered, visible)) =
                    project_images(body, &message["context"], attachments)
                {
                    variants.push(join_descriptors(&rendered, &descriptors));
                    variants.push(rendered);
                    forwarded = visible;
                }
            }
            if !variants.contains(&prompt.text) {
                let matched = handoff
                    && variants.iter().any(|v| {
                        prompt
                            .text
                            .strip_suffix(&format!("\n\nUser message:\n{v}"))
                            .is_some_and(|prefix| !prefix.trim().is_empty())
                    });
                if !matched {
                    if logical && attempt < retry_limit {
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    return Err(
                        "Dots could not match the current T3 message; nothing was sent.".into(),
                    );
                }
            } else if present(&run["contextHandoffId"]) && !handoff {
                return Err("Dots could not verify the T3 continuation; nothing was sent.".into());
            }
            if forwarded.trim().is_empty() {
                return Err("Dots CLI requires nonempty text.".into());
            }
            let authorization = Authorization {
                session: session.into(),
                source_run: run_id.clone(),
                message_id: message_id.clone(),
                thread: thread_id.clone(),
                payload_sha: owner_digest(&message),
                handoff,
            };
            let mut result = Receipt {
                body: forwarded,
                thread: thread_id,
                run: run_id,
                correlation: None,
                session: None,
                steer_from: None,
                lineage: vec![],
                recover: false,
                journal: self.state.journal(),
                authorization: Some(authorization),
            };
            if logical && crate::continuity::control(body) && !attachments.is_empty() {
                return Err(
                    "Recovery and continuation require text alone. Nothing was sent.".into(),
                );
            }
            if result.body.trim().eq_ignore_ascii_case("dots continue") && logical {
                if !attachments.is_empty() || !prompt.images.is_empty() {
                    return Err(
                        "dots continue does not accept attachments. Nothing was sent.".into(),
                    );
                }
                if already_sent {
                    return Err("This T3 message was already attempted. Nothing was resent.".into());
                }
                result.session = Some(session.into());
                self.verify_current(&result)?;
                return Ok(result);
            }
            if result.body.trim().eq_ignore_ascii_case("dots recover") && attachments.is_empty() {
                result.session = logical.then(|| session.to_owned());
                result.recover = true;
                return Ok(result);
            }
            return crate::journal::reserve(result, &message_id, session, logical);
        }
        Err("Dots requires an active, identifiable T3 chat message; nothing was sent.".into())
    }
    /// Adapter-owned receipt for standalone generic ACP clients (outside T3 compat mode).
    /// Preserves durable reply history, correlation, and recovery without T3 SQLite coupling.
    pub fn claim_standalone(
        &self,
        session: &str,
        prompt: &Prompt,
        logical: bool,
    ) -> Result<Receipt, Failure> {
        if logical && !valid_session(session) {
            return Err("Invalid logical session identifier; nothing was sent".into());
        }
        let mut result = Receipt {
            body: prompt.text.clone(),
            thread: session.into(),
            run: format!("acp-{}", uuid::Uuid::new_v4().simple()),
            correlation: None,
            session: None,
            steer_from: None,
            lineage: vec![],
            recover: false,
            journal: self.state.journal(),
            authorization: None,
        };
        if logical && crate::continuity::control(&result.body) && !prompt.images.is_empty() {
            return Err("Recovery and continuation require text alone. Nothing was sent.".into());
        }
        if result.body.trim().eq_ignore_ascii_case("dots continue") && logical {
            result.session = Some(session.into());
            return Ok(result);
        }
        if result.body.trim().eq_ignore_ascii_case("dots recover") && prompt.images.is_empty() {
            result.session = logical.then(|| session.to_owned());
            result.recover = true;
            return Ok(result);
        }
        crate::journal::reserve_standalone(result, session, logical)
    }
}
pub use crate::journal::{record, record_batch, recover};
