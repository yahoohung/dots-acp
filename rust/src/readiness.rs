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
pub fn empty_ready(rows: &[String], steer: bool) -> bool {
    let state = activity(rows);
    state == Activity::Idle
        || (steer && (state == Activity::Working || composer_visible(rows, false)))
}
pub fn draft_ready(rows: &[String], steer: bool) -> bool {
    composer_visible(rows, true) && (activity(rows) == Activity::Idle || steer)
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
