#!/usr/bin/env python3
"""CSV differential slice: Python stdlib `csv` versus the Marksheet CLI.

This module is the second differential slice (see `python_oracle.py` for the
first, a formula oracle). Unlike that slice, the CSV oracle is intentionally
*not* a from-scratch reimplementation of RFC 4180: this slice's independent
reference is Python's own standard-library `csv` module run with
`strict=True`, which is independent of Marksheet in every sense that matters
(different language, different codebase, a separately maintained parser) even
though it is not hand re-derived from the RFC the way the formula evaluator
above is hand re-derived from the calculation spec.

The Rust side is driven through the built `marksheet` CLI, never through Rust
source, Wasm/FFI, or generated bindings — `--marksheet-bin` (or the
`MARKSHEET_BIN` environment variable) must point at a built binary; this
script does not invoke cargo itself. Two independent hand-written CSV parsers
exist in the Marksheet source tree (`marksheet-syntax`'s bare-CSV scanner,
reached through `marksheet check`/`marksheet get`, and `marksheet-convert`'s
importer, reached through `marksheet convert --to marksheet` with explicit
selectors); both are reachable through the CLI and both are exercised here.

Every accept/reject decision and every accepted grid must either exactly
agree with the oracle, or fall into one of the seven named, allow-listed
divergence classes documented in `README.md`. An unclassified divergence is a
hard failure. One additional, separately asserted (not allow-listed) case is
carved out explicitly: completely empty input, which SPEC.md section 5.1
requires Marksheet to reject ("MUST contain at least one record and one
field") but which Python's `csv` module does not consider an error at all
(zero rows, no exception). That is a deliberate Marksheet structural
requirement orthogonal to RFC 4180 dialect fidelity, so it is checked as its
own small, explicit assertion rather than folded into the seven-class
contract.

Grid comparison is deliberately scoped to CSV *framing* (quotes, commas,
newlines), not scalar-type inference: every corpus field's decoded text is
either empty or starts with a lowercase ASCII letter, so
`Value::from_csv_field` always classifies it as `blank` or `text` verbatim
(see `cell_value_text`). Scalar interpretation of CSV fields is a separate,
already-tested concern.
"""

from __future__ import annotations

import argparse
import csv
import io
import json
import os
import random
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path
from typing import Optional

ALLOWED_CLASSES = frozenset(
    {
        "MS1002",
        "MS1003",
        "MS1102",
        "MS1204",
        "blank-record-retention",
        "quoted-crlf-normalization",
        "source-form-selection",
    }
)

# Message substrings that classify a `marksheet-convert` (csv.rs) rejection,
# which carries a single generic `InvalidCsv` diagnostic code rather than a
# distinct MS-code per reason. Checked in order; first match wins.
CONVERT_MESSAGE_BUCKETS: tuple[tuple[str, str], ...] = (
    ("UTF-8 byte-order mark", "MS1002"),
    ("BOM is not accepted", "MS1002"),
    ("must be valid UTF-8", "MS1003"),
    ("carriage return must be followed by line feed", "MS1102"),
    ("quote inside an unquoted field is invalid", "MS1102"),
    ("characters after a closing quote are invalid", "MS1102"),
    ("quoted field is not terminated", "MS1102"),
    ("CSV records must have equal field counts", "MS1204"),
)

MAX_CASE_TIMEOUT_SECONDS = 10
FUZZ_MAX_UNITS = 24
FUZZ_SEEDS_AND_COUNTS: tuple[tuple[str, int, int], ...] = (
    # (alphabet label, seed, case count) — four independently seeded streams
    # so a regression in one alphabet weighting cannot mask coverage in
    # another; totals ~20k as the corpus scope calls for.
    ("general", 0xC5F0_0001, 6000),
    ("quote_heavy", 0xC5F0_0002, 5000),
    ("newline_heavy", 0xC5F0_0003, 5000),
    ("multibyte_heavy", 0xC5F0_0004, 4000),
)
FUZZ_INTERNAL_CONSISTENCY_STRIDE = 10  # also exercise csv.rs on every Nth case


class OracleError(RuntimeError):
    """A divergence outside this slice's allow-listed contract, or a harness
    precondition failure (missing binary, malformed fixture, CLI crash)."""


# --------------------------------------------------------------------------
# The independent oracle: Python's own standard-library CSV reader.
# --------------------------------------------------------------------------


