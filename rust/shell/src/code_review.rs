use crate::automations::truncate_chars;
use crate::{Color, El, Kit, ShellState, col, display_font, el, rail_icons, row, text, type_};

fn review_row_glyph(r: &crate::state::ReviewRow) -> (&'static rune::Icon, rune::Color) {
    // upstream GitHubItemStateGlyph: open PR green, merged purple, closed red; issues similar
    if r.kind == "issue" {
        let color = if r.state == "CLOSED" || r.state == "closed" { crate::theme::c("#a371f7") } else { crate::theme::c("#3fb950") };
        return (&crate::central_icons::CI_CIRCLE_INFO, color);
    }
    let color = if r.is_draft {
        crate::theme::c("#6e7681")
    } else if r.state == "MERGED" || r.state == "merged" {
        crate::theme::c("#a371f7")
    } else if r.state == "CLOSED" || r.state == "closed" {
        crate::theme::c("#f85149")
    } else {
        crate::theme::c("#3fb950")
    };
    (&crate::central_icons::CI_BRANCH_SIMPLE, color)
}

pub(super) fn codereview_surface(s: &ShellState, k: &Kit) -> El {
    // upstream code review: left sub-sidebar (search, all/prs/issues tabs, list)
    // + main pane asking to select a PR or issue.
    row().key("codereview")
        .grow(1.0)
        .w_full()
        .fill(k.c.bg_base)
        .child(
            col().key("cr-sidebar")
                .w(304.0)
                .h_full()
                .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
                .px(14.0)
                .pt(18.0)
                .pb(10.0)
                .gap(10.0)
                .child(
                    row().key("cr-header")
                        .items_center()
                        .child(
                            el().key("cr-title").grow(1.0).child(
                                text("Code review").font(display_font(17.0)).color(k.c.text_base),
                            ),
                        )
                        .child(
                            el().key("cr-sort-btn")
                                .role("button")
                                .label(if s.review_sort == "newest" { "Sort: Newest".to_string() } else { "Sort: Recently updated".to_string() })
                                .size(20.0, 20.0)
                                .center()
                                .radius(5.0)
                                .on_press(|s: &mut ShellState| { s.cr_sort_menu_open = !s.cr_sort_menu_open; })
                                .child(rune::icon(&crate::central_icons::CI_SORT, 12.0).color(if s.cr_sort_menu_open { k.c.text_base } else { k.c.text_muted })),
                        )
                        .child(el().key("cr-hgap0").w(8.0))
                        .child(
                            el().key("cr-filter-btn")
                                .role("button")
                                .label(if s.cr_filter_state != "open" { "Filter (1 active)".to_string() } else { "Filter".to_string() })
                                .size(20.0, 20.0)
                                .center()
                                .radius(5.0)
                                .on_press(|s: &mut ShellState| { s.cr_filter_menu_open = !s.cr_filter_menu_open; })
                                .child(rune::icon(&rune_theme_opencode::icons::OUTLINE_SLIDERS, 12.0).color(if s.cr_filter_state != "open" { k.c.text_base } else { k.c.text_muted })),
                        )
                        .child(el().key("cr-hgap").w(8.0))
                        .child(
                            el().key("cr-more-btn")
                                .role("button")
                                .label("More code review actions".to_string())
                                .size(20.0, 20.0)
                                .center()
                                .radius(5.0)
                                .on_press(|s: &mut ShellState| { s.cr_more_menu_open = !s.cr_more_menu_open; })
                                .child(rune::icon(&rune_theme_opencode::icons::OUTLINE_DOTS, 12.0).color(k.c.text_muted)),
                        ),
                )
                .child(
                    row().key("cr-search")
                        .w_full()
                        .px(8.0)
                        .py(5.0)
                        .gap(6.0)
                        .items_center()
                        .radius(7.0)
                        .border(1.0, k.c.border_base)
                        .child(rune::icon(&rune_theme_opencode::icons::MAGNIFYING_GLASS, 10.0).color(k.c.text_muted))
                        .child(
                            el().key("cr-search-input-wrap").grow(1.0).child(
                                rune::text_input(&s.cr_search_input, type_::LABEL)
                                    .key("cr-search-input")
                                    .grow(1.0)
                                    .placeholder("Search or paste a PR link", k.c.text_faint)
                                    .on_edit(|s: &mut ShellState| &mut s.cr_search_input)
                                    .into(),
                            ),
                        ),
                )
                .child(
                    row().key("cr-tabs")
                        .gap(12.0)
                        .items_center()
                        .child({
                            let pr_count = s.review_items.iter().filter(|r| r.kind == "pullRequest").count();
                            let issue_count = s.review_items.iter().filter(|r| r.kind == "issue").count();
                            let all_count = s.review_items.len();
                            let mut tabs_row = row().key("cr-kind-tabs-inner").items_center().gap(10.0);
                            for (tab, label, count) in [("all", "All", all_count), ("pullRequest", "PRs", pr_count), ("issue", "Issues", issue_count)] {
                                let active = s.review_kind_tab == tab;
                                let tname = tab.to_string();
                                tabs_row = tabs_row.child(
                                    el().key(format!("cr-kind-{tab}"))
                                        .role("button")
                                        .label(format!("{label}, {count}"))
                                        .px(7.0)
                                        .py(2.0)
                                        .radius(6.0)
                                        .fill(if active { k.c.layer_02 } else { Color::TRANSPARENT })
                                        .on_press(move |s: &mut ShellState| { s.review_kind_tab = tname.clone(); })
                                        .child(text(format!("{label}  {count}")).font(type_::LABEL).color(if active { k.c.text_base } else { k.c.text_muted })),
                                );
                            }
                            tabs_row
                        }),
                )
                .child(if s.cr_filter_state == "open" {
                    el().key("cr-chips-none").h(0.0).into()
                } else {
                    // upstream active filter chips: one per active filter, round X removes it,
                    // trailing plain Clear button.
                    let label = match s.cr_filter_state.as_str() {
                        "closed" => "Closed",
                        "merged" => "Merged",
                        _ => "Open",
                    };
                    row().key("cr-filter-chips")
                        .items_center()
                        .gap(6.0)
                        .child(
                            row().key("cr-chip-state")
                                .items_center()
                                .gap(4.0)
                                .pl(8.0)
                                .pr(4.0)
                                .py(2.0)
                                .radius(10.0)
                                .fill(k.c.layer_02)
                                .child(text(label).font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_base))
                                .child(
                                    el().key("cr-chip-state-x")
                                        .role("button")
                                        .label(format!("Remove filter: {label}"))
                                        .size(14.0, 14.0)
                                        .center()
                                        .radius(7.0)
                                        .on_press(|s: &mut ShellState| { s.cr_filter_state = "open".into(); })
                                        .child(text("×").font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_muted)),
                                ),
                        )
                        .child(
                            el().key("cr-chips-clear")
                                .role("button")
                                .label("Clear".to_string())
                                .px(6.0)
                                .py(2.0)
                                .on_press(|s: &mut ShellState| { s.cr_filter_state = "open".into(); })
                                .child(text("Clear").font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_muted)),
                        )
                        .into()
                })
                .child(if s.review_items.is_empty() {
                    col().key("cr-empty")
                        .w_full()
                        .grow(1.0)
                        .pt(76.0)
                        .items_center()
                        .gap(6.0)
                        .child(
                            text("No projects yet")
                                .font(rune::TextStyle::new(14.0, 600.0).lh(21.0))
                                .color(k.c.text_base),
                        )
                        .child(
                            text("Code review lists pull requests and issues from the GitHub repositories of your projects.")
                                .w(222.0)
                                .wrap()
                                .align(rune::Align::Center)
                                .font(rune::TextStyle::new(13.0, 400.0).lh(17.9))
                                .color(k.c.text_muted),
                        )
                        .into()
                } else {
                    let mut list = col().key("cr-list").w_full().grow(1.0).gap(2.0);
                    let sort_epoch = |r: &crate::state::ReviewRow| -> i64 {
                        let iso = if s.review_sort == "updated" { r.updated_iso.as_str() } else { r.created_iso.as_str() };
                        crate::commands::parse_iso_seconds_pub(iso).unwrap_or(0)
                    };
                    let kind_match = |r: &crate::state::ReviewRow| -> bool {
                        s.review_kind_tab == "all" || r.kind == s.review_kind_tab
                    };
                    let state_match = |r: &crate::state::ReviewRow| -> bool {
                        match s.cr_filter_state.as_str() {
                            "open" => r.state.to_uppercase() == "OPEN",
                            "closed" => r.state.to_uppercase() == "CLOSED",
                            "merged" => r.state.to_uppercase() == "MERGED",
                            _ => true,
                        }
                    };
                    let query = s.cr_search_input.text.trim().to_lowercase();
                    let search_match = |r: &crate::state::ReviewRow| -> bool {
                        query.is_empty()
                            || r.title.to_lowercase().contains(&query)
                            || r.author.to_lowercase().contains(&query)
                            || format!("#{}", r.number) == query
                            || r.number.to_string() == query.trim_start_matches('#')
                    };
                    let mut pinned_rows: Vec<&crate::state::ReviewRow> = s.review_items.iter().filter(|r| r.pinned && kind_match(r) && state_match(r) && search_match(r)).collect();
                    let mut unpinned_rows: Vec<&crate::state::ReviewRow> = s.review_items.iter().filter(|r| !r.pinned && kind_match(r) && state_match(r) && search_match(r)).collect();
                    pinned_rows.sort_by(|a, b| sort_epoch(b).cmp(&sort_epoch(a)));
                    unpinned_rows.sort_by(|a, b| sort_epoch(b).cmp(&sort_epoch(a)));
                    if !pinned_rows.is_empty() {
                        list = list.child(
                            el().key("cr-sec-pinned").px(8.0).pt(2.0).pb(2.0).child(
                                text("Pinned").font(rune::TextStyle::new(12.0, 400.0)).color(k.c.text_muted),
                            ),
                        );
                    }
                    let ordered: Vec<&&crate::state::ReviewRow> = pinned_rows.iter().chain(unpinned_rows.iter()).collect();
                    let mut after_pins = false;
                    let total_rows = ordered.len();
                    let shown = s.review_rows_shown.min(total_rows);
                    let ordered: Vec<&&crate::state::ReviewRow> = ordered.into_iter().take(shown).collect();
                    for r in ordered {
                        if !after_pins && !r.pinned && !pinned_rows.is_empty() {
                            after_pins = true;
                            list = list.child(
                                el().key("cr-sec-all").px(8.0).pt(6.0).pb(2.0).child(
                                    text("All").font(rune::TextStyle::new(12.0, 400.0)).color(k.c.text_muted),
                                ),
                            );
                        }
                        let r = *r;
                        let (glyph, color) = review_row_glyph(r);
                        let row_key = format!("{}:{}:{}", r.project_id, r.repository, r.number);
                        let selected = s.review_selected.as_deref() == Some(row_key.as_str());
                        let sel_project = r.project_id.clone();
                        let sel_repo = r.repository.clone();
                        let sel_number = r.number;
                        let sel_kind = r.kind.clone();
                        list = list.child(
                            row().key(format!("cr-row-{}-{}", r.kind, r.number))
                                .fill(if selected { k.c.layer_02 } else { Color::TRANSPARENT })
                                .on_press(move |s: &mut ShellState| {
                                    let key = format!("{}:{}:{}", sel_project, sel_repo, sel_number);
                                    s.review_selected = Some(key);
                                    s.review_detail_body = String::new();
                                    s.review_detail_meta = String::new();
                                    s.review_comments = Vec::new();
                                    s.review_tab = "summary".into();
                                    s.review_diff = String::new();
                                    s.review_diff_state = "idle".into();
                                    crate::commands::send(crate::commands::ShellCommand::FetchReviewDetail(sel_project.clone(), sel_repo.clone(), sel_number, sel_kind.clone()));
                                })
                                .role("button")
                                .label(format!("#{} {}", r.number, r.title))
                                .w_full()
                                .px(8.0)
                                .py(6.0)
                                .radius(6.0)
                                .child(
                                    col().key(format!("cr-copy-{}", r.number))
                                        .grow(1.0)
                                        .gap(3.0)
                                        .child(text(truncate_chars(&r.title, 90)).font(rune::TextStyle::new(13.0, 500.0)).color(k.c.text_base).w_full().wrap())
                                        .child(
                                            row().key(format!("cr-meta-{}", r.number))
                                                .gap(6.0)
                                                .items_center()
                                                .child(rune::icon(glyph, 12.0).color(color))
                                                .child({
                                                    let initials: String = r.author.chars().filter(|c| c.is_alphabetic()).take(2).collect::<String>().to_uppercase();
                                                    el().key(format!("cr-avatar-{}", r.number))
                                                        .w(16.0).h(16.0).radius(8.0)
                                                        .fill(k.c.layer_02)
                                                        .center()
                                                        .child(text(initials).font(rune::TextStyle::new(8.0, 600.0)).color(k.c.text_muted))
                                                })
                                                .child(text(r.author.clone()).font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_muted))
                                                .child(text("·").font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_faint))
                                                .child(text(crate::commands::relative_time_pub(if s.review_sort == "updated" { &r.updated_iso } else { &r.created_iso })).font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_muted))
                                                .child(el().key(format!("cr-meta-flex-{}", r.number)).grow(1.0))
                                                .child(text(format!("#{}", r.number)).font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_faint)),
                                        ),
                                )
                                .child({
                                    let pin_project = r.project_id.clone();
                                    let pin_repo = r.repository.clone();
                                    let pin_number = r.number;
                                    let pin_target = !r.pinned;
                                    el().key(format!("cr-pin-{}-{}", r.kind, r.number))
                                        .role("button")
                                        .label(if r.pinned { format!("Unpin #{}", r.number) } else { format!("Pin #{}", r.number) })
                                        .px(4.0)
                                        .py(2.0)
                                        .on_press(move |s: &mut ShellState| {
                                            let _ = s;
                                            crate::commands::send(crate::commands::ShellCommand::PinReview(pin_project.clone(), pin_repo.clone(), pin_number, pin_target));
                                        })
                                        .child(rune::icon(if r.pinned { &crate::central_icons::CI_PIN_FILLED } else { &crate::central_icons::CI_PIN }, 14.0).color(if r.pinned { k.c.text_base } else { k.c.text_faint }))
                                }),
                        );
                    }
                    if total_rows > shown {
                        list = list.child(
                            row().key("cr-show-more")
                                .role("button")
                                .label("Show more".to_string())
                                .px(10.0)
                                .py(5.0)
                                .radius(6.0)
                                .on_press(|s: &mut ShellState| { s.review_rows_shown += 10; })
                                .child(text("Show more").font(type_::LABEL).color(k.c.text_muted)),
                        );
                    } else if s.review_rows_shown > 10 {
                        list = list.child(
                            row().key("cr-show-less")
                                .role("button")
                                .label("Show less".to_string())
                                .px(10.0)
                                .py(5.0)
                                .radius(6.0)
                                .on_press(|s: &mut ShellState| { s.review_rows_shown = 10; })
                                .child(text("Show less").font(type_::LABEL).color(k.c.text_muted)),
                        );
                    }
                    list.into()
                }),
        )
        .child(
            col().key("cr-main")
                .grow(1.0)
                .center()
                .child(if s.review_selected.is_some() {
                    col().key("cr-detail-wrap")
                        .grow(1.0)
                        .h_full()
                        .scroll(rune::ScrollSpec { stick_bottom: false })
                        .pt(28.0)
                        .items_center()
                        .child(
                    row().key("cr-detail-split")
                        .gap(28.0)
                        .child(
                    col().key("cr-detail")
                        .w(520.0)
                        .gap(12.0)
                        .child(
                            row().key("cr-detail-row1")
                                .items_center()
                                .gap(8.0)
                                .child(
                                    row().key("cr-detail-pill")
                                        .items_center()
                                        .gap(6.0)
                                        .px(10.0)
                                        .py(3.0)
                                        .radius(12.0)
                                        .fill(match s.review_detail_state.as_str() {
                                            "open" => crate::theme::c("#22c55e").alpha(0.12),
                                            "merged" => crate::theme::c("#6366f1").alpha(0.12),
                                            _ => crate::theme::c("#808080").alpha(0.12),
                                        })
                                        .child(text(s.review_detail_state.clone()).font(rune::TextStyle::new(13.0, 500.0)).color(match s.review_detail_state.as_str() {
                                            "open" => crate::theme::c("#22c55e"),
                                            "merged" => crate::theme::c("#6366f1"),
                                            _ => k.c.text_muted,
                                        }))
                                )
                                .child(text(truncate_chars(&s.review_detail_repo_line, 60)).font(type_::LABEL).color(k.c.text_muted))
                                .child(el().key("cr-detail-row1-spacer").grow(1.0))
                                .child(if s.review_detail_state == "open" || s.review_detail_state == "closed" {
                                    let sel2 = s.review_selected.clone().unwrap_or_default();
                                    let act = if s.review_detail_state == "open" { "close" } else { "reopen" };
                                    let label = if s.review_detail_state == "open" { "Close" } else { "Reopen" };
                                    el().key("cr-close-btn")
                                        .role("button")
                                        .label(format!("{label} pull request"))
                                        .px(10.0)
                                        .py(4.0)
                                        .radius(12.0)
                                        .border(1.0, k.c.border_base)
                                        .on_press(move |_s: &mut ShellState| {
                                            let parts: Vec<&str> = sel2.splitn(3, ':').collect();
                                            if parts.len() == 3 {
                                                if let Ok(num) = parts[2].parse::<i64>() {
                                                    crate::commands::send(crate::commands::ShellCommand::ReviewAction(parts[0].to_string(), parts[1].to_string(), num, act.into(), "pullRequest".into(), "merge".into()));
                                                }
                                            }
                                        })
                                        .child(text(label).font(rune::TextStyle::new(12.0, 500.0)).color(k.c.text_base))
                                        .into()
                                } else {
                                    el().key("cr-close-none").h(0.0).into()
                                })
                                .child({
                                    // upstream header trailing: external-link icon opens the PR on GitHub
                                    let sel3 = s.review_selected.clone().unwrap_or_default();
                                    el().key("cr-open-browser-btn")
                                        .role("button")
                                        .label("Open in external browser".to_string())
                                        .size(28.0, 28.0)
                                        .center()
                                        .on_press(move |_s: &mut ShellState| {
                                            let parts: Vec<&str> = sel3.splitn(3, ':').collect();
                                            if parts.len() == 3 {
                                                let url = format!("https://github.com/{}/pull/{}", parts[1], parts[2]);
                                                let _ = std::process::Command::new("open").arg(url).spawn();
                                            }
                                        })
                                        .child(rune::icon(&crate::central_icons::CI_EXTERNAL, 14.0).color(k.c.text_muted))
                                })
                                .child({
                                    el().key("cr-detail-more-btn")
                                        .role("button")
                                        .label("More actions".to_string())
                                        .size(28.0, 28.0)
                                        .center()
                                        .on_press(|s: &mut ShellState| {
                                            s.cr_detail_menu_open = !s.cr_detail_menu_open;
                                        })
                                        .child(text("⋯".to_string()).font(type_::LABEL).color(k.c.text_muted))
                                })
                                .child(el().key("cr-detail-row1-gap").w(6.0))
                                .child(if s.review_detail_state == "open" && !s.review_detail_is_draft {
                                    let sel = s.review_selected.clone().unwrap_or_default();
                                    el().key("cr-merge-btn")
                                        .role("button")
                                        .label("Merge pull request".to_string())
                                        .px(12.0)
                                        .py(4.0)
                                        .radius(12.0)
                                        .fill(if s.ui_dark_theme() { crate::theme::c("#f0f0f0") } else { crate::theme::c("#1a1a1a") })
                                        .on_press(move |_s: &mut ShellState| {
                                            let parts: Vec<&str> = sel.splitn(3, ':').collect();
                                            if parts.len() == 3 {
                                                if let Ok(num) = parts[2].parse::<i64>() {
                                                    crate::commands::send(crate::commands::ShellCommand::ReviewAction(parts[0].to_string(), parts[1].to_string(), num, "merge".into(), "pullRequest".into(), "merge".into()));
                                                }
                                            }
                                        })
                                        .child(text("Merge").font(rune::TextStyle::new(12.0, 500.0)).color(if s.ui_dark_theme() { crate::theme::c("#1a1a1a") } else { crate::theme::c("#f0f0f0") }))
                                        .into()
                                } else {
                                    el().key("cr-merge-none").h(0.0).into()
                                })
                                .child(if s.review_detail_state == "open" && !s.review_detail_is_draft {
                                    // upstream split button: chevron half opens Merge actions (merge/squash/rebase)
                                    el().key("cr-merge-chevron-btn")
                                        .role("button")
                                        .label("Merge actions".to_string())
                                        .px(6.0)
                                        .py(4.0)
                                        .radius(12.0)
                                        .fill(if s.ui_dark_theme() { crate::theme::c("#f0f0f0") } else { crate::theme::c("#1a1a1a") })
                                        .on_press(|s: &mut ShellState| {
                                            s.cr_merge_menu_open = !s.cr_merge_menu_open;
                                        })
                                        .child(text("⌄".to_string()).font(rune::TextStyle::new(12.0, 500.0)).color(if s.ui_dark_theme() { crate::theme::c("#1a1a1a") } else { crate::theme::c("#f0f0f0") }))
                                        .into()
                                } else {
                                    el().key("cr-merge-chevron-none").h(0.0).into()
                                })
                        )
                        .child(text(s.review_detail_title.clone()).font(rune::TextStyle::new(22.0, 600.0)).color(k.c.text_base).w(520.0).wrap())
                        .child(text(truncate_chars(&format!("{} · {} · {}", s.review_detail_author, s.review_detail_created, s.review_detail_branches), 110)).font(type_::LABEL).color(k.c.text_muted).w(520.0).wrap())
                        .child(if s.review_labels.is_empty() {
                            el().key("cr-labels-empty").h(0.0).into()
                        } else {
                            let mut lr = row().key("cr-labels").items_center().gap(6.0);
                            for (li, label) in s.review_labels.iter().enumerate() {
                                lr = lr.child(
                                    row().key(format!("cr-label-{li}"))
                                        .items_center()
                                        .gap(5.0)
                                        .px(8.0)
                                        .py(2.0)
                                        .radius(4.0)
                                        .border(1.0, k.c.layer_02)
                                        .child(text(label.clone()).font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_muted)),
                                );
                            }
                            lr.into()
                        })
                        .child({
                            // upstream GitHubItemTabs (page order): Summary / Changes / Timeline
                            let mut tr = row().key("cr-detail-tabs").items_center().gap(2.0).pt(4.0);
                            let diffstat = format!(" +{} -{}", 0, 0);
                            let _ = diffstat;
                            for tab in ["summary", "changes", "timeline"] {
                                let label = match tab {
                                    "summary" => "Summary",
                                    "changes" => "Changes",
                                    _ => "Timeline",
                                };
                                let active = s.review_tab == tab;
                                let tname = tab.to_string();
                                let tproj = s.review_selected.clone().unwrap_or_default();
                                tr = tr.child(
                                    el().key(format!("cr-tab-page-{tab}"))
                                        .role("button")
                                        .label(label.to_string())
                                        .px(10.0)
                                        .py(4.0)
                                        .radius(6.0)
                                        .fill(if active { k.c.layer_02 } else { Color::TRANSPARENT })
                                        .on_press(move |s: &mut ShellState| {
                                            s.review_tab = tname.clone();
                                            if tname == "changes" && s.review_diff_state == "idle" {
                                                let parts: Vec<&str> = tproj.splitn(3, ':').collect();
                                                if parts.len() == 3 {
                                                    if let Ok(num) = parts[2].parse::<i64>() {
                                                        s.review_diff_state = "loading".into();
                                                        crate::commands::send(crate::commands::ShellCommand::FetchReviewDiff(parts[0].to_string(), parts[1].to_string(), num));
                                                    }
                                                }
                                            }
                                        })
                                        .child(text(label.to_string()).font(type_::LABEL).color(if active { k.c.text_base } else { k.c.text_muted })),
                                );
                            }
                            tr
                        })
                        .child(if s.review_tab != "summary" {
                            el().key("cr-summary-hidden").h(0.0).into()
                        } else {
                            rune_kit::Markdown::new(s.review_detail_body.clone()).build(k).into()
                        })
                        .child(if s.review_tab != "summary" {
                            el().key("cr-comments-hidden").h(0.0).into()
                        } else {
                        {
                            let mut cs = col().key("cr-comments").w_full().gap(0.0).pt(16.0);
                            cs = cs.child(
                                row().key("cr-comments-head")
                                    .items_center()
                                    .gap(6.0)
                                    .pb(8.0)
                                    .child(text("Comments").font(rune::TextStyle::new(15.0, 500.0)).color(k.c.text_base))
                                    .child(text(format!("{}", s.review_comments.len())).font(type_::LABEL).color(k.c.text_muted)),
                            );
                            if s.review_comments.is_empty() {
                                cs = cs.child(text("No comments").font(type_::LABEL).color(k.c.text_muted).pb(8.0));
                            }
                            for (ci, cm) in s.review_comments.iter().enumerate() {
                                cs = cs.child(
                                    col().key(format!("cr-comment-{ci}"))
                                        .w_full()
                                        .gap(4.0)
                                        .py(8.0)
                                        .child(
                                            row().key(format!("cr-comment-{ci}-meta"))
                                                .items_center()
                                                .gap(6.0)
                                                .child(text(cm.author.clone()).font(rune::TextStyle::new(13.0, 500.0)).color(k.c.text_base))
                                                .child(text(cm.reltime.clone()).font(type_::LABEL).color(k.c.text_muted)),
                                        )
                                        .child(rune_kit::Markdown::new(cm.body.clone()).build(k)),
                                );
                            }
                            cs = cs.child(
                                row().key("cr-comment-composer")
                                    .w_full()
                                    .items_center()
                                    .gap(8.0)
                                    .pt(8.0)
                                    .child(
                                        el().key("cr-comment-input-wrap")
                                            .grow(1.0)
                                            .px(10.0)
                                            .py(6.0)
                                            .radius(8.0)
                                            .border(1.0, k.c.border_base)
                                            .child(
                                                rune::text_input(&s.review_comment_input, type_::LABEL)
                                                    .key("cr-comment-input")
                                                    .grow(1.0)
                                                    .placeholder("Add a comment", k.c.text_muted)
                                                    .on_edit(|s: &mut ShellState| &mut s.review_comment_input)
                                                    .on_submit(|s: &mut ShellState, _tx| {
                                                        let body = s.review_comment_input.text.clone();
                                                        if !body.trim().is_empty() {
                                                            s.review_comment_input = rune::TextEdit::new("");
                                                            if let Some(sel) = s.review_selected.clone() {
                                                                let parts: Vec<&str> = sel.splitn(3, ':').collect();
                                                                if parts.len() == 3 {
                                                                    if let Ok(num) = parts[2].parse::<i64>() {
                                                                        crate::commands::send(crate::commands::ShellCommand::ReviewCommentPost(parts[0].to_string(), parts[1].to_string(), num, body, "pullRequest".into()));
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    })
                                                    .into(),
                                            ),
                                    )
                                    .child(
                                        el().key("cr-comment-send")
                                            .role("button")
                                            .label("Comment".to_string())
                                            .px(12.0)
                                            .py(5.0)
                                            .radius(8.0)
                                            .fill(k.c.layer_02)
                                            .on_press(|s: &mut ShellState| {
                                                let body = s.review_comment_input.text.clone();
                                                if !body.trim().is_empty() {
                                                    s.review_comment_input = rune::TextEdit::new("");
                                                    if let Some(sel) = s.review_selected.clone() {
                                                        let parts: Vec<&str> = sel.splitn(3, ':').collect();
                                                        if parts.len() == 3 {
                                                            if let Ok(num) = parts[2].parse::<i64>() {
                                                                crate::commands::send(crate::commands::ShellCommand::ReviewCommentPost(parts[0].to_string(), parts[1].to_string(), num, body, "pullRequest".into()));
                                                            }
                                                        }
                                                    }
                                                }
                                            })
                                            .child(text("Comment").font(rune::TextStyle::new(12.0, 500.0)).color(k.c.text_base)),
                                    ),
                            );
                            cs
                        }
                        })
                        .child(if s.review_tab == "changes" {
                            // upstream PullRequestCodeTab: banner when truncated, meta line, split diff
                            let mut dv = col().key("cr-diff").w_full().gap(4.0).pt(8.0);
                            if s.review_diff_state == "loading" || s.review_diff_state == "idle" {
                                dv = dv.child(text("Loading pull request diff…").font(type_::LABEL).color(k.c.text_muted));
                            } else if s.review_diff_state == "unavailable" {
                                dv = dv.child(text("The pull request diff is unavailable.").font(type_::LABEL).color(k.c.text_muted));
                            } else if s.review_diff.trim().is_empty() {
                                dv = dv.child(text("This pull request has no file changes.").font(type_::LABEL).color(k.c.text_muted));
                            } else {
                                if s.review_diff_truncated {
                                    dv = dv.child(text("Diff exceeded 8 MiB and was truncated.").font(type_::LABEL).color(crate::theme::c("#eab308")));
                                }
                                for (li, line) in s.review_diff.lines().take(4000).enumerate() {
                                    let (color, bold) = if line.starts_with("diff --git") {
                                        (k.c.text_base, 600.0)
                                    } else if line.starts_with("@@") {
                                        (crate::theme::c("#6366f1"), 400.0)
                                    } else if line.starts_with('+') {
                                        (crate::theme::c("#22c55e"), 400.0)
                                    } else if line.starts_with('-') {
                                        (crate::theme::c("#ef4444"), 400.0)
                                    } else {
                                        (k.c.text_muted, 400.0)
                                    };
                                    dv = dv.child(
                                        el().key(format!("cr-diff-line-{li}"))
                                            .w_full()
                                            .child(text(truncate_chars(line, 180)).font(rune::TextStyle::new(11.0, bold)).color(color)),
                                    );
                                }
                            }
                            dv.into()
                        } else if s.review_tab == "timeline" {
                            // upstream PullRequestTimelineTab: vertical rail of events
                            let mut tl = col().key("cr-timeline").w_full().gap(10.0).pt(8.0);
                            let mut events: Vec<(String, String)> = Vec::new();
                            events.push((format!("{} opened this pull request", s.review_detail_author), s.review_detail_created.clone()));
                            for cm in s.review_comments.iter() {
                                events.push((format!("{} commented", cm.author), cm.reltime.clone()));
                            }
                            if s.review_detail_state == "merged" {
                                events.push(("Pull request merged".to_string(), String::new()));
                            } else if s.review_detail_state == "closed" {
                                events.push(("Pull request closed".to_string(), String::new()));
                            }
                            for (ei, (title, rel)) in events.iter().enumerate() {
                                tl = tl.child(
                                    row().key(format!("cr-tl-{ei}"))
                                        .items_center()
                                        .gap(8.0)
                                        .child(el().key(format!("cr-tl-{ei}-dot")).w(7.0).h(7.0).radius(4.0).fill(k.c.layer_02).border(1.0, k.c.border_base))
                                        .child(text(title.clone()).font(type_::LABEL).color(k.c.text_base))
                                        .child(text(rel.clone()).font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_faint)),
                                );
                            }
                            tl.into()
                        } else {
                            el().key("cr-tab-empty").h(0.0).into()
                        })
                        )
                        .child({
                            // upstream GitHubItemPageBody aside: Merge status / Comments / Reviews / Checks
                            let mut asi = col().key("cr-aside")
                                .w(200.0)
                                .gap(16.0)
                                .pt(4.0);
                            let merge_line = if s.review_detail_state == "merged" {
                                "Merged".to_string()
                            } else if s.review_detail_state == "closed" {
                                "Closed".to_string()
                            } else if s.review_detail_is_draft {
                                "Draft".to_string()
                            } else if s.review_detail_mergeable.to_uppercase().contains("CONFLICT") {
                                format!("Conflicts with {}", s.review_detail_base)
                            } else if s.review_detail_mergeable.to_uppercase().contains("MERGEABLE") {
                                "Can merge without conflicts".to_string()
                            } else {
                                "Merge status unknown".to_string()
                            };
                            let merge_color = if merge_line == "Merged" || merge_line.starts_with("Can merge") {
                                crate::theme::c("#22c55e")
                            } else if merge_line.starts_with("Conflicts") {
                                crate::theme::c("#ef4444")
                            } else {
                                k.c.text_muted
                            };
                            let mut sec = col().key("cr-aside-merge").gap(4.0);
                            sec = sec.child(text("Merge status").font(rune::TextStyle::new(11.0, 500.0)).color(k.c.text_faint));
                            sec = sec.child(
                                row().key("cr-aside-merge-line")
                                    .items_center()
                                    .gap(6.0)
                                    .child(el().key("cr-aside-merge-dot").w(7.0).h(7.0).radius(4.0).fill(merge_color))
                                    .child(text(merge_line).font(type_::LABEL).color(k.c.text_base).w(170.0).wrap()),
                            );
                            asi = asi.child(sec);
                            let mut sec = col().key("cr-aside-comments").gap(4.0);
                            sec = sec.child(text("Comments").font(rune::TextStyle::new(11.0, 500.0)).color(k.c.text_faint));
                            let n = s.review_comments.len();
                            sec = sec.child(text(if n == 0 { "No comments".to_string() } else if n == 1 { "1 comment".to_string() } else { format!("{n} comments") }).font(type_::LABEL).color(k.c.text_base));
                            asi = asi.child(sec);
                            let mut sec = col().key("cr-aside-reviews").gap(4.0);
                            sec = sec.child(text("Reviews").font(rune::TextStyle::new(11.0, 500.0)).color(k.c.text_faint));
                            if s.review_detail_reviewers.is_empty() {
                                sec = sec.child(text("No reviews").font(type_::LABEL).color(k.c.text_base));
                            } else {
                                for rv in s.review_detail_reviewers.iter() {
                                    sec = sec.child(text(rv.clone()).font(type_::LABEL).color(k.c.text_base));
                                }
                            }
                            asi = asi.child(sec);
                            let mut sec = col().key("cr-aside-checks").gap(4.0);
                            sec = sec.child(text("Checks").font(rune::TextStyle::new(11.0, 500.0)).color(k.c.text_faint));
                            if s.review_checks.is_empty() {
                                sec = sec.child(text("No checks").font(type_::LABEL).color(k.c.text_base));
                            }
                            let total_checks = s.review_checks.len();
                            let mut shown = 0usize;
                            for (ci3, (cname, cstatus)) in s.review_checks.iter().enumerate() {
                                let collapsed = !s.review_checks_expanded && shown >= 6;
                                if collapsed { break; }
                                shown += 1;
                                let dot = match cstatus.as_str() {
                                    "success" => crate::theme::c("#22c55e"),
                                    "failure" => crate::theme::c("#ef4444"),
                                    "pending" => crate::theme::c("#eab308"),
                                    _ => k.c.text_faint,
                                };
                                sec = sec.child(
                                    row().key(format!("cr-aside-check-{ci3}"))
                                        .items_center()
                                        .gap(6.0)
                                        .py(1.0)
                                        .child(el().key(format!("cr-aside-check-{ci3}-dot")).w(6.0).h(6.0).radius(3.0).fill(dot))
                                        .child(text(truncate_chars(cname, 26)).font(type_::LABEL).color(k.c.text_base)),
                                );
                            }
                            if total_checks > 6 {
                                let more_label = if s.review_checks_expanded { "Show fewer".to_string() } else { format!("View more ({})", total_checks - 6) };
                                sec = sec.child(
                                    el().key("cr-aside-checks-more")
                                        .role("button")
                                        .label(more_label.clone())
                                        .py(2.0)
                                        .on_press(|s: &mut ShellState| { s.review_checks_expanded = !s.review_checks_expanded; })
                                        .child(text(more_label).font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_muted)),
                                );
                            }
                            asi = asi.child(sec);
                            asi
                        }),
                        )
                        .into()
                } else {
                    col().key("cr-main-inner")
                        .items_center()
                        .gap(6.0)
                        .child(rune::icon(&rail_icons::RAIL_CODEREVIEW, 20.0).color(k.c.text_faint))
                        .child(text("Select a pull request or issue").font(rune::TextStyle::new(13.5, 600.0)).color(k.c.text_base))
                        .child(
                            text("Choose one from the sidebar to review it")
                                .font(type_::LABEL)
                                .color(k.c.text_faint),
                        )
                        .into()
                }),
        )
        .into()
}

