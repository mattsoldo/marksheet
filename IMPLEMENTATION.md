# Marksheet Implementation Specification

**Status:** Draft 0.1

**Applies to:** Marksheet format 0.1

This document describes the architecture of the reference implementation. It
is not a requirement for independent Marksheet implementations. Normative file
behavior lives in [`SPEC.md`](SPEC.md).

## 1. Implementation goals

The reference implementation must prove five things:

1. Marksheet can be parsed with a small, dependable core.
2. The same core can run in a CLI, browser, desktop application, and libraries.
3. Real spreadsheets can calculate without making the format dependent on
   Excel or a cloud service.
4. A GUI edit can produce a focused source patch rather than a regenerated
   document.
5. Plugins can add useful behavior without allowing a workbook to execute code.

The implementation should remain useful as infrastructure. The GUI is one
client of the library, not the library's reason for existing.

## 2. Architectural shape

```text
Marksheet source (bare CSV, aligned grid, Markdown table, or extended)
      |
      v
lossless syntax tree -----> diagnostics
      |
      v
semantic workbook IR -----> extension registry
      |
      +-----> calculation adapter -----> calculated values
      |
      +-----> renderer / GUI
      |
      +-----> converters
      |
edits + source spans
      |
      v
minimal source patches or explicit canonical serialization
```

The syntax and semantic layers are intentionally separate:

- The lossless syntax tree owns source spelling, comments, whitespace, CSV
  quoting, and opaque extension bytes.
- The workbook intermediate representation owns resolved sheets, cells,
  tables, names, formulas, styles, and dependencies.

Discarding either layer would break an important use case. A syntax tree alone
cannot calculate a workbook; a semantic model alone cannot save one without
rewriting unrelated source.

## 3. Technology direction

The reference core should be written in **Rust** and exposed through narrow
bindings.

Rust is a good fit because it provides:

- predictable memory and performance for large files;
- strong types for source spans, coordinates, values, and diagnostics;
- native binaries for the CLI and desktop host;
- WebAssembly output for browser use; and
- mature Python and JavaScript binding paths.

The first supported surfaces should be:

| Surface | Delivery |
| --- | --- |
| Rust | Native crates |
| Browser and Node.js | WebAssembly with TypeScript declarations |
| CLI | Single native `marksheet` executable |
| Python | Binding after the Rust API stabilizes |
| Desktop | Thin host around the browser GUI and native core |

The format itself is language-neutral. No Rust-specific type or serialization
detail may leak into the public Marksheet syntax.

## 4. Proposed repository layout

```text
crates/
  marksheet-syntax/     Lossless scanner, parser, CST, formatter
  marksheet-model/      Workbook IR, coordinates, names, styles
  marksheet-calc/       Formula profile and calculation adapter
  marksheet-edit/       Transactions and source patch generation
  marksheet-convert/    Converter interfaces and reports
  marksheet-cli/        check, inspect, get, set, fmt, calc, diff, and convert
bindings/
  wasm/                 Browser and Node.js API
  python/               Python API, added after the core stabilizes
apps/
  viewer/               Spreadsheet GUI
integrations/
  skill/                Canonical portable coding-agent skill
  mcp/                  Optional local structured-tool server
  harnesses/            Thin harness-specific packaging and adapters
tests/
  conformance/          Format and formula fixtures
  roundtrip/            Lossless and canonical round-trip fixtures
  differential/         Cross-engine and cross-implementation results
  harness/              End-to-end coding-agent task fixtures
```

This is a target layout, not scaffolding that must exist before the parser
prototype validates the design.

## 5. Parsing pipeline

### 5.1 Scanner

Before outer scanning, the parser selects a source form from content. A source
beginning with the reserved `#!marksheet` marker uses the extended scanner. A
remaining valid first logical CSV record containing an actual comma delimiter
rules out aligned-grid selection. If it is not ruled out this way, a source
whose first physical row contains a whitespace-qualified U+2502 delimiter
outside a valid whole-cell JSON string or complete RFC 4180 quoted CSV field
uses the aligned-grid scanner. A remaining valid two-row Markdown
header/delimiter signature uses the Markdown-table scanner. All other source
uses the bare CSV scanner. RFC 4180 quoted-field shielding applies only while
deciding whether to select the aligned-grid scanner. The three implicit forms
lower to the `sheet1`, `"Sheet 1"`, A1 block defined by the format
specification. Filename extensions do not participate in this decision.

Input-byte and physical-line limits are admitted before exact markerless
classification, so a rejected markerless input retains only the neutral bare
CSV recovery profile and never exposes a semantic workbook. Exact CSV-record,
aligned-signature, and Markdown-signature probes are allocation-free after
those global limits admit the source.

The extended scanner recognizes the first physical line as the version-header
position; later column-one `#` lines are comments even when their text begins
`#!marksheet`. It also recognizes blank lines, directives, CSV bodies, and
opaque extension bodies. It must understand CSV quote state so that an `@end`
inside a multiline quoted field is data rather than a terminator. The bare
scanner applies the same CSV decoding, scalar interpretation, diagnostics,
source spans, and resource limits to the complete input without manufacturing
directive spans. The aligned scanner retains both each padded segment and its
trimmed token span so a focused edit can preserve existing layout, including
whitespace-only cells between delimiters.

The Markdown scanner retains the same segment, token, and padding boundaries,
plus the delimiter-row alignment tokens. It decodes only the structural `\|`
and `\\` escapes; all other Markdown spelling remains literal. Header and body
rows lower as ordinary cells while the delimiter row remains CST metadata.

Markdown canonicalization serializes the complete table as a compact bordered
candidate and confirms that the shared source-form selector still chooses
Markdown-table. If borders would expose a qualified U+2502 that the selector
previously ignored inside a whole-row JSON or RFC 4180 quoted field, it tries a
complete compact unbordered candidate instead. The unbordered candidate is
admitted only when the same selector chooses Markdown-table; this supports RFC
quoted fields that close on a later physical Markdown row without changing
canonical cells or formulas. If neither candidate is admissible, formatting
preserves the authored table spelling while normalizing its line endings rather
than changing source form.

Outer directive arguments are separated only by literal U+0020 SPACE bytes.
Lowering must preserve whitespace owned by internal grammars, including formula
remainders, structured-reference headers, and JSON string escapes. The scanner
may recognize a malformed `@block` or `@table` name using broader ASCII
whitespace solely to recover and consume its CSV body through `@end`; that
recovery does not make a tab an accepted outer separator. Opaque extension
payloads remain byte-preserving regardless of their whitespace.

For a recognized malformed CSV header, recovery uses the next exact physical
`@end` without consulting CSV quote state. The body is still CSV-scanned so
its normalized diagnostics remain available, but no directive-looking source
inside it can become a separate outer declaration.

The scanner records byte offsets and line/column positions. UTF-8 byte offsets
are authoritative for patching; line and Unicode-column positions are for
diagnostics and editor protocols.

### 5.2 Concrete syntax tree

For a fully scanned document, the CST stores every byte of the input through
tokens and trivia. Scanner resource-limit recovery may retain only the prefix
described in section 5.4; the exact source bytes remain separately available.
Important nodes include:

```text
Document
  Header
  BookDirective?
  WorkbookDeclaration*
  SheetSection+

SheetSection
  SheetDirective
  SheetItem*

SheetItem
  Block | Table | Fill | Apply | Column | Row | Extension | Comment | Blank
```

