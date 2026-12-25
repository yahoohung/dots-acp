//! Native provider execution. No workflow, switching or model-level fallback.

mod logical;
use crate::{
    auth::NativeAuth,
    framing::Part,
    prompt::Prompt,
    receipt::{self, Receipt, Store},
    recovery,
    transport::{Failure, NativeTransport, SendRequest},
};
use regex::Regex;
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

pub struct Execution<'a> {
    pub session: &'a str,
    pub cwd: &'a Path,
    pub prompt: Prompt,
    pub logical: bool,
    pub suggest: bool,
    pub cancel: &'a AtomicBool,
    pub dispatch: &'a AtomicBool,
}

pub trait Backend: Send + Sync + 'static {
    fn auth_methods(&self, params: &serde_json::Value) -> serde_json::Value;
    fn auth_status(&self) -> Option<&'static str>;
    fn known_session(&self, id: &str) -> bool;
    /// Backends without persistent state keep history for this connection.
    fn history_path(&self) -> Option<PathBuf> {
        None
    }
    fn unresolved_delivery(&self, _session: &str) -> bool {
        false
    }
    fn has_remote_work(&self) -> bool {
        false
    }
    /// Link the committed ACP input to native framing, including any MCP rounds.
    fn execute_linked(
        &self,
        execution: Execution<'_>,
        _nodes: Option<&crate::continuity::NodePair>,
        emit: &mut dyn FnMut(Part),
    ) -> Result<Option<String>, String> {
        self.execute(execution, emit)
    }
    fn saved_reply(&self, _session: &str) -> Result<Option<crate::continuity::SavedReply>, String> {
        Ok(None)
    }
    fn paused_nodes(&self, _session: &str) -> Result<Option<crate::continuity::NodePair>, String> {
        Ok(None)
    }
    fn execute(
        &self,
        execution: Execution<'_>,
        emit: &mut dyn FnMut(Part),
    ) -> Result<Option<String>, String>;
}
pub struct NativeEngine {
    pub store: Store,
    pub transport: NativeTransport,
    pub auth: Option<NativeAuth>,
    pub t3_compat: bool,
}
fn split_suggestion(body: &str, head: &str) -> (String, Option<String>) {
    let Some((visible, metadata)) = body.trim_end().rsplit_once("\n\n") else {
        return (body.into(), None);
    };
    let Some(value) = metadata
        .strip_prefix("DOTS-NEXT-")
        .or_else(|| metadata.strip_prefix("T3-NEXT-"))
        .and_then(|tail| tail.strip_prefix(head))
        .and_then(|tail| tail.strip_prefix(':'))
    else {
        return (body.into(), None);
    };
    if visible.trim().is_empty() || metadata.contains('\n') {
        return (body.into(), None);
    }
    let value = value.trim();
    let controls = Regex::new(r"\p{C}").expect("valid Unicode category");
    let valid = (1..=120).contains(&value.chars().count())
        && value.chars().any(char::is_alphanumeric)
        && !["/", "`", "http://", "https://"]
            .iter()
            .any(|p| value.starts_with(p))
        && !controls.is_match(value);
    (visible.into(), valid.then(|| value.into()))
}

fn recovered_body(receipt: &Receipt, body: &str) -> String {
    let mut result = format!("Recovered original reply (no work was resent):\n\n{body}");
    if let (Some(c), Some(root)) = (receipt.correlation.as_ref(), receipt.journal.parent()) {
        let image = root
            .join("reply-images")
            .join(format!("{}-{}", c.head, c.tail))
            .join("Screenshot.png");
        if image.canonicalize().ok().as_ref() == Some(&image)
            && fs::metadata(&image)
                .is_ok_and(|m| m.is_file() && m.len() > 8 && m.len() <= 10 * 1024 * 1024)
        {
            use std::io::Read;
            let mut header = [0u8; 8];
            if OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&image)
                .and_then(|mut f| f.read_exact(&mut header))
                .is_ok()
                && header == *b"\x89PNG\r\n\x1a\n"
            {
                if let Some(path) = image
                    .to_str()
                    .filter(|s| !s.contains(['<', '>', '\r', '\n']))
                {
                    result.push_str(&format!("\n\n![Screenshot](<{path}>)"));
                }
            }
        }
    }
    result
}

