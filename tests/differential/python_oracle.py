#!/usr/bin/env python3
"""Run the bounded, independent Python formula-oracle corpus slice.

This module intentionally uses only the Python standard library and raw JSON
fixtures.  It must not import Marksheet production code, execute its CLI, or
call a binding.  Its deliberately small formula implementation is limited to
the two fixtures listed in ``FIXTURE_CASE_COUNTS``; an unsupported fixture
shape or formula construct is a failure, never a skipped case.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import math
import re
import struct
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Iterable, Sequence


MAX_FIXTURE_BYTES = 128 * 1024
MAX_CASES = 64
MAX_FORMULA_CHARS = 512
MAX_TOKENS = 256
MAX_INPUT_CELLS = 64
MAX_RANGE_CELLS = 1_024
CORE_ERRORS = frozenset(
    {"#DIV/0!", "#N/A", "#NAME?", "#NUM!", "#REF!", "#VALUE!", "#CIRC!"}
)
PORTABLE_FUNCTIONS = frozenset(
    {
        "SUM",
        "AVERAGE",
        "MIN",
        "MAX",
        "COUNT",
        "COUNTA",
        "IF",
        "AND",
        "OR",
        "NOT",
        "IFERROR",
        "ABS",
        "ROUND",
        "ROUNDUP",
        "ROUNDDOWN",
        "INT",
        "MOD",
        "CONCAT",
        "LEFT",
        "RIGHT",
        "MID",
        "LEN",
        "LOWER",
        "UPPER",
        "TRIM",
        "INDEX",
        "MATCH",
        "DATE",
        "YEAR",
        "MONTH",
        "DAY",
        "ISBLANK",
        "ISNUMBER",
        "ISTEXT",
        "ISERROR",
    }
)
IMPLEMENTED_FUNCTIONS = frozenset(
    {
        "SUM",
        "AVERAGE",
        "MIN",
        "MAX",
        "COUNT",
        "COUNTA",
        "IF",
        "AND",
        "OR",
        "NOT",
        "IFERROR",
        "DATE",
    }
)
CELL_RE = re.compile(r"^([A-Za-z]+)([1-9][0-9]*)$")
NUMBER_RE = re.compile(r"(?:0|[1-9][0-9]*)(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?")
IDENTIFIER_RE = re.compile(r"[A-Za-z][A-Za-z0-9_]*")
DATE_VALUE_RE = re.compile(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}$")
DATETIME_VALUE_RE = re.compile(
    r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]{1,6})?(?:Z|[+-][0-9]{2}:[0-9]{2})$"
)
FIXTURE_CASE_COUNTS = {
    "operators.json": 30,
    "aggregation_logic.json": 28,
}


class OracleError(RuntimeError):
    """A corpus or formula feature outside this small independent slice."""


def unsupported(message: str) -> "None":
    raise OracleError(f"unsupported: {message}")


@dataclass(frozen=True)
class DateTimeValue:
    canonical: str
    instant: dt.datetime
    offset: dt.timedelta


@dataclass(frozen=True)
class Value:
    kind: str
    value: object | None = None


@dataclass(frozen=True)
class RangeValue:
    values: tuple[Value, ...]


@dataclass(frozen=True)
class Literal:
    value: Value


@dataclass(frozen=True)
class Cell:
    coordinate: str


@dataclass(frozen=True)
class Range:
    start: Cell
    end: Cell


@dataclass(frozen=True)
class Unary:
    operator: str
    operand: object


@dataclass(frozen=True)
class Binary:
    operator: str
    left: object
    right: object


@dataclass(frozen=True)
class Call:
    name: str
    arguments: tuple[object, ...]


@dataclass(frozen=True)
class Token:
    kind: str
    text: str
    offset: int


def error(code: str) -> Value:
    return Value("error", code)


BLANK = Value("blank")


def is_error(value: Value) -> bool:
    return value.kind == "error"


def scalar(value: Value | RangeValue) -> Value:
    if isinstance(value, RangeValue):
        return error("#VALUE!")
    return value


def checked_number(number: float) -> Value:
    if not math.isfinite(number):
        return error("#NUM!")
    return Value("number", number)


def parse_datetime(source: str) -> DateTimeValue:
    if DATETIME_VALUE_RE.fullmatch(source) is None:
        unsupported(f"datetime fixture value is not RFC 3339 with a stored offset: {source!r}")
    normalized = source[:-1] + "+00:00" if source.endswith("Z") else source
    try:
        instant = dt.datetime.fromisoformat(normalized)
    except ValueError as exc:
        unsupported(f"invalid datetime fixture value {source!r}: {exc}")
    if instant.tzinfo is None or instant.utcoffset() is None:
        unsupported(f"datetime fixture value lacks an offset: {source!r}")
    offset = instant.utcoffset()
    fraction = f".{instant.microsecond:06d}".rstrip("0") if instant.microsecond else ""
    if offset == dt.timedelta(0):
        offset_text = "Z"
    else:
        offset_seconds = int(offset.total_seconds())
        sign = "+" if offset_seconds >= 0 else "-"
        offset_hours, offset_minutes = divmod(abs(offset_seconds) // 60, 60)
        offset_text = f"{sign}{offset_hours:02d}:{offset_minutes:02d}"
    canonical = (
        f"{instant.year:04d}-{instant.month:02d}-{instant.day:02d}"
        f"T{instant.hour:02d}:{instant.minute:02d}:{instant.second:02d}{fraction}{offset_text}"
    )
    return DateTimeValue(canonical, instant, offset)


def typed_value(raw: object, context: str) -> Value:
    if not isinstance(raw, dict):
        unsupported(f"{context} must be a typed-value object")
    kind = raw.get("kind")
    if not isinstance(kind, str):
        unsupported(f"{context}.kind must be a string")
    expected_keys = {"kind"} if kind == "blank" else {"kind", "value"}
    if set(raw) != expected_keys:
        unsupported(f"{context} has unsupported keys {sorted(set(raw) - expected_keys)!r}")
    if kind == "blank":
        return BLANK
    value = raw.get("value")
    if kind == "number":
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            unsupported(f"{context}.value must be a JSON number")
        number = float(value)
        if not math.isfinite(number):
            unsupported(f"{context}.value must be finite binary64")
        return Value("number", number)
    if kind == "boolean":
        if not isinstance(value, bool):
            unsupported(f"{context}.value must be a boolean")
        return Value("boolean", value)
    if kind == "text":
        if not isinstance(value, str):
            unsupported(f"{context}.value must be text")
        return Value("text", value)
    if kind == "date":
        if not isinstance(value, str):
            unsupported(f"{context}.value must be an ISO date")
        if DATE_VALUE_RE.fullmatch(value) is None:
            unsupported(f"date fixture value is not YYYY-MM-DD: {value!r}")
        try:
            return Value("date", dt.date.fromisoformat(value))
        except ValueError as exc:
            unsupported(f"invalid date fixture value {value!r}: {exc}")
    if kind == "datetime":
        if not isinstance(value, str):
            unsupported(f"{context}.value must be an offset datetime")
        return Value("datetime", parse_datetime(value))
    if kind == "error":
        if not isinstance(value, str) or value not in CORE_ERRORS:
            unsupported(f"{context}.value must be a core error token")
        return error(value)
    unsupported(f"{context}.kind {kind!r}")


class Lexer:
    def __init__(self, formula: str) -> None:
        if not formula.startswith("="):
            unsupported("formula does not begin with '='")
        if len(formula) > MAX_FORMULA_CHARS:
            unsupported(f"formula exceeds {MAX_FORMULA_CHARS} characters")
        self.formula = formula
        self.index = 1

    def lex(self) -> tuple[Token, ...]:
        tokens: list[Token] = []
        while self.index < len(self.formula):
            char = self.formula[self.index]
            if char in " \t\r\n":
                self.index += 1
                continue
            offset = self.index
            if char == '"':
                tokens.append(Token("text", self._string(), offset))
            elif char == "#":
                tokens.append(Token("error", self._error_token(), offset))
            elif char.isdigit():
                match = NUMBER_RE.match(self.formula, self.index)
                if match is None:
                    unsupported(f"invalid number at character {offset}")
                self.index = match.end()
                tokens.append(Token("number", match.group(), offset))
            elif char.isascii() and char.isalpha():
                match = IDENTIFIER_RE.match(self.formula, self.index)
                if match is None:
                    unsupported(f"invalid identifier at character {offset}")
                self.index = match.end()
                tokens.append(Token("identifier", match.group(), offset))
            elif self.formula.startswith("<=", self.index) or self.formula.startswith(
                ">=", self.index
            ) or self.formula.startswith("<>", self.index):
                tokens.append(Token("operator", self.formula[self.index : self.index + 2], offset))
                self.index += 2
            elif char in "+-*/^&=<>():,":
                kind = "operator" if char in "+-*/^&=<>:" else char
                tokens.append(Token(kind, char, offset))
                self.index += 1
            else:
                unsupported(f"formula character {char!r} at character {offset}")
            if len(tokens) > MAX_TOKENS:
                unsupported(f"formula exceeds {MAX_TOKENS} tokens")
        tokens.append(Token("eof", "", len(self.formula)))
        return tuple(tokens)

    def _string(self) -> str:
        self.index += 1
        pieces: list[str] = []
        while self.index < len(self.formula):
            char = self.formula[self.index]
            if char in "\r\n":
                unsupported("formula text contains a bare newline")
            if char != '"':
                pieces.append(char)
                self.index += 1
                continue
            if self.index + 1 < len(self.formula) and self.formula[self.index + 1] == '"':
                pieces.append('"')
                self.index += 2
                continue
            self.index += 1
            return "".join(pieces)
        unsupported("formula text has an unmatched quote")

    def _error_token(self) -> str:
        for candidate in sorted(CORE_ERRORS, key=len, reverse=True):
            if self.formula.startswith(candidate, self.index):
                self.index += len(candidate)
                return candidate
        unsupported(f"unknown error token at character {self.index}")


class PrattParser:
    BINDING_POWER = {
        ":": (70, 71),
        "^": (60, 60),
        "*": (40, 41),
        "/": (40, 41),
        "+": (30, 31),
        "-": (30, 31),
        "&": (20, 21),
        "=": (10, 11),
        "<>": (10, 11),
        "<": (10, 11),
        "<=": (10, 11),
        ">": (10, 11),
        ">=": (10, 11),
    }
    COMPARISONS = frozenset({"=", "<>", "<", "<=", ">", ">="})

    def __init__(self, tokens: Sequence[Token]) -> None:
        self.tokens = tokens
        self.index = 0

    def parse(self) -> object:
        expression = self._expression(0)
        if self.current.kind != "eof":
            unsupported(f"unexpected {self.current.text!r} at character {self.current.offset}")
        return expression

    @property
    def current(self) -> Token:
        return self.tokens[self.index]

    def advance(self) -> Token:
        token = self.current
        self.index += 1
        return token

    def _expression(self, minimum_binding_power: int) -> object:
        left = self._prefix()
        comparison_consumed = False
        while self.current.kind == "operator":
            operator = self.current.text
            binding = self.BINDING_POWER.get(operator)
            if binding is None or binding[0] < minimum_binding_power:
                break
            if operator in self.COMPARISONS and comparison_consumed:
                unsupported(f"chained comparison at character {self.current.offset}")
            self.advance()
            right = self._expression(binding[1])
            if operator == ":":
                if not isinstance(left, Cell) or not isinstance(right, Cell):
                    unsupported("range endpoints must be A1 cell references")
                left = Range(left, right)
            else:
                left = Binary(operator, left, right)
            comparison_consumed = comparison_consumed or operator in self.COMPARISONS
        return left

    def _prefix(self) -> object:
        token = self.advance()
        if token.kind == "number":
            number = float(token.text)
            if not math.isfinite(number):
                unsupported(f"non-finite number at character {token.offset}")
            return Literal(Value("number", number))
        if token.kind == "text":
            return Literal(Value("text", token.text))
        if token.kind == "error":
            return Literal(error(token.text))
        if token.kind == "identifier":
            return self._identifier(token)
        if token.kind == "operator" and token.text in {"+", "-"}:
            return Unary(token.text, self._expression(50))
        if token.kind == "(":
            nested = self._expression(0)
            if self.current.kind != ")":
                unsupported(f"missing ')' for expression at character {token.offset}")
            self.advance()
            return nested
        unsupported(f"expected expression at character {token.offset}")

    def _identifier(self, token: Token) -> object:
        name = token.text
        if self.current.kind == "(":
            self.advance()
            arguments: list[object] = []
            if self.current.kind != ")":
                while True:
                    arguments.append(self._expression(0))
                    if self.current.kind != ",":
                        break
                    self.advance()
            if self.current.kind != ")":
                unsupported(f"missing ')' for call {name!r} at character {token.offset}")
            self.advance()
            return Call(name.upper(), tuple(arguments))
        upper_name = name.upper()
        if upper_name == "TRUE":
            return Literal(Value("boolean", True))
        if upper_name == "FALSE":
            return Literal(Value("boolean", False))
        if CELL_RE.fullmatch(name):
            return Cell(name.upper())
        return Call("__NAME__", (Literal(Value("text", name)),))


def cell_parts(coordinate: str) -> tuple[int, int]:
    match = CELL_RE.fullmatch(coordinate)
    if match is None:
        unsupported(f"cell reference {coordinate!r}")
    column = 0
    for character in match.group(1).upper():
        column = column * 26 + ord(character) - ord("A") + 1
    return column, int(match.group(2))


def cell_name(column: int, row: int) -> str:
    letters: list[str] = []
    while column:
        column, remainder = divmod(column - 1, 26)
        letters.append(chr(ord("A") + remainder))
    return "".join(reversed(letters)) + str(row)


def logical(value: Value) -> Value:
    if is_error(value):
        return value
    if value.kind == "boolean":
        return value
    if value.kind == "blank":
        return Value("boolean", False)
    if value.kind == "number":
        return Value("boolean", value.value != 0.0)
    return error("#VALUE!")


def numeric(value: Value) -> Value:
    if is_error(value):
        return value
    if value.kind == "number":
        return value
    if value.kind == "blank":
        return Value("number", 0.0)
    if value.kind == "boolean":
        return Value("number", 1.0 if value.value else 0.0)
    return error("#VALUE!")


def canonical_number(number: float) -> str:
    if not math.isfinite(number):
        raise AssertionError("only finite values can be concatenated")
    spelling = repr(number)
    sign = ""
    if spelling.startswith("-"):
        sign, spelling = "-", spelling[1:]
    mantissa, separator, exponent_text = spelling.lower().partition("e")
    exponent = int(exponent_text) if separator else 0
    whole, point, fraction = mantissa.partition(".")
    digits = (whole + fraction).lstrip("0")
    exponent -= len(fraction) if point else 0
    if not digits:
        return f"{sign}0"
    trailing_zeroes = len(digits) - len(digits.rstrip("0"))
    digits = digits.rstrip("0")
    exponent += trailing_zeroes
    decimal_position = len(digits) + exponent
    if decimal_position <= 0:
        fixed = f"{sign}0.{('0' * -decimal_position)}{digits}"
    elif decimal_position >= len(digits):
        fixed = f"{sign}{digits}{('0' * (decimal_position - len(digits)))}"
    else:
        fixed = f"{sign}{digits[:decimal_position]}.{digits[decimal_position:]}"
    scientific_exponent = exponent + len(digits) - 1
    if scientific_exponent == 0:
        return fixed
    scientific_mantissa = digits[0] if len(digits) == 1 else f"{digits[0]}.{digits[1:]}"
    scientific = f"{sign}{scientific_mantissa}e{scientific_exponent}"
    return scientific if len(scientific) < len(fixed) else fixed


def concatenate(value: Value) -> Value:
    if is_error(value):
        return value
    if value.kind == "blank":
        return Value("text", "")
    if value.kind == "text":
        return value
    if value.kind == "number":
        return Value("text", canonical_number(value.value))
    if value.kind == "boolean":
        return Value("text", "TRUE" if value.value else "FALSE")
    if value.kind == "date":
        return Value("text", value.value.isoformat())
    if value.kind == "datetime":
        return Value("text", value.value.canonical)
    raise AssertionError(f"unhandled concatenation kind {value.kind!r}")


class Evaluator:
    def __init__(self, cells: dict[str, Value]) -> None:
        self.cells = cells

    def evaluate(self, node: object) -> Value | RangeValue:
        if isinstance(node, Literal):
            return node.value
        if isinstance(node, Cell):
            return self.cells.get(node.coordinate, BLANK)
        if isinstance(node, Range):
            return self._range(node)
        if isinstance(node, Unary):
            operand = scalar(self.evaluate(node.operand))
            if is_error(operand):
                return operand
            number = numeric(operand)
            if is_error(number):
                return number
            return checked_number(number.value if node.operator == "+" else -number.value)
        if isinstance(node, Binary):
            return self._binary(node)
        if isinstance(node, Call):
            return self._call(node)
        raise AssertionError(f"unknown AST node {node!r}")

    def _range(self, node: Range) -> RangeValue:
        first_column, first_row = cell_parts(node.start.coordinate)
        last_column, last_row = cell_parts(node.end.coordinate)
        low_column, high_column = sorted((first_column, last_column))
        low_row, high_row = sorted((first_row, last_row))
        area = (high_column - low_column + 1) * (high_row - low_row + 1)
        if area > MAX_RANGE_CELLS:
            unsupported(f"range {node.start.coordinate}:{node.end.coordinate} exceeds {MAX_RANGE_CELLS} cells")
        return RangeValue(
            tuple(
                self.cells.get(cell_name(column, row), BLANK)
                for row in range(low_row, high_row + 1)
                for column in range(low_column, high_column + 1)
            )
        )

    def _binary(self, node: Binary) -> Value:
        left = scalar(self.evaluate(node.left))
        if is_error(left):
            return left
        right = scalar(self.evaluate(node.right))
        if is_error(right):
            return right
        if node.operator in {"+", "-", "*", "/", "^"}:
            return self._arithmetic(node.operator, left, right)
        if node.operator == "&":
            left_text = concatenate(left)
            if is_error(left_text):
                return left_text
            right_text = concatenate(right)
            if is_error(right_text):
                return right_text
            return Value("text", left_text.value + right_text.value)
        return self._comparison(node.operator, left, right)

    def _arithmetic(self, operator: str, left: Value, right: Value) -> Value:
        first = numeric(left)
        if is_error(first):
            return first
        second = numeric(right)
        if is_error(second):
            return second
        lhs, rhs = first.value, second.value
        try:
            if operator == "+":
                result = lhs + rhs
            elif operator == "-":
                result = lhs - rhs
            elif operator == "*":
                result = lhs * rhs
            elif operator == "/":
                if rhs == 0.0:
                    return error("#DIV/0!")
                result = lhs / rhs
            else:
                if lhs == 0.0 and rhs < 0.0:
                    return error("#DIV/0!")
                if lhs < 0.0 and not rhs.is_integer():
                    return error("#NUM!")
                result = math.pow(lhs, rhs)
        except (OverflowError, ValueError):
            return error("#NUM!")
        return checked_number(result)

    def _comparison(self, operator: str, left: Value, right: Value) -> Value:
        if left.kind != right.kind:
            equal = False
            if operator == "=":
                return Value("boolean", equal)
            if operator == "<>":
                return Value("boolean", not equal)
            return error("#VALUE!")
        if left.kind == "datetime":
            equal = left.value.instant == right.value.instant and left.value.offset == right.value.offset
            order_left, order_right = left.value.instant, right.value.instant
        else:
            equal = left.value == right.value
            order_left, order_right = left.value, right.value
        if operator == "=":
            return Value("boolean", equal)
        if operator == "<>":
            return Value("boolean", not equal)
        if left.kind not in {"number", "text", "boolean", "date", "datetime"}:
            return error("#VALUE!")
        comparisons = {
            "<": order_left < order_right,
            "<=": order_left <= order_right,
            ">": order_left > order_right,
            ">=": order_left >= order_right,
        }
        return Value("boolean", comparisons[operator])

    def _call(self, node: Call) -> Value:
        if node.name == "__NAME__":
            return error("#NAME?")
        if node.name == "IF":
            return self._if(node.arguments)
        if node.name == "IFERROR":
            return self._iferror(node.arguments)
        if node.name in {"AND", "OR"}:
            return self._and_or(node.name, node.arguments)
        if node.name == "NOT":
            return self._not(node.arguments)
        if node.name in {"SUM", "AVERAGE", "MIN", "MAX", "COUNT", "COUNTA"}:
            return self._aggregate(node.name, node.arguments)
        if node.name == "DATE":
            return self._date(node.arguments)
        if node.name in PORTABLE_FUNCTIONS - IMPLEMENTED_FUNCTIONS:
            unsupported(f"function {node.name} is outside this selected oracle slice")
        return error("#NAME?")

    def _if(self, arguments: Sequence[object]) -> Value:
        if len(arguments) != 3:
            return error("#VALUE!")
        condition = scalar(self.evaluate(arguments[0]))
        condition = logical(condition)
        if is_error(condition):
            return condition
        return scalar(self.evaluate(arguments[1] if condition.value else arguments[2]))

    def _iferror(self, arguments: Sequence[object]) -> Value:
        if len(arguments) != 2:
            return error("#VALUE!")
        result = scalar(self.evaluate(arguments[0]))
        if is_error(result):
            return scalar(self.evaluate(arguments[1]))
        return result

    def _and_or(self, name: str, arguments: Sequence[object]) -> Value:
        if not arguments:
            return error("#VALUE!")
        for argument in arguments:
            evaluated = self.evaluate(argument)
            values: Iterable[Value] = evaluated.values if isinstance(evaluated, RangeValue) else (evaluated,)
            for value in values:
                truth = logical(value)
                if is_error(truth):
                    return truth
                if name == "AND" and not truth.value:
                    return Value("boolean", False)
                if name == "OR" and truth.value:
                    return Value("boolean", True)
        return Value("boolean", name == "AND")

    def _not(self, arguments: Sequence[object]) -> Value:
        if len(arguments) != 1:
            return error("#VALUE!")
        result = logical(scalar(self.evaluate(arguments[0])))
        if is_error(result):
            return result
        return Value("boolean", not result.value)

    def _aggregate(self, name: str, arguments: Sequence[object]) -> Value:
        if not arguments:
            return error("#VALUE!")
        values: list[Value] = []
        for argument in arguments:
            evaluated = self.evaluate(argument)
            flattened = evaluated.values if isinstance(evaluated, RangeValue) else (evaluated,)
            if name != "COUNTA":
                for value in flattened:
                    if is_error(value):
                        return value
            values.extend(flattened)
        if name == "COUNTA":
            return Value("number", float(sum(value.kind != "blank" for value in values)))
        numbers = [value.value for value in values if value.kind == "number"]
        if name == "COUNT":
            return Value("number", float(len(numbers)))
        if name == "SUM":
            return checked_number(sum(numbers, 0.0))
        if name == "AVERAGE":
            if not numbers:
                return error("#DIV/0!")
            return checked_number(sum(numbers, 0.0) / len(numbers))
        if name == "MIN":
            return Value("number", min(numbers)) if numbers else error("#VALUE!")
        if name == "MAX":
            return Value("number", max(numbers)) if numbers else error("#VALUE!")
        raise AssertionError(f"unknown aggregate {name!r}")

    def _date(self, arguments: Sequence[object]) -> Value:
        if len(arguments) != 3:
            return error("#VALUE!")
        values: list[Value] = []
        for argument in arguments:
            value = scalar(self.evaluate(argument))
            if is_error(value):
                return value
            if value.kind != "number":
                return error("#VALUE!")
            if not value.value.is_integer():
                return error("#NUM!")
            values.append(value)
        try:
            return Value("date", dt.date(*(int(value.value) for value in values)))
        except (OverflowError, ValueError):
            return error("#NUM!")


def parse_formula(formula: str) -> object:
    return PrattParser(Lexer(formula).lex()).parse()


def bit_pattern(number: float) -> bytes:
    return struct.pack(">d", number)


def same_value(actual: Value, expected: Value) -> bool:
    if actual.kind != expected.kind:
        return False
    if actual.kind == "number":
        return bit_pattern(actual.value) == bit_pattern(expected.value)
    if actual.kind == "datetime":
        return actual.value.instant == expected.value.instant and actual.value.offset == expected.value.offset
    return actual.value == expected.value


def printable(value: Value) -> str:
    if value.kind == "number":
        return f"number({canonical_number(value.value)})"
    if value.kind == "blank":
        return "blank"
    return f"{value.kind}({value.value!r})"


def load_fixture(path: Path) -> list[dict[str, object]]:
    if not path.is_file():
        raise OracleError(f"missing selected fixture {path}")
    if path.stat().st_size > MAX_FIXTURE_BYTES:
        unsupported(f"fixture {path.name} exceeds {MAX_FIXTURE_BYTES} bytes")
    try:
        document = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise OracleError(f"could not read fixture {path}: {exc}") from exc
    if not isinstance(document, dict) or set(document) != {"schema", "profile", "cases"}:
        unsupported(f"fixture {path.name} has an unexpected top-level schema")
    if document["schema"] != "marksheet.formula-conformance@1" or document["profile"] != "portable-a1@1":
        unsupported(f"fixture {path.name} has an unsupported formula profile")
    cases = document["cases"]
    if not isinstance(cases, list) or len(cases) != FIXTURE_CASE_COUNTS[path.name]:
        raise OracleError(
            f"fixture {path.name} declares {len(cases) if isinstance(cases, list) else 'non-list'} cases; "
            f"the selected slice requires {FIXTURE_CASE_COUNTS[path.name]}"
        )
    return cases


def evaluate_case(case: object, fixture_name: str) -> tuple[str, Value]:
    if not isinstance(case, dict):
        unsupported(f"{fixture_name} case is not an object")
    allowed = {"id", "description", "formula", "sheet", "cell", "cells", "expect"}
    if not {"id", "formula", "expect"}.issubset(case) or not set(case).issubset(allowed):
        unsupported(f"{fixture_name} case has an unsupported schema")
    case_id = case["id"]
    formula = case["formula"]
    if not isinstance(case_id, str) or not re.fullmatch(r"[a-z][a-z0-9_.-]*", case_id):
        unsupported(f"{fixture_name} case has an invalid id")
    if not isinstance(formula, str):
        unsupported(f"{case_id}: formula must be a string")
    if "description" in case and not isinstance(case["description"], str):
        unsupported(f"{case_id}: description must be a string")
    if "sheet" in case and not isinstance(case["sheet"], str):
        unsupported(f"{case_id}: sheet must be a string")
    if "cell" in case and not isinstance(case["cell"], str):
        unsupported(f"{case_id}: cell must be a string")
    raw_cells = case.get("cells", {})
    if not isinstance(raw_cells, dict) or len(raw_cells) > MAX_INPUT_CELLS:
        unsupported(f"{case_id}: cells must contain at most {MAX_INPUT_CELLS} entries")
    cells: dict[str, Value] = {}
    for coordinate, raw_value in raw_cells.items():
        if not isinstance(coordinate, str) or not CELL_RE.fullmatch(coordinate):
            unsupported(f"{case_id}: only unqualified A1 input cells are in this slice")
        normalized_coordinate = coordinate.upper()
        if normalized_coordinate in cells:
            raise OracleError(f"{case_id}: duplicate input cell {coordinate!r} after A1 normalization")
        cells[normalized_coordinate] = typed_value(raw_value, f"{case_id}.cells[{coordinate!r}]")
    expect = case["expect"]
    if not isinstance(expect, dict) or set(expect) != {"value"}:
        unsupported(f"{case_id}: this oracle slice requires an expected typed value")
    expected = typed_value(expect["value"], f"{case_id}.expect.value")
    actual = scalar(Evaluator(cells).evaluate(parse_formula(formula)))
    if not same_value(actual, expected):
        raise OracleError(f"{case_id}: expected {printable(expected)}, got {printable(actual)}")
    return case_id, actual


def run(repo_root: Path) -> int:
    fixture_dir = repo_root / "tests" / "formula" / "eval"
    discovered: list[tuple[str, dict[str, object]]] = []
    for fixture_name in FIXTURE_CASE_COUNTS:
        cases = load_fixture(fixture_dir / fixture_name)
        discovered.extend((fixture_name, case) for case in cases)
    if len(discovered) != sum(FIXTURE_CASE_COUNTS.values()) or len(discovered) > MAX_CASES:
        raise OracleError("selected fixture accounting exceeds this oracle's bounded slice")
    discovered_ids: set[str] = set()
    executed_ids: set[str] = set()
    for fixture_name, case in discovered:
        case_id, _ = evaluate_case(case, fixture_name)
        if case_id in discovered_ids:
            raise OracleError(f"duplicate selected formula case id {case_id!r}")
        discovered_ids.add(case_id)
        executed_ids.add(case_id)
    if executed_ids != discovered_ids or len(executed_ids) != len(discovered):
        raise OracleError("selected formula discovery/accounting mismatch")
    print(f"independent Python formula oracle passed {len(executed_ids)} selected cases")
    return 0


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=(
            "Independent standard-library formula oracle for exactly operators.json and "
            "aggregation_logic.json. It supports scalar literals/cells/ranges, Pratt-parsed "
            "operators, aggregates, DATE, and lazy IF/IFERROR/AND/OR/NOT. It refuses all "
            "unsupported schema/cases; bounds are 128 KiB per fixture, 64 cases, 512 formula "
            "characters, 256 tokens, 64 input cells, and 1,024 range cells."
        ),
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.parse_args(argv)
    try:
        return run(Path(__file__).resolve().parents[2])
    except OracleError as exc:
        print(f"independent Python formula oracle failed: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
