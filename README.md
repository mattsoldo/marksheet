# Marksheet

**Plain-text, Git-friendly spreadsheets.**

Website & live Wasm workbench: **[marksheet.dev](https://marksheet.dev)** · Spec: **[SPEC.md](SPEC.md)** · Examples: **[examples/](examples/)**

Marksheet (`.ms`) is a deterministic plain-text spreadsheet format, Rust engine,
converter suite, and coding-agent toolset designed so spreadsheets can live
cleanly in Git repositories, code reviews, CI pipelines, and AI coding workflows.

---

## Four source forms, one semantic model

1. **Bare CSV** — every valid RFC 4180 CSV is already a valid Marksheet workbook
   (implicit `sheet1` anchored at `A1`).
2. **Markdown tables** — paste directly from GitHub or docs; the alignment row
   is parsed as metadata, not data.
3. **Aligned `│` grids** — box-drawing vertical bars (`U+2502`) keep wide tables
   visually aligned in terminals and diffs with zero boilerplate:

```text
Item      │ Cost │ Qty │ Subtotal
Rent      │ 1500 │   1 │ =B2*C2
Utilities │  200 │   1 │ =B3*C3
Groceries │  360 │   1 │ =B4*C4
Total     │      │     │ =SUM(D2:D4)
```

4. **Extended `.ms`** — starts with `#!marksheet 0.1` and adds multiple sheets,
   `pipe` or `csv` tables/blocks, `@fill` formulas, `@name` ranges, `@style`
   formatting, column/row geometry, and built-in CI assertions (`assertions@1`):

```marksheet
#!marksheet 0.1
@book locale="en-US" timezone="UTC" formula-profile="portable-a1@1"
@use assertions@1

@style header bold=true fill="#e6f2ec" align=center
@style money number=currency currency="USD" decimals=2 align=right
@style pct number=percent decimals=0 align=right

@name tax_rate = inputs!G2
@name cost_values = costs[Subtotal]

@sheet inputs "Inputs"
@table costs A1 pipe
Item|Cost|Quantity|Subtotal
Rent|1500|1|
Utilities|200|1|
Groceries|360|1|
@end
@fill costs[Subtotal] =[@Cost]*[@Quantity]
@apply costs[#Headers] header
@apply costs[Cost] money
@apply costs[Subtotal] money

@block F1 pipe
Setting|Value
Tax rate|0.2
@end
@apply F1:G1 header
@apply G2 pct

@sheet summary "Summary"
@block A1 pipe
Metric|Value
Total costs|=SUM(cost_values)
Average item|=AVERAGE(cost_values)
After tax|=B2*(1-tax_rate)
@end
@apply A1:B1 header
@apply B2:B4 money

@extension assertions@1 "budget_checks"
assert B2 = 2060
assert B4 = 1648
@end
```

---

## Install

```sh
# Homebrew (macOS & Linux)
brew install mattsoldo/tap/marksheet

# SHA-256 verified release binary
curl -fsSL https://raw.githubusercontent.com/mattsoldo/marksheet/main/scripts/install.sh | sh

# Cargo (crates.io)
cargo install marksheet-cli
```

Or build from source:

```sh
cargo install --path crates/marksheet-cli --locked
```

---

## Built for coding agents & MCP

Marksheet ships a **native Rust stdio MCP server** (`marksheet mcp --workspace <dir>`)
exposing 10 workspace-contained tools (`marksheet_check`, `marksheet_test`,
`marksheet_inspect`, `marksheet_get`, `marksheet_set`, `marksheet_append_table_row`,
`marksheet_calculate`, `marksheet_format`, `marksheet_convert`,
`marksheet_semantic_diff`) plus installable skills and plugins:

| Harness | Install |
| --- | --- |
| **Claude Code** | `/plugin marketplace add mattsoldo/marksheet` then `/plugin install marksheet@marksheet` (includes PostToolUse auto-check hook) |
| **OpenAI Codex** | `npx skills add mattsoldo/marksheet` and `codex mcp add marksheet -- marksheet mcp --workspace .` |
| **Cursor** | `.cursor-plugin/plugin.json`, auto-attached `.cursor/rules/marksheet.mdc`, and root `.mcp.json` |
| **Gemini CLI** | `gemini extensions install https://github.com/mattsoldo/marksheet` |
| **Antigravity / Universal** | `npx skills add mattsoldo/marksheet` + `marksheet mcp --workspace .` |

See [`skills/marksheet/SKILL.md`](skills/marksheet/SKILL.md) and
[`integrations/harnesses/README.md`](integrations/harnesses/README.md) for full details.

---

## CLI quickstart

```sh
# Scaffold a starter workbook with embedded assertions@1 checks
marksheet init budget.ms --template budget

# Calculate all sheets into formatted terminal tables (or a specific range / name)
marksheet calc examples/budget.ms --format table
marksheet calc examples/budget.ms summary!A1:B4

# Verify syntax, formulas, and embedded assertions (great for CI)
marksheet test budget.ms

# Make a minimal, source-preserving atomic edit and inspect the semantic diff
marksheet set budget.ms inputs!G2 0.25
marksheet diff budget.orig.ms budget.ms

# Align box-drawing columns, canonicalize formatting, or promote bare CSV to .ms
marksheet align grid.ms
marksheet fmt --check examples/budget.ms
marksheet promote data.csv --encoding pipe --output data.ms

# Convert honestly between .ms, .xlsx, .csv, aligned-grid, and markdown-table
marksheet convert examples/budget.ms --to xlsx --output budget.xlsx
marksheet convert model.xlsx --to marksheet --output model.ms

# Start the native MCP server or editor LSP daemon
marksheet mcp --workspace .
marksheet lsp
```

Read commands accept `-` for standard input, and `marksheet convert --output -`
writes the converted artifact to stdout while emitting the
`marksheet-conversion@1` JSON report to stderr.

---

## 148 deterministic formulas & honest XLSX interoperability

- **`portable-a1@1` calculation profile:** **148 pure, deterministic, Excel-compatible
  functions** covering aggregation & conditionals (`SUMIFS`, `AVERAGEIFS`,
  `COUNTIFS`, `SUMPRODUCT`), statistics (`MEDIAN`, `STDEV.S`, `VAR.S`,
  `PERCENTILE.INC`, `RANK.AVG`), logic (`IF`, `IFS`, `SWITCH`, `IFERROR`, `IFNA`),
  math & trig (`ROUND`, `CEILING.MATH`, `MROUND`, `GCD`, `COMBIN`), text
  (`TEXTJOIN`, `SUBSTITUTE`, `SEARCH`, `NUMBERVALUE`), lookup (`XLOOKUP`,
  `VLOOKUP`, `HLOOKUP`, `INDEX`/`MATCH`), pure calendar dates (`DATE`, `DATEDIF`,
  `EDATE`, `EOMONTH`, `NETWORKDAYS`, `WORKDAY`, `ISOWEEKNUM`), financial
  (`PMT`, `PV`, `FV`, `NPV`, `IRR`, `RATE`, `NPER`, `SLN`, `DB`), and inspection
  (`ISBLANK`, `ISNUMBER`, `TYPE`).
- **Deliberately not Excel:** Volatile clocks/randomness (`NOW`, `TODAY`, `RAND`),
  dynamic references (`INDIRECT`, `OFFSET`), VBA macros, and external network
  queries are intentionally excluded so the same `.ms` bytes evaluate identically
  everywhere under strict step, cell, and memory budgets.
- **Real-world XLSX corpus gate:** Tested against **137 vendored real-world
  Excel workbooks** (`test-corpus/gate.py`): **131 stable** round-trips, **0
  diverge**, **6 explicitly refused** (encrypted / macro / unsupported legacy),
  and **0 known gaps**. Every conversion returns a structured
  `marksheet-conversion@1` report distinguishing exact, approximated, omitted,
  and unsupported features.

### Test your own workbooks

```sh
cargo build --release -p marksheet-cli
./scripts/check-workbook.sh path/to/your-workbook.xlsx
```

The script imports your workbook, exports it back to XLSX, re-imports it, and
asserts the second and third Marksheet outputs are byte-identical (fixed point)
without touching the original file or making any network calls. Pass
`--llm-prompt` on a failure to emit a self-contained bug-report prompt.

---

## Repository layout

| Path | Description |
| --- | --- |
| `SPEC.md`, `PRODUCT.md`, `IMPLEMENTATION.md` | Normative Draft 0.1 format, product, and engine specifications |
| `crates/marksheet-model` | Workbook semantic model, A1 coordinates, styles, diagnostics (`#![forbid(unsafe_code)]`) |
| `crates/marksheet-syntax` | Lossless parser and canonical formatter for all 4 source forms |
| `crates/marksheet-calc` | Deterministic 148-function `portable-a1@1` evaluator with step/cell/text budgets |
| `crates/marksheet-edit` | Source-aware atomic transactions, inverse patches, undo/redo, rebase, semantic diff |
| `crates/marksheet-view` | Sparse, renderer-neutral viewport projection layer |
| `crates/marksheet-extensions` | Static extension registry and declarative `assertions@1` |
| `crates/marksheet-convert` | Bounded semantic-IR converters for XLSX, CSV, aligned grids, and Markdown tables |
| `crates/marksheet-cli` | Single-binary CLI, `marksheet lsp`, and native `marksheet mcp` server |
| `bindings/wasm` | `@marksheet/wasm` — WebAssembly build & typed `marksheet-worker@1` browser client |
| `conformance/python` | Independent standard-library-only Python parser & projection oracle |
| `skills/marksheet` & `.claude-plugin` / `.cursor-plugin` / `gemini-extension.json` | Coding-agent skill and installable harness plugins |
| `integrations/editors` | Thin LSP/grammar integrations for VS Code, Zed, and Neovim |
| `examples/` | 6 curated `.ms` workbooks (`budget.ms`, `invoice-basic.ms`, `excel-tables.ms`, `census-population.ms`, `dates-1904.ms`, `stamp-catalog.ms`) |
| `test-corpus/` & `tests/` | 137-workbook real-world XLSX gate, conformance fixtures, differential oracles, and harness suite |
| `experiments/marksheet-calc-formualizer` | Isolated compatibility spike (not part of the default calculator) |

---

## Companion repositories

To keep the core format, specs, and engine focused and lightweight, the website
and optional GUI tools live in standalone companion repositories:

- **[marksheet-site](https://github.com/mattsoldo/marksheet-site)** — The
  [marksheet.dev](https://marksheet.dev) documentation site and live Wasm workbench.
- **[marksheet-viewer](https://github.com/mattsoldo/marksheet-viewer)** —
  Optional standalone browser viewer/editor and `marksheet-embed@1` iframe component.
- **[marksheet-quicklook](https://github.com/mattsoldo/marksheet-quicklook)** —
  Optional macOS Finder Quick Look preview app and native Rust bridge.

---

## Verification

```sh
cargo test --workspace --all-targets --all-features --locked
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo build --release -p marksheet-cli --locked
python3 test-corpus/gate.py ./target/release/marksheet
bash conformance/python/validate.sh
bash tests/differential/validate.sh
bash tests/harness/validate.sh
bash bindings/wasm/check-web-abi.sh && bash bindings/wasm/check-size.sh
```

## Project status & license

Marksheet is at **Draft 0.1**. Format details may evolve during `0.x`; strict
stability rules begin at `1.0`.

Copyright (c) 2026 Marksheet project contributors. Licensed under the
[MIT License](LICENSE). See [CONTRIBUTING.md](CONTRIBUTING.md) and
[ATTRIBUTION.md](ATTRIBUTION.md).