@dataclass(frozen=True)
class OracleResult:
    accepted: bool
    grid: Optional[list[list[str]]] = None
    reject_kind: Optional[str] = None  # "utf8" | "csv"
    detail: Optional[str] = None


def oracle_parse(data: bytes) -> OracleResult:
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError as exc:
        return OracleResult(accepted=False, reject_kind="utf8", detail=str(exc))
    try:
        # newline="" is the documented way to hand the csv module raw,
        # untranslated line endings; without it StringIO/file objects would
        # silently rewrite CRLF and lone CR to LF before csv ever saw them,
        # hiding exactly the divergences this slice exists to find.
        rows = list(csv.reader(io.StringIO(text, newline=""), strict=True))
    except csv.Error as exc:
        return OracleResult(accepted=False, reject_kind="csv", detail=str(exc))
    return OracleResult(accepted=True, grid=rows)


# --------------------------------------------------------------------------
# Marksheet CLI driver.
# --------------------------------------------------------------------------


def column_letters(index: int) -> str:
    """1-indexed spreadsheet column letters: 1 -> A, 26 -> Z, 27 -> AA."""
    letters: list[str] = []
    while index:
        index, remainder = divmod(index - 1, 26)
        letters.append(chr(ord("A") + remainder))
    return "".join(reversed(letters))


def parse_coordinate(coordinate: str) -> tuple[int, int]:
    letters = "".join(ch for ch in coordinate if ch.isalpha())
    digits = coordinate[len(letters):]
    column = 0
    for ch in letters:
        column = column * 26 + (ord(ch) - ord("A") + 1)
    return column, int(digits)


def cell_value_text(value: Optional[dict]) -> str:
    """Normalizes a `get` JSON cell value to the decoded-field text it came
    from. Every field in this slice's corpus is canary-prefixed (starts with
    a lowercase ASCII letter, never `'`/`=`/`#`/a digit, never exactly
    `true`/`false`) so `Value::from_csv_field` always classifies it as
    `blank` or `text` verbatim; any other kind reaching here means a corpus
    case broke that invariant, so it is a hard error, not a silent miscompare.
    """
    if value is None or value.get("kind") == "blank":
        return ""
    if value["kind"] == "text":
        return value["value"]
    raise OracleError(
        f"cell value classified as {value['kind']!r}, not blank/text; the "
        "corpus canary-prefix invariant was violated"
    )


class Marksheet:
    def __init__(self, binary: Path):
        self.binary = binary

    def _run(self, args: list[str]) -> subprocess.CompletedProcess:
        return subprocess.run(
            [str(self.binary), *args],
            capture_output=True,
            timeout=MAX_CASE_TIMEOUT_SECONDS,
        )

    def check(self, path: Path) -> tuple[bool, list[dict]]:
        result = self._run(["check", "--format", "json", str(path)])
        if result.returncode not in (0, 1):
            raise OracleError(
                f"marksheet check crashed (exit {result.returncode}) on {path}: "
                f"{result.stderr.decode('utf-8', 'replace')}"
            )
        payload = json.loads(result.stdout)
        return payload["status"] == "ok", payload["diagnostics"]

    def get_grid(self, path: Path, sheet: str, width: int, height: int) -> list[list[str]]:
        target = f"{sheet}!A1:{column_letters(width)}{height}"
        result = self._run(["get", str(path), target, "--calculated", "false"])
        if result.returncode != 0:
            raise OracleError(
                f"marksheet get failed unexpectedly for an accepted document "
                f"{path} target {target}: {result.stderr.decode('utf-8', 'replace')} / "
                f"{result.stdout.decode('utf-8', 'replace')}"
            )
        payload = json.loads(result.stdout)
        if payload["status"] != "ok":
            raise OracleError(f"marksheet get reported non-ok status: {payload}")
        by_coordinate: dict[tuple[int, int], str] = {}
        for cell in payload["cells"]:
            column, row = parse_coordinate(cell["coordinate"])
            by_coordinate[(row, column)] = cell_value_text(cell["authored"])
        return [
            [by_coordinate[(row, column)] for column in range(1, width + 1)]
            for row in range(1, height + 1)
        ]

    def convert_import(
        self, path: Path, sheet: str, label: str, range_str: str, output: Path
    ) -> tuple[bool, dict]:
        result = self._run(
            [
                "convert",
                "--to", "marksheet",
                "--sheet", sheet,
                "--label", label,
                "--range", range_str,
                "--output", str(output),
                str(path),
            ]
        )
        if result.returncode not in (0, 1):
            raise OracleError(
                f"marksheet convert crashed (exit {result.returncode}) on {path}: "
                f"{result.stderr.decode('utf-8', 'replace')}"
            )
        payload = json.loads(result.stdout)
        return result.returncode == 0, payload


