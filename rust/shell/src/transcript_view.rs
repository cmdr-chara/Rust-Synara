use crate::{Color, El, Kit, ShellState, col, el, motion, row, text, type_};

pub(super) fn user_bubble_fill(dark: bool) -> Color {
    // upstream: --app-user-message-background = chatCodeSurface — white 7% in dark,
    // ≈ #f7f7f7 in light (measured on the upstream light-thread capture).
    if dark {
        crate::theme::c("#ffffff").alpha(0.07)
    } else {
        crate::theme::c("#000000").alpha(0.035)
    }
}

// upstream: an inline work block shows at most 4 rows; the rest fold behind a
// muted "more tool calls (N)" toggle that flips to "Show less" when expanded.
fn tool_kind_group(tool_name: &str) -> String {
    let t = tool_name.to_lowercase();
    if t.contains("shell") || t.contains("bash") || t.contains("terminal") || t.contains("command") || t.contains("exec") {
        "shell".to_string()
    } else if t.contains("read") {
        "read".to_string()
    } else if t.contains("write") || t.contains("edit") {
        "write".to_string()
    } else {
        t
    }
}

pub(super) fn phase_summary(s: &crate::state::ShellState, group: &[usize]) -> String {
    // upstream live phrasing: "Ran 1 command, searched once" — first segment
    // capitalized, the rest lowercase, kind counts joined with commas.
    let mut counts: Vec<(String, usize)> = Vec::new();
    for &ti in group {
        let kind = tool_kind_group(&s.tools[ti].tool_name);
        if let Some(entry) = counts.iter_mut().find(|(k, _)| *k == kind) {
            entry.1 += 1;
        } else {
            counts.push((kind, 1));
        }
    }
    let seg = |kind: &str, n: usize, first: bool| -> String {
        let pl = if n == 1 { "" } else { "s" };
        match kind {
            "shell" | "bash" | "terminal" | "command" => format!("{} {} command{}", if first { "Ran" } else { "ran" }, n, pl),
            "read" | "file_read" | "read_file" => format!("{} {} file{}", if first { "Read" } else { "read" }, n, pl),
            "write" | "edit" | "file_write" | "write_file" => format!("{} {} file{}", if first { "Edited" } else { "edited" }, n, pl),
            "search" | "grep" | "glob" => {
                if n == 1 {
                    format!("{} once", if first { "Searched" } else { "searched" })
                } else {
                    format!("{} {} times", if first { "Searched" } else { "searched" }, n)
                }
            }
            _ => format!("{} tool call{}", n, pl),
        }
    };
    counts
        .iter()
        .enumerate()
        .map(|(i, (kind, n))| seg(kind, *n, i == 0))
        .collect::<Vec<_>>()
        .join(", ")
}

