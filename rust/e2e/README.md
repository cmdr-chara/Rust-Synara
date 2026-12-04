# GPUI shell end-to-end tests

Desktop e2e suite for the native GPUI shell, driven over the macOS
accessibility tree with [e2e](https://e2e.com) (`@e2e-dev/desktop`).

## Run

```bash
(cd ../shell && cargo build) && (cd ../app && cargo build)  # build shell + backend once
npm install            # once
npm run prepare-app    # builds SynaraShell.app with the fresh binaries
npx e2e run            # whole suite
npx e2e run tests/gpui-boot.e2e.ts:14 --retries 0   # one test while iterating
```

Each test launches the app on an isolated home (`.runtime/home`, port 8100)
and quits it afterwards; `tests/helpers.ts` kills orphaned backends so the
one-time bootstrap credential never goes stale between runs.

## What the suite covers

- `gpui-boot.e2e.ts` — rail navigation, home panels + composer, every surface
  opening in sequence, chats expand/collapse
- `gpui-surfaces.e2e.ts` — Mind/Code review/Projects search inputs, inbox
  sign-in state, Studio/Tasks/Automations opening cleanly
- `gpui-interactions.e2e.ts` — composer input, sidebar toggle behavior,
  git-actions control labeling, chats roundtrip

Failures drop the full accessibility tree and a screenshot into
`.e2e/results/<test>/`, which is the fastest way to find missing
`aria_label`s or dead controls in the shell.

## Notes for agents

- Read `.agents/skills/e2e/SKILL.md` at the repository root before writing
  or debugging tests.
- The desktop engine launches its own copy of the app; a shell you started
  yourself is invisible to it. Environment reaches the app only through the
  wrapper in `scripts/prepare-app.sh` — edit it there, not in your shell.
- gpui-component dropdown buttons do not expose an accessibility press
  action; assert their presence and labels instead of tapping them.