impl NativeEngine {
    fn recover(
        &self,
        request: &Receipt,
        cwd: &Path,
        cancel: &AtomicBool,
        exact: bool,
    ) -> Result<Option<String>, String> {
        let Some((original, mut recorded)) =
            crate::journal::recover_scoped(request, exact, Some(&self.profile()))?
        else {
            if !exact
                && self
                    .transport
                    .state
                    .acquire(cancel, std::time::Instant::now(), false)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock)
            {
                return Err("Shared Dot terminal is busy. Try dots recover again once idle; nothing was resent.".into());
            }
            return Ok((!exact).then(||"Dot reply status unknown: no recoverable request was recorded in this session. Nothing was resent.".into()));
        };
        let checkpoint = crate::journal::lookup(&original)?;
        if let Some(cp) = &checkpoint {
            if cp.status == "conflict" {
                return Err("Conflicting reply evidence. Nothing was resent.".into());
            }
            if cp.is_input() {
                return Err("Input ACK unconfirmed. Use dots continue to check the staged input. Nothing was resent.".into());
            }
        }
        let mut added = Vec::new();
        if recovery::complete(&recorded) {
            // A crash may have occurred after committing FINAL but before
            // removing the active marker. Reconcile only the exact receipt.
            self.transport
                .reconcile_committed_final(&original, cancel)
                .map_err(|failure| failure.message.to_string())?;
        } else {
            self.transport
                .readback_with(
                    cwd,
                    &original,
                    cancel,
                    |snapshot| {
                        let mut normalized = snapshot.to_vec();
                        for part in &mut normalized {
                            if part.final_part {
                                if let Some(c) = original.correlation.as_ref() {
                                    part.body = split_suggestion(&part.body, &c.head).0;
                                }
                            }
                        }
                        // Commit the complete snapshot or nothing; do not clear
                        // the active marker before durable, validated evidence.
                        let complete = receipt::record_batch(&original, &normalized)
                            .map_err(logical::record_error)?;
                        for part in normalized {
                            if !recorded.iter().any(|saved| saved.index == part.index) {
                                added.push(part.clone());
                                recorded.push(part);
                            }
                        }
                        Ok(complete)
                    },
                    |failure| {
                        if checkpoint.is_some() {
                            logical::readback_failure(&original, failure)?;
                        }
                        Ok(())
                    },
                )
                .map_err(|failure| failure.message.to_string())?;
        }
        recorded.sort_by_key(|part| part.index);
        added.sort_by_key(|part| part.index);
        if recorded.iter().any(|part| part.final_part) {
            let rendered = recovery::render(&recorded)?;
            if exact {
                // Automatic recovery only resumes a complete sequence. All
                // prior recorded chunks have already been published in this
                // live turn; return the missing suffix, not the whole history.
                if !recovery::complete(&recorded) {
                    return Ok(None);
                }
                return Ok(Some(
                    added
                        .into_iter()
                        .map(|part| part.body)
                        .collect::<Vec<_>>()
                        .join("\n\n"),
                ));
            }
            return Ok(Some(recovered_body(&original, &rendered)));
        }
        if exact {
            return Ok(None);
        }
        if !recorded.is_empty() {
            Ok(Some(recovered_body(
                &original,
                &recovery::render(&recorded)?,
            )))
        } else {
            Ok(Some(
                "Dot reply status unknown: no matching reply is visible. Nothing was resent."
                    .into(),
            ))
        }
    }
}