A delimited field node stores:

- its raw byte span;
- decoded value;
- whether it was quoted;
- record and field indexes; and
- its `csv` or `pipe` encoding plus newline and delimiter trivia needed for a
  local rewrite.

Extension payloads remain opaque byte slices unless a trusted, installed
extension parser claims them.

### 5.3 Semantic construction

The semantic pass:

1. validates versions and workbook properties;
2. creates sheets in source order;
3. maps CSV and pipe block/table fields to coordinates;
4. detects footprint overlaps;
5. parses scalar values and formula ASTs;
6. resolves tables and named ranges after the complete file is known;
7. expands fills into virtual formula cells;
8. resolves style and geometry applications; and
9. builds diagnostics without losing the CST.

Parsing should recover after local errors so an editor can display as much of a
damaged workbook as possible. A recovered document must not be presented as
valid.

### 5.4 Outer-parser resource policy

`marksheet-syntax` exposes `SyntaxLimits` independently from formula-parser
limits. Its finite defaults cap source bytes, physical lines, raw bytes per CSV
field, aggregate CSV cells, retained diagnostics, and accepted block/table
footprint reservations per sheet. Each field is optional so a host can disable
an individual cap; `SyntaxLimits::unbounded()` disables all of them.

The legacy `parse` and `parse_with_options` entry points remain explicitly
unbounded for API compatibility. Hosts opening untrusted input should call
`parse_with_options_and_limits`. A resource-limited result retains the exact
source and full-document CST span, may expose only a recovered CST/source-map
prefix, and never exposes a semantic workbook. Finite source, line, field, and
cell caps work in combination to bound scanner structural allocation; no
individual optional cap is a standalone global allocation guarantee. CSV limit
recovery still locates the outer `@end` before declining to allocate decoded
fields. A finite diagnostic cap reserves its final retained slot for an
explicit resource-limit marker. When scanning itself exhausts that cap, the
CST and source map retain only top-level constructs fully admitted before the
diagnostic that triggered the marker; the triggering construct and
the remaining suffix are omitted while the exact source bytes and full CST
span remain available. A CSV field- or cell-limit failure is the deliberate
exception: after locating the outer boundary without decoding fields, the
scanner retains that one empty, bounded container through its `@end`, then
stops without diagnosing or scanning later constructs. A diagnostic ceiling
reached during semantic lowering prevents work on later top-level constructs
but cannot retroactively shrink the already-built CST or source map. The
diagnostic cap therefore bounds retained diagnostics, not parser memory by
itself. Footprint overlap validation uses row and column interval indexes
rather than pairwise scans; the 100,000 reservations-per-sheet default bounds
retained index state, while the aggregate
2,000,000-cell default also bounds the total accepted footprint area. The
reservation ceiling includes headroom above the largest checked-in XLSX corpus
import without restoring unbounded overlap work.

`ParsedDocument` also carries a structured `resource_limit_exceeded` outcome.
Hosts must use that outcome instead of inferring a limit failure from `MS1101`
or `MS1102`, because ordinary malformed source uses those codes too. The
reference CLI's central Marksheet parse gateway applies `SyntaxLimits::default`
to validation, calculation, formatting, semantic diff, conversion, and every
automation/tool-server route. Parser-limited automation results use
`error.kind:"resource_limit"` without a partial workbook or write, and a
parser-limited conversion is `MS4101` rather than the generic `MS4105` source
rejection.

These CLI limits are fixed defaults in Draft 0.1; there is no bypass or tuning
flag. The direct CLI Marksheet commands also admit regular files through a
bounded max-plus-one-byte prefix before this gateway, so oversized inputs
produce the same structured parser diagnostic without retaining the full
source. The Wasm worker derives the same parser policy from its existing
session bounds, returning structured parser-limit outcomes as worker `limit`
errors without extending its public session or wire contracts. The edit crate
also exposes additive bounded transaction and inverse APIs plus
`EditSession::new_with_parse_options_and_limits`; their fixed parser policy
rejects a limited base or candidate atomically with an explicit parse phase and
diagnostics. Bounded inverse execution admits its exact base before checking or
applying its source-bound patches, so a base limit also takes precedence over a
patch-precondition failure. Existing edit APIs deliberately delegate with
unbounded limits for compatibility, and `HistoryError` retains bounded-session
limit details without adding a new history error kind. The legacy
syntax-library wrappers remain unbounded as documented above.

## 6. Workbook intermediate representation

The workbook IR should use explicit IDs and sparse storage:

```text
Workbook
  version
  settings
  sheets: ordered list<Sheet>
  tables: map<TableId, Table>
  names: map<NameId, NamedRange>
  styles: map<StyleId, Style>
  extensions: list<ExtensionInstance>

Sheet
  id
  label
  blocks: ordered list<Block>
  occupied: spatial index<Footprint>
  cells: sparse map<Coordinate, Cell>
  fills
  style applications
  row geometry
  column geometry
```

Blank cells inside a block footprint are distinguishable from cells outside
all blocks. The distinction matters for overlap validation, table shape, source
edits, and blank-versus-empty-string behavior.

Virtual cells created by `@fill` should not be materialized into source fields.
They may be materialized in a calculation cache, but retain an origin link to
the fill directive and destination coordinate.

### 6.1 Coordinates

Internally, coordinates should use unsigned row and column indexes with checked
conversion from A1 text. A single packed integer may be used as a map key, but
the public API should expose a typed coordinate rather than an implementation
integer.

The format has no maximum coordinate. Any implementation limit belongs in a
configuration object and produces a diagnostic when exceeded.

### 6.2 Values

Use a tagged value representation matching the format:

```text
Blank
Text(string)
Number(f64)
Boolean(bool)
Date(civil date)
DateTime(offset datetime)
Formula(formula AST)
Error(core error)
```

Do not use an empty string as the internal representation of a blank.

Authored scalar date and datetime parsing validates bounded proleptic-Gregorian
components directly: the wire format admits four-digit years `0000` through
`9999`, including year-zero leap days. This must not be delegated to a host
date library whose supported range starts at year one. Formula `DATE()` keeps
its separately specified `1..=9999` input domain. The scalar profile also
rejects `:60` leap-second spellings even when an RFC 3339 library accepts
them, bounds numeric offsets to `00:00` through `23:59`, and admits only one
through nine ASCII fractional-second digits. The last rule prevents a host RFC
3339 parser from silently truncating source precision beyond nanoseconds.

## 7. Formula implementation

Marksheet should own the `portable-a1@1` formula profile and its conformance
tests, but it should not build a complete spreadsheet engine from scratch
before validating existing engines.

The calculation layer therefore uses an adapter:

```text
trait CalcEngine {
  load(workbook_view)
  apply_changes(change_set)
  evaluate(dirty_set) -> calculation_result
  register_functions(namespace, functions)
}
```

The adapter is responsible for translating stable sheet IDs, named ranges,
table references, dates, errors, and fill formulas without leaking an engine's
private workbook model into Marksheet APIs.

### 7.1 Initial engine spike