# --------------------------------------------------------------------------
# Divergence classification.
# --------------------------------------------------------------------------


def classify_reject_divergence(
    ms_codes: list[str], ms_message: str
) -> Optional[str]:
    """Oracle accepted; Marksheet rejected. Returns the allow-listed class,
    or None if unclassified (a hard failure). Works for both the scanner
    path (distinct MS-codes) and the convert/csv.rs path (one generic code,
    classified here by message instead)."""
    if "MS1204" in ms_codes:
        return "MS1204"
    if "MS1002" in ms_codes:
        return "MS1002"
    if "MS1102" in ms_codes:
        return "MS1102"
    if "MS1101" in ms_codes and "exceeds the limit" not in ms_message:
        # The oracle already accepted, so the input is non-empty and
        # Marksheet's own scanner necessarily found at least one record
        # internally too (SPEC.md 5.1's "at least one record" rejection,
        # lower.rs's bare-CSV-specific message, cannot fire on non-empty
        # input). The only remaining way MS1101 fires here is
        # `detect_source_form` sniffing the bytes as extended, aligned-grid,
        # or Markdown-table syntax instead of bare CSV.
        return "source-form-selection"
    for substring, bucket in CONVERT_MESSAGE_BUCKETS:
        if substring in ms_message:
            return bucket
    return None


def classify_grid_divergence(
    oracle_grid: list[list[str]], ms_grid: list[list[str]]
) -> tuple[bool, set[str], list[str]]:
    """Both accepted. Returns (ok, classes_used, unclassified_details)."""
    if len(oracle_grid) != len(ms_grid):
        return False, set(), [
            f"row count differs: oracle {len(oracle_grid)} vs marksheet {len(ms_grid)}"
        ]
    classes: set[str] = set()
    problems: list[str] = []
    for row_index, (oracle_row, ms_row) in enumerate(zip(oracle_grid, ms_grid)):
        if oracle_row == [] and ms_row == [""]:
            classes.add("blank-record-retention")
            continue
        if len(oracle_row) != len(ms_row):
            problems.append(
                f"row {row_index}: field count differs: "
                f"oracle {oracle_row!r} vs marksheet {ms_row!r}"
            )
            continue
        for col_index, (oracle_field, ms_field) in enumerate(zip(oracle_row, ms_row)):
            if oracle_field == ms_field:
                continue
            if oracle_field.replace("\r\n", "\n") == ms_field:
                classes.add("quoted-crlf-normalization")
                continue
            problems.append(
                f"row {row_index} col {col_index}: "
                f"oracle {oracle_field!r} vs marksheet {ms_field!r}"
            )
    return not problems, classes, problems


def check_reject_reason_precision(
    label: str, oracle: OracleResult, ms_codes: list[str], ms_message: str
) -> Optional[str]:
    """Both parsers rejected. When the oracle's own reject reason is known,
    require Marksheet's specific reason to match it too (not just the
    accept/reject decision), matching the Go encoding/csv precedent of
    asserting the exact error taxonomy rather than only "some rejection".
    Returns an error message, or None if the reasons line up."""
    if oracle.reject_kind == "utf8":
        if label == "scanner" and "MS1003" not in ms_codes:
            return f"oracle rejected as invalid UTF-8 but marksheet codes were {ms_codes}, not MS1003"
        if label == "convert" and "must be valid UTF-8" not in ms_message:
            return f"oracle rejected as invalid UTF-8 but marksheet message was {ms_message!r}"
    elif oracle.reject_kind == "csv":
        if label == "scanner" and "MS1102" not in ms_codes:
            return f"oracle rejected via csv.Error but marksheet codes were {ms_codes}, not MS1102"
        if label == "convert":
            matched = any(
                bucket == "MS1102" and substring in ms_message
                for substring, bucket in CONVERT_MESSAGE_BUCKETS
            )
            if not matched:
                return f"oracle rejected via csv.Error but marksheet message was {ms_message!r}, not an MS1102-class message"
    return None


