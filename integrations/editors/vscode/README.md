# Marksheet for Visual Studio Code

This dependency-free desktop extension keeps VS Code thin: the installed
`marksheet` CLI remains the only parser, validator, formula engine, and source
of workbook semantics.

It provides:

- Marksheet language registration and lightweight syntax highlighting for
  `.ms` files;
- live diagnostics for open `.ms`, `.csv`, and `.md` workbooks, including
  unsaved changes; and
- a bounded, calculated grid preview for the first sheet.

Install the Marksheet CLI so `marksheet` is on `PATH`, or set
`marksheet.executablePath`. In an Extension Development Host, run `npm test`
from this directory, press F5, then open a workbook. Use **Marksheet: Validate
Workbook** or **Marksheet: Open Grid Preview** from the command palette.

The extension deliberately does not claim the global CSV or Markdown language
associations. Those formats continue to use their normal editor modes while
validation and preview are selected by filename/content through Marksheet.
The preview is read-only and bounded by the configured row and column counts;
ordinary editing stays in the source document.

Marketplace packaging and publication are separate release actions and are
not performed from this repository checkout.
