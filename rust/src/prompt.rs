//! ACP prompt content normalization. Resource links are text, never fetched.

use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};

pub const MAX_IMAGE: usize = 10 * 1024 * 1024;
pub const MAX_TOTAL: usize = 20 * 1024 * 1024;
pub const MAX_IMAGES: usize = 4;
pub const MAX_RPC: usize = 4 * MAX_TOTAL.div_ceil(3) + 131072;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    pub mime: String,
    pub bytes: Vec<u8>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prompt {
    pub text: String,
    pub images: Vec<Image>,
}

fn populated(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
    }
}
fn validate_uri(uri: &str) -> Result<(), &'static str> {
    if uri.chars().any(|c| (c as u32) < 32 || c == '\u{7f}') {
        return Err("Invalid resource link URI");
    }
    let scheme = uri
        .split_once(':')
        .map(|(s, _)| s)
        .ok_or("Resource link URI must have a scheme")?;
    if !scheme
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b))
    {
        return Err("Resource link URI must have a scheme");
    }
    Ok(())
}

fn resource_link(part: &Value) -> Result<String, &'static str> {
    let name = part["name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("Invalid resource link")?;
    let uri = part["uri"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("Invalid resource link")?;
    validate_uri(uri)?;
    let name = serde_json::to_string(name).map_err(|_| "Invalid resource link")?;
    let uri = serde_json::to_string(uri).map_err(|_| "Invalid resource link")?;
    Ok(format!(
        "Resource link: {{\"name\": {name}, \"uri\": {uri}}}"
    ))
}

fn embedded_resource(part: &Value) -> Result<String, &'static str> {
    let res = part["resource"]
        .as_object()
        .ok_or("Invalid embedded resource")?;
    if res.get("blob").is_some_and(populated) {
        return Err("Binary embedded resources are not supported; nothing was sent.");
    }
    let uri = res
        .get("uri")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("Invalid embedded resource")?;
    validate_uri(uri)?;
    let text = res
        .get("text")
        .and_then(Value::as_str)
        .ok_or("Only text embedded resources are supported; nothing was sent.")?;
    let uri = serde_json::to_string(uri).map_err(|_| "Invalid embedded resource")?;
    Ok(format!("Embedded resource ({{\"uri\": {uri}}}):\n{text}"))
}

