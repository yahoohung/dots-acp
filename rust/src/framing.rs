//! Session-scoped reply framing and monotonic multipart capture.

/// Default combined UTF-8 reply budget, including paragraph separators.
pub const MAX_REPLY_BYTES: usize = 262_144;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Correlation {
    pub head: String,
    pub tail: String,
}

fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Correlation {
    pub fn new(head: &str, tail: &str) -> Option<Self> {
        if hex(head.strip_prefix('R')?, 8) && hex(tail.strip_prefix("END")?, 6) {
            Some(Self {
                head: head.into(),
                tail: tail.into(),
            })
        } else {
            None
        }
    }
    pub fn random() -> Self {
        let a = uuid::Uuid::new_v4().simple().to_string();
        let b = uuid::Uuid::new_v4().simple().to_string();
        Self {
            head: format!("R{}", &a[..8]),
            tail: format!("END{}", &b[..6]),
        }
    }
}

pub fn valid_session(value: &str) -> bool {
    hex(value, 32)
}

pub(crate) fn validate_text(message: &str) -> Result<(), &'static str> {
    if message.trim().is_empty()
        || message
            .chars()
            .any(|c| matches!(c as u32,0..=8|11..=31|127..=159))
    {
        return Err("invalid terminal text");
    }
    Ok(())
}
pub fn paste_packet(message: &str) -> Result<Vec<u8>, &'static str> {
    validate_text(message)?;
    let mut packet = b"\x1b[200~".to_vec();
    packet.extend_from_slice(message.as_bytes());
    packet.extend_from_slice(b"\x1b[201~");
    Ok(packet)
}

pub fn reply_frame(
    c: &Correlation,
    session: Option<&str>,
    suggest: bool,
    steer: Option<&Correlation>,
) -> Result<String, &'static str> {
    if session.is_some_and(|s| !valid_session(s)) || (steer.is_some() && session.is_none()) {
        return Err("invalid logical session identifier");
    }
    let scope = session
        .map(|s| format!("\nDOTS-SESSION {s}"))
        .unwrap_or_default();
    let mut frame=format!("\n\n[DOTS reply framing: EVERY message (ack/progress too):\n{}{scope}\nDOTS-PART <n> <status>\n<body>\n{}\nReplace placeholders. n=1,2,...; status=MORE until done, FINAL when finished. Split long replies at Markdown boundaries.",
        c.head,c.tail);
    if let Some(previous) = steer {
        frame.push_str(&format!(" DOTS-STEER {}: latest instruction for that request only; revise its work or continue if finished.",previous.head));
    }
    if suggest {
        frame.push_str(&format!(" Optional in FINAL only, blank line before last body line: DOTS-NEXT-{}: <short user-language next-message draft; display only>. Omit if unclear.",c.head));
    }
    // Keep this in the native envelope, outside the ACP message, chunk
    // checksums and replay history. A stored fragment still only gets an ACK.
    frame.push_str("\nDo the work yourself in Dots, including local file edits. Do not start ChatGPT or Codex tasks. If blocked, stop and explain.");
    frame.push(']');
    Ok(frame)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub index: Option<u16>,
    pub final_part: bool,
    pub body: String,
}

// Read old native transcripts without rewriting reply bodies or user text.
// A single envelope must use the same namespace for all structural headers.
fn marker(line: &str) -> Option<(&str, &str)> {
    let (ns, rest) = line.split_once('-')?;
    matches!(ns, "DOTS" | "T3").then_some((ns, rest))
}

fn decode_body(body: &str, session: Option<&str>) -> Option<Part> {
    let body = body.trim_matches('\n');
    let (first, rest) = body.split_once('\n').unwrap_or((body, ""));
    let (tag, content) = if let Some(id) = session {
        let (ns, scope) = marker(first)?;
        if scope.strip_prefix("SESSION ")? != id {
            return None;
        }
        let (tag, content) = rest.split_once('\n')?;
        let (part_ns, tag) = marker(tag)?;
        if ns != part_ns {
            return None;
        }
        (tag, content)
    } else {
        let tag = marker(first).map_or("", |(_, tag)| tag);
        if tag.starts_with("SESSION") {
            return None;
        }
        (tag, rest)
    };
    if let Some(part) = tag.strip_prefix("PART ") {
        let (n, state) = part.split_once(' ')?;
        if n.is_empty()
            || n.starts_with('0')
            || n.len() > 3
            || !n.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        if content.trim().is_empty() {
            return None;
        }
        let final_part = match state {
            "MORE" => false,
            "FINAL" => true,
            _ => return None,
        };
        Some(Part {
            index: Some(n.parse().ok()?),
            final_part,
            body: content.into(),
        })
    } else if session.is_none() && !body.trim().is_empty() {
        Some(Part {
            index: None,
            final_part: true,
            body: body.into(),
        })
    } else {
        None
    }
}

