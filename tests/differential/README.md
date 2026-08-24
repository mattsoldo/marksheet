# Independent Python formula oracle

This is the first calculator differential slice. `python_oracle.py` is a
Python standard-library-only implementation: it does not import Rust source,
invoke the Marksheet CLI, use Wasm/FFI, consume generated bindings, or reuse a
production parser or evaluator. The wrapper invokes Python in isolated mode,
without bytecode output or user-site packages.

It consumes only these raw formula fixtures:

- `tests/formula/eval/operators.json` (30 cases)
- `tests/formula/eval/aggregation_logic.json` (28 cases)

The runner validates the exact fixture document/case/value shapes, duplicate
IDs, and expected per-fixture case counts before evaluating. The fixed filename
and count contract is the versioned selection for this first slice: an addition
or removal fails until the scope is deliberately reviewed. It then accounts for
every discovered case and fails if discovered and executed IDs differ.
Unsupported input is an explicit failure; there are no skips or generated
reference results.

The intentionally bounded grammar covers typed literals, scalar A1 cells,
rectangular A1 ranges, function calls, unary signs, `^`, `*`, `/`, `+`, `-`,
`&`, and the six comparison operators. It evaluates the aggregation functions
`SUM`, `AVERAGE`, `MIN`, `MAX`, `COUNT`, and `COUNTA`; `DATE`; and lazy
`IF`, `IFERROR`, `AND`, `OR`, and `NOT`. The implementation observes the
selected profile's scalar/range boundary, row-major range traversal, leftmost
error behavior, and binary64 result comparison (including the sign bit).

Host bounds are deliberately small: 128 KiB per fixture, 64 selected cases,
512 characters and 256 tokens per formula, 64 supplied cells per case, and
1,024 cells per range. A fixture that exceeds a bound fails visibly rather than
being truncated.

Run it from the repository root:

```bash
bash tests/differential/validate.sh
```

# Independent Python CSV oracle

This is the second differential slice. Unlike the formula oracle above,
`csv_oracle.py` does not reimplement RFC 4180 from scratch: its independent
reference is Python's own standard-library `csv` module, run with
`strict=True` over `io.StringIO(text, newline="")` so CRLF and lone CR reach
the reader untranslated. That is still independent of Marksheet in every
sense that matters here — different language, different codebase, a
separately maintained parser — even though it is not hand re-derived from the
RFC the way the formula evaluator is hand re-derived from the calculation
spec.

Two independent hand-written CSV parsers exist in the Marksheet source tree:
`marksheet-syntax`'s bare-CSV scanner (reached through `marksheet check` and
`marksheet get`) and `marksheet-convert`'s CSV importer (reached through
`marksheet convert --to marksheet` with explicit `--sheet/--label/--range`
selectors, which is the only invocation that reaches it directly rather than
through the scanner's bare-CSV promotion). This slice drives the CLI, not
Rust source, Wasm/FFI, or generated bindings, and exercises both parsers; it
also cross-checks their accept/reject decisions against each other wherever
the CLI can reach both, per case.

Unlike the formula oracle, this slice needs a **built `marksheet` binary**.
`validate.sh` does not build one itself — matching `test-corpus/gate.py`'s
convention, a missing binary is a clean, hinted failure
(`csv_oracle.py`'s `resolve_binary`, checking `target/release/marksheet`
then `target/debug/marksheet` then `$MARKSHEET_BIN`) rather than an implicit
build. In CI, this script runs in the `core` job immediately after the
release build the real-world corpus gate step already performs, so it reuses
that binary at no extra build cost; it deliberately does not run in the
`fixtures` job, which never builds the CLI at all. Pass an explicit binary
with `--marksheet-bin` if the default search order doesn't find the one you
want.

## The allow-list contract