pub(super) fn cr_merge_menu_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream "Merge actions": merge commit / squash / rebase, each merging with that method.
    if !s.cr_merge_menu_open {
        return el().key("cr-merge-menu-none");
    }
    let mut panel = col().key("cr-merge-menu")
        .w(200.0)
        .py(6.0)
        .gap(2.0)
        .px(4.0)
        .radius(10.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base);
    for (method, label) in [("merge", "Create a merge commit"), ("squash", "Squash and merge"), ("rebase", "Rebase and merge")] {
        let sel = s.review_selected.clone().unwrap_or_default();
        panel = panel.child(
            row().key(format!("cr-merge-method-{method}"))
                .role("button")
                .label(label.to_string())
                .w_full()
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base))
                .on_press(move |s: &mut ShellState| {
                    s.cr_merge_menu_open = false;
                    let parts: Vec<&str> = sel.splitn(3, ':').collect();
                    if parts.len() == 3 {
                        if let Ok(num) = parts[2].parse::<i64>() {
                            crate::commands::send(crate::commands::ShellCommand::ReviewAction(parts[0].to_string(), parts[1].to_string(), num, "merge".into(), "pullRequest".into(), method.into()));
                        }
                    }
                }),
        );
    }
    rune_kit::popover::anchored(k, panel, "cr-merge-chevron-btn", rune_kit::Placement::BottomEnd, 4.0)
}

