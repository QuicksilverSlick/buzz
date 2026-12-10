//! Receipts: a close-out keeps the card and edits it to add the answer and
//! the outcome, as an old post (replaced.rs). Child of tests.rs so the fake
//! relay and Bench harness are in scope.

use super::answers::{last_query, reply, tap, ITEM};
use super::channels::edits;
use super::*;

pub(super) fn close_out(b: &Bench, title: &str) {
    close_out_as(b, title, "current");
}

/// A close-out of `validity`: "superseded" is the kit retiring a receipt.
fn close_out_as(b: &Bench, title: &str, validity: &str) {
    let drop = drop_json(&[
        ("validity", json!(validity)),
        ("kind", json!("decision")),
        ("decidedBy", json!("claude")),
        ("severity", Value::Null),
        ("options", Value::Null),
        ("title", json!(title)),
        ("body", json!("Moved the community to the new relay.")),
        (
            "links",
            json!([{"label": "PR", "url": "https://github.com/x/y/pull/1"}]),
        ),
    ]);
    b.drop_file("orchestrator", "relay-choice", &drop);
}

fn content(ev: &Value) -> &str {
    ev["content"].as_str().unwrap()
}

#[tokio::test]
async fn close_out_edits_the_card_into_a_receipt() {
    let mut b = seeded_bench(Gate::Open, &[]).await;
    // A second card keeps the poll running once the first is closed.
    b.drop_file(
        "orchestrator",
        "other",
        &drop_json(&[("title", json!("Other"))]),
    );
    b.settle(3).await;
    let other = b.card("orchestrator/other").event_id;
    let card = b.card(ITEM);
    let owner_tap = tap(&b.ctx.owner, &card.event_id, OPTION_EMOJI[1], b.now);
    reply(&b, &[&owner_tap]);
    b.tick().await.unwrap();
    let before = b.posts().len();
    close_out(&b, "Moved the relay");
    b.tick().await.unwrap();
    // The board's edit, then the card's: nothing is deleted or reposted.
    let posts = b.posts()[before..].to_vec();
    assert_eq!(b.kinds()[before..], [40003, 40003]);
    assert_eq!(tag_value(&posts[1].0, "e").unwrap(), card.event_id);
    assert_eq!(tag_value(&posts[1].0, "h").unwrap(), b.channel());
    let item = &b.s.items[ITEM];
    let receipt = content(&posts[1].0);
    let link = format!(
        "buzz://message?channel={}&id={}",
        b.channel(),
        card.event_id
    );
    // The time the close-out came in, not the tick's.
    let came_in = chrono::DateTime::parse_from_rfc3339(NOW).unwrap();
    let came_in = local_hhmm(came_in.timestamp() as u64);
    // The edit knows the card's id, so the receipt links its thread.
    assert_eq!(
        receipt,
        format!(
            "No longer asked. A tap here doesn't count.\n{}\n\nClosed: a tap or reply here is \
             no longer read. If this is still asked, answer on the newer card.\n\
             Open thread: {link}",
            render_card(item, &came_in)
        )
    );
    let request = item.request.as_ref().unwrap();
    let at = &request.answer.as_ref().unwrap().hhmm;
    assert!(
        receipt.starts_with(
            "No longer asked. A tap here doesn't count.\n\
             🔴 · Dreamforge · orchestrator\n**Relay choice**\n"
        ),
        "{receipt}"
    );
    assert!(
        receipt.contains(&format!(
            "1. Stay\n2. Move\n\nAnswered: 2. Move · {at}\n\nOutcome · {came_in}\n\
             **Moved the relay**\n\nMoved the community to the new relay.\n\n\
             PR: https://github.com/x/y/pull/1\n"
        )),
        "{receipt}"
    );
    assert_eq!(item.card.as_ref().unwrap().event_id, card.event_id);
    assert_eq!(item.card.as_ref().unwrap().hash, card_hash(item));
    // The board links the decision to its receipt.
    let board = content(&posts[0].0);
    assert!(
        board.contains(&format!(
            "- 🧭 Moved the relay (dreamforge) (claude) · {link}"
        )),
        "{board}"
    );
    // The poll reads the open card, the old posts' read the receipt, and
    // nothing more is posted.
    let before = b.posts().len();
    b.settle(2).await;
    let queries = b.relay.queries.lock().unwrap().clone();
    assert_eq!(queries[queries.len() - 2][0]["#e"], json!([other]));
    assert_eq!(last_query(&b)[0]["#e"], json!([card.event_id]));
    assert_eq!(b.posts().len(), before);
    // A relaunch keeps the receipt: no delete, no repost.
    let relay: Vec<nostr::Event> = b
        .posts()
        .into_iter()
        .map(|(e, _)| serde_json::from_value::<nostr::Event>(e).unwrap())
        .filter(|e| e.kind.as_u16() == 9)
        .collect();
    reply(&b, &relay.iter().collect::<Vec<_>>());
    b.s.needs_rebuild = true;
    let before = b.posts().len();
    b.settle(3).await;
    assert!(!b.kinds()[before..].iter().any(|k| matches!(k, 5 | 9)));
    assert_eq!(b.card(ITEM).event_id, card.event_id);
}