# --------------------------------------------------------------------------
# Adversarial corpus.
# --------------------------------------------------------------------------


@dataclass(frozen=True)
class AdversarialCase:
    id: str
    description: str
    data: bytes
    class_hint: Optional[str]


def load_adversarial(repo_root: Path) -> list[AdversarialCase]:
    path = repo_root / "tests" / "differential" / "csv_corpus" / "adversarial.json"
    manifest = json.loads(path.read_text(encoding="utf-8"))
    if manifest.get("schema") != "marksheet.csv-differential-adversarial@1":
        raise OracleError(f"{path} has an unsupported schema")
    cases = manifest["cases"]
    if not isinstance(cases, list) or len(cases) != manifest["case_count"]:
        raise OracleError(
            f"{path} declares case_count {manifest.get('case_count')} but has "
            f"{len(cases) if isinstance(cases, list) else 'non-list'} cases"
        )
    seen_ids: set[str] = set()
    result = []
    for raw in cases:
        case_id = raw["id"]
        if case_id in seen_ids:
            raise OracleError(f"duplicate adversarial case id {case_id!r}")
        seen_ids.add(case_id)
        if "text" in raw:
            data = raw["text"].encode("utf-8")
        elif "hex" in raw:
            data = bytes.fromhex(raw["hex"])
        else:
            raise OracleError(f"{case_id}: case has neither 'text' nor 'hex'")
        class_hint = raw.get("class_hint")
        if class_hint is not None and class_hint not in ALLOWED_CLASSES:
            raise OracleError(f"{case_id}: class_hint {class_hint!r} is not an allow-listed class")
        result.append(AdversarialCase(id=case_id, description=raw["description"], data=data, class_hint=class_hint))
    return result


# --------------------------------------------------------------------------
# Seeded fuzz generator.
# --------------------------------------------------------------------------

# Each unit is a whole Python character (possibly multi-byte once UTF-8
# encoded) so generated text stays valid Unicode except where `corrupt`
# below deliberately breaks it.
# (unit, weight) pairs kept together per alphabet so counts can never drift
# apart the way two same-length-by-coincidence parallel lists can.
GENERAL_PAIRS: list[tuple[str, int]] = [
    ("a", 10), ("b", 10), ("A", 10), ("B", 10), ("0", 10), ("1", 10),
    (",", 10), ('"', 10), ("\r", 3), ("\n", 3),
    (" ", 6), ("\t", 6), ("│", 4), ("\U0001f600", 2),
    ("'", 1),
    # Deliberately no "=": a field starting with it becomes a formula
    # (Value::from_csv_field), whose own validation (e.g. MS2202 "formula
    # expression is empty") is a post-CSV-decode concern this slice does not
    # cover, and would otherwise show up as an unclassifiable accept/reject
    # divergence unrelated to CSV framing.
]
QUOTE_HEAVY_PAIRS: list[tuple[str, int]] = [
    ("a", 8), (",", 6), ('"', 14), ("\r", 4), ("\n", 4),
]
NEWLINE_HEAVY_PAIRS: list[tuple[str, int]] = [
    ("a", 8), (",", 6), ("\r", 10), ("\n", 10), ("\r\n", 6),
]
MULTIBYTE_HEAVY_PAIRS: list[tuple[str, int]] = [
    ("a", 6), (",", 5), ('"', 5), ("\n", 5), (" ", 3),
    ("│", 8), ("\U0001f600", 8), ("é", 8), ("中", 8),
]

FUZZ_ALPHABETS: dict[str, tuple[list[str], list[int]]] = {}
for _label, _pairs in (
    ("general", GENERAL_PAIRS),
    ("quote_heavy", QUOTE_HEAVY_PAIRS),
    ("newline_heavy", NEWLINE_HEAVY_PAIRS),
    ("multibyte_heavy", MULTIBYTE_HEAVY_PAIRS),
):
    _units = [unit for unit, _weight in _pairs]
    _weights = [weight for _unit, weight in _pairs]
    assert len(_units) == len(_weights), _label
    FUZZ_ALPHABETS[_label] = (_units, _weights)