pub(super) fn cr_detail_menu_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream detail "…" menu: Copy link / Open on GitHub / Close or Reopen.
    if !s.cr_detail_menu_open {
        return el().key("cr-detail-menu-none");
    }
    let sel = s.review_selected.clone().unwrap_or_default();
    let url = {
        let parts: Vec<&str> = sel.splitn(3, ':').collect();
        if parts.len() == 3 {
            format!("https://github.com/{}/pull/{}", parts[1], parts[2])
        } else {
            String::new()
        }
    };
    let mut panel = col().key("cr-detail-menu")
        .w(200.0)
        .py(6.0)
        .gap(2.0)
        .px(4.0)
        .radius(10.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base);
    let url_copy = url.clone();
    panel = panel.child(
        row().key("cr-detail-copy-link")
            .role("button")
            .label("Copy link".to_string())
            .w_full()
            .px(10.0)
            .py(5.0)
            .radius(6.0)
            .child(text("Copy link").font(type_::LABEL).color(k.c.text_base))
            .on_press_tx(move |s: &mut ShellState, tx: &mut rune::Tx| {
                s.cr_detail_menu_open = false;
                tx.copy(url_copy.clone());
            }),
    );
    let url_open = url.clone();
    panel = panel.child(
        row().key("cr-detail-open-github")
            .role("button")
            .label("Open on GitHub".to_string())
            .w_full()
            .px(10.0)
            .py(5.0)
            .radius(6.0)
            .child(text("Open on GitHub").font(type_::LABEL).color(k.c.text_base))
            .on_press(move |s: &mut ShellState| {
                s.cr_detail_menu_open = false;
                let _ = std::process::Command::new("open").arg(url_open.clone()).spawn();
            }),
    );
    if s.review_detail_state == "open" || s.review_detail_state == "closed" {
        let act = if s.review_detail_state == "open" { "close" } else { "reopen" };
        let label = if s.review_detail_state == "open" { "Close pull request" } else { "Reopen pull request" };
        panel = panel.child(
            row().key("cr-detail-menu-close")
                .role("button")
                .label(label.to_string())
                .w_full()
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base))
                .on_press(move |s: &mut ShellState| {
                    s.cr_detail_menu_open = false;
                    let parts: Vec<&str> = sel.splitn(3, ':').collect();
                    if parts.len() == 3 {
                        if let Ok(num) = parts[2].parse::<i64>() {
                            crate::commands::send(crate::commands::ShellCommand::ReviewAction(parts[0].to_string(), parts[1].to_string(), num, act.into(), "pullRequest".into(), "merge".into()));
                        }
                    }
                }),
        );
    }
    rune_kit::popover::anchored(k, panel, "cr-detail-more-btn", rune_kit::Placement::BottomEnd, 4.0)
}

