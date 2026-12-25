//! Identifiers and resource bounds for one logical conversation turn.
//! Neither node IDs nor local process writes are proof of remote delivery.
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct Limits {
    pub max_reply_bytes: usize,
    pub auto_continue_max_rounds: usize,
    pub input_chunk_chars: usize,
}
impl Limits {
    pub fn from_env() -> Result<Self, &'static str> {
        fn number(
            name: &str,
            default: usize,
            min: usize,
            max: usize,
            zero: bool,
        ) -> Result<usize, &'static str> {
            let Some(value) = std::env::var_os(name) else {
                return Ok(default);
            };
            value
                .to_str()
                .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|s| s.parse().ok())
                .filter(|n| (zero && *n == 0) || (min..=max).contains(n))
                .ok_or("Invalid Dot message limit configuration. Nothing was sent.")
        }
        Ok(Self {
            max_reply_bytes: number(
                "DOTS_ACP_MAX_REPLY_BYTES",
                crate::framing::MAX_REPLY_BYTES,
                64_000,
                1_048_576,
                false,
            )?,
            auto_continue_max_rounds: number("DOTS_ACP_AUTO_CONTINUE_MAX_ROUNDS", 0, 0, 8, true)?,
            input_chunk_chars: number("DOTS_ACP_INPUT_CHUNK_CHARS", 0, 1024, 262_144, true)?,
        })
    }
}
pub(crate) fn reply_limit() -> usize {
    Limits::from_env().map_or(0, |v| v.max_reply_bytes)
}

pub(crate) fn control(text: &str) -> bool {
    ["dots recover", "dots continue"]
        .iter()
        .any(|s| text.trim().eq_ignore_ascii_case(s))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodePair {
    pub(crate) user: String,
    pub(crate) parent: Option<String>,
    pub(crate) reply: String,
}
impl NodePair {
    pub(crate) fn allocate(
        parent: Option<String>,
        mut next: impl FnMut() -> String,
        mut used: impl FnMut(&str) -> rusqlite::Result<bool>,
    ) -> rusqlite::Result<Self> {
        let mut user = None;
        for _ in 0..32 {
            let id = next();
            if user.as_ref() == Some(&id) || parent.as_ref() == Some(&id) || used(&id)? {
                continue;
            }
            if let Some(user) = user {
                return Ok(Self {
                    user,
                    parent,
                    reply: id,
                });
            }
            user = Some(id);
        }
        Err(rusqlite::Error::InvalidQuery)
    }
    pub(crate) fn fresh(
        db: &Connection,
        parent: Option<String>,
        sql: &str,
    ) -> rusqlite::Result<Self> {
        Self::allocate(
            parent,
            || format!("N{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
            |id| db.query_row(sql, params![id], |r| r.get(0)),
        )
    }
    pub(crate) fn meta(&self, user: bool) -> Value {
        if user {
            json!({"nodeId":self.user,"parentNodeId":self.parent})
        } else {
            json!({"nodeId":self.reply,"parentNodeId":self.user})
        }
    }
}

pub(crate) fn digest(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

// Retain separators on the preceding piece. Prefer complete paragraphs and
// lines outside fences, then use a scalar boundary for oversized lines.
pub(crate) fn split_input(text: &str, limit: usize) -> Result<Vec<&str>, &'static str> {
    crate::framing::validate_text(text)?;
    if limit == 0 || text.chars().count() <= limit {
        return Ok(vec![text]);
    }
    let mut pieces = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let Some((end, _)) = rest.char_indices().nth(limit) else {
            pieces.push(rest);
            break;
        };
        let window = &rest[..end];
        let mut fence = None;
        let (mut paragraph, mut line, mut pos) = (0, 0, 0);
        for row in window.split_inclusive('\n') {
            let stripped = row.trim_start();
            for delimiter in ["```", "~~~"] {
                if stripped.starts_with(delimiter) {
                    if fence == Some(delimiter) {
                        fence = None
                    } else if fence.is_none() {
                        fence = Some(delimiter)
                    }
                }
            }
            pos += row.len();
            if fence.is_none() && row.ends_with('\n') {
                line = pos;
                if row.trim().is_empty() {
                    paragraph = pos
                }
            }
        }
        let mut cut = [paragraph, line]
            .into_iter()
            .find(|&i| i >= end / 2 && !window[..i].trim().is_empty())
            .unwrap_or(end);
        if window[..cut].ends_with('\r') && rest[cut..].starts_with('\n') {
            cut -= 1
        }
        if cut == 0 || window[..cut].trim().is_empty() {
            return Err("Cannot stage an empty input fragment. Nothing was sent.");
        }
        pieces.push(&rest[..cut]);
        rest = &rest[cut..];
    }
    if pieces.iter().any(|v| v.trim().is_empty()) {
        return Err("Cannot stage an empty input fragment. Nothing was sent.");
    }
    Ok(pieces)
}

/// Durable native evidence. It is independent of delivery on the ACP wire.
pub struct SavedReply {
    pub(crate) nodes: NodePair,
    pub(crate) parts: Vec<String>,
    pub(crate) complete: bool,
}