fn envelope(first: &str) -> Option<&str> {
    for tag in ["t3_code_instructions", "t3_code_orchestration_instructions"] {
        if let Some(rest) = first.strip_prefix(&format!("<{tag}>")) {
            if let Some((_, text)) = rest.split_once(&format!("</{tag}>\n\n<user_request>\n")) {
                return text.strip_suffix("\n</user_request>");
            }
        }
    }
    None
}
const RUNTIME_PREFIX: &str = "<runtime_info>In case you're asked: you are running in T3 Code";
fn extract_text(words: &[String]) -> Result<String, &'static str> {
    let first = words
        .first()
        .ok_or("Dots CLI requires supported text blocks.")?;
    let runtime = words.len() == 2 && words[1].starts_with(RUNTIME_PREFIX);
    let text = if (words.len() == 1 || runtime) && envelope(first).is_some() {
        envelope(first).unwrap_or_default().to_owned()
    } else if runtime {
        first.clone()
    } else {
        words.join("\n")
    };
    if text.trim().is_empty() {
        return Err("Dots CLI requires nonempty text.");
    }
    Ok(text)
}
pub fn extract(parts: &Value) -> Result<Prompt, &'static str> {
    let parts = parts
        .as_array()
        .filter(|p| !p.is_empty())
        .ok_or("Unsupported prompt; nothing was sent.")?;
    let mut words = Vec::new();
    let mut images = Vec::new();
    let mut positions = Vec::new();
    let mut total = 0usize;
    for p in parts {
        match p["type"].as_str() {
            Some("text") => words.push(
                p["text"]
                    .as_str()
                    .ok_or("Dots CLI requires supported text blocks.")?
                    .to_owned(),
            ),
            Some("resource_link") => words.push(resource_link(p)?),
            Some("resource") => words.push(embedded_resource(p)?),
            Some("image") => {
                let mime = p["mimeType"]
                    .as_str()
                    .filter(|m| matches!(*m, "image/png" | "image/jpeg"))
                    .ok_or("Only local PNG or JPEG attachments are supported; nothing was sent.")?;
                let data = p["data"]
                    .as_str()
                    .filter(|d| d.len() <= 4 * MAX_IMAGE.div_ceil(3))
                    .ok_or("Only local PNG or JPEG attachments are supported; nothing was sent.")?;
                if populated(&p["uri"]) || populated(&p["annotations"]) {
                    return Err(
                        "Only local PNG or JPEG attachments are supported; nothing was sent.",
                    );
                }
                let bytes = STANDARD
                    .decode(data)
                    .map_err(|_| "Invalid image payload; nothing was sent.")?;
                total += bytes.len();
                let magic: &[u8] = if mime == "image/png" {
                    b"\x89PNG\r\n\x1a\n"
                } else {
                    b"\xff\xd8\xff"
                };
                if !bytes.starts_with(magic)
                    || bytes.len() > MAX_IMAGE
                    || total > MAX_TOTAL
                    || images.len() >= MAX_IMAGES
                {
                    return Err("Invalid image or attachment limit exceeded; nothing was sent.");
                }
                positions.push(words.len());
                images.push(Image {
                    mime: mime.into(),
                    bytes,
                });
            }
            _ => return Err("Only local PNG or JPEG attachments are supported; nothing was sent."),
        }
    }
    let mut text = extract_text(&words)?;
    if !images.is_empty() && crate::continuity::control(&text) {
        return Err("Recovery and continuation require text alone. Nothing was sent.");
    }
    // The native CLI stages attachments separately. Keep the original slot
    // of every image whenever any image precedes visible text.
    if words.len() == 2 && words[1].starts_with(RUNTIME_PREFIX) {
        words.truncate(1);
    }
    if positions.first().is_some_and(|&i| i < words.len()) {
        if words.len() == 1 {
            words[0] = text;
        }
        for (index, pos) in positions.into_iter().enumerate().rev() {
            words.insert(
                pos.min(words.len()),
                format!("[Attached image #{}]", index + 1),
            );
        }
        text = words.join("\n");
    }
    Ok(Prompt { text, images })
}

// Replay only validated content. Client-specific metadata and the T3
// instruction/runtime envelope must not become durable conversation data.
pub(crate) fn history_parts(input: &Value, t3: bool) -> Vec<Value> {
    let parts = input.as_array().expect("validated prompt");
    let mut replay = Vec::new();
    for p in parts {
        let item = match p["type"].as_str() {
            Some("image") => json!({"type":"image","data":p["data"],"mimeType":p["mimeType"]}),
            Some("resource_link") => {
                json!({"type":"resource_link","name":p["name"],"uri":p["uri"]})
            }
            Some("resource") => {
                let res = p["resource"].as_object().expect("validated resource");
                let mut out = serde_json::Map::new();
                out.insert("uri".into(), res["uri"].clone());
                out.insert("text".into(), res["text"].clone());
                if let Some(mime) = res.get("mimeType").and_then(Value::as_str) {
                    out.insert("mimeType".into(), Value::String(mime.into()));
                }
                json!({"type":"resource","resource":Value::Object(out)})
            }
            Some("text") => {
                let text = p["text"].as_str().expect("validated text");
                if t3 && text.starts_with(RUNTIME_PREFIX) {
                    continue;
                }
                let text = if t3 {
                    envelope(text).unwrap_or(text)
                } else {
                    text
                };
                json!({"type":"text","text":text})
            }
            _ => unreachable!("validated prompt"),
        };
        replay.push(item);
    }
    replay
}
