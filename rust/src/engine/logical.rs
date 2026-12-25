//! Submission policy for logical turns. The channel is held until every
//! readback and every native attempt in this ACP request has finished.
use super::*;
use crate::{
    continuity::{Limits, NodePair},
    framing::Correlation,
    journal::{self, Attempt, Checkpoint, InputPlan},
    transport::{Channel, Flow, TransportPolicy},
};
use std::time::Instant;

pub(super) struct Conversation<'a> {
    engine: &'a NativeEngine,
    owner: &'a Receipt,
    cwd: &'a Path,
    cancel: &'a AtomicBool,
    dispatch: &'a AtomicBool,
    emit: &'a mut dyn FnMut(Part),
    suggest: bool,
    suggestion: Option<String>,
    policy: TransportPolicy,
    images: Vec<crate::prompt::Image>,
    limits: Limits,
    channel: Channel,
}

impl NativeEngine {
    pub(super) fn profile(&self) -> String {
        crate::continuity::digest(format!(
            "{}:{}:{:?}",
            self.t3_compat, self.store.provider, self.transport.isolated_profile
        ))
    }
}

pub(super) fn stage_images(
    root: &Path,
    images: &[crate::prompt::Image],
) -> Result<(tempfile::TempDir, Vec<PathBuf>), String> {
    let fail = |_: std::io::Error| "Unable to stage attachments. Nothing was sent.".to_string();
    let dir = tempfile::tempdir_in(root).map_err(fail)?;
    let mut paths = Vec::new();
    for (i, image) in images.iter().enumerate() {
        let suffix = match image.mime.as_str() {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            _ => return Err("Unsupported attachment.".into()),
        };
        let path = dir.path().join(format!("{i}.{suffix}"));
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(fail)?;
        f.write_all(&image.bytes).map_err(fail)?;
        paths.push(path);
    }
    Ok((dir, paths))
}

pub(super) fn verify_attachments(
    engine: &NativeEngine,
    owner: &Receipt,
    paths: &[PathBuf],
    images: &[crate::prompt::Image],
) -> Result<(), Failure> {
    let invalid = || {
        Failure::before(
            41,
            "Attachment changed before submit. No further data was sent.",
        )
    };
    if paths.len() != images.len() {
        return Err(invalid());
    }
    if !images.is_empty() && engine.t3_compat {
        engine
            .store
            .verify_saved(
                owner,
                owner.authorization.as_ref().ok_or_else(invalid)?,
                images,
            )
            .map_err(|_| invalid())?;
    }
    verify_paths(paths, images)
}
fn verify_paths(paths: &[PathBuf], images: &[crate::prompt::Image]) -> Result<(), Failure> {
    let invalid = || {
        Failure::before(
            41,
            "Staged attachment changed before submit. No further data was sent.",
        )
    };
    if paths.len() != images.len() {
        return Err(invalid());
    }
    for (path, image) in paths.iter().zip(images) {
        crate::attachments::verify_file(path, image).map_err(|_| invalid())?;
    }
    Ok(())
}

fn check_owner(engine: &NativeEngine, owner: &Receipt) -> Result<String, Failure> {
    if !engine.t3_compat {
        return Ok(owner.body.clone());
    }
    engine.store.prepare_body(owner, true).map_err(|_| {
        Failure::before(
            41,
            "T3 owner request changed before submit. Nothing was sent.",
        )
    })
}

fn verify_input(engine: &NativeEngine, owner: &Receipt, plan: &InputPlan) -> Result<(), Failure> {
    let invalid = || {
        Failure::before(
            41,
            "Staged input owner or attachment changed. No further fragment was submitted.",
        )
    };
    if engine.t3_compat {
        engine.store.verify_current(owner).map_err(|_| invalid())?;
        engine
            .store
            .verify_saved(
                owner,
                plan.owner.as_ref().ok_or_else(invalid)?,
                &plan.images,
            )
            .map_err(|_| invalid())?;
        if !owner.body.trim().eq_ignore_ascii_case("dots continue")
            && check_owner(engine, owner)? != plan.body
        {
            return Err(invalid());
        }
    } else if plan.owner.is_some() {
        return Err(invalid());
    }
    Ok(())
}

