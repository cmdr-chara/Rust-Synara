use crate::automations::truncate_chars;
use crate::{El, Kit, ShellState, col, el, motion, row, text, type_};

fn inbox_threads_card(s: &ShellState, k: &Kit, gap: f32) -> El {
    // upstream InboxTaskList groups: Needs you / In progress / Ready for review / Failed
    // upstream sort inside needsYou: approval → input → plan, then the rest.
    let mut needs: Vec<&crate::state::ThreadRow> = s.threads.iter().filter(|t| t.needs_you).collect();
    needs.sort_by_key(|t| match t.needs_reason.as_str() {
        "approve a command" => 0,
        "has a question" => 1,
        "plan ready" => 2,
        _ => 3,
    });
    let working: Vec<&crate::state::ThreadRow> = s.threads.iter().filter(|t| !t.needs_you && matches!(t.turn_status.as_str(), "running" | "in-progress" | "in_progress" | "streaming" | "queued" | "pending")).collect();
    let failed: Vec<&crate::state::ThreadRow> = s.threads.iter().filter(|t| !t.needs_you && matches!(t.turn_status.as_str(), "error" | "failed")).collect();
    let finished: Vec<&crate::state::ThreadRow> = s.threads.iter().filter(|t| !t.needs_you && !t.turn_status.is_empty() && !matches!(t.turn_status.as_str(), "running" | "in-progress" | "in_progress" | "streaming" | "queued" | "pending" | "error" | "failed")).collect();
    let total = needs.len() + working.len() + finished.len() + failed.len() + s.review_items.len();
    if total == 0 {
        return el().key("inbox-threads-empty").h(0.0).into();
    }
    let mut card = col().key("inbox-threads-card")
        .w_full()
        .mb(gap)
        .px(14.0)
        .py(10.0)
        .gap(8.0)
        .radius(16.0)
        .fill(k.c.layer_01);
    let group = |card: El, label: &str, rows: Vec<&crate::state::ThreadRow>, key: &str, k: &Kit| -> El {
        if rows.is_empty() { return card; }
        let mut g = col().key(format!("inbox-group-{key}")).w_full().gap(2.0);
        g = g.child(
            row().key(format!("inbox-group-{key}-head"))
                .items_center()
                .gap(6.0)
                .py(3.0)
                .child(text(label.to_string()).font(type_::mono_caption()).color(k.c.text_muted))
                .child(text(format!("{}", rows.len())).font(type_::ui_sm()).color(k.c.text_faint)),
        );
        for t in rows.iter().take(5) {
            let tid = t.id.clone();
            // upstream row: state glyph per group + title (+ reason suffix for needs/failed)
            let (icon, icon_color) = match key {
                "needs" => (&crate::central_icons::CI_CIRCLE_INFO, crate::theme::c("#3b82f6")),
                "working" => (&crate::central_icons::CI_LOADER, k.c.text_muted),
                "finished" => (&crate::central_icons::CI_CHECK_CIRCLE, crate::theme::c("#22c55e")),
                "failed" => (&crate::central_icons::CI_CIRCLE_X, crate::theme::c("#ef4444")),
                _ => (&crate::central_icons::CI_CIRCLE_INFO, k.c.text_muted),
            };
            let reason = if key == "failed" {
                "turn failed".to_string()
            } else if key == "needs" {
                t.needs_reason.clone()
            } else {
                String::new()
            };
            let title = truncate_chars(&t.title, 30);
            let icon_el: El = if key == "working" {
                motion::spin_stepped(
                    el().key(format!("inbox-spin-{}", t.id))
                        .size(13.0, 13.0)
                        .center()
                        .child(rune::icon(icon, 13.0).color(icon_color)),
                )
            } else {
                rune::icon(icon, 13.0).color(icon_color).into()
            };
            g = g.child(
                motion::interactive_row(
                    row().key(format!("inbox-thread-{key}-{}", t.id))
                        .role("button")
                        .w_full()
                        .px(4.0)
                        .py(3.0)
                        .radius(6.0)
                        .items_center()
                        .gap(8.0)
                        .child(icon_el)
                        .child(
                            col().key(format!("inbox-thread-{key}-{}-copy", t.id))
                                .grow(1.0)
                                .gap(1.0)
                                .child(text(title).font(type_::body()).color(k.c.text_base))
                                .child({
                                    let project = s.projects.iter().find(|p| p.id == t.project_id).map(|p| p.name.clone()).unwrap_or_default();
                                    let meta = if reason.is_empty() {
                                        project.clone()
                                    } else if project.is_empty() {
                                        reason.clone()
                                    } else {
                                        format!("{} · {}", project, reason)
                                    };
                                    text(truncate_chars(&meta, 34)).font(rune::TextStyle::new(10.0, 400.0)).color(k.c.text_faint)
                                }),
                        )
                        .child(text(t.time_display.clone()).font(rune::TextStyle::new(10.0, 400.0)).color(k.c.text_faint)),
                    k.c.layer_02,
                )
                .on_press(move |_s: &mut ShellState| {
                    crate::commands::send(crate::commands::ShellCommand::OpenThread(tid.clone()));
                }),
            );
        }
        // append group into the card column
        let mut card_col = card;
        card_col = card_col.child(g);
        card_col
    };
    if needs.is_empty() && !s.review_items.is_empty() {
        // upstream: the Needs-you heading count includes PR review items
        card = card.child(
            row().key("inbox-group-needs-head")
                .items_center()
                .gap(6.0)
                .py(3.0)
                .child(text("Needs you".to_string()).font(type_::mono_caption()).color(k.c.text_muted))
                .child(text(format!("{}", s.review_items.len())).font(type_::ui_sm()).color(k.c.text_faint)),
        );
    } else {
        card = group(card, "Needs you", needs.clone(), "needs", k).into();
    }
    // PR review row inside needs-you group per upstream
    if !s.review_items.is_empty() {
        let n = s.review_items.len();
        card = card.child(
            row().key("inbox-pr-review-row")
                .role("button")
                .w_full()
                .items_center()
                .gap(8.0)
                .py(3.0)
                .on_press(|s: &mut ShellState| {
                    s.surface = "codereview".into();
                    crate::commands::send(crate::commands::ShellCommand::FetchCodeReview);
                })
                .child(text(truncate_chars(&format!("{} {} to review", n, if n == 1 { "pull request" } else { "pull requests" }), 34)).font(type_::body()).color(k.c.text_base)),
        );
    }
    card = group(card, "In progress", working, "working", k).into();
    card = group(card, "Ready for review", finished, "finished", k).into();
    card = group(card, "Failed", failed, "failed", k).into();
    card.into()
}

