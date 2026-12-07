//! Inbox "Your day so far" activity strip — upstream renders ONE full-width
//! row of thin hourly ticks (24 working hours starting at 4am): short muted
//! dashes for empty/future hours, taller ink bars sized by tokens where there
//! was activity. A single caption row above names the current slot
//! ("Evening, now") on the left and the day's prompt count on the right.

use crate::{type_, Kit, ShellState};
use chrono::Timelike;
use rune::{col, el, row, text, El};

pub fn slot_columns(s: &ShellState, k: &Kit) -> El {
    // hourly slots start at 4am local: index i = hour (4 + i) mod 24
    let max_tok = s
        .recap_hour_tokens
        .iter()
        .copied()
        .max()
        .unwrap_or(0)
        .max(1) as f64;
    let now_h = chrono::Local::now().hour() as usize;
    let now_off = (now_h + 24 - 4) % 24;
    // slot ranges in working-day offsets: morning 0..8, afternoon 8..14, evening 14..24
    let slot_label = if now_off < 8 {
        "Morning"
    } else if now_off < 14 {
        "Afternoon"
    } else {
        "Evening"
    };
    let prompts_today: i64 = s.recap_hour_prompts.iter().copied().sum();

    col().key("inbox-slot-strip")
        .w_full()
        .gap(8.0)
        .child(
            row().key("inbox-slot-caption")
                .w_full()
                .items_center()
                .justify_between()
                .child(
                    text(format!("{slot_label}, now"))
                        .font(type_::MONO_CAPTION)
                        .color(k.c.text_base),
                )
                .child(
                    text(format!(
                        "{} {}",
                        prompts_today,
                        if prompts_today == 1 { "prompt" } else { "prompts" }
                    ))
                    .font(type_::MONO_CAPTION)
                    .color(k.c.text_base),
                ),
        )
        .child({
            let mut bars = row().key("inbox-slot-bars")
                .w_full()
                .h(28.0)
                .gap(3.0)
                .items_end();
            for i in 0..24usize {
                let tok = s.recap_hour_tokens.get(i).copied().unwrap_or(0);
                let is_future_hour = i > now_off;
                let fill = if is_future_hour || tok == 0 {
                    k.c.layer_02
                } else {
                    k.c.text_base
                };
                let pct = (tok as f64 / max_tok * 100.0).round().max(0.0);
                let h = if tok == 0 { 3.0f32 } else { (28.0f32 * (pct / 100.0) as f32).max(4.0) };
                bars = bars.child(
                    el().key(format!("slot-b{i}"))
                        .grow(1.0)
                        .max_w(8.0)
                        .h(h)
                        .radius(2.0)
                        .fill(fill),
                );
            }
            bars
        })
        .into()
}