fn cp_for(r: &Receipt) -> Result<Checkpoint, String> {
    journal::lookup(r)?.ok_or_else(|| "Missing reply checkpoint. Nothing was resent.".to_string())
}

pub(super) fn readback_failure(root: &Receipt, failure: &Failure) -> Result<(), Failure> {
    if failure.code != 46 {
        return Ok(());
    }
    let (status, limit) = if failure.message.contains("transport limit") {
        ("budget_reached", Some(crate::continuity::reply_limit()))
    } else {
        ("conflict", None)
    };
    journal::stop(root, status, limit)
        .map_err(|_| Failure::after("Could not save readback status. Delivery unconfirmed."))
}

pub(super) fn record_error(e: String) -> Failure {
    if e.contains("transport limit") {
        Failure::integrity("Combined reply exceeds the transport limit. Saved prefix preserved.")
    } else if e.contains("Repeated reply ending") {
        Failure {
            code: 55,
            message: "Repeated reply ending. Stopped continuation.",
            may_have_sent: true,
        }
    } else if e.contains("Conflicting") {
        Failure::integrity("Conflicting native reply. Saved evidence preserved.")
    } else {
        Failure::after("Could not persist Dot reply. Delivery unconfirmed.")
    }
}

impl<'a> Conversation<'a> {
    pub(super) fn new(
        engine: &'a NativeEngine,
        owner: &'a Receipt,
        request: Execution<'a>,
        emit: &'a mut dyn FnMut(Part),
    ) -> Result<Self, String> {
        let policy = TransportPolicy::from_env().map_err(|e| e.message)?;
        let limits = Limits::from_env()?;
        let channel = engine
            .transport
            .channel(request.cancel, true, policy)
            .map_err(|e| e.message)?;
        Ok(Self {
            engine,
            owner,
            images: request.prompt.images,
            cwd: request.cwd,
            cancel: request.cancel,
            dispatch: request.dispatch,
            emit,
            suggest: request.suggest,
            suggestion: None,
            policy,
            limits,
            channel,
        })
    }