fn emit_tool_phase_batch(mut list: El, s: &crate::state::ShellState, k: &Kit, batch: &[usize]) -> El {
    // upstream live: the turn's tools collapse into phase summary rows
    // ("Ran 1 command, searched once ›"); expanding a phase shows the individual
    // rows. At most 4 rows render inline; the rest fold behind "more tool calls (N)".
    let total_rows = batch.len();
    let fold_key = format!("fold-{}", batch[0]);
    let unfolded = s.expanded_tool.as_deref() == Some(fold_key.as_str());
    let inline_budget = if unfolded { total_rows + 1 } else { 4usize };
    let mut rows_emitted = 0usize;

    // one contiguous phase per batch segment (phases split on intermediate
    // assistant messages upstream; the shell model treats the batch as one phase).
    let gkey = format!("tg-{}", batch[0]);
    let open = s.expanded_group.as_deref() == Some(gkey.as_str());
    let summary = phase_summary(s, batch);
    let gk = gkey.clone();
    let chev = if open { "\u{2304}" } else { "\u{203a}" };
    let grow = row().key(format!("{gkey}-row"))
        .py(2.0)
        .items_center()
        .gap(6.0)
        .child(
            el().w(16.0).h(16.0).justify_center().items_center().child(
                rune::icon(&rune_theme_opencode::icons::TERMINAL, 14.0).color(k.c.text_muted),
            ),
        )
        .child(text(summary.clone()).font(type_::body()).color(k.c.text_muted))
        .child(text(chev.to_string()).font(type_::body()).color(k.c.text_faint));
    list = list.child(
        el().key(gkey.clone())
            .role("button")
            .label(summary.clone())
            .on_press(move |s: &mut crate::state::ShellState| {
                if s.expanded_group.as_deref() == Some(gk.as_str()) {
                    s.expanded_group = None;
                } else {
                    s.expanded_group = Some(gk.clone());
                }
            })
            .child(grow),
    );
    rows_emitted += 1;

    if open {
        for &ti in batch {
            if rows_emitted >= inline_budget {
                break;
            }
            rows_emitted += 1;
            list = list.child(tool_row(&s.tools[ti], k, 1000 + ti, s));
        }
    }

    // edited-file rows render whether or not the phase is expanded, matching
    // upstream inlineEditedFilesFromTurnSummary.
    for &ti in batch {
        let tl = &s.tools[ti];
        if !(tl.tool_name.contains("edit") || tl.tool_name.contains("write")) {
            continue;
        }
        let path = if !tl.label.is_empty() { tl.label.clone() } else { tl.command.clone() };
        if path.is_empty() {
            continue;
        }
        let mut adds: Option<String> = None;
        let mut dels: Option<String> = None;
        for tok in tl.output.split_whitespace() {
            if let Some(n) = tok.strip_prefix('+') {
                if n.chars().all(|c| c.is_ascii_digit()) { adds = Some(n.to_string()); }
            }
            if let Some(n) = tok.strip_prefix('-') {
                if n.chars().all(|c| c.is_ascii_digit()) { dels = Some(n.to_string()); }
            }
        }
        let mut fr = row().key(format!("efile-{ti}"))
            .py(6.0)
            .pl(12.0)
            .pr(8.0)
            .items_center()
            .gap(8.0)
            .child(
                rune::icon(&crate::central_icons::CI_FILE_READ, 16.0)
                    .color(k.c.text_base),
            )
            .child(
                text(path)
                    .font(type_::body())
                    .color(k.c.text_base)
                    .truncate(),
            );
        if let (Some(a), Some(d)) = (adds, dels) {
            fr = fr.child(text(format!("+{a}")).font(type_::body()).color(crate::theme::c("#00a240")))
                   .child(text(format!("\u{2212}{d}")).font(type_::body()).color(crate::theme::c("#e5534b")));
        }
        list = list.child(fr);
    }

    let hidden = if open { total_rows.saturating_sub(rows_emitted) } else { 0 };
    if hidden > 0 || unfolded {
        let flabel = if unfolded {
            "Show less".to_string()
        } else {
            format!("more tool calls ({hidden})")
        };
        let fk = fold_key.clone();
        list = list.child(
            el().key(fold_key.clone())
                .role("button")
                .label(flabel.clone())
                .on_press(move |s: &mut crate::state::ShellState| {
                    if s.expanded_tool.as_deref() == Some(fk.as_str()) {
                        s.expanded_tool = None;
                    } else {
                        s.expanded_tool = Some(fk.clone());
                    }
                })
                .child(
                    row().key(format!("{fold_key}-row"))
                        .py(2.0)
                        .items_center()
                        .gap(6.0)
                        .child(text(flabel).font(type_::body()).color(k.c.text_faint)),
                ),
        );
    }
    list
}

fn emit_tool_batch(mut list: El, s: &crate::state::ShellState, k: &Kit, batch: &[usize]) -> El {
    // Runtime notices interleave with tool calls in timestamp order. They are
    // standalone rows rather than members of the collapsible command phase.
    let mut tool_segment: Vec<usize> = Vec::new();
    for &ti in batch {
        if s.tools[ti].activity_kind == "context-compaction" {
            if !tool_segment.is_empty() {
                list = emit_tool_phase_batch(list, s, k, &tool_segment);
                tool_segment.clear();
            }
            list = list.child(tool_row(&s.tools[ti], k, 1000 + ti, s));
        } else {
            tool_segment.push(ti);
        }
    }
    if !tool_segment.is_empty() {
        list = emit_tool_phase_batch(list, s, k, &tool_segment);
    }
    list
}