pub fn inbox_summary_line(s: &crate::state::ShellState) -> String {
    // upstream: "{date}. N thing(s) need you.{tasks}" composite — needsYou threads
    // (approval/input/plan) + review requests + automation triage unread runs.
    let base = inbox_greeting();
    let threads_n = s.threads.iter().filter(|t| t.needs_you).count();
    let reviews_n = s.review_items.len();
    let automation_n: usize = s.automations.iter()
        .map(|a| a.runs.iter().filter(|r| r.unread).count())
        .sum();
    let needs = threads_n + reviews_n + automation_n;
    let open_tasks = s.todos.iter().filter(|(_, _, d, _)| !d).count();
    let task_summary = if open_tasks > 0 {
        format!(" {} {} to do.", open_tasks, if open_tasks == 1 { "task" } else { "tasks" })
    } else { String::new() };
    if needs > 0 {
        format!("{}. {} {} you.{}", base, needs, if needs == 1 { "thing needs" } else { "things need" }, task_summary)
    } else if open_tasks > 0 {
        format!("{}.{}", base, task_summary)
    } else {
        format!("{}. You're all caught up.", base)
    }
}

pub fn inbox_greeting() -> String {
    // upstream: "Good morning/afternoon/evening, weekday, month day."
    let now = chrono::Local::now();
    let hour = now.format("%H").to_string().parse::<u32>().unwrap_or(12);
    let part = if hour < 12 { "Good morning" } else if hour < 18 { "Good afternoon" } else { "Good evening" };
    format!("{}. {}", part, now.format("%A, %B %-d"))
}