fn strip_node_headers(
    rows: &mut Vec<String>,
    session: Option<&str>,
    expected: Option<&crate::continuity::NodePair>,
) -> Result<(), &'static str> {
    let Some(sid) = session else { return Ok(()) };
    let Some(first) = rows.iter().position(|r| !r.is_empty()) else {
        return Ok(());
    };
    let Some((ns, scope)) = marker(&rows[first]) else {
        return Ok(());
    };
    if scope.strip_prefix("SESSION ") != Some(sid) {
        return Ok(());
    }
    let mut count = 0;
    let mut seen = 0;
    let mut malformed = false;
    for row in &rows[first + 1..] {
        let Some((node_ns, header)) = marker(row) else {
            break;
        };
        let (tag, value) = header.split_once(' ').unwrap_or((header, ""));
        let (bit, matched) = match tag {
            "NODE" => (1, expected.is_none_or(|n| n.user == value)),
            "PARENT" => (
                2,
                expected.is_none_or(|n| n.parent.as_deref().unwrap_or("ROOT") == value),
            ),
            "REPLY-NODE" => (4, expected.is_none_or(|n| n.reply == value)),
            _ if header.starts_with("NODE")
                || header.starts_with("PARENT")
                || header.starts_with("REPLY-NODE") =>
            {
                (0, false)
            }
            _ => break,
        };
        let valid =
            (bit == 2 && value == "ROOT") || value.strip_prefix('N').is_some_and(|n| hex(n, 8));
        malformed |= node_ns != ns || !matched || !valid || seen & bit != 0;
        seen |= bit;
        count += 1;
    }
    // Never accept a pasted framing template as evidence, including old
    // templates visible in a native transcript while preparing a resume.
    let tag = rows.get(first + 1 + count).map_or("", String::as_str);
    if malformed && !marker(tag).is_some_and(|(_, t)| t.starts_with("PART <")) {
        return Err("Conflicting native node headers. Delivery unconfirmed.");
    }
    rows.drain(first + 1..first + 1 + count);
    Ok(())
}

pub fn parts<'a>(
    lines: impl IntoIterator<Item = &'a str>,
    c: &Correlation,
    session: Option<&str>,
) -> Vec<Part> {
    checked_parts(lines, c, session, None).unwrap_or_default()
}

pub(crate) fn checked_parts<'a>(
    lines: impl IntoIterator<Item = &'a str>,
    c: &Correlation,
    session: Option<&str>,
    expected: Option<&crate::continuity::NodePair>,
) -> Result<Vec<Part>, &'static str> {
    let mut collecting: Option<Vec<String>> = None;
    let mut out = Vec::new();
    for raw in lines {
        let mut line = raw.trim_end();
        if let Some(rest) = line.strip_prefix(&c.head) {
            if rest.is_empty() || rest.starts_with(' ') {
                collecting = Some(Vec::new());
                line = rest.strip_prefix(' ').unwrap_or(rest);
            }
        }
        let Some(rows) = collecting.as_mut() else {
            continue;
        };
        if line == c.tail || line.ends_with(&format!(" {}", c.tail)) {
            let prefix = line.strip_suffix(&c.tail).unwrap_or(line);
            rows.push(prefix.strip_suffix(' ').unwrap_or(prefix).into());
            strip_node_headers(rows, session, expected)?;
            if let Some(part) = decode_body(&rows.join("\n"), session) {
                out.push(part);
            }
            collecting = None;
        } else {
            rows.push(line.into());
        }
    }
    Ok(out)
}

/// The native transcript overlay renders a speaker label on the first row
/// and a fixed layout gutter on subsequent rows. Infer the gutter from
/// the exact matching scope line, not from the person's name or local data.
/// Preserve relative code indentation and reject ambiguous/truncated frames.
pub fn transcript_parts(rows: &[String], c: &Correlation, session: Option<&str>) -> Vec<Part> {
    checked_transcript(rows, c, session, None).unwrap_or_default()
}
pub(crate) fn checked_transcript(
    rows: &[String],
    c: &Correlation,
    session: Option<&str>,
    expected: Option<&crate::continuity::NodePair>,
) -> Result<Vec<Part>, &'static str> {
    let mut out = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        let Some(prefix) = row.trim_end().strip_suffix(&c.head) else {
            continue;
        };
        if prefix.len() > 128 || (!prefix.is_empty() && !prefix.starts_with(' ')) {
            continue;
        }
        let Some(next_row) = rows.get(i + 1).map(|r| r.trim_end()) else {
            continue;
        };
        // The pager may draw a Unicode vertical rule after its indentation.
        // Recognize only layout glyphs, never arbitrary text in the gutter.
        let Some((gutter, rest)) = ["DOTS-", "T3-"]
            .into_iter()
            .find_map(|prefix| next_row.split_once(prefix))
        else {
            continue;
        };
        if let Some(id) = session {
            if rest.strip_prefix("SESSION ") != Some(id) {
                continue;
            }
        } else if !rest.starts_with("PART ") {
            continue;
        }
        if gutter.len() > 128
            || !gutter
                .chars()
                .all(|ch| matches!(ch, ' ' | '│' | '┃' | '▏' | '▎' | '▍' | '╎' | '┆' | '┊'))
            || unicode_width::UnicodeWidthStr::width(prefix)
                != unicode_width::UnicodeWidthStr::width(gutter)
        {
            continue;
        }
        let mut frame = vec![c.head.as_str()];
        for line in rows.iter().skip(i + 1) {
            let line = line.trim_end();
            let Some(body) = line
                .strip_prefix(gutter)
                .or_else(|| (line.is_empty() || line == gutter.trim_end()).then_some(""))
            else {
                break;
            };
            frame.push(body);
            if body == c.tail || body.ends_with(&format!(" {}", c.tail)) {
                out.extend(checked_parts(frame.iter().copied(), c, session, expected)?);
                break;
            }
            if body == c.head {
                break;
            }
        }
    }
    Ok(out)
}

