# Handoff: viewer workbench redesign

You are picking up the Marksheet browser viewer redesign on branch
`claude/mark-sheet-viewer-ui-73e59f`. Read [AGENTS.md](../AGENTS.md),
[CONTRIBUTING.md](../CONTRIBUTING.md), and [README.md](README.md) first. The
viewer is a TypeScript/DOM shell over the `marksheet-worker@1` Wasm protocol;
it must never become a second spreadsheet engine or parse `.ms` source itself.

## What was done

Commit `a6b5aa9` replaced the viewer's dark, form-heavy shell with the
"Workbench" design the maintainer chose from three clickable mockups (an
Excel-like ribbon design, a calm document-like design, and an IDE-like one).
The approved variant is the IDE-like design, with three changes the
maintainer asked for: no document tabs, the library drawer from the
Excel-like design without file-type icons, and its command row as a toolbar
that hides easily.

- `src/app.ts`: new `renderShell()` layout; rail and side panel (Library,
  Names & styles, Problems); top bar with breadcrumbs, Save, Grid/Split/Source
  switch, toolbar toggle, full view; collapsible toolbar holding the
  pre-existing style/name/width/height/pan controls; formula bar with
  cell-kind badge; resizable source pane with line gutter and highlighted
  line; range selection with Average/Count/Sum; sheet-qualified navigation;
  command palette; drag-and-drop open; keyboard shortcuts.
- `src/library.ts`: recent-workbook store (IndexedDB in the app, in-memory in
  tests), deduplication by file handle or name, 25-entry cap, date grouping.
- `src/preferences.ts`: theme, layout, panel, toolbar, and source width in
  `localStorage`, with field-by-field validation.
- `src/presentation.ts`: `contrastingTextColor` keeps authored fills exact but
  legible under dark themes.
- `src/styles.css`: rewritten; four themes (light default, dark, solar, nord)
  as CSS custom properties on `:root[data-theme]`.
- `index.html`: applies the saved theme before first paint.
- Tests: `tests/library.test.ts`, `tests/preferences.test.ts`, new cases in
  `tests/app.browser.test.ts` and `tests/presentation.test.ts`.
- `README.md`: documents the layout, shortcuts, library, and themes.

Every element ID the app logic and existing tests use (`#name-box`,
`#formula-input`, `#apply-style`, `#diagnostic-list`, `#status`, and so on)
was deliberately kept. Keep it that way unless you update the tests with it.

## Verified

- `npx vitest run`: 191 tests pass.
- `npx tsc --noEmit`, `npx vite build`, and `bash scripts/check-build.sh` pass.
- `node scripts/smoke-wasm.mjs` passes (budget B4 1648 → 1545).
- A scripted headless-Chromium run against the built app and real Wasm passed
  the README manual proof (`tax_rate` 0.25 → `summary!B4` = $1,545.00), drag
  and Shift selection with the summary, all three layouts, toolbar hide,
  divider drag, panel collapse, full view and Esc, palette navigation, all
  four themes, persistence across reload, reopening from the library, no
  horizontal overflow at 390 px, and no console errors.

## Not verified — do these first

1. **Full build from Rust.** The machine had no Rust toolchain, so
   `npm run build` (which runs `scripts/prepare-wasm.sh`) never ran. The
   checks above used a Wasm build staged in the main checkout on 2026-08-29,
   after the last engine change on this branch. On a machine with Rust 1.85+,
   the `wasm32-unknown-unknown` target, and `wasm-bindgen-cli` 0.2.127, run
   from `viewer/`:

   ```sh
   npm ci
   npm test
   npm run smoke:wasm
   npm run build
   ```

2. **Linked files in a real browser.** Headless runs exercised only the
   saved-copy path. In desktop Chrome or Edge: open `examples/budget.ms`
   through the picker, edit, Save, reload, reopen it from the library, and
   confirm the permission prompt appears and Save still writes in place.
   Then move or delete the file and confirm reopening falls back to the saved
   copy with a warning. Also check the README's external-change
   no-write proof still holds.
3. **Visual review.** No one has looked at the implemented UI by eye yet
   (screenshots could not be viewed during the session). Check each theme,
   the empty state, a view-only workbook with diagnostics, and a narrow
   window. Firefox and Safari have no File System Access API; confirm the
   library and Save-as-download path there.

## Then

- Open a pull request to `main`. Per CONTRIBUTING.md, disclose the AI agents
  used: the implementation was written by Claude Opus 5.5
  (`claude-opus-5-5`) in Claude Code; confirm the effort level with the
  maintainer, since it was not recorded in the session. No oppositional review
  has been performed yet; either run one and disclose its model and effort
  level, or state that none was done.
- Possible follow-ups, only if the maintainer wants them:
  - make the left side panel resizable like the source pane;
  - `app.ts` grew to roughly 1,700 lines, so consider moving the library UI,
    palette, and source-pane code into their own modules;
  - the snapshot exposes only `style_count`, so "Styles in view" lists style
    IDs found in the visible region; a full style list would need a binding
    change (a protocol change, so follow SPEC and IMPLEMENTATION);
  - the selection summary prints up to six decimal places; formatting it with
    the cells' number formats may read better.

## Ground rules

- Keep the viewer a client of the worker protocol; do not parse source.
- Do not commit generated `public/marksheet-wasm/` or `dist/` output.
- Keep changes focused, add tests for behavior changes, and update
  `viewer/README.md` when user-visible behavior changes.
