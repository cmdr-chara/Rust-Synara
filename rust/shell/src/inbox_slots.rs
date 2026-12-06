//! Inbox "Your day so far" slot columns — upstream SlotColumns: Morning /
//! Afternoon / Evening side by side, each with its prompt count and hourly
//! token bars bottom-aligned, heights proportional to the day's max hour.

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
    // slot ranges in working-day hour offsets from 4am: morning 0..8, afternoon 8..14, evening 14..24
    let slots: [(&str, usize, usize); 3] = [("Morning", 0, 8), ("Afternoon", 8, 14), ("Evening", 14, 24)];
    // which slot is "now": working-day offset of the current hour
    let now_off = (now_h + 24 - 4) % 24;

    let mut grid = row().key("inbox-slot-columns").w_full().gap(16.0).items_start();
    for (label, from, to) in slots {
        let is_now = now_off >= from && now_off < to;
        let prompts: i64 = (from..to)
            .map(|i| s.recap_hour_prompts.get(i).copied().unwrap_or(0))
            .sum();
        let mut col_el = col().key(format!("slot-{label}")).w(210.0).gap(8.0);
        // header: label (+", now" in foreground) | "N prompts"
        col_el = col_el.child(
            row().key(format!("slot-{label}-header"))
                .w(210.0)
                .items_center()
                .justify_between()
                .child(
                    text(if is_now { format!("{label}, now") } else { label.to_string() })
                        .font(type_::MONO_CAPTION)
                        .color(if is_now { k.c.text_base } else { k.c.text_muted }),
                )
                .child(
                    text(format!("{} {}", prompts, if prompts == 1 { "prompt" } else { "prompts" }))
                        .font(type_::MONO_CAPTION)
                        .color(if is_now { k.c.text_base } else { k.c.text_muted }),
                ),
        );
        // bars: h-7 (28px) bottom-aligned row, one bar per hour in the slot
        let mut bars = row().key(format!("slot-{label}-bars"))
            .w(210.0)
            .h(28.0)
            .gap(3.0)
            .items_end();
        for i in from..to {
            let tok = s.recap_hour_tokens.get(i).copied().unwrap_or(0);
            let hour_of_day = (4 + i) % 24;
            let future = if is_now {
                hour_of_day > now_h && (i as i32 - now_off as i32) > 0
            } else if now_off < from {
                false // slot entirely in the future — still render faint bars
            } else {
                false
            };
            let is_future_hour = i > now_off;
            let fill = if is_future_hour || tok == 0 {
                k.c.layer_02
            } else if is_now {
                k.c.text_base
            } else {
                k.c.text_faint
            };
            let _ = future;
            let pct = (tok as f64 / max_tok * 100.0).round().max(0.0);
            let h = if tok == 0 { 3.0f32 } else { (28.0f32 * (pct / 100.0) as f32).max(3.0) };
            bars = bars.child(
                el().key(format!("slot-{label}-b{i}"))
                    .grow(1.0)
                    .max_w(8.0)
                    .h(h)
                    .radius(2.0)
                    .fill(fill),
            );
        }
        col_el = col_el.child(bars);
        grid = grid.child(col_el);
    }
    grid.into()
}
