//! Typography scale mirroring the upstream Electron reference.
//!
//! Upstream (`apps/web/src/lib/appTypography.ts` + `useAppTypography.ts`) derives every UI font
//! size multiplicatively from one user preference, `chatFontSizePx` (default
//! `DEFAULT_CHAT_FONT_SIZE_PX = 13`): ui 1.0x, ui-lg 1.08x, ui-sm 0.92x, ui-xs/meta 0.84x,
//! ui-2xs 0.76x, ui-timestamp/chat-meta 0.72x, chat-tiny 0.66x, chat-code 0.95x, each rounded
//! like `clampTypographyPx`. Measured UI line height is 1.5x the size (13px -> 19.5px,
//! 12px -> 18px). Nothing in the reference UI is a hardcoded fixed size except dialog titles
//! and large headings, so the `type_` tokens below shadow Rune's fixed design tokens with the
//! values the scale yields at the default base.
//!
//! `type_::LABEL` is 13px/400 (not 12/500): runtime measurement of the reference shows rows,
//! toggles, chips and captions at `text-ui` 13px w400 lh19.5; weight 500 appears only on rare
//! emphasized buttons.

pub mod type_ {
    use rune::TextStyle;

    /// text-ui: base body copy, rows, toggles, chips. 13px w400, lh 1.5x.
    pub const BODY: TextStyle = TextStyle::new(13.0, 400.0).lh(19.5);
    /// Same as BODY: measured reference rows/labels are text-ui 13px w400.
    pub const LABEL: TextStyle = TextStyle::new(13.0, 400.0).lh(19.5);
    /// Emphasized interactive text (upstream Sign in / Review updates measure 13px w500).
    pub const LABEL_MEDIUM: TextStyle = TextStyle::new(13.0, 500.0).lh(19.5);
    /// Section headers: nearest upstream slot is text-ui-xs (13 x 0.84 = 11px), semibold.
    pub const SECTION: TextStyle = TextStyle::new(11.0, 600.0).lh(16.5);
    /// Small panel titles (upstream text-ui-lg = 13 x 1.08 = 14px), semibold.
    pub const TITLE: TextStyle = TextStyle::new(13.0, 600.0).lh(19.5);
    /// Monospace caption, text-ui-sm size (13 x 0.92 = 12px).
    pub const MONO_CAPTION: TextStyle = TextStyle::new(12.0, 500.0);

    /// text-ui-sm (12px w400, lh 18): secondary text.
    pub const UI_SM: TextStyle = TextStyle::new(12.0, 400.0).lh(18.0);
    /// text-ui-xs (11px w400): captions.
    pub const UI_XS: TextStyle = TextStyle::new(11.0, 400.0).lh(16.5);
    /// text-ui-2xs (10px): smallest UI text.
    pub const UI_2XS: TextStyle = TextStyle::new(10.0, 400.0).lh(15.0);
    /// text-ui-meta (11px): metadata lines.
    pub const UI_META: TextStyle = TextStyle::new(11.0, 400.0).lh(16.5);
    /// text-ui-timestamp (9px): timestamps.
    pub const UI_TIMESTAMP: TextStyle = TextStyle::new(9.0, 400.0).lh(13.5);
    /// text-chat (13px): transcript body.
    pub const CHAT: TextStyle = TextStyle::new(13.0, 400.0).lh(19.5);
    /// text-chat-code (12px): transcript code.
    pub const CHAT_CODE: TextStyle = TextStyle::new(12.0, 400.0).lh(18.0);
    /// text-chat-meta (9px): transcript metadata.
    pub const CHAT_META: TextStyle = TextStyle::new(9.0, 400.0).lh(13.5);
    /// text-chat-tiny (9px): smallest transcript text.
    pub const CHAT_TINY: TextStyle = TextStyle::new(9.0, 400.0).lh(13.5);
}
