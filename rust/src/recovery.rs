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
        if bytes > crate::continuity::reply_limit() {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn part(index: Option<u16>, final_part: bool, body: &str) -> Part {
        Part {
            index,
            final_part,
            body: body.into(),
        }
    }

    #[test]
    fn complete_requires_contiguous_sequence_ending_in_final() {
        assert!(!complete(&[]));
        assert!(!complete(&[part(Some(1), false, "a")]));
        assert!(!complete(&[part(Some(2), true, "b")]));
        assert!(complete(&[part(Some(1), true, "a")]));
        assert!(complete(&[
            part(Some(1), false, "a"),
            part(Some(2), true, "b")
        ]));
    }

    #[test]
    fn render_handles_gaps_missing_final_overflow_and_size_limit() {
        assert_eq!(
            render(&[part(Some(2), true, "second")]).unwrap(),
            "[Missing reply part 1]\n\nsecond"
        );
        assert_eq!(
            render(&[part(Some(3), false, "third")]).unwrap(),
            "[Missing reply parts 1–2]\n\nthird\n\n[Final reply not confirmed yet]"
        );
        assert!(render(&[part(Some(2), false, "a"), part(Some(1), true, "b")]).is_err());
        assert!(render(&[part(Some(u16::MAX), true, "max")]).is_err());
        assert!(render(&[part(
            Some(1),
            true,
            &"x".repeat(crate::framing::MAX_REPLY_BYTES + 1)
        )])
        .is_err());
    }
}