pub(super) fn cr_more_menu_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream GitHubInboxFilterBar "More" menu: Refresh, then Clear filters when active.
    if !s.cr_more_menu_open {
        return el().key("cr-more-menu-none");
    }
    let mut panel = col().key("cr-more-menu")
        .w(176.0)
        .py(6.0)
        .gap(2.0)
        .px(4.0)
        .radius(10.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .child(
            row().key("cr-more-refresh")
                .role("button")
                .label("Refresh".to_string())
                .w_full()
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .child(text("Refresh").font(type_::LABEL).color(k.c.text_base))
                .on_press(|s: &mut ShellState| {
                    s.cr_more_menu_open = false;
                    crate::commands::send(crate::commands::ShellCommand::FetchCodeReview);
                }),
        );
    if s.cr_filter_state != "open" {
        panel = panel.child(
            row().key("cr-more-clear")
                .role("button")
                .label("Clear filters".to_string())
                .w_full()
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .child(text("Clear filters").font(type_::LABEL).color(k.c.text_base))
                .on_press(|s: &mut ShellState| {
                    s.cr_filter_state = "open".into();
                    s.cr_more_menu_open = false;
                }),
        );
    }
    rune_kit::popover::anchored(
        k,
        panel,
        "cr-more-btn",
        rune_kit::Placement::BottomEnd,
        4.0,
    )
}