impl Backend for NativeEngine {
    fn history_path(&self) -> Option<PathBuf> {
        use sha2::{Digest, Sha256};
        let provider = if self.t3_compat {
            &self.store.provider
        } else {
            "standalone"
        };
        let namespace = Sha256::digest(format!(
            "{}:{}:{}",
            self.t3_compat,
            provider,
            self.auth.is_some()
        ));
        Some(
            self.store
                .state
                .root
                .join(format!("acp-v1-{namespace:x}.sqlite")),
        )
    }
    fn unresolved_delivery(&self, session: &str) -> bool {
        let Ok(marker) = self.store.state.checked_active() else {
            return true;
        };
        crate::journal::unresolved(
            &self.store.state.journal(),
            session,
            marker.as_ref(),
            &self.profile(),
        )
        .unwrap_or(true)
    }
    fn has_remote_work(&self) -> bool {
        true
    }
    fn auth_methods(&self, params: &serde_json::Value) -> serde_json::Value {
        crate::auth::terminal_methods(
            params,
            self.auth
                .as_ref()
                .is_some_and(|a| crate::auth::native_present(&a.cli)),
        )
    }
    fn auth_status(&self) -> Option<&'static str> {
        match &self.auth {
            Some(auth) => Some(auth.status()),
            None if !self.t3_compat => {
                Some(crate::auth::check_login_status(&self.transport.cli, None))
            }
            None => None,
        }
    }
    fn known_session(&self, id: &str) -> bool {
        self.store.known_session(id)
    }
    fn execute(
        &self,
        execution: Execution<'_>,
        emit: &mut dyn FnMut(Part),
    ) -> Result<Option<String>, String> {
        self.execute_linked(execution, None, emit)
    }
    fn saved_reply(&self, session: &str) -> Result<Option<crate::continuity::SavedReply>, String> {
        crate::journal::saved_reply(&self.store.state.journal(), session, &self.profile())
    }
    fn paused_nodes(&self, session: &str) -> Result<Option<crate::continuity::NodePair>, String> {
        Ok(
            crate::journal::pending(&self.store.state.journal(), session, &self.profile(), None)?
                .map(|cp| cp.nodes),
        )
    }
    fn execute_linked(
        &self,
        execution: Execution<'_>,
        nodes: Option<&crate::continuity::NodePair>,
        emit: &mut dyn FnMut(Part),
    ) -> Result<Option<String>, String> {
        crate::transport::TransportPolicy::from_env().map_err(|e| e.message)?;
        let Execution {
            session,
            cwd,
            prompt,
            logical,
            suggest,
            cancel,
            dispatch,
        } = execution;
        let receipt = if self.t3_compat {
            self.store
                .claim_cancellable(session, &prompt, logical, cancel)?
        } else {
            let status = self
                .auth
                .as_ref()
                .map(NativeAuth::status)
                .unwrap_or_else(|| crate::auth::check_login_status(&self.transport.cli, None));
            match status {
                "chatgpt" => {}
                "signed_out" | "api_key_not_supported" => {
                    return Err(
                        "ChatGPT authentication required; run 'dots-acp login'. Nothing was sent."
                            .into(),
                    );
                }
                "unavailable" => {
                    return Err("Native ChatGPT / Codex CLI not found; nothing was sent.".into());
                }
                _ => {
                    return Err(
                        "Unable to verify native ChatGPT authentication; nothing was sent.".into(),
                    );
                }
            }
            self.store.claim_standalone(session, &prompt, logical)?
        };
        if cancel.load(Ordering::Acquire) {
            return Err("Cancelled before submit".into());
        }
        if receipt.recover {
            if let Some(body) = self.recover(&receipt, cwd, cancel, false)? {
                emit(Part {
                    index: Some(1),
                    final_part: true,
                    body,
                });
            }
            return Ok(None);
        }
        if logical {
            let request = Execution {
                session,
                cwd,
                prompt,
                logical,
                suggest,
                cancel,
                dispatch,
            };
            return logical::Conversation::new(self, &receipt, request, emit)?.execute(nodes);
        }
        let (_staged, paths) = logical::stage_images(&self.store.state.root, &prompt.images)?;
        let mut suggestion = None;
        let mut total = 0usize;
        let response = self.transport.send(
            SendRequest {
                cwd,
                receipt: &receipt,
                images: &paths,
                suggest,
                logical,
                cancel,
                dispatch,
            },
            || {
                logical::verify_attachments(self,&receipt,&paths,&prompt.images)?;
                if !self.t3_compat {
                    return Ok(receipt.body.clone());
                }
                self.store.prepare_body(&receipt, logical).map_err(|err| {
                    let message = if err.contains("exceeds the transport limit") {
                        "Prior same-run owner context exceeds the transport limit; nothing was sent."
                    } else if err.contains("changed before submit") {
                        "T3 owner request changed before submit; nothing was sent."
                    } else {
                        "T3 owner request is no longer current; nothing was sent."
                    };
                    Failure {
                        code: 41,
                        message,
                        may_have_sent: false,
                    }
                })
            },
            |mut part| {
                if part.final_part {
                    if let Some(c) = receipt.correlation.as_ref() {
                        let (body, next) = split_suggestion(&part.body, &c.head);
                        part.body = body;
                        if suggest {
                            suggestion = next;
                        }
                    }
                }
                total += part.body.len() + if total > 0 { 2 } else { 0 };
                if total > crate::continuity::reply_limit() {
                    return Err(Failure {
                        code: 46,
                        message: "Dots reply exceeded the transport limit.",
                        may_have_sent: true,
                    });
                }
                receipt::record(&receipt, &part).map_err(|_| Failure {
                    code: 45,
                    message: "Could not record Dot reply.",
                    may_have_sent: true,
                })?;
                if !cancel.load(Ordering::Acquire) {
                    emit(part);
                }
                Ok(())
            },
        );
        match response {
            Ok(()) => Ok(suggestion),
            Err(failure) => {
                if failure.may_have_sent
                    && !matches!(failure.code, 46 | 61..=64)
                    && !cancel.load(Ordering::Acquire)
                {
                    if let Ok(Some(body)) = self.recover(&receipt, cwd, cancel, true) {
                        if !body.is_empty() {
                            emit(Part {
                                index: Some(1),
                                final_part: true,
                                body,
                            });
                        }
                        return Ok(None);
                    }
                }
                Err(failure.message.into())
            }
        }
    }
}