#[tokio::test]
async fn unanswered_close_out_is_kept_and_a_second_one_re_edits() {
    let mut b = seeded_bench(Gate::Open, &[]).await;
    let card = b.card(ITEM).event_id;
    let before = b.posts().len();
    close_out(&b, "Not needed after all");
    b.tick().await.unwrap();
    let posts = b.posts()[before..].to_vec();
    assert_eq!(b.kinds()[before..], [40003, 40003]);
    let receipt = content(&posts[1].0);
    assert!(
        receipt.contains("\nAnswered: no answer recorded\n\nOutcome · "),
        "{receipt}"
    );
    assert!(receipt.contains("\n**Not needed after all**"), "{receipt}");
    // Later ticks neither retire nor re-edit it.
    let before = b.posts().len();
    b.settle(3).await;
    assert_eq!(b.posts().len(), before);
    // A second close-out edits the same card, under the same question.
    close_out(&b, "Moved after all");
    b.tick().await.unwrap();
    let posts = b.posts()[before..].to_vec();
    assert_eq!(b.kinds()[before..], [40003, 40003]);
    assert_eq!(tag_value(&posts[1].0, "e").unwrap(), card);
    let receipt = content(&posts[1].0);
    assert!(
        receipt.contains("**Relay choice**") && receipt.contains("**Moved after all**"),
        "{receipt}"
    );
    assert!(!receipt.contains("Not needed"), "{receipt}");
    assert_eq!(
        b.s.items[ITEM].request.as_ref().unwrap().title,
        "Relay choice"
    );
}

#[tokio::test]
async fn receipts_do_not_count_against_max_cards() {
    let mut b = seeded_bench(Gate::Open, &[]).await;
    close_out(&b, "Moved the relay");
    b.tick().await.unwrap();
    for i in 0..MAX_CARDS {
        b.drop_file("orchestrator", &format!("c{i:02}"), &drop_json(&[]));
    }
    let receipt = b.card(ITEM).event_id;
    b.settle(40).await;
    let open =
        b.s.items
            .values()
            .filter(|i| i.kind == ItemKind::Pending && i.card.is_some())
            .count();
    assert_eq!(open, MAX_CARDS);
    assert!(b.s.items["orchestrator/c29"].card.is_some());
    assert_eq!(b.card(ITEM).event_id, receipt);
}