pub(super) fn inbox_surface(s: &ShellState, k: &Kit, pane_width: f32) -> El {
    // InboxView uses container breakpoints, including when a dock narrows the pane.
    let wide = pane_width >= 1024.0;
    let regular = pane_width >= 672.0;
    let padding = if wide { 40.0 } else if regular { 32.0 } else { 20.0 };
    let gap = if regular { 16.0 } else { 12.0 };
    let section_gap = if regular { 28.0 } else { 20.0 };
    let width = (pane_width.min(1760.0) - 2.0 * padding).max(1.0);
    // Four and eight tracks of a twelve-column grid, with one shared gutter.
    let left_width = if wide { (width + gap) / 3.0 - gap } else { width };
    let right_width = if wide { width - left_width - gap } else { width };
    let recap_padding = if right_width >= 512.0 { 28.0 } else { 20.0 };
    let text_width = (right_width - 2.0 * recap_padding).max(1.0);
    let grid = if wide { row() } else { col() };
    // upstream: the digest card renders only when buildInboxDigest yields sentences —
    // anything to say about today or yesterday. with no usage at all the section is a
    // single plain tile line, and the tiles grid disappears with it.
    let has_digest = s.recap_today_prompts > 0 || s.recap_yesterday_prompts > 0;
    let quota = || {
        (!s.quota_value.is_empty()).then(|| inbox_tile(
            "inbox-tile-quota",
            s.quota_title.clone(),
            s.quota_value.clone(),
            s.quota_detail.clone(),
            k,
        ))
    };
    let content: El = col().key("inbox-content")
        .w_full()
        .max_w(1760.0)
        .px(padding)
        .py(padding)
        .gap(section_gap)
        .child(
            row().key("inbox-header")
                .w_full()
                .gap(12.0)
                .items_end()
                .child(text("Inbox").font(rune::TextStyle::new(if regular { 30.0 } else { 24.0 }, 500.0).lh(if regular { 36.0 } else { 32.0 }).tracking(-0.75)).color(k.c.text_base))
                .child(
                    text(inbox_summary_line(s))
                        .w((width - 84.0).max(1.0))
                        .wrap()
                        .font(if regular { type_::ui_lg_regular() } else { type_::body() })
                        .color(k.c.text_muted),
                ),
        )
        .child(
            grid.key("inbox-grid")
                .w_full()
                .gap(gap)
                .items_start()
                .child(
                    col().key("inbox-left-col")
                        .w(left_width)
                        .min_w(0.0)
                        .child(inbox_threads_card(s, k, gap))
                        .child(
                    col().key("inbox-card")
                        .w_full()
                        .px(20.0)
                        .py(12.0)
                        .gap(2.0)
                        .radius(16.0)
                        .fill(if s.ui_dark_theme() { crate::theme::c("#131313") } else { crate::theme::c("#f6f6f6") })
                        .child(
                            row().key("inbox-tabs")
                                .w_full()
                                .h(28.0)
                                .items_center()
                                .child(
                                    row().key("inbox-tab-today")
                                        .gap(6.0)
                                        .child(text("Today's tasks").font(type_::ui_sm()).color(k.c.text_muted))
                                        .child(text(format!("{}", s.todos.iter().filter(|(_, _, d, _)| !d).count())).font(type_::ui_sm()).color(k.c.text_muted)),
                                )
                                .child(el().key("inbox-tabs-spacer").grow(1.0))
                                .child(
                                    el().key("inbox-all-tasks")
                                        .role("button")
                                        .label("All tasks")
                                        .child(text("All tasks").font(type_::ui_sm()).color(k.c.text_muted))
                                        .on_press(|s: &mut ShellState| {
                                            crate::workspace_sidebar::open_rail_item(s, "tasks");
                                        }),
                                ),
                        )
                        .child(
                            row().key("inbox-add")
                                .w_full()
                                .h(40.0)
                                .gap(12.0)
                                .items_center()
                                .child(
                                    el().key("inbox-add-circle")
                                        .size(18.0, 18.0)
                                        .radius(9.0)
                                        .border(1.5, k.c.text_faint),
                                )
                                .child(
                                    el().key("inbox-add-text").shrink().grow(1.0).child(
                                        rune::text_input(&s.inbox_input, type_::body())
                                            .single_line()
                                            .key("inbox-task-input")
                                            .label("New task")
                                            .grow(1.0)
                                            .placeholder("Add a task for today, or press Tab to hand it to an agent", k.c.text_faint)
                                            .on_edit(|s: &mut ShellState| &mut s.inbox_input)
                                            .on_submit(|s: &mut ShellState, _tx| {
                                                let t = s.inbox_input.text.clone();
                                                if !t.trim().is_empty() {
                                                    s.inbox_input = rune::TextEdit::new("");
                                                    crate::commands::send(crate::commands::ShellCommand::CreateTodo(t));
                                                }
                                            })
                                            .into(),
                                    ),
                                ),
                        ),
                )
                )
                .child(
                    col().key("inbox-right-col")
                        .w(right_width)
                        .min_w(0.0)
                        .gap(12.0)
                        .child(if !has_digest {
                            // upstream empty digest: bare tile, one muted line, nothing else
                            col().key("inbox-recap-empty")
                                .w_full()
                                .px(recap_padding)
                                .py(24.0)
                                .radius(16.0)
                                .fill(if s.ui_dark_theme() { crate::theme::c("#131313") } else { k.c.layer_02 })
                                        .child(
                                    text("Nothing ran yet today. This fills in as your agents work.".to_string())
                                        .w(text_width)
                                        .wrap()
                                        .font(type_::ui_lg_regular())
                                        .color(k.c.text_muted),
                                )
                                .into()
                        } else {
                            col().key("inbox-recap-card")
                                .w_full()
                                .px(recap_padding)
                                .py(24.0)
                                .gap(20.0)
                                .radius(16.0)
                                .fill(k.c.layer_02)
                                .child(
                                    // upstream DigestCard: header row INSIDE the tile,
                                    // small muted, "Updated HH:MM" tabular on the right.
                                    row().key("inbox-day-section-header")
                                        .w_full()
                                        .items_center()
                                        .child(text("Your day so far".to_string()).font(type_::body()).color(k.c.text_muted))
                                        .child(el().key("inbox-day-sec-spacer").grow(1.0))
                                        .child(text(format!("Updated {}", s.general.clock(chrono::Local::now().time()))).font(type_::body()).color(k.c.text_faint)),
                                )
                                .child(
                                    el().key("inbox-recap-text").child({
                                        // upstream digest copy: composed sentences — prompts across chats with a
                                        // yesterday delta, where the work went, agent time with failures.
                                        let bold = type_::body();
                                        let fmt_tokens = |n: i64| -> String {
                                            if n >= 1000 {
                                                let v = n as f64 / 1000.0;
                                                let r = (v * 10.0).round() / 10.0;
                                                if r == r.trunc() { format!("{}k", r as i64) } else { format!("{r:.1}k") }
                                            } else { format!("{n}") }
                                        };
                                        let plural = |n: i64, one: &str, many: &str| -> String {
                                            if n == 1 { format!("{n} {one}") } else { format!("{n} {many}") }
                                        };
                                        let mut sentence;
                                        if s.recap_today_prompts == 0 && s.recap_today_tokens == 0 {
                                            if s.recap_yesterday_prompts > 0 {
                                                let model_bit = {
                                                    let m = if s.recap_top_model.is_empty() { "Adaptive" } else { s.recap_top_model.rsplit('/').next().unwrap_or(&s.recap_top_model) };
                                                    format!(", mostly with **{m}**.")
                                                };
                                                sentence = format!(
                                                    "Nothing ran yet today. Yesterday you sent **{}** and used **{} tokens**{}",
                                                    plural(s.recap_yesterday_prompts, "prompt", "prompts"),
                                                    fmt_tokens(s.recap_yesterday_tokens),
                                                    model_bit,
                                                );
                                            } else {
                                                sentence = "Nothing ran yet today.".to_string();
                                            }
                                        } else {
                                            let delta = if s.recap_yesterday_prompts > 0 && s.recap_today_prompts != s.recap_yesterday_prompts {
                                                let pct = (s.recap_today_prompts - s.recap_yesterday_prompts).abs() * 100 / s.recap_yesterday_prompts.max(1);
                                                if s.recap_today_prompts > s.recap_yesterday_prompts {
                                                    format!(", {pct}% more than this time yesterday")
                                                } else {
                                                    format!(", {pct}% fewer than this time yesterday")
                                                }
                                            } else {
                                                String::new()
                                            };
                                            sentence = format!(
                                                "You sent **{}** across **{}{}**.",
                                                plural(s.recap_today_prompts, "prompt", "prompts"),
                                                plural(s.recap_chats.max(1), "chat", "chats"),
                                                delta,
                                            );
                                            if !s.recap_proj_title.is_empty() && !s.recap_top_model.is_empty() {
                                                sentence.push_str(&format!(
                                                    " Most of it went into **{}**, with ✿ **{}** doing the work.",
                                                    s.recap_proj_title,
                                                    s.recap_top_model.rsplit('/').next().unwrap_or(&s.recap_top_model),
                                                ));
                                            }
                                            if s.recap_agent_ms > 0 {
                                                let secs = s.recap_agent_ms / 1000;
                                                let mins = secs / 60;
                                                let dur = if mins >= 60 {
                                                    format!("{}h {}m", mins / 60, mins % 60)
                                                } else if mins >= 1 {
                                                    format!("{mins}m")
                                                } else {
                                                    format!("{secs}s")
                                                };
                                                let failed_bit = if s.recap_failed_turns == 0 { ".".to_string() } else { format!(", and **{}** failed.", plural(s.recap_failed_turns, "turn", "turns")) };
                                                sentence.push_str(&format!(" Your agents ran for **{dur}**{failed_bit}"));
                                            }
                                        }
                                        let _ = bold;
                                        let _ = fmt_tokens;
                                        // upstream copy: text-ui-xl (~20px) leading-relaxed, muted,
                                        // facts bold in the foreground color. rendered as one
                                        // wrapping text with bold spans over the **-marked ranges.
                                        let mut plain = String::new();
                                        let mut spans: Vec<rune::Span> = Vec::new();
                                        let mut rest = sentence.as_str();
                                        let mut bold_on = false;
                                        loop {
                                            match rest.find("**") {
                                                Some(i) => {
                                                    let chunk = &rest[..i];
                                                    let start = plain.len();
                                                    plain.push_str(chunk);
                                                    if bold_on && !chunk.is_empty() {
                                                        spans.push(rune::Span::new(start, plain.len()).bold().color(k.c.text_base));
                                                    }
                                                    bold_on = !bold_on;
                                                    rest = &rest[i + 2..];
                                                }
                                                None => {
                                                    let start = plain.len();
                                                    plain.push_str(rest);
                                                    if bold_on && !rest.is_empty() {
                                                        spans.push(rune::Span::new(start, plain.len()).bold().color(k.c.text_base));
                                                    }
                                                    break;
                                                }
                                            }
                                        }
                                        el().key("inbox-recap-md").w_full().child(
                                            text(plain)
                                                .font(rune::TextStyle { size: 20.0, weight: 400.0, line_height: 32.0, ..rune::TextStyle::new(20.0, 400.0) })
                                                .color(k.c.text_muted)
                                                .spans(spans)
                                                .w(text_width)
                                                .wrap(),
                                        ).into()
                                    }),
                                )
                                .child(el().key("inbox-recap-divider").w_full().h(1.0).fill(k.c.border_base))
                                .child(crate::inbox_slots::slot_columns(s, k))
                                .into()
                        })
                        .children(
                            if !has_digest {
                                quota()
                            } else if s.recap_today_prompts == 0 {
                                // upstream empty-day: "Yesterday you used" + "Left on Devin, weekly" tiles only
                                let yt = if s.recap_yesterday_tokens >= 1000 {
                                    let v = s.recap_yesterday_tokens as f64 / 1000.0;
                                    let r = (v * 10.0).round() / 10.0;
                                    if r == r.trunc() { format!("{}k tokens", r as i64) } else { format!("{r:.1}k tokens") }
                                } else { format!("{} tokens", s.recap_yesterday_tokens) };
                                let detail = if s.recap_yesterday_prompts == 0 { "No prompts".to_string() } else { format!("{} prompts, mostly {}", s.recap_yesterday_prompts, if s.recap_top_model.is_empty() { "Adaptive".to_string() } else { s.recap_top_model.rsplit('/').next().unwrap_or(&s.recap_top_model).to_string() }) };
                                Some(col().key("inbox-tile-grid")
                                    .w_full()
                                    .gap(12.0)
                                    .child(
                                        (if right_width < 420.0 { col() } else { row() }).key("inbox-tiles-empty")
                                            .w_full()
                                            .gap(12.0)
                                            .child(inbox_tile("inbox-tile-yesterday", "Yesterday you used".to_string(), yt, detail, k))
                                            .children(quota())
                                    )
                                    .into())
                            } else {
                                Some(col().key("inbox-tile-grid")
                                .w_full()
                                .gap(12.0)
                                .child({
                                    let model_name = if s.recap_top_model.is_empty() { "—".to_string() } else { s.recap_top_model.rsplit('/').next().unwrap_or(&s.recap_top_model).to_string() };
                                    let pct = if s.recap_total_tokens > 0 { s.recap_model_tokens * 100 / s.recap_total_tokens } else { 0 };
                                    let turns_label = if s.recap_model_turns == 1 { "turn" } else { "turns" };
                                    let model_detail = if s.recap_model_turns == 0 { "No turns yet".to_string() } else { format!("{pct}% of tokens, {} {turns_label}", s.recap_model_turns) };
                                    (if right_width < 520.0 { col() } else { row() }).key("inbox-tiles-row1")
                                        .w_full()
                                        .gap(12.0)
                                        .child(inbox_tile("inbox-tile-model", "Your best model was".to_string(), model_name, model_detail, k))
                                        .child({
                                            let fmt_tok = |n: i64| -> String { if n >= 1000 { let v = n as f64 / 1000.0; let r = (v * 10.0).round() / 10.0; if r == r.trunc() { format!("{}k", r as i64) } else { format!("{r:.1}k") } } else { format!("{n}") } };
                                            let pp = if s.recap_proj_prompts == 1 { "prompt" } else { "prompts" };
                                            let detail = if s.recap_proj_prompts == 0 { "No prompts yet".to_string() } else { format!("{} {pp}, {} tokens", s.recap_proj_prompts, fmt_tok(s.recap_proj_tokens)) };
                                            let title = if s.recap_proj_title.is_empty() { "—".to_string() } else { s.recap_proj_title.clone() };
                                            inbox_tile("inbox-tile-project", "You worked most on".to_string(), title, detail, k)
                                        })
                                        .child({
                                            let fmt_tok = |n: i64| -> String { if n >= 1000 { let v = n as f64 / 1000.0; let r = (v * 10.0).round() / 10.0; if r == r.trunc() { format!("{}k", r as i64) } else { format!("{r:.1}k") } } else { format!("{n}") } };
                                            let cache_detail = if s.recap_cache_tokens > 0 { format!("{} from cache", fmt_tok(s.recap_cache_tokens)) } else { "Cache reads included".to_string() };
                                            let tok_total = fmt_tok(s.recap_total_tokens);
                                            inbox_tile("inbox-tile-tokens", "You used".to_string(), format!("{tok_total} tokens"), cache_detail, k)
                                        })
                                })
                                .child({
                                    let secs = s.recap_agent_ms / 1000;
                                    let mins = secs / 60;
                                    let dur = if mins >= 60 { format!("{}h {}m", mins / 60, mins % 60) } else if mins >= 1 { format!("{mins}m") } else { format!("{secs}s") };
                                    // upstream detail: "Mostly {morning|afternoon|evening}{, N failed}" / "Nothing failed"
                                    let dominant_slot = {
                                        // hour buckets start at 4am: morning = idx 0..8 (4am-noon),
                                        // afternoon = idx 8..14, evening = idx 14..end
                                        let sum = |r: std::ops::Range<usize>| -> i64 {
                                            s.recap_hour_tokens.iter().enumerate().filter(|(i, _)| r.contains(i)).map(|(_, v)| *v).sum()
                                        };
                                        let m = sum(0..8);
                                        let a = sum(8..14);
                                        let e = sum(14..24);
                                        if m >= a && m >= e { "morning" } else if a >= e { "afternoon" } else { "evening" }
                                    };
                                    let agent_detail = if s.recap_failed_turns == 0 {
                                        "Nothing failed".to_string()
                                    } else {
                                        format!("Mostly {dominant_slot}, {} failed", s.recap_failed_turns)
                                    };
                                    (if right_width < 420.0 { col() } else { row() }).key("inbox-tiles-row2")
                                        .w_full()
                                        .gap(12.0)
                                        .child(inbox_tile("inbox-tile-agents", "Your agents worked for".to_string(), dur, agent_detail, k))
                                        .children(quota())
                                }).into())
                            }
                        )
                ),
        )
        .child(
            row().key("inbox-signin")
                .w_full()
                .items_center()
                .child(
                    el().key("inbox-signin-text").grow(1.0).child(
                        text("Sign in to automatically save private recaps across your devices.")
                            .w((width - 80.0).max(1.0))
                            .wrap()
                            .font(type_::ui_sm())
                            .color(k.c.text_muted),
                    ),
                )
                .child(
                    row().key("inbox-signin-btn")
                        .role("button")
                        .label("Sign in")
                        .px(10.0)
                        .py(4.0)
                        .radius(6.0)
                        .border(1.0, k.c.border_base)
                        .child(text("Sign in").font(type_::body()).color(k.c.text_base))
                        .on_press(|_s: &mut ShellState| {
                            crate::commands::send(crate::commands::ShellCommand::SignInSso("google".to_string()));
                        }),
                ),
        )
        .into();
    col().key("inbox")
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .items_center()
        .scroll(rune::ScrollSpec::default())
        .fill(k.c.bg_base)
        .child(content)
}