pub(super) fn cr_filter_menu_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream GitHubInboxFilterBar filter menu: Status radios, then Clear filters
    // when any filter is active. (Projects/Labels/Involvement submenus pending.)
    if !s.cr_filter_menu_open {
        return el().key("cr-filter-menu-none");
    }
    let mut panel = col().key("cr-filter-menu")
        .w(192.0)
        .py(6.0)
        .gap(2.0)
        .px(4.0)
        .radius(10.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .child(
            el().key("cr-filter-label").px(10.0).py(3.0).child(
                text("Status").font(type_::MONO_CAPTION).color(k.c.text_faint),
            ),
        );
    for (value, label) in [("open", "Open"), ("closed", "Closed"), ("merged", "Merged")] {
        let active = s.cr_filter_state == value;
        let v = value.to_string();
        panel = panel.child(
            row().key(format!("cr-filter-{value}"))
                .role("button")
                .label(label.to_string())
                .w_full()
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .items_center()
                .child(el().key(format!("cr-filter-spacer-{value}")).w(14.0).child(
                    if active {
                        text("✓").font(type_::LABEL).color(k.c.text_base)
                    } else {
                        text("").font(type_::LABEL).color(k.c.text_base)
                    },
                ))
                .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base))
                .on_press(move |s: &mut ShellState| {
                    s.cr_filter_state = v.clone();
                    s.cr_filter_menu_open = false;
                }),
        );
    }
    if s.cr_filter_state != "open" {
        panel = panel
            .child(el().key("cr-filter-sep").h(1.0).w_full().fill(k.c.border_base))
            .child(
                row().key("cr-filter-clear")
                    .role("button")
                    .label("Clear filters".to_string())
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .radius(6.0)
                    .child(text("Clear filters").font(type_::LABEL).color(k.c.text_base))
                    .on_press(|s: &mut ShellState| {
                        s.cr_filter_state = "open".into();
                        s.cr_filter_menu_open = false;
                    }),
            );
    }
    rune_kit::popover::anchored(
        k,
        panel,
        "cr-filter-btn",
        rune_kit::Placement::BottomEnd,
        4.0,
    )
}