fn compaction_row(tl: &crate::state::ToolRow, k: &Kit, i: usize) -> El {
    // Upstream TimelineWorkEntryRow for context-compaction: one quiet line,
    // 16px icon slot at compact density, arrows-hide glyph, truncated muted copy.
    row().key(format!("context-compaction-row-{i}"))
        .gap(6.0)
        .items_center()
        .py(2.0)
        .child(
            el().w(16.0)
                .h(16.0)
                .justify_center()
                .items_center()
                .child(
                    rune::icon(&crate::central_icons::CI_ARROWS_HIDE, 14.0)
                        .color(k.c.text_muted),
                ),
        )
        .child(
            text(tl.label.clone())
                .font(type_::body())
                .color(k.c.text_muted)
                .truncate(),
        )
        .into()
}

fn tool_row(tl: &crate::state::ToolRow, k: &Kit, i: usize, s: &crate::state::ShellState) -> El {
    tool_row_density(tl, k, i, s, true)
}

fn tool_row_density(tl: &crate::state::ToolRow, k: &Kit, i: usize, s: &crate::state::ShellState, compact: bool) -> El {
    if tl.activity_kind == "context-compaction" {
        return compaction_row(tl, k, i);
    }
    // upstream work rows: compact single line — small glyph + truncated sentence,
    // muted; in-progress rows read as the working state, failures tint destructive.
    let failed = tl.status == "failed";
    let working = tl.status == "inProgress";
    // upstream commandRowDisplay: read-only commands read "Read <targets>",
    // anything else "Ran <literal>" ("Reading"/"Running" while in flight).
    let label = if !tl.command.is_empty() {
        let cmd = tl.command.trim().to_string();
        let first = cmd.split_whitespace().next().unwrap_or("");
        let base = std::path::Path::new(first)
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or(first);
        let read_tools = ["cat", "nl", "head", "tail", "less", "more"];
        let simple = !cmd.contains('|') && !cmd.contains('>') && !cmd.contains("&&") && !cmd.contains(';');
        if simple && read_tools.contains(&base) {
            let targets: Vec<&str> = cmd
                .split_whitespace()
                .skip(1)
                .filter(|a| !a.starts_with('-'))
                .collect();
            let obj = if targets.is_empty() { cmd.clone() } else { targets.join(", ") };
            format!("{} {}", if working { "Reading" } else { "Read" }, obj)
        } else {
            format!("{} {}", if working { "Running" } else { "Ran" }, cmd)
        }
    } else if !tl.label.is_empty() {
        tl.label.clone()
    } else {
        tl.tool_name.clone()
    };
    // upstream kind order: file-read / search / terminal / pencil / web / agent glyphs.
    let kind_icon: &rune::Icon = if tl.tool_name.contains("read") || tl.tool_name.contains("file_read") {
        &crate::central_icons::CI_FILE_READ
    } else if tl.tool_name.contains("edit") || tl.tool_name.contains("write") {
        &crate::central_icons::CI_PENCIL
    } else if tl.tool_name.contains("search") {
        &rune_theme_opencode::icons::MAGNIFYING_GLASS
    } else {
        &rune_theme_opencode::icons::TERMINAL
    };
    let mut label_text = label;
    if failed {
        label_text = format!("{} · Failed", label_text);
    }
    let label = label_text;
    let mut r = row().key(format!("tool-{i}"))
        .gap(if compact { 6.0 } else { 8.0 })
        .items_center()
        .py(if compact { 2.0 } else { 4.0 })
        .child(
            el().w(if compact { 16.0 } else { 20.0 }).h(if compact { 16.0 } else { 20.0 }).justify_center().items_center().child(
                rune::icon(kind_icon, if compact { 14.0 } else { 16.0 })
                    .color(if failed { crate::theme::c("#e5534b") } else { k.c.text_muted }),
            ),
        )
        .child(
            text(label)
                .font(type_::body())
                .color(if failed {
                    crate::theme::c("#e5534b")
                } else if working {
                    k.c.text_base
                } else {
                    k.c.text_muted
                })
                .truncate(),
        );
    if working {
        r = r.child(
            text("\u{2026}".to_string())
                .font(type_::body())
                .color(k.c.text_muted),
        );
    }
    // upstream DisclosureChevron inline after the label when details exist
    if !tl.output.is_empty() {
        let open = s.expanded_tool.as_deref() == Some(tl.tool_call_id.as_str());
        r = r.child(
            text(if open { "⌄" } else { "›" }.to_string())
                .font(type_::body())
                .color(k.c.text_faint),
        );
    }
    let expanded = s.expanded_tool.as_deref() == Some(tl.tool_call_id.as_str()) && !tl.output.is_empty();
    let tcid = tl.tool_call_id.clone();
    let mut wrap = col().key(format!("tool-wrap-{i}")).w_full().child(
        el().key(format!("toolbtn-{i}"))
            .role("button")
            .label(format!("tool call {i}"))
            .on_press(move |s: &mut crate::state::ShellState| {
                if s.expanded_tool.as_deref() == Some(tcid.as_str()) {
                    s.expanded_tool = None;
                } else {
                    s.expanded_tool = Some(tcid.clone());
                }
            })
            .child(r),
    );
    if expanded {
        let out: String = tl.output.chars().take(2000).collect();
        // upstream expanded tool detail: rounded terminal card — "bash" header
        // with copy affordance, "$ <command>" line, then mono output.
        let cmd_line = if tl.command.is_empty() { tl.label.clone() } else { tl.command.clone() };
        wrap = wrap.child(
            col().key(format!("toolout-{i}"))
                .my(6.0)
                .border(1.0, crate::theme::of(s.ui_dark_theme()).border)
                .radius(10.0)
                .child(
                    row().key(format!("toolout-{i}-hd"))
                        .px(10.0)
                        .py(4.0)
                        .items_center()
                        .child(
                            text("bash".to_string())
                                .font(type_::body())
                                .color(k.c.text_faint),
                        )
                        .child(el().w_full())
                        .child({
                            let copy_out: String = tl.output.chars().take(2000).collect();
                            el().key(format!("toolout-{i}-copy"))
                                .role("button")
                                .label("Copy output")
                                .size(16.0, 16.0)
                                .center()
                                .on_press_tx(move |_s: &mut ShellState, tx: &mut rune::Tx| {
                                    tx.copy(copy_out.clone());
                                })
                                .child(
                                    rune::icon(&rune_theme_opencode::icons::COPY, 11.0)
                                        .color(k.c.text_faint),
                                )
                        }),
                )
                .child(
                    col().key(format!("toolout-{i}-bd"))
                        .px(9.6)
                        .py(8.0)
                        .child(
                            row().key(format!("toolout-{i}-cmd"))
                                .gap(6.0)
                                .child(text("$".to_string()).font(type_::mono_caption()).color(k.c.text_faint))
                                .child(text(cmd_line).font(type_::mono_caption()).color(k.c.text_base).wrap()),
                        )
                        .child({
                            let (clean, spans) = ansi_rich(&out, k.c.text_muted);
                            rune::rich(clean, spans)
                                .font(type_::mono_caption())
                                .color(k.c.text_muted)
                                .w(560.0)
                                .wrap()
                        }),
                ),
        );
    }
    wrap
}