/// Accumulated native evidence shared by live capture and read-only recovery.
/// A complete snapshot is checked before emitting any newly observed part.
#[derive(Debug, Default)]
pub(crate) struct Snapshot {
    parts: std::collections::BTreeMap<u16, Part>,
    bytes: usize,
    final_index: Option<u16>,
    invalid: bool,
}

impl Snapshot {
    pub(crate) fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }
    pub(crate) fn observe(
        &mut self,
        parts: impl IntoIterator<Item = Part>,
    ) -> Result<(), &'static str> {
        if self.invalid {
            return Err(
                "Conflicting native reply fragments; delivery unconfirmed; nothing was resent.",
            );
        }
        let result = self.observe_inner(parts);
        self.invalid = result.is_err();
        result
    }

    fn observe_inner(&mut self, parts: impl IntoIterator<Item = Part>) -> Result<(), &'static str> {
        for mut part in parts {
            let index = match part.index {
                Some(index) => index,
                None if part.final_part => {
                    part.index = Some(1);
                    1
                }
                None => continue,
            };
            if index == 0 {
                return Err("Invalid native reply number; delivery unconfirmed.");
            }
            if let Some(previous) = self.parts.get(&index) {
                if previous != &part {
                    return Err("Conflicting native reply fragments; delivery unconfirmed; nothing was resent.");
                }
                continue;
            }
            if self
                .final_index
                .is_some_and(|last| index > last || part.final_part)
                || (part.final_part
                    && self
                        .parts
                        .last_key_value()
                        .is_some_and(|(last, _)| *last > index))
            {
                return Err(
                    "Conflicting native reply fragments; delivery unconfirmed; nothing was resent.",
                );
            }
            let added = part
                .body
                .len()
                .saturating_add(if self.parts.is_empty() { 0 } else { 2 });
            let next_bytes = self.bytes.saturating_add(added);
            if next_bytes > crate::continuity::reply_limit() {
                return Err("Native reply exceeds transport limit; delivery unconfirmed.");
            }
            self.bytes = next_bytes;
            if part.final_part {
                self.final_index = Some(index);
            }
            self.parts.insert(index, part);
        }
        Ok(())
    }

    pub(crate) fn complete(&self) -> bool {
        self.final_index
            .is_some_and(|n| self.parts.len() == usize::from(n))
    }

    pub(crate) fn into_parts(self) -> Vec<Part> {
        self.parts.into_values().collect()
    }
}

#[derive(Debug)]
pub struct Capture {
    next: u16,
    done: bool,
    evidence: Snapshot,
}
impl Default for Capture {
    fn default() -> Self {
        Self {
            next: 1,
            done: false,
            evidence: Snapshot::default(),
        }
    }
}
impl Capture {
    pub(crate) fn starting_at(next: u16) -> Self {
        Self {
            next,
            ..Self::default()
        }
    }
    pub(crate) fn has_gap(&self) -> bool {
        self.evidence
            .parts
            .last_key_value()
            .is_some_and(|(last, _)| *last >= self.next)
    }
    pub(crate) fn observed_count(&self) -> usize {
        self.evidence.parts.len()
    }
    pub fn done(&self) -> bool {
        self.done
    }
    pub fn consume(
        &mut self,
        parts: impl IntoIterator<Item = Part>,
    ) -> Result<Vec<Part>, &'static str> {
        self.evidence.observe(parts)?;
        let mut accepted = Vec::new();
        while !self.done {
            let Some(part) = self.evidence.parts.get(&self.next) else {
                break;
            };
            self.done = part.final_part;
            accepted.push(part.clone());
            self.next = self
                .next
                .checked_add(1)
                .ok_or("Native reply index overflow; delivery unconfirmed.")?;
        }
        Ok(accepted)
    }
}

pub fn resolve_steer(
    previous: Option<&Correlation>,
    lineage: &[Correlation],
    active: Option<&Correlation>,
    recovering: bool,
) -> Option<Correlation> {
    let previous = previous?;
    if recovering {
        return None;
    }
    match active {
        None => Some(previous.clone()),
        Some(a) if a == previous || lineage.contains(a) => Some(a.clone()),
        _ => None,
    }
}
