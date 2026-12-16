//! Managed chat, Studio, and hub workspace scaffolding. Instruction files are
//! written only when missing and are best-effort; directory creation is the
//! fallible part callers surface through the dispatch RPC.

use std::path::Path;

use crate::todo::WsErr;

const CHAT_WORKSPACE_SUBDIRECTORIES: &[&str] = &["work", "outputs"];
const STUDIO_WORKSPACE_SUBDIRECTORIES: &[&str] = &[
    "Inbox",
    "Context",
    "Logs",
    "Skills",
    "tmp",
    "Outbox/Content",
    "Outbox/Daily",
    "Outbox/Images",
    "Outbox/Notion",
    "Outbox/TikTok",
    "Outbox/YouTube",
];

const STUDIO_WORKSPACE_INSTRUCTIONS: &str = r#"# Studio Workspace

This folder is the shared workspace for Synara Studio chats. Keep it organized so the
app can attribute and surface what you produce.

## Where files go

- `Outbox/<Category>/` — every final deliverable: documents, PDFs, images, exports,
  anything the user asked you to produce. Use an existing category (Content, Daily,
  Images, Notion, TikTok, YouTube) or create a new one that fits.
- `tmp/` — scratch space: helper scripts, intermediate artifacts, downloads you only
  need while working. Anything here may be cleaned up at any time.
- `Inbox/` — files the user drops in for you to process. Read from here; do not write.
- `Context/` — reference material and background docs. Read-only unless asked.
- `Logs/` and `Skills/` — managed by Synara; leave them alone.

## Rules

- Never leave a deliverable in `tmp/` or loose in this root: move the finished file
  into `Outbox/<Category>/` as the last step of your work.
- Prefer descriptive, dated file names, e.g. `2026-07-08_customer_report.pdf`.
"#;

const GROUP_WORKSPACE_INSTRUCTIONS: &str = r#"# Hub workspace

This folder is the coordinator's scratch space for this Synara Hub.

The hub's instructions live in Synara Hub settings (Memory → Instructions).
Do not treat this folder as the source of those instructions.

Keep working files here. Do not create Studio-style Inbox/Context/Logs/Skills/Outbox
directories — those belong to Studio, not Hubs.
"#;

const INSTRUCTION_FILE_NAMES: &[&str] = &["AGENTS.md", "CLAUDE.md"];

fn err(message: impl Into<String>) -> WsErr {
    WsErr(message.into(), None)
}

fn prepare_workspace_subdirectories(workspace_root: &str, dirnames: &[&str]) -> Result<(), WsErr> {
    for dirname in dirnames {
        let child = Path::new(workspace_root).join(dirname);
        std::fs::create_dir_all(&child).map_err(|_| {
            err(format!(
                "Failed to create workspace directory: {}",
                child.to_string_lossy()
            ))
        })?;
    }
    Ok(())
}

fn ensure_instruction_files(workspace_root: &str, contents: &str) {
    for file_name in INSTRUCTION_FILE_NAMES {
        let path = Path::new(workspace_root).join(file_name);
        if !path.exists() {
            let _ = std::fs::write(path, contents);
        }
    }
}

pub(crate) fn prepare_chat_workspace_root(workspace_root: &str) -> Result<(), WsErr> {
    prepare_workspace_subdirectories(workspace_root, CHAT_WORKSPACE_SUBDIRECTORIES)
}

pub(crate) fn prepare_studio_workspace_root(workspace_root: &str) -> Result<(), WsErr> {
    prepare_workspace_subdirectories(workspace_root, STUDIO_WORKSPACE_SUBDIRECTORIES)?;
    ensure_instruction_files(workspace_root, STUDIO_WORKSPACE_INSTRUCTIONS);
    Ok(())
}

pub(crate) fn prepare_group_workspace_root(workspace_root: &str) -> Result<(), WsErr> {
    std::fs::create_dir_all(workspace_root)
        .map_err(|_| err(format!("Failed to create hub workspace: {workspace_root}")))?;
    ensure_instruction_files(workspace_root, GROUP_WORKSPACE_INSTRUCTIONS);
    Ok(())
}

/// Upstream retries the idempotent mkdir effect with exponential backoff
/// starting at 100ms and bounded to two recurrence steps.
pub(crate) fn with_workspace_prepare_retry(
    operation: impl Fn() -> Result<(), WsErr>,
) -> Result<(), WsErr> {
    let mut error = operation();
    for attempt in 0..2 {
        if error.is_ok() {
            return error;
        }
        std::thread::sleep(std::time::Duration::from_millis(100 << attempt));
        error = operation();
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_scaffold_writes_expected_layout_without_clobbering_instructions() {
        let root = std::env::temp_dir().join(format!(
            "synara-workspace-scaffold-{}",
            crate::os_random::uuid_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let agents = root.join("AGENTS.md");
        std::fs::write(&agents, "custom instructions").unwrap();

        prepare_chat_workspace_root(&root.to_string_lossy()).unwrap();
        assert!(root.join("work").is_dir());
        assert!(root.join("outputs").is_dir());

        prepare_studio_workspace_root(&root.to_string_lossy()).unwrap();
        for dir in [
            "Inbox",
            "Context",
            "Logs",
            "Skills",
            "tmp",
            "Outbox/Content",
            "Outbox/Daily",
            "Outbox/Images",
            "Outbox/Notion",
            "Outbox/TikTok",
            "Outbox/YouTube",
        ] {
            assert!(root.join(dir).is_dir(), "{dir}");
        }
        assert_eq!(
            std::fs::read_to_string(&agents).unwrap(),
            "custom instructions"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("CLAUDE.md")).unwrap(),
            STUDIO_WORKSPACE_INSTRUCTIONS
        );

        prepare_group_workspace_root(&root.to_string_lossy()).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("CLAUDE.md")).unwrap(),
            STUDIO_WORKSPACE_INSTRUCTIONS,
            "existing instruction files must not be clobbered"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
