# Marksheet adoption strategy

Marksheet should feel useful before a user learns a new language. Its adoption
path is therefore a sequence of source-compatible capabilities, not a demand
to replace existing spreadsheet tools.

## The progression

### 1. Start with CSV

Any nonempty rectangular RFC 4180 CSV document is already a Marksheet workbook.
It has one implicit sheet (`sheet1`, displayed as `Sheet 1`) and one unnamed
grid beginning at `A1`. A user can keep the `.csv` extension and use ordinary
CSV tools; Marksheet adds validation, typed scalars, formulas, calculation,
preview, semantic diff, and source-aware edits.

This is the zero-conversion entry point. “Open as Marksheet” is not an import.

### 2. Make the source pleasant to read

The native aligned-grid form replaces comma separators with the visible U+2502
character `│`. ASCII spaces or tabs at the delimiter edges are layout rather
than data:

```text
Item      │ Cost │ Quantity
Rent      │ 1500 │ 1
Utilities │  200 │ 1
```

It preserves CSV's simple rectangular, first-row-is-data model while making a
plain-text file scannable without editor assistance. Whole-cell JSON strings
transport values whose leading/trailing whitespace, controls, or literal bars
would otherwise be structural. Because a valid first CSV record containing a
comma retains CSV interpretation, a comma-containing value in the aligned
grid's first row is JSON-quoted.

This is the preferred native form for small human-authored grids. It is not a
Markdown table and has no special header row.

### 3. Meet documentation where it is

A portable Markdown table is also valid Marksheet when it begins at byte zero,
has at least two columns, and is rectangular. Its delimiter row is source
metadata rather than workbook data:

```markdown
| Item | Cost |
| --- | ---: |
| Rent | 1500 |
```

This form exists for copying, pasting, examples, issue trackers, READMEs, and
other Markdown-shaped workflows. Inline Markdown is retained literally; the
form is an interoperability bridge, not Marksheet's native table syntax.

### 4. Promote only when structure demands it

Extended documents begin with `#!marksheet 0.1` and add stable sheet IDs,
multiple sheets, named ranges, semantic tables, fills, styles, geometry, and
extensions. Promotion from a markerless form is explicit. Ordinary edits keep
the current form and exact surrounding source layout.

The conceptual ladder is:

```text
CSV data
  → aligned human-readable grid
  → Markdown copy/paste bridge
  → extended workbook declarations
```

Aligned-grid and Markdown-table are peers rather than mandatory sequential
steps. Both lower to the same implicit A1 workbook as CSV; extended syntax is
the first step that adds workbook structure.

## Adoption surfaces

The reference CLI and libraries are the authority. Every integration should
delegate to them rather than grow another parser.

- The browser viewer opens `.ms`, `.csv`, and `.md` by contents.
- Visual Studio Code provides live `check --format json` validation for
  unsaved Marksheet-mode buffers and a calculated webview preview; CSV and
  Markdown use explicit commands unless the user opts into Marksheet mode.
- Zed provides `marksheet lsp` diagnostics and bounded validation/preview
  tasks.
- Neovim provides `marksheet lsp` diagnostics and a calculated scratch-buffer
  preview.
- The portable agent skill and MCP tool server expose the same operations to
  coding agents.

Editor plugins deliberately associate `.ms` automatically but leave `.csv`
and `.md` opt-in. Those extensions have broad existing meanings; claiming all
of them would create adoption friction.

The shared `marksheet lsp` surface is intentionally diagnostic-only for now.
It uses LSP full-document synchronization, translates source byte spans to
UTF-16 positions, and publishes the same parser and formula diagnostics as the
CLI. JSON messages are capped at 16 MiB and protocol headers at 8 KiB. There
is no hover, completion, navigation, formatting, code-action, workspace-index,
or incremental-sync support yet. Previews are bounded, calculated, first-sheet
views and are read-only; they do not replace the source-aware browser editor.

The editor packages are integration sources rather than published marketplace
extensions. Publication and registry submissions remain separate release work,
so users should install the CLI and use the local package instructions while
the format and protocol are still Draft 0.1.

## Markdown ecosystem strategy

The visual `│` grid should begin as an opt-in Markdown extension, not an
immediate change to CommonMark or GFM. The first proposal is intentionally
small: recognize a rectangular run of two or more aligned-grid rows and render
it as a body-only table. It must use the same delimiter qualification, JSON
cell transport, rectangularity, and test vectors as Marksheet.

The outreach sequence is:

1. Stabilize the Marksheet profile and publish implementation-neutral vectors
   from [`integrations/markdown`](integrations/markdown/).
2. Validate the extension in parsers with first-class plugin APIs. The local
   `markdown-it` and Marked adapters now share one bounded decoder and run the
   same portable recognition vectors through both block-tokenization surfaces.
3. Use real documents to settle rendering details, accessibility markup,
   interaction with surrounding blocks, and whether the first row should ever
   be presented as a header.
4. Offer equivalent opt-in patches to Rust parsers such as `pulldown-cmark` and
   Comrak. Core-library changes come only after the extension has independent
   users and stable fixtures.
5. Approach `cmark-gfm` or standards discussions only with multiple compatible
   implementations and evidence that the syntax composes safely with existing
   Markdown blocks.

Relevant upstream extension surfaces are documented by
[micromark](https://github.com/micromark/micromark#extensions),
[markdown-it](https://github.com/markdown-it/markdown-it/blob/master/docs/architecture.md),
[Marked](https://github.com/markedjs/marked/blob/master/docs/USING_PRO.md),
[pulldown-cmark](https://github.com/pulldown-cmark/pulldown-cmark), and
[Comrak](https://github.com/kivikakk/comrak#extensions).

External pull requests should stay separate by library, include the shared
vectors, disclose deliberate differences from GFM tables, and never imply that
the syntax is already a Markdown standard. Opening those pull requests is an
explicit publication step after the local plugin patches are reviewable.

## Measures of adoption

Early evidence should measure reduced friction rather than raw download counts:

- existing CSV files validate without conversion;
- users can understand aligned grids in an unenhanced text viewer;
- Markdown table copy/paste preserves workbook meaning;
- bare CSV and implicit grids convert directly to either visual source form;
- ordinary edits do not unexpectedly promote or reformat a document;
- editor diagnostics match CLI diagnostics byte-for-byte;
- independent implementations pass the same source-form and delimiter vectors;
- promotion happens because a user needs richer structure, not because a tool
  forced it.
