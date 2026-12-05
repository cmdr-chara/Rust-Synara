//! Extraction of `synara-visual` embed fences from assistant markdown.
//!
//! An agent places a visual in its reply by writing a fenced block on its own
//! lines:
//!
//! ```synara-visual
//! vis_0123456789abcdef0123456789abcdef
//! ```
//!
//! The fence leaves the markdown and renders as a native visual element at
//! that position, the same way mermaid diagrams do. The body is exactly one
//! visual id matching ^vis_[0-9a-f]{32}$; anything else stays markdown.

/// Fetch state of one inline visual's source in the transcript.
pub enum VisualFetch {
    Loading,
    Loaded(String),
    Failed,
}

/// Split markdown into segments. `(true, id)` is a visual embed carrying the
/// visual id; `(false, text)` is markdown. Same shape as
/// `mermaid::split_mermaid_blocks` so call sites can compose the two.
pub fn split_visual_blocks(markdown: &str) -> Vec<(bool, String)> {
    let mut out: Vec<(bool, String)> = Vec::new();
    let mut buf = String::new();
    let mut in_visual = false;
    let mut fence_buf = String::new();
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        if !in_visual && (trimmed.starts_with("```synara-visual") || trimmed.starts_with("````synara-visual")) {
            if !buf.trim().is_empty() {
                out.push((false, std::mem::take(&mut buf)));
            }
            buf.clear();
            in_visual = true;
            fence_buf.clear();
            continue;
        }
        if in_visual && trimmed.starts_with("```") {
            in_visual = false;
            let id = fence_buf.trim();
            if is_visual_id(id) {
                out.push((true, id.to_string()));
            } else {
                // Not a visual id: the fence was ordinary code or prose —
                // hand it back to the markdown verbatim.
                buf.push_str("```synara-visual\n");
                buf.push_str(&fence_buf);
                buf.push_str("```\n");
            }
            fence_buf.clear();
            continue;
        }
        if in_visual {
            fence_buf.push_str(line);
            fence_buf.push('\n');
        } else {
            buf.push_str(line);
            buf.push('\n');
        }
    }
    if in_visual {
        // Unterminated fence: treat as plain markdown.
        buf.push_str("```synara-visual\n");
        buf.push_str(&fence_buf);
    }
    if !buf.trim().is_empty() {
        out.push((false, buf));
    }
    if out.is_empty() {
        out.push((false, markdown.to_string()));
    }
    out
}

pub fn is_visual_id(s: &str) -> bool {
    s.len() == 36
        && s.starts_with("vis_")
        && s[4..]
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_a_visual_fence() {
        let md = "before\n\n```synara-visual\nvis_0123456789abcdef0123456789abcdef\n```\n\nafter\n";
        let segs = split_visual_blocks(md);
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[0], (false, "before\n\n".to_string()));
        assert_eq!(segs[1], (true, "vis_0123456789abcdef0123456789abcdef".to_string()));
        assert!(segs[2].1.contains("after"));
    }

    #[test]
    fn no_fence_is_one_markdown_segment() {
        let segs = split_visual_blocks("plain text\n");
        assert_eq!(segs.len(), 1);
        assert!(!segs[0].0);
    }

    #[test]
    fn invalid_id_stays_markdown() {
        let md = "```synara-visual\nnot-an-id\n```\n";
        let segs = split_visual_blocks(md);
        assert_eq!(segs.len(), 1);
        assert!(!segs[0].0);
        assert!(segs[0].1.contains("not-an-id"));
    }

    #[test]
    fn unterminated_fence_stays_markdown() {
        let segs = split_visual_blocks("```synara-visual\nvis_0123456789abcdef0123456789abcdef\n");
        assert_eq!(segs.len(), 1);
        assert!(!segs[0].0);
    }

    #[test]
    fn visual_id_validation() {
        assert!(is_visual_id("vis_0123456789abcdef0123456789abcdef"));
        assert!(!is_visual_id("vis_0123456789ABCDEF0123456789abcdef"));
        assert!(!is_visual_id("vis_short"));
        assert!(!is_visual_id("vis_0123456789abcdef0123456789abcdef00"));
    }

    #[test]
    fn multiple_visuals_keep_order() {
        let md = "a\n```synara-visual\nvis_0123456789abcdef0123456789abcdef\n```\nb\n```synara-visual\nvis_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n```\nc\n";
        let segs = split_visual_blocks(md);
        let visuals: Vec<_> = segs.iter().filter(|s| s.0).collect();
        assert_eq!(visuals.len(), 2);
        assert!(visuals[0].1.ends_with("abcdef"));
        assert!(visuals[1].1.ends_with("aaaa"));
    }
}
