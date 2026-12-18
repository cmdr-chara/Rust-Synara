use rune::TextEdit;
use serde_json::Value;

#[derive(Clone, Debug, Default)]
pub struct BillingPlan {
    pub interval: String,
    pub amount_minor: i64,
    pub currency: String,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TerminalWorkspaceState {
    pub entry_point: String,
    pub terminal_open: bool,
    pub has_session: bool,
    pub workspace_layout: String,
    pub workspace_active_tab: String,
    pub terminal_ids: Vec<String>,
    pub terminal_labels_by_id: std::collections::HashMap<String, String>,
    pub active_terminal_id: String,
}

impl Default for TerminalWorkspaceState {
    fn default() -> Self {
        Self {
            entry_point: "chat".into(),
            terminal_open: false,
            has_session: false,
            workspace_layout: "both".into(),
            workspace_active_tab: "terminal".into(),
            terminal_ids: vec!["default".into()],
            terminal_labels_by_id: std::collections::HashMap::from([(
                "default".into(),
                "Terminal 1".into(),
            )]),
            active_terminal_id: "default".into(),
        }
    }
}

#[derive(Clone)]
pub struct ShortcutRecorderState {
    pub command: String,
    pub commands: Vec<String>,
    pub numbered: bool,
    pub label: String,
    pub caption: String,
    pub replacing_rule: Option<serde_json::Value>,
    pub replacing_rules: Vec<serde_json::Value>,
    pub when_ast: Option<serde_json::Value>,
    pub recorded: Option<serde_json::Value>,
    pub error: String,
    pub saving: bool,
    pub reset_confirm: bool,
    pub held_modifiers: rune::Mods,
    pub captured_since_modifiers: bool,
    pub typed_character: Option<String>,
    pub unsupported_key: bool,
    pub pressed_until: Option<std::time::Instant>,
    pub focus_pending: bool,
    pub frozen_keybindings: Option<Vec<serde_json::Value>>,
    pub frozen_default_keybindings: Option<Vec<serde_json::Value>>,
}

pub struct ShellState {
    pub status: String,
    pub threads: Vec<ThreadRow>,
    pub projects: Vec<ProjectRow>,
    pub spaces: Vec<(String, String)>,
    pub active_space_id: Option<String>,
    pub thread_tabs: Vec<String>,
    pub split_chat: crate::split_chat::State,
    pub thread_visits: std::collections::HashMap<String, i64>,
    pub space_threads: std::collections::HashMap<String, String>,
    pub space_projects: std::collections::HashMap<String, String>,
    pub snooze_thread: Option<String>,
    pub more_menu_open: bool,
    pub sidebar_surface_menu_open: bool,
    pub sidebar_search_open: bool,
    pub sidebar_search_input: rune::TextEdit,
    pub debugger: crate::editor_debug::Debugger,
    pub diff: crate::diff::Panel,
    pub restore_navigation: bool,
    pub recent_views: Vec<crate::palette::workspace::View>,
    pub workspace_palette: crate::palette::workspace::WorkspacePalette,
    pub editor_request: u64,
    pub sidebar_palette_open: bool,
    pub sidebar_palette_input: rune::TextEdit,
    pub sidebar_palette_selected: usize,
    pub sidebar_palette_server_query: String,
    pub sidebar_palette_server_matches: std::collections::HashMap<String, (String, i64)>,
    pub sidebar_palette_browse_query: String,
    pub sidebar_palette_browse_parent: String,
    pub sidebar_palette_browse_entries: Vec<(String, String)>,
    pub billing_status: String,
    pub billing_available: bool,
    pub billing_access: String,
    pub billing_can_checkout: bool,
    pub billing_can_manage: bool,
    pub billing_cancel_at_period_end: bool,
    pub billing_valid_until: String,
    pub billing_plans: Vec<BillingPlan>,
    pub billing_error: String,
    pub billing_busy: bool,
    pub sso_busy: bool,
    pub sso_error: String,
    pub ob_offer_account: bool,
    pub pair_status: String,
    pub pair_code: String,
    pub pair_invite_id: String,
    pub pair_expires_ms: i64,
    pub pair_error: String,
    pub pair_joined_names: String,
    pub pair_qr: Option<rune::Pixels>,
    pub import_scan: String,
    pub import_projects: Vec<(String, String, String, i64, bool)>,
    pub import_sources: Vec<(String, String, String, i64, String)>,
    pub import_running: bool,
    pub import_done: bool,
    pub disabled_providers: Vec<String>,
    pub claude_confirm_cold_cache_resume: bool,
    pub claude_enable_artifacts: bool,
    pub claude_binary_path_input: TextEdit,
    pub claude_home_path_input: TextEdit,
    pub claude_binary_path_committed: String,
    pub claude_home_path_committed: String,
    pub claude_binary_path_due_clock: f64,
    pub claude_home_path_due_clock: f64,
    pub claude_binary_path_was_focused: bool,
    pub claude_home_path_was_focused: bool,
    pub canvas: crate::design_canvas::CanvasEditorState,
    pub canvas_library: crate::canvas_library::Library,
    pub browser_url_input: rune::TextEdit,
    pub browser_current_url: String,
    pub browser_history: Vec<String>,
    pub browser_history_idx: usize,
    pub browser_title: String,
    pub browser_status: String,
    pub browser_preview_text: String,
    pub browser_engine: String,
    pub browser_frame: Option<rune::Pixels>,
    pub browser_viewport_size: [f32; 2],
    pub window_viewport_size: [f32; 2],
    pub collapsed_projects: Vec<String>,
    pub sidebar_order: crate::workspace_sidebar::order::State,
    pub general: crate::general::General,
    pub composer_thread_mode: Option<&'static str>,
    pub draft_project_id: Option<String>,
    pub plugins_tab: String,
    pub plugins_provider_filter: String,
    pub plugin_provider_hover: String,
    pub plugins_search_input: rune::TextEdit,
    pub skills_search_input: rune::TextEdit,
    pub plugin_capabilities: Vec<ProviderCapabilityRow>,
    pub plugin_library_cache: std::collections::HashMap<String, PluginLibraryCacheEntry>,
    pub plugin_library_active_cache_key: String,
    /// Server workspace cwd from `server.getConfig`; composer discovery falls
    /// back to this when no active thread/project supplies a cwd.
    pub server_cwd: String,
    pub pi_agent_dir: String,
    pub omp_agent_dir: String,
    /// Upstream resolveProviderDiscoveryCwd only uses configured Pi/OMP agent
    /// dirs, not a cwd-derived directory, when discovering skills.
    pub plugin_server_cwd: String,
    pub plugin_rows: Vec<PluginCatalogRow>,
    pub plugin_logo_cache: std::collections::HashMap<String, Option<rune::Pixels>>,
    pub plugin_logo_pending: std::collections::HashSet<String>,
    pub skill_rows: Vec<SkillCatalogRow>,
    pub plugins_loading: bool,
    pub plugins_error: String,
    pub plugins_warnings: Vec<String>,
    pub plugins_workspace_missing: bool,
    pub plugins_installed_count: usize,
    pub skills_enabled_count: usize,
    pub installed_plugins: Vec<String>,
    pub mods: Vec<crate::mods_ui::ShellModItem>,
    pub mod_slots: Vec<crate::mods_ui::ShellSlotRender>,
    pub quota_title: String,
    pub rail_usage: crate::workspace_sidebar::usage::RailUsage,
    pub quota_value: String,
    pub quota_detail: String,
    pub cr_sort_menu_open: bool,
    pub review_sort: String,
    pub review_kind_tab: String,
    pub review_rows_shown: usize,
    pub cr_filter_menu_open: bool,
    pub cr_more_menu_open: bool,
    pub cr_merge_menu_open: bool,
    pub cr_detail_menu_open: bool,
    pub cr_filter_state: String,
    pub compact_rail_open: bool,
    pub sidebar_hidden: bool,
    pub sidebar_chats_open: bool,
    pub runtime_mode: String,
    pub interaction_mode: String,
    pub runtime_menu_open: bool,
    pub help_menu_open: bool,
    pub rail_pins: Vec<String>,
    pub extras_menu_open: bool,
    pub account_popover_open: bool,
    pub explorer_expanded: Vec<String>,
    pub explorer_file_root: String,
    pub explorer_file_path: String,
    pub explorer_file_input: TextEdit,
    pub explorer_file_original: String,
    pub explorer_file_version: String,
    pub explorer_file_encoding: String,
    pub explorer_file_line_ending: String,
    pub explorer_file_loading: bool,
    pub explorer_file_saving: bool,
    pub explorer_file_truncated: bool,
    pub archive_search_input: TextEdit,
    pub archive_delete_confirm: Option<String>,
    pub window_focused: bool,
    pub(super) backdrop: crate::Backdrop,
    pub extras_view: String,
    pub settings_toggles: std::collections::HashMap<String, bool>,
    pub chat_font_size_px: u8,
    pub theme_fonts: [crate::preferences::ThemeFonts; 2],
    pub applied_font_slot: Option<usize>,
    pub appearance_density: usize,
    pub appearance_chat_width: usize,
    pub appearance_bg_style: usize,
    pub appearance_bg_intensity: u8,
    pub terminal_font_size_px: u16,
    pub terminal_font_size_input: TextEdit,
    pub terminal_font_family_input: TextEdit,
    pub terminal_searches: std::collections::HashMap<String, TerminalSearchState>,
    pub attachments: Vec<String>,
    pub todos: Vec<crate::tasks::Todo>,
    pub task_editor: Option<crate::tasks::Editor>,
    pub tasks_show_done: bool,
    pub task_pending: std::collections::HashSet<String>,
    pub task_revision: u64,
    pub task_load: crate::tasks::Load,
    pub automations: Vec<AutomationRow>,
    pub review_items: Vec<ReviewRow>,
    pub review_selected: Option<String>,
    pub review_detail_title: String,
    pub review_detail_state: String,
    pub review_detail_repo_line: String,
    pub review_detail_author: String,
    pub review_detail_created: String,
    pub review_detail_branches: String,
    pub review_comments: Vec<ReviewComment>,
    pub review_labels: Vec<String>,
    pub review_checks: Vec<(String, String)>,
    pub review_detail_mergeable: String,
    pub review_detail_is_draft: bool,
    pub review_detail_base: String,
    pub review_detail_reviewers: Vec<String>,
    pub review_checks_expanded: bool,
    pub review_tab: String,
    pub review_diff: String,
    pub review_diff_truncated: bool,
    pub review_diff_state: String,
    pub review_detail_body: String,
    pub review_detail_meta: String,
    pub automation_selected: Option<String>,
    pub resolving_proposal: Option<String>,
    pub automation_dialog_open: bool,
    pub provider_sign_in: Option<ProviderSignInState>,
    pub provider_sign_in_code_input: rune::TextEdit,
    pub automation_delete_confirm: Option<String>,
    pub automation_edit_name: rune::TextEdit,
    pub automation_form: crate::automations::Form,
    pub automation_setup: crate::automations::setup::Setup,
    pub automation_edit_prompt: rune::TextEdit,
    pub task_input: rune::TextEdit,
    pub inbox_input: rune::TextEdit,
    pub review_comment_input: rune::TextEdit,
    pub cr_search_input: rune::TextEdit,
    pub recap_top_model: String,
    pub recap_model_tokens: i64,
    pub recap_model_turns: i64,
    pub recap_proj_title: String,
    pub recap_proj_prompts: i64,
    pub recap_proj_tokens: i64,
    pub recap_agent_ms: i64,
    pub recap_failed_turns: i64,
    pub recap_cache_tokens: i64,
    pub recap_chats: i64,
    pub recap_total_tokens: i64,
    pub recap_hour_tokens: Vec<i64>,
    pub recap_hour_prompts: Vec<i64>,
    pub account_state: String,
    pub profile_loading: bool,
    pub skill_catalog: crate::settings::skills::Catalog,
    pub profile_stats: Value,
    pub analytics: crate::settings::analytics::State,
    pub recovery: crate::settings::recovery::State,
    pub worktrees: crate::settings::worktrees::State,
    pub quit: crate::quit::State,
    pub releases: crate::settings::releases::State,
    pub connectors: crate::settings::connectors::State,
    pub integrations: crate::settings::integrations::State,
    pub account_editor: crate::settings::account_editor::State,
    pub profile_tokens: Value,
    pub mates: crate::mates::State,
    pub mates_intro_open: bool,
    pub recap_today_prompts: i64,
    pub recap_today_tokens: i64,
    pub recap_yesterday_prompts: i64,
    pub recap_yesterday_tokens: i64,
    pub terminal_output: String,
    pub terminal_output_rev: u64,
    pub terminal_cursor_blink_on: bool,
    pub terminal_outputs: std::collections::HashMap<String, String>,
    pub terminal_output_seqs: std::collections::HashMap<String, u64>,
    pub terminal_cwds: std::collections::HashMap<String, String>,
    pub terminal_link_hovers: std::collections::HashMap<String, crate::terminal_emulator::TerminalLinkMatch>,
    pub terminal_link_cache: std::collections::HashMap<
        String,
        (u64, u64, u16, u16, Vec<crate::terminal_emulator::TerminalLinkMatch>),
    >,
    pub terminal_emulators: std::collections::HashMap<String, crate::terminal_emulator::TerminalEmulator>,
    pub terminal_running: std::collections::HashSet<String>,
    pub terminal_activity_running: std::collections::HashSet<String>,
    pub terminal_activity_agent: std::collections::HashMap<String, String>,
    pub terminal_cli_kind: std::collections::HashMap<String, String>,
    pub terminal_close_confirm: Option<(String, String)>,
    pub terminal_workspaces: std::collections::HashMap<String, TerminalWorkspaceState>,
    pub terminal_active: bool,
    pub terminal_input: TextEdit,
    pub workspace_terminal_input: TextEdit,
    pub selected_thread: Option<String>,
    pub sidechat_thread_id: String,
    pub sidechat_input: TextEdit,
    pub sidechat_messages: Vec<MessageRow>,
    pub sidechat_loading: bool,
    pub sidechat_creating: bool,
    pub thread_find: Option<crate::thread_find::Search>,
    pub messages: Vec<MessageRow>,
    pub tools: Vec<ToolRow>,
    pub fast_mode_notice: Option<FastModeNotice>,
    pub fast_mode_notice_thread_id: String,
    pub(crate) interactions: crate::interactions::Interactions,
    pub(crate) plans: crate::plans::Plans,
    pub context_window_runtime: Option<crate::context_window::ContextWindowRuntime>,
    pub context_window_runtime_thread_id: String,
    pub cumulative_cost_usd: Option<f64>,
    pub claude_compact_submitting_thread_id: String,
    pub expanded_turns: std::collections::HashSet<String>,
    pub sent_anchor: Option<String>,
pub visuals: Vec<VisualRow>,
    pub visual_tab_active: std::collections::HashMap<String, usize>,
    pub expanded_tool: Option<String>,
    pub expanded_group: Option<String>,
    pub thread_menu: Option<(String, f32, f32)>,
    pub thread_menu_delete_confirm: Option<String>,
    pub project_menu: Option<(String, f32, f32)>,
    pub project_menu_space_open: bool,
    pub home_dir: String,
    pub chat_workspace_root: String,
    pub dev_servers: Vec<DevServerRow>,
    pub local_servers: Vec<LocalServerRow>,
    pub local_servers_refresh_due_clock: f64,
    pub local_servers_initial_fetch_done: bool,
    pub threads_hydrated: bool,
    pub project_run_discovery_enabled: bool,
    pub project_run_discovery_activation_due_clock: f64,
    pub project_discovery_cache: std::collections::HashMap<String, ProjectDiscoveryCacheEntry>,
    pub project_discovered_targets: std::collections::HashMap<String, Vec<ProjectDiscoveredTargetRow>>,
    pub project_discovery_requested: std::collections::HashMap<String, String>,
    pub project_run_dialog_project: Option<String>,
    pub project_run_dialog_input: TextEdit,
    pub project_run_dialog_cwd: String,
    pub preferred_editor: Option<String>,
    pub groups_workspace_root: String,
    pub studio_workspace_root: String,
    pub hubs: crate::hubs::Directory,
    pub hub_form: crate::hubs::HubForm,
    pub space_creator_project: Option<String>,
    pub space_creator_input: TextEdit,
    pub space_creator_error: String,
    pub archive_project_confirm: Option<ProjectBulkArchiveConfirm>,
    pub archive_thread_confirm: Option<String>,
    pub rename_thread: Option<String>,
    pub rename_input: TextEdit,
    pub tools_overflow_open: bool,
    pub user_msg_expanded: Option<String>,
pub hover_user_msg: Option<String>,
    pub prompt: TextEdit,
    pub composer_menu_highlighted_id: Option<String>,
    pub model_name: String,
    pub model_slug: String,
    pub sticky_model_selections: std::collections::BTreeMap<String, StickyModelSelection>,
    pub sticky_active_instance_id: String,
    /// thread id -> provider instance id -> provider-shaped model options.
    /// This is Rune's persisted equivalent of upstream per-thread composer
    /// draft model selections.
    pub thread_model_options:
        std::collections::BTreeMap<String, std::collections::BTreeMap<String, serde_json::Value>>,
    /// Ephemeral provider-instance options for the not-yet-created landing
    /// draft. Unlike sticky state, this keeps thread-local Claude context.
    pub landing_model_options: std::collections::BTreeMap<String, serde_json::Value>,
    pub picker_open: bool,
    pub picker_traits_only: bool,
    pub model_chip_frozen_label: Option<FrozenModelChipLabel>,
    pub picker_search: TextEdit,
    pub models: Vec<ModelOption>,
    pub model_instances: std::collections::BTreeMap<(String, String), Vec<String>>,
    pub model_instance_order: std::collections::BTreeMap<(String, String, String), usize>,
    pub model_runtime_descriptors:
        std::collections::BTreeMap<(String, String, String), serde_json::Value>,
    /// Native slash commands discovered with each provider-instance model catalog.
    pub model_native_commands:
        std::collections::BTreeMap<(String, String), Vec<String>>,
    /// Runtime-discovered provider skills keyed by
    /// `(instance, provider, cwd, agentDir)`.
    pub model_skills:
        std::collections::BTreeMap<(String, String, String, String), Vec<ProviderSkillOption>>,
    pub model_skills_fetched_at:
        std::collections::BTreeMap<(String, String, String, String), std::time::Instant>,
    pub model_skills_pending:
        std::collections::BTreeSet<(String, String, String, String)>,
    /// Runtime-discovered primary agents keyed by `(provider, instance)`.
    /// Only OpenCode exposes these as composer traits upstream.
    pub provider_agents:
        std::collections::BTreeMap<(String, String, String), Vec<ProviderAgentOption>>,
    pub provider_agents_fetched_at:
        std::collections::BTreeMap<(String, String, String), std::time::Instant>,
    pub provider_agents_pending: std::collections::BTreeSet<(String, String, String)>,
    pub starred: Vec<StarredModelPreset>,
    pub picker_tab: String,
    pub picker_tabs_scroll_x: rune::Live<f32>,
    /// Open footer trait submenu (`thinking`, `context`, or `speed`).
    pub picker_trait_menu: String,
    /// Trackpad wheel remainder for one discrete composer effort step.
    pub effort_wheel_accumulated_px: f32,
    pub effort_wheel_last_at: Option<std::time::Instant>,
    /// Hovered composer effort bar preview, visual only like upstream.
    pub effort_bars_preview_index: Option<usize>,
    /// Hover deadline for the compact effort ladder tooltip, in shell clock seconds.
    pub effort_bars_hover_due_clock: f64,
    pub effort_preview_until: f64,
    /// Whether the compact effort ladder tooltip is open.
    pub effort_bars_ladder_open: bool,
    /// Hover deadline for the fast-badge detail tooltip, in shell clock seconds.
    pub fast_badge_hover_due_clock: f64,
    /// Whether the fast-badge detail tooltip is open.
    pub fast_badge_tooltip_open: bool,
    /// Hover deadline for the context-window meter tooltip, in shell clock seconds.
    pub context_meter_hover_due_clock: f64,
    /// Whether the context-window meter tooltip is open.
    pub context_meter_tooltip_open: bool,
    /// Shell clock when the current popover open state began.
    pub context_meter_opened_clock: f64,
    /// Whether the current popover open state came from hover rather than press.
    pub context_meter_opened_by_hover: bool,
    /// Wall-clock timestamp used by the cache details while the tooltip is open.
    pub context_meter_cache_now_ms: u64,
    /// Shell-clock deadline for the next live cache reassessment.
    pub context_meter_cache_refresh_due_clock: f64,
    pub context_meter_tooltip_hovered: bool,
    pub context_meter_trigger_hovered: bool,
    pub context_meter_close_due_clock: f64,
    /// Hover deadline for the model-chip shortcut tooltip, in shell clock seconds.
    pub model_chip_tooltip_due_clock: f64,
    /// Whether the model-chip shortcut tooltip is open.
    pub model_chip_tooltip_open: bool,
    /// Whether the model chip currently owns keyboard focus.
    pub model_chip_focused: bool,
    /// Last significant pointer position inside the model chip, local points.
    pub model_chip_hover_point: [f32; 2],
    /// Current measured-overflow degradation tier of the composer footer.
    pub composer_footer_tier: usize,
    /// Widths at which richer composer footer tiers last overflowed.
    pub composer_footer_demotion_widths: [Option<f32>; crate::composer::COMPOSER_FOOTER_MAX_TIER],
    /// Last measured client width of the active composer footer row.
    pub composer_footer_row_client_width: Option<f32>,
    /// Right content edge of the active composer footer row, in window points.
    pub composer_footer_row_right: Option<f32>,
    /// Right edge of the measured composer footer content, in window points.
    pub composer_footer_content_right: Option<f32>,
    /// Right edge of the composer model/effort cluster, in window points.
    pub composer_footer_model_control_right: Option<f32>,
    /// Right edge of the composer context meter, in window points.
    pub composer_footer_context_meter_right: Option<f32>,
    /// Last measured width of the composer form, in window points.
    pub composer_footer_form_width: Option<f32>,
    /// Last laid-out width of the home footer leading-control cluster.
    pub composer_footer_leading_width: Option<f32>,
    /// Whether the started-thread status row currently wraps its right cluster.
    pub composer_footer_status_wrap: bool,
    /// Last laid-out width of the flexible model label, in window points.
    pub composer_footer_model_label_width: Option<f32>,
    /// Whether the flexible model label is currently ellipsized.
    pub composer_footer_model_label_truncated: bool,
    /// Input identity whose change resets footer tier measurements.
    pub composer_footer_inputs_key: String,
    /// Footer measurements need a post-layout synchronization pass, as upstream does.
    pub composer_footer_sync_pending: bool,
    /// Detail-derived upstream `shouldOfferComposerResume` target availability.
    pub composer_resume_target_available: bool,
    /// Shell clock before which a Resume click is ignored after Stop leaves.
    pub composer_resume_guard_until_clock: f64,
    /// Whether the footer rendered Stop on the previous poll.
    pub composer_show_stop_prev: bool,
    pub working: bool,
    pub env_panel_open: bool,
    pub message_pins: crate::commands::message_actions::Pins,
    pub revisions: crate::commands::message_actions::revisions::Revisions,
    pub predictions: crate::predictions::Predictions,
    pub voice: Option<crate::composer::voice::Session>,
    pub toasts: Vec<ToastRow>,
    pub seen_provider_toast_keys: std::collections::HashSet<String>,
    pub surface: String,
    pub tasks_view: String,
    pub kanban_project_id: Option<String>,
    pub model_explicit: bool,
    pub settings_section: String,
    pub settings_search_input: rune::TextEdit,
    pub keybindings: Vec<serde_json::Value>,
    pub default_keybindings: Vec<serde_json::Value>,
    pub keybindings_loaded: bool,
    #[cfg(target_os = "macos")]
    pub quick_chat: crate::quick_chat::State,
    #[cfg(target_os = "macos")]
    pub island: crate::island::State,
    #[cfg(target_os = "macos")]
    pub appsnap: crate::appsnap::State,
    pub keybindings_config_path: String,
    pub keybindings_file_opening: bool,
    pub keybindings_file_error: String,
    pub shortcut_recorder: Option<ShortcutRecorderState>,
    pub shortcut_reset_all_confirm: bool,
    pub shortcut_reset_focus_pending: bool,
    pub settings_restore_confirm: bool,
    pub settings_restore_focus_pending: bool,
    pub feedback_open: bool,
    pub feedback_category: Option<String>,
    pub feedback_input: rune::TextEdit,
    pub feedback_details_height: f32,
    pub feedback_sending: bool,
    pub feedback_focus_pending: bool,
    pub shortcuts_search_input: rune::TextEdit,
    pub sidebar_mode: String,
    pub dock_chooser_open: bool,
    pub env_servers_expanded: bool,
    pub dock_panes: Vec<String>,
    pub dock_active: String,
    pub providers_failed: Vec<String>,
    pub provider_rows: Vec<ProviderRow>,
    pub provider_account_options: Vec<ProviderAccountOption>,
    pub custom_models_by_provider: std::collections::BTreeMap<String, Vec<String>>,
    pub custom_model_inputs: std::collections::BTreeMap<String, TextEdit>,
    pub custom_model_errors: std::collections::BTreeMap<String, String>,
    pub custom_model_provider: String,
    pub custom_model_provider_menu_open: bool,
    pub custom_models_show_all: bool,
    pub codex_selected_account_id: String,
    pub default_provider: String,
    pub default_provider_instance_id: String,
    pub default_account_menu_open: bool,
    /// Explicit/startup fallback only; render code must use `ui_dark_theme()` so
    /// System can follow live OS appearance changes.
    pub dark_theme: bool,
    pub theme_mode: String,
    pub tour_step: i32,
    pub onboarding_step: i32,
    pub transcript_visible_limit: usize,
}


#[derive(Default)]
pub struct ToastRow {
    pub id: u64,
    pub title: String,
    pub body: String,
    /// upstream actionProps/secondaryActionProps: provider-update toasts
    /// carry "Review updates" + "Update all".
    pub provider_actions: bool,
    /// Generic single action. `action_thread_id` is the archive Undo target;
    /// `action_path` is a file target opened in an available editor.
    pub action_label: String,
    pub action_thread_id: String,
    pub action_canvas_id: Option<String>,
    pub action_path: String,
    pub archive_cleanup_sequence: Option<i64>,
}

#[derive(Clone, Default)]
pub struct ProviderCapabilityRow {
    pub provider: String,
    pub plugins: bool,
    pub skills: bool,
    pub resolved: bool,
}

#[derive(Clone, Default)]
pub struct PluginCatalogRow {
    pub id: String,
    pub name: String,
    pub display_name: String,
    pub short_description: String,
    pub description: String,
    pub category: String,
    pub developer_name: String,
    pub composer_icon: String,
    pub brand_color: String,
    pub marketplace_name: String,
    pub marketplace_path: String,
    pub installed: bool,
    pub logo: String,
    pub logo_pixels: Option<rune::Pixels>,
    pub logo_failed: bool,
}

#[derive(Clone, Default)]
pub struct SkillCatalogRow {
    pub name: String,
    pub display_name: String,
    pub short_description: String,
    pub description: String,
    pub path: String,
    pub scope: String,
    pub enabled: bool,
}

#[derive(Clone, Default)]
pub struct PluginLibraryCacheEntry {
    pub fetched_ms: u64,
    pub last_used_ms: u64,
    pub plugin_rows: Vec<PluginCatalogRow>,
    pub skill_rows: Vec<SkillCatalogRow>,
    pub warnings: Vec<String>,
    pub workspace_missing: bool,
    pub plugins_installed_count: usize,
    pub skills_enabled_count: usize,
    pub installed_plugins: Vec<String>,
}

/// React Query's default `gcTime`; plugin and skill discovery queries do
/// not override it upstream. Model catalogs use a different cache path.
pub(crate) const PLUGIN_DISCOVERY_GC_TIME_MS: u64 = 5 * 60_000;

pub(crate) fn collect_plugin_library_cache_garbage(
    cache: &mut std::collections::HashMap<String, PluginLibraryCacheEntry>,
    active_key: Option<&str>,
    now_ms: u64,
) -> usize {
    let before = cache.len();
    cache.retain(|key, entry| {
        active_key == Some(key.as_str())
            || now_ms.saturating_sub(entry.last_used_ms) < PLUGIN_DISCOVERY_GC_TIME_MS
    });
    before - cache.len()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProviderAccountOption {
    pub instance_id: String,
    pub provider: String,
    pub label: String,
    pub enabled: bool,
    pub is_default: bool,
    pub accent_color: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StickyModelSelection {
    pub provider: String,
    pub instance_id: String,
    pub slug: String,
    /// Provider-shaped model options (`reasoningEffort`, `fastMode`, …),
    /// matching the upstream `ModelSelection.options` object.
    pub options: Option<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StarredModelPreset {
    pub provider: String,
    pub instance_id: String,
    pub slug: String,
    pub effort: Option<String>,
    pub fast_mode: Option<bool>,
    pub service_tier: Option<String>,
    pub thinking: Option<bool>,
}

pub struct ProviderRow {
    pub available: bool,
    pub voice_available: bool,
    pub provider: String,
    pub instance_id: String,
    pub display: String,
    pub installed: bool,
    pub installed_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub status: String,
    pub auth_status: String,
    pub auth_label: String,
    pub message: String,
}

#[derive(Clone, Debug, Default)]
pub struct ProviderSignInState {
    pub provider: String,
    pub instance_id: String,
    pub label: String,
    pub attempt: u32,
    pub thread_id: String,
    pub terminal_id: String,
    pub opening: bool,
    pub started: bool,
    pub exited: bool,
    pub failed: bool,
    pub error: String,
    pub options_sent: bool,
    pub opened_clock: f64,
    pub elapsed_seconds: u64,
    pub next_poll_clock: f64,
    pub auth_check: String,
    pub url: String,
    pub asks_for_code: bool,
    pub connected: bool,
    pub connected_clock: f64,
}

pub struct ModelOption {
    pub provider: String,
    pub slug: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderAgentOption {
    pub name: String,
    pub display_name: String,
    pub description: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProviderSkillOption {
    pub name: String,
    pub description: Option<String>,
    pub path: String,
    pub enabled: bool,
    pub scope: Option<String>,
    pub display_name: Option<String>,
    pub short_description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FastModeNotice {
    pub kind: String,
    pub label: String,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrozenModelChipLabel {
    pub model_label: String,
    pub status_label: Option<String>,
    pub context_window_label: Option<String>,
    pub shows_fast_badge: bool,
    pub shows_ultrafast_badge: bool,
}

pub struct ThreadRowLite {
    pub id: String,
    pub title: String,
    pub preview: String,
    pub expired: bool,
    pub running: bool,
}

#[derive(Default)]
pub struct ThreadRow {
    pub id: String,
    pub title: String,
    pub project_id: String,
    pub preview: String,
    pub needs_you: bool,
    pub needs_reason: String,
    pub completed_ms: Option<i64>,
    pub reminder_ms: Option<i64>,
    pub sort_times: crate::workspace_sidebar::order::Times,
    pub snoozed_until: Option<chrono::DateTime<chrono::Local>>,
    pub turn_status: String,
    pub latest_turn_id: Option<String>,
    pub turn_started: bool,
    pub live_tail: bool,
    pub session_updated: Option<i64>,
    pub session_error: Option<String>,
    pub session_status: String,
    pub has_pending_approval: bool,
    pub has_pending_user_input: bool,
    pub has_claude_cache_review: bool,
    pub claude_cache_review: Value,
    pub has_usage_limit_recovery: bool,
    pub has_actionable_proposed_plan: bool,
    pub has_thread_error: bool,
    pub time_display: String,
    pub provider: String,
    pub pinned: bool,
    pub has_worktree: bool,
    pub has_fork: bool,
    pub has_handoff: bool,
    pub has_pr: bool,
    pub sidechat_source_thread_id: String,
    pub sidechat_expired_at: String,
    pub archived_at: String,
    pub deleted_at: String,
    pub created_at: String,
    pub updated_at: String,
    pub parent_thread_id: String,
    pub subagent_agent_id: String,
    pub env_mode: String,
    pub interaction_mode: String,
    pub branch: String,
    pub worktree_path: String,
    pub working_directory: String,
    pub associated_worktree_path: String,
    pub associated_worktree_branch: String,
    pub associated_worktree_ref: String,
    pub model_selection: Value,
    pub runtime_mode: String,
}

#[derive(Clone, Default)]
pub struct ProjectRow {
    pub sort_times: crate::workspace_sidebar::order::Times,
    pub id: String,
    pub name: String,
    pub remote_name: String,
    pub root: String,
    pub kind: String,
    pub pinned: bool,
    pub space_id: Option<String>,
    pub default_model_selection: Value,
    pub scripts: Vec<ProjectScriptRow>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectScriptRow {
    pub id: String,
    pub name: String,
    pub command: String,
    pub icon: String,
    pub run_on_worktree_create: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectDiscoveredScriptRow {
    pub name: String,
    pub command: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectDiscoveredTargetRow {
    pub cwd: String,
    pub relative_path: String,
    pub package_name: String,
    pub scripts: Vec<ProjectDiscoveredScriptRow>,
}

#[derive(Clone, Debug, Default)]
pub struct ProjectDiscoveryCacheEntry {
    pub targets: Vec<ProjectDiscoveredTargetRow>,
    pub fetched_at: Option<std::time::Instant>,
    pub failures: u32,
    pub next_retry_at: Option<std::time::Instant>,
    pub in_flight: bool,
    pub refetch_pending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectRunCommandTarget {
    pub source: &'static str,
    pub command: String,
    pub cwd: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DevServerRow {
    pub project_id: String,
    pub command: String,
    pub cwd: String,
    pub pid: u32,
    pub started_at: String,
    pub status: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalServerAddressRow {
    pub host: String,
    pub port: u32,
    pub family: String,
    pub url: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalServerRow {
    pub id: String,
    pub pid: u32,
    pub ppid: Option<u32>,
    pub command: String,
    pub display_name: String,
    pub cwd: Option<String>,
    pub ports: Vec<u32>,
    pub addresses: Vec<LocalServerAddressRow>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectBulkArchiveConfirm {
    pub project_id: String,
    pub project_name: String,
    pub thread_ids: Vec<String>,
}

#[derive(Clone)]
pub struct AutomationRunRow {
    pub id: String,
    pub status: String,
    pub summary: String,
    pub run_at: Option<String>,
    pub unread: bool,
    pub thread_id: String,
}

#[derive(Clone)]
pub struct AutomationRow {
    pub definition: Value,
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub detail: String,
    pub prompt: String,
    pub cadence: String,
    pub next_run_at: Option<String>,
    pub last_run_at: Option<String>,
    pub run_summary: String,
    pub memory: String,
    pub project_id: String,
    pub mode: String,
    pub runtime_mode: String,
    pub worktree_mode: String,
    pub status: String,
    pub unread: bool,
    pub run_id: String,
    pub runs: Vec<AutomationRunRow>,
}

pub struct TerminalSearchState {
    pub input: rune::TextEdit,
    pub open: bool,
    pub case_sensitive: bool,
    pub matches: Vec<crate::terminal_emulator::TerminalSearchMatch>,
    pub active_match: Option<usize>,
    pub cache_query: String,
    pub cache_case_sensitive: bool,
    pub cache_output_rev: u64,
    pub pending_due_clock: f64,
}

impl Default for TerminalSearchState {
    fn default() -> Self {
        Self {
            input: rune::TextEdit::new(""),
            open: false,
            case_sensitive: false,
            matches: Vec::new(),
            active_match: None,
            cache_query: String::new(),
            cache_case_sensitive: false,
            cache_output_rev: 0,
            pending_due_clock: 0.0,
        }
    }
}

#[derive(Clone)]
pub struct ReviewComment {
    pub author: String,
    pub reltime: String,
    pub body: String,
}

pub struct ReviewRow {
    pub repository: String,
    pub project_id: String,
    pub number: i64,
    pub title: String,
    pub author: String,
    pub time_display: String,
    pub state: String,
    pub kind: String,
    pub is_draft: bool,
    pub pinned: bool,
    pub created_iso: String,
    pub updated_iso: String,
}

#[derive(Clone, Default)]
pub enum MessageId {
    #[default]
    Transient,
    Pending(String),
    Saved(String),
}

impl MessageId {
    pub fn saved(&self) -> Option<&str> {
        match self {
            Self::Saved(id) => Some(id),
            _ => None,
        }
    }

    pub fn matches(&self, target: &str) -> bool {
        matches!(self, Self::Saved(id) | Self::Pending(id) if id == target)
    }
}

#[derive(Clone)]
pub struct MessageRow {
    pub id: MessageId,
    pub role: String,
    pub body: String,
    pub created_at: String,
}

#[derive(Clone)]
pub struct VisualRow {
    pub visual_id: String,
    pub format: String,
    pub title: String,
    pub height: i64,
    pub spec: Option<String>,
    pub created_at: String,
}

#[derive(Clone)]
pub struct ToolRow {
    pub tool_call_id: String,
    pub activity_kind: String,
    pub turn_id: String,
    pub sequence: Option<i64>,
    pub tool_name: String,
    pub command: String,
    pub label: String,
    pub output: String,
    pub status: String,
    pub created_at: String,
}

impl Default for ShellState {
    fn default() -> Self {
        ShellState {
            status: "connecting…".into(),
            threads: Vec::new(),
            projects: Vec::new(),
            spaces: Vec::new(),
            active_space_id: None,
            thread_tabs: Vec::new(),
            split_chat: Default::default(),
            thread_visits: Default::default(),
            space_threads: Default::default(),
            space_projects: Default::default(),
            snooze_thread: None,
            more_menu_open: false,
            sidebar_surface_menu_open: false,
            sidebar_search_open: false,
            sidebar_search_input: rune::TextEdit::default(),
            debugger: Default::default(),
            diff: Default::default(),
            restore_navigation: false,
            recent_views: Vec::new(),
            workspace_palette: Default::default(),
            editor_request: 0,
            sidebar_palette_open: false,
            sidebar_palette_input: rune::TextEdit::default(),
            sidebar_palette_selected: 0,
            sidebar_palette_server_query: String::new(),
            sidebar_palette_server_matches: std::collections::HashMap::new(),
            sidebar_palette_browse_query: String::new(),
            sidebar_palette_browse_parent: String::new(),
            sidebar_palette_browse_entries: Vec::new(),
            billing_status: String::new(),
            billing_available: false,
            billing_access: "none".into(),
            billing_can_checkout: false,
            billing_can_manage: false,
            billing_cancel_at_period_end: false,
            billing_valid_until: String::new(),
            billing_plans: Vec::new(),
            billing_error: String::new(),
            billing_busy: false,
            sso_busy: false,
            sso_error: String::new(),
            ob_offer_account: true,
            pair_status: "idle".to_string(),
            pair_code: String::new(),
            pair_invite_id: String::new(),
            pair_expires_ms: 0,
            pair_error: String::new(),
            pair_joined_names: String::new(),
            pair_qr: None,
        import_scan: "idle".to_string(),
        import_projects: Vec::new(),
        import_sources: Vec::new(),
        import_running: false,
        import_done: false,
        disabled_providers: crate::load_disabled_providers(),
            claude_confirm_cold_cache_resume: true,
            claude_enable_artifacts: false,
            claude_binary_path_input: TextEdit::new(""),
            claude_home_path_input: TextEdit::new(""),
            claude_binary_path_committed: String::new(),
            claude_home_path_committed: String::new(),
            claude_binary_path_due_clock: 0.0,
            claude_home_path_due_clock: 0.0,
            claude_binary_path_was_focused: false,
            claude_home_path_was_focused: false,
            canvas: crate::design_canvas::CanvasEditorState::starter_workspace(),
            canvas_library: Default::default(),
            browser_url_input: rune::TextEdit::new(""),
            browser_current_url: String::new(),
            browser_history: Vec::new(),
            browser_history_idx: 0,
            browser_title: String::new(),
            browser_status: String::new(),
            browser_preview_text: String::new(),
            browser_engine: "ego-lite".into(),
            browser_frame: None,
            browser_viewport_size: [0.0, 0.0],
            window_viewport_size: [0.0, 0.0],
            collapsed_projects: Vec::new(),
            sidebar_order: Default::default(),
            general: Default::default(),
            composer_thread_mode: None,
            draft_project_id: None,
            plugins_tab: "plugins".into(),
            plugins_provider_filter: "codex".into(),
            plugin_provider_hover: String::new(),
            plugins_search_input: rune::TextEdit::new(""),
            skills_search_input: rune::TextEdit::new(""),
            plugin_capabilities: Vec::new(),
            plugin_library_cache: std::collections::HashMap::new(),
            plugin_library_active_cache_key: String::new(),
            server_cwd: String::new(),
            pi_agent_dir: String::new(),
            omp_agent_dir: String::new(),
            plugin_server_cwd: String::new(),
            plugin_rows: Vec::new(),
            plugin_logo_cache: std::collections::HashMap::new(),
            plugin_logo_pending: std::collections::HashSet::new(),
            skill_rows: Vec::new(),
            plugins_loading: false,
            plugins_error: String::new(),
            plugins_warnings: Vec::new(),
            plugins_workspace_missing: false,
            plugins_installed_count: 0,
            skills_enabled_count: 0,
            installed_plugins: Vec::new(),
            mods: crate::mods_ui::default_mods(),
            mod_slots: crate::mods_ui::default_slots(0),
            quota_title: String::new(),
            rail_usage: Default::default(),
            quota_value: String::new(),
            quota_detail: String::new(),
            cr_sort_menu_open: false,
            review_sort: "newest".into(),
            review_kind_tab: "all".into(),
            review_rows_shown: 10,
            cr_filter_menu_open: false,
            cr_more_menu_open: false,
        cr_merge_menu_open: false,
        cr_detail_menu_open: false,
            cr_filter_state: "open".into(),
            compact_rail_open: false,
            sidebar_hidden: false,
            sidebar_chats_open: false,
            runtime_mode: "full-access".into(),
            interaction_mode: "default".into(),
            runtime_menu_open: false,
            help_menu_open: false,
            rail_pins: Vec::new(),
            extras_menu_open: false,
            account_popover_open: false,
            explorer_expanded: Vec::new(),
            explorer_file_root: String::new(),
            explorer_file_path: String::new(),
            explorer_file_input: TextEdit::new(""),
            explorer_file_original: String::new(),
            explorer_file_version: String::new(),
            explorer_file_encoding: String::new(),
            explorer_file_line_ending: String::new(),
            explorer_file_loading: false,
            explorer_file_saving: false,
            explorer_file_truncated: false,
            archive_search_input: TextEdit::new(""),
            archive_delete_confirm: None,
            window_focused: true,
            backdrop: Default::default(),
        extras_view: "main".to_string(),
            settings_toggles: crate::default_layout_toggles(),
        chat_font_size_px: crate::type_scale::DEFAULT_SIZE,
        theme_fonts: Default::default(),
        applied_font_slot: None,
        appearance_density: 1,
        appearance_chat_width: 0,
        appearance_bg_style: 0,
        appearance_bg_intensity: 100,
        terminal_font_size_px: crate::terminal_emulator::TERMINAL_DEFAULT_FONT_SIZE,
        terminal_font_size_input: TextEdit::new(crate::terminal_emulator::TERMINAL_DEFAULT_FONT_SIZE.to_string()),
        terminal_font_family_input: TextEdit::new(""),
        terminal_searches: std::collections::HashMap::new(),
        attachments: Vec::new(),
        todos: Vec::new(),
        task_editor: None,
        tasks_show_done: false,
        task_pending: Default::default(),
        task_revision: 0,
        task_load: crate::tasks::Load::Loading,
        automations: Vec::new(),
        review_items: Vec::new(),
        review_selected: None,
        review_detail_title: String::new(),
        review_detail_state: String::new(),
        review_detail_repo_line: String::new(),
        review_detail_author: String::new(),
        review_detail_created: String::new(),
        review_detail_branches: String::new(),
        review_comments: Vec::new(),
        review_labels: Vec::new(),
        review_checks: Vec::new(),
            review_detail_mergeable: String::new(),
            review_detail_is_draft: false,
            review_detail_base: String::new(),
            review_detail_reviewers: Vec::new(),
            review_checks_expanded: false,
            review_tab: "summary".into(),
            review_diff: String::new(),
            review_diff_truncated: false,
            review_diff_state: "idle".into(),
        review_detail_body: String::new(),
        review_detail_meta: String::new(),
        automation_selected: None,
        resolving_proposal: None,
        automation_dialog_open: false,
        provider_sign_in: None,
        provider_sign_in_code_input: rune::TextEdit::new(""),
        automation_delete_confirm: None,
        automation_edit_name: rune::TextEdit::new(""),
        automation_form: Default::default(),
        automation_setup: Default::default(),
        automation_edit_prompt: rune::TextEdit::new(""),
        task_input: rune::TextEdit::new(""),
        inbox_input: rune::TextEdit::new(""),
            review_comment_input: rune::TextEdit::new(""),
            cr_search_input: rune::TextEdit::new(""),
        recap_top_model: String::new(),
        recap_model_tokens: 0,
        recap_model_turns: 0,
        recap_proj_title: String::new(),
        recap_proj_prompts: 0,
        recap_proj_tokens: 0,
        recap_agent_ms: 0,
        recap_failed_turns: 0,
        recap_cache_tokens: 0,
        recap_chats: 0,
        recap_total_tokens: 0,
        recap_hour_tokens: Vec::new(),
        recap_hour_prompts: Vec::new(),
            account_state: String::new(),
            profile_loading: false,
            skill_catalog: Default::default(),
            profile_stats: Value::Null,
            analytics: Default::default(),
            recovery: Default::default(),
            worktrees: Default::default(),
            quit: Default::default(),
            releases: Default::default(),
            connectors: Default::default(),
            integrations: Default::default(),
            account_editor: Default::default(),
            profile_tokens: Value::Null,
        mates: Default::default(),
        mates_intro_open: false,
        recap_today_prompts: 0,
        recap_today_tokens: 0,
        recap_yesterday_prompts: 0,
        recap_yesterday_tokens: 0,
        terminal_output: String::new(),
        terminal_output_rev: 1,
        terminal_cursor_blink_on: true,
        terminal_outputs: std::collections::HashMap::new(),
        terminal_output_seqs: std::collections::HashMap::new(),
        terminal_cwds: std::collections::HashMap::new(),
        terminal_link_hovers: std::collections::HashMap::new(),
        terminal_link_cache: std::collections::HashMap::new(),
        terminal_emulators: std::collections::HashMap::new(),
        terminal_running: std::collections::HashSet::new(),
        terminal_activity_running: std::collections::HashSet::new(),
        terminal_activity_agent: std::collections::HashMap::new(),
        terminal_cli_kind: std::collections::HashMap::new(),
        terminal_close_confirm: None,
        terminal_workspaces: std::collections::HashMap::new(),
        terminal_active: false,
        terminal_input: TextEdit::new(""),
        workspace_terminal_input: TextEdit::new(""),
            selected_thread: None,
            sidechat_thread_id: String::new(),
            sidechat_input: TextEdit::new(""),
            sidechat_messages: Vec::new(),
            sidechat_loading: false,
            sidechat_creating: false,
            thread_find: None,
            messages: Vec::new(),
        tools: Vec::new(),
            fast_mode_notice: None,
            fast_mode_notice_thread_id: String::new(),
            interactions: Default::default(),
            plans: Default::default(),
            context_window_runtime: None,
            context_window_runtime_thread_id: String::new(),
            cumulative_cost_usd: None,
            claude_compact_submitting_thread_id: String::new(),
        expanded_turns: std::collections::HashSet::new(),
        sent_anchor: None,
        visuals: Vec::new(),
        visual_tab_active: std::collections::HashMap::new(),
        expanded_tool: None,
        expanded_group: None,
        thread_menu: None,
        thread_menu_delete_confirm: None,
        project_menu: None,
        project_menu_space_open: false,
        home_dir: String::new(),
        chat_workspace_root: String::new(),
        dev_servers: Vec::new(),
        local_servers: Vec::new(),
        local_servers_refresh_due_clock: 0.0,
        local_servers_initial_fetch_done: false,
        threads_hydrated: false,
        project_run_discovery_enabled: false,
        project_run_discovery_activation_due_clock: 0.0,
        project_discovery_cache: std::collections::HashMap::new(),
        project_discovered_targets: std::collections::HashMap::new(),
        project_discovery_requested: std::collections::HashMap::new(),
        project_run_dialog_project: None,
        project_run_dialog_input: TextEdit::default(),
        project_run_dialog_cwd: String::new(),
        preferred_editor: None,
        groups_workspace_root: String::new(),
        studio_workspace_root: String::new(),
        hubs: Default::default(),
        hub_form: Default::default(),
        space_creator_project: None,
        space_creator_input: TextEdit::default(),
        space_creator_error: String::new(),
        archive_project_confirm: None,
        archive_thread_confirm: None,
        rename_thread: None,
        rename_input: TextEdit::default(),
        tools_overflow_open: false,
        user_msg_expanded: None,
        hover_user_msg: None,
            prompt: TextEdit::new(""),
            composer_menu_highlighted_id: None,
            model_name: "Sol 6.2".into(),
            picker_traits_only: false,
            picker_open: std::env::var("SYNARA_PICKER_OPEN").is_ok(),
            model_chip_frozen_label: None,
            picker_search: TextEdit::new(""),
            models: Vec::new(),
            model_instances: std::collections::BTreeMap::new(),
            model_instance_order: std::collections::BTreeMap::new(),
            model_runtime_descriptors: std::collections::BTreeMap::new(),
            model_native_commands: std::collections::BTreeMap::new(),
            model_skills: std::collections::BTreeMap::new(),
            model_skills_fetched_at: std::collections::BTreeMap::new(),
            model_skills_pending: std::collections::BTreeSet::new(),
            provider_agents: std::collections::BTreeMap::new(),
            provider_agents_fetched_at: std::collections::BTreeMap::new(),
            provider_agents_pending: std::collections::BTreeSet::new(),
            starred: Vec::new(),
            model_slug: String::new(),
            sticky_model_selections: std::collections::BTreeMap::new(),
            sticky_active_instance_id: String::new(),
            thread_model_options: std::collections::BTreeMap::new(),
            landing_model_options: std::collections::BTreeMap::new(),
            picker_tab: "starred".to_string(),
            picker_tabs_scroll_x: rune::Live::new(0.0),
            picker_trait_menu: String::new(),
            effort_wheel_accumulated_px: 0.0,
            effort_wheel_last_at: None,
            effort_bars_preview_index: None,
            effort_bars_hover_due_clock: 0.0,
            effort_preview_until: 0.0,
            effort_bars_ladder_open: false,
            fast_badge_hover_due_clock: 0.0,
            fast_badge_tooltip_open: false,
            context_meter_hover_due_clock: 0.0,
            context_meter_tooltip_open: false,
            context_meter_opened_clock: 0.0,
            context_meter_opened_by_hover: false,
            context_meter_cache_now_ms: 0,
            context_meter_cache_refresh_due_clock: 0.0,
            context_meter_tooltip_hovered: false,
            context_meter_trigger_hovered: false,
            context_meter_close_due_clock: 0.0,
            model_chip_tooltip_due_clock: 0.0,
            model_chip_tooltip_open: false,
            model_chip_focused: false,
            model_chip_hover_point: [f32::NAN, f32::NAN],
            composer_footer_tier: 0,
            composer_footer_demotion_widths: [None; crate::composer::COMPOSER_FOOTER_MAX_TIER],
            composer_footer_row_client_width: None,
            composer_footer_row_right: None,
            composer_footer_content_right: None,
            composer_footer_model_control_right: None,
            composer_footer_context_meter_right: None,
            composer_footer_form_width: None,
            composer_footer_leading_width: None,
            composer_footer_status_wrap: false,
            composer_footer_model_label_width: None,
            composer_footer_model_label_truncated: false,
            composer_footer_inputs_key: String::new(),
            composer_footer_sync_pending: false,
            composer_resume_target_available: false,
            composer_resume_guard_until_clock: 0.0,
            composer_show_stop_prev: false,
            working: false,
            env_panel_open: std::env::var("SYNARA_ENV_OPEN").is_ok(),
            message_pins: Default::default(),
            revisions: Default::default(),
            predictions: Default::default(),
            voice: None,
            toasts: Vec::new(),
            seen_provider_toast_keys: std::collections::HashSet::new(),
            surface: "chat".into(),
            tasks_view: "list".to_string(),
            kanban_project_id: None,
            model_explicit: false,
            settings_section: "general".into(),
            settings_search_input: rune::TextEdit::default(),
            keybindings: Vec::new(),
            default_keybindings: Vec::new(),
            keybindings_loaded: false,
            #[cfg(target_os = "macos")]
            quick_chat: Default::default(),
            #[cfg(target_os = "macos")]
            island: Default::default(),
            #[cfg(target_os = "macos")]
            appsnap: Default::default(),
            keybindings_config_path: String::new(),
            keybindings_file_opening: false,
            keybindings_file_error: String::new(),
            shortcut_recorder: None,
            shortcut_reset_all_confirm: false,
            shortcut_reset_focus_pending: false,
            settings_restore_confirm: false,
            settings_restore_focus_pending: false,
            feedback_open: false,
            feedback_category: None,
            feedback_input: rune::TextEdit::default(),
            feedback_details_height: 112.0,
            feedback_sending: false,
            feedback_focus_pending: false,
            shortcuts_search_input: rune::TextEdit::default(),
            sidebar_mode: "home".into(),
            dock_chooser_open: false,
            env_servers_expanded: false,
            dock_panes: Vec::new(),
            dock_active: String::new(),
            providers_failed: Vec::new(),
            provider_rows: Vec::new(),
            provider_account_options: crate::derive_provider_account_options(&serde_json::json!({}), &[]),
            custom_models_by_provider: std::collections::BTreeMap::new(),
            custom_model_inputs: crate::USER_PROVIDER_KINDS
                .iter()
                .filter(|provider| **provider != "droid")
                .map(|provider| (provider.to_string(), TextEdit::default()))
                .collect(),
            custom_model_errors: std::collections::BTreeMap::new(),
            custom_model_provider: "codex".into(),
            custom_model_provider_menu_open: false,
            custom_models_show_all: false,
            codex_selected_account_id: String::new(),
            default_provider: crate::DEFAULT_NEW_CHAT_PROVIDER.into(),
            default_provider_instance_id: String::new(),
            default_account_menu_open: false,
            dark_theme: crate::system_dark_mode(),
            theme_mode: "system".to_string(),
            tour_step: -1,
            onboarding_step: if crate::onboarding_seen() { -1 } else { 0 },
            transcript_visible_limit: 80,
        }
    }
}

fn fast_mode_notice_from_activity(activity: &Value) -> Option<FastModeNotice> {
    let payload = activity.get("payload")?;
    let state = payload.get("state").and_then(Value::as_str)?;
    if state == "cooldown" {
        return Some(FastModeNotice {
            kind: "cooldown".into(),
            label: "Fast paused".into(),
            detail: "Fast mode is paused after a rate limit. Requests run at standard speed for now.".into(),
        });
    }
    if state != "off" {
        return None;
    }
    let reason = payload.get("disabledReason").and_then(Value::as_str);
    if reason.is_none_or(|reason| matches!(reason, "sdk_opt_in_required" | "preference" | "pending")) {
        return None;
    }
    let detail = match reason.unwrap_or("") {
        "extra_usage_disabled" => "Fast mode is not active: usage credits are turned off for this Claude account. Requests run at standard speed.",
        "free" => "Fast mode is not active: this Claude plan does not include it. Requests run at standard speed.",
        "not_first_party" => "Fast mode is not active: it needs a first-party Anthropic account. Requests run at standard speed.",
        "disabled_by_env" => "Fast mode is not active: it is disabled in this environment. Requests run at standard speed.",
        "model_not_allowed" => "Fast mode is not active: this model does not support it. Requests run at standard speed.",
        "network_error" => "Fast mode is not active: Claude could not check its availability. Requests run at standard speed.",
        _ => "Fast mode is not active: Claude reported it as unavailable. Requests run at standard speed.",
    };
    Some(FastModeNotice {
        kind: "blocked".into(),
        label: "Fast unavailable".into(),
        detail: detail.into(),
    })
}

pub(crate) fn fast_mode_notice_from_activities(activities: &[Value]) -> Option<FastModeNotice> {
    for activity in activities.iter().rev() {
        if activity.get("kind").and_then(Value::as_str) == Some("provider.handoff") {
            return None;
        }
        if activity.get("kind").and_then(Value::as_str) == Some("fast-mode.state") {
            return fast_mode_notice_from_activity(activity);
        }
    }
    None
}

pub fn apply_thread_detail(s: &mut ShellState, detail: &Value) {
    crate::diff::checkpoints(s,detail);
    if !detail["thread"]["messages"].is_array() {
        s.composer_resume_target_available = false;
        return;
    }
    let detail_offers_resume = detail
        .get("thread")
        .is_some_and(crate::composer::thread_detail_offers_composer_resume);
    s.fast_mode_notice_thread_id = detail
        .get("thread")
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(thread) = detail.get("thread") {
        s.message_pins.sync(thread);
        s.revisions.sync(thread);
        s.predictions.sync(thread);
        s.interactions.sync(thread);
        s.plans.sync(thread);
        crate::commands::forget_observed_claude_compaction(
            &s.fast_mode_notice_thread_id,
            thread,
        );
        // Detail snapshots are canonical thread projections too. Keep the
        // composer-facing row state synchronized with the transcript refetch
        // instead of waiting for the coarser shell-list subscription; upstream
        // derives both surfaces from the same store update.
        let detail_thread_id = s.fast_mode_notice_thread_id.clone();
        if let Some(row) = s
            .threads
            .iter_mut()
            .find(|row| row.id == detail_thread_id)
        {
            row.latest_turn_id = thread["latestTurn"]["turnId"].as_str().map(str::to_owned);
            row.turn_started = !thread["latestTurn"]["startedAt"].is_null();
            row.completed_ms = crate::thread_actions::timestamp(&thread["latestTurn"]["completedAt"]);
            row.live_tail = thread["hasLiveTailWork"] == true;
            row.session_updated = crate::thread_actions::timestamp(&thread["session"]["updatedAt"]);
            row.session_error = thread["session"]["lastError"].as_str().map(str::to_owned);
            row.turn_status = thread
                .get("latestTurn")
                .and_then(|turn| turn.get("status").or_else(|| turn.get("state")))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            row.session_status = thread
                .get("session")
                .and_then(|session| session.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if let Some(provider) = thread
                .get("session")
                .and_then(|session| session.get("providerName").or_else(|| session.get("provider_name")))
                .and_then(Value::as_str)
            {
                row.provider = provider.to_string();
            }
            row.has_pending_approval = thread
                .get("hasPendingApprovals")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            row.has_pending_user_input = thread
                .get("hasPendingUserInput")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            row.claude_cache_review = thread
                .get("claudeCacheReview")
                .cloned()
                .unwrap_or(Value::Null);
            row.has_claude_cache_review = !row.claude_cache_review.is_null();
            row.has_usage_limit_recovery = thread_has_usage_limit_recovery(thread);
            row.has_actionable_proposed_plan = thread_has_actionable_proposed_plan(thread);
        }
    }
    if s.selected_thread.as_deref() == Some(s.fast_mode_notice_thread_id.as_str()) {
        s.composer_resume_target_available = detail_offers_resume;
    }
    s.fast_mode_notice = detail
        .get("thread")
        .and_then(|t| t.get("activities"))
        .and_then(Value::as_array)
        .map(|activities| fast_mode_notice_from_activities(activities))
        .unwrap_or(None);
    s.context_window_runtime_thread_id = s.fast_mode_notice_thread_id.clone();
    s.context_window_runtime = detail
        .get("thread")
        .and_then(|t| t.get("activities"))
        .and_then(Value::as_array)
        .map(|activities| crate::context_window::runtime_from_activities(activities));
    s.cumulative_cost_usd = detail
        .get("thread")
        .and_then(|t| t.get("activities"))
        .and_then(Value::as_array)
        .and_then(|activities| crate::context_window::cumulative_cost_usd(activities));
    let mut merged = crate::commands::detail_message_rows(detail);
    // keep optimistic USER bubbles the journal has not stored yet — the
    // canonical list replacing them wholesale is what wiped fresh bubbles.
    // assistant rows stream through the canonical list only, or every chunk
    // snapshot would survive as a duplicate.
    for local in &s.messages {
        if local.role != "user" || local.id.saved().is_some() {
            continue;
        }
        let present = match &local.id {
            MessageId::Pending(id) => merged.iter().any(|m| m.id.matches(id)),
            _ => merged.iter().any(|m| m.role == local.role && m.body == local.body),
        };
        if !present {
            merged.push(local.clone());
        }
    }
    merged.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    // derive the sidebar preview locally: the list snapshot's preview only
    // refreshes when shell events fire, while detail refetches are certain.
    if let Some(tid) = detail
        .get("thread")
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
    {
        if let Some(last_assistant) = merged
            .iter()
            .rev()
            .find(|m| m.role == "assistant" && !m.body.trim().is_empty())
        {
            let cleaned: String = last_assistant
                .body
                .chars()
                .filter(|c| !matches!(c, '#' | '*' | '_' | '`'))
                .collect();
            let flat: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
            let preview: String = flat.chars().take(120).collect();
            if let Some(t) = s.threads.iter_mut().find(|t| t.id == tid) {
                t.preview = preview;
            }
        }
    }
    s.tools = detail_tools(detail);
    apply_visuals(s, detail);
    s.messages = merged;
    if let Some(search) = &mut s.thread_find {
        search.refresh(&s.messages);
    }
    s.working = thread_is_working(detail);
}

pub(crate) fn detail_tools(detail: &Value) -> Vec<ToolRow> {
    // tool-call activities merge inProgress/completed by toolCallId (upstream
    // transcript renders them as compact work rows interleaved in the timeline).
    let mut tools: Vec<ToolRow> = Vec::new();
    if let Some(acts) = detail
        .get("thread")
        .and_then(|t| t.get("activities"))
        .and_then(Value::as_array)
    {
        for a in acts {
            let activity_kind = a.get("kind").and_then(Value::as_str).unwrap_or("");
            let pl = a.get("payload").cloned().unwrap_or(serde_json::json!({}));
            if activity_kind == "context-compaction" {
                let summary = a
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if summary.is_empty() {
                    continue;
                }
                let status = pl
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let progress = status == "inProgress"
                    || summary == "Compacting context"
                    || summary == "Compacting conversation...";
                let failed = status == "failed"
                    || a.get("tone").and_then(Value::as_str) == Some("error");
                let created = a
                    .get("createdAt")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let turn_id = a
                    .get("turnId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let sequence = a.get("sequence").and_then(Value::as_i64);
                let terminal_status = if failed { "failed" } else { "completed" };
                let activity_id = a
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                tools.push(ToolRow {
                    tool_call_id: activity_id,
                    activity_kind: activity_kind.to_string(),
                    turn_id,
                    sequence,
                    tool_name: "context-compaction".to_string(),
                    command: String::new(),
                    label: summary,
                    output: String::new(),
                    status: if progress {
                        "inProgress".to_string()
                    } else {
                        terminal_status.to_string()
                    },
                    created_at: created,
                });
                continue;
            }
            if activity_kind != "command_execution" {
                continue;
            }
            let tcid = pl
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let status = pl
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let created = a
                .get("createdAt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let turn_id = a
                .get("turnId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let sequence = a.get("sequence").and_then(Value::as_i64);
            let input = pl.get("input").cloned().unwrap_or(serde_json::json!({}));
            let command = input
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let label = input
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let output = pl
                .get("detail")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let tool_name = pl
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            match tools.iter().position(|t: &ToolRow| {
                    t.activity_kind == "command_execution" && t.tool_call_id == tcid
                }) {
                Some(i) => {
                    let t = &mut tools[i];
                    if status == "completed" || status == "failed" {
                        t.status = status.clone();
                        if !output.is_empty() {
                            t.output = output.clone();
                        }
                    }
                    if t.label.is_empty() && !label.is_empty() {
                        t.label = label.clone();
                    }
                    if t.command.is_empty() && !command.is_empty() {
                        t.command = command.clone();
                    }
                }
                None => {
                    tools.push(ToolRow {
                        tool_call_id: tcid,
                        activity_kind: activity_kind.to_string(),
                        turn_id,
                        sequence,
                        tool_name,
                        command,
                        label,
                        output,
                        status,
                        created_at: created,
                    });
                }
            }
        }
    }
    // Upstream activity ordering uses causal sequence first; the journal's
    // sequence is reflected in input order here, while equal-millisecond
    // compaction rows rank progress before terminal so random activity ids
    // cannot split the pair. The final collapse pass therefore owns merging
    // independent of insertion order.
    let compaction_rank = |row: &ToolRow| {
        if row.activity_kind == "context-compaction"
            && (row.label == "Compacting context" || row.label == "Compacting conversation...")
        {
            0
        } else {
            1
        }
    };
    let sequence_order = |a: &ToolRow, b: &ToolRow| match (a.sequence, b.sequence) {
        (Some(left), Some(right)) => left.cmp(&right),
        (Some(_), None) => std::cmp::Ordering::Greater,
        (None, Some(_)) => std::cmp::Ordering::Less,
        (None, None) => std::cmp::Ordering::Equal,
    };
    tools.sort_by(|a, b| {
        sequence_order(a, b)
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| compaction_rank(a).cmp(&compaction_rank(b)))
            .then_with(|| a.tool_call_id.cmp(&b.tool_call_id))
    });
    let mut collapsed: Vec<ToolRow> = Vec::with_capacity(tools.len());
    for row in tools {
        if row.activity_kind == "context-compaction" {
            if let Some(previous) = collapsed.last_mut() {
                if previous.activity_kind == "context-compaction"
                    && previous.turn_id == row.turn_id
                    && (previous.label == "Compacting context"
                        || previous.label == "Compacting conversation...")
                {
                    // Fold the terminal row into the progress row while retaining
                    // the progress row's id/time, matching upstream workLog.
                    previous.label = row.label;
                    previous.status = row.status;
                    continue;
                }
            }
        }
        collapsed.push(row);
    }
    collapsed
}

fn apply_visuals(s: &mut ShellState, detail: &Value) {
    // visual.shown activities: keep any spec already fetched, merge by id.
    if let Some(acts) = detail
        .get("thread")
        .and_then(|t| t.get("activities"))
        .and_then(Value::as_array)
    {
        for a in acts {
            if a.get("kind").and_then(Value::as_str) != Some("visual.shown") {
                continue;
            }
            let pl = a.get("payload").cloned().unwrap_or(serde_json::json!({}));
            let vid = pl.get("visualId").and_then(Value::as_str).unwrap_or("").to_string();
            if vid.is_empty() {
                continue;
            }
            if s.visuals.iter().any(|v| v.visual_id == vid) {
                continue;
            }
            s.visuals.push(VisualRow {
                visual_id: vid,
                format: pl.get("format").and_then(Value::as_str).unwrap_or("components").to_string(),
                title: pl.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
                height: pl.get("height").and_then(Value::as_i64).unwrap_or(0),
                spec: None,
                created_at: a.get("createdAt").and_then(Value::as_str).unwrap_or("").to_string(),
            });
        }
        s.visuals.sort_by(|x, y| x.created_at.cmp(&y.created_at));
    }
}

pub(crate) fn thread_is_working(detail: &Value) -> bool {
    let streaming_message = detail
        .get("thread")
        .and_then(|t| t.get("messages"))
        .and_then(Value::as_array)
        .map(|ms| {
            ms.iter().any(|m| {
                m.get("streaming").and_then(Value::as_bool).unwrap_or(false)
            })
        })
        .unwrap_or(false);
    // upstream working state follows the turn, not just message flags
    let turn_running = detail
        .get("thread")
        .and_then(|t| t.get("latestTurn"))
        .and_then(|t| t.get("state"))
        .and_then(Value::as_str)
        .map(|st| st == "running" || st == "queued" || st == "pending")
        .unwrap_or(false);
    streaming_message || turn_running
}

impl ShellState {
    pub fn project_in_space(&self, project: &ProjectRow) -> bool {
        project.kind != "project" || self.active_space_id == project.space_id
    }

    pub fn thread_in_space(&self, thread: &ThreadRow) -> bool {
        self.projects.iter().find(|p| p.id == thread.project_id)
            .is_none_or(|p| self.project_in_space(p))
    }

    pub fn draft_project(&self) -> Option<&ProjectRow> {
        match &self.draft_project_id {
            Some(id) => self.projects.iter().find(|p| &p.id == id),
            None => self.projects.iter().find(|p| p.kind == "project" && self.project_in_space(p))
                .or_else(|| self.projects.iter().find(|p| p.kind == "chat")),
        }
    }

    pub fn draft_mode(&self) -> &'static str {
        self.composer_thread_mode.unwrap_or(self.general.default_mode)
    }

    pub fn reset_draft_workspace(&mut self) {
        self.draft_project_id = None;
        self.composer_thread_mode = None;
    }

    pub fn terminal_storage_key(thread_id: &str, terminal_id: &str) -> String {
        format!("{thread_id}:{terminal_id}")
    }

    pub fn terminal_thread_key(&self) -> String {
        self.selected_thread.clone().unwrap_or_else(|| "shell".to_string())
    }

    pub fn terminal_workspace_for(&self, thread_id: &str) -> TerminalWorkspaceState {
        self.terminal_workspaces
            .get(thread_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn terminal_workspace_mut(&mut self, thread_id: &str) -> &mut TerminalWorkspaceState {
        self.terminal_workspaces
            .entry(thread_id.to_string())
            .or_default()
    }

    pub fn workspace_terminal_key_for(&self, thread_id: &str) -> (String, String) {
        let terminal_id = self
            .terminal_workspaces
            .get(thread_id)
            .map(|state| state.active_terminal_id.clone())
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| "default".to_string());
        (thread_id.to_string(), terminal_id)
    }

    pub fn workspace_terminal_key(&self) -> (String, String) {
        let thread_id = self.terminal_thread_key();
        self.workspace_terminal_key_for(&thread_id)
    }

    pub fn dock_terminal_key(&self) -> (String, String) {
        (self.terminal_thread_key(), "dock-terminal".to_string())
    }

    pub fn terminal_output_for(&self, thread_id: &str, terminal_id: &str) -> &str {
        self.terminal_outputs
            .get(&Self::terminal_storage_key(thread_id, terminal_id))
            .map(String::as_str)
            .unwrap_or("")
    }

    pub fn terminal_key_running(&self, thread_id: &str, terminal_id: &str) -> bool {
        self.terminal_running
            .contains(&Self::terminal_storage_key(thread_id, terminal_id))
    }

    pub fn terminal_emulator_mut(&mut self, key: &str) -> &mut crate::terminal_emulator::TerminalEmulator {
        self.terminal_emulators.entry(key.to_string()).or_insert_with(|| {
            crate::terminal_emulator::TerminalEmulator::new(
                crate::terminal_emulator::TERMINAL_DEFAULT_ROWS,
                crate::terminal_emulator::TERMINAL_DEFAULT_COLS,
            )
        })
    }

    pub fn terminal_emulator_for(&self, thread_id: &str, terminal_id: &str) -> Option<&crate::terminal_emulator::TerminalEmulator> {
        self.terminal_emulators.get(&Self::terminal_storage_key(thread_id, terminal_id))
    }

    pub fn remove_terminal_emulator(&mut self, thread_id: &str, terminal_id: &str) {
        // Keep the output sequence watermark: a batch already emitted by the
        // backend can arrive after the exit/close event that removes the
        // emulator, and must still be filtered as a replay. Reopening the
        // terminal installs a fresh snapshot watermark.
        self.terminal_emulators.remove(&Self::terminal_storage_key(thread_id, terminal_id));
    }

    pub fn set_terminal_output_for(
        &mut self,
        thread_id: &str,
        terminal_id: &str,
        next: String,
        output_seq: u64,
    ) {
        self.set_terminal_output_with_replay_for(thread_id, terminal_id, next, output_seq, "");
    }

    pub fn set_terminal_output_with_replay_for(
        &mut self,
        thread_id: &str,
        terminal_id: &str,
        next: String,
        output_seq: u64,
        replay_preamble: &str,
    ) {
        let key = Self::terminal_storage_key(thread_id, terminal_id);
        let emulator = self.terminal_emulator_mut(&key);
        emulator.reset();
        if !replay_preamble.is_empty() {
            // xterm.js accepts DEC private mode 66 for application keypad;
            // vt100 expects the equivalent DECKPAM escape form.
            let emulator_preamble = replay_preamble.replace("\u{1b}[?66h", "\u{1b}=");
            emulator.process(&emulator_preamble);
        }
        emulator.process(&next);
        self.terminal_output_seqs.insert(key.clone(), output_seq);
        self.terminal_outputs.insert(key, next);
        self.terminal_output_rev = self.terminal_output_rev.wrapping_add(1).max(1);
    }

    pub fn append_terminal_output_for(
        &mut self,
        thread_id: &str,
        terminal_id: &str,
        data: &str,
        sequence: Option<u64>,
    ) -> bool {
        let key = Self::terminal_storage_key(thread_id, terminal_id);
        if let Some(sequence) = sequence {
            let restored = self.terminal_output_seqs.get(&key).copied().unwrap_or(0);
            if sequence <= restored {
                return false;
            }
            self.terminal_output_seqs.insert(key.clone(), sequence);
        }
        self.terminal_emulator_mut(&key).process(data);
        let output = self.terminal_outputs.entry(key).or_default();
        output.push_str(data);
        crate::bridge::trim_terminal_scrollback(output, 200_000);
        self.terminal_output_rev = self.terminal_output_rev.wrapping_add(1).max(1);
        true
    }

    pub fn clear_terminal_output_for(&mut self, thread_id: &str, terminal_id: &str) {
        let key = Self::terminal_storage_key(thread_id, terminal_id);
        self.terminal_emulator_mut(&key).reset();
        self.terminal_outputs.insert(key, String::new());
        self.terminal_output_rev = self.terminal_output_rev.wrapping_add(1).max(1);
    }

    pub fn set_terminal_output(&mut self, next: String) {
        self.terminal_output = next;
        self.terminal_output_rev = self.terminal_output_rev.wrapping_add(1).max(1);
    }
    pub fn append_terminal_output(&mut self, data: &str) {
        self.terminal_output.push_str(data);
        crate::bridge::trim_terminal_scrollback(&mut self.terminal_output, 200_000);
        self.terminal_output_rev = self.terminal_output_rev.wrapping_add(1).max(1);
    }
    pub fn clear_terminal_output(&mut self) {
        self.terminal_output.clear();
        self.terminal_output_rev = self.terminal_output_rev.wrapping_add(1).max(1);
    }
}

pub(crate) fn turn_active(status: &str) -> bool {
    matches!(status, "running" | "in-progress" | "in_progress" | "inProgress" | "streaming" | "started" | "queued" | "pending")
}

fn turn_terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "error" | "interrupted" | "cancelled" | "canceled")
}

fn thread_has_actionable_proposed_plan(row: &Value) -> bool {
    row.get("hasActionableProposedPlan")
        .or_else(|| row.get("has_actionable_proposed_plan"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn thread_has_usage_limit_recovery(row: &Value) -> bool {
    row.get("usageLimitRecovery")
        .is_some_and(|recovery| !recovery.is_null())
}

fn subtree_ids(threads: &[ThreadRow], root: &str) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    let mut stack = vec![root.to_string()];
    while let Some(id) = stack.pop() {
        if !out.insert(id.clone()) {
            continue;
        }
        for child in threads.iter().filter(|t| t.parent_thread_id == id) {
            stack.push(child.id.clone());
        }
    }
    out
}

fn root_thread_id(threads: &[ThreadRow], id: &str) -> String {
    let mut current = id.to_string();
    for _ in 0..32 {
        let Some(thread) = threads.iter().find(|t| t.id == current) else {
            return current;
        };
        if thread.parent_thread_id.is_empty() {
            return current;
        }
        current = thread.parent_thread_id.clone();
    }
    current
}

fn parse_project_script_row(row: &Value) -> Option<ProjectScriptRow> {
    let id = row.get("id").and_then(Value::as_str)?.trim();
    let command = row.get("command").and_then(Value::as_str)?.trim();
    if id.is_empty() || command.is_empty() {
        return None;
    }
    let name = row
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(id)
        .to_string();
    let icon = row
        .get("icon")
        .and_then(Value::as_str)
        .filter(|icon| !icon.trim().is_empty())
        .unwrap_or("play")
        .to_string();
    Some(ProjectScriptRow {
        id: id.to_string(),
        name,
        command: command.to_string(),
        icon,
        run_on_worktree_create: row
            .get("runOnWorktreeCreate")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

pub fn parse_project_discovered_targets(payload: &Value) -> Vec<ProjectDiscoveredTargetRow> {
    let Some(targets) = payload.get("targets").and_then(Value::as_array) else {
        return Vec::new();
    };
    targets
        .iter()
        .filter_map(|target| {
            let cwd = target.get("cwd").and_then(Value::as_str)?.trim();
            if cwd.is_empty() {
                return None;
            }
            let relative_path = target
                .get("relativePath")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let package_name = target
                .get("packageName")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            let scripts = target
                .get("scripts")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(|row| {
                            let name = row.get("name").and_then(Value::as_str)?.trim();
                            let command = row.get("command").and_then(Value::as_str)?.trim();
                            if name.is_empty() || command.is_empty() {
                                return None;
                            }
                            Some(ProjectDiscoveredScriptRow {
                                name: name.to_string(),
                                command: command.to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(ProjectDiscoveredTargetRow {
                cwd: cwd.to_string(),
                relative_path,
                package_name,
                scripts,
            })
        })
        .collect()
}

fn project_workspace_roots_equal(left: &str, right: &str) -> bool {
    super::normalize_workspace_root_for_comparison(left)
        == super::normalize_workspace_root_for_comparison(right)
}

pub fn project_is_home_chat_container(
    project: &ProjectRow,
    home_dir: &str,
    chat_workspace_root: &str,
) -> bool {
    let home = home_dir.trim();
    let chat = chat_workspace_root.trim();
    if home.is_empty() && chat.is_empty() {
        return project.kind == "chat";
    }
    if home.is_empty() {
        return false;
    }
    let is_managed = !chat.is_empty()
        && project.kind == "chat"
        && super::workspace_root_within(&project.root, chat)
        && !project_workspace_roots_equal(&project.root, chat);
    let chat_container_root = if !chat.is_empty() { chat } else { home };
    let legacy_root = !chat_container_root.is_empty()
        && (project_workspace_roots_equal(&project.root, chat_container_root)
            || project_workspace_roots_equal(&project.root, home));
    let is_legacy = legacy_root
        && (project.kind == "chat"
            || project.remote_name == "Home"
            || project.name == "Home");
    is_managed || is_legacy
}

pub fn project_is_runnable_for_run(
    project: &ProjectRow,
    home_dir: &str,
    chat_workspace_root: &str,
) -> bool {
    project.kind == "project"
        && !project_is_home_chat_container(project, home_dir, chat_workspace_root)
}

pub fn select_primary_project_run_command(
    project: &ProjectRow,
    discovered_targets: &[ProjectDiscoveredTargetRow],
) -> Option<ProjectRunCommandTarget> {
    if let Some(saved) = project
        .scripts
        .iter()
        .find(|script| !script.run_on_worktree_create)
    {
        return Some(ProjectRunCommandTarget {
            source: "saved",
            command: saved.command.clone(),
            cwd: project.root.clone(),
        });
    }
    for script_name in ["dev", "start"] {
        for target in discovered_targets {
            if target.cwd.trim().is_empty() {
                continue;
            }
            let Some(script) = target
                .scripts
                .iter()
                .find(|script| script.name.trim() == script_name)
            else {
                continue;
            };
            if script.command.trim().is_empty() {
                continue;
            }
            return Some(ProjectRunCommandTarget {
                source: "discovered",
                command: script.command.clone(),
                cwd: target.cwd.clone(),
            });
        }
    }
    None
}

pub fn apply_project_discovered_targets(
    s: &mut ShellState,
    project_id: &str,
    targets: Vec<ProjectDiscoveredTargetRow>,
) {
    s.project_discovered_targets
        .insert(project_id.to_string(), targets);
    let Some(project) = s
        .projects
        .iter()
        .find(|project| project.id == project_id)
        .cloned()
    else {
        return;
    };
    s.project_discovery_requested
        .entry(project_id.to_string())
        .or_insert_with(|| project.root.trim().to_string());
    if s.project_run_dialog_project.as_deref() != Some(project_id) {
        return;
    }
    if !s.project_run_dialog_input.text.trim().is_empty() {
        return;
    }
    let discovered = s
        .project_discovered_targets
        .get(project_id)
        .cloned()
        .unwrap_or_default();
    if let Some(target) = select_primary_project_run_command(&project, &discovered) {
        s.project_run_dialog_input = rune::TextEdit::new(target.command);
        s.project_run_dialog_cwd = target.cwd;
    }
}

pub(crate) const PROJECT_DISCOVERY_STALE_AFTER: std::time::Duration =
    std::time::Duration::from_secs(30);
pub(crate) const PROJECT_DISCOVERY_RETRY_LIMIT: u32 = 3;

pub(crate) fn project_discovery_retry_delay(failures: u32) -> std::time::Duration {
    let exponent = failures.saturating_sub(1).min(5);
    let millis = 1_000u64.saturating_mul(1u64 << exponent);
    std::time::Duration::from_millis(millis.min(30_000))
}

pub fn project_discovery_cache_fresh(
    entry: &ProjectDiscoveryCacheEntry,
    now: std::time::Instant,
) -> bool {
    entry
        .fetched_at
        .is_some_and(|fetched_at| now.saturating_duration_since(fetched_at) < PROJECT_DISCOVERY_STALE_AFTER)
}

pub fn begin_project_discovery_request(
    s: &mut ShellState,
    cwd: &str,
    reset_retries: bool,
) {
    let entry = s.project_discovery_cache.entry(cwd.to_string()).or_default();
    entry.in_flight = true;
    entry.next_retry_at = None;
    entry.refetch_pending = false;
    if reset_retries {
        entry.failures = 0;
    }
}

pub fn record_project_discovery_success(
    s: &mut ShellState,
    cwd: &str,
    targets: Vec<ProjectDiscoveredTargetRow>,
    now: std::time::Instant,
) {
    let entry = s.project_discovery_cache.entry(cwd.to_string()).or_default();
    entry.targets = targets.clone();
    entry.fetched_at = Some(now);
    entry.failures = 0;
    entry.next_retry_at = None;
    entry.in_flight = false;
    let home_dir = s.home_dir.clone();
    let chat_workspace_root = s.chat_workspace_root.clone();
    let project_ids: Vec<String> = s
        .projects
        .iter()
        .filter(|project| {
            project_is_runnable_for_run(project, &home_dir, &chat_workspace_root)
                && project.root.trim() == cwd
        })
        .map(|project| project.id.clone())
        .collect();
    for project_id in project_ids {
        apply_project_discovered_targets(s, &project_id, targets.clone());
        s.project_discovery_requested
            .insert(project_id, cwd.to_string());
    }
}

pub fn record_project_discovery_failure(
    s: &mut ShellState,
    cwd: &str,
    now: std::time::Instant,
) {
    let entry = s.project_discovery_cache.entry(cwd.to_string()).or_default();
    entry.in_flight = false;
    entry.failures = entry.failures.saturating_add(1);
    entry.next_retry_at = if entry.failures <= PROJECT_DISCOVERY_RETRY_LIMIT {
        Some(now + project_discovery_retry_delay(entry.failures))
    } else {
        None
    };
}

pub fn invalidate_stale_project_discovery_on_focus(
    s: &mut ShellState,
    now: std::time::Instant,
) -> bool {
    let mut changed = false;
    for entry in s.project_discovery_cache.values_mut() {
        if entry.in_flight || entry.next_retry_at.is_some() {
            continue;
        }
        let stale = !project_discovery_cache_fresh(entry, now);
        if stale && !entry.refetch_pending {
            entry.refetch_pending = true;
            entry.failures = 0;
            changed = true;
        }
    }
    changed
}

pub fn invalidate_settled_turn_project_discovery_for_cwds(
    s: &mut ShellState,
    cwds: &[String],
) -> bool {
    let unique: std::collections::HashSet<&str> = cwds
        .iter()
        .map(|cwd| cwd.trim())
        .filter(|cwd| !cwd.is_empty())
        .collect();
    let mut changed = false;
    for cwd in unique {
        let Some(entry) = s.project_discovery_cache.get_mut(cwd) else {
            continue;
        };
        if !entry.refetch_pending {
            entry.refetch_pending = true;
            changed = true;
        }
    }
    changed
}

pub fn invalidate_settled_turn_project_discovery_for_threads(
    s: &mut ShellState,
    thread_ids: &[String],
) -> bool {
    let mut cwds: Vec<String> = Vec::new();
    let mut resolved_every_thread = true;
    for thread_id in thread_ids {
        match crate::commands::thread_workspace_cwd(s, thread_id) {
            Some(cwd) if !cwd.trim().is_empty() => cwds.push(cwd.trim().to_string()),
            _ => resolved_every_thread = false,
        }
    }
    if !resolved_every_thread {
        let mut changed = false;
        for entry in s.project_discovery_cache.values_mut() {
            if !entry.refetch_pending {
                entry.refetch_pending = true;
                changed = true;
            }
        }
        return changed;
    }
    invalidate_settled_turn_project_discovery_for_cwds(s, &cwds)
}

pub fn parse_dev_server_row(row: &Value) -> Option<DevServerRow> {
    let project_id = row.get("projectId").and_then(Value::as_str)?.trim();
    if project_id.is_empty() {
        return None;
    }
    Some(DevServerRow {
        project_id: project_id.to_string(),
        command: row.get("command").and_then(Value::as_str).unwrap_or("").to_string(),
        cwd: row.get("cwd").and_then(Value::as_str).unwrap_or("").to_string(),
        pid: row
            .get("pid")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(u32::MAX as u64) as u32,
        started_at: row.get("startedAt").and_then(Value::as_str).unwrap_or("").to_string(),
        status: row.get("status").and_then(Value::as_str).unwrap_or("").to_string(),
    })
}

pub fn upsert_dev_server_row(s: &mut ShellState, row: DevServerRow) {
    if let Some(existing) = s
        .dev_servers
        .iter_mut()
        .find(|existing| existing.project_id == row.project_id)
    {
        *existing = row;
    } else {
        s.dev_servers.push(row);
    }
}

pub fn apply_dev_server_snapshot(s: &mut ShellState, payload: &Value) {
    let Some(servers) = payload.get("servers").and_then(Value::as_array) else {
        return;
    };
    s.dev_servers = servers.iter().filter_map(parse_dev_server_row).collect();
}

pub fn apply_dev_server_event(s: &mut ShellState, event: &Value) {
    match event.get("type").and_then(Value::as_str) {
        Some("snapshot") => apply_dev_server_snapshot(s, event),
        Some("upserted") => {
            if let Some(row) = event.get("server").and_then(parse_dev_server_row) {
                upsert_dev_server_row(s, row);
            }
        }
        Some("removed") => {
            if let Some(project_id) = event.get("projectId").and_then(Value::as_str) {
                s.dev_servers.retain(|row| row.project_id != project_id);
            }
        }
        _ => {}
    }
}

fn local_server_address_url(host: &str, port: u32) -> Option<String> {
    if port == 0 || port > 65535 {
        return None;
    }
    let host = host.trim().trim_matches(['[', ']']);
    match host {
        "" | "*" | "0.0.0.0" | "::" => Some(format!("http://localhost:{port}")),
        _ if host.contains(':') => Some(format!("http://[{host}]:{port}")),
        _ => Some(format!("http://{host}:{port}")),
    }
}

fn url_port(raw: &str) -> Option<u32> {
    let without_scheme = raw.split("://").nth(1).unwrap_or(raw);
    let authority = without_scheme.split('/').next().unwrap_or(without_scheme);
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let port_text = host_port.rsplit(':').next()?;
    port_text
        .parse::<u32>()
        .ok()
        .filter(|port| *port > 0 && *port <= 65535)
}

fn parse_local_server_address_row(address: &Value) -> Option<LocalServerAddressRow> {
    let host = address
        .get("host")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let raw_port = address
        .get("port")
        .and_then(Value::as_u64)
        .filter(|port| *port > 0 && *port <= 65535)
        .unwrap_or(0) as u32;
    let family = address
        .get("family")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let explicit_url = address
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_string);
    let port = if raw_port > 0 {
        raw_port
    } else {
        explicit_url.as_deref().and_then(url_port).unwrap_or(0)
    };
    let url = explicit_url.or_else(|| local_server_address_url(&host, port));
    if host.is_empty() && port == 0 && url.is_none() {
        return None;
    }
    Some(LocalServerAddressRow {
        host,
        port,
        family,
        url,
    })
}

pub fn parse_local_server_row(row: &Value) -> Option<LocalServerRow> {
    let pid = row
        .get("pid")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(u32::MAX as u64) as u32;
    let id = row
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| pid.to_string());
    let command = row
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let display_name = row
        .get("displayName")
        .and_then(Value::as_str)
        .or_else(|| row.get("command").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let cwd = row
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
        .map(str::to_string);
    let addresses: Vec<LocalServerAddressRow> = row
        .get("addresses")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(parse_local_server_address_row)
                .collect()
        })
        .unwrap_or_default();
    let mut ports: Vec<u32> = row
        .get("ports")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_u64)
                .filter(|port| *port > 0 && *port <= 65535)
                .map(|port| port as u32)
                .collect()
        })
        .unwrap_or_default();
    if ports.is_empty() {
        ports = addresses
            .iter()
            .map(|address| address.port)
            .filter(|port| *port > 0)
            .collect();
        ports.sort_unstable();
        ports.dedup();
    }
    Some(LocalServerRow {
        id,
        pid,
        ppid: row
            .get("ppid")
            .and_then(Value::as_u64)
            .filter(|ppid| *ppid > 0)
            .map(|ppid| ppid.min(u32::MAX as u64) as u32),
        command,
        display_name,
        cwd,
        ports,
        addresses,
    })
}

pub fn apply_local_servers_snapshot(s: &mut ShellState, payload: &Value) {
    let Some(servers) = payload.get("servers").and_then(Value::as_array) else {
        return;
    };
    s.local_servers = servers.iter().filter_map(parse_local_server_row).collect();
}

pub fn apply_provider_rows_snapshot(s: &mut ShellState, snap: &Value) {
    s.provider_rows = snap
        .get("providers")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|r| {
                    let provider = r.get("provider").and_then(Value::as_str).unwrap_or("").to_string();
                    if provider.is_empty() {
                        return None;
                    }
                    Some(ProviderRow {
                        available: r["available"] == true && r["enabled"] != false,
                        voice_available: r["voiceTranscriptionAvailable"] == true,
                        display: r
                            .get("displayName")
                            .and_then(Value::as_str)
                            .unwrap_or(&provider)
                            .to_string(),
                        installed: r.get("installed").and_then(Value::as_bool).unwrap_or(false),
                        instance_id: r
                            .get("instanceId")
                            .and_then(Value::as_str)
                            .unwrap_or(&provider)
                            .to_string(),
                        installed_version: r
                            .get("version")
                            .and_then(Value::as_str)
                            .or_else(|| r.get("installedVersion").and_then(Value::as_str))
                            .unwrap_or("")
                            .to_string(),
                        latest_version: r
                            .pointer("/versionAdvisory/latestVersion")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        update_available: r
                            .pointer("/versionAdvisory/updateAvailable")
                            .and_then(Value::as_bool)
                            .unwrap_or_else(|| {
                                r.pointer("/versionAdvisory/status").and_then(Value::as_str)
                                    == Some("behind_latest")
                            }),
                        status: r.get("status").and_then(Value::as_str).unwrap_or("").to_string(),
                        auth_status: r.get("authStatus").and_then(Value::as_str).unwrap_or("").to_string(),
                        auth_label: r.get("authLabel").and_then(Value::as_str).unwrap_or("").to_string(),
                        message: r.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
                        provider,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    // upstream: keyed by the complete provider/version set so a dismissed
    // prompt never reappears until a genuinely new update set arrives.
    let updates: Vec<&ProviderRow> = s.provider_rows.iter().filter(|p| p.update_available).collect();
    if !updates.is_empty() {
        let mut key_parts: Vec<String> = updates
            .iter()
            .map(|p| format!("{}@{}", p.provider, p.latest_version))
            .collect();
        key_parts.sort();
        let notification_key = key_parts.join(",");
        if !s.seen_provider_toast_keys.contains(&notification_key)
            && !s.toasts.iter().any(|t| t.provider_actions)
            && std::env::var("SYNARA_NO_UPDATE_TOAST").is_err()
        {
            s.seen_provider_toast_keys.insert(notification_key);
            let n = updates.len();
            let first = updates[0].display.clone();
            let (title, body) = if n == 1 {
                (
                    format!("{first} update available"),
                    format!("{first} has a newer version available."),
                )
            } else {
                (
                    format!("{n} provider updates available"),
                    format!(
                        "{} and {} more provider{} have newer versions available.",
                        first,
                        n - 1,
                        if n == 2 { "" } else { "s" }
                    ),
                )
            };
            s.toasts.push(ToastRow { id: 900, title, body, provider_actions: true, ..Default::default() });
        }
    }
}

pub fn apply_snapshot(s: &mut ShellState, snap: &Value) {
    s.recovery.has_messages = snap["hasThreadMessages"].as_bool().unwrap_or_else(|| {
        snap["threads"].as_array().is_some_and(|threads| threads.iter().any(|thread| {
            thread["latestUserMessageAt"].is_string() || thread["latestReplyPreview"].is_string()
                || thread["messages"].as_array().is_some_and(|messages| !messages.is_empty())
        }))
    });
    let had_prior_threads = !s.threads.is_empty();
    let prior_thread_alerts: std::collections::HashMap<String, (bool, String)> = s
        .threads
        .iter()
        .map(|t| (t.id.clone(), (t.needs_you, t.turn_status.clone())))
        .collect();
    apply_provider_rows_snapshot(s, snap);

    s.projects = snap
        .get("projects")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|r| {
                    Some(ProjectRow {
                        sort_times: crate::workspace_sidebar::order::Times::from_row(r),
                        id: r.get("id")?.as_str()?.to_string(),
                        name: r
                            .get("title")
                            .or_else(|| r.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("Project")
                            .to_string(),
                        remote_name: r
                            .get("remoteName")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        root: r
                            .get("workspaceRoot")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        kind: r
                            .get("kind")
                            .and_then(Value::as_str)
                            .unwrap_or("project")
                            .to_string(),
                        pinned: r
                            .get("isPinned")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        space_id: r
                            .get("spaceId")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        default_model_selection: r
                            .get("defaultModelSelection")
                            .cloned()
                            .unwrap_or(Value::Null),
                        scripts: r
                            .get("scripts")
                            .and_then(Value::as_array)
                            .map(|scripts| {
                                scripts
                                    .iter()
                                    .filter_map(parse_project_script_row)
                                    .collect()
                            })
                            .unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    s.spaces = snap
        .get("spaces")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|r| {
                    Some((
                        r.get("id")?.as_str()?.to_string(),
                        r.get("title")
                            .or_else(|| r.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("Void")
                            .to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    if snap["spaces"].is_array() && s.active_space_id.as_ref()
        .is_some_and(|active| !s.spaces.iter().any(|(id, _)| id == active))
    {
        s.active_space_id = None;
    }
    s.threads = snap
        .get("threads")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|r| {
                    Some(ThreadRow {
                        id: r.get("id")?.as_str()?.to_string(),
                        title: r
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("Untitled")
                            .to_string(),
                        project_id: r
                            .get("projectId")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        preview: r
                            .get("latestReplyPreview")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        needs_you: r.get("hasPendingApprovals").and_then(Value::as_bool).unwrap_or(false)
                            || r.get("hasPendingUserInput").and_then(Value::as_bool).unwrap_or(false)
                            || thread_has_actionable_proposed_plan(r),
                        needs_reason: if r.get("hasPendingApprovals").and_then(Value::as_bool).unwrap_or(false) {
                            "approve a command".to_string()
                        } else if r.get("hasPendingUserInput").and_then(Value::as_bool).unwrap_or(false) {
                            "has a question".to_string()
                        } else if thread_has_actionable_proposed_plan(r) {
                            "plan ready".to_string()
                        } else {
                            String::new()
                        },
                        completed_ms: crate::thread_actions::timestamp(&r["latestTurn"]["completedAt"]),
                        reminder_ms: crate::thread_actions::timestamp(&r["snoozeReminderAt"]),
                        sort_times: crate::workspace_sidebar::order::Times::from_row(r),
                        snoozed_until: crate::thread_actions::timestamp(&r["snoozedUntil"])
                            .and_then(chrono::DateTime::from_timestamp_millis)
                            .map(|date| date.with_timezone(&chrono::Local)),
                        latest_turn_id: r["latestTurn"]["turnId"].as_str().map(str::to_owned),
                        turn_started: !r["latestTurn"]["startedAt"].is_null(),
                        live_tail: r["hasLiveTailWork"] == true,
                        session_updated: crate::thread_actions::timestamp(&r["session"]["updatedAt"]),
                        session_error: r["session"]["lastError"].as_str().map(str::to_owned),
                        turn_status: r.get("latestTurn")
                            .and_then(|t| t.get("status").or_else(|| t.get("state")))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        session_status: r.get("session")
                            .and_then(|se| se.get("status"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        has_pending_approval: r.get("hasPendingApprovals").and_then(Value::as_bool).unwrap_or(false),
                        has_pending_user_input: r.get("hasPendingUserInput").and_then(Value::as_bool).unwrap_or(false),
                        has_claude_cache_review: r.get("claudeCacheReview").map(|value| !value.is_null()).unwrap_or(false),
                        claude_cache_review: r.get("claudeCacheReview").cloned().unwrap_or(Value::Null),
                        has_usage_limit_recovery: thread_has_usage_limit_recovery(r),
                        has_actionable_proposed_plan: thread_has_actionable_proposed_plan(r),
                        has_thread_error: r.get("error").map(|value| !value.is_null()).unwrap_or(false),
                        provider: r.get("session")
                            .and_then(|se| se.get("providerName").or_else(|| se.get("provider_name")))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        pinned: r.get("isPinned").and_then(Value::as_bool).unwrap_or(false),
                        has_worktree: r.get("worktreePath").or_else(|| r.get("associatedWorktreePath")).and_then(Value::as_str).map(|v| !v.is_empty()).unwrap_or(false),
                        has_fork: r.get("forkSourceThreadId").and_then(Value::as_str).map(|v| !v.is_empty()).unwrap_or(false),
                        has_handoff: r.get("handoff").map(|v| !v.is_null()).unwrap_or(false),
                        has_pr: r.get("pullRequests").and_then(Value::as_array).map(|a| !a.is_empty()).unwrap_or(false)
                            || r.get("lastKnownPr").map(|v| !v.is_null()).unwrap_or(false),
                        sidechat_source_thread_id: r.get("sidechatSourceThreadId").and_then(Value::as_str).unwrap_or("").to_string(),
                        sidechat_expired_at: r.get("sidechatExpiredAt").and_then(Value::as_str).unwrap_or("").to_string(),
                        archived_at: r.get("archivedAt").and_then(Value::as_str).unwrap_or("").to_string(),
                        deleted_at: r.get("deletedAt").and_then(Value::as_str).unwrap_or("").to_string(),
                        created_at: r.get("createdAt").and_then(Value::as_str).unwrap_or("").to_string(),
                        updated_at: r.get("updatedAt").and_then(Value::as_str).unwrap_or("").to_string(),
                        parent_thread_id: r.get("parentThreadId").and_then(Value::as_str).unwrap_or("").to_string(),
                        subagent_agent_id: r.get("subagentAgentId").and_then(Value::as_str).unwrap_or("").to_string(),
                        env_mode: r.get("envMode").and_then(Value::as_str).unwrap_or("local").to_string(),
                        interaction_mode: r.get("interactionMode").and_then(Value::as_str).unwrap_or("default").to_string(),
                        branch: r.get("branch").and_then(Value::as_str).unwrap_or("").to_string(),
                        worktree_path: r.get("worktreePath").and_then(Value::as_str).unwrap_or("").to_string(),
                        working_directory: r.get("workingDirectory").and_then(Value::as_str).unwrap_or("").to_string(),
                        associated_worktree_path: r.get("associatedWorktreePath").and_then(Value::as_str).unwrap_or("").to_string(),
                        associated_worktree_branch: r.get("associatedWorktreeBranch").and_then(Value::as_str).unwrap_or("").to_string(),
                        associated_worktree_ref: r.get("associatedWorktreeRef").and_then(Value::as_str).unwrap_or("").to_string(),
                        model_selection: r.get("modelSelection").cloned().unwrap_or(Value::Null),
                        runtime_mode: r.get("runtimeMode").and_then(Value::as_str).unwrap_or("approval-required").to_string(),
                        time_display: {
                            let iso = r.get("latestTurn")
                                .and_then(|t| t.get("completedAt").or_else(|| t.get("startedAt")))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if iso.is_empty() { String::new() } else { crate::commands::relative_time_pub(iso) }
                        },
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    if snap["threads"].is_array() {
        let open: std::collections::HashSet<_> = s.threads.iter()
            .filter(|t| crate::workspace_sidebar::thread_sidebar_visible(t))
            .map(|t| t.id.as_str()).collect();
        let count = s.thread_tabs.len();
        s.thread_tabs.retain(|id| open.contains(id.as_str()));
        let mut changed = count != s.thread_tabs.len();
        if let Some(t) = s.threads.iter().find(|t| {
            Some(&t.id) == s.selected_thread.as_ref() && s.surface == "chat" &&
                prior_thread_alerts.get(&t.id).is_some_and(|(_, status)| turn_active(status))
        }) {
            if let Some(completed) = t.completed_ms {
                s.thread_visits.insert(t.id.clone(), completed);
                changed = true;
            }
        }
        if changed { crate::preferences::save_navigation(s); }
    }
    s.threads_hydrated = true;
    #[cfg(target_os = "macos")]
    { s.island.dirty = true; }

    let desktop_enabled = s
        .settings_toggles
        .get("notif-desktop")
        .copied()
        .unwrap_or(true);
    if had_prior_threads && desktop_enabled && !crate::notifications::window_in_foreground(s.window_focused) {
        let wait_subagents = s
            .settings_toggles
            .get("notif-subagents")
            .copied()
            .unwrap_or(true);
        let mut notified_roots = std::collections::HashSet::new();
        let mut sent = 0usize;
        for t in &s.threads {
            if sent >= 3 || t.snoozed_until.is_some() || !t.archived_at.is_empty() || !t.deleted_at.is_empty() {
                continue;
            }
            let Some((prior_needs, prior_status)) = prior_thread_alerts.get(&t.id) else {
                continue;
            };
            if !*prior_needs && t.needs_you {
                let reason = if t.needs_reason.is_empty() { "needs input".to_string() } else { t.needs_reason.clone() };
                crate::notifications::desktop_notify(
                    "Synara needs you",
                    &format!("{}: {}", t.title, reason),
                );
                sent += 1;
                continue;
            }
            if !turn_terminal(&t.turn_status) || *prior_status == t.turn_status {
                continue;
            }
            if !turn_active(prior_status) && !prior_status.is_empty() && !turn_terminal(prior_status) {
                continue;
            }
            if wait_subagents {
                let root_id = root_thread_id(&s.threads, &t.id);
                if notified_roots.contains(&root_id) {
                    continue;
                }
                let ids = subtree_ids(&s.threads, &root_id);
                let any_active = s.threads.iter().any(|candidate| {
                    ids.contains(&candidate.id) && turn_active(&candidate.turn_status)
                });
                if any_active {
                    continue;
                }
                notified_roots.insert(root_id.clone());
                let title = s
                    .threads
                    .iter()
                    .find(|candidate| candidate.id == root_id)
                    .map(|candidate| candidate.title.as_str())
                    .unwrap_or(t.title.as_str());
                crate::notifications::desktop_notify(
                    if t.turn_status == "completed" { "Synara task finished" } else { "Synara task stopped" },
                    title,
                );
                sent += 1;
            } else {
                crate::notifications::desktop_notify(
                    if t.turn_status == "completed" { "Synara task finished" } else { "Synara task stopped" },
                    &t.title,
                );
                sent += 1;
            }
        }
    }
}