The first spike should test
[Formualizer](https://github.com/psu3d0/formualizer) behind this adapter. It is a
Rust spreadsheet runtime with Rust, Python, and WebAssembly surfaces,
dependency-aware recalculation, sparse-oriented storage, deterministic mode,
and custom functions. Those properties align closely with Marksheet.

[IronCalc](https://github.com/ironcalc/IronCalc) should remain the comparison
engine. It is also Rust-based, supports WebAssembly and other bindings, includes
an XLSX reader/writer, and has a browser application.

Adoption is conditional, not automatic. The spike must verify:

- exact portable-profile formula parsing and coercion behavior;
- stable sheet-ID and named-range mapping;
- structured references or a safe lowering strategy;
- deterministic calculation with volatile functions disabled;
- incremental updates for GUI editing;
- WebAssembly size and startup cost;
- license compatibility; and
- the ability to report source-connected formula diagnostics.

If no engine passes, Marksheet should implement the small portable profile in
`marksheet-calc` and continue to use external engines only for broader import
and export compatibility.

## 8. Editing model

Every user action is an explicit transaction that produces both a semantic
change set and a source patch plan.

```text
EditTransaction
  semantic operations
  affected source nodes
  reference adjustments
  diagnostics before/after
  inverse transaction
```

Examples:

- Editing `inputs!B2` replaces one delimited field token.
- Editing `sheet1!B2` in a bare document replaces one CSV field token and keeps
  the source bare.
- Appending a table row inserts one record before that table's `@end`, using
  that table's authored delimiter.
- Changing a block anchor edits one directive argument.
- Renaming a sheet label edits one quoted string.
- Renaming a sheet ID edits the declaration and all resolved formula/name
  tokens in one transaction.
- Styling a range reuses an existing style or inserts one `@apply` directive.

Edits should preserve the author's nearby conventions when safe. Canonical
formatting is a separate command.

### 8.1 Conflict avoidance

Before applying a source patch, the editor compares the original byte spans
with the current file. If the file changed externally, it must reparse and
rebase the semantic transaction or ask the user to resolve the conflict. It
must not overwrite newer source with an old full-document snapshot.

Precondition comparison uses the crate's exact typed-value predicate rather
than the IR's derived equality, which compares datetimes by instant alone and
folds `-0` onto `0`.

## 9. Public library API

The first API should be small and operation-oriented:

```text
parse(source, options) -> ParsedDocument
validate(document) -> Diagnostic[]
workbook(document) -> WorkbookView
calculate(workbook, options) -> CalculationResult
edit(document, transaction) -> EditResult
format(document, options) -> string
convert(workbook, target, options) -> ConversionResult
```

`ParsedDocument` contains the CST, semantic IR when available, and diagnostics.
No parse error should require throwing away successfully recovered structure.

`EditResult` contains minimal text edits as ordered nonoverlapping byte ranges,
the updated semantic view, and new diagnostics. Language-server and browser
clients can apply the same patch representation.

### 9.1 Source-form API migration

`SourceForm` and the public `cst::Node` enum are intentionally exhaustive.
Consumers upgrading to this Draft 0.1 surface must handle the `AlignedGrid` and
`MarkdownTable` variants alongside `Extended` and `BareCsv`. `CellLocation`
also exposes `field`, `token`, `segment`, and edge-padding spans so focused
editors can distinguish a grid cell's semantic token from its authored layout;
clients that constructed or destructured this public struct must account for
those fields.

The WebAssembly API should expose owned handles and batched calls rather than a
fine-grained getter for every cell. Crossing the JavaScript/Wasm boundary once
per visible region is preferable to crossing it once per cell.

## 10. Command-line interface

The executable should be named `marksheet`, not `ms`, to avoid unrelated shell
command and file-format collisions.

Initial commands:

```text
marksheet check workbook.ms
marksheet lsp
marksheet fmt --check workbook.ms
marksheet fmt workbook.ms
marksheet inspect workbook.ms
marksheet get workbook.ms summary!A1:B20
marksheet set workbook.ms inputs!G2 0.22
marksheet calc workbook.ms --sheet summary --range A1:B20
marksheet diff old.ms new.ms
marksheet convert workbook.ms --to xlsx
marksheet convert workbook.xlsx --to marksheet
```

- `check` validates syntax, references, required extensions, and formulas.
- `fmt` performs explicit canonical serialization.
- `inspect` returns workbook structure, names, tables, extensions, and
  diagnostics as stable structured data.
- `get` returns authored and calculated values for an explicit cell, range,
  name, or table.
- `set` applies one source-aware value or formula edit and refuses ambiguous or
  invalid targets.
- `calc` emits calculated values as JSON by default, with CSV and text options.
- `diff` adds a semantic explanation alongside ordinary source diffs.
- `convert` always emits or writes a conversion report.

Diagnostics should support human text, JSON, and the standard language-server
diagnostic shape.

`marksheet lsp` is the editor-facing JSON-RPC process. It reads and writes
LSP-framed messages on standard input/output; editors launch it as a child
process rather than connecting to a network port. The server uses the same
in-memory `diagnostics_for_source` gateway as `marksheet check`, so it does not
have a second parser or a different formula-validation path.

The initial transport deliberately implements a small, predictable subset:

- `initialize` returns `textDocumentSync: 1`, meaning full-document
  synchronization. `didOpen` and every `didChange` replace the complete source
  text; range-based incremental changes are not advertised or interpreted.
- `didOpen` and `didChange` publish parser, structure, extension, formula, and
  reference diagnostics. `didClose` clears diagnostics for that URI.
- `shutdown` must be acknowledged before `exit`; an exit without shutdown is a
  failed server session. `initialized` and `$/cancelRequest` are accepted as
  notifications. Unsupported requests receive a JSON-RPC method-not-supported
  error.
- Diagnostic source spans are UTF-8 byte spans internally and are translated
  to LSP's UTF-16 line/character positions at the transport boundary.
- A JSON message is limited to 16 MiB and the complete header section to 8 KiB.
  Malformed JSON is reported as a JSON-RPC parse error and does not terminate a
  valid session; malformed framing or I/O terminates the process with an error.

Hover, completion, definition/references, formatting, code actions, semantic
tokens, workspace-wide indexing, and incremental synchronization are not part
of this initial server. Editors should expose the normal CLI commands for
explicit validation and preview until those capabilities have a stable shared
protocol.

### 10.1 Coding-harness integration kit

Coding harness support is an integration layer, not a Marksheet workbook
extension. Workbook extensions add declarative spreadsheet semantics; the
harness integration teaches software how to author Marksheet and gives it safe
operations over local files.

The integration kit has three layers:

1. The `marksheet` CLI is the universal, process-level interface. Its JSON
   output and exit codes are versioned and stable enough for automation.
2. A portable skill contains concise instructions, examples, decision rules,
   and error-recovery guidance for coding agents.
3. An optional local tool server exposes structured operations to harnesses
   that support a tool protocol.

The canonical skill should live at:

```text
integrations/skill/SKILL.md
integrations/skill/references/format-cheatsheet.md
integrations/skill/references/workflows.md
integrations/skill/examples/
```

It should teach an agent to:

- recognize bare CSV and extended Marksheet by content, independently of the
  filename extension;
- choose tables versus unnamed blocks;
- use stable sheet IDs, named ranges, structured references, and fills;
- preserve source locality and avoid canonicalizing unrelated content;
- validate after every material edit;
- inspect calculated results and diagnostics;
- use explicit text escapes and selected-dialect quoting correctly;
- avoid unsupported required extensions; and
- request conversion reports rather than assume XLSX or CSV fidelity.

The skill is documentation and examples. It must not bundle a second parser or
teach syntax that differs from `SPEC.md`.

The optional local tool server should expose operations equivalent to:

```text
check(path)
inspect(path)
get(path, target, calculated=true)
set(path, target, value_or_formula)
append_table_row(path, table, values)
calculate(path, targets)
format(path, check_only=true)
convert(path, target_format, options)
semantic_diff(old_path, new_path)
```

Every mutating operation returns the exact source patches and diagnostics it
applied. The server is local-first, requires explicit file paths within its
configured workspace, and does not provide workbook-triggered network or
plugin installation.

Harness-specific packages should be thin wrappers around the canonical skill
and tool schema. They may adapt manifests and installation layout, but must not
fork the authoring guidance.

Harness integration is tested with end-to-end tasks rather than prompt snapshots
alone. The task corpus should cover creating a workbook, adding a sheet,
appending a table row, changing a named input, repairing invalid CSV, explaining
a formula error, and converting with an honest loss report. At least two
independent coding-agent environments should complete the corpus against the
same CLI or tool server before the integration is considered stable.

## 11. GUI architecture

The GUI should use the Rust core through WebAssembly in a browser and through
the same logical API in a desktop host.

Primary components:

- workbook and sheet navigation;
- a virtualized grid that requests only visible cell regions;
- formula bar and name box;
- style and geometry controls;
- source-connected diagnostics;
- an optional synchronized source view; and
- unsupported-extension indicators.

The grid model reads three layers:

1. authored scalar or formula value;
2. calculated display value and error state; and
3. resolved presentation style.

These layers must remain distinct. Editing a calculated display value should
never accidentally replace its source formula.

### 11.1 Large and sparse sheets

The GUI must not allocate a dense matrix to the furthest used coordinate.
Visible-region requests should query sparse block indexes, fill ranges, and
style interval indexes. Sheet extents are a viewport hint, not an allocation
instruction.

Table rendering may materialize a visible row window. Formula calculation may
materialize required dependencies independently of the viewport.

### 11.2 Worker boundary

Parsing, canonical formatting, large conversions, and recalculation should run
outside the UI thread. Browser builds should place the Wasm core in a worker and
communicate through versioned messages with cancellation support.

### 11.3 Editor integrations

The development integrations under `integrations/editors` keep editor UX thin
and delegate all workbook semantics to the CLI:

- The VS Code extension runs `check --format json` against a private snapshot
  of the current Marksheet-mode buffer, including unsaved edits. CSV and
  Markdown are validated only by an explicit command unless the user selects
  Marksheet mode. Its preview runs `inspect` and `calc` for the first sheet and
  displays a read-only, bounded webview.
- The Zed extension starts `marksheet lsp` for live diagnostics. Its tasks run
  the same `check` command and a fixed `calc` preview of the implicit
  `sheet1!A1:L30` range, rendered in a terminal because the current Zed
  extension API does not provide a custom workbook surface.
- The Neovim plugin starts `marksheet lsp` for a `marksheet` filetype and uses
  temporary snapshots with `inspect` and `calc` for its `:MarksheetPreview`
  scratch split.

`.ms` is the only extension claimed automatically. CSV and Markdown have
broad existing meanings, so each integration requires an explicit Marksheet
mode/filetype for `.csv` or `.md`; source-form detection still comes from the
bytes. These previews are read-only views over bounded first-sheet selections,
not source editors or a replacement for the browser viewer. The packages are
development/release sources, not yet marketplace or registry publications.

## 12. Plugin host

Draft 0.1 plugins are installed by an application or linked at build time. A
workbook can refer to a plugin but cannot install it.

The host registry maps one exact `id@major` to capabilities. It rejects a
duplicate exact registration as host configuration failure; it never falls back
to a different major or chooses by registration order:

```text
ExtensionPlugin
  id
  supported_major
  parse_payload(bytes) -> extension_model
  validate(extension_model, workbook_view) -> diagnostics
  formula_functions() -> functions
  renderers() -> renderers
  converters() -> converters
```

Plugins receive read-only workbook views unless an explicit user action invokes
a converter or edit command. Formula functions receive typed arguments and a
deterministic calculation context; they do not receive filesystem or network
handles by default.

The first plugin API is an in-process Rust trait plus a browser registry for
trusted compiled modules. Implementations are static or link-time host code;
there is no third-party dynamic-plugin ABI, workbook-directed fetch, automatic
installation, network capability, or subprocess capability. The registry owns
diagnostic and resource caps, orders extension diagnostics by source span and
code, and records explicit truncation rather than silently discarding results.

The first demonstration extension is `assertions@1`. Its payload consists of
newline-separated assertion lines, each `assert <target> <operator> <literal>`.
`target` is one concrete core A1 cell: unqualified in a sheet-scoped instance
and sheet-qualified in a workbook-scoped one. `operator` is one of `=`, `!=`,
`<`, `<=`, `>`, or `>=`, and `literal` is one section-11 scalar spelling with
JSON strings and the `blank` sentinel. It has no expression language,
identifiers, functions, or I/O. Assertions run after core calculation, report
failed assertions at the target, and cannot modify values. Hosts bound payload
bytes, physical lines, targets, and emitted diagnostics before parsing or
evaluation.

## 13. Import and export

Converters operate on the semantic IR, not the CST. Every conversion returns:

```text
ConversionResult
  artifact
  exact_features
  approximations
  omissions
  diagnostics with source/cell locations
```

The XLSX converter should initially target:

- sheets and their order;
- scalar cells and formulas in the portable profile;
- table regions and headers;
- named ranges;
- core styles; and
- row and column geometry.

OPC relationship parts are structurally admitted before their attributes are
interpreted. Each has one namespaced `Relationships` root and only direct,
same-namespace `Relationship` children; start/end and empty-element spellings
are equivalent. This prevents a streaming metadata pass from treating a
relationship hidden in an arbitrary wrapper as package topology. The admission
is deliberately separate from the compatibility policy for structurally direct
relationships on unconsumed parts: incomplete import metadata there may still
be ignored without accepting malformed hierarchy.

Worksheet XML is structurally admitted before its streaming semantic pass. A
part has one outer `worksheet` and one direct `sheetData`; only direct
`sheetData` rows and direct row cells can materialize the grid. The same parent
check protects `cols`/`col`, `tableParts`/`tablePart`, merged-cell declarations,
and cell value/formula children, so a local-name match under unknown markup
cannot create workbook content. Direct unsupported worksheet siblings remain
lossy rather than fatal. This admission runs after the bounded OOXML
markup-compatibility preprocessing, which intentionally unwraps valid
`mc:ProcessContent` content first.

Inline-string rich-text runs concatenate their visible `<t>` children, but
`<rPh>` phonetic runs and `phoneticPr` metadata are annotations rather than
cell text; they are omitted with explicit loss evidence. XML CDATA is ordinary
character data inside a cell's direct `<v>`, `<f>`, or inline-string `<t>` and
uses the same bounded decoding path as text. CDATA and entity references
outside the worksheet document element are rejected during structural
admission.

SpreadsheetML permits `row/@ht` and `col/@width` to contain any XML Schema
double, while Marksheet geometry requires a positive finite value. The XLSX
reader therefore accepts a finite zero (including negative zero) but does not
emit a core geometry declaration for it. It records a dimension-specific
omission independently of unsupported `hidden`, `bestFit`, or other dimension
attributes, and applies the same policy when zero appears without `hidden`.
Negative and non-finite dimensions remain invalid-package errors; the reader
does not infer individual zero geometry from worksheet-level defaults.

OOXML table geometry is normalized before table materialization. The parser
validates the unsigned `headerRowCount` and `totalsRowCount` attributes plus
the minimum range height they require. A header count other than one degrades
the source table to ordinary worksheet cells, since otherwise a data row could
be invented as a Marksheet header. Any resolvable current-row references in
that source range are translated to same-row A1 cells with formula-loss
evidence so the ordinary blocks preserve their calculation without retaining a
reference whose table context no longer exists. For a
supported header, the importer treats
`totalsRowCount` as authoritative regardless of `totalsRowShown`, subtracts
those bottom rows from the destination table range, and records
`table_totals` loss. Because dense table cells, the table-cell exclusion set,
calculated-column fill ranges, and scalar-outcome retractions all use that
reduced range, totals cells and their styles fall through the ordinary block
and style paths. A bounded pass over those totals cells translates each
portable current-row structured-reference AST node to typed `#VALUE!`, retracts
the formula's first-pass exact evidence, and records formula translation. The
surrounding expression stays live, preserving `IFERROR` and lazy-branch
semantics while removing references whose Excel row context no longer exists.
If the first pass already reported shared, array, or data-table mode loss at
that cell, that independent approximation remains alongside the AST-translation
outcome rather than being retracted with a superseded exact translation.
A zero count with `totalsRowShown="0"` is report-neutral.

Formula parsing precedes final table materialization, so the XLSX reader makes
a second, late current-row-context pass after table and name identifiers are
final. It retains a `[@Header]` node only for a retained table data-row formula
or a table-column fill, with a matching optional table qualifier and exact
header; all other placements (ordinary blocks, table headers, wrong tables, and
missing headers) replace only that node with `#REF!`. The XLSX importer emits
only table-column calculated fills today. If it ever emits a coordinate fill,
it must first derive an owning retained table-data context rather than applying
this importer-specific rule globally. This keeps `IFERROR` and lazy branches
live while preventing a workbook that parses but immediately fails Marksheet
current-row validation. A changed calculated column also retracts its
now-superseded exact body-cell formula outcomes while preserving independent
array/shared/data-table loss evidence, and reports the replacement at the
table-column source location.

The XLSX adapter owns a typed structured-selector codec rather than copying
bracket text between formula dialects. Excel apostrophe-escapes `'`, `[`, `]`,
`#`, and `@`, while Marksheet doubles only `]`; decoding the complete Excel
atom before formatting portable source keeps `['#Items]` a column instead of a
quoted header spelling. The codec recognizes the equivalent simple forms `[]`,
`[[Header]]`, `[@[Header]]`, `[[#Data],[Header]]`, and
`[[#This Row],[Header]]`; unsupported composite selectors and Marksheet-kind
ambiguities intentionally flow through existing cached-snapshot or typed
replacement reporting. The same codec renders formulas, table fills, and
defined-name table-column targets on export, prefixing every Excel-special
header character and rejecting empty or edge-space selectors when a formula or
name target requires one. Formula string limits check again after selector and
identifier rewrites.
Readability spaces inside Excel selector bracket levels are normalized, so
`[ Amount ]` and `[[#Data], [ Amount ]]` select `Amount`; they do not authorize
literal edge-space headers.

Table-header resolution prefers the exact declaration spelling, then one
unique Unicode-lowercased match, and canonicalizes the retained portable
header/name target to the declaration. If that formula canonicalization would
retype a portable Column as a region or current-row selector, it lowers that
node to `#REF!` instead; typed name targets retain their column kind. Folded
duplicates are rejected rather than guessed.

Excel calculated-column declarations also require a distinct conservative
pass. A bare `[Header]` or `table[Header]` can be implicit intersection in
Excel but means a Marksheet table range, so the importer does not materialize
such a declaration as an exact fill. It removes the fill, rewrites structured
column nodes in retained body formulas to typed `#REF!`, and reports the loss
at the table-column source while leaving enclosing portable expressions live.
Only physical formula-bearing body cells are reconstructed; scalar-only cells
are never invented as formulas, and synthesized bare-selector cells use the
same A1-copy rewrite as Excel's row fill while reusing the source formula-count
budget. Explicit `@` current-row selectors remain eligible for the ordinary late
context check.

An empty table `autoFilter` may name either the source range including totals
or the reduced header-and-data range: both shapes occur in conforming and
widely generated packages, and neither carries retained filter semantics.
Other filter ranges are reported separately, while filter or sort children
retain their existing omission.

Currency style validation is centralized in `marksheet-model` over a checked-in
SIX ISO 4217 List One plus List Three snapshot published on 2026-01-01. The
snapshot contains the exact 307-code Draft 0.1 union, including historical,
fund, metal, and special-purpose assignments; it is shared with the independent
Python conformance consumer and is never fetched at runtime. Source parsing and
edit transactions require an exact uppercase member. When an OOXML currency
section itself spells an alphabetic code, the XLSX importer uppercases that
three-letter token before applying the same predicate; it does not promote an
arbitrary symbol or literal text to a currency code.

XLSX fill parsing retains the pattern kind independently of its foreground
color. Only a supported `solid` pattern lowers that color to the flat core
`fill`; `none` or a missing pattern ignores inert foreground metadata, and an
unsupported pattern never becomes a false solid. The conventional unused
`gray125` fill-table sentinel remains report-neutral, while a `cellXfs` record
that references it gets one precise `xlsx_style_pattern_fill` omission and no
destination fill.

Macros, external links, unsupported formula functions, advanced conditional
formatting, pivots, and charts must appear in the conversion report.

The XLSX reader normalizes absent formula `t` and explicit `t="normal"` to the
same ordinary formula path. It admits only `shared`, `array`, and `dataTable`
as additional modes; any other mode is malformed package input. `ca` on every
recognized mode and `aca` on an array are parsed as Boolean recalculate hints
and are report-neutral because the calculator always recomputes formulas.
`xml:space` is validated by one shared rule rather than a formula-only one:
`default` and `preserve` are accepted and anything else is malformed package
input, on `<f>` bodies and on worksheet and shared-string `<t>` text runs
alike. Neither value changes what is stored, because both formula bodies and
text content are read verbatim. A bare unqualified `space` attribute is a
foreign attribute that merely shares the local name, so it is never accepted as
the XML declaration and reports `unsupported_worksheet_attributes`, or
`xlsx_shared_string_unsupported_attributes` in the shared-strings part.
Mode-specific storage attributes (`si` shared-only; `ref` for shared,
array, and dataTable; `dt2D`/`dtr`/`r1`/`r2`/`del1`/`del2` dataTable-only) are
allowlisted under their own mode, where formula-level outcomes rather than
generic attribute losses carry their fidelity; an out-of-mode occurrence still
reports `unsupported_worksheet_attributes`. `bx` is deliberately not
allowlisted: assigning a value to a name is
outside the core formula model, so it remains an `unsupported_worksheet_attributes`
loss rather than silently becoming exact metadata. The hard rejections on a
formula record — an unrecognized mode, a non-Boolean `ca`/`aca`, a non-lexical
`xml:space` — carry the enclosing cell's reference, as the scalar-cell arms
do; the attribute losses above stay at part granularity.
The mode is decided once, by the element recorder that also inventories the
element's fidelity, and handed to the cell path, so the mode rules have a
single site rather than two that can drift apart.

The calculator never consumes XLSX formula caches. As an import-only recovery,
the XLSX reader may materialize an explicitly present direct `<v>` on an
ordinary formula cell, an identified shared-formula group master whose body is
not portable-a1@1-compatible, or a strict single-cell `t="array"` master whose
formula is not portable-a1@1 compatible, as a typed scalar snapshot. An
identified shared master has `t="shared"` and a valid `si` group index; a
missing or malformed `si` stays on the conservative formula-rejection path. A
shared master recovered this way is never selected as the source of its group,
so each follower retains only its own direct cached snapshot and its own loss
outcome. A strict array master has a finite in-grid A1 `ref` and occupies the
range start. A compatible single-cell array remains a live formula. A strict
multi-cell array master with a direct cache is always frozen: the reader
materializes its master cache and retains the stored follower scalars without
modeling an array group or spill. It records one lossy `portable_formulas`
replaced outcome at the array range, including when the body is otherwise
portable. Missing, malformed, out-of-grid, or non-master `ref` values, nested
non-direct `<v>` values, and an absent cache use the conservative ordinary
formula path.

An OOXML `t="dataTable"` record is a what-if result grid rather than a portable
formula body. The importer never makes its `<f>` text live, even if that text
looks portable: `r1`/`r2` are repeatedly substituted across Excel's result
grid, a calculation mode Marksheet does not model. An explicitly present direct
`<v>` (including `<v></v>`) is retained as a typed scalar snapshot through the
ordinary scalar/date coercion path; an absent or nested non-direct `<v>` becomes
`#NAME?`. A finite in-grid `ref` whose start is the formula cell is a strict
data-table master solely for locating one lossy `portable_formulas` replacement
at its range; malformed or non-master references report at that cell. The
reader does not infer a data-table group, fill, dependency, or input semantics
from `ref`, `r1`, `r2`, `dt2D`, `dtr`, `del1`, `del2`, or `ca`; stored follower
values remain normal scalar cells. Re-export writes retained values normally,
never reconstructing `t="dataTable"`.

All authorized snapshots retain normal scalar and date/number-format coercion,
and distinguish an empty present `<v></v>` (which follows the normal scalar
coercion rules) from an absent cache (the formula's normal replacement error).
They are not calculator caches or exceptions to malformed Marksheet formula
validation; they produce scalars in the imported IR. A portable table
calculated-column may still materialize as an `@fill` that owns every body cell;
when that supersedes a body snapshot, the reader retracts the stale
snapshot/coercion events and records a lossy formula replacement at that cell
or array range instead. A data-table formula-loss outcome stays in the report:
it documents discarded what-if semantics, not a scalar cache that the fill may
supersede.

The XLSX reader maps direct `t="e"` values through the core error model first.
The exact Excel-only spellings `#NULL!`, `#GETTING_DATA`, `#SPILL!`, `#CALC!`,
`#FIELD!`, `#BLOCKED!`, `#CONNECT!`, `#UNKNOWN!`, `#BUSY!`, `#PYTHON!`, and
`#TIMEOUT!` are deliberately a closed import-only compatibility set: each
becomes `Value::Error(CellError::Value)` and records one per-cell lossy
`scalar_cells` outcome naming the original token and `#VALUE!` replacement.
That retains Error propagation and lets re-export use a native XLSX error cell
without pretending Marksheet has the distinct Excel category. Other, empty,
or case-variant `t="e"` values remain package rejections; neither `CellError`
nor the portable formula lexer accepts these spellings. A supported formula
still ignores any cached error, while an unsupported formula recovered from a
listed cached error records both its existing formula replacement and the
scalar compatibility loss. Calculated-column fills retract the scalar outcome
when they replace that body cell, as for other scalar coercions.

The 1900-system interval `[60, 61)` is the one calendar-coercion exception:
Excel assigns it to the fictitious 1900-02-29, which Marksheet must not invent.
After ordinary style recognition identifies a `date` or `datetime` cell, the
reader materializes that finite value as `Value::Number` under the imported
style and records one serial-specific lossy `scalar_cells` outcome at the cell;
unrelated style-normalization outcomes remain separate. A calculated-column
`@fill` that later takes ownership of that body cell retracts this stale
coercion outcome with all other replaced scalar evidence (and any superseded
formula-cache snapshot). The exporter then writes the retained number under
that recognized date or datetime style. Serial 59, serial 61 and later, and all
1904-system serials retain ordinary date/datetime conversion.

For every other eligible numeric date or datetime serial, the reader rounds the
fractional day to Marksheet's nanosecond precision before calendar construction.
If the rounded fraction is a full day, it increments the serial day and uses
midnight, avoiding an invalid hour 24. That normal carry does not expand the
fictitious-date policy: the binary64 immediately before serial 60 remains
1900-02-28 23:59:59.999999999 and receives ordinary conversion.

An XLSX `t="d"` value is an ISO 8601 date, time, or datetime (ISO 29500-1
§18.17.4); the schema types `<v>` as `ST_Xstring`, so the reader validates
against Marksheet's own scalar profile rather than a schema datatype.
Recognition is delegated to `Value::parse_strict`, as the CSV reader already
does, so XLSX import cannot admit a completed value that authored source
rejects. A
date-only value therefore uses the authored date profile: the hand-rolled field
split it replaced admitted `+013-05-24` as year 13, and normalized unpadded and
sign-prefixed fields instead of rejecting them.

A datetime's offset is optional — §18.17.4 defines the content as a local
date and time and is silent on offsets — and ISO 29500 Strict writers
routinely omit it. The reader completes an offsetless spelling with `Z`, the same UTC
assumption `excel_serial` already makes for a format-dated number, and records
one approximated `scalar_cells` outcome at the cell, because a Marksheet
datetime stores its offset as part of the value. A stated offset assumes
nothing and records nothing; the numeric serial path already records the same
shape of per-cell approximation at the same cell for its format-driven
reinterpretation. The `24:00:00` end-of-day spelling, with an absent or
all-zero fraction, carries into the next day's midnight, the same
carry the serial path applies to a fraction that rounds to a whole day; a carry
that leaves the supported calendar is reported as a range failure rather than a
spelling failure.

Once those two spellings are completed, the remaining boundaries are the scalar
profile itself. The host RFC 3339 parser is more permissive in four ways that
are now package rejections: a `:60` leap second at a month boundary, a tenth
fractional-second digit that it silently truncates, a lower-case `t` or `z`,
and an arbitrary date/time separator byte. Its offset bounds already match the
profile, which is itself wider than `xsd:dateTime`'s ±14:00, so a
representable out-of-schema offset is admitted exactly.

`iso_datetime_cell_text` in the exporter completes the codec: a UTC offset is
written in §18.17.4's offsetless local spelling — `Rfc3339` already normalizes
the fraction to its minimal digits and spells UTC as exactly the trailing `Z`,
so dropping that suffix is the whole difference — and the reader's completion
rule turns the pair back into the identical value, which is why no scalar-cell
loss is reported for it. Reporting one would make `--strict` refuse every
workbook holding a datetime, and would claim a loss that a re-import disproves.
The trade is moved, not eliminated: the reader cannot tell the exporter's own
spelling from a foreign producer's, so re-importing a Marksheet-written UTC
datetime workbook carries one assumed-offset approximation per datetime cell,
and `--strict` refuses that re-import even though the values are identical.
A non-UTC offset is written verbatim rather than shifted to UTC, and a `Date`
stays date-only. Measured consumers split on the two spellings: calamine reads
the offsetful one as a plain string but the offsetless one as a datetime, while
openpyxl parses both and silently drops any offset. Three residual gaps are
tracked separately: `t="d"` is Strict-only — Transitional `ST_CellType` omits it
(ECMA-376 Part 4 §15.8.3) — while the exporter writes Transitional packages;
ECMA-376 bounds dates to `0001-01-01`–`9999-12-31` while Marksheet's scalar
profile starts at year `0000`; and §18.17.4 recommends at most three
fractional-second digits with a `9999-12-31T23:59:59.999` ceiling, while
Marksheet preserves up to nine digits exactly.

A bare time, and a datetime at minute accuracy such as `2013-05-24T18:00`, are
recognized separately and rejected as `UnsupportedPackage` rather than
`InvalidPackage`: openpyxl with `iso_dates=True` writes `<v>18:00:00</v>` for a
`datetime.time` value, and the core model simply has no time scalar to hold it.
That recognizer stays narrow so a garbled value is still reported as a
malformed package. A bare `24:00:00` is left malformed: no producer emits it,
and unlike the datetime spelling there is no date to carry into. Every cell-level rejection on this path carries the cell
reference, as the sibling error-token arm does.

A `t="b"` value is a Boolean restricted in prose — `<v>` is string-typed
there too — so the reader routes it through the same `parse_bool` helper as every Boolean attribute in the package: `0`, `1`,
`true`, and `false` are exact scalars, and nothing else is accepted. Office
itself writes only `0` and `1`.

Sheet-scoped XLSX defined names are recovered through scope-aware promotion,
because Marksheet's core has only workbook-scoped names. Workbook names claim
their stable IDs first. Every local name then receives a distinct generated ID
that includes its sheet scope and never reuses the bare source spelling. While
reading a worksheet, its local IDs overlay the global formula-name map, so a
same-spelled local shadows the global only on its owning sheet. The formula
translator also recognizes quoted and unquoted `Sheet!Name` references, maps
them to the referenced sheet's local ID, and removes the qualifier that the
promoted workbook name no longer needs. This lookup is atomic: if the
referenced sheet has no such local, the qualifier and name remain together on
the unsupported-formula path rather than letting the caller's local overlay or
a same-spelled global capture the trailing word. If a generated local ID later
collides with a table ID learned from the worksheet relationships, the importer
assigns a new ID and uses the typed formula rewriter across cells, tables, and
fills. The same delayed repair applies when the Marksheet ID assigned to a
global defined name collides with a retained table ID. Identifier-like tokens
already present in formulas are reserved from either replacement-ID allocator.
Formula translation also preserves `#NAME?` semantics when an
otherwise-unresolved bare token happens to equal an initial generated local or
normalized global ID. Thus promotion and name normalization never make an
unrelated formula begin resolving, and the importer never rejects valid source
because of its own temporary spelling. Before applying that guard, a preflight
of worksheet table relationships translates a bare XLSX table display name to
the table's typed `[#Data]` reference, preventing it from being mistaken for a
same-spelled generated name.

A table-relationship preflight also admits the complete table topology before
formula translation or table materialization: every worksheet `tablePart` ID
and every resolved table target is unique, and the full OOXML table rectangles
(including totals rows) are pairwise disjoint on their worksheet. A duplicate
or overlap is an invalid-package error at the relevant worksheet relationship
or table part rather than a lossy conversion or an IR that later fails
footprint validation.

A representable fully absolute local cell, fully absolute finite range, or
table-column target becomes an ordinary Marksheet `Name`, with one
`named_ranges` approximation disclosing the scope widening. An unqualified
fully absolute finite A1 target is bound explicitly to the local name's owning
sheet. Relative and mixed A1 targets are omitted because Excel resolves them
from the caller while a Marksheet `NameTarget` is fixed. Any unrepresentable
target follows the existing
per-name omission path, and only formulas whose Excel lookup selected that
local ID are replaced with `#NAME?`; a same-spelled global remains live on
other sheets. Case-insensitive duplicates are fatal within one local scope,
while equal spellings in different sheets or between a sheet and the workbook
are valid and map to distinct IDs. A source defined-name spelling that collides
case-insensitively with a table display name remains a package namespace
conflict, independent of the generated ID and even if the table later degrades
to plain cells.

A defined-name target's kind follows its A1 spelling in both directions, the
same rule `SPEC.md` states for references: `$A$1` is a named cell, while
`$A$1:$A$1` is a one-cell named range that still yields `#VALUE!` in scalar
position. Every core writer of a name target keeps the `:` even when both
endpoints are the same cell — the XLSX exporter, the `.ms` serializer, the
`SetNameTarget` edit, and the canonical formatter — so a Marksheet range name
cannot return from an export, a serialization, an edit, or a reformat as a
cell. The viewer's set-name-target surface reads the kind off the name it is
retargeting rather than off the selection's cardinality, because its selection
is a bare range that carries no kind: a one-cell selection leaves a range name
— and a table-column name, which the calculation layer also reads as an area —
spelled as a range, an existing cell name stays a cell, and only a name being
pointed somewhere for the first time defaults to a cell. A file in which Excel canonicalized the
target to `$A$1` imports as the cell that spelling now means, and a file that
spells a scalar name `$A$1:$A$1` imports as the range that spelling means, so a
formula using it in scalar position reports `#VALUE!` where Excel coerced it.

A defined name whose target Marksheet cannot express — a whole-column or
whole-row range, a multi-area target, a reference to an unknown sheet or table,
or any other non-finite A1 shape — is an omission of that one name, not a
package-level failure: the rest of the workbook still imports, and the omitted
name gets its own `named_ranges` omission entry. Because the portable evaluator
would resolve a reference to a name that no longer exists as `#NAME?`, and an
unresolved name reference cannot be written back to XLSX, a formula that reaches
an omitted name is replaced with `#NAME?` — a cell formula becomes the typed
error value and a fill becomes `=#NAME?` — with a `portable_formulas` replaced
outcome per affected cell, table column, or fill range. That replacement is the
only formula outcome the affected location keeps: names resolve after every
sheet has been read, so the substitution retracts the translation the first pass
recorded for the same formula rather than leaving the report claiming both.
Package-level defects such as malformed XML, duplicate case-insensitive names,
or a source defined-name spelling that collides case-insensitively with a raw
table display name remain conversion failures, even when the table itself was
omitted or the name's own target is unimportable. A collision created solely by
the final Marksheet name-ID assignment is instead repaired deterministically
and reported as a name approximation.

Reaching a name at all requires rewriting the formula body. Excel spells sheet
labels and defined names case-insensitively, while portable-a1@1 requires the
exact lowercase identifier, so importing a formula translates both to the
identifiers the importer assigned — including for a name whose target was
omitted, which keeps owning its identifier so its callers can be recognized. A
word that opens a call or a structured selector is a function or a table, not a
name reference, and is left alone. A calculated-column body that still cannot be
parsed as portable-a1@1 costs that column its `@fill` and nothing else: the
column keeps the values Excel cached, and the import records a
`portable_formulas` replaced outcome, the same treatment as a body that parses
but leaves the portable profile.

Opening bare CSV is ordinary Marksheet parsing and uses the specified implicit
`sheet1` workbook. CSV export from an extended workbook still requires the
caller to select one sheet and range or one named table; there is no honest
default that flattens an arbitrary multi-feature workbook into one CSV.

A written CSV artifact is itself a bare CSV document, so the exporter keeps it
selecting that form. It quotes the first record's first field when it begins
`#!marksheet` or U+FEFF, a one-field first record whose spelling carries a
qualified U+2502, and a one-field second record that would otherwise complete
a Markdown-table signature — judged against the actually emitted first record
and applied only when quoting withdraws the signature. It refuses a value
containing a carriage return, for which bare CSV has no escape at all: a
quoted carriage return is the literal byte, which is not a valid line ending.
It also refuses an artifact whose first two physical lines still present the
Markdown-table signature, which a quoted multiline first record can carry and
no quoting can withdraw. The CLI additionally reparses every CSV artifact as
bare CSV before atomic replacement, as it does for visual exports.

The converter also exposes `GridExportSelection`, `export_aligned_grid`, and
`export_markdown_table`. They share the bounded rectangle projection used by
CSV export, materialize finite fills at their source coordinates, relocate
portable A1 formulas with the selected rectangle, and emit source-form-specific
`marksheet-conversion@1` descriptors. A selected export rejects any formula
reference that is not a cell or finite A1 range wholly inside the selected
rectangle on its selected sheet; same-sheet qualifiers are renamed to the
implicit `sheet1`, while cross-sheet, name, and structured references cannot
be represented honestly. The command targets
are exactly `aligned-grid` and `markdown-table`. An implicit source defaults to
its complete A1 block; an extended source requires `--table` or `--sheet` plus
`--range`. Both targets default to `.ms`; when that would equal an `.ms` input,
the CLI uses `.aligned.ms` or `.markdown.ms` instead.

Visual export is incremental under `max_output_bytes`, checks cell, formula,
and decoded-string budgets before expansion, and reparses the generated bytes
before atomic replacement. Markdown transport escapes only backslash and pipe
and refuses values its profile cannot represent. Aligned transport uses JSON
whole-cell quoting for edge whitespace, controls, U+2502, reserved first-cell
markers, and first-row commas that could otherwise select CSV.

The concrete public report is `marksheet-conversion@1`. It distinguishes
`exact`, `approximated`, `omitted`, and `unsupported` feature outcomes and
derives `lossless`, `lossy`, or `unsupported` fidelity from them. A report never
states two outcomes for the same feature at the same location: a converter that
learns only in a later pass that an earlier decision no longer holds — a formula
first translated, then destroyed once a defined name turned out to be
unimportable — retracts the superseded outcome and its diagnostic before
recording the replacement, and fidelity is rederived from what survives. The
finalized report sorts `exact` ahead of `approximated`, so a stale claim left
next to a true one would be the first a consumer reads. XLSX package
writers use deterministic ZIP/XML construction (fixed order, timestamps,
relationship IDs, and attributes) so reproducibility is testable. Import
limits cover compressed and expanded archive size, members, XML nesting,
worksheets, cells, styles, shared strings, and formulas. The converter never
silently truncates an archive or chooses a CSV worksheet/range on the caller's
behalf.

## 14. Diagnostics

Every diagnostic contains:

```text
code
severity: error | warning | info
message
primary source span
related source spans
sheet and cell context, when available
suggested fix, when safe
```

Diagnostic codes are stable public identifiers such as:

```text
MS1001 unsupported_format_version
MS1204 non_rectangular_block
MS1302 overlapping_footprints
MS2101 unresolved_name
MS2303 formula_cycle
MS3101 required_extension_unavailable
MS3103 undeclared_extension_instance
MS3201 assertion_failed
MS3202 assertion_payload_invalid
MS3203 assertion_resource_limit
MS4101 conversion_resource_limit
MS4102 conversion_loss
MS4103 csv_selection_required
MS4104 csv_import_target_required
MS4105 conversion_rejected
MS4106 tabular_selection_invalid
```

Messages may improve without breaking clients; codes and structured fields are
the API.

## 15. Testing strategy

### 15.1 Format conformance

Each fixture includes source, expected diagnostics, and a normalized JSON
projection of the workbook IR. Both valid and invalid cases are required.

### 15.2 Formula conformance

Each formula case defines inputs, formula, expected typed result or error, and
profile version. Edge semantics must be fixtures before they become normative
prose.

### 15.3 Round-trip tests

For every valid fixture:

- parse then lossless-save with no edits is byte-identical;
- parse then canonicalize is idempotent;
- canonicalize then parse produces the same semantic projection; and
- a one-cell edit changes only the expected source span and necessary CSV
  quoting.

### 15.4 Property and fuzz tests

Use generated coordinates, CSV fields, formulas, Unicode strings, and opaque
extension payloads to test scanner and parser invariants. Fuzz inputs must cover
multiline quoted fields and adversarial `@end` placement.

### 15.5 Differential tests

Run the portable formula corpus through the reference engine adapter and at
least one independent implementation. Differences remain explicit test
failures until the profile defines the behavior.

### 15.6 Performance tests

Track:

- parse throughput and peak memory;
- time to first visible grid region;
- one-cell incremental recalculation latency;
- one-cell source patch latency;
- large sparse coordinate behavior; and
- Wasm bundle size and startup time.

Performance fixtures should include many small blocks, one large table, distant
sparse blocks, deep dependency chains, and wide fan-out formulas.

## 16. Delivery milestones

### Milestone 1: Parser proof

- lossless scanner and CST;
- semantic workbook IR;
- example and invalid fixtures;
- `marksheet check`; and
- canonical formatter.

### Milestone 2: Calculation proof

- formula parser/profile fixtures;
- calculation-engine adapter spike;
- named ranges, structured references, and fills; and
- incremental dependency updates.

### Milestone 3: Editing proof

- source patch API;
- transactional reference updates;
- byte-identical no-op round trips; and
- semantic diff prototype.

### Milestone 4: GUI proof

- Wasm binding;
- virtualized multi-sheet grid;
- formula and style editing; and
- local-file open/save with external-change protection.

### Milestone 5: Interoperability proof

- XLSX import/export with conversion reports;
- selected-table and selected-range CSV conversion;
- exact-ID trusted extension-host prototype with `assertions@1`; and
- second independent parser against the conformance corpus.

### Milestone 6: Coding-harness proof

- [x] stable versioned JSON output and exit codes for CLI automation;
- [x] `inspect`, `get`, source-aware `set`, and table-row append commands;
- [x] canonical portable skill with concise references and examples;
- [x] bounded workspace-local structured-tool server;
- [x] thin Codex and Claude Code packages referencing the canonical assets; and
- [x] one executable seven-task corpus shared by both harness profiles,
  covering authoring, editing, calculation, diagnosis, and conversion.

## 17. Decisions deferred by Draft 0.1

The following choices should be made through prototypes rather than embedded in
the format prematurely:

- final calculation engine;
- GUI framework and desktop shell;
- text-buffer or rope implementation;
- spatial and interval index libraries;
- dynamic plugin ABI;
- tool-server protocol SDK and transport;
- Python binding library and API shape; and
- packaging for directory-mode workbooks.

Deferring these choices does not defer the architectural boundaries they must
respect: lossless source, independent semantic IR, calculation adapter, safe
extension host, and minimal source patches.
