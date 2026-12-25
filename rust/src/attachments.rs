//! Verify only the owner's declared attachment bytes and rebuild T3 image chips.
use crate::{prompt::Image, receipt::Failure};
use regex::Regex;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    fs::OpenOptions,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::Path,
};
fn err(_: impl std::fmt::Display) -> Failure {
    "Could not verify T3 attachment; nothing was sent.".into()
}
pub(crate) fn join_descriptors(body: &str, descriptors: &[String]) -> String {
    std::iter::once(body)
        .chain(descriptors.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join("\n\n")
}
fn safe_id(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}
/// Reopen without following a replaced symlink. Read at most one extra
/// byte so a changing file cannot turn validation into an unbounded read.
pub(crate) fn verify_file(path: &Path, pic: &Image) -> Result<(), Failure> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(err)?;
    let meta = f.metadata().map_err(err)?;
    if !meta.is_file() || meta.len() != pic.bytes.len() as u64 {
        return Err("T3 image did not match its stored original; nothing was sent.".into());
    }
    let mut raw = Vec::new();
    f.take(pic.bytes.len() as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(err)?;
    if raw != pic.bytes {
        return Err("T3 image did not match its stored original; nothing was sent.".into());
    }
    Ok(())
}
pub(crate) fn verify_images(
    declared: &[Value],
    pictures: &[Image],
    dir: &Path,
) -> Result<Vec<String>, Failure> {
    if declared.len() != pictures.len() {
        return Err("T3 image count did not match; nothing was sent.".into());
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (item, pic) in declared.iter().zip(pictures) {
        let key = item["id"]
            .as_str()
            .filter(|k| safe_id(k, 180))
            .ok_or("T3 image metadata did not match; nothing was sent.")?;
        if !seen.insert(key)
            || item["type"].as_str() != Some("image")
            || item["mimeType"].as_str() != Some(pic.mime.as_str())
            || item["sizeBytes"].as_u64() != Some(pic.bytes.len() as u64)
        {
            return Err("T3 image metadata did not match; nothing was sent.".into());
        }
        let exts: &[&str] = if pic.mime == "image/png" {
            &[".png"]
        } else {
            &[".jpg", ".jpeg"]
        };
        let matching: Vec<_> = exts
            .iter()
            .map(|e| dir.join(format!("{key}{e}")))
            .filter(|p| p.exists())
            .collect();
        if matching.len() != 1 {
            return Err("T3 image file could not be verified; nothing was sent.".into());
        }
        let path = &matching[0];
        verify_file(path, pic)?;
        if let Some(name) = item["name"].as_str() {
            out.push(format!(
                "[Attached image \"{name}\" is saved at: {}]",
                path.display()
            ));
        }
    }
    if out.len() != pictures.len() {
        out.clear();
    }
    Ok(out)
}
pub(crate) fn project_images(
    body: &str,
    context: &Value,
    attachments: &[Value],
) -> Option<(String, String)> {
    if context["version"].as_u64() != Some(1) {
        return None;
    }
    let records = context["records"].as_array()?;
    if records.is_empty() || records.len() > attachments.len() {
        return None;
    }
    let chip =
        Regex::new(r"!\[([^\[\]\n]{0,512})\]\(t3-context://v1/image/([a-zA-Z0-9_-]{1,128})\)")
            .ok()?;
    let xml = Regex::new(r"(?i)</?(?:t3_context|context)\b").ok()?;
    let escape = |s: &str| {
        xml.replace_all(s, |m: &regex::Captures| format!("&lt;{}", &m[0][1..]))
            .into_owned()
    };
    let mut by_ref = HashMap::new();
    for record in records {
        if record["kind"].as_str() != Some("image") || record["version"].as_u64() != Some(1) {
            return None;
        }
        let reference = record["contextId"].as_str().filter(|r| safe_id(r, 128))?;
        let aid = record["attachmentId"].as_str()?;
        let item = attachments.iter().find(|i| i["id"].as_str() == Some(aid))?;
        if item["name"].as_str().is_none()
            || ["name", "mimeType", "sizeBytes"]
                .iter()
                .any(|f| item[*f] != record[*f])
            || by_ref.insert(reference, item).is_some()
        {
            return None;
        }
    }
    let refs: HashSet<_> = chip
        .captures_iter(body)
        .map(|c| c.get(2).unwrap().as_str())
        .collect();
    if refs.is_empty() || refs != by_ref.keys().copied().collect() {
        return None;
    }
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    for c in chip.captures_iter(body) {
        let r = c.get(2)?.as_str();
        if !seen.insert(r) {
            continue;
        }
        let item = by_ref[r];
        let payload = format!(
            "name: {}\nmimeType: {}\nsizeBytes: {}\nattachmentId: {}",
            item["name"].as_str()?,
            item["mimeType"].as_str()?,
            item["sizeBytes"].as_u64()?,
            item["id"].as_str()?
        );
        entries.push(format!(
            "<context kind=\"image\" id=\"{r}\">\n{}\n</context>",
            escape(&payload)
        ));
    }
    let rendered = chip.replace_all(body, |c: &regex::Captures| {
        let clean = c[1].replace(['\r', '\n', ';', ']'], " ");
        let label = clean.split_whitespace().collect::<Vec<_>>().join(" ");
        format!("[Image: {}; ref={}]", escape(&label), &c[2])
    });
    let rendered = format!(
        "{}\n\n<t3_context version=\"1\">\n{}\n</t3_context>",
        escape(&rendered),
        entries.join("\n")
    );
    let visible = if chip.replace_all(body, "").trim().is_empty() {
        String::new()
    } else {
        chip.replace_all(body, |c: &regex::Captures| {
            let item = by_ref[&c[2]];
            let index = attachments
                .iter()
                .position(|a| a["id"] == item["id"])
                .expect("verified attachment");
            format!("[Attached image #{}]", index + 1)
        })
        .trim_end_matches([' ', '\t'])
        .to_owned()
    };
    Some((rendered, visible))
}