pub(super) fn cr_sort_menu_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream GitHubInboxFilterBar sort menu: min-w-44, group "Sort by",
    // radios Newest / Recently updated.
    if !s.cr_sort_menu_open {
        return el().key("cr-sort-menu-none");
    }
    let mut panel = col().key("cr-sort-menu")
        .w(176.0)
        .py(6.0)
        .gap(2.0)
        .px(4.0)
        .radius(10.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .child(
            el().key("cr-sort-label").px(10.0).py(3.0).child(
                text("Sort by").font(type_::MONO_CAPTION).color(k.c.text_faint),
            ),
        );
    for (value, label) in [("newest", "Newest"), ("updated", "Recently updated")] {
        let active = s.review_sort == value;
        let v = value.to_string();
        panel = panel.child(
            row().key(format!("cr-sort-{value}"))
                .role("button")
                .label(label.to_string())
                .w_full()
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .items_center()
                .child(el().key(format!("cr-sort-spacer-{value}")).w(14.0).child(
                    if active {
                        text("✓").font(type_::LABEL).color(k.c.text_base)
                    } else {
                        text("").font(type_::LABEL).color(k.c.text_base)
                    },
                ))
                .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base))
                .on_press(move |s: &mut ShellState| {
                    s.review_sort = v.clone();
                    s.cr_sort_menu_open = false;
                }),
        );
    }
    rune_kit::popover::anchored(
        k,
        panel,
        "cr-sort-btn",
        rune_kit::Placement::BottomEnd,
        4.0,
    )
}
