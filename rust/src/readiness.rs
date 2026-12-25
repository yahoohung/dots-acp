//! Native terminal readiness predicates, independent of screen names.

#[derive(Debug, PartialEq, Eq)]
pub enum Activity {
    Idle,
    Working,
    Unknown,
}

fn footer_rows(rows: &[String]) -> impl Iterator<Item = &str> {
    rows.iter()
        .rev()
        .filter(|r| !r.trim().is_empty())
        .take(4)
        .map(String::as_str)
}
fn navigation(row: &str) -> bool {
    row.contains("⌃/ to switch") && row.contains("⌃c to close")
}
const REJECTED: &str = "• Wait for the coding thread to start, then use /dot.";
const PICKER: &str = "› /dot  open your Dot conversation";

// The native CLI sometimes writes this notice into a one-row scrolling
// region which disappears before vt100 exposes the next frame. Match only
// that decorated redraw across reads, keeping an offset, never PTY text.
const FLASH: &[u8] = concat!(
    "\r\n\x1b[39;49m\x1b[K• Wait for the coding thread to start, then use /dot.",
    "\x1b[39m\x1b[49m\x1b[0m\x1b[r"
)
.as_bytes();

fn entry_blocked(rows: &[String]) -> bool {
    rows.iter().any(|r| {
        navigation(r)
            || r.contains("Dot · ")
            || r.contains("Summoning your Dot")
            || r.contains("DOTS-SESSION ")
            || r.contains("DOTS-PART ")
            || r.contains("T3-SESSION ")
            || r.contains("T3-PART ")
    }) || crate::native_fault::before(rows).is_some()
}

fn coding_header(lines: &[&str]) -> bool {
    matches!(lines, [model, directory, ..]
        if model.strip_prefix("model:").is_some_and(|v| !v.trim().is_empty())
        && directory.strip_prefix("directory:").is_some_and(|v| !v.trim().is_empty()))
}

fn startup_lines(rows: &[String]) -> Vec<&str> {
    let mut lines = rows
        .iter()
        .map(|r| r.trim())
        .filter(|r| !r.is_empty())
        .peekable();
    lines.next_if_eq(&REJECTED);
    lines.next_if(|r| r.starts_with("OpenAI Codex (v"));
    lines.collect()
}

// Use physical rows, including blanks. A multiline draft may start
// with an exact command, but cannot be bounded immediately on both sides.
fn single_line(rows: &[String], draft: &str) -> Option<usize> {
    let i = rows.iter().position(|row| row.trim() == draft)?;
    let top = rows.get(i.checked_sub(1)?)?.trim();
    let bottom = rows.get(i + 1)?.trim();
    (top == bottom && !top.is_empty() && top.chars().all(|c| c == '─')).then_some(i)
}

pub(crate) fn coding_ready(rows: &[String]) -> bool {
    let lines = startup_lines(rows);
    coding_header(&lines)
        && single_line(rows, "› Ask Codex to do anything").is_some()
        && footer_rows(rows).any(|r| r.contains("? for shortcuts"))
        && !entry_blocked(rows)
        && lines
            .iter()
            .filter(|s| s.starts_with('›'))
            .copied()
            .eq(["› Ask Codex to do anything"])
        && !lines
            .iter()
            .any(|r| r.contains("open your Dot conversation"))
}

// An idle coding screen cannot contain a picker or a draft. Only accept
// the new selected command directly above the exact one-line /dot draft.
pub(crate) fn dot_picker(rows: &[String]) -> bool {
    let lines = startup_lines(rows);
    if !coding_header(&lines) || entry_blocked(rows) {
        return false;
    }
    let Some(i) = single_line(rows, "› /dot") else {
        return false;
    };
    i >= 2
        && rows[i - 2].trim() == PICKER
        && lines
            .iter()
            .filter(|s| s.starts_with('›'))
            .copied()
            .eq([PICKER, "› /dot"])
        && rows[i + 2..]
            .iter()
            .filter(|r| !r.trim().is_empty())
            .count()
            <= 2
}

fn warning_screen(rows: &[String]) -> bool {
    let mut lines = rows.iter().map(|r| r.trim()).filter(|r| !r.is_empty());
    lines.next() == Some(REJECTED)
        && (lines.next() == Some("? for shortcuts") && lines.next().is_none() || coding_ready(rows))
}

#[derive(Default, PartialEq, Eq)]
pub(crate) enum EntryRetry {
    #[default]
    Disabled,
    Watching(usize),
    Rejected,
    WaitingForPicker,
}

impl EntryRetry {
    pub(crate) fn arm(rows: &[String]) -> Self {
        if rows.iter().any(|r| r.trim() == REJECTED) {
            Self::Disabled
        } else {
            Self::Watching(0)
        }
    }

