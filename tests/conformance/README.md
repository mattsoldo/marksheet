# Marksheet Milestone 1 conformance fixtures

Each `invalid/*.ms` fixture has a sibling `.diagnostics` file containing the
stable diagnostic code(s) expected from `marksheet check`, one code per line.
The primary span is implementation-specific, but must point at the offending
construct. `valid/*.diagnostics` files are intentionally empty unless the
fixture explicitly exercises an optional extension warning.

Diagnostic contract for this corpus:

- `MS1001`: version header/version error
- `MS1101`: malformed, unknown, misplaced directive or property
- `MS1102`: malformed or unterminated CSV
- `MS1103`: malformed aligned-grid field syntax
- `MS1201`: invalid or reserved identifier
- `MS1202`: invalid coordinate or range
- `MS1204`: non-rectangular CSV or aligned grid
- `MS1301`: duplicate or conflicting declaration
- `MS1302`: overlapping block/table footprints
- `MS2101`: unresolved named-range definition
- `MS2102`: unresolved sheet, table, style, or directive target
- `MS2201`: invalid scalar, date, style, or geometry value
- `MS3101`: unavailable required extension
- `MS3102`: unavailable optional extension (warning)
- `MS3103`: undeclared opaque extension instance (warning)

`valid/all_core.ms` is the broad core-language fixture. The focused fixtures
cover CSV edge cases (including CRLF input), an opaque `@extension` payload
spelled with CRLF inside an otherwise LF document, and sparse coordinates. The
invalid files are deliberately small so a diagnostic regression is easy to
localize.

This corpus deliberately carries no lone `CR` source. Every file here is also
projected by the independent Python consumer in `conformance/python`, whose
physical-line model splits on `LF` only; the Rust scanner instead consumes a
lone `CR` as a terminator and reports `MS1004`. Those two recovery models
disagree about how the *rest* of such a document is read, and reconciling them
is a specification decision about lone-`CR` recovery rather than a fixture
change. Lone-`CR` behavior is therefore pinned where only one implementation is
involved: `MS1004` and the quoted-field `MS1102` in `marksheet-syntax`'s unit
tests and CLI tests, and, corpus-independently, by the
`a_lone_carriage_return_is_diagnosed_unless_it_is_opaque_payload_data` guard in
`crates/marksheet-syntax/tests/conformance.rs`, which injects a lone `CR` at
every byte offset of every fixture here. A lone `CR` inside an opaque
`@extension` payload is *not* an error: SPEC sections 17 and 18 item 12 keep
unknown payload bytes and normalize only an *isolated* CRLF there, so that case
lives in `tests/extensions/opaque_payload_carriage_return.json`.

`valid/extension_payload_crlf.ms` carries the payload-CRLF half of item 12, and
carries no lone `CR`, so both implementations project it identically. Its
pathological neighbour `\r\r\n` cannot join it for the same reason: the Python
consumer reads the first `CR` as a lone one and reports `MS1101`. That shape is
pinned in `crates/marksheet-syntax/tests/conformance.rs` instead, by
`canonicalization_keeps_a_payload_carriage_return_run_whole_and_idempotent`.
The injection sweep still reaches it from this corpus — inserting a `CR` before
this fixture's payload CRLF spells exactly `\r\r\n` — which is why item 12
exempts a CRLF that follows a carriage return: without that exemption
canonicalization would delete a payload byte on its second pass, and this
fixture could not exist.
