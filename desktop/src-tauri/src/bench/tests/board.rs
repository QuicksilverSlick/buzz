//! The board's byte budget: past it the oldest lines fold, Needs you last,
//! and the board says so (board.rs).

use super::super::board::BOARD_MAX_BYTES;
use super::*;

fn card_at(n: usize) -> Option<Posted> {
    Some(Posted {
        event_id: format!("{n:064x}"),
        created_at: 1,
        hash: String::new(),
        seeded: 0,
        place: None,
    })
}

/// `n` open cards, each with a posted card, ranked `need 000` first.
fn needs(n: usize) -> Vec<Item> {
    (0..n)
        .map(|n| {
            let mut i = check(&[
                ("id", json!(format!("need-{n:03}"))),
                (
                    "title",
                    json!(format!("Need {n:03} check the release before it ships")),
                ),
                ("severity", json!("attention")),
            ])
            .unwrap();
            i.card = card_at(n);
            i
        })
        .collect()
}

#[test]
fn render_board_folds_oldest_status_to_fit() {
    let ask = check(&[]).unwrap();
    // 500 closed receipts like the steward's, oldest first by updated_at.
    let status: Vec<Item> = (0..500)
        .map(|n| {
            let mut i = check(&[
                ("id", json!(format!("hold-reset-{n}"))),
                ("kind", json!("status")),
                ("state", json!("done")),
                (
                    "title",
                    json!(format!("Shipped: Reset {n:03} sign-in and members fix")),
                ),
            ])
            .unwrap();
            i.updated_at = format!("2026-10-01T00:{:02}:{:02}Z", n / 60, n % 60);
            i.request = Some(Box::new(ask.clone()));
            i.card = card_at(1000 + n);
            i
        })
        .collect();
    let dec = check(&[
        ("id", json!("dec")),
        ("kind", json!("decision")),
        ("decidedBy", json!("claude")),
        ("title", json!("Own relay later")),
    ])
    .unwrap();
    let needs = needs(40);
    let all: Vec<&Item> = status.iter().chain(&needs).chain([&dec]).collect();
    let tail = "\n\nOld cards\n- Would not update: 3.";
    let board = render_board(&all, &[], UUID, "14:05", 0, tail);
    let body = board.split_once('\n').unwrap().1;
    assert!(body.len() <= BOARD_MAX_BYTES, "{}", body.len());
    assert!(board.len() < crate::events::MAX_CONTENT_BYTES);
    assert!(board.starts_with("Bench · as of 14:05 · needs you: 40\n"));
    for n in 0..40 {
        assert!(board.contains(&format!("Need {n:03} check")), "need {n}");
    }
    assert!(!board.contains("more need you"));
    assert!(board.contains("Own relay later"));
    // The oldest go first, the newest stay.
    assert!(!board.contains("Reset 000 ") && board.contains("Reset 499 "));
    let shown = board.matches("Shipped: Reset").count();
    assert!(board.contains(&format!(
        "\n\nFolded to fit: {0} lines\n- Left off, oldest first: {0} Status. One message holds at \
         most 64 KB",
        500 - shown
    )));
    assert!(board.ends_with(tail));
    // The clock never moves the fold, so it never forces an edit.
    assert_eq!(
        board_hash(&board),
        board_hash(&render_board(&all, &[], UUID, "09:59", 0, tail))
    );
}

#[test]
fn render_board_truncates_needs_you_with_its_own_alarm() {
    let needs = needs(600);
    let all: Vec<&Item> = needs.iter().collect();
    let board = render_board(&all, &[], UUID, "14:05", 0, "");
    assert!(board.split_once('\n').unwrap().1.len() <= BOARD_MAX_BYTES);
    assert!(board.starts_with("Bench · as of 14:05 · needs you: 600\n"));
    let shown = board.matches("check the release").count();
    assert!(shown > 200 && shown < 600, "{shown}");
    // The lowest in line go first.
    assert!(board.contains("Need 000 check") && !board.contains("Need 599 check"));
    assert!(board.contains(&format!(
        "\n- {} more need you, the lowest in line: too many for one message.",
        600 - shown
    )));
    assert!(!board.contains("Folded to fit"));
}
