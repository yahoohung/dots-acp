//! Classify only native error banners, never arbitrary model response text.
//! The native Dot may intentionally mask underlying HTTP failures. In that
//! case preserve uncertainty rather than inventing a quota or auth reason.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Kind {
    Authentication,
    Forbidden,
    Quota,
    RateLimit,
    Delivery,
}
impl Kind {
    pub(crate) fn code(self) -> u8 {
        match self {
            Self::Authentication => 61,
            Self::Forbidden => 62,
            Self::Quota => 63,
            Self::RateLimit => 64,
            Self::Delivery => 65,
        }
    }
    pub(crate) fn message(self, submitted: bool) -> &'static str {
        match (self, submitted) {
            (Self::Authentication, false) => "Native ChatGPT authentication is required or was revoked; sign in again. Nothing was sent.",
            (Self::Forbidden, false) => "Native Dot access denied (403 or forbidden). Check account access. Nothing was sent.",
            (Self::Quota, false) => "Native provider reported exhausted quota or credits. Nothing was sent.",
            (Self::RateLimit, false) => "Native provider reported a rate limit (429). Nothing was sent.",
            (Self::Delivery, false) => "Native Dot connection unavailable; nothing was sent.",
            (Self::Authentication, true) => "Native ChatGPT authentication failed after submit; delivery unconfirmed. Nothing was resent.",
            (Self::Forbidden, true) => "Native Dot access denied after submit; delivery unconfirmed. Nothing was resent.",
            (Self::Quota, true) => "Native provider reported exhausted quota after submit; delivery unconfirmed. Nothing was resent.",
            (Self::RateLimit, true) => "Native provider reported a rate limit after submit; delivery unconfirmed. Nothing was resent.",
            (Self::Delivery, true) => "Native Dot delivery unconfirmed; the native composer reported a send failure. Nothing was resent.",
        }
    }
}

fn banner(line: &str) -> Option<&str> {
    let line = line.trim();
    ["Error: ", "error: ", "■ ", "✗ ", "× "]
        .iter()
        .find_map(|prefix| line.strip_prefix(prefix))
}

fn classify(body: &str) -> Option<Kind> {
    let body = body.to_ascii_lowercase();
    if [
        "http 401",
        "status 401",
        "401 unauthorized",
        "not logged in",
        "authentication required",
        "invalid authentication",
        "token revoked",
        "signed-in account changed",
        "authentication failed",
    ]
    .iter()
    .any(|s| body.contains(s))
    {
        Some(Kind::Authentication)
    } else if [
        "http 403",
        "status 403",
        "403 forbidden",
        "access denied",
        "forbidden",
    ]
    .iter()
    .any(|s| body.contains(s))
    {
        Some(Kind::Forbidden)
    } else if [
        "insufficient_quota",
        "quota exhausted",
        "quota exceeded",
        "http 402",
        "status 402",
        "402 payment required",
        "insufficient credits",
        "insufficient funds",
        "credit balance exhausted",
        "out of credits",
        "no remaining credits",
        "usage limit reached",
        "hit your usage limit",
        "billing limit reached",
        "billing hard limit",
    ]
    .iter()
    .any(|s| body.contains(s))
    {
        Some(Kind::Quota)
    } else if [
        "http 429",
        "status 429",
        "429 too many requests",
        "rate limit exceeded",
    ]
    .iter()
    .any(|s| body.contains(s))
    {
        Some(Kind::RateLimit)
    } else if ["delivery unconfirmed", "could not connect to dot messaging"]
        .iter()
        .any(|s| body.contains(s))
    {
        Some(Kind::Delivery)
    } else {
        None
    }
}

/// Pre-submit only, in a native startup/readiness failure area. The caller
/// must give an actual ready composer precedence over historical banners.
pub(crate) fn before(rows: &[String]) -> Option<Kind> {
    rows.iter()
        .rev()
        .filter(|r| !r.trim().is_empty())
        .take(6)
        .find_map(|row| {
            let exactly_signed_out = matches!(
                row.trim().to_ascii_lowercase().as_str(),
                "not logged in" | "you are not logged in" | "authentication required"
            );
            if exactly_signed_out {
                Some(Kind::Authentication)
            } else {
                banner(row).and_then(classify)
            }
        })
}

fn restored_notice_kind(row: &str) -> Option<Kind> {
    let body = banner(row)?;
    if body.ends_with(". Your message is back in the composer.")
        || body.ends_with(". Your draft is queued behind the current draft.")
    {
        classify(body)
    } else {
        None
    }
}

/// Official Dot send failure notices. Exact restoration/queue wording is
/// required because a response may legitimately discuss HTTP errors.
/// Only new notices since Enter are evidence; don't infer a precise code
/// from the generic "Delivery unconfirmed" banner.
pub(crate) fn restored_notices(
    rows: &[String],
    correlation: &crate::framing::Correlation,
) -> Vec<Kind> {
    let mut inside = false;
    let mut out = Vec::new();
    for row in rows {
        let line = row.trim();
        if line == correlation.head
            || line
                .strip_prefix(&correlation.head)
                .is_some_and(|r| r.starts_with(' '))
        {
            inside = true;
        }
        if inside {
            if line == correlation.tail || line.ends_with(&format!(" {}", correlation.tail)) {
                inside = false;
            }
            continue;
        }
        if let Some(kind) = restored_notice_kind(row) {
            out.push(kind);
        }
    }
    out
}

/// Count exact restored-draft banner lines quoted in the owner's own prompt
/// text so expanding a folded draft or rendering the submitted user bubble
/// after Enter cannot be misclassified as a fresh native send failure.
pub(crate) fn quoted_restored_notices(text: &str) -> Vec<Kind> {
    text.lines().filter_map(restored_notice_kind).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn known_banners_are_classified_without_echoing_raw_contents() {
        for (text, kind) in [
            ("Error: HTTP 401 Unauthorized", Kind::Authentication),
            ("■ The signed-in account changed", Kind::Authentication),
            ("Error: HTTP 403 Forbidden", Kind::Forbidden),
            ("Error: insufficient_quota", Kind::Quota),
            ("Error: credit balance exhausted", Kind::Quota),
            ("Error: HTTP 429", Kind::RateLimit),
            ("■ Could not connect to Dot messaging", Kind::Delivery),
        ] {
            assert_eq!(before(&[text.into()]), Some(kind));
            assert!(!kind.message(false).contains(text));
        }
        assert_eq!(before(&["HTTP 403 in documentation".into()]), None);
        let c = crate::framing::Correlation::new("R12345678", "END123456").unwrap();
        assert!(restored_notices(&["Error: HTTP 403 Forbidden".into()], &c).is_empty());
        assert!(restored_notices(
            &[
                c.head.clone(),
                "■ Delivery unconfirmed. Your message is back in the composer.".into(),
                c.tail.clone()
            ],
            &c
        )
        .is_empty());
        assert_eq!(
            restored_notices(
                &["■ Delivery unconfirmed. Your message is back in the composer.".into()],
                &c
            ),
            vec![Kind::Delivery]
        );
    }
}
