# Rune shell end-to-end tests

Desktop e2e suite for the native Rune shell, driven over the macOS
accessibility tree with [e2e](https://e2e.com) (`@e2e-dev/desktop`).

## Run

```bash
(cd ../shell && cargo build) && (cd ../app && cargo build)  # build shell + backend once
npm install            # once
npm run prepare-app    # builds SynaraShell.app with the fresh binaries
npx e2e run            # whole suite
npx e2e run tests/gpui-boot.e2e.ts:14 --retries 0   # one test while iterating
```

The suite shares an isolated home (`.runtime/home`) and a loopback port chosen
by `prepare-app`, with onboarding
and the tour marked as seen. Each test launches and quits the app.
`tests/helpers.ts` kills orphaned backends so the
one-time bootstrap credential never goes stale between runs.

## What the suite covers

- `gpui-boot.e2e.ts` — rail navigation, home panels + composer, every surface
  opening in sequence, chats expand/collapse
- `gpui-surfaces.e2e.ts` — project and thread search, Code review, Inbox
  sign-in, the local Design canvas, Tasks and Automations
- `gpui-interactions.e2e.ts` — composer input, sidebar toggle, Help and
  Settings, environment panel, browser dock and chats roundtrip

Failures drop the full accessibility tree and a screenshot into
`.e2e/results/<test>/`, which is the fastest way to find missing
accessible names or dead controls in the shell.

## Notes for agents

- Read `.agents/skills/e2e/SKILL.md` at the repository root before writing
  or debugging tests.
- The desktop engine launches its own copy of the app; a shell you started
  yourself is invisible to it. Environment reaches the app only through the
  wrapper in `scripts/prepare-app.sh` — edit it there, not in your shell.
- For destinations in the More menu, use `openFromMore` in `tests/helpers.ts`.
