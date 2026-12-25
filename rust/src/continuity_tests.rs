//! Internal boundaries which cannot be measured reliably by timing a live PTY.
use crate::{
    continuity::{split_input, NodePair},
    pty_io::write_budget,
    readiness,
    transport::paste_confirm_timeout,
};
use std::time::Duration;

#[test]
fn bounded_terminal_deadlines_scale_without_overflow() {
    assert_eq!(write_budget(0), Duration::from_secs(15));
    assert_eq!(write_budget(16384), Duration::from_secs(16));
    assert_eq!(write_budget(usize::MAX), Duration::from_secs(60));
    assert_eq!(paste_confirm_timeout(1000), Duration::from_secs(5));
    assert!(paste_confirm_timeout(15000) > Duration::from_secs(6));
    assert_eq!(paste_confirm_timeout(usize::MAX), Duration::from_secs(15));
}

#[test]
fn retry_collisions_and_fail_closed_if_id_space_is_unavailable() {
    let mut ids = ["Naaaaaaaa", "Nbbbbbbbb", "Nbbbbbbbb", "Ncccccccc"].into_iter();
    let p = NodePair::allocate(
        None,
        || ids.next().unwrap().to_owned(),
        |id| Ok(id == "Naaaaaaaa"),
    )
    .unwrap();
    assert_eq!(p.user, "Nbbbbbbbb");
    assert_eq!(p.reply, "Ncccccccc");
    assert!(NodePair::allocate(None, || "Naaaaaaaa".into(), |_| Ok(true)).is_err());
}

#[test]
fn segmented_input_is_lossless_and_markdown_aware() {
    let fence = "```rust\nfn main() {}\n```";
    let sample = format!(
        "{}\n\n{fence}\n\n{}\n尾段",
        "廣東話🐣".repeat(251),
        "x".repeat(3021)
    );
    let result = split_input(&sample, 1024).unwrap();
    assert!(result
        .iter()
        .all(|s| !s.trim().is_empty() && s.chars().count() <= 1024));
    assert_eq!(result.concat(), sample);
    assert!(result.iter().any(|s| s.contains(fence)));
    assert_eq!(split_input("文", 0).unwrap(), vec!["文"]);
    assert!(split_input(&format!("{}bad\x1b", "a".repeat(2200)), 1024).is_err());
}

#[test]
fn reject_mixed_drafts_and_swapped_chunk_or_resume_controls() {
    let body = "text";
    let footer = "Dot · idle · ⌃/ to switch · ⌃c to close";
    for control in [
        "DOTS-CONTINUE\nDOTS-RESUME-PART 2",
        "DOTS-INPUT-CHUNK group 1/3",
    ] {
        let frame=format!("\n\n[{control}\nR12345678\nDOTS-SESSION {}\nDOTS-NODE N00000001\nDOTS-PARENT ROOT\nDOTS-REPLY-NODE N00000002\nDOTS-PART <n> <status>\n<body>\nEND111111]","a".repeat(32));
        let rows: Vec<String> = format!("{body}{frame}\n{footer}")
            .lines()
            .map(String::from)
            .collect();
        let trailer = readiness::editor_trailer(&rows);
        assert!(readiness::coherent_draft(
            &rows, trailer, body, &frame, 0, false
        ));
        for bad in [
            frame.replace(control, "OTHER"),
            frame.replace("ROOT", "N00000003"),
            frame.replace("END111111", "END222222"),
        ] {
            assert!(!readiness::coherent_draft(
                &rows, trailer, body, &bad, 0, false
            ));
        }
    }
}
