# Marksheet for Zed

This extension registers `.ms` as Marksheet and starts `marksheet lsp` for live
parser, structure, formula, reference, and extension diagnostics. Install the
Marksheet CLI on `PATH` before enabling the extension.

For local development, build the CLI, open Zed's Extensions page, choose
**Install Dev Extension**, and select this directory. The extension itself is
compiled to WebAssembly by Zed; the language server is the installed native
CLI, following Zed's external-language-server model.

CSV and Markdown extensions are not globally claimed because most such files
are not workbooks. To validate a bare `.csv` or Markdown-table `.md` document,
choose **Marksheet** from Zed's language selector for that buffer. Source-form
selection still comes from the bytes, never the filename.

The language does not register a line-comment prefix. `#` starts comments only
in rich marked workbooks; it remains data in implicit CSV, aligned-grid, and
Markdown-table sources, so a universal editor comment action would be unsafe.

The language supplies two tasks:

- **Marksheet: Validate workbook** runs the same validator as the LSP.
- **Marksheet: Preview implicit grid** renders calculated `sheet1!A1:L30` in
  the terminal for CSV, aligned-grid, and Markdown-table workbooks.

The LSP currently provides diagnostics only. It uses full-document changes and
the standard `initialize`/`shutdown`/`exit` lifecycle; hover, completion,
navigation, formatting, code actions, and incremental synchronization are not
implemented. The preview task is read-only and only targets the implicit
`sheet1` form, so use the browser viewer for richer multi-sheet workbook
inspection.

Zed extensions currently expose languages, language servers, tasks, themes,
debuggers, and related facilities, but not a custom editor/webview surface.
Consequently the first Zed preview is terminal-based; the browser viewer
remains the richer visual preview until Zed exposes an appropriate UI API.

Publishing requires moving or mirroring this directory to its own public
extension repository and opening the separate registry pull request required
by Zed. Those external release actions are intentionally not performed by this
checkout.
