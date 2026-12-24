//! Pure presentation and completeness checks for persisted reply fragments.
use crate::framing::Part;

pub(crate) fn complete(parts: &[Part]) -> bool {
    !parts.is_empty()
        && parts.iter().enumerate().all(|(i, part)| {
            part.index == u16::try_from(i + 1).ok() && part.final_part == (i + 1 == parts.len())
        })
}

pub(crate) fn render(parts: &[Part]) -> Result<String, String> {
    let mut next = 1;
    let mut chunks = Vec::new();
    let mut bytes = 0usize;
    let mut seen_body = false;
    for part in parts {
        let index = part
            .index
            .filter(|i| *i >= next)
            .ok_or("Invalid recovered reply ordering.")?;
        if index > next {
            chunks.push(if index == next + 1 {
                format!("[Missing reply part {next}]")
            } else {
                format!("[Missing reply parts {next}–{}]", index - 1)
            });
        }
        let added = part
            .body
            .len()
            .saturating_add(if seen_body { 2 } else { 0 });
        bytes = bytes.saturating_add(added);
        if bytes > crate::framing::MAX_REPLY_BYTES {
            return Err(
                "Recovered reply exceeds the transport limit; original receipt preserved.".into(),
            );
        }
        seen_body = true;
        chunks.push(part.body.clone());
        next = index
            .checked_add(1)
            .ok_or("Invalid recovered reply index.")?;
    }
    if !parts.last().is_some_and(|part| part.final_part) {
        chunks.push("[Final reply not confirmed yet]".into());
    }
    Ok(chunks.join("\n\n"))
}
