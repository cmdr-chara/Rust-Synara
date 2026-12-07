//! Inbox slot columns — upstream SlotColumns: one column per slot present
//! (morning/afternoon/evening). Each column has a caption row ("Morning, now"
//! left, "N prompts" right) over a row of hourly bars: tiny light dashes for
//! empty/future hours, ink bars sized by tokens where work happened. Bars in
//! the current slot are full-ink; bars in past slots are muted 45%.

use crate::{type_, Kit, ShellState};
use chrono::Timelike;
use rune::{col, el, row, text, El};

struct Slot {
    label: &'static str,
    start: usize,
    end: usize,
}

const SLOTS: [Slot; 3] = [
    Slot { label: "Morning", start: 0, end: 8 },
    Slot { label: "Afternoon", start: 8, end: 14 },
    Slot { label: "Evening", start: 14, end: 24 },
];

pub fn slot_columns(s: &ShellState, k: &Kit) -> El {
    // working-day offsets: 0 = 4am local, matching recap_hour_tokens indexing.
    let max_tok = s
        .recap_hour_tokens
        .iter()
        .copied()
        .max()
        .unwrap_or(0)
        .max(1) as f64;
    let now_h = chrono::Local::now().hour() as usize;
    let now_off = (now_h + 24 - 4) % 24;

    let ink = k.c.text_base;
    let quiet = k.c.text_muted;
    let empty_fill = k.c.border_base;
    // upstream muted-foreground/45 — text_faint is the closest palette entry.
    let done_fill = k.c.text_faint;

    let mut columns = row().key("inbox-slot-columns").w_full().gap(16.0).items_start();
    let mut any = false;
    for slot in SLOTS.iter() {
        // upstream: skip slots that have not started yet.
        if slot.start > now_off {
            continue;
        }
        let is_now = now_off >= slot.start && now_off < slot.end;
        let mut prompts: i64 = 0;
        let mut tokens: i64 = 0;
        let mut bars = row().key(format!("slot-bars-{}", slot.label))
            .w_full()
            .h(28.0)
            .gap(3.0)
            .items_end();
        for off in slot.start..slot.end {
            let tok = s.recap_hour_tokens.get(off).copied().unwrap_or(0);
            let pr = s.recap_hour_prompts.get(off).copied().unwrap_or(0);
            tokens += tok;
            prompts += pr;
            let future = off > now_off;
            let frac = (tok as f64 / max_tok).min(1.0);
            // upstream: height % of the 28px row, min 3px for every hour.
            let h = if tok > 0 { ((frac * 28.0).round().max(3.0)) as f32 } else { 3.0f32 };
            let fill = if future || tok == 0 {
                empty_fill
            } else if is_now {
                ink
            } else {
                done_fill
            };
            bars = bars.child(
                el().key(format!("slot-bar-{}-{off}", slot.label))
                    .grow(1.0)
                    .max_w(8.0)
                    .h(h)
                    .radius(2.0)
                    .fill(fill),
            );
        }
        // upstream: a finished slot with no activity at all is left out.
        let idle = prompts == 0 && tokens == 0;
        if !is_now && idle {
            continue;
        }
        any = true;
        let caption_label = if is_now {
            format!("{}, now", slot.label)
        } else {
            slot.label.to_string()
        };
        columns = columns.child(
            col().key(format!("slot-col-{}", slot.label))
                .grow(1.0)
                .gap(8.0)
                .child(
                    row().key(format!("slot-caption-{}", slot.label))
                        .w_full()
                        .items_center()
                        .justify_between()
                        .child(
                            text(caption_label)
                                .font(type_::MONO_CAPTION)
                                .color(if is_now { k.c.text_base } else { quiet }),
                        )
                        .child(
                            text(format!(
                                "{} {}",
                                prompts,
                                if prompts == 1 { "prompt" } else { "prompts" }
                            ))
                            .font(type_::MONO_CAPTION)
                            .color(quiet),
                        ),
                )
                .child(bars),
        );
    }
    if !any {
        return el().key("inbox-slots-empty").h(0.0);
    }
    columns.into()
}