// Parse ANSI SGR color codes out of terminal output into rich-text spans,
// matching the upstream terminal card which renders ANSI-colored output.
fn ansi_rich(out: &str, base: rune::Color) -> (String, Vec<rune::Span>) {
    fn sgr_color(code: u32, dark: bool) -> rune::Color {
        // standard terminal palette, tuned to the app theme hues
        let hex = match code {
            30 | 40 => "#0d0d0d",
            31 | 41 => "#e5534b",
            32 | 42 => "#00a240",
            33 | 43 => "#b57e08",
            34 | 44 => "#90b8e8",
            35 | 45 => "#9673b9",
            36 | 46 => "#0891b2",
            37 | 47 => if dark { "#d4d4d4" } else { "#555555" },
            90 => "#6e6e6e",
            91 => "#ff6b61",
            92 => "#2ecc71",
            93 => "#e5a50a",
            94 => "#a8ccf0",
            95 => "#b08fd0",
            96 => "#22b8cf",
            _ => "#888888",
        };
        crate::theme::c(hex)
    }
    let mut clean = String::with_capacity(out.len());
    let mut spans: Vec<rune::Span> = Vec::new();
    let mut cur_color: Option<rune::Color> = None;
    let mut seg_start = 0usize;
    let bytes = out.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            // flush current segment
            if clean.len() > seg_start {
                if let Some(c) = cur_color {
                    spans.push(rune::Span::new(seg_start, clean.len()).color(c));
                }
            }
            seg_start = clean.len();
            // scan to end of escape sequence (letter terminator)
            let mut j = i + 2;
            while j < bytes.len() && !(bytes[j] as char).is_ascii_alphabetic() {
                j += 1;
            }
            if j >= bytes.len() {
                break;
            }
            let final_byte = bytes[j];
            let params = &out[i + 2..j];
            if final_byte == b'm' {
                for p in params.split(';') {
                    let code: u32 = p.parse().unwrap_or(0);
                    match code {
                        0 => {
                            cur_color = None;
                        }
                        1 => {}
                        38 | 48 => {}
                        _ => {
                            cur_color = Some(sgr_color(code, true));
                        }
                    }
                }
            }
            i = j + 1;
        } else {
            // copy one char (utf8 safe: find char boundary)
            let ch_len = utf8_len(bytes[i]);
            clean.push_str(&out[i..(i + ch_len).min(out.len())]);
            i += ch_len;
        }
    }
    if clean.len() > seg_start {
        if let Some(c) = cur_color {
            spans.push(rune::Span::new(seg_start, clean.len()).color(c));
        }
    }
    let _ = base;
    (clean, spans)
}