Every accept/reject decision and every accepted grid (once both parsers'
JSON output is normalized to decoded field text — see "Grid comparison
scope" below) must either exactly agree with the oracle, or fall into one of
exactly these seven named classes. An unclassified divergence fails the run:

- **MS1002** (BOM forbidden) — Marksheet rejects any UTF-8 byte-order mark;
  Python's `csv` module has no opinion on one and would happily accept it as
  a literal U+FEFF prefix on the first field.
- **MS1003** (UTF-8 strict) — both reject invalid UTF-8, but Python raises
  before ever reaching `csv`, so this class is really an assertion that
  Marksheet's specific rejection reason is UTF-8, not something else.
- **MS1102** (RFC 4180 quoting strictness) — the two shapes that actually
  produce this divergence are a bare quote appearing anywhere inside an
  *unquoted* field (Python's `csv.reader` only rejects a quote that opens a
  field and is never properly closed — a quote elsewhere in an unquoted
  field is just literal data to it), and a bare carriage return that is not
  part of a CRLF pair, including one embedded inside an otherwise
  well-formed quoted field, where Python preserves it literally. Two other
  malformed-quoting shapes covered by the adversarial corpus — quote-then-
  junk after a closing quote, and an unterminated quoted field — are *not*
  divergences: Python's `csv.reader(strict=True)` already rejects both
  itself, so those cases land as both-rejected agreements
  (`check_reject_reason_precision` additionally asserts Marksheet's own
  rejection reason is quoting, i.e. MS1102, in exactly that situation).
- **MS1204** (rectangularity) — Marksheet requires every record to have the
  same field count; Python's `csv.reader` does not care.
- **blank-record-retention** — a wholly blank physical line decodes to `[]`
  in Python but to one blank field, `[""]`, in Marksheet (SPEC.md's bare-CSV
  form always has "at least one field" per record). This only *stays* an
  accept/accept-with-differing-content case in a single-column document;
  next to any wider record it becomes an MS1204 rejection instead, which is
  a different instance of the class above, not a new one.
- **quoted-crlf-normalization** — a CRLF embedded inside a quoted field
  decodes to a literal `\r\n` under Python but is normalized to `\n` by
  Marksheet (SPEC.md:507-508's deliberate choice). Detected precisely: the
  two field values must be equal after exactly that one substitution.
- **source-form-selection** — SPEC section 2 picks a document's source form
  (extended/`.ms`, aligned-grid, Markdown-table, or bare CSV) from the whole
  document before any CSV-dialect question is asked. A bare CSV document
  whose unquoted first field begins with `#!marksheet` (SPEC 5.1), or whose
  first physical line carries a qualified aligned-grid delimiter or a
  Markdown header/delimiter-row pair, is answering a different question
  entirely — RFC 4180 fidelity does not apply to it one way or the other.
  These cases are exempted from grid/accept-reject comparison rather than
  forced through it (see the three dedicated adversarial cases, and the
  `looks_like_non_csv_source_form` fuzz-tier guard, which is deliberately a
  cheap, over-conservative proxy for the real sniff rather than a full port
  of it).

One additional case is asserted separately, deliberately **outside** this
seven-class contract rather than stretched to fit inside it: completely
empty input. SPEC.md section 5.1 requires Marksheet to reject it ("MUST
contain at least one record and one field"), but Python's `csv` module does
not consider zero rows an error at all. That is a genuine Marksheet
structural requirement, not an RFC 4180 dialect question, so
`check_empty_input` asserts it directly (and by exact SPEC-citing message
substring on both parsers) instead of laundering it through the allow-list.

## Grid comparison scope

Grid comparison is deliberately scoped to CSV *framing* — quotes, commas,
newlines — not scalar-type inference. Every corpus field is written (or, for
the fuzz tier, generated) to start with a lowercase ASCII letter, so
`Value::from_csv_field` always classifies it as `blank` or `text` verbatim;
a field that decoded to any other kind would mean a corpus case broke that
invariant, and the harness treats it as a hard error rather than silently
comparing the wrong thing. Marksheet's scalar interpretation of already-
decoded CSV field text is a separate, already-tested concern.

## Corpus

- **Adversarial** (`csv_corpus/adversarial.json`, 89 cases): hand-authored,
  covering doubled/escaped quotes, unterminated and malformed quoting, a
  bare quote inside an unquoted field, every LF/CRLF/lone-CR combination
  (including embedded in quotes), NUL and control bytes, the BOM in several
  positions, invalid UTF-8 (six cases stored as hex, since invalid UTF-8
  cannot be represented as a JSON string), multibyte content including
  U+2502 and an emoji, whitespace around quotes, ragged records, blank
  interior/trailing/leading records, empty fields and records, trailing-
  newline presence and absence, and the three source-form-selection cases.
  Every case is authored directly in this repository; no third-party bytes
  are vendored (an earlier plan to vendor the csv-spectrum corpus was
  dropped — no LICENSE file ships with it, its `_crlf` fixtures do not
  actually contain CR bytes in git without `.gitattributes` checkout
  materialization, and its `location_coordinates` fixture is internally
  contradictory).
- **Seeded fuzz** (generated in `csv_oracle.py`, not stored): four
  independently seeded streams (general, quote-heavy, newline-heavy,
  multibyte-heavy), alphabet-weighted toward quote, comma, CR, LF, and
  multibyte units — 20,000 cases, of which 18,185 reach the binary for a
  full comparison against the oracle. The remaining 1,815 (~9%) are
  short-circuited by `looks_like_non_csv_source_form` before that
  comparison — that proxy intentionally trades some fuzz-tier precision for
  staying a cheap, approximate stand-in for the real source-form sniff (see
  its docstring), so those cases still reach the CLI for a `cli.check()`
  crash-safety call (the same treatment the three dedicated adversarial
  source-form-selection cases get) but are not cross-checked against the
  oracle's decision; the run's final tally reports the verified/proxied
  split as separate line items. Every 10th case that does reach the full
  comparison additionally cross-checks the convert/csv.rs path for internal
  consistency. The full extended `validate.sh` (both differential slices)
  runs in about ten seconds on an 8-core machine.

A structural technique borrowed from Go's `encoding/csv` `reader_test.go`
(without copying its text): where the harness can cheaply assert Marksheet's
specific diagnostic reason for a rejection, not just "some rejection", it
does — `check_reject_reason_precision` requires a Marksheet UTF-8 rejection
to be coded/worded as UTF-8, and a Marksheet quoting rejection to be
coded/worded as quoting, whenever the oracle's own reject reason is known.

Run it from the repository root:

```bash
bash tests/differential/validate.sh
```