    pub(crate) fn observe(&mut self, bytes: &[u8], rows: &[String]) {
        if entry_blocked(rows) {
            *self = Self::Disabled;
            return;
        }
        if let Self::Watching(offset) = self {
            for &b in bytes {
                // CR occurs only at the start of FLASH.
                *offset = if b == FLASH[*offset] {
                    *offset + 1
                } else {
                    usize::from(b == b'\r')
                };
                if *offset == FLASH.len() {
                    *self = Self::Rejected;
                    break;
                }
            }
        }
        if matches!(self, Self::Watching(_)) && warning_screen(rows) {
            *self = Self::Rejected;
        }
    }

    // One repaint spans multiple PTY reads. Reject an ambiguous *frame*
    // here, rather than treating a split escape sequence as a room switch.
    // Positive room markers in observe() disarm immediately on any read.
    pub(crate) fn settle(&mut self, rows: &[String]) {
        if *self == Self::Disabled || coding_ready(rows) || warning_screen(rows) || dot_picker(rows)
        {
            return;
        }
        let loading = rows
            .iter()
            .find(|r| !r.trim().is_empty())
            .is_some_and(|r| r.trim().starts_with(">_ OpenAI Codex (v"))
            && rows
                .iter()
                .any(|r| r.trim() == "› Ask Codex to do anything");
        if !loading {
            *self = Self::Disabled;
        }
    }
}

pub fn activity(rows: &[String]) -> Activity {
    for row in footer_rows(rows) {
        if !row.contains("? for shortcuts") && !navigation(row) {
            continue;
        }
        if row.contains("Dot · idle") {
            return Activity::Idle;
        }
        if row.contains("Dot · working") {
            return Activity::Working;
        }
    }
    Activity::Unknown
}
pub fn composer_visible(rows: &[String], has_draft: bool) -> bool {
    footer_rows(rows).any(|r| navigation(r) && (has_draft || r.contains("? for shortcuts")))
}
pub(crate) fn room_ready(rows: &[String], steer: bool) -> bool {
    let state = activity(rows);
    state == Activity::Idle
        || (steer && (state == Activity::Working || composer_visible(rows, false)))
}
// Read-only history can be available with a draft in the input field.
// Staging also requires the native empty-composer shortcut indicator.
pub fn empty_ready(rows: &[String], steer: bool) -> bool {
    if !room_ready(rows, steer) || !composer_visible(rows, false) {
        return false;
    }
    let Some(footer) = rows.iter().rposition(|row| navigation(row)) else {
        return false;
    };
    if rows[footer + 1..].iter().any(|r| !r.trim().is_empty())
        || !rows[footer].contains("? for shortcuts")
    {
        return false;
    }
    let input = &rows[..footer];
    if let Some((end, draft)) = bounded_input(input) {
        if input[end + 1..]
            .iter()
            .any(|row| row.trim_start().starts_with('›'))
            || crate::native_fault::before(&input[end + 1..]).is_some()
        {
            return false;
        }
        return draft.len() == 1 && draft[0].trim() == "› Ask Codex to do anything";
    }
    // Compact layout with no editor borders. Do not adopt a restored line.
    // A compact ready footer can follow historical native banners.
    input.iter().all(|row| {
        row.trim().is_empty() || crate::native_fault::before(std::slice::from_ref(row)).is_some()
    })
}

fn rule(row: &str) -> bool {
    let r = row.trim();
    !r.is_empty() && r.chars().all(|ch| ch == '─')
}

// The last native divider above the navigation bar closes the editor.
// Use the matching opening divider and prompt to exclude prior chat text.
fn bounded_input(rows: &[String]) -> Option<(usize, &[String])> {
    let end = rows.iter().rposition(|r| rule(r))?;
    if rows.len() - end > 3 {
        return None;
    }
    let start = rows[..end]
        .windows(2)
        .rposition(|w| w[0].trim() == rows[end].trim() && w[1].starts_with("› "))?;
    Some((end, &rows[start + 1..end]))
}

pub fn draft_ready(rows: &[String], steer: bool) -> bool {
    composer_visible(rows, true) && (activity(rows) == Activity::Idle || steer)
}

// A native layout can include a label between the bottom divider and
// navigation. Compare that area with the original empty editor. Never
// hardcode a name or accept a second prompt below a stale valid draft.
pub(crate) fn editor_trailer(rows: &[String]) -> &[String] {
    let Some(footer) = rows.iter().rposition(|row| navigation(row)) else {
        return &[];
    };
    let input = &rows[..footer];
    bounded_input(input).map_or(&[], |(end, _)| &input[end + 1..])
}