    pub(super) fn execute(mut self, provided: Option<&NodePair>) -> Result<Option<String>, String> {
        let profile = self.engine.profile();
        let manual = self.owner.body.trim().eq_ignore_ascii_case("dots continue");
        let mut root = self.owner.clone();
        let session = root.session.as_deref().ok_or("Missing logical session.")?;
        let mut command = None;
        let mut remaining = self.limits.auto_continue_max_rounds;
        if manual {
            if self.engine.t3_compat {
                self.engine.store.verify_current(self.owner)?
            }
            let saved = journal::pending(&root.journal, session, &profile, Some(&root.thread))?
                .ok_or("No paused reply or input in this session. Nothing was sent.")?;
            if provided.is_some_and(|n| n.reply != saved.nodes.reply) {
                return Err("The paused reply changed while waiting. Nothing was resent.".into());
            }
            if saved
                .blocked_at
                .is_some_and(|n| self.limits.max_reply_bytes <= n)
            {
                return Err(
                    "Reply byte limit reached. Raise DOTS_ACP_MAX_REPLY_BYTES before recovery."
                        .into(),
                );
            }
            root.run = saved.run.clone();
            root.correlation = Some(saved.correlation.clone());
            command = self
                .owner
                .authorization
                .as_ref()
                .map(|a| a.message_id.as_str());
            if saved.is_input() {
                let plan = InputPlan::load(&root, &saved)?;
                if self.stage(&mut root, &saved.nodes, plan, &mut command)? {
                    return Ok(self.suggestion);
                }
            } else if saved.last == 0 {
                return Err("Delivery unconfirmed. Use dots recover. Nothing was resent.".into());
            } else {
                // Resuming staged input consumes the explicit command. An extra
                // reply round is authorized only by resuming an existing reply.
                remaining += 1;
            }
        } else {
            let nodes = journal::attach(&root, provided, &profile)?;
            let body = match check_owner(self.engine, self.owner) {
                Ok(body) => body,
                Err(err) => {
                    journal::stop(&root, "cancelled", None)?;
                    return Err(err.message.into());
                }
            };
            let limit = self.limits.input_chunk_chars;
            if limit != 0 && body.chars().count() > limit {
                let plan = match InputPlan::save(
                    &root,
                    &nodes,
                    body,
                    std::mem::take(&mut self.images),
                    limit,
                ) {
                    Ok(plan) => plan,
                    Err(e) => {
                        journal::stop(&root, "cancelled", None)?;
                        return Err(e);
                    }
                };
                if self.stage(&mut root, &nodes, plan, &mut command)? {
                    return Ok(self.suggestion);
                }
            } else {
                let (_temp, paths) = stage_images(&self.engine.store.state.root, &self.images)?;
                let flow = Flow {
                    nodes: &nodes,
                    attempt: Attempt {
                        kind: "turn",
                        start: 1,
                        stage: None,
                        command: None,
                    },
                    prior: None,
                    chunk: None,
                };
                if self.submit(&root, &body, &paths, &flow, None)? {
                    return Ok(self.suggestion);
                }
            }
        }

        loop {
            let prior = cp_for(&root)?;
            if remaining == 0 {
                let status = if self.limits.auto_continue_max_rounds > 0 {
                    "budget_reached"
                } else {
                    "paused_more"
                };
                journal::stop(&root, status, None)?;
                return Err("Reply paused after MORE. Use dots continue to resume.".into());
            }
            self.can_continue()?;
            let (observed, idle) = self.scan(&root, true)?;
            let matched = observed
                .iter()
                .any(|p| p.index.is_some_and(|i| i >= prior.start && i >= prior.last));
            if self.merge(&root, observed.clone())? {
                return Ok(self.suggestion);
            }
            let prior = cp_for(&root)?;
            if !matched
                || !idle
                || prior.last < prior.start
                || prior.last >= 999
                || prior.status == "conflict"
            {
                return Err("No matching idle MORE for the latest attempt. Delivery unconfirmed. Nothing was resent.".into());
            }
            let saved = receipt::recover(&root, true)?
                .ok_or("Missing saved reply.")?
                .1;
            if saved.len() != usize::from(prior.last) || saved.iter().any(|p| p.final_part) {
                return Err("Missing or conflicting parts. Nothing was resent.".into());
            }
            let size = saved.iter().map(|p| p.body.len() + 2).sum::<usize>();
            if size >= self.limits.max_reply_bytes {
                journal::stop(&root, "budget_reached", Some(self.limits.max_reply_bytes))?;
                return Err("Reply byte limit reached. Saved prefix preserved.".into());
            }
            self.can_continue()?;
            self.channel.late = observed;
            let mut next = root.clone();
            next.correlation = Some(Correlation::random());
            next.steer_from = None;
            next.lineage.clear();
            let flow = Flow {
                nodes: &prior.nodes,
                attempt: Attempt {
                    kind: "continue",
                    start: prior.last + 1,
                    stage: None,
                    command: command.take(),
                },
                prior: Some(&prior),
                chunk: None,
            };
            let completed = self.submit(
                &next,
                "Continue the unfinished reply for this session.",
                &[],
                &flow,
                None,
            )?;
            if completed {
                return Ok(self.suggestion);
            }
            root = next;
            remaining -= 1;
        }
    }

