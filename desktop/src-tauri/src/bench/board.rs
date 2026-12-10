//! The board: one message in #bench listing every current item, edited in
//! place each tick, and held under the message cap by folding the oldest
//! lines. Pure functions, split out of item.rs (the file-size ratchet).

use super::item::*;

/// What the board holds below its `as of` line, the part `board_hash` reads,
/// so the clock never moves a fold. Sized 10 Dec 2026: 422 items, 338 Status
/// lines at ~170 bytes (a receipt's link alone is ~110), and a 65,898-byte
/// board the 64 KiB message cap refused. 56 KiB shows ~330 lines; Needs you
/// folds only past ~300 open cards, over 10x today's 21.
/// shortcut: a folded line is only on the desktop Bench page; if the phone
/// needs every line, split the board across messages.
pub(crate) const BOARD_MAX_BYTES: usize = 56 * 1024;
/// Room kept for line 2, the section names and the fold lines themselves.
const BOARD_RESERVE: usize = 1024;
// The `as of` line (under 120 bytes) rides above the budget.
const _: () = assert!(BOARD_MAX_BYTES + 1024 <= crate::events::MAX_CONTENT_BYTES);

/// Board text. Stale and superseded items are folded (not rendered).
/// `queued`: open cards waiting for a `MAX_CARDS` slot (`BenchState::queued`).
/// `tail`: the caller's alarm sections, printed last and counted in the
/// budget. Past `BOARD_MAX_BYTES` it leaves lines off, oldest first: closed
/// Status, live Status, Decisions, Answered, then the lowest in line of
/// Waiting and Needs you, and says so. The fold reads only items and `tail`,
/// never the clock, so it changes the hash only when they change.
pub(crate) fn render_board(
    items: &[&Item],
    queued: &[String],
    channel: &str,
    hhmm: &str,
    now: u64,
    tail: &str,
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
    // Oldest first, so a fold takes the oldest; shown by area below.
    // `updated_at` is RFC 3339 UTC to the second, so it sorts as text.
    let age = |i: &&Item| (i.updated_at.clone(), i.id.clone());
    let mut decisions = current(ItemKind::Decision);
    decisions.sort_by_key(age);
    let mut status = current(ItemKind::Status);
    // Every closed line folds before any live one (blocked, in progress, or
    // no state at all), so an open problem folds only after every closed line.
    let live = |i: &&Item| !matches!(i.state, Some(StatusState::Done | StatusState::Inactive));
    status.sort_by_key(|i| (live(i), age(i)));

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
    let line1 = out.len();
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
    let mut need: Vec<String> = pending
        .iter()
        .map(|i| {
            format!(
                "- {} {} ({}) {}",
                marker(i),
                plain_title(&i.title),
                i.area,
                target(i)
            )
        })
        .collect();
    let mut wait: Vec<String> = waiting
        .iter()
        .map(|i| {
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
        })
        .collect();
    let mut ans: Vec<String> = answered
        .iter()
        .map(|i| {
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
        })
        .collect();
    let mut dec: Vec<(&Item, String)> = decisions
        .iter()
        .map(|i| {
            let by = if i.writer == MIGRATION_WRITER {
                "(decided on claude.ai)"
            } else {
                "(claude)"
            };
            let line = format!(
                "- {} {} ({}) {by}{}",
                marker(i),
                plain_title(&i.title),
                i.area,
                receipt(i)
            );
            (*i, line)
        })
        .collect();
    let mut stat: Vec<(&Item, String)> = status
        .iter()
        .map(|i| {
            let state = i.state.map_or("?", state_name);
            let line = format!(
                "- {} {}: {} \u{2014} {state}{}",
                marker(i),
                i.area,
                plain_title(&i.title),
                receipt(i)
            );
            (*i, line)
        })
        .collect();

    // Every limit has an alarm: fold to the budget, then say what and why.
    let size = |v: &mut dyn Iterator<Item = &String>| v.map(|l| l.len() + 1).sum::<usize>();
    let want = out.len() - line1
        + BOARD_RESERVE
        + tail.len()
        + size(&mut need.iter())
        + size(&mut wait.iter())
        + size(&mut ans.iter())
        + size(&mut dec.iter().map(|(_, l)| l))
        + size(&mut stat.iter().map(|(_, l)| l));
    let mut over = want.saturating_sub(BOARD_MAX_BYTES);
    let mut fold = |lines: &mut dyn Iterator<Item = &String>| {
        lines
            .take_while(|l| {
                let go = over > 0;
                over = over.saturating_sub(l.len() + 1);
                go
            })
            .count()
    };
    let s_off = fold(&mut stat.iter().map(|(_, l)| l));
    let d_off = fold(&mut dec.iter().map(|(_, l)| l));
    let a_off = fold(&mut ans.iter());
    let w_off = fold(&mut wait.iter().rev());
    let n_off = fold(&mut need.iter().rev());
    stat.drain(..s_off);
    dec.drain(..d_off);
    ans.drain(..a_off);
    wait.truncate(wait.len() - w_off);
    need.truncate(need.len() - n_off);
    stat.sort_by_key(|(i, _)| by_area(i));
    dec.sort_by_key(|(i, _)| by_area(i));
    let more = (n_off > 0).then(|| {
        format!(
            "- {n_off} more need you, the lowest in line: too many for one message. They \
             are on the desktop Bench page."
        )
    });

    section(&mut out, "Needs you", need.into_iter().chain(more));
    section(&mut out, "Waiting on others", wait.into_iter());
    section(
        &mut out,
        &format!("Answered, waiting for action ({})", answered.len()),
        ans.into_iter(),
    );
    section(&mut out, "Decisions", dec.into_iter().map(|(_, l)| l));
    section(&mut out, "Status", stat.into_iter().map(|(_, l)| l));
    let off = s_off + d_off + a_off + w_off;
    let counts: Vec<String> = [
        (s_off, "Status"),
        (d_off, "Decisions"),
        (a_off, "Answered"),
        (w_off, "Waiting on others"),
    ]
    .iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, name)| format!("{n} {name}"))
    .collect();
    let why = format!(
        "- Left off to fit: {} (closed Status first, then the oldest; Waiting, the lowest in line). One message holds at most {} KB, \
         so this \
         board stops at {} KB. Every one is still on the desktop Bench page, and any card it \
         has is still posted in its channel. If this count keeps growing, closed items are not \
         being retired.",
        counts.join(", "),
        crate::events::MAX_CONTENT_BYTES / 1024,
        BOARD_MAX_BYTES / 1024
    );
    section(
        &mut out,
        &format!("Folded to fit: {off} lines"),
        (off > 0).then_some(why).into_iter(),
    );
    out.push_str(tail);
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