/// Verify the entire visible draft in one screen, including the exact
/// ordered chips and frame. A folded paste has a native character count
/// instead of visible body text. Never combine proofs from two redraws.
pub(crate) fn coherent_draft(
    rows: &[String],
    trailer: &[String],
    body: &str,
    frame: &str,
    images: usize,
    steer: bool,
) -> bool {
    if !draft_ready(rows, steer) {
        return false;
    }
    let Some(footer) = rows.iter().rposition(|row| navigation(row)) else {
        return false;
    };
    if rows[footer].contains("? for shortcuts")
        || rows[footer + 1..].iter().any(|r| !r.trim().is_empty())
        || editor_trailer(rows) != trailer
    {
        return false;
    }
    let input = &rows[..footer];
    let bounded = bounded_input(input);
    let draft = if let Some((end, lines)) = bounded {
        if crate::native_fault::before(&input[end + 1..]).is_some() {
            return false;
        }
        let mut content = Vec::with_capacity(lines.len());
        for (i, line) in lines.iter().enumerate() {
            if i == 0 {
                content.push(&line["› ".len()..]);
            } else if line.trim().is_empty() {
                content.push("");
            } else if let Some(text) = line.strip_prefix("  ") {
                content.push(text);
            } else {
                return false;
            }
        }
        content.join("\n")
    } else {
        input.join("\n")
    };
    let mut visible = draft.as_str();
    for i in 1..=images {
        let Some(rest) = visible.strip_prefix(&format!("[Image #{i}]")) else {
            return false;
        };
        let Some(rest) = rest.strip_prefix([' ', '\n']) else {
            return false;
        };
        visible = rest;
    }
    // The frame lines fit the native terminal. Require the literal frame,
    // including scope and ordering, at the end of the editor.
    let Some(text) = visible.strip_suffix(frame) else {
        return false;
    };
    let n = body.chars().count();
    let folded = format!("[Pasted Content {n} chars]");
    let expected = if n > NATIVE_LARGE_PASTE_CHARS {
        folded.as_str()
    } else {
        body
    };
    if bounded.is_none() {
        // Only a separate frame paste may contribute a packet separator.
        return text == expected
            || ((n + frame.chars().count() > NATIVE_LARGE_PASTE_CHARS
                || frame.contains("DOTS-INPUT-CHUNK "))
                && text.strip_suffix('\n') == Some(expected));
    }
    matches_editor_lines(text, expected, images)
}

fn matches_editor_lines(text: &str, expected: &str, images: usize) -> bool {
    use unicode_width::UnicodeWidthStr;
    // VT100 strips trailing spaces. The native editor reserves two columns
    // for the prompt and one for the cursor, then wraps wide glyphs early.
    let mut lines = text.split('\n');
    let mut chips: usize = (1..=images).map(|i| format!("[Image #{i}] ").len()).sum();
    for line in expected.split('\n') {
        let mut rest = line.trim_end_matches(' ');
        loop {
            let Some(shown) = lines.next() else {
                return false;
            };
            let width = rest.width() + chips;
            chips = 0;
            if shown == rest {
                break;
            }
            if width <= crate::pty_io::COLS as usize - 3 || shown.is_empty() {
                return false;
            }
            let Some(next) = rest.strip_prefix(shown) else {
                return false;
            };
            rest = next.trim_start_matches(' ');
        }
    }
    lines.next().is_none()
}

// A fresh native paste must be observed, not inferred from footer navigation.
// The native CLI stores >1000-character bracketed pastes as atomic pending
// elements. Such a placeholder is native acceptance evidence, not a
// byte-for-byte readback. The separate framing paste must remain visible.
use crate::framing::Correlation;
pub const NATIVE_LARGE_PASTE_CHARS: usize = 1000;
pub struct DraftProof {
    expected: Vec<(String, usize)>,
    normalized: bool,
}
fn flattened(rows: &[String]) -> String {
    rows.iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n")
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect()
}
fn count(rows: &[String], needle: &str, normalized: bool) -> usize {
    if normalized {
        flattened(rows).matches(needle).count()
    } else {
        rows.iter().map(|row| row.matches(needle).count()).sum()
    }
}
impl DraftProof {
    fn from_tokens(tokens: Vec<String>, before: &[String], normalized: bool) -> Self {
        Self {
            expected: tokens
                .into_iter()
                .map(|token| {
                    let original = count(before, &token, normalized);
                    (token, original)
                })
                .collect(),
            normalized,
        }
    }
    pub fn frame(c: &Correlation, before: &[String]) -> Self {
        Self::from_tokens(vec![c.head.clone(), c.tail.clone()], before, false)
    }
    pub fn body(text: &str, before: &[String]) -> Self {
        let chars = text.chars().count();
        if chars > NATIVE_LARGE_PASTE_CHARS {
            Self::from_tokens(
                vec![format!("[Pasted Content {chars} chars]")],
                before,
                false,
            )
        } else {
            let compact: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
            let token: String = if compact.len() > 200 {
                compact[compact.len() - 120..].iter().collect()
            } else {
                compact.into_iter().collect()
            };
            Self::from_tokens(vec![token], before, true)
        }
    }
    pub fn attachment(index: usize, before: &[String]) -> Self {
        Self::from_tokens(vec![format!("[Image #{index}]")], before, false)
    }
    pub fn observed(&self, rows: &[String]) -> bool {
        self.observed_beyond(rows, "")
    }
    /// A literal label in the user's visible text is not a native image chip.
    pub fn observed_beyond(&self, rows: &[String], visible_text: &str) -> bool {
        !self.expected.is_empty()
            && self.expected.iter().all(|(token, original)| {
                !token.is_empty()
                    && count(rows, token, self.normalized)
                        > original.saturating_add(visible_text.matches(token).count())
            })
    }
}