    fn stage(
        &mut self,
        r: &mut Receipt,
        nodes: &NodePair,
        plan: InputPlan,
        command: &mut Option<&str>,
    ) -> Result<bool, String> {
        let parts = crate::continuity::split_input(&plan.body, plan.limit)?;
        let total = parts.len();
        let saved = cp_for(r)?;
        let mut acknowledged = plan.acked;
        if saved.is_input() {
            let previous = saved.stage.ok_or("Missing input fragment number.")?;
            if previous > acknowledged {
                self.check_input(&plan)?;
                let (evidence, idle) = self.scan(r, true)?;
                if evidence.len() != 1 || !idle {
                    return Err(
                        "Matching input ACK not found. Delivery unconfirmed. Nothing was resent."
                            .into(),
                    );
                }
                plan.acknowledge(r, previous, total, &evidence[0])?;
                acknowledged = previous;
            }
            self.engine
                .store
                .state
                .clear_active(&saved.correlation)
                .map_err(|_| "Cannot reconcile input ACK.")?;
        }
        let (_temp, paths) = stage_images(&self.engine.store.state.root, &plan.images)?;
        for (i, body) in parts.iter().enumerate().skip(acknowledged) {
            self.can_continue()?;
            let index = i + 1;
            let final_stage = index == total;
            if index > 1 {
                r.correlation = Some(Correlation::random());
                r.steer_from = None;
                r.lineage.clear();
            }
            let flow = Flow {
                nodes,
                attempt: Attempt {
                    kind: if final_stage { "final_input" } else { "input" },
                    start: 1,
                    stage: Some(index),
                    command: command.take(),
                },
                prior: None,
                chunk: Some((&plan.group, index, total)),
            };
            let outcome=self.submit(r,body,if final_stage{&paths}else{&[]},&flow,Some(&plan)).map_err(|e|{
                if index>1 && e.to_ascii_lowercase().contains("nothing was sent") {
                    "Earlier fragments were acknowledged. The next fragment was not submitted. Use dots continue to resume.".to_owned()
                }else{e}
            })?;
            if final_stage {
                return Ok(outcome);
            }
        }
        Err("No remaining input fragments. Nothing was resent.".into())
    }