def looks_like_non_csv_source_form(text: str) -> bool:
    """Cheap, deliberately over-conservative proxy for `detect_source_form`
    picking a non-bare-CSV form (SPEC section 2). The real rule
    (`is_aligned_grid_document`/`has_aligned_delimiter` in
    `crates/marksheet-syntax/src/scanner.rs`) selects the aligned-grid form
    from a "qualified" U+2502 on the first physical line — flanked by
    space/tab, or sitting at a line edge — gated by whether that line's
    *first CSV record* has a real top-level comma; that gate is itself
    CSV-quote-aware (a raw `,` byte inside a would-be quoted field, or one
    made ambiguous by malformed quoting, does not necessarily count). This
    proxy does not attempt the quote-aware gate at all — it only checks for
    a qualified U+2502 on the first line — so it is intentionally biased
    toward exempting more cases than the real rule would. The fuzz alphabets
    include U+2502 and comma with real weight specifically to exercise
    multibyte content and dialect edges together, and on the rare occasion a
    generated case's first line both contains a comma and a qualified
    U+2502, that combination has been observed (empirically, while building
    this harness) to still select the aligned-grid form when quoting on that
    line is malformed. Exempting the case here avoids risking a false
    "parser bug" report for something that is not actually a CSV dialect
    question; see the dedicated source-form-selection cases in the
    adversarial corpus for the qualified/unqualified boundary tested
    precisely instead.
    """
    if text.startswith("#!marksheet"):
        return True
    first_line = text.split("\n", 1)[0].split("\r", 1)[0]
    for index, ch in enumerate(first_line):
        if ch != "│":
            continue
        at_edge = index == 0 or index == len(first_line) - 1
        flanked_before = index > 0 and first_line[index - 1] in " \t"
        flanked_after = index < len(first_line) - 1 and first_line[index + 1] in " \t"
        if at_edge or flanked_before or flanked_after:
            return True
    return False


def generate_fuzz_case(rng: random.Random, units: list[str], weights: list[int]) -> bytes:
    # Minimum length 1: completely empty input is the one deliberate,
    # non-allow-listed exception (SPEC.md 5.1), already covered exhaustively
    # and deterministically by check_empty_input — the fuzz tier does not
    # need to rediscover it, and grid_bounds cannot produce a valid `--range`
    # for a zero-row oracle grid.
    length = rng.randint(1, FUZZ_MAX_UNITS)
    text = "".join(rng.choices(units, weights=weights, k=length))
    data = text.encode("utf-8")
    if data and rng.random() < 0.03:
        # Occasionally corrupt one byte so the fuzz tier also exercises
        # invalid-UTF-8 rejection agreement, not just RFC 4180 dialect edges.
        position = rng.randrange(len(data))
        data = data[:position] + bytes([0xFF]) + data[position + 1:]
    return data


# --------------------------------------------------------------------------
# Driver.
# --------------------------------------------------------------------------


@dataclass
class Tally:
    agreements: int = 0
    classified: dict[str, int] = field(default_factory=dict)
    failures: list[str] = field(default_factory=list)
    # Fuzz-tier only: how many generated cases were fully compared against
    # the oracle via the CLI ("verified") versus short-circuited by
    # `looks_like_non_csv_source_form` before that comparison ran
    # ("proxied"). Every proxied case still gets the same crash-safety
    # `cli.check()` call as the three dedicated adversarial form-selection
    # cases; it just is not cross-checked against the oracle's decision.
    fuzz_verified: int = 0
    fuzz_proxied: int = 0

    def record_class(self, name: str) -> None:
        self.classified[name] = self.classified.get(name, 0) + 1

    def fail(self, message: str) -> None:
        self.failures.append(message)


