#!/usr/bin/env python3
"""Independent, byte-oriented Marksheet structural conformance consumer.

This module deliberately uses only Python's standard library.  It does not
shell out to Marksheet, load WebAssembly, import generated bindings, or share
parser code with the Rust implementation.  Its output is a small, stable
projection intended for differential conformance tests, not a calculator or a
replacement for the production parser.

The parser keeps byte offsets through lexical analysis.  UTF-8 is decoded only
after the document-level encoding check succeeds; extension payload hashes are
always calculated from their original bytes.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import re
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Iterable


SCHEMA = "marksheet.conformance-projection@1"
BARE_CSV_SHEET_ID = "sheet1"
BARE_CSV_SHEET_LABEL = "Sheet 1"
BARE_CSV_BLOCK_ANCHOR = {"column": 1, "row": 1}
U64_MAX = (1 << 64) - 1
# This conformance consumer accepts untrusted bytes in CI and developer tools.
# The bounds deliberately sit far above the checked corpus while preventing a
# malformed fixture from turning an independent checker into a memory or CPU
# oracle.  Core Marksheet has no coordinate limit; these are implementation
# limits and every refusal is represented by an existing stable diagnostic.
MAX_INPUT_BYTES = 8 * 1024 * 1024
MAX_PHYSICAL_LINES = 32_768
MAX_DIRECTIVE_BYTES = 64 * 1024
MAX_TOKENS_PER_DIRECTIVE = 128
MAX_TOKEN_BYTES = 64 * 1024
MAX_CSV_ROWS = 16_384
MAX_CSV_FIELDS_PER_ROW = 4_096
MAX_CSV_FIELD_BYTES = 1 * 1024 * 1024
MAX_CSV_CELLS = 262_144
MAX_DIAGNOSTICS = 256
# The core specification has no parser-resource diagnostic code.  MS1101 is
# the established structural rejection code used here for bounded malformed
# input, while CSV-specific limits use MS1102 and oversized coordinates use
# MS1202.  The cap marker is never silent and preserves a deterministic span.
STRUCTURAL_LIMIT_CODE = "MS1101"
IDENTIFIER = re.compile(r"^[a-z][a-z0-9_]*$")
PROPERTY_KEY = re.compile(r"^[a-z][a-z0-9-]*$")
EXTENSION_ID = re.compile(r"^([a-z][a-z0-9_]*)@([1-9][0-9]*)$")
NUMBER = re.compile(r"^-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?$")
CELL = re.compile(r"^([A-Za-z]+)([1-9][0-9]*)$")
RANGE = re.compile(r"^([A-Za-z]+[1-9][0-9]*)(?::([A-Za-z]+[1-9][0-9]*))?$")
SHEET_TARGET = re.compile(
    r"^([a-z][a-z0-9_]*)!([A-Za-z]+[1-9][0-9]*)(?::([A-Za-z]+[1-9][0-9]*))?$"
)
ERROR_TOKENS = {"#DIV/0!", "#N/A", "#NAME?", "#NUM!", "#REF!", "#VALUE!", "#CIRC!"}
ISO_DATE = re.compile(r"^(?P<year>[0-9]{4})-(?P<month>[0-9]{2})-(?P<day>[0-9]{2})$")
RFC3339_DATETIME_PREFIX = (
    r"^(?P<year>[0-9]{4})-(?P<month>[0-9]{2})-(?P<day>[0-9]{2})"
    r"T(?P<hour>[0-9]{2}):(?P<minute>[0-9]{2}):(?P<second>[0-9]{2})"
)
RFC3339_DATETIME_SUFFIX = (
    r"(?P<offset>Z|(?P<offset_sign>[+-])(?P<offset_hour>[0-9]{2}):(?P<offset_minute>[0-9]{2}))?$"
)
RFC3339_DATETIME = re.compile(
    RFC3339_DATETIME_PREFIX + r"(?:\.[0-9]{1,9})?" + RFC3339_DATETIME_SUFFIX
)
# Retain fraction-width overflow as a date-time candidate so validating
# projections emit MS2201 instead of quietly lowering it as arbitrary text.
RFC3339_DATETIME_CANDIDATE = re.compile(
    RFC3339_DATETIME_PREFIX + r"(?:\.[0-9]+)?" + RFC3339_DATETIME_SUFFIX
)
ISO_4217_SNAPSHOT = (
    Path(__file__).resolve().parents[2]
    / "crates"
    / "marksheet-model"
    / "data"
    / "iso-4217-2026-01-01.txt"
)
ISO_4217_CURRENCY_CODES = frozenset(
    line.strip()
    for line in ISO_4217_SNAPSHOT.read_text(encoding="ascii").splitlines()
    if re.fullmatch(r"[A-Z]{3}", line.strip()) is not None
)


def is_iso_4217_currency_code(code: str) -> bool:
    """Return whether the frozen SIX snapshot accepts this source spelling."""

    return code in ISO_4217_CURRENCY_CODES


def valid_calendar_date(year: int, month: int, day: int) -> bool:
    """Return whether bounded proleptic-Gregorian components form a date.

    Marksheet scalar dates deliberately admit year ``0000`` through ``9999``.
    Python's ``datetime`` starts at year 1, so the independent projection
    checks the source format's bounded components directly instead of using a
    host date type with a narrower domain.
    """

    if not 0 <= year <= 9999 or not 1 <= month <= 12 or day < 1:
        return False
    days_per_month = (31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31)
    days = days_per_month[month - 1]
    if month == 2 and year % 4 == 0 and (year % 100 != 0 or year % 400 == 0):
        days = 29
    return day <= days


def parse_rfc3339_datetime(value: str) -> bool:
    """Return whether an RFC3339-shaped scalar is a valid offset datetime.

    This is intentionally structural rather than ``datetime``-based: authored
    Marksheet scalar dates use the bounded proleptic-Gregorian year range
    ``0000`` through ``9999``, while Python's standard date types reject year
    zero. The explicit clock and offset checks retain RFC 3339's no-leap-second
    and bounded-offset rules.
    """

    match = RFC3339_DATETIME.fullmatch(value)
    if match is None or match.group("offset") is None:
        return False
    if not valid_calendar_date(
        int(match.group("year")), int(match.group("month")), int(match.group("day"))
    ):
        return False
    if (
        int(match.group("hour")) > 23
        or int(match.group("minute")) > 59
        or int(match.group("second")) > 59
    ):
        return False
    if match.group("offset") != "Z" and (
        int(match.group("offset_hour")) > 23 or int(match.group("offset_minute")) > 59
    ):
        return False
    return True


def parse_table_target(value: str) -> tuple[str, str] | None:
    """Decode a structured table target, including doubled closing brackets.

    The outer closing bracket is not part of the header. Any closing bracket
    remaining in the header must be escaped as ``]]``, matching the core
    parser's bracket-target grammar.
    """

    table_id, separator, tail = value.partition("[")
    if not separator or not IDENTIFIER.fullmatch(table_id) or not tail.endswith("]"):
        return None
    encoded_header = tail[:-1]
    if not encoded_header:
        return None

    header: list[str] = []
    index = 0
    while index < len(encoded_header):
        character = encoded_header[index]
        if character != "]":
            header.append(character)
            index += 1
            continue
        if index + 1 >= len(encoded_header) or encoded_header[index + 1] != "]":
            return None
        header.append("]")
        index += 2
    return table_id, "".join(header)


@dataclass(frozen=True)
class PhysicalLine:
    """A physical line, including the byte range of its terminator."""

    start: int
    content_end: int
    end: int
    ending: str

    def projection(self) -> dict[str, Any]:
        return {
            "span": [self.start, self.end],
            "content_span": [self.start, self.content_end],
            "ending": self.ending,
        }


@dataclass(frozen=True)
class Token:
    """A directive argument plus whether the source spelled it as a JSON string.

    Several grammar positions (identifiers, A1 anchors, ranges, the `csv`
    encoding keyword, and `width=`/`height=` values) are spelled bare.  A JSON
    string that happens to decode to the same characters is a different
    spelling and must be rejected, so the decoded text alone is not enough.
    """

    text: str
    quoted: bool


@dataclass(frozen=True)
class PropertyValue:
    """A directive property value with its source primitive preserved.

    JSON strings, bare identifiers, booleans, and numbers may decode to
    superficially similar Python values.  Their spelling is semantic for core
    properties, so keep that primitive kind until directive-specific lowering
    has accepted it.
    """

    kind: str
    value: str | bool | float


@dataclass
class Diagnostic:
    code: str
    severity: str
    start: int
    end: int

    def projection(self) -> dict[str, Any]:
        return {
            "code": self.code,
            "severity": self.severity,
            "span": [self.start, self.end],
        }


class DiagnosticBag:
    """Keeps diagnostics bounded while making truncation visible and stable."""

    def __init__(self) -> None:
        self.items: list[Diagnostic] = []
        self.truncated = False

    def append(self, diagnostic: Diagnostic) -> None:
        if len(self.items) < MAX_DIAGNOSTICS - 1:
            self.items.append(diagnostic)
        elif not self.truncated:
            self.items.append(
                Diagnostic(STRUCTURAL_LIMIT_CODE, "error", diagnostic.start, diagnostic.end)
            )
            self.truncated = True

    def __iter__(self):  # type: ignore[no-untyped-def]
        return iter(self.items)


def is_extended_document(data: bytes) -> bool:
    """Return whether content selects Marksheet's extended source form."""

    source = data[3:] if data.startswith(b"\xef\xbb\xbf") else data
    return source.startswith(b"#!marksheet")


def physical_lines(
    data: bytes,
    *,
    diagnose_lone_carriage_returns: bool = True,
    split_lone_carriage_returns: bool = False,
    lone_carriage_return_code: str = "MS1101",
) -> tuple[list[PhysicalLine], list[Diagnostic]]:
    """Split bytes without normalizing line endings.

    Bare carriage returns are retained as data in the physical line. The
    extended outer grammar diagnoses them here, while bare CSV delegates them
    to its CSV parser so it can retain the corresponding record boundary.
    """

    result: list[PhysicalLine] = []
    diagnostics: list[Diagnostic] = []
    diagnostics_truncated = False

    def add_diagnostic(diagnostic: Diagnostic) -> None:
        nonlocal diagnostics_truncated
        if len(diagnostics) < MAX_DIAGNOSTICS - 1:
            diagnostics.append(diagnostic)
        elif not diagnostics_truncated:
            diagnostics.append(
                Diagnostic(STRUCTURAL_LIMIT_CODE, "error", diagnostic.start, diagnostic.end)
            )
            diagnostics_truncated = True

    start = 0
    index = 0
    while index < len(data):
        byte = data[index]
        if byte == 0x0A:
            content_end = index - 1 if index > start and data[index - 1] == 0x0D else index
            ending = "crlf" if content_end != index else "lf"
            result.append(PhysicalLine(start, content_end, index + 1, ending))
            start = index + 1
            if len(result) >= MAX_PHYSICAL_LINES:
                add_diagnostic(Diagnostic(STRUCTURAL_LIMIT_CODE, "error", start, min(start + 1, len(data))))
                return result, diagnostics
        elif (
            diagnose_lone_carriage_returns
            and byte == 0x0D
            and (index + 1 == len(data) or data[index + 1] != 0x0A)
        ):
            add_diagnostic(Diagnostic(lone_carriage_return_code, "error", index, index + 1))
            if split_lone_carriage_returns:
                result.append(PhysicalLine(start, index, index + 1, "cr"))
                start = index + 1
                if len(result) >= MAX_PHYSICAL_LINES:
                    add_diagnostic(
                        Diagnostic(STRUCTURAL_LIMIT_CODE, "error", start, min(start + 1, len(data)))
                    )
                    return result, diagnostics
        index += 1
    if start < len(data):
        result.append(PhysicalLine(start, len(data), len(data), "none"))
    elif not result and not data:
        result.append(PhysicalLine(0, 0, 0, "none"))
    return result, diagnostics


