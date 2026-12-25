//! Native CLI PTY: transport only. T3 retains workflow control.

use crate::{
    framing::{self, Capture, Part, Snapshot},
    pty_io::PtyIo,
    readiness::{self, Activity, EntryRetry},
    receipt::Receipt,
    state::State,
};
use portable_pty::{native_pty_system, Child, CommandBuilder, PtySize};
use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

#[derive(Debug)]
pub struct Failure {
    pub code: u8,
    pub message: &'static str,
    pub may_have_sent: bool,
}
impl Failure {
    fn before(code: u8, message: &'static str) -> Self {
        Self {
            code,
            message,
            may_have_sent: false,
        }
    }
    fn native(kind: crate::native_fault::Kind, submitted: bool) -> Self {
        Self {
            code: kind.code(),
            message: kind.message(submitted),
            may_have_sent: submitted,
        }
    }
    pub(crate) fn integrity(message: &'static str) -> Self {
        Self {
            code: 46,
            message,
            may_have_sent: true,
        }
    }
    pub(crate) fn after(message: &'static str) -> Self {
        Self {
            code: 45,
            message,
            may_have_sent: true,
        }
    }
}
#[derive(Clone)]
pub struct NativeTransport {
    pub cli: PathBuf,
    pub state: State,
    pub isolated_profile: Option<PathBuf>,
}
struct Terminal {
    // Rust drops fields in declaration order. Release the PTY master before
    // reaping the child so shutdown cannot wait on unread terminal output.
    io: PtyIo,
    _process: NativeProcess,
    #[cfg(test)]
    connection_attempt: usize,
    #[cfg(test)]
    retried: bool,
}
impl Terminal {
    fn start(cli: &Path, cwd: &Path, profile: Option<&Path>) -> Result<Self, Failure> {
        let fail = || {
            Failure::before(
                51,
                "Dot CLI closed before accepting input; nothing was sent.",
            )
        };
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 180,
                cols: 768,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|_| fail())?;
        let mut cmd = CommandBuilder::new(cli);
        cmd.env_clear();
        for key in ["HOME", "USER", "LOGNAME", "LANG", "LC_ALL"] {
            if let Some(v) = std::env::var_os(key) {
                cmd.env(key, v);
            }
        }
        cmd.env("PATH", "/opt/homebrew/bin:/usr/bin:/bin");
        cmd.env("TERM", "xterm-256color");
        if let Some(profile) = profile {
            cmd.env("CODEX_HOME", profile);
            cmd.args(["-c", "cli_auth_credentials_store=\"file\""]);
        }
        cmd.cwd(cwd);
        cmd.args([
            "-c",
            "tui.raw_output_mode=true",
            "--no-daemon",
            "--enable",
            "tui_dots",
            "--no-alt-screen",
        ]);
        let io = PtyIo::new(pair.master).map_err(|_| fail())?;
        let child = pair.slave.spawn_command(cmd).map_err(|_| fail())?;
        drop(pair.slave);
        Ok(Self {
            io,
            _process: NativeProcess(Some(child)),
            #[cfg(test)]
            connection_attempt: 0,
            #[cfg(test)]
            retried: false,
        })
    }
    fn write(&mut self, bytes: &[u8], cancel: &AtomicBool) -> io::Result<()> {
        self.io.write(bytes, cancel)
    }
    fn rows(&self) -> Vec<String> {
        self.io.rows()
    }
    fn history_rows(&mut self) -> Vec<String> {
        self.io.history_rows()
    }
    /// Navigate the upstream native transcript pager without submitting.
    /// Confirm both the Dot footer and transcript header before scrolling.
    fn older_reply_pages(
        &mut self,
        receipt: &Receipt,
        evidence: &mut Snapshot,
        cancel: &AtomicBool,
    ) -> Result<(), Failure> {
        let Some(c) = receipt.correlation.as_ref() else {
            return Ok(());
        };
        let ready = readiness::room_ready(&self.rows(), true)
            || self
                .wait(cancel, Duration::from_secs(3), |r| {
                    readiness::room_ready(r, true)
                })
                .unwrap_or(false);
        if !ready {
            return Ok(());
        }
        if self.write(b"\x14", cancel).is_err() {
            return Ok(());
        }
        let overlay = |rows: &[String]| {
            rows.first()
                .is_some_and(|r| r.contains("/ T R A N S C R I P T"))
        };
        let entered = self
            .wait(cancel, Duration::from_secs(3), overlay)
            .unwrap_or(false);
        if !entered {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(16);
        let mut unchanged = 0u8;
        for _ in 0..12 {
            if cancel.load(Ordering::Acquire) || Instant::now() >= deadline {
                break;
            }
            let rows = self.rows();
            if !overlay(&rows) {
                break;
            }
            let decoded = framing::transcript_parts(&rows, c, receipt.session.as_deref());
            evidence.observe(decoded).map_err(Failure::integrity)?;
            if evidence.complete() {
                break;
            }
            // Half-page overlap avoids cutting ordinary multipart frames at
            // viewport edges. Wait for new page content, including loading.
            if self.write(b"\x15", cancel).is_err() {
                break;
            }
            let changed = self
                .wait(cancel, Duration::from_secs(1), |next| {
                    overlay(next) && next != rows.as_slice()
                })
                .unwrap_or(false);
            let _ = self.read(Duration::from_millis(250), cancel);
            if !changed && self.rows() == rows {
                unchanged = unchanged.saturating_add(1);
                if unchanged >= 2 {
                    break;
                }
            } else {
                unchanged = 0;
            }
        }
        Ok(())
    }

    fn read(&mut self, window: Duration, cancel: &AtomicBool) -> io::Result<()> {
        self.io.read(window, cancel)
    }
    fn wait(
        &mut self,
        cancel: &AtomicBool,
        timeout: Duration,
        mut condition: impl FnMut(&[String]) -> bool,
    ) -> io::Result<bool> {
        let stop = Instant::now() + timeout;
        while Instant::now() < stop {
            self.read(Duration::from_millis(250), cancel)?;
            if condition(&self.rows()) {
                return Ok(true);
            }
        }
        Ok(false)
    }
    /// Opening /dot only confirms the picker, not the conversation snapshot.
    /// Reconnect a stale/unrecognized snapshot before staging any user content.
    fn wait_ready(
        &mut self,
        cancel: &AtomicBool,
        steer: bool,
        unknown_budget: Duration,
    ) -> Result<(), Failure> {
        let begin = Instant::now();
        let mut saw_working = false;
        let mut observed_fault = None;
        loop {
            let status = self.read(Duration::from_millis(250), cancel);
            if cancel.load(Ordering::Acquire) {
                return Err(Failure::before(41, "Cancelled before submit"));
            }
            let rows = self.rows();
            if status.is_ok() && readiness::empty_ready(&rows, steer) {
                return Ok(());
            }
            if status.is_ok()
                && readiness::room_ready(&rows, steer)
                && readiness::composer_visible(&rows, true)
            {
                return Err(Failure::before(
                    50,
                    "Dot composer is not empty; nothing was sent.",
                ));
            }
            if status.is_ok() && self.retry_rejected_entry(&rows, cancel)? {
                continue;
            }
            let fault = crate::native_fault::before(&rows);
            // On a reconnect old history may paint before the live footer.
            // Require a sustained error while not ready, or an exited CLI.
            if let Some(kind) = fault {
                let start = match observed_fault {
                    Some((previous, start)) if previous == kind => start,
                    _ => Instant::now(),
                };
                observed_fault = Some((kind, start));
                if status.is_err()
                    || start.elapsed() >= Duration::from_secs(2)
                        && readiness::activity(&rows) != Activity::Working
                        && !readiness::composer_visible(&rows, true)
                {
                    return Err(Failure::native(kind, false));
                }
            } else {
                observed_fault = None;
            }
            if status.is_err() {
                return Err(Failure::before(
                    44,
                    "Dot CLI did not become ready; nothing was sent.",
                ));
            }
            saw_working |= readiness::activity(&rows) == Activity::Working;
            let budget = if saw_working {
                Duration::from_secs(90)
            } else {
                unknown_budget
            };
            if begin.elapsed() >= budget {
                return Err(Failure::before(
                    if saw_working { 46 } else { 44 },
                    "Dot CLI did not become ready; nothing was sent.",
                ));
            }
        }
    }
    fn wait_native_entry(
        &mut self,
        cancel: &AtomicBool,
        timeout: Duration,
        condition: impl Fn(&[String]) -> bool,
        key: &[u8],
        missing: Failure,
    ) -> Result<(), Failure> {
        let stop = Instant::now() + timeout;
        while Instant::now() < stop {
            let status = self.read(Duration::from_millis(250), cancel);
            if cancel.load(Ordering::Acquire) {
                return Err(Failure::before(41, "Cancelled before submit"));
            }
            let rows = self.rows();
            if status.is_ok() && condition(&rows) && self.entry_key(key, cancel)? {
                return Ok(());
            }
            if let Some(kind) = crate::native_fault::before(&rows) {
                return Err(Failure::native(kind, false));
            }
            if status.is_err() {
                return Err(Failure::before(
                    51,
                    "Dot CLI closed before accepting input; nothing was sent.",
                ));
            }
        }
        Err(missing)
    }
    fn open_dot(&mut self, cancel: &AtomicBool) -> Result<(), Failure> {
        self.wait_native_entry(
            cancel,
            Duration::from_secs(20),
            readiness::coding_ready,
            b"/dot",
            Failure::before(
                47,
                "Dot CLI coding thread did not finish starting; nothing was sent.",
            ),
        )?;
        let retry = EntryRetry::arm(&self.rows());
        self.wait_native_entry(
            cancel,
            Duration::from_secs(6),
            readiness::dot_picker,
            b"\r",
            Failure::before(
                48,
                "Dot command picker did not confirm /dot; nothing was sent.",
            ),
        )?;
        self.io.entry = retry;
        Ok(())
    }

    fn entry_key(&mut self, key: &[u8], cancel: &AtomicBool) -> Result<bool, Failure> {
        self.io.entry_key(key, cancel).map_err(|_| {
            if cancel.load(Ordering::Acquire) {
                Failure::before(41, "Cancelled before submit")
            } else {
                Failure::before(51, "Dot CLI entry was interrupted; nothing was sent.")
            }
        })
    }

    // Advance by one key only. In particular, never wait for a retry picker
    // inside readback: the next paint may itself contain a matching FINAL.
    fn retry_rejected_entry(
        &mut self,
        rows: &[String],
        cancel: &AtomicBool,
    ) -> Result<bool, Failure> {
        self.io.entry.settle(rows);
        match self.io.entry {
            EntryRetry::Rejected if readiness::coding_ready(rows) => {
                if !self.entry_key(b"/dot", cancel)? {
                    return Ok(false);
                }
                self.io.entry = EntryRetry::WaitingForPicker;
                #[cfg(test)]
                {
                    self.retried = true;
                }
            }
            EntryRetry::WaitingForPicker if readiness::dot_picker(rows) => {
                if !self.entry_key(b"\r", cancel)? {
                    return Ok(false);
                }
                self.io.entry = EntryRetry::Disabled;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
fn paste_verified(
    terminal: &mut Terminal,
    body: &str,
    frame: &str,
    c: &crate::framing::Correlation,
    steer: bool,
    cancel: &AtomicBool,
) -> Result<(), Failure> {
    let fail = || Failure::before(50, "Dot draft was not confirmed; nothing was sent.");
    let draft_text = format!("{body}{frame}");
    // First require fresh paste evidence. Immediately before submission
    // verify all of the text, scope, frame and chips together.
    if draft_text.chars().count() <= readiness::NATIVE_LARGE_PASTE_CHARS {
        let proof = readiness::DraftProof::frame(c, &terminal.rows());
        terminal
            .write(
                &framing::paste_packet(&draft_text).map_err(|_| fail())?,
                cancel,
            )
            .map_err(|_| fail())?;
        if !terminal
            .wait(cancel, Duration::from_secs(5), |rows| {
                readiness::draft_ready(rows, steer) && proof.observed(rows)
            })
            .map_err(|_| fail())?
        {
            return Err(fail());
        }
    } else {
        let body_proof = readiness::DraftProof::body(body, &terminal.rows());
        terminal
            .write(&framing::paste_packet(body).map_err(|_| fail())?, cancel)
            .map_err(|_| fail())?;
        if !terminal
            .wait(cancel, Duration::from_secs(5), |rows| {
                readiness::draft_ready(rows, steer) && body_proof.observed(rows)
            })
            .map_err(|_| fail())?
        {
            return Err(fail());
        }
        let frame_proof = readiness::DraftProof::frame(c, &terminal.rows());
        terminal
            .write(&framing::paste_packet(frame).map_err(|_| fail())?, cancel)
            .map_err(|_| fail())?;
        if !terminal
            .wait(cancel, Duration::from_secs(5), |rows| {
                readiness::draft_ready(rows, steer)
                    && frame_proof.observed(rows)
                    && body_proof.observed(rows)
            })
            .map_err(|_| fail())?
        {
            return Err(fail());
        }
    }
    Ok(())
}
fn attachment_fail() -> Failure {
    Failure::before(
        50,
        "Dot image attachments were not confirmed; nothing was sent.",
    )
}
fn stage_images(
    terminal: &mut Terminal,
    images: &[PathBuf],
    cancel: &AtomicBool,
) -> Result<Vec<readiness::DraftProof>, Failure> {
    let baseline = terminal.rows();
    let image_proofs: Vec<_> = (1..=images.len())
        .map(|i| readiness::DraftProof::attachment(i, &baseline))
        .collect();
    for (i, path) in images.iter().enumerate() {
        let str_path = path.to_str().ok_or_else(attachment_fail)?;
        terminal
            .write(
                &framing::paste_packet(str_path).map_err(|_| attachment_fail())?,
                cancel,
            )
            .map_err(|_| attachment_fail())?;
        if !terminal
            .wait(cancel, Duration::from_secs(8), |r| {
                image_proofs[..=i].iter().all(|proof| proof.observed(r))
            })
            .map_err(|_| attachment_fail())?
        {
            return Err(attachment_fail());
        }
    }
    Ok(image_proofs)
}
fn confirm_images(
    terminal: &mut Terminal,
    proofs: &[readiness::DraftProof],
    visible_text: &str,
    steer: bool,
    cancel: &AtomicBool,
) -> Result<(), Failure> {
    if proofs.is_empty() {
        return Ok(());
    }
    terminal
        .read(Duration::from_millis(250), cancel)
        .map_err(|_| attachment_fail())?;
    let rows = terminal.rows();
    if !readiness::draft_ready(&rows, steer)
        || !proofs
            .iter()
            .all(|proof| proof.observed_beyond(&rows, visible_text))
    {
        return Err(attachment_fail());
    }
    Ok(())
}
struct NativeProcess(Option<Box<dyn Child + Send + Sync>>);

impl Drop for NativeProcess {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        // portable-pty escalates SIGHUP to SIGKILL after a short grace period.
        // macOS may still be tearing down the process. Never hold the shared
        // terminal lock or delay the ACP response on a blocking waitpid.
        let _ = child.kill();
        if !matches!(child.try_wait(), Ok(Some(_))) {
            let _ = std::thread::Builder::new()
                .name("dots-reaper".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub struct TransportPolicy {
    pub hard_limit: Duration,
    pub idle_without_final: Duration,
    pub unknown_without_progress: Duration,
}
impl Default for TransportPolicy {
    fn default() -> Self {
        Self {
            hard_limit: Duration::from_secs(3600),
            idle_without_final: Duration::from_secs(30),
            unknown_without_progress: Duration::from_secs(90),
        }
    }
}
impl TransportPolicy {
    pub fn from_env() -> Result<Self, Failure> {
        let mut p = Self::default();
        let get = |name: &str, min: u64, max: u64| -> Result<Option<Duration>, Failure> {
            match std::env::var(name) {
                Err(std::env::VarError::NotPresent) => Ok(None),
                Ok(v) => v
                    .parse::<u64>()
                    .ok()
                    .filter(|n| (*n >= min) && (*n <= max))
                    .map(|n| Some(Duration::from_secs(n)))
                    .ok_or(Failure::before(
                        41,
                        "Invalid Dot transport timeout configuration; nothing was sent.",
                    )),
                Err(_) => Err(Failure::before(
                    41,
                    "Invalid Dot transport timeout configuration; nothing was sent.",
                )),
            }
        };
        if let Some(v) = get("DOTS_ACP_TURN_TIMEOUT_S", 30, 14400)? {
            p.hard_limit = v
        }
        if let Some(v) = get("DOTS_ACP_IDLE_TIMEOUT_S", 5, 600)? {
            p.idle_without_final = v
        }
        if let Some(v) = get("DOTS_ACP_UNKNOWN_TIMEOUT_S", 5, 600)? {
            p.unknown_without_progress = v
        }
        Ok(p)
    }
}

pub struct SendRequest<'a> {
    pub cwd: &'a Path,
    pub receipt: &'a Receipt,
    pub images: &'a [PathBuf],
    pub suggest: bool,
    pub logical: bool,
    pub cancel: &'a AtomicBool,
    pub dispatch: &'a AtomicBool,
}
impl NativeTransport {
    /// A cold native snapshot can remain blank after a prior session closes.
    /// At most one pre-draft reconnect, using the existing 30s unknown-state
    /// budget split across two snapshots. Never reconnect a known busy turn,
    /// never paste or submit from this helper, and never retry after dispatch.
    fn connect_ready(
        &self,
        cwd: &Path,
        steer: bool,
        cancel: &AtomicBool,
    ) -> Result<Terminal, Failure> {
        for attempt in 0..2 {
            if cancel.load(Ordering::Acquire) {
                return Err(Failure::before(41, "Cancelled before submit"));
            }
            let result = Terminal::start(&self.cli, cwd, self.isolated_profile.as_deref())
                .and_then(|mut terminal| {
                    #[cfg(test)]
                    {
                        terminal.connection_attempt = attempt + 1;
                    }
                    terminal.open_dot(cancel)?;
                    terminal.wait_ready(
                        cancel,
                        steer,
                        Duration::from_secs(if attempt == 0 { 12 } else { 18 }),
                    )?;
                    Ok(terminal)
                });
            match result {
                Ok(terminal) => return Ok(terminal),
                Err(failure)
                    if attempt == 0
                        && matches!(failure.code, 44 | 47 | 48 | 51)
                        && !cancel.load(Ordering::Acquire) =>
                {
                    #[cfg(test)]
                    eprintln!("initial connection failed before draft: {}", failure.code);
                    continue;
                }
                Err(failure) => return Err(failure),
            }
        }
        unreachable!("two bounded connection attempts")
    }
    pub fn send(
        &self,
        request: SendRequest<'_>,
        prepare_body: impl Fn() -> Result<String, Failure>,
        emit: impl FnMut(Part) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        self.send_with_policy(request, prepare_body, emit, TransportPolicy::from_env()?)
    }
    pub fn send_with_policy(
        &self,
        request: SendRequest<'_>,
        prepare_body: impl Fn() -> Result<String, Failure>,
        mut emit: impl FnMut(Part) -> Result<(), Failure>,
        policy: TransportPolicy,
    ) -> Result<(), Failure> {
        let SendRequest {
            cwd,
            receipt,
            images,
            suggest,
            logical,
            cancel,
            dispatch,
        } = request;
        let c = receipt
            .correlation
            .as_ref()
            .ok_or_else(|| Failure::before(41, "Invalid receipt"))?;
        let _lock = self
            .state
            .acquire(cancel, Instant::now() + policy.hard_limit, logical)
            .map_err(|e| match e.kind() {
                io::ErrorKind::Interrupted => Failure::before(41, "Cancelled before submit"),
                io::ErrorKind::TimedOut => Failure::before(
                    52,
                    "Timed out waiting for shared Dot terminal; nothing was sent.",
                ),
                _ => Failure::before(
                    43,
                    "Another Dot CLI request has the terminal; nothing was sent.",
                ),
            })?;
        let current_body = prepare_body()?;
        let active = self.state.checked_active().map_err(|_| {
            Failure::before(50, "Cannot verify prior native turn; nothing was sent.")
        })?;
        let target = framing::resolve_steer(
            receipt.steer_from.as_ref(),
            &receipt.lineage,
            active.as_ref(),
            false,
        );
        let steer = target.is_some();
        let previous = target.as_ref().or(receipt.steer_from.as_ref());
        let frame = framing::reply_frame(c, receipt.session.as_deref(), suggest, previous)
            .map_err(|_| Failure::before(41, "Invalid reply correlation"))?;
        let draft_text = format!("{current_body}{frame}");
        // Validate all bytes before writing anything into the terminal.
        framing::paste_packet(&draft_text)
            .map_err(|_| Failure::before(41, "Invalid terminal text"))?;
        let mut terminal = self.connect_ready(cwd, steer, cancel)?;
        let trailer = readiness::editor_trailer(&terminal.rows()).to_vec();
        // A reconnect can take time. Do not stage a superseded request.
        if prepare_body()? != current_body {
            return Err(Failure::before(
                41,
                "T3 owner context changed before staging; nothing was sent.",
            ));
        }
        let draft_fail = || {
            Failure::before(
                50,
                "Dot composer was not ready to submit the draft; nothing was sent.",
            )
        };
        let image_proofs = stage_images(&mut terminal, images, cancel)?;
        paste_verified(&mut terminal, &current_body, &frame, c, steer, cancel)?;
        // Verify all chips after the final redraw, before the last owner
        // revalidation and before sending Enter. Literal labels in the
        // visible body do not count; long body pastes are folded.
        let visible = if current_body.chars().count() > readiness::NATIVE_LARGE_PASTE_CHARS {
            frame.as_str()
        } else {
            draft_text.as_str()
        };
        confirm_images(&mut terminal, &image_proofs, visible, steer, cancel)?;
        if cancel.load(Ordering::Acquire) {
            return Err(Failure::before(41, "Cancelled before submit"));
        }
        if let Some(previous) = active
            .as_ref()
            .filter(|_| receipt.journal == self.state.journal())
        {
            crate::journal::preserve_active(&receipt.journal, previous).map_err(|_| {
                Failure::before(
                    50,
                    "Cannot preserve the previous native turn; nothing was sent.",
                )
            })?;
        }
        // The marker covers a crash immediately before or after Enter. It
        // remains distinct from the post-write dispatch evidence.
        self.state.mark_active(c).map_err(|_| draft_fail())?;
        let submit = (|| {
            let stop = Instant::now() + Duration::from_secs(2);
            loop {
                let rows = terminal.rows();
                if !readiness::composer_visible(&rows, true) {
                    if let Some(kind) = crate::native_fault::before(&rows) {
                        return Err(Failure::native(kind, false));
                    }
                }
                if !readiness::coherent_draft(
                    &rows,
                    &trailer,
                    &current_body,
                    &frame,
                    images.len(),
                    steer,
                ) || !image_proofs
                    .iter()
                    .all(|proof| proof.observed_beyond(&rows, visible))
                {
                    return Err(draft_fail());
                }
                let mut prior_notices =
                    crate::native_fault::restored_notices(&terminal.history_rows(), c);
                prior_notices.extend(crate::native_fault::quoted_restored_notices(&current_body));
                if prepare_body()? != current_body {
                    return Err(Failure::before(
                        41,
                        "T3 owner context changed before submit; nothing was sent.",
                    ));
                }
                if cancel.load(Ordering::Acquire) {
                    return Err(Failure::before(41, "Cancelled before submit"));
                }
                if Instant::now() >= stop {
                    return Err(draft_fail());
                }
                // Unlike paste writes this one-byte write must never follow
                // unexamined PTY output. Recheck both screen and owner.
                if terminal
                    .io
                    .entry_key(b"\r", cancel)
                    .map_err(|_| draft_fail())?
                {
                    dispatch.store(true, Ordering::Release);
                    return Ok(prior_notices);
                }
                terminal
                    .read(Duration::from_millis(50), cancel)
                    .map_err(|_| draft_fail())?;
            }
        })();
        let prior_notices = match submit {
            Ok(notices) => notices,
            Err(failure) => {
                let restored = match active.as_ref() {
                    Some(previous) => self.state.mark_active(previous),
                    None => self.state.clear_active(c),
                };
                restored.map_err(|_| {
                    Failure::before(
                        50,
                        "Draft was not submitted; could not restore native receipt marker.",
                    )
                })?;
                return Err(failure);
            }
        };
        if receipt.journal == self.state.journal() {
            crate::journal::record_dispatch(receipt).map_err(|_| {
                Failure::after(
                    "Could not persist submit evidence; delivery unconfirmed. Nothing was resent.",
                )
            })?;
        }
        let deadline = Instant::now() + policy.hard_limit;
        let mut capture = Capture::default();
        let mut idle_since = None;
        let mut last_progress = Instant::now();
        while Instant::now() < deadline {
            let status = terminal.read(Duration::from_millis(250), cancel);
            // A single frame can scroll out of the visible terminal before
            // FINAL is rendered; parse retained scrollback as well.
            let rows = terminal.history_rows();
            let known_parts = capture.observed_count();
            for part in capture
                .consume(framing::parts(
                    rows.iter().map(String::as_str),
                    c,
                    receipt.session.as_deref(),
                ))
                .map_err(Failure::integrity)?
            {
                let final_part = part.final_part;
                emit(part)?;
                if final_part {
                    self.state.clear_active(c).map_err(|_| {
                        Failure::after("Final received; local state update failed.")
                    })?;
                    return Ok(());
                }
            }
            // An exact fresh native restored-draft notice is a send failure,
            // but even that cannot prove the remote request was not inserted.
            let notices = crate::native_fault::restored_notices(&rows, c);
            for kind in notices.iter().copied() {
                if notices.iter().filter(|n| **n == kind).count()
                    > prior_notices.iter().filter(|n| **n == kind).count()
                {
                    return Err(Failure::native(kind, true));
                }
            }
            let now = Instant::now();
            let visible = terminal.rows();
            // A spinner, clock or already observed frame is not progress.
            // New correlated parts count even if a gap delays publication.
            if capture.observed_count() > known_parts {
                last_progress = now;
            }
            match readiness::activity(&visible) {
                Activity::Idle => {
                    let start = *idle_since.get_or_insert(now);
                    if now.duration_since(start) >= policy.idle_without_final {
                        return Err(Failure::after("Native Dot is idle without a matching FINAL; delivery unconfirmed. Nothing was resent."));
                    }
                }
                Activity::Unknown => {
                    idle_since = None;
                    // Idle and unknown can alternate on a repaint. Neither
                    // constitutes progress or starts a fresh wait budget.
                    if now.duration_since(last_progress) >= policy.unknown_without_progress {
                        return Err(Failure::after("Native Dot activity and delivery are unconfirmed; no progress before timeout. Nothing was resent."));
                    }
                }
                Activity::Working => {
                    last_progress = now;
                    idle_since = None;
                }
            }
            if status.is_err() {
                return Err(Failure::after(
                    "Dot reply delivery unconfirmed; nothing was resent.",
                ));
            }
        }
        Err(Failure::after(
            "Dot reply delivery unconfirmed: overall wait limit reached. Nothing was resent.",
        ))
    }
    pub(crate) fn reconcile_committed_final(
        &self,
        receipt: &Receipt,
        cancel: &AtomicBool,
    ) -> Result<(), Failure> {
        let Some(c) = receipt.correlation.as_ref() else {
            return Ok(());
        };
        let Ok(_lock) = self.state.acquire(cancel, Instant::now(), false) else {
            return Ok(());
        };
        if self.state.read_active().as_ref() == Some(c)
            && crate::receipt::record_batch(receipt, &[]).map_err(|_| {
                Failure::after(
                    "Could not validate committed final receipt; local marker preserved.",
                )
            })?
        {
            self.state.clear_active(c).map_err(|_| {
                Failure::after("Final receipt committed; local marker update failed.")
            })?;
        }
        Ok(())
    }

    pub fn readback(
        &self,
        cwd: &Path,
        receipt: &Receipt,
        cancel: &AtomicBool,
    ) -> Result<Vec<Part>, Failure> {
        self.readback_with(cwd, receipt, cancel, |_| Ok(false))
    }

    /// The persistence callback executes while the native terminal lock is
    /// held. Return true only after the matching FINAL is durably committed.
    /// A passive readback never clears a recovery marker.
    pub(crate) fn readback_with(
        &self,
        cwd: &Path,
        receipt: &Receipt,
        cancel: &AtomicBool,
        persist: impl FnOnce(&[Part]) -> Result<bool, Failure>,
    ) -> Result<Vec<Part>, Failure> {
        let Some(c) = receipt.correlation.as_ref() else {
            return Ok(vec![]);
        };
        let _lock = self
            .state
            .acquire(cancel, Instant::now() + Duration::from_secs(5), true)
            .map_err(|e| match e.kind() {
                io::ErrorKind::Interrupted => Failure::before(41, "Cancelled before submit"),
                _ => Failure::after(
                    "Shared Dot terminal is busy with another request; could not read native history. Try dots recover again once idle; nothing was resent.",
                ),
            })?;
        let mut evidence = Snapshot::default();
        // Read-only reconnect is safe even when the room initially shows a
        // stale/empty snapshot. Never paste or send a prompt on this path.
        for _ in 0..2 {
            if cancel.load(Ordering::Acquire) {
                break;
            }
            let Ok(mut terminal) =
                Terminal::start(&self.cli, cwd, self.isolated_profile.as_deref())
            else {
                continue;
            };
            if terminal.open_dot(cancel).is_err() {
                continue;
            }
            let stop = Instant::now() + Duration::from_secs(10);
            let mut idle_since = None;
            let mut saw_healthy_snapshot = false;
            while Instant::now() < stop {
                let status = terminal.read(Duration::from_millis(500), cancel);
                let rows = terminal.history_rows();
                let parts = framing::parts(
                    rows.iter().map(String::as_str),
                    c,
                    receipt.session.as_deref(),
                );
                if !parts.is_empty() {
                    terminal.io.entry = EntryRetry::Disabled;
                }
                evidence.observe(parts).map_err(Failure::integrity)?;
                if evidence.complete() {
                    let result = evidence.into_parts();
                    if persist(&result)? {
                        self.state.clear_active(c).map_err(|_| {
                            Failure::after("Final receipt committed; local marker update failed.")
                        })?;
                    }
                    return Ok(result);
                }
                if status.is_err() {
                    break;
                }
                let visible = terminal.rows();
                match terminal.retry_rejected_entry(&visible, cancel) {
                    Ok(true) => continue,
                    Err(_) => break,
                    Ok(false) => {}
                }
                if readiness::room_ready(&visible, false) {
                    saw_healthy_snapshot = true;
                    let start = *idle_since.get_or_insert_with(Instant::now);
                    if start.elapsed() >= Duration::from_secs(1) {
                        break;
                    }
                } else {
                    idle_since = None;
                }
            }
            if !evidence.complete() {
                terminal.older_reply_pages(receipt, &mut evidence, cancel)?;
            }
            if evidence.complete() || saw_healthy_snapshot {
                break;
            }
        }
        let result = evidence.into_parts();
        if persist(&result)? {
            self.state.clear_active(c).map_err(|_| {
                Failure::after("Final receipt committed; local marker update failed.")
            })?;
        }
        Ok(result)
    }
}

#[cfg(test)]
mod live_native_probe {
    use super::*;
    #[test]
    #[ignore = "Requires a signed-in Dot and explicit acceptance state; opens native composer without submitting"]
    fn nonblocking_native_composer_readiness() {
        let root =
            PathBuf::from(std::env::var_os("DOTS_ACP_ACCEPTANCE_STATE").expect("explicit state"));
        let state = State::open(root).expect("private state");
        assert!(state.read_active().is_none(), "active request; no probe");
        let cancel = AtomicBool::new(false);
        let _lock = state
            .acquire(&cancel, Instant::now(), false)
            .expect("shared terminal available");
        let home = PathBuf::from(
            std::env::var_os("DOTS_ACP_ACCEPTANCE_CWD")
                .or_else(|| std::env::var_os("HOME"))
                .expect("probe cwd"),
        );
        let transport = NativeTransport {
            cli: PathBuf::from(crate::auth::CLI),
            state,
            isolated_profile: None,
        };
        let terminal = transport
            .connect_ready(&home, false, &cancel)
            .expect("native composer idle after bounded reconnect; no message sent");
        assert!(readiness::empty_ready(&terminal.rows(), false));
        println!(
            "native idle snapshot confirmed; no message sent; connection_attempt={} retried={}",
            terminal.connection_attempt, terminal.retried
        );
    }

    #[test]
    #[ignore = "Requires signed-in Dot; pastes synthetic drafts but never presses submit"]
    fn native_short_and_folded_draft_proof() {
        let root =
            PathBuf::from(std::env::var_os("DOTS_ACP_ACCEPTANCE_STATE").expect("explicit state"));
        let state = State::open(root).expect("private state");
        assert!(state.read_active().is_none(), "active request; no probe");
        let cancel = AtomicBool::new(false);
        let _lock = state
            .acquire(&cancel, Instant::now(), false)
            .expect("shared terminal available");
        let home = PathBuf::from(std::env::var_os("HOME").expect("home"));
        let transport = NativeTransport {
            cli: PathBuf::from(crate::auth::CLI),
            state,
            isolated_profile: None,
        };
        for body in [
            "synthetic no-send draft".to_string(),
            "synthetic long no-send draft ".repeat(65),
            "line123456\n".repeat(80),
            "短訊測試中英混排".repeat(70),
            "x".repeat(930),
        ] {
            let mut terminal = transport
                .connect_ready(&home, true, &cancel)
                .expect("native composer ready before draft");
            let trailer = readiness::editor_trailer(&terminal.rows()).to_vec();
            let c = crate::framing::Correlation::random();
            let frame = framing::reply_frame(&c, Some(&"a".repeat(32)), false, None).unwrap();
            paste_verified(&mut terminal, &body, &frame, &c, true, &cancel)
                .expect("native draft proof; never submitted");
            assert!(
                readiness::coherent_draft(&terminal.rows(), &trailer, &body, &frame, 0, true),
                "incoherent synthetic draft, chars={}",
                body.chars().count()
            );
            println!(
                "native draft characters={}, fresh body/frame evidence=true; no submit",
                body.chars().count() + frame.chars().count()
            );
            // Drop closes the isolated native PTY. Never press Enter.
        }
    }
    #[test]
    #[ignore = "Requires signed-in Dot; stages synthetic images and text without sending"]
    fn native_attachment_draft_proof() {
        use base64::Engine;
        let root =
            PathBuf::from(std::env::var_os("DOTS_ACP_ACCEPTANCE_STATE").expect("explicit state"));
        let state = State::open(root).expect("private state");
        assert!(state.read_active().is_none(), "active request; no probe");
        let cancel = AtomicBool::new(false);
        let _lock = state
            .acquire(&cancel, Instant::now(), false)
            .expect("shared terminal available");
        let dir = tempfile::tempdir_in(&state.root).unwrap();
        let bytes = base64::engine::general_purpose::STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAF0lEQVR4nGP4z8BAEiJN9aiGUQ1DSgMAkPn/Afnh+ngAAAAASUVORK5CYII=").unwrap();
        let paths = [dir.path().join("0.png"), dir.path().join("1.png")];
        for p in &paths {
            std::fs::write(p, &bytes).unwrap();
        }
        let home = PathBuf::from(std::env::var_os("HOME").expect("home"));
        let transport = NativeTransport {
            cli: PathBuf::from(crate::auth::CLI),
            state,
            isolated_profile: None,
        };
        let mut terminal = transport
            .connect_ready(&home, true, &cancel)
            .expect("native composer available");
        let trailer = readiness::editor_trailer(&terminal.rows()).to_vec();
        let proofs = stage_images(&mut terminal, &paths, &cancel).expect("fresh image chips");
        let body = "synthetic no-send image validation";
        let c = crate::framing::Correlation::random();
        let frame = framing::reply_frame(&c, Some(&"a".repeat(32)), false, None).unwrap();
        paste_verified(&mut terminal, body, &frame, &c, true, &cancel).expect("fresh body frame");
        confirm_images(
            &mut terminal,
            &proofs,
            &format!("{body}{frame}"),
            true,
            &cancel,
        )
        .expect("both image chips remain; never submitted");
        assert!(readiness::coherent_draft(
            &terminal.rows(),
            &trailer,
            body,
            &frame,
            2,
            true
        ));
        println!("native two-image draft verified; no submit");
    }
}

#[cfg(test)]
mod process_tests {
    use super::*;
    use portable_pty::{ChildKiller, ExitStatus};
    use std::{sync::mpsc, thread};

    #[derive(Debug, Clone)]
    struct Exiting(mpsc::Sender<thread::ThreadId>);
    impl ChildKiller for Exiting {
        fn kill(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
            Box::new(self.clone())
        }
    }
    impl Child for Exiting {
        fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            Ok(None)
        }
        fn wait(&mut self) -> io::Result<ExitStatus> {
            self.0.send(thread::current().id()).unwrap();
            Ok(ExitStatus::with_exit_code(0))
        }
        fn process_id(&self) -> Option<u32> {
            None
        }
    }

    #[test]
    fn slow_native_exit_is_reaped_outside_the_turn() {
        let (tx, rx) = mpsc::channel();
        drop(NativeProcess(Some(Box::new(Exiting(tx)))));
        assert_ne!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            thread::current().id()
        );
    }
}