    fn check_input(&self, plan: &InputPlan) -> Result<(), String> {
        verify_input(self.engine, self.owner, plan).map_err(|e| e.message.to_owned())
    }
    fn can_continue(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::Acquire) {
            return Err("Cancelled".into());
        }
        if Instant::now() >= self.channel.deadline {
            return Err("Overall turn deadline reached. Saved prefix preserved.".into());
        }
        if self.engine.t3_compat {
            self.engine.store.verify_current(self.owner)?
        }
        Ok(())
    }

    fn scan(&mut self, root: &Receipt, strict: bool) -> Result<(Vec<Part>, bool), String> {
        self.channel.disconnect();
        self.engine
            .transport
            .scan(self.cwd, root, self.cancel, self.channel.deadline, strict)
            .map_err(|failure| {
                readback_failure(root, &failure)
                    .err()
                    .unwrap_or(failure)
                    .message
                    .to_string()
            })
    }

    /// Reconcile a complete observed snapshot before publishing any suffix.
    fn merge(&mut self, r: &Receipt, mut parts: Vec<Part>) -> Result<bool, String> {
        if parts.is_empty() {
            return Ok(false);
        }
        let known = cp_for(r)?;
        let mut suggestion = None;
        for p in &mut parts {
            if p.final_part {
                (p.body, suggestion) = split_suggestion(&p.body, &known.correlation.head);
            }
        }
        let complete = receipt::record_batch(r, &parts).inspect_err(|e| {
            if e.contains("Conflicting") {
                let _ = journal::stop(r, "conflict", None);
            }
            if e.contains("transport limit") {
                let _ = journal::stop(r, "budget_reached", Some(self.limits.max_reply_bytes));
            }
        })?;
        if complete {
            self.engine
                .store
                .state
                .clear_active(&known.correlation)
                .map_err(|_| "Final saved. Could not clear local evidence marker.")?;
            if self.suggest {
                self.suggestion = suggestion
            }
        }
        // The gap just filled may expose a previously persisted later part.
        // Publish the newly contiguous suffix in order, including that part.
        let saved = receipt::recover(r, true)?
            .ok_or("Missing committed reply.")?
            .1;
        let mut next = known.last + 1;
        for part in saved {
            if part.index == Some(next) && !self.cancel.load(Ordering::Acquire) {
                (self.emit)(part);
                next += 1;
            }
        }
        Ok(complete)
    }

    fn submit(
        &mut self,
        r: &Receipt,
        body: &str,
        images: &[PathBuf],
        flow: &Flow<'_>,
        plan: Option<&InputPlan>,
    ) -> Result<bool, String> {
        let correlation = r.correlation.as_ref().ok_or("Missing correlation.")?;
        let engine = self.engine;
        let owner = self.owner;
        let mut suggestion = None;
        let result = engine.transport.send_locked(
            SendRequest {
                cwd: self.cwd,
                receipt: r,
                images,
                suggest: self.suggest && flow.attempt.kind != "input",
                logical: true,
                cancel: self.cancel,
                dispatch: self.dispatch,
            },
            || {
                if let Some(plan) = plan {
                    verify_input(engine, owner, plan)?;
                    if flow.attempt.kind == "final_input" {
                        verify_paths(images, &plan.images)?
                    }
                } else if flow.prior.is_some() {
                    if engine.t3_compat {
                        engine.store.verify_current(owner).map_err(|_| {
                            Failure::before(
                                41,
                                "T3 owner request changed before submit. Nothing was sent.",
                            )
                        })?
                    }
                } else {
                    verify_attachments(engine, owner, images, &self.images)?;
                    if check_owner(engine, owner)? != body {
                        return Err(Failure::before(
                            41,
                            "T3 owner context changed before submit. Nothing was sent.",
                        ));
                    }
                }
                Ok(body.to_owned())
            },
            |mut part| {
                if let (Some(input), Some((_, index, total))) = (plan, flow.chunk) {
                    if index < total {
                        return input.acknowledge(r, index, total, &part).map_err(|_| {
                            Failure::integrity(
                                "Input ACK did not match. No later fragment was submitted.",
                            )
                        });
                    }
                }
                if part.final_part {
                    (part.body, suggestion) = split_suggestion(&part.body, &correlation.head);
                }
                receipt::record(r, &part).map_err(record_error)?;
                if !self.cancel.load(Ordering::Acquire) {
                    (self.emit)(part)
                }
                Ok(())
            },
            self.policy,
            &mut self.channel,
            Some(flow),
        );
        match result {
            Ok(()) => {
                if self.suggest {
                    self.suggestion = suggestion
                }
                Ok(true)
            }
            Err(failure) if flow.attempt.kind == "input" => {
                if failure.may_have_sent {
                    journal::stop(
                        r,
                        if failure.code == 46 {
                            "conflict"
                        } else {
                            "input_uncertain"
                        },
                        None,
                    )?;
                } else if flow.attempt.stage == Some(1) {
                    journal::stop(r, "cancelled", None)?;
                }
                Err(if failure.code == 46 {
                    "Input ACK did not match. Staging stopped.".into()
                } else if failure.may_have_sent {
                    "Input ACK unconfirmed. Use dots continue to check delivery. Nothing was resent.".into()
                } else {
                    failure.message.into()
                })
            }
            Err(failure) if failure.code == 53 => {
                let mut previous = r.clone();
                previous.correlation = Some(cp_for(r)?.correlation);
                let late = std::mem::take(&mut self.channel.late);
                if self.merge(&previous, late)? {
                    Ok(true)
                } else {
                    Err(failure.message.into())
                }
            }
            Err(failure) if failure.code == 54 => {
                journal::stop(r, "paused_more", None)?;
                Ok(false)
            }
            Err(failure) => {
                let saved = cp_for(r)?;
                if !failure.may_have_sent && flow.attempt.stage.is_some_and(|i| i > 1) {
                    return Err(failure.message.into());
                }
                let overflow = failure.code == 46 && failure.message.contains("transport limit");
                let status = if overflow {
                    "budget_reached"
                } else if failure.code == 46 {
                    "conflict"
                } else if !failure.may_have_sent && flow.prior.is_none() {
                    "cancelled"
                } else if failure.code == 55 || saved.last >= saved.start {
                    "paused_more"
                } else {
                    "uncertain"
                };
                if failure.may_have_sent || flow.prior.is_none() || failure.code == 46 {
                    journal::stop(r, status, overflow.then_some(self.limits.max_reply_bytes))?;
                }
                if failure.may_have_sent
                    && !matches!(failure.code, 46 | 55 | 61..=64)
                    && !self.cancel.load(Ordering::Acquire)
                    && Instant::now() < self.channel.deadline
                {
                    if let Ok((parts, _)) = self.scan(r, false) {
                        if self.merge(r, parts)? {
                            return Ok(true);
                        }
                    }
                }
                Err(failure.message.into())
            }
        }
    }
}
