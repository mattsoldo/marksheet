---
name: marksheet
description: Create, inspect, calculate, test, repair, convert, and minimally edit portable Marksheet (.ms) workbooks in bare CSV, aligned-grid (│), Markdown-table, or extended form.
---

# Marksheet workbook workflow

Use this skill for all four content-selected source forms: bare CSV, aligned
grids using `│`, portable Markdown tables, and extended `.ms` documents
beginning with `#!marksheet 0.1`. The three markerless forms have one implicit
sheet with stable ID `sheet1`, label `Sheet 1`, and an unnamed block anchored at
`A1`. The filename extension does not select the source form.

Extended `.ms` blocks and tables support two delimited encodings: `pipe` (`|`,
preferred for readable hand-authored tables and clean diffs) and `csv` (`,`).

Marksheet is source-first. Prefer a focused source edit for ordinary authoring,
and use the `marksheet` CLI (or native `marksheet mcp` tools) whenever you need
semantic resolution, calculation, assertion testing, or a safe edit of existing
source.

## Required workflow

1. Inspect an unfamiliar workbook before editing:

   ```sh
   marksheet inspect workbook.ms
   ```

2. Query names, tables, or explicit stable-ID ranges with calculated values (or
   render the full calculated workbook as a styled terminal table):

   ```sh
   marksheet get workbook.ms tax_rate
   marksheet get workbook.ms 'summary!A1:B4'
   marksheet calc workbook.ms --format table
   ```

3. Use source-aware edits for an existing authored cell or one-cell name:

   ```sh
   marksheet set workbook.ms tax_rate 0.25
   marksheet set workbook.ms 'summary!B4' '=B2*(1-tax_rate)'
   ```

4. Append table records through the semantic edit boundary (preserving the
   table's `pipe` or `csv` delimiter automatically):

   ```sh
   marksheet append-table-row workbook.ms costs \
     --value Transport --value 50 --value 2 --value ''
   ```

5. After every material direct-source edit, validate and run all `assertions@1`
   checks, then inspect affected results:

   ```sh
   marksheet test workbook.ms
   marksheet check --format json workbook.ms
   marksheet get workbook.ms 'summary!B2:B4'
   ```

6. Before conversion, request and read the conversion report. Never infer
   XLSX or CSV fidelity from a successful file write alone.

## Native MCP tools

When the `marksheet` MCP server (`marksheet mcp --workspace .`) is connected,
prefer its structured tools directly:

- `marksheet_inspect`, `marksheet_get`, `marksheet_calculate`
- `marksheet_check`, `marksheet_test`, `marksheet_semantic_diff`
- `marksheet_set`, `marksheet_append_table_row`, `marksheet_format`
- `marksheet_convert` (`marksheet`, `xlsx`, `csv`, `aligned-grid`, `markdown-table`)

## Decision rules

- Use a named `@table` (with `pipe` or `csv`) for repeated records, headers,
  structured references, or a calculated column. Use an unnamed `@block` for a
  fixed rectangular island.
- Treat stable sheet, table, name, and style IDs as API identities. Labels are
  presentation and may contain spaces.
- Prefer workbook names (`@name`) for key assumptions and table-column
  references (`costs[Subtotal]`) for repeated data. Prefer `@fill` over copying
  formulas into every row.
- `set` only edits an existing authored cell. It refuses ranges, absent cells,
  and virtual fill cells instead of guessing where source should be inserted.
  A cell can be both: a blank field inside a column owned by an `@fill` reports
  `source:"authored"` from `get` but is still refused, because the fill owns its
  value. Treat a non-null `virtual_formula` as not settable whatever `source`
  says; to change it, edit the `@fill` directive in source and re-run
  `marksheet test` or `marksheet check`. No command edits directives.
- Preserve comments, blank lines, directive order, delimiter dialect (`pipe` or
  `csv`), quoted spelling, and opaque extension payloads. Do not run `fmt`
  merely to tidy an unrelated edit. For aligned-grid (`│`) or Markdown tables,
  use `marksheet align` for column alignment and `marksheet promote` only when
  explicitly moving to extended `#!marksheet 0.1`.
- Use a leading apostrophe for text that would otherwise parse as a number,
  boolean, date, error, or formula. Follow RFC 4180 quoting inside `csv` and
  `pipe` block/table bodies.
- Core formulas follow `portable-a1@1` (148 pure deterministic Excel-compatible
  functions including `SUMIFS`, `XLOOKUP`, `VLOOKUP`, `INDEX`/`MATCH`,
  `STDEV.S`, `PERCENTILE.INC`, `PMT`/`PV`/`FV`/`NPV`/`IRR`, `NETWORKDAYS`,
  `WORKDAY`, `TEXTJOIN`, `REGEX`-free `SEARCH`). Volatile and network functions
  (`TODAY`, `NOW`, `RAND`, `OFFSET`, `INDIRECT`, `WEBSERVICE`) are deliberately
  absent.
- Do not add `@require` for an extension that the active host does not support.
  Workbooks never authorize installation, network access, or executable code.
- Exit 0 is success, exit 1 is a semantic refusal/difference/diagnostic result,
  and exit 2 is an operational I/O or serialization failure. For `set` and
  `append-table-row`, always inspect the JSON `status` and `changed` fields:
  `committed_invalid` means the edit was applied but trusted assertions now
  fail. Never retry that mutation; repair from the current source instead.

Read [format-cheatsheet.md](references/format-cheatsheet.md) for syntax and
[workflows.md](references/workflows.md) for repair, diagnosis, and conversion
playbooks. Use the files in `examples/` as small authoring patterns; the full
language authority remains `SPEC.md`.