def check_empty_input(cli: Marksheet, tmp_dir: Path, tally: Tally) -> None:
    """The one deliberate, non-allow-listed exception: SPEC.md 5.1 requires
    at least one record and field; Python's csv module does not."""
    oracle = oracle_parse(b"")
    if not (oracle.accepted and oracle.grid == []):
        tally.fail(f"empty-input: oracle contract assumption broke: {oracle}")
        return
    empty_path = tmp_dir / "empty.csv"
    empty_path.write_bytes(b"")
    accepted, diagnostics = cli.check(empty_path)
    codes = [diagnostic["code"] for diagnostic in diagnostics]
    if accepted or "MS1101" not in codes:
        tally.fail(
            "empty-input: expected marksheet check to reject empty input with "
            f"MS1101 (SPEC.md 5.1 'at least one record'); got accepted={accepted} codes={codes}"
        )
        return
    output_path = tmp_dir / "empty_out.ms"
    convert_accepted, report = cli.convert_import(empty_path, "s1", "L", "A1:A1", output_path)
    message = "; ".join(d["message"] for d in report.get("diagnostics", []))
    if convert_accepted or "at least one record" not in message:
        tally.fail(
            "empty-input: expected marksheet convert (csv.rs) to reject empty input "
            f"citing 'at least one record'; got accepted={convert_accepted} message={message!r}"
        )
        return
    tally.record_class("empty-input (SPEC.md 5.1)")


def grid_bounds(oracle: OracleResult) -> tuple[int, int]:
    width = max((len(row) for row in (oracle.grid or []) if row), default=1)
    height = len(oracle.grid) if oracle.accepted else 1
    return width, height


def classify_one_parser(
    label: str,
    case_id: str,
    class_hint: Optional[str],
    oracle: OracleResult,
    ms_accepted: bool,
    ms_codes: list[str],
    ms_message: str,
    fetch_grid,
    tally: Tally,
) -> None:
    prefix = f"{case_id} [{label}]"

    if oracle.accepted and ms_accepted:
        ms_grid = fetch_grid()
        ok, classes, problems = classify_grid_divergence(oracle.grid, ms_grid)
        if not ok:
            tally.fail(f"{prefix}: unclassified grid divergence: {problems}")
            return
        if class_hint in ("blank-record-retention", "quoted-crlf-normalization") and class_hint not in classes:
            tally.fail(f"{prefix}: expected class_hint {class_hint!r} but computed classes were {sorted(classes)}")
            return
        if classes:
            for name in classes:
                tally.record_class(name)
        else:
            tally.agreements += 1
        return

    if oracle.accepted == ms_accepted:
        # Both rejected (both accepted-with-matching-grid was handled above).
        problem = check_reject_reason_precision(label, oracle, ms_codes, ms_message)
        if problem is not None:
            tally.fail(f"{prefix}: {problem}")
            return
        tally.agreements += 1
        return

    if oracle.accepted and not ms_accepted:
        bucket = classify_reject_divergence(ms_codes, ms_message)
        if bucket is None:
            tally.fail(
                f"{prefix}: unclassified accept/reject divergence: oracle accepted, "
                f"marksheet rejected with codes={ms_codes} message={ms_message!r}"
            )
            return
        if class_hint == "source-form-selection" and bucket != "source-form-selection":
            tally.fail(f"{prefix}: expected class_hint 'source-form-selection' but computed {bucket!r}")
            return
        tally.record_class(bucket)
        return

    # oracle rejected, marksheet accepted: not allow-listed in either
    # direction — this corpus expects Marksheet to be at least as strict as
    # Python's csv module everywhere.
    tally.fail(
        f"{prefix}: unclassified reject/accept divergence: oracle rejected "
        f"({oracle.reject_kind}: {oracle.detail}) but marksheet accepted"
    )