// upstream recap tile anatomy: quiet truncated lead, value row (18px glyph +
// text-ui-xl medium tabular value), tone-colored truncated detail row.
fn inbox_tile(key: &str, lead: String, value: String, detail: String, k: &Kit) -> El {
    // upstream CompactTile: rounded-2xl bg-muted, min-h 104px, justify-between,
    // value text-ui-xl (~20px) font-medium tabular, glyph 18px, detail sm muted.
    let remaining = value.strip_suffix('%').and_then(|v| v.parse::<u8>().ok());
    col().key(key.to_string())
        .grow(1.0)
        .min_w(0.0)
        .shrink()
        .w_full()
        .h(115.0)
        .px(16.0)
        .py(14.0)
        .justify_between()
        .radius(16.0)
        .fill(k.c.layer_02)
        .child(text(lead).font(type_::ui_sm()).color(k.c.text_muted).truncate())
        .child(
            row().key(format!("{key}-value")).gap(8.0).items_center()
                .child(rune::icon(&crate::rail_icons::ADAPTIVE_DOTS, 18.0).color(k.c.text_base))
                .child(text(value).font(rune::TextStyle::new(20.0, 500.0)).color(k.c.text_base).truncate()),
        )
        .child(
            row().key(format!("{key}-detail-row")).gap(8.0).items_center()
                .child(
                    if let Some(percent) = remaining {
                        // upstream UsageProgressTrack: h-1 w-14 rounded track with the
                        // orange used-portion fill (quota tiles only).
                        el().key(format!("{key}-track"))
                            .size(56.0, 4.0)
                            .radius(2.0)
                            .fill(k.c.border_base)
                            .child(
                                el().key(format!("{key}-track-fill"))
                                    .size(56.0 * f32::from(percent.min(100)) / 100.0, 4.0)
                                    .radius(2.0)
                                    .fill(k.c.text_accent),
                            )
                            .into()
                    } else {
                        el().key(format!("{key}-no-track")).size(0.0, 0.0).into()
                    },
                )
                .child(text(detail).font(type_::ui_sm()).color(k.c.text_muted).truncate()),
        )
}
