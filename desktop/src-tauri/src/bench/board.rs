//! The board: one message in #bench listing every current item, edited in
//! place each tick. Pure functions, split out of item.rs (the file-size
//! ratchet).

use super::item::*;

/// Board text. Stale and superseded items are folded (not rendered).
/// `queued`: open cards waiting for a `MAX_CARDS` slot (`BenchState::queued`).
pub(crate) fn render_board(
    items: &[&Item],
    queued: &[String],
    channel: &str,
    hhmm: &str,
    now: u64,
) -> String {
    let current = |kind: ItemKind| -> Vec<&Item> {
        items
            .iter()
            .copied()
            .filter(|i| i.kind == kind && i.validity == Validity::Current)
            .collect()
    };
    let by_area = |i: &&Item| (i.area.clone(), i.order, i.id.clone());
    let (mut answered, open): (Vec<&Item>, Vec<&Item>) = current(ItemKind::Pending)
        .into_iter()
        .partition(|i| i.answer.is_some());
    // A card someone else may answer is not the owner's to-do.
    let (mut waiting, mut pending): (Vec<&Item>, Vec<&Item>) = open
        .into_iter()
        .partition(|i| i.stamp.as_ref().is_some_and(|s| !s.answerers.is_empty()));
    pending.sort_by_key(|i| rank(i));
    waiting.sort_by_key(|i| rank(i));
    answered.sort_by_key(|i| (i.answer.as_ref().map(|a| a.answered_at), i.id.clone()));
    let mut decisions = current(ItemKind::Decision);
    decisions.sort_by_key(by_area);
    let mut status = current(ItemKind::Status);
    status.sort_by_key(by_area);

    let mut out = format!(
        "Bench \u{b7} as of {hhmm} \u{b7} needs you: {}",
        pending.len()
    );
    if !waiting.is_empty() {
        out.push_str(&format!(" \u{b7} waiting on others: {}", waiting.len()));
    }
    if !answered.is_empty() {
        out.push_str(&format!(" \u{b7} answered: {}", answered.len()));
    }
    // Line 2, so board_hash sees it: an older board picks it up by edit.
    // Reactions toggle per keycap: untapping the answer before tapping
    // another keeps one pill lit, so an untap never revives an old choice.
    out.push_str(
        "\nTo answer: tap one number under a card. To undo or change it, tap that number again first.",
    );
    // A card lives in its item's channel; a receipt's in its request's.
    let link = |i: &Item| {
        let ch = i.request.as_deref().unwrap_or(i).channel.as_deref();
        let ch = ch.unwrap_or(channel);
        i.card
            .as_ref()
            .map(|c| format!("buzz://message?channel={ch}&id={}", c.event_id))
    };
    let target = |i: &Item| match link(i) {
        Some(l) => format!("\u{2192} {l}"),
        None if queued.contains(&i.id) => "(queued for a slot)".to_string(),
        None => "(no card yet)".to_string(),
    };
    // A closed item's card: its question, answer and outcome.
    let receipt = |i: &Item| {
        link(i)
            .filter(|_| i.request.is_some())
            .map(|l| format!(" \u{b7} {l}"))
            .unwrap_or_default()
    };
    // Bullets, not ordinals: a numbered line reads like an option keycap.
    section(
        &mut out,
        "Needs you",
        pending.iter().map(|i| {
            format!(
                "- {} {} ({}) {}",
                marker(i),
                plain_title(&i.title),
                i.area,
                target(i)
            )
        }),
    );
    section(
        &mut out,
        "Waiting on others",
        waiting.iter().map(|i| {
            let names: Vec<String> = i
                .stamp
                .iter()
                .flat_map(|s| &s.answerers)
                .map(|a| plain_title(&a.name))
                .collect();
            format!(
                "- {} {} ({}) for {} {}",
                marker(i),
                plain_title(&i.title),
                i.area,
                names.join(", "),
                target(i)
            )
        }),
    );
    section(
        &mut out,
        &format!("Answered, waiting for action ({})", answered.len()),
        answered.iter().map(|i| {
            let a = i.answer.as_ref().expect("answered");
            let opt = i
                .options
                .get(a.option)
                .map(|o| plain_title(o))
                .unwrap_or_default();
            let late = if now.saturating_sub(a.answered_at) > ANSWER_KEEP_SECS {
                " \u{1F7E0} 24h"
            } else {
                ""
            };
            // The kept card is where an undo or a change is tapped.
            let card = link(i).map(|l| format!(" \u{b7} {l}")).unwrap_or_default();
            format!(
                "- {} {} ({}) \u{2192} {}. {opt}{late}{card}",
                marker(i),
                plain_title(&i.title),
                i.area,
                a.option + 1
            )
        }),
    );
    section(
        &mut out,
        "Decisions",
        decisions.iter().map(|i| {
            let by = if i.writer == MIGRATION_WRITER {
                "(decided on claude.ai)"
            } else {
                "(claude)"
            };
            format!(
                "- {} {} ({}) {by}{}",
                marker(i),
                plain_title(&i.title),
                i.area,
                receipt(i)
            )
        }),
    );
    section(
        &mut out,
        "Status",
        status.iter().map(|i| {
            let state = i.state.map_or("?", state_name);
            format!(
                "- {} {}: {} \u{2014} {state}{}",
                marker(i),
                i.area,
                plain_title(&i.title),
                receipt(i)
            )
        }),
    );
    out
}

pub(crate) fn section(out: &mut String, name: &str, lines: impl Iterator<Item = String>) {
    let mut lines = lines.peekable();
    if lines.peek().is_none() {
        return;
    }
    // A blank line ends the list above; without it the desktop renders the
    // name as a lazy continuation of the previous bullet.
    out.push_str("\n\n");
    out.push_str(name);
    for l in lines {
        out.push('\n');
        out.push_str(&l);
    }
}

/// Hash of the board minus its `as of` header line, so the clock alone never
/// forces an edit.
pub(crate) fn board_hash(text: &str) -> String {
    short_hash(
        text.split_once('\n')
            .map_or("", |(_, rest)| rest)
            .as_bytes(),
    )
}