def run_adversarial(cli: Marksheet, tmp_dir: Path, cases: list[AdversarialCase], tally: Tally) -> None:
    for index, case in enumerate(cases):
        oracle = oracle_parse(case.data)
        csv_path = tmp_dir / f"adv_{index:04d}.csv"
        csv_path.write_bytes(case.data)

        if case.class_hint == "source-form-selection":
            # These three cases exist to prove a byte-zero/whole-document
            # signature (the `#!marksheet` marker, a Markdown header+
            # delimiter pair, or the qualified aligned-grid delimiter) wins
            # source-form selection before CSV dialect rules ever apply
            # (SPEC section 2 / 5.1). That is true at two different layers:
            # `marksheet check` lowers the bytes to a *different shape*
            # entirely (Markdown/aligned-grid columns, not a CSV grid), so
            # comparing it to the oracle's CSV-shaped grid is meaningless;
            # and `marksheet convert`'s own top-level `source_format()`
            # content-sniff (independent of the `--sheet/--range` selectors)
            # classifies the bytes as non-CSV before csv.rs ever runs, so
            # `import_csv` is not reachable through the CLI for these bytes
            # at all. Only a crash-safety check on the scanner path applies;
            # per this slice's brief, an unreachable parser is documented and
            # skipped rather than forced through a meaningless comparison.
            # `cli.check` itself already raises if the process crashes or
            # returns an unexpected exit code; reaching the next line is the
            # crash-safety assertion for this bypassed case.
            cli.check(csv_path)
            tally.record_class("source-form-selection")
            continue

        width, height = grid_bounds(oracle)
        range_str = f"A1:{column_letters(width)}{height}"

        scanner_accepted, scanner_diagnostics = cli.check(csv_path)
        scanner_codes = [d["code"] for d in scanner_diagnostics]
        scanner_message = "; ".join(d["message"] for d in scanner_diagnostics)

        convert_output = tmp_dir / f"adv_{index:04d}.ms"
        convert_accepted, convert_report = cli.convert_import(csv_path, "s1", "L", range_str, convert_output)
        convert_diagnostics = convert_report.get("diagnostics", [])
        convert_codes = [d["code"] for d in convert_diagnostics]
        convert_message = "; ".join(d["message"] for d in convert_diagnostics)

        classify_one_parser(
            "scanner", case.id, case.class_hint, oracle, scanner_accepted, scanner_codes, scanner_message,
            lambda: cli.get_grid(csv_path, "sheet1", width, height), tally,
        )
        classify_one_parser(
            "convert", case.id, case.class_hint, oracle, convert_accepted, convert_codes, convert_message,
            lambda: cli.get_grid(convert_output, "s1", width, height), tally,
        )

        # Internal consistency between the two independent parsers. The only
        # tolerated gap is the scanner's content-sniffing rejecting via
        # MS1101 while csv.rs (which never sniffs source form) accepts the
        # same bytes as ordinary CSV.
        if scanner_accepted != convert_accepted:
            tolerated = (not scanner_accepted) and ("MS1101" in scanner_codes) and convert_accepted
            if not tolerated:
                tally.fail(
                    f"{case.id}: scanner/convert accept-decision mismatch: "
                    f"scanner={scanner_accepted} ({scanner_codes}) convert={convert_accepted} ({convert_codes})"
                )


def run_fuzz(cli: Marksheet, tmp_dir: Path, tally: Tally) -> int:
    jobs: list[tuple[str, bytes]] = []
    for label, seed, count in FUZZ_SEEDS_AND_COUNTS:
        rng = random.Random(seed)
        units, weights = FUZZ_ALPHABETS[label]
        for i in range(count):
            jobs.append((f"{label}_{i}", generate_fuzz_case(rng, units, weights)))
    total = len(jobs)

    def work(item: tuple[int, tuple[str, bytes]]) -> tuple[str, str]:
        index, (name, data) = item
        path = tmp_dir / f"fuzz_{index}.csv"
        path.write_bytes(data)

        try:
            decoded_for_sniff = data.decode("utf-8")
        except UnicodeDecodeError:
            decoded_for_sniff = None
        if decoded_for_sniff is not None and looks_like_non_csv_source_form(decoded_for_sniff):
            # `cli.check` itself already raises if the process crashes or
            # returns an unexpected exit code; reaching the next line is the
            # same crash-safety assertion the three dedicated adversarial
            # form-selection cases get. This case is still "proxied": its
            # classification is trusted from the heuristic, not derived from
            # comparing Marksheet's decision to the oracle's on this input.
            cli.check(path)
            return name, "proxy:source-form-selection"

        oracle = oracle_parse(data)
        accepted, diagnostics = cli.check(path)
        codes = [d["code"] for d in diagnostics]
        message = "; ".join(d["message"] for d in diagnostics)

        if accepted == oracle.accepted:
            outcome = "agree"
        elif oracle.accepted and not accepted:
            bucket = classify_reject_divergence(codes, message)
            if bucket is None:
                return name, "FAIL:unclassified accept/reject divergence for {!r}: marksheet rejected with codes={} message={!r}".format(data, codes, message)
            outcome = f"class:{bucket}"
        else:
            return name, "FAIL:unclassified reject/accept divergence for {!r}: oracle rejected ({}: {}) but marksheet accepted".format(data, oracle.reject_kind, oracle.detail)

        if index % FUZZ_INTERNAL_CONSISTENCY_STRIDE == 0:
            width, height = grid_bounds(oracle)
            output = tmp_dir / f"fuzz_{index}.ms"
            convert_accepted, report = cli.convert_import(path, "s1", "L", f"A1:{column_letters(width)}{height}", output)
            if convert_accepted != accepted:
                convert_codes = [d["code"] for d in report.get("diagnostics", [])]
                tolerated = (not accepted) and ("MS1101" in codes) and convert_accepted
                if not tolerated:
                    return name, "FAIL:scanner/convert internal-consistency mismatch for {!r}: scanner={} ({}) convert={} ({})".format(
                        data, accepted, codes, convert_accepted, convert_codes
                    )
        return name, outcome

    with ThreadPoolExecutor(max_workers=8) as pool:
        results = list(pool.map(work, enumerate(jobs)))

    for name, outcome in results:
        if outcome.startswith("FAIL:"):
            tally.fail(f"fuzz/{name}: {outcome[len('FAIL:'):]}")
        elif outcome.startswith("proxy:"):
            tally.record_class(f"{outcome[len('proxy:'):]} (fuzz proxy, CLI-checked only)")
            tally.fuzz_proxied += 1
        elif outcome.startswith("class:"):
            tally.record_class(outcome[len("class:"):])
            tally.fuzz_verified += 1
        else:
            tally.agreements += 1
            tally.fuzz_verified += 1

    return total