def column_number(letters: str) -> int:
    value = 0
    for letter in letters.upper():
        value = value * 26 + ord(letter) - ord("A") + 1
    return value


def parse_cell(value: str) -> dict[str, Any] | None:
    match = CELL.fullmatch(value)
    if not match:
        return None
    letters, raw_row = match.groups()
    # u64 needs at most 20 decimal digits.  Avoid Python 3.12's protective
    # integer-string conversion exception for deliberately gigantic tokens.
    if len(letters) > 20 or len(raw_row) > 20:
        return None
    column = column_number(letters)
    try:
        row = int(raw_row)
    except ValueError:
        return None
    if column > U64_MAX or row > U64_MAX:
        return None
    return {"column": column, "row": row}


def resembles_cell_address(value: str) -> bool:
    """Return whether a name would be read as an A1 or R1C1 reference.

    This intentionally follows the unbounded lexical grammar rather than the
    subset whose axes fit in u64, or a GUI's smaller display grid. A
    leading-zero A1 row (for example ``a01``) is not an address and remains a
    valid identifier; R1C1 shapes likewise recognize any nonempty ASCII digit
    sequences.
    """

    if CELL.fullmatch(value) is not None:
        return True
    match = re.fullmatch(r"R([0-9]+)C([0-9]+)", value.upper())
    return match is not None


def valid_extension_id(value: str) -> bool:
    match = EXTENSION_ID.fullmatch(value)
    if match is None or len(match.group(2)) > 20:
        return False
    try:
        return int(match.group(2)) <= U64_MAX
    except ValueError:
        return False


def parse_range(value: str) -> dict[str, Any] | None:
    match = RANGE.fullmatch(value)
    if not match:
        return None
    start = parse_cell(match.group(1))
    end = parse_cell(match.group(2) or match.group(1))
    assert start is not None and end is not None
    return {"start": start, "end": end}


def split_target_and_rest(value: str) -> tuple[str, str] | None:
    """Split a target from its following argument using literal spaces only."""

    index = 0
    while index < len(value) and value[index] == " ":
        index += 1
    if index == len(value):
        return None
    start = index
    in_brackets = False
    while index < len(value):
        character = value[index]
        if character == "[" and not in_brackets:
            in_brackets = True
            index += 1
            continue
        if character == "]" and in_brackets:
            if index + 1 < len(value) and value[index + 1] == "]":
                index += 2
                continue
            in_brackets = False
            index += 1
            continue
        if character == " " and not in_brackets:
            break
        index += 1
    target = value[start:index]
    while index < len(value) and value[index] == " ":
        index += 1
    if index == len(value):
        return None
    return target, value[index:]


def has_outer_target_whitespace(value: str) -> bool:
    """Reject whitespace outside a structured-reference header."""

    index = 0
    in_brackets = False
    while index < len(value):
        character = value[index]
        if in_brackets:
            if character == "]":
                if index + 1 < len(value) and value[index + 1] == "]":
                    index += 2
                    continue
                in_brackets = False
            index += 1
            continue
        if character == "[":
            in_brackets = True
        elif character.isspace():
            return True
        index += 1
    return False


def span_of_line(line: PhysicalLine) -> list[int]:
    return [line.start, line.content_end]


def decode_aligned_json_string(raw: bytes) -> str | None:
    """Decode one JSON string while requiring Unicode scalar values."""

    try:
        decoded = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return None
    if not isinstance(decoded, str):
        return None
    if any(0xD800 <= ord(character) <= 0xDFFF for character in decoded):
        return None
    return decoded