fn utf8_len(b: u8) -> usize {
    if b < 0x80 { 1 } else if b >> 5 == 0b110 { 2 } else if b >> 4 == 0b1110 { 3 } else { 4 }
}

pub(super) fn parse_iso(ts: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|d| d.timestamp())
        .unwrap_or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%dT%H:%M:%S%.f")
                .map(|d| d.and_utc().timestamp())
                .unwrap_or(0)
        })
}

pub(super) fn transcript(s: &ShellState, k: &Kit, win_h: f32) -> El {
    // upstream MessagesTimeline: user rows are right-aligned bubbles
    // (w-max max-w-[28rem] squircle rounded-[1rem] px-3.5 py-2.5), assistant rows are
    // full-width markdown with no role label, in the same 736px chat column as the composer.
    let mut list = col().key("transcript-list").gap(28.0).px(16.0).pt(16.0).pb(24.0).w_full();
    let total_msgs = s.messages.len();
    let visible_limit = s.transcript_visible_limit.max(40);
    let start_idx = total_msgs.saturating_sub(visible_limit);
    let mut tool_idx = 0usize;
    if start_idx > 0 {
        if let Some(first_visible_ts) = s.messages[start_idx..]
            .iter()
            .find(|m| !m.created_at.is_empty())
            .map(|m| m.created_at.as_str())
        {
            while tool_idx < s.tools.len() && s.tools[tool_idx].created_at.as_str() < first_visible_ts {
                tool_idx += 1;
            }
        }
        list = list.child(
            row().key("transcript-load-earlier-row")
                .w_full()
                .justify_center()
                .child(
                    el().key("transcript-load-earlier")
                        .role("button")
                        .label(format!("Load earlier messages ({start_idx} hidden)"))
                        .px(12.0)
                        .py(6.0)
                        .radius(999.0)
                        .fill(k.c.layer_01)
                        .border(1.0, k.c.border_base)
                        .hover_fill(k.c.layer_02)
                        .child(
                            text(format!("Load earlier messages ({start_idx} hidden)"))
                                .font(type_::mono_caption())
                                .color(k.c.text_muted),
                        )
                        .on_press(|s: &mut crate::state::ShellState| {
                            s.transcript_visible_limit = s.transcript_visible_limit.saturating_add(120);
                        }),
                ),
        );
    }
    let mut work_block: Option<El> = None;
    for (i, m) in s.messages.iter().enumerate().skip(start_idx) {
        if m.role == "assistant" {
            // upstream interleaving: inside one turn each intermediate assistant
            // text renders italic muted inside the work block, followed by the
            // tool phase it narrated; the final text renders as full markdown.
            let next_boundary = s.messages[i + 1..]
                .iter()
                .find(|n| n.role == "user" || n.role == "assistant")
                .map(|n| n.created_at.as_str())
                .unwrap_or("\u{10ffff}");
            let next_user = s.messages[i + 1..]
                .iter()
                .find(|n| n.role == "user")
                .map(|n| n.created_at.as_str())
                .unwrap_or("\u{10ffff}");
            let is_intermediate = s.messages[i + 1..]
                .iter()
                .take_while(|n| n.role != "user")
                .any(|n| n.role == "assistant");
            let batch_start = tool_idx;
            while tool_idx < s.tools.len() && s.tools[tool_idx].created_at.as_str() < next_boundary {
                tool_idx += 1;
            }
            let batch: Vec<usize> = (batch_start..tool_idx).collect();
            // the turn is live while working and no further user input has arrived
            let is_live = s.working && !s.messages[i + 1..].iter().any(|n| n.role == "user");
            if (!batch.is_empty() || is_intermediate) && work_block.is_none() {
                // trigger row — duration spans the whole turn's tools
                let start_ts = parse_iso(&m.created_at);
                let end_ts = if is_live {
                    chrono::Utc::now().timestamp()
                } else {
                    s.tools
                        .iter()
                        .filter(|t| t.created_at.as_str() < next_user)
                        .map(|t| parse_iso(&t.created_at))
                        .max()
                        .unwrap_or(start_ts)
                };
                let secs = (end_ts - start_ts).max(0);
                let dur = if secs >= 60 {
                    format!("{}m {}s", secs / 60, secs % 60)
                } else {
                    format!("{}s", secs)
                };
                let tkey = format!("turn-{}", m.created_at);
                let expanded = is_live || s.expanded_turns.contains(&tkey);
                let label = if is_live {
                    format!("Working for {}", dur)
                } else {
                    format!("Worked for {}", dur)
                };
                let chev = if expanded && !is_live { "\u{2304}" } else { "\u{203a}" };
                let label_text = if is_live { label.clone() } else { format!("{} {}", label, chev) };
                let tk = tkey.clone();
                let row_el = row().key(format!("{tkey}-row"))
                    // upstream trigger measures 28.5px tall, text-ui 13px muted 49%
                    .h(28.5)
                    .items_center()
                    .child(text(label_text).font(type_::body()).color(k.c.text_muted));
                // the whole work block — trigger plus rows — is one tight container
                // child; upstream packs these rows without the transcript's 28px gap.
                let mut blk = col().key(format!("{tkey}-block")).w_full();
                if is_live {
                    blk = blk.child(el().key(tkey.clone()).child(row_el));
                } else {
                    blk = blk.child(
                        el().key(tkey.clone())
                            .role("button")
                            .label(label.clone())
                            .on_press(move |s: &mut crate::state::ShellState| {
                                if s.expanded_turns.contains(&tk) {
                                    s.expanded_turns.remove(&tk);
                                } else {
                                    s.expanded_turns.insert(tk.clone());
                                }
                            })
                            .child(row_el),
                    );
                }
                work_block = Some(blk);
            }
            if let Some(mut blk) = work_block.take() {
                if is_intermediate && !m.body.trim().is_empty() {
                    // intermediate narration: italic muted, inside the block
                    let mut ifont = type_::body();
                    ifont.italic = true;
                    blk = blk.child(
                        el().key(format!("msg-{i}-inter"))
                            .py(2.0)
                            .child(
                                text(m.body.clone())
                                    .font(ifont)
                                    .color(k.c.text_muted)
                                    .wrap()
                                    .max_w(560.0)
                                    .min_w(0.0),
                            ),
                    );
                }
                let tkey2 = format!("turn-{}", m.created_at);
                if !batch.is_empty() && (is_live || s.expanded_turns.contains(&tkey2)) {
                    blk = emit_tool_batch(blk, s, k, &batch);
                }
                work_block = Some(blk);
            }
        }
        if m.role == "user" {
            if let Some(blk) = work_block.take() { list = list.child(blk); }
            let bubble = col()
                .key(format!("msg-{i}-bubble"))
                .w_fit()
                .max_w(448.0)
                .min_w(0.0)
                .fill(user_bubble_fill(s.ui_dark_theme()))
                // upstream: radius scales with chat font — 21.56 single-line,
                // 18.85 multiline (text longer than one line)
                .radius(if m.body.contains('\n') || m.body.chars().count() > 60 { 18.85 } else { 21.56 })
                .px(14.0)
                .py(10.0)
                .child({
                // upstream UserMessageCollapsibleText: collapsed clamp at 12 lines
                // with a Show more/less toggle under the text.
                let expanded = s.user_msg_expanded.as_deref() == Some(m.created_at.as_str());
                let t = text(m.body.clone()).font(type_::body()).color(k.c.text_base).wrap();
                let t = if !expanded { t.max_lines(12) } else { t };
                t.max_w(420.0).min_w(0.0)
            })
            .child({
                // rough line estimate: chars per line at 7px/char over the 560 cap
                let est_lines = (m.body.chars().count() as f32 * 7.0 / 420.0).ceil() as usize + m.body.matches('\n').count();
                if est_lines > 12 {
                    let expanded = s.user_msg_expanded.as_deref() == Some(m.created_at.as_str());
                    let key = m.created_at.clone();
                    el().key(format!("msg-{i}-clamp-toggle"))
                        .role("button")
                        .label(if expanded { "Show less".to_string() } else { "Show more".to_string() })
                        .on_press(move |s: &mut ShellState| {
                            if s.user_msg_expanded.as_deref() == Some(key.as_str()) {
                                s.user_msg_expanded = None;
                            } else {
                                s.user_msg_expanded = Some(key.clone());
                            }
                        })
                        .child(
                            text(if expanded { "Show less".to_string() } else { "Show more".to_string() })
                                .font(type_::body())
                                .color(k.c.text_faint),
                        )
                        .into()
                } else {
                    el().key(format!("msg-{i}-clamp-none")).h(0.0).into()
                }
            });
            // upstream user footer: right-aligned row under the bubble —
            // timestamp then Copy / Edit / Revert, hover-revealed upstream (always
            // visible here: rune rows cannot yet track group hover).
            let uhhmm = m.created_at.get(11..16).unwrap_or("");
            let uh: u32 = uhhmm.get(..2).and_then(|x| x.parse().ok()).unwrap_or(0);
            let umm = uhhmm.get(3..5).unwrap_or("00");
            let utime = if uhhmm.is_empty() {
                String::new()
            } else {
                let (h12, ampm) = if uh == 0 { (12, "AM") } else if uh < 12 { (uh, "AM") } else if uh == 12 { (12, "PM") } else { (uh - 12, "PM") };
                format!("{h12}:{umm} {ampm}")
            };
            let ucopy = m.body.clone();
            let ufooter = row().key(format!("msg-{i}-ufooter"))
                .gap(8.0)
                .pt(2.0)
                .items_center()
                .child(text(utime).font(type_::body()).color(k.c.text_faint))
                .child(
                    el().key(format!("ucopy-{i}"))
                        .role("button")
                        .label("Copy message")
                        .size(16.0, 16.0)
                        .center()
                        .child(rune::icon(&rune_theme_opencode::icons::COPY, 11.0).color(k.c.text_faint))
                        .on_press_tx(move |_s: &mut ShellState, tx: &mut rune::Tx| {
                            tx.copy(ucopy.clone());
                        }),
                )
                .child(
                    el().key(format!("uedit-{i}"))
                        .role("button")
                        .label("Edit message")
                        .size(16.0, 16.0)
                        .center()
                        .child(rune::icon(&crate::central_icons::CI_PENCIL, 11.0).color(k.c.text_faint)),
                )
                .child(
                    el().key(format!("urevert-{i}"))
                        .role("button")
                        .label("Revert to message")
                        .size(16.0, 16.0)
                        .center()
                        .child(rune::icon(&crate::central_icons::CI_UNDO, 11.0).color(k.c.text_faint)),
                );
            let ukey = m.created_at.clone();
            let ukey2 = ukey.clone();
            let ufoot = if s.hover_user_msg.as_deref() == Some(ukey.as_str()) {
                ufooter.into()
            } else {
                el().key(format!("msg-{i}-ufooter-none")).h(0.0).into()
            };
            list = list.child(
                col().key(format!("msg-{i}"))
                    .w_full()
                    .items_end()
                    .on_hover_change(move |s: &mut ShellState, inside: bool, _tx: &mut rune::Tx| {
                        if inside {
                            s.hover_user_msg = Some(ukey2.clone());
                        } else if s.hover_user_msg.as_deref() == Some(ukey2.as_str()) {
                            s.hover_user_msg = None;
                        }
                    })
                    .child(bubble)
                    .child(ufoot),
            );
        } else {
            let time_label = {
                let hhmm = m.created_at.get(11..16).unwrap_or("");
                let h: u32 = hhmm.get(..2).and_then(|x| x.parse().ok()).unwrap_or(0);
                let mm = hhmm.get(3..5).unwrap_or("00");
                if hhmm.is_empty() {
                    String::new()
                } else {
                    let (h12, ampm) = if h == 0 { (12, "AM") } else if h < 12 { (h, "AM") } else if h == 12 { (12, "PM") } else { (h - 12, "PM") };
                    format!("{h12}:{mm} {ampm}")
                }
            };
            let copy_body = m.body.clone();
            let actions = row().key(format!("msg-{i}-actions"))
                .gap(10.0)
                .pt(2.0)
                .items_center()
                .child(
                    el().key(format!("copy-{i}"))
                        .role("button")
                        .label("Copy message")
                        .size(16.0, 16.0)
                        .center()
                        .child(
                            rune::icon(&rune_theme_opencode::icons::COPY, 12.0)
                                .color(k.c.text_muted),
                        )
                        .on_press_tx(move |_s: &mut ShellState, tx: &mut rune::Tx| {
                            tx.copy(copy_body.clone());
                        }),
                )
                .child(
                    el().key(format!("fork-{i}"))
                        .role("button")
                        .label("Fork from message")
                        .size(16.0, 16.0)
                        .center()
                        .child(
                            rune::icon(&crate::central_icons::CI_FORK, 12.0)
                                .color(k.c.text_muted),
                        ),
                )
                .child(
                    el().key(format!("pin-msg-{i}"))
                        .role("button")
                        .label("Pin message")
                        .size(16.0, 16.0)
                        .center()
                        .child(
                            rune::icon(&crate::central_icons::CI_PIN, 12.0)
                                .color(k.c.text_muted),
                        ),
                )
                .child(
                    text(time_label).font(type_::body()).color(k.c.text_faint),
                );
            let is_intermediate = m.role == "assistant" && s.messages[i + 1..]
                .iter()
                .take_while(|n| n.role != "user")
                .any(|n| n.role == "assistant");
            if !is_intermediate {
                if let Some(blk) = work_block.take() { list = list.child(blk); }
                list = list.child(
                    col().key(format!("msg-{i}"))
                        .w_full()
                        .gap(2.0)
                        .child(crate::visuals::render_assistant_content(&m.body, &s.visuals, &format!("msg-{i}"), s, k))
                        .child(actions),
                );
            }
        }
    }
    if let Some(blk) = work_block.take() { list = list.child(blk); }
    if tool_idx < s.tools.len() {
        let batch: Vec<usize> = (tool_idx..s.tools.len()).collect();
        let block = col().key("trailing-tools-block").w_full();
        list = list.child(emit_tool_batch(block, s, k, &batch));
    }
    if s.working {
        // upstream: plain shimmering text, text-ui-lg font-medium muted — no icon prefix
        list = list.child(
            row().key("working-row")
                .items_center()
                .child(
                    motion::thinking_shimmer(
                        text("Thinking")
                            .font(type_::section())
                            .color(k.c.text_muted),
                    ),
                ),
        );
    }
    if s.messages.is_empty() && s.selected_thread.is_some() {
        list = list.child(
            text("")
                .font(type_::body())
                .color(k.c.text_faint),
        );
    }
    // explicit viewport height: the flex chain does not propagate bounded
    // heights reliably in the real window, so the composer gets pushed out.
    // window minus the 36pt tab strip, the composer wrap (112) and slack.
    col().key("transcript")
        .h((win_h - 160.0 - crate::cache_review::estimated_panel_height(s)).max(120.0))
        .w_full()
        .px(20.0 * crate::type_scale::ui_density_scale(s.appearance_density))
        .items_center()
        .scroll(rune::ScrollSpec::stick_bottom())
        .child(col().key("transcript-column").w_full().max_w(crate::composer::chat_column_max(s.appearance_chat_width)).min_w(0.0).child(list))
}