#[tokio::test]
async fn recovered_orphans_are_deleted_only_when_untouched() {
    let mut b = Bench::new(Gate::Open, &[]).await;
    let (w, now) = (b.ctx.writer.clone(), b.now);
    // State was lost: three cards of an older Drop are on the relay, one
    // tapped, one edited (Recorded or a receipt) and one with seeds only.
    let card =
        |id: &str, at: u64| kind9(&w, at, Some(&format!("bench:card:orchestrator/{id}@abcd")));
    let (tapped, edited, idle) = (
        card("tapped", now - 50),
        card("edited", now - 40),
        card("idle", now - 30),
    );
    let owner_tap = tap(&b.ctx.owner, &tapped.id.to_hex(), OPTION_EMOJI[0], now - 45);
    let edit_tags = crate::events::MessageEditTags {
        media: &[],
        custom_emoji: &[],
        mentions: &[],
        mention_refs: None,
    };
    let recorded = crate::events::build_message_edit(
        channel_id(&b.owner_hex()),
        edited.id,
        "Recorded: 1. Stay",
        edit_tags,
        false,
    )
    .unwrap()
    .sign_with_keys(&w)
    .unwrap();
    let seed = tap(&w, &idle.id.to_hex(), OPTION_EMOJI[0], now - 29);
    reply(&b, &[&tapped, &edited, &idle, &owner_tap, &recorded, &seed]);
    for id in ["tapped", "edited", "idle"] {
        b.drop_file("orchestrator", id, &drop_json(&[]));
    }
    b.settle(8).await;

    let deleted: Vec<String> = b
        .posts()
        .iter()
        .filter(|(e, _)| e["kind"] == 5)
        .filter_map(|(e, _)| tag_value(e, "e"))
        .collect();
    assert!(deleted.contains(&idle.id.to_hex()), "{deleted:?}");
    for orphan in [&tapped, &edited] {
        let id = orphan.id.to_hex();
        assert!(!deleted.contains(&id), "{id} was deleted");
        assert!(b.s.kept.contains(&id));
    }
    assert!(b.s.orphan_cards.is_empty());
    for (id, orphan) in [("tapped", &tapped), ("edited", &edited), ("idle", &idle)] {
        let posted = b.card(&format!("orchestrator/{id}")).event_id;
        assert_ne!(posted, orphan.id.to_hex());
    }
}

#[tokio::test]
async fn retiring_a_receipt_costs_no_edit_and_no_watch() {
    let mut b = seeded_bench(Gate::Open, &[]).await;
    let card = b.card(ITEM).event_id;
    // The first close-out of the live card is still edited into its receipt.
    let before = b.posts().len();
    close_out(&b, "Moved the relay");
    b.settle(3).await;
    assert_eq!(edits(&b, before, &card).len(), 1);
    let watches = |b: &Bench| -> Vec<(String, u64, bool)> {
        let r = b.s.replaced.iter();
        r.map(|r| (r.card.event_id.clone(), r.at, r.watch))
            .collect()
    };
    let watched = watches(&b);
    assert!(watched.iter().any(|(id, _, w)| *id == card && *w));
    // The kit retiring it edits nothing, watches nothing new and keeps the
    // Outcome time; the board drops its line.
    b.now += 60;
    let before = b.posts().len();
    close_out_as(&b, "Moved the relay", "superseded");
    b.settle(3).await;
    assert!(edits(&b, before, &card).is_empty());
    assert_eq!(watches(&b), watched);
    let item = &b.s.items[ITEM];
    assert_eq!(item.validity, Validity::Superseded);
    assert_eq!(item.card.as_ref().unwrap().hash, card_hash(item));
    assert_eq!(item.card.as_ref().unwrap().event_id, card);
    let board = b.s.board.as_ref().unwrap().event_id.clone();
    assert!(!edits(&b, before, &board).is_empty());
    assert!(!b.kinds()[before..].iter().any(|k| matches!(k, 5 | 9)));
}

#[tokio::test]
async fn a_failed_board_still_lets_the_tick_finish() {
    let mut b = seeded_bench(Gate::Open, &[]).await;
    let card = b.card(ITEM).event_id;
    let board = b.s.board.as_ref().unwrap().event_id.clone();
    *b.relay.post_down.lock().unwrap() = Some(board.clone());
    let before = b.posts().len();
    close_out(&b, "Moved the relay");
    // lastError still names the board, the owner's alarm...
    let e = b.tick().await.unwrap_err();
    assert!(e.starts_with("board: "), "{e}");
    // ...and the old posts' step after it still ran: the receipt is edited.
    assert_eq!(edits(&b, before, &board).len(), 1);
    assert_eq!(edits(&b, before, &card).len(), 1);
    // Once the relay takes it, the board is edited and the tick is clean.
    *b.relay.post_down.lock().unwrap() = None;
    let before = b.posts().len();
    b.tick().await.unwrap();
    let board = edits(&b, before, &board);
    assert_eq!(board.len(), 1);
    let text = board[0]["content"].as_str().unwrap();
    assert_eq!(board_hash(text), b.s.board.as_ref().unwrap().hash);
}