class MarksheetProjection:
    """Structural parser with deliberately bounded, independently-written rules."""

    def __init__(self, data: bytes, available_extensions: Iterable[str] = ()) -> None:
        self.data = data
        self.available_extensions = frozenset(available_extensions)
        self.diagnostics = DiagnosticBag()
        self.input_limited = len(data) > MAX_INPUT_BYTES
        self._extended_document = is_extended_document(data)
        # Aligned-grid selection is deliberately deferred until UTF-8 has
        # been checked and physical lines are available.  Unlike the
        # extended marker, it is a first-row content signature.
        self._aligned_grid_document = False
        self._markdown_table_document = False
        if self.input_limited:
            self.lines = [PhysicalLine(0, min(len(data), MAX_INPUT_BYTES), min(len(data), MAX_INPUT_BYTES), "none")]
            self.diagnostics.append(Diagnostic(STRUCTURAL_LIMIT_CODE, "error", 0, min(len(data), MAX_INPUT_BYTES)))
        else:
            self.lines, early_diagnostics = physical_lines(
                data,
                diagnose_lone_carriage_returns=self._extended_document,
            )
            for diagnostic in early_diagnostics:
                self.diagnostics.append(diagnostic)
        self.text_lines: list[str] = []
        self.workbook: dict[str, Any] = {
            "settings": {"locale": "en-US", "timezone": "UTC", "formula_profile": "portable-a1@1"},
            "book": None,
            "styles": [],
            "names": [],
            "capabilities": [],
            "extensions": [],
            "sheets": [],
        }
        self._sheet_ids: dict[str, dict[str, Any]] = {}
        self._style_ids: set[str] = set()
        # Rust reserves declaration identifiers before validating the rest of
        # a style/name declaration. Keep those reservations separate from the
        # semantically projected objects so malformed declarations still
        # collide with later declarations without leaking into the workbook.
        self._reserved_value_ids: set[str] = set()
        self._table_ids: dict[str, dict[str, Any]] = {}
        self._name_ids: dict[str, dict[str, Any]] = {}
        self._capabilities: dict[str, dict[str, Any]] = {}
        self._extensions: list[dict[str, Any]] = []
        self._extension_scope_keys: list[tuple[str, ...]] = []
        self._seen_book = False
        self._current_sheet: dict[str, Any] | None = None
        # A recognized `@sheet` is a section boundary even when its arguments
        # cannot form a semantic sheet.  Keep that syntactic fact separately
        # so recovery cannot attach later content to the preceding sheet or
        # reinterpret it as workbook scope.
        self._saw_sheet_boundary = False
        self._duplicate_declaration_reported = False

    def diagnostic(self, code: str, line: PhysicalLine, severity: str = "error", end: int | None = None) -> None:
        self.diagnostics.append(Diagnostic(code, severity, line.start, line.content_end if end is None else end))

    def duplicate_declaration(self, line: PhysicalLine) -> None:
        """Emit the corpus's one stable declaration-conflict diagnostic.

        The normative `duplicate_ids` fixture contains more than one duplicate
        source construct but declares one `MS1301`.  Recovery therefore keeps
        parsing later constructs while reporting this class once, rather than
        letting incidental traversal order determine the multiplicity.
        """

        if not self._duplicate_declaration_reported:
            self.diagnostic("MS1301", line)
            self._duplicate_declaration_reported = True

    def line_at(self, offset: int) -> PhysicalLine:
        """Return the physical line owning a byte offset."""

        for line in self.lines:
            if offset < line.end:
                return line
        # `physical_lines` deliberately stops retaining structure after its
        # line cap. Encoding diagnostics still need to identify a later
        # offending byte, so derive that one line without materializing the
        # discarded suffix.
        start = self.data.rfind(b"\n", 0, offset) + 1
        line_feed = self.data.find(b"\n", offset)
        if line_feed == -1:
            return PhysicalLine(start, len(self.data), len(self.data), "none")
        if line_feed > start and self.data[line_feed - 1] == 0x0D:
            return PhysicalLine(start, line_feed - 1, line_feed + 1, "crlf")
        return PhysicalLine(start, line_feed, line_feed + 1, "lf")

    def decode(self) -> bool:
        # Encoding faults are their own diagnostic classes: `MS1002` for a
        # byte-order mark and `MS1003` for invalid UTF-8, reported over the
        # offending line's content like every other line-scoped diagnostic.
        if self.data.startswith(b"\xef\xbb\xbf"):
            self.diagnostic("MS1002", self.line_at(0))
        try:
            self.data.decode("utf-8")
        except UnicodeDecodeError as error:
            self.diagnostic("MS1003", self.line_at(error.start))
            return False
        self.text_lines = [self.data[line.start:line.content_end].decode("utf-8") for line in self.lines]
        return True

    def parse(self) -> dict[str, Any]:
        if self.input_limited:
            return self.projection()
        if not self.decode():
            # Rust still scans bare CSV syntax after finding invalid UTF-8, so
            # a lone CR retains its CSV diagnostic even though semantic
            # lowering is withheld. The extended outer-parser recovery remains
            # intentionally unchanged.
            if not self._is_extended_document():
                diagnostics_start = len(self.diagnostics.items)
                first_line = self.lines[0] if self.lines else PhysicalLine(0, 0, 0, "none")
                self._parse_csv(
                    0,
                    len(self.data),
                    first_line,
                    diagnostics_at_source=True,
                    diagnostics_only=True,
                )
                self._deduplicate_bare_csv_diagnostics(diagnostics_start)
            return self.projection()

        # Marksheet selects the extended grammar first, then probes the first
        # physical row for the aligned-grid signature. Every other valid UTF-8
        # byte sequence is one implicit A1 CSV block. A marker
        # after a forbidden BOM still selects extended syntax solely so its
        # malformed header can be recovered and diagnosed rather than silently
        # becoming a CSV field.
        if not self._is_extended_document():
            self._aligned_grid_document = self._has_aligned_grid_signature()
            if self._aligned_grid_document:
                self.lines, early_diagnostics = physical_lines(
                    self.data,
                    diagnose_lone_carriage_returns=True,
                    split_lone_carriage_returns=True,
                    lone_carriage_return_code="MS1004",
                )
                for diagnostic in early_diagnostics:
                    self.diagnostics.append(diagnostic)
                self.text_lines = [
                    self.data[line.start:line.content_end].decode("utf-8") for line in self.lines
                ]
                self._parse_aligned_grid()
            elif self._has_markdown_table_signature():
                self._markdown_table_document = True
                self.lines, early_diagnostics = physical_lines(
                    self.data,
                    diagnose_lone_carriage_returns=True,
                    split_lone_carriage_returns=True,
                    lone_carriage_return_code="MS1004",
                )
                for diagnostic in early_diagnostics:
                    self.diagnostics.append(diagnostic)
                self.text_lines = [
                    self.data[line.start:line.content_end].decode("utf-8") for line in self.lines
                ]
                self._parse_markdown_table()
            else:
                self._parse_bare_csv()
            return self.projection()

        self._parse_extended_document()
        return self.projection()

    def _is_extended_document(self) -> bool:
        return self._extended_document

    def _has_aligned_grid_signature(self) -> bool:
        """Return whether the first physical row selects aligned-grid.

        The probe intentionally shares the aligned row scanner with parsing:
        a bar inside a valid whole-cell JSON string is data, while a malformed
        quoted span cannot hide a qualified bar from source-form detection.
        """

        if not self.lines:
            return False
        first = self.lines[0]
        probe_start = first.start
        # A forbidden BOM is still diagnosed, but source-form probing may
        # recover after it just like the Rust scanner.
        if first.start == 0 and self.data.startswith(b"\xef\xbb\xbf"):
            probe_start = 3
        probe = self.data[probe_start:]
        # A valid first CSV record with an actual comma is ordinary CSV rather
        # than aligned-grid input. This check belongs only to the aligned
        # probe: a later Markdown-table signature may still select Markdown.
        if self._first_csv_record_has_comma(probe):
            return False
        raw = probe[:first.content_end - probe_start]
        # The initial bare-CSV-compatible line pass retains lone CR as data;
        # aligned selection, like Rust's scanner, treats it as a physical row
        # boundary before reparsing it with MS1004 recovery below.
        raw = raw.split(b"\r", 1)[0]
        trimmed = raw.strip(b" \t")
        if trimmed.startswith(b'"') and decode_aligned_json_string(trimmed) is not None:
            return False

        cursor = 0
        csv_field_start = True
        while cursor < len(raw):
            if raw[cursor] == 0x22 and csv_field_start:
                after_quote = self._valid_rfc_quoted_field_end(probe, cursor)
                if after_quote is not None:
                    cursor = after_quote
                    csv_field_start = False
                    continue
            if raw[cursor:cursor + 3] == b"\xe2\x94\x82":
                before = cursor == 0 or raw[cursor - 1] in (0x20, 0x09)
                after = cursor + 3 == len(raw) or raw[cursor + 3] in (0x20, 0x09)
                if before and after:
                    return True
            csv_field_start = raw[cursor] == 0x2C
            cursor += 1
        return False

    @staticmethod
    def _first_csv_record_has_comma(raw: bytes) -> bool:
        """Return whether the first complete CSV record is valid and multi-field."""

        cursor = 0
        has_comma = False
        while True:
            if cursor >= len(raw):
                return has_comma
            if raw[cursor] == 0x22:
                cursor += 1
                closed = False
                while cursor < len(raw):
                    if raw[cursor] == 0x22 and cursor + 1 < len(raw) and raw[cursor + 1] == 0x22:
                        cursor += 2
                    elif raw[cursor] == 0x22:
                        cursor += 1
                        closed = True
                        break
                    elif raw[cursor] == 0x0D and (
                        cursor + 1 == len(raw) or raw[cursor + 1] != 0x0A
                    ):
                        return False
                    else:
                        cursor += 1
                if not closed:
                    return False
            else:
                while cursor < len(raw) and raw[cursor] not in (0x2C, 0x0A, 0x0D):
                    if raw[cursor] == 0x22:
                        return False
                    cursor += 1

            if cursor >= len(raw):
                return has_comma
            if raw[cursor] == 0x2C:
                has_comma = True
                cursor += 1
            elif raw[cursor] == 0x0A:
                return has_comma
            elif cursor + 1 < len(raw) and raw[cursor:cursor + 2] == b"\r\n":
                return has_comma
            else:
                return False

    @staticmethod
    def _valid_rfc_quoted_field_end(raw: bytes, start: int) -> int | None:
        cursor = start + 1
        while cursor < len(raw):
            if raw[cursor] == 0x0D and (cursor + 1 == len(raw) or raw[cursor + 1] != 0x0A):
                return None
            if raw[cursor] != 0x22:
                cursor += 1
                continue
            if cursor + 1 < len(raw) and raw[cursor + 1] == 0x22:
                cursor += 2
                continue
            after = cursor + 1
            if (
                after == len(raw)
                or raw[after] in (0x2C, 0x0A)
                or (raw[after] == 0x0D and after + 1 < len(raw) and raw[after + 1] == 0x0A)
            ):
                return after
            return None
        return None

    def _has_markdown_table_signature(self) -> bool:
        start = 3 if self.data.startswith(b"\xef\xbb\xbf") else 0
        if start >= len(self.data):
            return False
        header = self._next_table_line(self.data, start)
        if header.end >= len(self.data):
            return False
        delimiter = self._next_table_line(self.data, header.end)
        header_raw = self.data[header.start:header.content_end]
        delimiter_raw = self.data[delimiter.start:delimiter.content_end]
        header_width = sum(1 for _ in self._markdown_field_spans(header_raw))
        if header_width < 2:
            return False
        delimiter_width = 0
        for field_start, field_end in self._markdown_field_spans(delimiter_raw):
            if self._markdown_alignment(delimiter_raw[field_start:field_end]) is None:
                return False
            delimiter_width += 1
        return delimiter_width == header_width

    @staticmethod
    def _next_table_line(data: bytes, start: int) -> PhysicalLine:
        cursor = start
        while cursor < len(data) and data[cursor] not in (0x0A, 0x0D):
            cursor += 1
        if cursor == len(data):
            return PhysicalLine(start, cursor, cursor, "none")
        if data[cursor] == 0x0D and cursor + 1 < len(data) and data[cursor + 1] == 0x0A:
            return PhysicalLine(start, cursor, cursor + 2, "crlf")
        return PhysicalLine(start, cursor, cursor + 1, "lf" if data[cursor] == 0x0A else "cr")

    @staticmethod
    def _markdown_field_spans(raw: bytes) -> Iterable[tuple[int, int]]:
        trimmed_start = 0
        while trimmed_start < len(raw) and raw[trimmed_start] in (0x20, 0x09):
            trimmed_start += 1
        trimmed_end = len(raw)
        while trimmed_end > trimmed_start and raw[trimmed_end - 1] in (0x20, 0x09):
            trimmed_end -= 1

        fields_start = trimmed_start + 1 if raw[trimmed_start:trimmed_start + 1] == b"|" else 0
        fields_end = len(raw)
        if (
            trimmed_end > trimmed_start
            and trimmed_end - 1 >= fields_start
            and raw[trimmed_end - 1] == 0x7C
            and not MarksheetProjection._markdown_pipe_is_escaped(
                raw, trimmed_start, trimmed_end - 1
            )
        ):
            fields_end = trimmed_end - 1

        field_start = fields_start
        cursor = fields_start
        while cursor < fields_end:
            if (
                raw[cursor] == 0x5C
                and cursor + 1 < fields_end
                and raw[cursor + 1] in (0x5C, 0x7C)
            ):
                cursor += 2
                continue
            if raw[cursor] == 0x7C:
                yield field_start, cursor
                field_start = cursor + 1
            cursor += 1
        yield field_start, fields_end

    @staticmethod
    def _markdown_pipe_is_escaped(raw: bytes, start: int, pipe: int) -> bool:
        cursor = pipe
        while cursor > start and raw[cursor - 1] == 0x5C:
            cursor -= 1
        return (pipe - cursor) % 2 == 1

    @staticmethod
    def _markdown_alignment(raw: bytes) -> str | None:
        token = raw.strip(b" \t")
        left = token.startswith(b":")
        right = token.endswith(b":")
        hyphens = token[int(left):len(token) - int(right) if right else len(token)]
        if len(hyphens) < 3 or any(byte != 0x2D for byte in hyphens):
            return None
        if left and right:
            return "center"
        if left:
            return "left"
        if right:
            return "right"
        return "none"

    @staticmethod
    def _decode_markdown_token(raw: bytes) -> str:
        decoded = bytearray()
        cursor = 0
        while cursor < len(raw):
            if (
                raw[cursor] == 0x5C
                and cursor + 1 < len(raw)
                and raw[cursor + 1] in (0x5C, 0x7C)
            ):
                decoded.append(raw[cursor + 1])
                cursor += 2
            else:
                decoded.append(raw[cursor])
                cursor += 1
        return decoded.decode("utf-8")

    @staticmethod
    def _aligned_delimiters(raw: bytes) -> tuple[list[int], bool, bool]:
        """Find structural aligned bars and report malformed quote state.

        Offsets are relative to ``raw``.  Candidate bars seen while a quoted
        cell is open are held until that quote proves to be one valid JSON
        string; this is what makes malformed quoting visible to detection.
        """

        delimiters: list[int] = []
        deferred: list[int] = []
        deferred_overflow = False
        quote_start: int | None = None
        escaped = False
        closed_quote = False
        quote_invalid = False
        after_close = False
        cell_start = 0
        malformed = False

        # Keep the small state machine byte-oriented so source offsets remain
        # byte offsets even for non-ASCII cell contents.
        for index, byte in enumerate(raw):
            qualified = byte == 0xE2 and raw[index:index + 3] == b"\xe2\x94\x82"
            if qualified:
                # U+2502 is three UTF-8 bytes. Adjacent qualification is based
                # on the decoded character's immediate ASCII neighbors.
                before = index > 0 and raw[index - 1] in (0x20, 0x09)
                after = index + 3 == len(raw) or raw[index + 3] in (0x20, 0x09)
                if (before or index == 0) and (after or index + 3 == len(raw)):
                    if quote_start is not None and not closed_quote:
                        if len(deferred) < MAX_CSV_FIELDS_PER_ROW:
                            deferred.append(index)
                        else:
                            deferred_overflow = True
                        continue
                    if quote_start is not None and closed_quote and quote_invalid:
                        if deferred_overflow or len(delimiters) + len(deferred) >= MAX_CSV_FIELDS_PER_ROW:
                            return delimiters, malformed, True
                        delimiters.extend(deferred)
                        deferred = []
                    if len(delimiters) >= MAX_CSV_FIELDS_PER_ROW - 1:
                        return delimiters, malformed, True
                    delimiters.append(index)
                    cell_start = index + 3
                    quote_start = None
                    closed_quote = False
                    quote_invalid = False
                    after_close = False
                continue

            if quote_start is not None and not closed_quote:
                if escaped:
                    escaped = False
                elif byte == 0x5C:
                    escaped = True
                elif byte == 0x22:
                    candidate = raw[quote_start:index + 1]
                    valid = decode_aligned_json_string(candidate) is not None
                    if valid:
                        deferred = []
                        deferred_overflow = False
                    else:
                        if deferred_overflow or len(delimiters) + len(deferred) >= MAX_CSV_FIELDS_PER_ROW:
                            return delimiters, malformed, True
                        delimiters.extend(deferred)
                        deferred = []
                        quote_invalid = True
                        malformed = True
                    closed_quote = True
                    after_close = True
                continue

            if after_close:
                if byte not in (0x20, 0x09):
                    # A closing quote with trailing non-padding is not a
                    # whole-cell JSON string. Deferred bars become structural.
                    if deferred:
                        if deferred_overflow or len(delimiters) + len(deferred) >= MAX_CSV_FIELDS_PER_ROW:
                            return delimiters, malformed, True
                        delimiters.extend(deferred)
                        deferred = []
                    quote_invalid = True
                    malformed = True
                    after_close = False
                continue

            if byte == 0x22:
                # A JSON quote is recognized only at the trimmed cell start.
                prefix = raw[cell_start:index]
                if all(value in (0x20, 0x09) for value in prefix):
                    quote_start = index
                    closed_quote = False
                    quote_invalid = False
                    escaped = False
                    continue
                malformed = True

        if quote_start is not None and not closed_quote:
            # An unterminated quote does not shield its deferred candidates.
            if deferred_overflow or len(delimiters) + len(deferred) >= MAX_CSV_FIELDS_PER_ROW:
                return delimiters, malformed, True
            delimiters.extend(deferred)
            malformed = True
        elif deferred and quote_invalid:
            if deferred_overflow or len(delimiters) + len(deferred) >= MAX_CSV_FIELDS_PER_ROW:
                return delimiters, malformed, True
            delimiters.extend(deferred)
        return sorted(set(delimiters)), malformed, False

    def _parse_aligned_grid(self) -> None:
        """Lower an aligned-grid stream as the implicit unnamed A1 block."""

        source_span = [0, len(self.data)]
        sheet = {
            "id": BARE_CSV_SHEET_ID,
            "label": BARE_CSV_SHEET_LABEL,
            "span": source_span,
            "items": [],
        }
        self.workbook["sheets"].append(sheet)
        self._sheet_ids[BARE_CSV_SHEET_ID] = sheet
        self._current_sheet = sheet

        rows: list[list[dict[str, Any]]] = []
        malformed = False
        cell_count = 0
        for index, line in enumerate(self.lines):
            if index >= MAX_CSV_ROWS:
                self.diagnostic("MS1102", line)
                return
            row, row_malformed, resource_limited = self._parse_aligned_row(line)
            if resource_limited or cell_count + len(row) > MAX_CSV_CELLS:
                if not resource_limited:
                    self.diagnostic("MS1102", line)
                return
            rows.append(row)
            cell_count += len(row)
            malformed = malformed or row_malformed

        if not rows:
            self.diagnostic("MS1101", self.lines[0] if self.lines else PhysicalLine(0, 0, 0, "none"))
            return
        width = len(rows[0])
        if not width or any(len(row) != width for row in rows):
            self.diagnostics.append(Diagnostic("MS1204", "error", 0, len(self.data)))
            return
        sheet["items"].append({
            "kind": "block",
            "anchor": BARE_CSV_BLOCK_ANCHOR.copy(),
            "span": source_span,
            "body_span": source_span,
            "rows": rows,
        })

    def _parse_aligned_row(
        self, line: PhysicalLine
    ) -> tuple[list[dict[str, Any]], bool, bool]:
        raw = self.data[line.start:line.content_end]
        delimiters, malformed, resource_limited = self._aligned_delimiters(raw)
        if resource_limited:
            self.diagnostic("MS1102", line)
            return [], malformed, True
        segments: list[tuple[int, int]] = []
        if delimiters:
            segments.append((0, delimiters[0]))
            for previous, current in zip(delimiters, delimiters[1:]):
                segments.append((previous + 3, current))
            segments.append((delimiters[-1] + 3, len(raw)))
        else:
            segments.append((0, len(raw)))
        row: list[dict[str, Any]] = []
        for start, end in segments:
            if end - start > MAX_CSV_FIELD_BYTES:
                self.diagnostic("MS1102", line)
                return [], malformed, True
            segment = raw[start:end]
            trimmed = segment.strip(b" \t")
            token_start = start + len(segment) - len(segment.lstrip(b" \t"))
            token_end = end - len(segment) + len(segment.rstrip(b" \t"))
            valid = True
            try:
                text = trimmed.decode("utf-8")
            except UnicodeDecodeError:
                text = trimmed.decode("utf-8", "replace")
                valid = False
            if trimmed.startswith(b'"'):
                decoded = decode_aligned_json_string(trimmed)
                if decoded is None:
                    valid = False
                else:
                    text = decoded
            if not valid:
                malformed = True
                self.diagnostics.append(
                    Diagnostic(
                        "MS1103",
                        "error",
                        line.start + token_start,
                        line.start + token_end,
                    )
                )
            row.append({
                "source": {
                    "span": [line.start + token_start, line.start + token_end],
                    "raw": raw[token_start:token_end].decode("utf-8", "replace"),
                },
                "value": self._scalar(text, line.start + token_start, line.start + token_end),
            })
        return row, malformed, False

    def _parse_markdown_table(self) -> None:
        """Lower one strict whole-document Markdown table as an implicit block."""

        source_span = [0, len(self.data)]
        sheet = {
            "id": BARE_CSV_SHEET_ID,
            "label": BARE_CSV_SHEET_LABEL,
            "span": source_span,
            "items": [],
        }
        self.workbook["sheets"].append(sheet)
        self._sheet_ids[BARE_CSV_SHEET_ID] = sheet
        self._current_sheet = sheet
        if len(self.lines) < 2:
            self.diagnostic("MS1204", self.lines[0])
            return

        header_start = self.lines[0].start
        if header_start == 0 and self.data.startswith(b"\xef\xbb\xbf"):
            header_start = 3
        header, limited = self._parse_markdown_row(self.lines[0], header_start)
        if limited:
            return
        cell_count = len(header)

        delimiter_line = self.lines[1]
        delimiter_raw = self.data[delimiter_line.start:delimiter_line.content_end]
        delimiter_count = 0
        for start, end in self._markdown_field_spans(delimiter_raw):
            delimiter_count += 1
            if delimiter_count > MAX_CSV_FIELDS_PER_ROW or end - start > MAX_CSV_FIELD_BYTES:
                self.diagnostic("MS1102", delimiter_line)
                return
            cell_count += 1
            if cell_count > MAX_CSV_CELLS:
                self.diagnostic("MS1102", delimiter_line)
                return

        rows = [header]
        for line_index, line in enumerate(self.lines[2:], start=2):
            if line_index >= MAX_CSV_ROWS:
                self.diagnostic("MS1102", line)
                return
            row, limited = self._parse_markdown_row(line, line.start)
            if limited or cell_count + len(row) > MAX_CSV_CELLS:
                if not limited:
                    self.diagnostic("MS1102", line)
                return
            rows.append(row)
            cell_count += len(row)

        width = len(header)
        if delimiter_count != width or width < 2 or any(len(row) != width for row in rows):
            # The public projection normalizes implicit-grid structural errors
            # to the first physical record, matching the Rust reference
            # projection's source-link policy.
            self.diagnostic("MS1204", self.lines[0])
            return
        sheet["items"].append({
            "kind": "block",
            "anchor": BARE_CSV_BLOCK_ANCHOR.copy(),
            "span": source_span,
            "body_span": source_span,
            "rows": rows,
        })

    def _parse_markdown_row(
        self, line: PhysicalLine, content_start: int
    ) -> tuple[list[dict[str, Any]], bool]:
        raw = self.data[content_start:line.content_end]
        row: list[dict[str, Any]] = []
        for start, end in self._markdown_field_spans(raw):
            if len(row) >= MAX_CSV_FIELDS_PER_ROW or end - start > MAX_CSV_FIELD_BYTES:
                self.diagnostic("MS1102", line)
                return [], True
            segment = raw[start:end]
            token = segment.strip(b" \t")
            token_start = start + len(segment) - len(segment.lstrip(b" \t"))
            token_end = end - len(segment) + len(segment.rstrip(b" \t"))
            text = self._decode_markdown_token(token)
            absolute_start = content_start + token_start
            absolute_end = content_start + token_end
            row.append({
                "source": {
                    "span": [absolute_start, absolute_end],
                    "raw": self.data[absolute_start:absolute_end].decode("utf-8"),
                },
                "value": self._scalar(text, absolute_start, absolute_end),
            })
        return row, False

    def _parse_bare_csv(self) -> None:
        """Lower a whole source stream as one implicit, unnamed CSV block."""

        source_span = [0, len(self.data)]
        sheet = {
            "id": BARE_CSV_SHEET_ID,
            "label": BARE_CSV_SHEET_LABEL,
            # Bare CSV has no authored @sheet directive. Its source ownership
            # is the entire byte stream, matching the implicit block below.
            "span": source_span,
            "items": [],
        }
        self.workbook["sheets"].append(sheet)
        self._sheet_ids[BARE_CSV_SHEET_ID] = sheet
        self._current_sheet = sheet

        first_line = self.lines[0] if self.lines else PhysicalLine(0, 0, 0, "none")
        diagnostics_start = len(self.diagnostics.items)
        rows = self._parse_csv(0, len(self.data), first_line, diagnostics_at_source=True)
        self._deduplicate_bare_csv_diagnostics(diagnostics_start)

        if not rows:
            self.diagnostic("MS1101", first_line)
            return
        width = len(rows[0])
        if not width or any(len(row) != width for row in rows):
            self.diagnostic("MS1204", first_line)
            return
        sheet["items"].append(
            {
                "kind": "block",
                "anchor": BARE_CSV_BLOCK_ANCHOR.copy(),
                "span": source_span,
                "body_span": source_span,
                "rows": rows,
            }
        )

    def _deduplicate_bare_csv_diagnostics(self, start: int) -> None:
        """Match the reference projection's per-bare-CSV diagnostic normalization."""

        seen: set[tuple[str, str, int, int]] = set()
        retained: list[Diagnostic] = []
        for diagnostic in self.diagnostics.items[start:]:
            key = (diagnostic.code, diagnostic.severity, diagnostic.start, diagnostic.end)
            if key not in seen:
                seen.add(key)
                retained.append(diagnostic)
        self.diagnostics.items[start:] = retained

    def _parse_extended_document(self) -> None:
        if not self.lines or self.text_lines[0] != "#!marksheet 0.1":
            first = self.lines[0] if self.lines else PhysicalLine(0, 0, 0, "none")
            self.diagnostic("MS1001", first)

        line_index = 0
        while line_index < len(self.lines):
            line = self.lines[line_index]
            text = self.text_lines[line_index]
            # A malformed or missing header is diagnosed above, but the first
            # line is still ordinary source during recovery unless it is an
            # actual version-header attempt. In particular, an `@sheet` after
            # a malformed marker must survive recovery rather than being
            # silently skipped by the scanner.
            if line_index == 0 and text.startswith("#!marksheet"):
                line_index += 1
                continue
            if line.content_end - line.start > MAX_DIRECTIVE_BYTES:
                self.diagnostic(STRUCTURAL_LIMIT_CODE, line)
                line_index += 1
                continue
            if not text or text.startswith("#"):
                line_index += 1
                continue
            if not text.startswith("@"):
                self.diagnostic("MS1101", line)
                line_index += 1
                continue
            directive, remainder = self._directive(text)
            if directive in {"block", "table"}:
                line_index = self._parse_csv_item(directive, remainder, line_index)
            elif directive == "extension":
                line_index = self._parse_extension(remainder, line_index)
            else:
                self._parse_directive(directive, remainder, line)
                line_index += 1

        self._validate_references()
        self._extension_diagnostics()

    def projection(self) -> dict[str, Any]:
        diagnostics = sorted(
            (diagnostic.projection() for diagnostic in self.diagnostics),
            key=lambda item: (item["span"][0], item["span"][1], item["code"], item["severity"]),
        )
        required_unavailable = any(
            item["code"] == "MS3101" and item["severity"] == "error" for item in diagnostics
        )
        return {
            "schema": SCHEMA,
            "source": {
                "byte_length": len(self.data),
                "sha256": hashlib.sha256(self.data).hexdigest(),
                "physical_lines": [line.projection() for line in self.lines],
            },
            "workbook": self.workbook,
            "diagnostics": diagnostics,
            "completeness": {
                "calculation_complete": not required_unavailable,
                "rendering_complete": not required_unavailable,
            },
        }

    @staticmethod
    def _directive(text: str) -> tuple[str, str]:
        if not text.startswith("@"):
            return "", text[1:]
        # The Rust scanner ends a directive name at any ASCII whitespace but
        # consumes only literal spaces before the argument span.  A tab after
        # the name therefore remains part of the first argument and is
        # rejected by the outer core grammar instead of being normalized into
        # a valid separator here.
        cursor = 1
        while cursor < len(text) and text[cursor] not in "\t\n\v\f\r ":
            cursor += 1
        name = text[1:cursor]
        if re.fullmatch(r"[a-z][a-z0-9-]*", name) is None:
            return "", text[1:]
        while cursor < len(text) and text[cursor] == " ":
            cursor += 1
        return name, text[cursor:]

    def _tokens(self, value: str, line: PhysicalLine) -> list[Token] | None:
        """Tokenize a directive tail, decoding JSON strings without regex shortcuts.

        Each token keeps its source spelling flag so call sites whose grammar
        requires a bare token can reject an equivalent JSON string.
        """
        if len(value.encode("utf-8")) > MAX_DIRECTIVE_BYTES:
            self.diagnostic(STRUCTURAL_LIMIT_CODE, line)
            return None
        tokens: list[Token] = []
        index = 0
        while index < len(value):
            while index < len(value) and value[index] == " ":
                index += 1
            if index == len(value):
                break
            if value[index] == '"':
                decoder = json.JSONDecoder()
                try:
                    token, size = decoder.raw_decode(value[index:])
                except json.JSONDecodeError:
                    self.diagnostic("MS1101", line)
                    return None
                if not isinstance(token, str):
                    self.diagnostic("MS1101", line)
                    return None
                if index + size < len(value) and value[index + size] != " ":
                    self.diagnostic("MS1101", line)
                    return None
                tokens.append(Token(token, True))
                if len(token.encode("utf-8")) > MAX_TOKEN_BYTES or len(tokens) > MAX_TOKENS_PER_DIRECTIVE:
                    self.diagnostic(STRUCTURAL_LIMIT_CODE, line)
                    return None
                index += size
                continue
            end = index
            in_brackets = False
            while end < len(value):
                character = value[end]
                if character == "[" and not in_brackets:
                    in_brackets = True
                    end += 1
                    continue
                if character == "]" and in_brackets:
                    if end + 1 < len(value) and value[end + 1] == "]":
                        end += 2
                        continue
                    in_brackets = False
                    end += 1
                    continue
                if character == " " and not in_brackets:
                    break
                end += 1
            tokens.append(Token(value[index:end], False))
            if end - index > MAX_TOKEN_BYTES or len(tokens) > MAX_TOKENS_PER_DIRECTIVE:
                self.diagnostic(STRUCTURAL_LIMIT_CODE, line)
                return None
            index = end
        return tokens

    def _properties(
        self, tail: str, line: PhysicalLine, allowed: set[str], *, recover: bool = False
    ) -> dict[str, PropertyValue] | None:
        properties: dict[str, PropertyValue] = {}
        # Properties have no whitespace around '=' but a JSON string value may
        # itself contain whitespace.  Parse the name and value as a pair rather
        # than splitting the complete directive on whitespace.
        index = 0
        decoder = json.JSONDecoder()
        while index < len(tail):
            while index < len(tail) and tail[index] == " ":
                index += 1
            if index == len(tail):
                break
            match = re.match(r"([a-z][a-z0-9-]*)=", tail[index:])
            if not match:
                self.diagnostic("MS1101", line)
                if recover:
                    token_end = self._property_token_end(tail, index)
                    token = tail[index:token_end]
                    # Rust retains a syntactically complete key=value token
                    # with invalid outer whitespace as an invalid property,
                    # then still lowers following properties. Other malformed
                    # token shapes stop property parsing altogether.
                    if (
                        "=" in token
                        and any(character.isspace() for character in token)
                        and self._property_value_is_lexically_valid(token.split("=", 1)[1])
                    ):
                        index = token_end
                        continue
                return None
            key = match.group(1)
            index += match.end()
            if not PROPERTY_KEY.fullmatch(key) or key not in allowed or key in properties:
                self.diagnostic("MS1101", line)
                if not recover:
                    return None
                if index < len(tail) and tail[index] == '"':
                    try:
                        _, size = decoder.raw_decode(tail[index:])
                    except json.JSONDecodeError:
                        return properties
                    index += size
                else:
                    while index < len(tail) and tail[index] != " ":
                        index += 1
                continue
            if index < len(tail) and tail[index] == '"':
                try:
                    parsed, size = decoder.raw_decode(tail[index:])
                except json.JSONDecodeError:
                    self.diagnostic("MS1101", line)
                    return None
                if not isinstance(parsed, str):
                    self.diagnostic("MS1101", line)
                    return None
                if not self._unicode_scalar_string(parsed):
                    self.diagnostic("MS1101", line)
                    return None
                if index + size < len(tail) and tail[index + size] != " ":
                    self.diagnostic("MS1101", line)
                    return None
                if len(parsed.encode("utf-8")) > MAX_TOKEN_BYTES:
                    self.diagnostic(STRUCTURAL_LIMIT_CODE, line)
                    return None
                properties[key] = PropertyValue("string", parsed)
                index += size
            else:
                end = index
                while end < len(tail) and tail[end] != " ":
                    end += 1
                raw = tail[index:end]
                if raw == "true" or raw == "false":
                    properties[key] = PropertyValue("boolean", raw == "true")
                elif NUMBER.fullmatch(raw):
                    if len(raw) > MAX_TOKEN_BYTES:
                        self.diagnostic(STRUCTURAL_LIMIT_CODE, line)
                        return None
                    try:
                        value = float(raw)
                    except ValueError:
                        self.diagnostic("MS1101", line)
                        return None
                    if not math.isfinite(value):
                        self.diagnostic("MS1101", line)
                        return None
                    properties[key] = PropertyValue("number", value)
                elif IDENTIFIER.fullmatch(raw):
                    properties[key] = PropertyValue("bare", raw)
                else:
                    self.diagnostic("MS1101", line)
                    return None
                index = end
        return properties

    @staticmethod
    def _property_token_end(tail: str, index: int) -> int:
        """Return the end of one outer property token without normalizing it."""

        in_string = False
        escaped = False
        while index < len(tail):
            character = tail[index]
            if character == '"' and not escaped:
                in_string = not in_string
            elif character == "\\" and in_string:
                escaped = not escaped
            else:
                escaped = False
            if character == " " and not in_string:
                break
            index += 1
        return index

    @staticmethod
    def _property_value_is_lexically_valid(value: str) -> bool:
        """Match Rust's property-value admission before recovering a bad key."""

        if not value:
            return False
        if value.startswith('"'):
            try:
                parsed, size = json.JSONDecoder().raw_decode(value)
            except json.JSONDecodeError:
                return False
            return (
                isinstance(parsed, str)
                and MarksheetProjection._unicode_scalar_string(parsed)
                and size == len(value)
            )
        if value in {"true", "false"} or IDENTIFIER.fullmatch(value) is not None:
            return True
        if NUMBER.fullmatch(value) is None:
            return False
        try:
            return math.isfinite(float(value))
        except ValueError:
            return False

    @staticmethod
    def _unicode_scalar_string(value: str) -> bool:
        """Reject lone UTF-16 surrogate escapes that serde_json does not admit."""

        return all(not 0xD800 <= ord(character) <= 0xDFFF for character in value)

    def _authored_book_properties(self, line: PhysicalLine) -> dict[str, str]:
        """Project recognized book keys using Rust's source-level recovery rule."""

        text = self.data[line.start:line.content_end].decode("utf-8")
        properties: dict[str, str] = {}
        for key in ("locale", "timezone", "formula-profile"):
            if self._has_top_level_book_property(text, key):
                settings_key = key.replace("-", "_")
                properties[key] = self.workbook["settings"][settings_key]
        return properties

    @staticmethod
    def _has_top_level_book_property(text: str, key: str) -> bool:
        """Find a recognized key outside JSON strings without normalizing recovery.

        This intentionally records a recognized key in a malformed outer token
        (such as a tab before ``locale=``), matching Rust's recovery-backed
        provenance. It must not treat text inside a JSON value as another
        property, including after an escaped quote.
        """

        index = 0
        in_string = False
        escaped = False
        token_start = True
        while index < len(text):
            character = text[index]
            if in_string:
                if character == '"' and not escaped:
                    in_string = False
                    escaped = False
                elif character == "\\":
                    escaped = not escaped
                else:
                    escaped = False
            else:
                if token_start and text.startswith(f"{key}=", index):
                    return True
                if character == '"':
                    in_string = True
                    escaped = False
                    token_start = False
                elif character in " \t\r\n\v\f":
                    token_start = True
                else:
                    token_start = False
            index += 1
        return False

    def _parse_directive(self, directive: str, remainder: str, line: PhysicalLine) -> None:
        if directive == "book":
            if self._saw_sheet_boundary:
                self.diagnostic("MS1101", line)
                return
            if self._seen_book:
                self.duplicate_declaration(line)
                return
            self._seen_book = True
            self.workbook["book"] = {
                "span": span_of_line(line),
                "properties": self._authored_book_properties(line),
            }
            diagnostics_start = len(self.diagnostics.items)
            properties = self._properties(
                remainder, line, {"locale", "timezone", "formula-profile"}, recover=True
            )
            if properties is None:
                return
            valid_properties: dict[str, str] = {}
            invalid_property_value = False
            for key, value in properties.items():
                if value.kind == "string" and isinstance(value.value, str):
                    valid_properties[key] = value.value
                else:
                    invalid_property_value = True
            if invalid_property_value and not any(
                diagnostic.code == "MS1101"
                and diagnostic.start == line.start
                and diagnostic.end == line.content_end
                for diagnostic in self.diagnostics.items[diagnostics_start:]
            ):
                self.diagnostic("MS1101", line)
            self.workbook["settings"].update(
                {
                    key.replace("-", "_"): value
                    for key, value in valid_properties.items()
                }
            )
            # The reference projection exposes every recognized key present
            # in the authored source, using the final recovered setting. This
            # retains defaults for malformed properties while preserving later
            # valid space-separated values.
            self.workbook["book"] = {
                "span": span_of_line(line),
                "properties": self._authored_book_properties(line),
            }
            return
        if directive == "sheet":
            self._current_sheet = None
            self._saw_sheet_boundary = True
            tokens = self._tokens(remainder, line)
            if tokens is None or len(tokens) != 2:
                self.diagnostic("MS1101", line)
                return
            # The sheet identifier is a bare identifier; only the label is a
            # JSON string.
            if tokens[0].quoted or not IDENTIFIER.fullmatch(tokens[0].text):
                self.diagnostic("MS1201", line)
                return
            if not tokens[1].quoted:
                self.diagnostic("MS1101", line)
                return
            identifier = tokens[0].text
            if identifier in self._sheet_ids:
                self.duplicate_declaration(line)
                return
            sheet = {"id": identifier, "label": tokens[1].text, "span": span_of_line(line), "items": []}
            self._sheet_ids[identifier] = sheet
            self.workbook["sheets"].append(sheet)
            self._current_sheet = sheet
            return
        if directive == "style":
            if self._saw_sheet_boundary:
                self.diagnostic("MS1101", line)
                return
            split = remainder.lstrip(" ").split(" ", 1)
            if not split or not IDENTIFIER.fullmatch(split[0]):
                self.diagnostic("MS1201", line)
                return
            identifier = split[0]
            if identifier in self._style_ids:
                self.duplicate_declaration(line)
                return
            self._style_ids.add(identifier)
            props = self._properties(
                split[1] if len(split) == 2 else "", line,
                {"bold", "italic", "wrap", "text-color", "fill", "font-size", "align", "valign", "number", "decimals", "currency"},
            )
            if props is None:
                return
            self._validate_style(props, line)
            self._style_ids.add(identifier)
            self.workbook["styles"].append({
                "id": identifier,
                "properties": {key: value.value for key, value in props.items()},
                "span": span_of_line(line),
            })
            return
        if directive == "name":
            if self._saw_sheet_boundary:
                self.diagnostic("MS1101", line)
                return
            match = re.match(r"([a-z][a-z0-9_]*) = ", remainder)
            if not match:
                self.diagnostic("MS1101", line)
                return
            identifier = match.group(1)
            if resembles_cell_address(identifier) or identifier in {"true", "false"}:
                self.diagnostic("MS1201", line)
                return
            if identifier in self._reserved_value_ids:
                self.duplicate_declaration(line)
                return
            self._reserved_value_ids.add(identifier)
            target = remainder[match.end():].strip(" ")
            if not target or has_outer_target_whitespace(target):
                self.diagnostic("MS1101", line)
                return
            self._name_ids[identifier] = {"id": identifier, "target": target, "span": span_of_line(line)}
            self.workbook["names"].append(self._name_ids[identifier])
            return
        if directive in {"use", "require"}:
            if self._saw_sheet_boundary:
                self.diagnostic("MS1101", line)
                return
            tokens = self._tokens(remainder, line)
            if tokens is None or len(tokens) != 1:
                self.diagnostic("MS1101", line)
                return
            # `@use`/`@require` spell the capability bare, so a JSON string is
            # rejected before the capability grammar is consulted.
            if tokens[0].quoted:
                self.diagnostic("MS1201", line)
                return
            capability = tokens[0].text
            match = EXTENSION_ID.fullmatch(capability)
            if not match or not valid_extension_id(capability):
                self.diagnostic("MS1101", line)
                return
            base = match.group(1)
            if base in self._capabilities:
                self.duplicate_declaration(line)
                return
            item = {"id": capability, "required": directive == "require", "span": span_of_line(line)}
            self._capabilities[base] = item
            self.workbook["capabilities"].append(item)
            return
        if directive in {"fill", "apply", "column", "row"}:
            if self._current_sheet is None:
                self.diagnostic("MS1101", line)
                return
            item = self._parse_sheet_item(directive, remainder, line)
            if item is not None:
                self._current_sheet["items"].append(item)
            return
        self.diagnostic("MS1101", line)

    def _validate_style(self, properties: dict[str, PropertyValue], line: PhysicalLine) -> None:
        valid = True
        for key in ("bold", "italic", "wrap"):
            if key in properties and properties[key].kind != "boolean":
                properties.pop(key)
                valid = False
        for key in ("text-color", "fill"):
            property_value = properties.get(key)
            if property_value is not None and not (
                property_value.kind == "string"
                and re.fullmatch(r"#[0-9A-Fa-f]{6}(?:[0-9A-Fa-f]{2})?", property_value.value) is not None
            ):
                properties.pop(key)
                valid = False
        if "font-size" in properties:
            font_size = properties["font-size"]
            if not (
                font_size.kind == "number"
                and math.isfinite(font_size.value)
                and font_size.value > 0
            ):
                properties.pop("font-size")
                valid = False
        if "align" in properties:
            align = properties["align"]
            if align.kind != "bare" or align.value not in {"left", "center", "right", "general"}:
                properties.pop("align")
                valid = False
        if "valign" in properties:
            valign = properties["valign"]
            if valign.kind != "bare" or valign.value not in {"top", "middle", "bottom"}:
                properties.pop("valign")
                valid = False
        if "number" in properties:
            number = properties["number"]
            if number.kind != "bare" or number.value not in {"general", "integer", "decimal", "percent", "currency", "date", "datetime"}:
                properties.pop("number")
                valid = False
        if "decimals" in properties:
            decimals = properties["decimals"]
            if not (
                decimals.kind == "number"
                and decimals.value.is_integer()
                and 0 <= decimals.value <= 15
            ):
                properties.pop("decimals")
                valid = False
        if "currency" in properties:
            currency = properties["currency"]
            if not (currency.kind == "string" and is_iso_4217_currency_code(currency.value)):
                properties.pop("currency")
                valid = False
        if properties.get("number") == PropertyValue("bare", "currency"):
            valid &= "currency" in properties
        if not valid:
            self.diagnostic("MS2201", line)

    def _parse_sheet_item(self, directive: str, remainder: str, line: PhysicalLine) -> dict[str, Any] | None:
        if directive == "fill":
            split = split_target_and_rest(remainder)
            if split is None:
                self.diagnostic("MS1101", line)
                return None
            target, formula = split
            if has_outer_target_whitespace(target) or not formula.startswith("="):
                self.diagnostic("MS1101", line)
                return None
            return {"kind": "fill", "target": target, "formula": formula, "span": span_of_line(line)}
        if directive == "apply":
            split = split_target_and_rest(remainder)
            if split is None:
                self.diagnostic("MS1101", line)
                return None
            target, styles_raw = split
            if has_outer_target_whitespace(target):
                self.diagnostic("MS1101", line)
                return None
            tokens = self._tokens(styles_raw, line)
            if tokens is None or not tokens:
                self.diagnostic("MS1101", line)
                return None
            # Keep syntactically valid but unresolved table targets for the
            # later sheet-aware validation pass. Malformed targets, like the
            # Rust lowerer, are rejected here and do not become items.
            if parse_range(target) is None and parse_table_target(target) is None:
                self.diagnostic("MS2102", line)
                return None
            styles: list[str] = []
            for token in tokens:
                # Style identifiers are bare; a quoted spelling is reported and
                # dropped so the remaining list still applies.
                if token.quoted:
                    self.diagnostic("MS1201", line)
                    continue
                if not IDENTIFIER.fullmatch(token.text):
                    self.diagnostic("MS1201", line)
                    continue
                styles.append(token.text)
            return {"kind": "apply", "target": target, "styles": styles, "span": span_of_line(line)}
        if directive in {"column", "row"}:
            tokens = self._tokens(remainder, line)
            if tokens is None:
                return None
            if len(tokens) != 2:
                self.diagnostic("MS1101", line)
                return None
            range_token, value_token = tokens
            # Both the range and the `width=`/`height=` value are bare tokens.
            if range_token.quoted:
                self.diagnostic("MS1202", line)
                return None
            range_value = self._parse_geometry_target(directive, range_token.text)
            if range_value is None:
                self.diagnostic("MS1202", line)
                return None
            if value_token.quoted:
                self.diagnostic("MS2201", line)
                return None
            prefix = "width=" if directive == "column" else "height="
            if not value_token.text.startswith(prefix):
                self.diagnostic("MS2201", line)
                return None
            raw_value = value_token.text[len(prefix):]
            if len(raw_value) > MAX_TOKEN_BYTES:
                self.diagnostic(STRUCTURAL_LIMIT_CODE, line)
                return None
            try:
                value = float(raw_value)
            except ValueError:
                value = float("nan")
            if not math.isfinite(value) or value <= 0 or not NUMBER.fullmatch(raw_value):
                self.diagnostic("MS2201", line)
                return None
            return {"kind": directive, "range": range_value, "value": raw_value, "span": span_of_line(line)}
        raise AssertionError(directive)

    @staticmethod
    def _parse_geometry_target(kind: str, target: str) -> dict[str, int] | None:
        if kind == "column":
            match = re.fullmatch(r"([A-Za-z]+)(?::([A-Za-z]+))?", target)
            if not match:
                return None
            first_text = match.group(1)
            second_text = match.group(2) or first_text
            if len(first_text) > 20 or len(second_text) > 20:
                return None
            first = column_number(first_text)
            second = column_number(second_text)
        else:
            match = re.fullmatch(r"([1-9][0-9]*)(?::([1-9][0-9]*))?", target)
            if not match:
                return None
            first_text = match.group(1)
            second_text = match.group(2) or first_text
            if len(first_text) > 20 or len(second_text) > 20:
                return None
            try:
                first = int(first_text)
                second = int(second_text)
            except ValueError:
                return None
        if first > U64_MAX or second > U64_MAX:
            return None
        return {"start": min(first, second), "end": max(first, second)}

    def _parse_csv_item(self, directive: str, remainder: str, line_index: int) -> int:
        line = self.lines[line_index]
        if self._current_sheet is None and self._saw_sheet_boundary:
            # The Rust scanner owns CSV body recovery once it recognizes the
            # outer directive.  Match that boundary before looking at the
            # malformed header so data cannot become a later directive, while
            # still retaining structural CSV diagnostics from the scanner.
            self.diagnostic("MS1101", line)
            return self._consume_csv_body(
                line_index,
                line,
                recover_header=self._csv_header_requires_recovery(directive, remainder),
            )
        tokens = self._tokens(remainder, line)
        expected = 2 if directive == "block" else 3
        if tokens is None:
            return self._consume_csv_recovery(line_index, line)
        if len(tokens) != expected:
            self.diagnostic("MS1101", line)
            return self._consume_csv_recovery(line_index, line)
        # The encoding keyword is a bare literal (`csv` or `pipe`); a JSON string
        # is a different spelling. Recovery still skips the block body so its lines
        # are not read as directives.
        if tokens[-1].quoted:
            self.diagnostic("MS1101", line)
            return self._consume_csv_recovery(line_index, line)
        if tokens[-1].text not in {"csv", "pipe"}:
            self.diagnostic("MS1101", line)
            return self._consume_csv_recovery(line_index, line)
        delimiter = 0x7C if tokens[-1].text == "pipe" else 0x2C
        if self._current_sheet is None:
            self.diagnostic("MS1101", line)
            return self._consume_csv_recovery(line_index, line)
        anchor_token = tokens[-2]
        if anchor_token.quoted:
            self.diagnostic("MS1202", line)
            return self._consume_csv_recovery(line_index, line)
        table_id: str | None = tokens[0].text if directive == "table" else None
        anchor = parse_cell(anchor_token.text)
        if anchor is None:
            self.diagnostic("MS1202", line)
            return self._consume_csv_recovery(line_index, line)
        if table_id is not None:
            if tokens[0].quoted or not IDENTIFIER.fullmatch(table_id):
                self.diagnostic("MS1201", line)
                return self._consume_csv_recovery(line_index, line)
            if table_id in self._reserved_value_ids:
                self.duplicate_declaration(line)
                return self._consume_csv_recovery(line_index, line)

        end_index, payload_start, payload_end = self._find_csv_end(line_index + 1, delimiter=delimiter)
        missing_terminator = end_index is None
        csv_diagnostics_start = len(self.diagnostics.items)
        rows = self._parse_csv(payload_start, payload_end, line, delimiter=delimiter)
        if missing_terminator and not any(
            diagnostic.code == "MS1102"
            for diagnostic in self.diagnostics.items[csv_diagnostics_start:]
        ):
            self.diagnostic("MS1102", line)
        if rows is None:
            rows = []
        elif not rows:
            self.diagnostic("MS1102", line)
            rows = []
        width = len(rows[0]) if rows else 0
        if not width or any(len(row) != width for row in rows):
            self.diagnostic("MS1204", line)
            return len(self.lines) if end_index is None else end_index + 1
        if table_id is not None:
            self._reserved_value_ids.add(table_id)
        item: dict[str, Any] = {
            "kind": directive,
            "anchor": anchor,
            "span": span_of_line(line),
            "body_span": [payload_start, payload_end],
            "rows": rows,
        }
        if table_id is not None:
            item["id"] = table_id
            self._table_ids[table_id] = item
            if rows:
                headers = [cell["value"] for cell in rows[0]]
                header_text = [value["value"] if value["kind"] == "text" else "" for value in headers]
                if not all(header_text) or len(set(header_text)) != len(header_text):
                    self.diagnostic("MS2201", line)
        if self._check_overlap(item, line):
            return len(self.lines) if end_index is None else end_index + 1
        self._current_sheet["items"].append(item)
        return len(self.lines) if end_index is None else end_index + 1

    def _consume_csv_recovery(self, line_index: int, line: PhysicalLine) -> int:
        """Consume a malformed recognized CSV directive through its exact `@end`."""

        return self._consume_csv_body(line_index, line, recover_header=True)

    def _consume_csv_body(
        self, line_index: int, line: PhysicalLine, *, recover_header: bool
    ) -> int:
        """Consume a recognized CSV body without allowing it to leak outer source."""

        # A malformed header cannot lower to a semantic block/table. Its body
        # nevertheless has one recovery boundary: a physical `@end` line.
        # Ignore quote state here so an unterminated quoted field cannot turn
        # directive-looking body text into outer directives.
        find_end = self._find_csv_recovery_end if recover_header else self._find_csv_end
        end_index, payload_start, payload_end = find_end(line_index + 1)
        diagnostics_start = len(self.diagnostics.items)
        self._parse_csv(payload_start, payload_end, line, structural_only=True)
        # The reference projection maps CSV lexical faults to their outer
        # directive line. Multiple bad bytes can therefore normalize to the
        # same public diagnostic, which the reference contract emits once
        # without broadly deduplicating unrelated diagnostics.
        seen_csv_diagnostics: set[tuple[str, str, int, int]] = set()
        retained_csv_diagnostics: list[Diagnostic] = []
        for diagnostic in self.diagnostics.items[diagnostics_start:]:
            key = (diagnostic.code, diagnostic.severity, diagnostic.start, diagnostic.end)
            if key in seen_csv_diagnostics:
                continue
            seen_csv_diagnostics.add(key)
            retained_csv_diagnostics.append(diagnostic)
        self.diagnostics.items[diagnostics_start:] = retained_csv_diagnostics
        if end_index is None:
            if not any(diagnostic.code == "MS1102" for diagnostic in retained_csv_diagnostics):
                self.diagnostic("MS1102", line)
            return len(self.lines)
        return end_index + 1

    @staticmethod
    def _csv_header_requires_recovery(directive: str, remainder: str) -> bool:
        """Mirror the Rust scanner's static malformed-header boundary choice."""

        if any(character.isspace() and character != " " for character in remainder):
            return True
        tokens = [token for token in remainder.split(" ") if token]
        expected = 2 if directive == "block" else 3
        if len(tokens) != expected or tokens[-1] not in {"csv", "pipe"}:
            return True
        anchor_index = 1 if directive == "table" else 0
        if parse_cell(tokens[anchor_index]) is None:
            return True
        return directive == "table" and IDENTIFIER.fullmatch(tokens[0]) is None

    def _find_csv_recovery_end(self, start_index: int) -> tuple[int | None, int, int]:
        """Find the exact terminator used for malformed CSV-header recovery."""

        if start_index >= len(self.lines):
            return None, len(self.data), len(self.data)
        payload_start = self.lines[start_index].start
        for index in range(start_index, len(self.lines)):
            line = self.lines[index]
            if self.data[line.start:line.content_end] == b"@end":
                return index, payload_start, line.start
        return None, payload_start, len(self.data)

    def _find_csv_end(self, start_index: int, *, delimiter: int = 0x2C) -> tuple[int | None, int, int]:
        if start_index >= len(self.lines):
            return None, len(self.data), len(self.data)
        in_quotes = False
        index = start_index
        payload_start = self.lines[start_index].start
        while index < len(self.lines):
            line = self.lines[index]
            content = self.data[line.start:line.content_end]
            if not in_quotes and content == b"@end":
                return index, payload_start, line.start
            in_quotes = self._csv_quote_state(
                self.data[line.start:line.end], in_quotes, delimiter=delimiter
            )
            index += 1
        return None, payload_start, len(self.data)

    @staticmethod
    def _csv_quote_state(chunk: bytes, in_quotes: bool, *, delimiter: int = 0x2C) -> bool:
        # Match the Rust scanner's boundary state: a quote starts a CSV field
        # only at field start. Full malformed-CSV checks happen in _parse_csv,
        # after the terminator is located. A doubled quote remains in a quoted
        # field.
        at_field_start = not in_quotes
        index = 0
        while index < len(chunk):
            byte = chunk[index]
            if in_quotes:
                if byte == 0x22 and index + 1 < len(chunk) and chunk[index + 1] == 0x22:
                    index += 2
                    continue
                if byte == 0x22:
                    in_quotes = False
            elif byte == 0x22 and at_field_start:
                in_quotes = True
                at_field_start = False
            elif byte == delimiter:
                at_field_start = True
            else:
                at_field_start = False
            index += 1
        return in_quotes

    def _parse_csv(
        self,
        start: int,
        end: int,
        directive_line: PhysicalLine,
        *,
        delimiter: int = 0x2C,
        structural_only: bool = False,
        diagnostics_at_source: bool = False,
        diagnostics_only: bool = False,
    ) -> list[list[dict[str, Any]]] | None:
        data = self.data[start:end]
        rows: list[list[dict[str, Any]]] = []
        row: list[dict[str, Any]] = []
        field_start = 0
        decoded = bytearray()
        quoted = False
        field_quoted = False
        after_quote = False
        index = 0
        cell_count = 0

        def csv_diagnostic(code: str, offset: int) -> None:
            line = self.line_at(start + offset) if diagnostics_at_source else directive_line
            self.diagnostic(code, line)

        def finish_field(field_end: int) -> None:
            nonlocal decoded, field_start, field_quoted, after_quote, cell_count
            if not diagnostics_only:
                try:
                    text = bytes(decoded).decode("utf-8")
                except UnicodeDecodeError:
                    text = ""
                    self.diagnostic("MS1001", directive_line)
                value = (
                    {"kind": "text", "value": text}
                    if structural_only
                    else self._scalar(text, start + field_start, start + field_end)
                )
                row.append(
                    {
                        "source": {
                            "span": [start + field_start, start + field_end],
                            "raw": data[field_start:field_end].decode("utf-8", "replace"),
                        },
                        "value": value,
                    }
                )
            cell_count += 1
            decoded = bytearray()
            field_start = field_end + 1
            field_quoted = False
            after_quote = False

        def finish_record(field_end: int) -> None:
            finish_field(field_end)
            rows.append(row.copy())
            row.clear()

        while index < len(data):
            if index - field_start > MAX_CSV_FIELD_BYTES:
                csv_diagnostic("MS1102", index)
                return None
            if len(rows) >= MAX_CSV_ROWS or cell_count >= MAX_CSV_CELLS:
                csv_diagnostic("MS1102", index)
                return None
            byte = data[index]
            if quoted:
                # CSV record separators are accepted as LF or CRLF, but the
                # decoded scalar value has normalized LF line breaks.  The
                # source object below still exposes the original raw bytes and
                # byte span, so lossless consumers do not lose CRLF evidence.
                if byte == 0x0D and diagnostics_at_source:
                    carriage_return = index
                    index += 1
                    if index < len(data) and data[index] == 0x0A:
                        index += 1
                    else:
                        csv_diagnostic("MS1102", carriage_return)
                    decoded.append(0x0A)
                    continue
                if byte == 0x0D and index + 1 < len(data) and data[index + 1] == 0x0A:
                    decoded.append(0x0A)
                    index += 2
                    continue
                if byte == 0x22:
                    if index + 1 < len(data) and data[index + 1] == 0x22:
                        decoded.append(0x22)
                        index += 2
                        continue
                    quoted = False
                    after_quote = True
                    index += 1
                    continue
                decoded.append(byte)
                index += 1
                continue
            if after_quote:
                if byte == delimiter:
                    if len(row) >= MAX_CSV_FIELDS_PER_ROW - 1:
                        csv_diagnostic("MS1102", index)
                        return None
                    finish_field(index)
                    index += 1
                    continue
                if byte == 0x0A:
                    finish_record(index - (1 if index > 0 and data[index - 1] == 0x0D else 0))
                    index += 1
                    field_start = index
                    continue
                if byte == 0x0D and index + 1 < len(data) and data[index + 1] == 0x0A:
                    index += 1
                    continue
                if byte == 0x0D and diagnostics_at_source:
                    csv_diagnostic("MS1102", index)
                    finish_record(index)
                    index += 1
                    field_start = index
                    continue
                csv_diagnostic("MS1102", index)
                index += 1
                continue
            if byte == 0x22:
                if index != field_start:
                    csv_diagnostic("MS1102", index)
                    decoded.append(byte)
                else:
                    quoted = True
                    field_quoted = True
                index += 1
                continue
            if byte == delimiter:
                if len(row) >= MAX_CSV_FIELDS_PER_ROW - 1:
                    csv_diagnostic("MS1102", index)
                    return None
                finish_field(index)
                index += 1
                continue
            if byte == 0x0A:
                finish_record(index - (1 if index > 0 and data[index - 1] == 0x0D else 0))
                index += 1
                field_start = index
                continue
            if byte == 0x0D and index + 1 < len(data) and data[index + 1] == 0x0A:
                index += 1
                continue
            if byte == 0x0D and diagnostics_at_source:
                csv_diagnostic("MS1102", index)
                finish_record(index)
                index += 1
                field_start = index
                continue
            decoded.append(byte)
            index += 1
        if quoted:
            csv_diagnostic("MS1102", field_start)
        # The physical newline immediately before @end closes a record.  Do not
        # manufacture an extra all-blank record after it.
        if field_start < len(data) or decoded or row:
            finish_record(len(data))
        return rows

    def _scalar(self, source: str, start: int, end: int) -> dict[str, Any]:
        if source == "":
            return {"kind": "blank"}
        if source.startswith("'"):
            return {"kind": "text", "value": source[1:]}
        if source.startswith("="):
            return {"kind": "formula", "value": source}
        if source in ERROR_TOKENS:
            return {"kind": "error", "value": source}
        if source == "true" or source == "false":
            return {"kind": "boolean", "value": source == "true"}
        if NUMBER.fullmatch(source):
            try:
                value = float(source)
            except ValueError:
                value = float("nan")
            if math.isfinite(value):
                return {"kind": "number", "value": source}
        date = ISO_DATE.fullmatch(source)
        if date is not None:
            if valid_calendar_date(
                int(date.group("year")), int(date.group("month")), int(date.group("day"))
            ):
                return {"kind": "date", "value": source}
            self.diagnostics.append(Diagnostic("MS2201", "error", start, end))
        if RFC3339_DATETIME_CANDIDATE.fullmatch(source):
            if parse_rfc3339_datetime(source):
                return {"kind": "datetime", "value": source}
            self.diagnostics.append(Diagnostic("MS2201", "error", start, end))
        return {"kind": "text", "value": source}

    def _check_overlap(self, item: dict[str, Any], line: PhysicalLine) -> bool:
        if not item["rows"] or not item["rows"][0]:
            return False
        anchor = item["anchor"]
        candidate = (anchor["column"], anchor["row"], anchor["column"] + len(item["rows"][0]) - 1, anchor["row"] + len(item["rows"]) - 1)
        assert self._current_sheet is not None
        for other in self._current_sheet["items"]:
            if other.get("kind") not in {"block", "table"} or not other.get("rows") or not other["rows"][0]:
                continue
            origin = other["anchor"]
            existing = (origin["column"], origin["row"], origin["column"] + len(other["rows"][0]) - 1, origin["row"] + len(other["rows"]) - 1)
            if not (candidate[2] < existing[0] or existing[2] < candidate[0] or candidate[3] < existing[1] or existing[3] < candidate[1]):
                self.diagnostic("MS1302", line)
                return True
        return False

    def _parse_extension(self, remainder: str, line_index: int) -> int:
        line = self.lines[line_index]
        out_of_scope = self._current_sheet is None and self._saw_sheet_boundary
        end_index = line_index + 1
        while end_index < len(self.lines) and self.data[self.lines[end_index].start:self.lines[end_index].content_end] != b"@end":
            end_index += 1
        recovery_end = end_index + 1 if end_index < len(self.lines) else len(self.lines)
        missing_terminator = end_index == len(self.lines)
        if missing_terminator:
            # The outer scanner has already consumed the opaque body even when
            # its header is invalid, so retain its missing-terminator error
            # before semantic header validation decides its own diagnostic.
            self.diagnostic("MS1101", line)
        tokens = self._tokens(remainder, line)
        if tokens is None or len(tokens) != 2:
            self.diagnostic("MS1101", line)
            return recovery_end
        # `@extension <capability> "<name>"` spells the capability bare.
        if tokens[0].quoted:
            self.diagnostic("MS1201", line)
            return recovery_end
        if not valid_extension_id(tokens[0].text):
            self.diagnostic("MS1101", line)
            return recovery_end
        if not tokens[1].quoted:
            self.diagnostic("MS1101", line)
            return recovery_end
        if out_of_scope:
            if not missing_terminator:
                self.diagnostic("MS1101", line)
            return recovery_end
        if missing_terminator:
            return recovery_end
        payload_start = self.lines[line_index + 1].start if line_index + 1 < end_index else self.lines[end_index].start
        payload_end = self.lines[end_index].start
        payload = self.data[payload_start:payload_end]
        scope = "workbook" if self._current_sheet is None else self._current_sheet["id"]
        item = {
            "id": tokens[0].text,
            "name": tokens[1].text,
            "scope": scope,
            "span": span_of_line(line),
            "payload": {"span": [payload_start, payload_end], "byte_length": len(payload), "sha256": hashlib.sha256(payload).hexdigest()},
        }
        scope_key = ("sheet", scope) if self._current_sheet is not None else ("workbook",)
        if any(
            existing_scope_key == scope_key
            and extension["id"] == item["id"]
            and extension["name"] == item["name"]
            for extension, existing_scope_key in zip(self._extensions, self._extension_scope_keys)
        ):
            self.duplicate_declaration(line)
            return recovery_end
        self._extensions.append(item)
        self._extension_scope_keys.append(scope_key)
        self.workbook["extensions"].append(item)
        return end_index + 1

    def _validate_references(self) -> None:
        resolved_names: list[dict[str, Any]] = []
        for name in self.workbook["names"]:
            target = name["target"]
            match = SHEET_TARGET.fullmatch(target)
            table = parse_table_target(target)
            resolved = True
            if match:
                if match.group(1) not in self._sheet_ids:
                    self.diagnostics.append(Diagnostic("MS2101", "error", *name["span"]))
                    resolved = False
            elif table:
                current = self._table_ids.get(table[0])
                if current is None or not self._table_has_header(current, table[1]):
                    self.diagnostics.append(Diagnostic("MS2101", "error", *name["span"]))
                    resolved = False
            else:
                self.diagnostics.append(Diagnostic("MS2101", "error", *name["span"]))
                resolved = False
            if resolved:
                resolved_names.append(name)
            else:
                self._name_ids.pop(name["id"], None)
        self.workbook["names"] = resolved_names
        for sheet in self.workbook["sheets"]:
            for item in sheet["items"]:
                if item["kind"] == "apply":
                    if any(style not in self._style_ids for style in item["styles"]):
                        self.diagnostics.append(Diagnostic("MS2102", "error", *item["span"]))
                    if not self._apply_target_resolves(sheet, item["target"]):
                        self.diagnostics.append(Diagnostic("MS2102", "error", *item["span"]))
                if item["kind"] == "fill":
                    cells = self._fill_cells(sheet, item["target"])
                    if cells is None:
                        self.diagnostics.append(Diagnostic("MS2102", "error", *item["span"]))
                    elif not cells or any(cell["value"]["kind"] != "blank" for cell in cells):
                        self.diagnostics.append(Diagnostic("MS2201", "error", *item["span"]))

    @staticmethod
    def _table_has_header(table: dict[str, Any], header: str) -> bool:
        if not table["rows"]:
            return False
        return any(cell["value"] == {"kind": "text", "value": header} for cell in table["rows"][0])

    def _target_resolves(self, target: str) -> bool:
        if parse_range(target) is not None:
            return True
        table = parse_table_target(target)
        return (
            table is not None
            and table[0] in self._table_ids
            and self._table_has_header(self._table_ids[table[0]], table[1])
        )

    def _apply_target_resolves(self, sheet: dict[str, Any], target: str) -> bool:
        """Match Rust's apply-target validation within the current sheet.

        Range targets are syntactically valid without requiring a source
        footprint. Structured targets must name a table in this sheet;
        ``#Headers`` and ``#Data`` resolve from the table itself, while a
        column target additionally requires an authored header.
        """

        if parse_range(target) is not None:
            return True
        table_target = parse_table_target(target)
        if table_target is None:
            return False
        table_id, region = table_target
        table = next(
            (
                item
                for item in sheet["items"]
                if item.get("kind") == "table" and item.get("id") == table_id
            ),
            None,
        )
        if table is None:
            return False
        return region in {"#Headers", "#Data"} or self._table_has_header(table, region)

    def _fill_cells(self, sheet: dict[str, Any], target: str) -> list[dict[str, Any]] | None:
        """Resolve a fill target only when one prior source footprint owns it.

        This intentionally checks authored source cells rather than trying to
        expand virtual fills.  It is the structural invariant required by
        section 14 and keeps this consumer independent from formula evaluation.
        """

        table_target = parse_table_target(target)
        if table_target:
            table_id, header = table_target
            for item in sheet["items"]:
                if item.get("kind") != "table" or item.get("id") != table_id:
                    continue
                if not item["rows"]:
                    return None
                headers = [cell["value"] for cell in item["rows"][0]]
                try:
                    column = next(index for index, value in enumerate(headers) if value == {"kind": "text", "value": header})
                except StopIteration:
                    return None
                return [row[column] for row in item["rows"][1:]]
            return None
        target_range = parse_range(target)
        if target_range is None:
            return None
        start, end = target_range["start"], target_range["end"]
        first_col, last_col = sorted((start["column"], end["column"]))
        first_row, last_row = sorted((start["row"], end["row"]))
        owners: list[dict[str, Any]] = []
        for item in sheet["items"]:
            if item.get("kind") not in {"block", "table"} or not item.get("rows") or not item["rows"][0]:
                continue
            anchor = item["anchor"]
            max_col = anchor["column"] + len(item["rows"][0]) - 1
            max_row = anchor["row"] + len(item["rows"]) - 1
            if anchor["column"] <= first_col <= last_col <= max_col and anchor["row"] <= first_row <= last_row <= max_row:
                owners.append(item)
        if len(owners) != 1:
            return None
        owner = owners[0]
        anchor = owner["anchor"]
        return [
            owner["rows"][row - anchor["row"]][column - anchor["column"]]
            for row in range(first_row, last_row + 1)
            for column in range(first_col, last_col + 1)
        ]

    def _extension_diagnostics(self) -> None:
        declared_exact = {item["id"] for item in self.workbook["capabilities"]}
        for item in self.workbook["capabilities"]:
            if item["id"] not in self.available_extensions:
                code = "MS3101" if item["required"] else "MS3102"
                severity = "error" if item["required"] else "warning"
                self.diagnostics.append(Diagnostic(code, severity, *item["span"]))
        for item in self._extensions:
            if item["id"] not in declared_exact:
                self.diagnostics.append(Diagnostic("MS3103", "warning", *item["span"]))


def project_bytes(data: bytes, available_extensions: Iterable[str] = ()) -> dict[str, Any]:
    """Return the stable structural projection for one source byte sequence."""

    return MarksheetProjection(data, available_extensions).parse()


def dump_projection(projection: dict[str, Any]) -> str:
    """Serialize one projection deterministically with a final newline."""

    return json.dumps(projection, ensure_ascii=False, indent=2, sort_keys=True) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="Marksheet source file")
    parser.add_argument("--extension", action="append", default=[], help="available exact extension ID")
    parser.add_argument("--output", type=Path, help="write projection instead of stdout")
    args = parser.parse_args(argv)
    result = dump_projection(project_bytes(args.source.read_bytes(), args.extension))
    if args.output:
        args.output.write_text(result, encoding="utf-8", newline="\n")
    else:
        sys.stdout.write(result)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