def resolve_binary(explicit: Optional[str]) -> Path:
    if explicit:
        path = Path(explicit)
        if not path.is_file():
            raise OracleError(f"--marksheet-bin {path} does not exist")
        return path
    env = os.environ.get("MARKSHEET_BIN")
    if env:
        path = Path(env)
        if not path.is_file():
            raise OracleError(f"MARKSHEET_BIN={path} does not exist")
        return path
    repo_root = Path(__file__).resolve().parents[2]
    for candidate in ("release", "debug"):
        path = repo_root / "target" / candidate / "marksheet"
        if path.is_file():
            return path
    raise OracleError(
        "no built marksheet binary found; build it first with "
        "`cargo build --release -p marksheet-cli --bin marksheet`, or pass "
        "--marksheet-bin/MARKSHEET_BIN explicitly"
    )


def run(repo_root: Path, marksheet_bin: Optional[str]) -> int:
    binary = resolve_binary(marksheet_bin)
    cli = Marksheet(binary)
    tally = Tally()
    cases = load_adversarial(repo_root)

    with tempfile.TemporaryDirectory(prefix="marksheet-csv-differential-") as tmp:
        tmp_dir = Path(tmp)
        check_empty_input(cli, tmp_dir, tally)
        run_adversarial(cli, tmp_dir, cases, tally)
        fuzz_total = run_fuzz(cli, tmp_dir, tally)

    if tally.failures:
        print(
            f"independent Python CSV oracle failed: {len(tally.failures)} unclassified divergence(s)",
            file=sys.stderr,
        )
        for message in tally.failures[:50]:
            print(f"  - {message}", file=sys.stderr)
        if len(tally.failures) > 50:
            print(f"  ... and {len(tally.failures) - 50} more", file=sys.stderr)
        return 1

    print(
        f"independent Python CSV oracle passed: {len(cases)} adversarial cases, "
        f"{fuzz_total} fuzz cases (of which {tally.fuzz_verified} reached the binary "
        f"for full oracle comparison and {tally.fuzz_proxied} were proxy-exempted, "
        f"CLI-checked only), {tally.agreements} exact agreements"
    )
    for name in sorted(tally.classified):
        print(f"  allow-listed class {name}: {tally.classified[name]}")
    return 0


def main(argv: Optional[list[str]] = None) -> int:
    parser = argparse.ArgumentParser(
        description=(
            "Differential CSV test: Python's stdlib csv module (strict=True) "
            "versus the Marksheet CLI's two independent hand-written CSV "
            "parsers. Every divergence must fall into a named allow-listed "
            "class or the run fails."
        )
    )
    parser.add_argument(
        "--marksheet-bin",
        help="Path to a built marksheet binary (defaults to target/release "
        "or target/debug, or $MARKSHEET_BIN)",
    )
    args = parser.parse_args(argv)
    try:
        return run(Path(__file__).resolve().parents[2], args.marksheet_bin)
    except OracleError as exc:
        print(f"independent Python CSV oracle failed: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
