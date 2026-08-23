# Marksheet for Visual Studio Code

This dependency-free desktop extension keeps VS Code thin: the installed
`marksheet` CLI remains the only parser, validator, formula engine, and source
of workbook semantics.

It provides:

- Marksheet language registration and lightweight syntax highlighting for
  `.ms` files;
- live diagnostics for open Marksheet-mode workbooks, including unsaved
  changes; and
- a bounded, calculated grid preview for the first sheet.

Install the Marksheet CLI so `marksheet` is on `PATH`, or set
`marksheet.executablePath`. In an Extension Development Host, run `npm test`
from this directory, press F5, then open a workbook. Use **Marksheet: Validate
Workbook** or **Marksheet: Open Grid Preview** from the command palette.

The extension deliberately does not claim the global CSV or Markdown language
associations or validate every document using them. Those formats retain their
normal editor modes; run **Marksheet: Validate Workbook** or **Marksheet: Open
Grid Preview** explicitly, or switch that document to Marksheet language mode
to opt into live diagnostics.
The preview is read-only and bounded by the configured row and column counts;
ordinary editing stays in the source document.

Validation writes the current buffer, including unsaved changes, to a private
temporary snapshot and invokes `marksheet check --format json`. The extension
maps the returned UTF-8 byte spans into VS Code positions and discards stale
results when the document changes or closes. **Marksheet: Open Grid Preview**
uses `inspect` and `calc` on another private snapshot and renders the first
sheet in a script-disabled webview; it does not write the workbook.

This extension is intentionally not an LSP client yet, so hover, completion,
navigation, formatting, code actions, and semantic highlighting are not
provided.

Marketplace packaging and publication are separate release actions and are
not performed from this repository checkout.
