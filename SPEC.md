# Marksheet Format Specification

**Format version:** 0.1

**Document revision:** 0.1.0-draft

**Status:** Draft

This document defines the Marksheet core interchange format. The examples and
requirements here are expected to change during the `0.x` design period.

## 1. Conventions

The key words **MUST**, **MUST NOT**, **REQUIRED**, **SHOULD**, **SHOULD NOT**,
and **MAY** are to be interpreted as described by
[BCP 14](https://www.rfc-editor.org/info/bcp14) when, and only when, they appear
in all capitals.

An implementation can conform as a parser, calculator, editor, or renderer; see
[Conformance](#20-conformance).

## 2. File identity and encoding

- Marksheet has bare CSV, aligned-grid, Markdown-table, and extended forms. All
  four represent the same workbook model.
- `.csv` is the recommended filename extension while a document remains bare.
  `.ms` is recommended when it uses aligned-grid, Markdown-table, or extended
  syntax.
- A filename extension is only a host hint. Parsers MUST select the source form
  from the contents and MUST parse identical bytes identically regardless of
  filename.
- A Marksheet document MUST be UTF-8.
- A UTF-8 byte-order mark is not permitted.
- Parsers MUST accept LF and CRLF input. Canonical output MUST use LF
  outside opaque extension payload bytes, whose line endings section 18
  item 12 governs.
- Canonical output MUST end with exactly one newline. In bare CSV, a blank
  trailing record is represented by an additional record-ending newline before
  that final terminator; canonicalization MUST retain those record boundaries.

An extended document begins at byte zero with this version header:

```text
#!marksheet 0.1
```

The byte prefix `#!marksheet` is reserved at the start of a document. A document
whose first physical line begins with that prefix is parsed as extended
Marksheet and MUST satisfy the version-header rules; an unsupported or malformed
header MUST NOT fall back to another source form.

Otherwise, a valid first logical CSV record containing an actual comma
delimiter rules out aligned-grid selection. If aligned-grid selection is not
ruled out this way, a document whose first physical line contains an
aligned-grid delimiter as defined in section 5.2 is parsed as aligned-grid
Marksheet. The delimiter MUST occur outside a valid whole-cell JSON string or a
complete RFC 4180 quoted CSV field. This CSV rule declines only aligned-grid
selection; a document that did not select aligned-grid is still eligible for
Markdown-table selection.

Otherwise, a document whose first two physical lines form the Markdown-table
signature defined in section 5.3 is parsed as Markdown-table Marksheet.

Selection is irrevocable once either table form is recognized: malformed later
rows MUST NOT fall back to CSV. Every remaining document is parsed as the bare
CSV form defined in section 5.1.

For error recovery, a parser MAY perform the same selection after a forbidden
UTF-8 byte-order mark, but it MUST still diagnose that mark.

The source form and version are therefore part of the contents rather than the
filename or media type.

## 3. Versioning

An extended document's header contains a `major.minor` format version. Bare
CSV, aligned-grid, and Markdown-table documents use the Draft 0.1 defaults and
have no in-band version field.

- Before 1.0, a new minor version MAY contain breaking changes.
- Beginning with 1.0, a major version denotes breaking syntax or semantic
  changes and a minor version denotes backward-compatible additions.
- Editorial corrections do not change the format version.
- A processor MUST reject an unsupported major version.
- A processor MAY open a higher minor version only if it preserves unknown
  content and clearly reports any semantics it cannot implement.

Formula semantics are independently versioned using a formula profile:

```text
@book formula-profile="portable-a1@1"
```

This separation allows the container language and formula library to evolve at
different rates.

## 4. Lexical structure

The extended Marksheet outer language is line-oriented outside CSV and
extension bodies. A bare CSV document is entirely CSV data. Aligned-grid and
Markdown-table documents consist entirely of the physical rows defined in
sections 5.2 and 5.3.

An outer directive separator is exactly one or more literal U+0020 SPACE
characters. Tabs and other Unicode whitespace MUST NOT be treated as outer
separators. Whitespace that belongs to an internal grammar remains available
to that grammar: formula remainders, spaces or tabs inside structured-reference
headers, JSON string escapes, and opaque extension payloads MUST be preserved.
If whitespace appears where an outer separator is required, the directive is
structurally invalid rather than normalized.

When a recognized `@block` or `@table` header is structurally invalid, a
parser MUST recover its body as CSV-owned source through the next physical
`@end` line. This recovery boundary ignores CSV quote state only for the
malformed header, so directive-looking body lines cannot escape as outer
directives; CSV lexical diagnostics within the recovered body remain required.

- A directive begins with `@` in column one.
- A comment begins with `#` in column one. Only the first physical line is
  interpreted as the version header; later comment text, including
  `#!marksheet`, has no version-header meaning.
- A blank line has no semantic meaning.
- Spaces may be used for indentation only inside opaque extension bodies.
- Core directive names and identifier syntax are ASCII.
- User text and CSV data may contain any valid Unicode scalar value.

Comments and blank lines MAY appear between directives. They MUST NOT appear
inside a CSV body unless they are intended as CSV data.

```text
# This comment is preserved by lossless editors.
```

### 4.1 Identifiers

Sheet, table, name, and style identifiers use:

```text
[a-z][a-z0-9_]*
```

Identifiers are case-sensitive because canonical identifiers are lowercase.
They are stable machine references and are not display labels.

The following namespaces are independent:

- sheets;
- styles; and
- workbook values, comprising tables and named ranges.

A table and a named range MUST NOT share an identifier. A name MUST NOT match an
A1 or R1C1 address when compared case-insensitively.

### 4.2 Quoted strings

Directive strings use JSON string syntax, including its escaping rules:

```text
"A human-facing label"
"A quote: \"hello\""
```

### 4.3 Directive properties

Some directives contain space-separated `key=value` properties. A value is a
JSON string, a JSON number, `true`, `false`, or a lowercase bare identifier.
Whitespace is not permitted around `=`.

Property keys use:

```text
[a-z][a-z0-9-]*
```

A property key MUST occur at most once in a directive. Unless a directive
explicitly permits another form, unknown properties, duplicate properties,
missing required arguments, and trailing content are invalid. Core directives
therefore have only the exact forms specified in this document.

## 5. Document structure

An extended document contains workbook-level declarations followed by one or
more sheet sections.

```text
#!marksheet 0.1
@book locale="en-US" timezone="UTC" formula-profile="portable-a1@1"

@style header bold=true fill="#e8eef7"
@name tax_rate = inputs!G2

@sheet inputs "Inputs"
# Sheet content

@sheet summary "Summary"
# Sheet content
```

In the extended form, the first physical line is the required version-header
position and MUST contain the supported version header. A later column-one
comment is not another version header, even when its text begins
`#!marksheet`. `@book` MAY occur once and MUST precede the first `@sheet`. At
least one `@sheet` is REQUIRED.

Styles and names are workbook-scoped and MUST precede the first sheet in
canonical output. `@use` and `@require` are workbook-scoped; `@extension` may
be workbook- or sheet-scoped. Forward references are permitted.

### 5.1 Bare CSV documents

A document selected as bare by the precedence in section 2 is one complete CSV
payload using the dialect in section 9.1. It MUST contain at least one record
and one field, and every record MUST contain the same number of fields.

The bare form lowers to the ordinary workbook model with exactly these implicit
constructs:

```text
workbook settings: Draft 0.1 defaults
sheet id:          sheet1
sheet label:       "Sheet 1"
block anchor:      A1
block kind:        unnamed
```

The first CSV record is data. A parser MUST NOT infer a table or treat the first
record as headers. Scalar and formula interpretation is identical to fields in
an explicit `@block`. Lines beginning with `#` or `@` have no directive or
comment meaning in the bare form.

Because `#!marksheet` is the byte-zero source-form marker, a bare document whose
first decoded field begins with that text MUST CSV-quote that field. A first
decoded field beginning U+FEFF MUST likewise be quoted so its UTF-8 spelling
cannot become a forbidden byte-order mark. When the first record has one field,
a canonicalizer or focused editor MUST also quote a decoded spelling whose raw
form would contain a qualified U+2502 delimiter. When the second record has one
field, a canonicalizer or focused editor MUST likewise quote it whenever its
unquoted raw form would complete the two-row Markdown-table signature of
section 5.3; that signature is decided against the first record exactly as
emitted, including any quotes the rules above force. A canonicalizer MUST retain
or add these quotes even when ordinary CSV syntax would not otherwise require
them, so canonicalization cannot change the selected source form or introduce
a byte-order mark.

Opening or saving a bare document without edits MUST preserve its exact bytes.
Editing an existing authored field MAY keep the document bare. An operation
that needs a construct the bare form cannot express MUST either promote the
document to extended form as an explicit source-changing operation or refuse
the operation; it MUST NOT silently promote an otherwise unchanged open-save
cycle.

Promotion wraps the existing CSV payload in an extended document with an
explicit `@sheet` and `@block A1 csv`. A promotion operation SHOULD preserve the
payload bytes exactly, adding a record newline when the payload lacks one before
the new `@end` line and quoting any one-field record whose decoded value is
`@end`, as required by section 9. Promotion MAY let the caller replace the
implicit sheet identifier and label with explicit values.

### 5.2 Aligned-grid documents

The aligned-grid form is a native plain-text table syntax. It has the same
implicit workbook, `sheet1`, `"Sheet 1"`, unnamed A1 block, scalar rules, and
first-row-as-data semantics as bare CSV. It is not Markdown table syntax and
has no header separator, border, or alignment row.

An aligned-grid delimiter is U+2502 `│` whose immediately adjacent character on
each side is either ASCII space, ASCII tab, or the physical row edge. A
delimiter is structural only outside a valid whole-cell JSON string. The first
physical row MUST contain at least one such delimiter; this content signature
selects the aligned-grid source form. An invalid quoted span does not shield a
qualified delimiter during detection and is diagnosed after the form is
selected.

During aligned-grid source-form selection only, a complete RFC 4180 quoted CSV
field also shields candidate delimiters, including when it spans physical
lines. A valid first logical CSV record containing a comma delimiter declines
aligned-grid selection before this signature is considered. Once aligned-grid
is selected, only the whole-cell JSON rule defines quoted aligned cells; RFC
4180 quoting has no aligned-cell meaning.

Every structural delimiter separates cells, including at a row edge:

```text
A │ B          two cells: A, B
│ A │ B │      four cells: blank, A, B, blank
│              two blank cells
```

There are no decorative border delimiters. A `│` that is not whitespace- or
edge-qualified, such as the one in `a│b`, is ordinary cell data.

Each physical LF or CRLF line is one record. Physical newlines are forbidden
inside a cell; a quoted cell MAY encode a newline with the JSON `\n` escape.
After splitting a record, ASCII spaces and tabs at both edges of every cell
segment are nonsemantic padding and are removed before scalar interpretation.
Other whitespace is significant.

A trimmed cell beginning with `"` MUST be exactly one valid JSON string and
MUST contain no trailing non-padding bytes. Its decoded string is then subject
to the ordinary scalar rules; quoting does not force the Text type. An
apostrophe remains the explicit text escape. An unquoted trimmed cell is its
literal spelling.

Writers MUST JSON-quote a cell when preserving significant leading or trailing
ASCII space or tab, a physical newline or control character, a leading quote,
or a literal `│` that could become structural. Writers SHOULD conservatively
quote any scalar containing `│`. To preserve aligned-grid selection, writers
MUST JSON-quote a comma-containing scalar in the first row. The first cell
MUST also be quoted when its decoded spelling begins with `#!marksheet` or
U+FEFF, so serialization cannot select the extended form or introduce a
byte-order mark.

An aligned-grid document MUST contain at least one record, and every record
MUST have the same positive field count. A blank physical row is therefore a
one-cell record and is invalid in a wider grid. Padding width has no semantic
meaning. Malformed aligned quoting uses diagnostic `MS1103`; nonrectangular
CSV and aligned grids share the grid-neutral diagnostic `MS1204`.

This markerless signature deliberately reinterprets the narrow Draft 0.1
subset of one-column CSV whose first physical line contains an unquoted,
whitespace-qualified `│`.

Opening or saving without edits MUST preserve exact bytes. An ordinary cell
edit SHOULD preserve surrounding padding and MUST NOT realign unrelated cells.
Canonical formatting preserves the aligned-grid source form and emits compact
rows with one ASCII space on each side of every `│`; whole-column pretty
alignment is a separate explicit operation.

Promotion is explicit. Until extended aligned blocks are standardized,
promotion transcodes decoded cell spellings to RFC 4180 CSV inside an explicit
`@block A1 csv`. It preserves workbook semantics but is not byte-preserving.
Promotion MUST refuse a decoded carriage return because Draft 0.1 extended CSV
has no semantics-preserving spelling for that value; the aligned document
itself remains valid and editable.

### 5.3 Markdown-table documents

The Markdown-table form accepts the portable table shape used by GitHub
Flavored Markdown for copying, pasting, and interchange. It lowers to the same
implicit workbook, `sheet1`, `"Sheet 1"`, and unnamed A1 block as sections 5.1
and 5.2. The header row is ordinary first-row cell data; Marksheet does not
infer a named table, styles, or column types from it. The delimiter row is
source metadata and does not occupy workbook cells.

The source-form signature is exactly two initial physical rows:

1. the first row tokenizes to at least two header cells; and
2. the second row has the same cell count and every trimmed cell matches
   `:?-{3,}:?`.

No blank line, prose, indentation, or block container may precede the
signature. Optional unescaped leading and trailing `|` characters are
decorative borders and do not create blank edge cells. Every other unescaped
ASCII `|` separates cells. ASCII spaces and tabs at each cell edge are
nonsemantic padding. A left colon on a delimiter token records left alignment,
a right colon records right alignment, and both record centered alignment;
alignment metadata has no core workbook semantics.

Within header and body cells, `\|` decodes to a literal `|` and `\\` decodes to
a literal backslash. These two escapes are scanned left to right; a backslash
before any other character is preserved literally. Inline Markdown—including
emphasis, links, HTML, and code spans—is ordinary cell text and is neither
rendered nor stripped. In particular, a pipe inside a code span remains
structural unless escaped.

Each subsequent physical LF or CRLF row is one body record. Every body row
MUST have exactly the header width. Unlike permissive Markdown renderers,
Marksheet MUST NOT silently pad a short row or discard cells from a long row.
A blank physical row therefore ends in a nonrectangular `MS1204` diagnostic;
prose or another block after a selected table is likewise table data and must
be rectangular. The table may have no body rows.

Opening or saving without edits MUST preserve exact bytes. Canonical formatting
preserves the Markdown-table source form, normally emits compact leading and
trailing borders without padding, at least three hyphens in every delimiter
cell, the authored alignment direction, escaped literal pipes and backslashes,
LF line endings, and one final newline. Compact borders also keep an
edge-adjacent U+2502 from acquiring the whitespace qualification of section
5.2. When a fully canonical bordered candidate would not select Markdown-table
source form, canonical output MAY omit the decorative leading and trailing
borders from every table row, but only when the corresponding fully canonical
unbordered candidate selects Markdown-table source form. This preserves a
qualified U+2502 shielded by a valid whole-row JSON string or complete RFC 4180
quoted field, including an RFC field that spans physical Markdown rows, without
losing canonical cell or formula spelling. If neither candidate selects
Markdown-table source form, a canonicalizer MUST preserve the original table
spelling apart from LF normalization and the required final newline. Values
containing a physical newline, a carriage return, or significant leading or
trailing ASCII space or tab are not representable in this source form; an edit
or promotion that would require one MUST refuse rather than silently change
its value.

Promotion is explicit and transcodes the decoded header and body cells to RFC
4180 CSV inside an extended `@block A1 csv`, omitting the Markdown delimiter
row. It is semantic-preserving but not byte-preserving.

This markerless signature deliberately reinterprets the narrow bare-CSV subset
whose first two physical rows form a portable Markdown table. Requiring two or
more columns and at least three hyphens per delimiter cell avoids treating
ordinary pipe prose and one-column border text as tables.

## 6. Workbook settings

The optional `@book` directive has this form:

```text
@book locale="en-US" timezone="UTC" formula-profile="portable-a1@1"
```

Draft 0.1 defines these properties:

| Property | Meaning | Default |
| --- | --- | --- |
| `locale` | BCP 47 locale used for display | `"en-US"` |
| `timezone` | IANA time-zone identifier used for display and conversion | `"UTC"` |
| `formula-profile` | Formula syntax and function profile | `"portable-a1@1"` |

Locale MUST NOT change source syntax. Numbers always use `.` as the decimal
separator, function argument separators are commas, and core function names are
English identifiers.

Unknown `@book` properties are invalid in 0.1 rather than silently ignored.

## 7. Sheets

A sheet section begins with:

```text
@sheet inputs "Inputs"
```

The first argument is the stable sheet identifier. The quoted second argument
is its human-facing label. The label MAY be changed without breaking formulas,
because formulas reference the identifier.

- Sheet identifiers MUST be unique.
- Sheet order is document order.
- A sheet continues until the next `@sheet` or end of file.
- Labels SHOULD be unique, but uniqueness is not required.
- A sheet has no fixed row or column limit in the format.

An implementation MAY impose resource limits, but it MUST report them and MUST
NOT silently truncate cells outside those limits.

## 8. Coordinates and ranges

Marksheet uses A1 coordinates.

- Columns are one or more ASCII letters: `A`, `Z`, `AA`, and so on.
- Rows are positive decimal integers beginning at 1.
- A cell is a column followed by a row, such as `B7`.
- A range is two cells separated by `:`, such as `B7:D20`.
- Absolute markers are permitted in formulas: `$B$7`, `B$7`, and `$B7`.
- Directive targets MUST NOT contain `$`; directives describe concrete ranges.

Coordinates are case-insensitive on input. Canonical output uses uppercase
column letters.

Cross-sheet references use a sheet identifier and `!`:

```text
inputs!B7
inputs!B7:D20
```

Because sheet identifiers are restricted identifiers, quoted sheet names are
not part of the core grammar.

## 9. Delimited blocks

An unnamed block places a rectangular `csv` or `pipe` payload on the current sheet:

```text
@block A1 pipe
Name|Quantity|Price
Widget|4|12.50
Gadget|2|8.00
@end
```

`csv` uses `,` as its field delimiter and `pipe` uses `|` as its field delimiter.
Both encodings use RFC 4180 quoting (`"` with `""` escaping); only the field
delimiter differs. In a `pipe` block, commas are ordinary unquoted data and
literal `|` characters are quoted.

`A1` is the upper-left cell. The first field maps to `A1`; subsequent fields
advance across columns and subsequent records advance down rows.

- A block MUST contain at least one record and one field.
- Every record in a block MUST contain the same number of fields.
- The `@end` terminator MUST appear alone on a physical line outside a quoted
  field.
- To store a one-field row whose value is `@end`, the field MUST be quoted.
- A block reserves its complete rectangular footprint, including blank fields.
- Block footprints on the same sheet MUST NOT overlap.

Sheets are sparse because any number of blocks can be anchored at distant
coordinates without representing the intervening cells.

The bare CSV form is semantically equivalent to one unnamed `csv` block at `A1`,
as defined in section 5.1. Its CSV payload occupies the whole document and has no
`@block` line or `@end` terminator.

### 9.1 Delimited dialects

The core `csv` and `pipe` bodies follow the field, quote, and record rules of
[RFC 4180](https://www.rfc-editor.org/rfc/rfc4180), with these requirements:

- the delimiter is `,` for `csv` and `|` for `pipe`;
- the quote character is `"`;
- a quote inside a quoted field is written `""`;
- quoted fields MAY contain delimiters and newlines;
- LF and CRLF records are accepted;
- a CRLF sequence inside a quoted field decodes to one LF scalar, while the
  original field bytes remain available to lossless source-aware tools;
- canonical output uses LF and preserves each block's `csv` or `pipe` encoding; and
- canonical output quotes a field only when required by the block's delimiter
  or quoting syntax, by the `@end` terminator rule, or by the bare-form marker
  rule in section 5.1.

Field quoting does not make a value textual. Scalar interpretation happens after
decoding.

## 10. Tables

A table is a named block whose first record contains column headers:

```text
@table costs A1 csv
Item,Cost,Quantity,Subtotal
Rent,1500,1,
Utilities,200,1,
@end
```

The arguments are the table identifier, top-left cell, and payload encoding.

- Table identifiers are workbook-scoped and MUST be unique.
- A table header MUST contain nonblank text values.
- Header values MUST be unique within the table.
- A table MUST contain at least a header record. It MAY contain zero data rows.
- A table occupies and reserves the full block footprint.
- Table rows and columns are contiguous.

Every table is physically a block, but an unnamed block is not a semantic
table. Unnamed blocks are appropriate for reports, labels, and irregular grid
layouts. Tables are appropriate when rows share a schema and formulas benefit
from structured references.

### 10.1 Structured references

Draft 0.1 defines:

```text
costs[Cost]          # Data cells in the Cost column
costs[#Headers]      # Header row
costs[#Data]         # Entire data body
costs[@Cost]         # Cost cell in the current table row
[@Cost]              # Same-table shorthand inside a table formula
```

A `]` in a header is escaped as `]]` in a structured reference. Current-row
references are valid only while evaluating a formula in a table data row.

## 11. Cell values

After CSV decoding, fields are interpreted in this order:

1. An empty field is a blank cell.
2. A leading apostrophe forces text and is removed. A field containing only
   `'` is an empty string.
3. A leading `=` is a formula.
4. A core error token is an error value.
5. `true` or `false` is a boolean.
6. A canonical number is a number.
7. An ISO date is a date.
8. An ISO datetime with an offset is a datetime.
9. Anything else is text.

Interpretation uses the complete decoded field. Leading or trailing whitespace
therefore causes a field to be text unless it was forced text already.

### 11.1 Numbers

The number grammar is:

```text
-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?
```

Core calculation uses IEEE 754 binary64 semantics. NaN and infinity are not
source number literals; calculations that would produce them return an error.

Both plain (`60000`) and exponent (`6e4`) spellings are valid input. The
canonical spelling of a finite number matches ECMAScript `Number::toString`
(without a `+` sign on positive exponents):

1. Zero is `0`; negative zero is `-0`.
2. Otherwise, let `d1 d2 … dk` be the shortest decimal significand closest to
   the exact value that round-trips to the same binary64 value, resolving exact
   ties to an even last digit `dk`.
3. If `-6 <= x <= 20` (where the value is `±d1.d2…dk × 10^x`), emit plain
   positional notation (`2000`, `60000`, `0.000001`, `100000000000000000000`).
4. Otherwise, emit `d1[.d2…dk]e[x]` (`1e21`, `1.5e-7`), prefixed with `-` when
   negative.

### 11.2 Dates and datetimes

A date uses `YYYY-MM-DD`. A datetime uses ISO 8601 and MUST include `Z` or a
numeric UTC offset:

```text
2026-08-16
2026-08-16T14:30:00Z
2026-08-16T10:30:00-04:00
```

Invalid calendar dates are text in a tolerant parser and errors in a validating
parser. Authored scalar dates and datetimes use a four-digit proleptic
Gregorian year from `0000` through `9999`; year `0000` is therefore valid and
has a February 29. Datetime clock seconds are `00` through `59`; leap-second
spellings are not scalar datetimes. A numeric offset has hours `00` through
`23` and minutes `00` through `59`. When present, fractional seconds use one
through nine ASCII digits. Canonical output uses uppercase `T` and `Z`.

### 11.3 Errors

Core error values are:

```text
#DIV/0!
#N/A
#NAME?
#NUM!
#REF!
#VALUE!
#CIRC!
```

### 11.4 Text escapes

The apostrophe prefix allows values that resemble another type:

```text
'00123
'=not a formula
'true
'2026-08-16
'
```

The stored strings are `00123`, `=not a formula`, `true`, `2026-08-16`, and the
empty string respectively.

## 12. Named ranges

A workbook-scoped named cell or range is declared before the first sheet:

```text
@name tax_rate = inputs!G2
@name monthly_revenue = inputs!B5:B16
@name cost_values = costs[Cost]
```

- A name target MUST be one cell, one contiguous range, or one table column.
- A cell or range name target MUST include its sheet identifier; bare targets
  such as `A1` or `A1:B2` are invalid. Table-column targets use their
  workbook-scoped table identifier.
- A name MUST resolve after the entire workbook is parsed.
- Forward references are allowed.
- Duplicate or unresolved names are invalid.
- A name MUST NOT be `true` or `false`. Those spellings are reserved for the
  case-insensitive formula Boolean literals. This restriction applies only to
  bare workbook names: a sheet or table may use either identifier because
  `true!A1` and `true[Header]` are unambiguous contextual references.
- Formula constants and computed named expressions are not part of the 0.1
  core.
- Structural edits SHOULD update a name definition rather than rewriting each
  formula that uses the name.

## 13. Formulas

A formula is a cell value beginning with `=`. The formula is stored, not a
cached result.

```text
=A1+B1
=SUM(inputs!B2:B12)
=SUM(monthly_revenue)*(1-tax_rate)
=SUM(costs[Subtotal])
```

Formula syntax is locale-independent. Function names are case-insensitive and
canonical output uses uppercase names. Workbook identifiers and table headers
retain their defined spelling.

### 13.1 Milestone 1 representation

Milestone 1 stores every formula as an opaque `FormulaSource`: the complete
decoded field, including its leading `=`. It validates only that the field is a
formula value. Formula grammar parsing, reference validation, and formula-body
canonicalization begin in Milestone 2. In particular, Milestone 1 canonical
formatting MUST preserve formula-body spelling exactly. This implementation
milestone does not relax the final formula requirements in this section or the
calculator conformance requirements in [20.2](#202-calculator).

### 13.2 Lexical grammar

The leading `=` identifies a formula and is not part of its expression AST. An
expression may contain ASCII space, tab, CR, or LF between tokens. Other
Unicode whitespace is not formula whitespace. Whitespace is not permitted
inside an A1 cell or range reference, inside a sheet qualifier, or between a
table identifier and the `[` that begins its structured selector.

The header portion inside a structured selector is data rather than token
whitespace. It may contain ASCII or Unicode whitespace, which is preserved and
matched exactly; implementations MUST NOT trim it. Thus `costs[Unit Cost]`
refers to the header `Unit Cost`. In a current-row selector, `@` is the first
selector character and the complete remainder is the header, so
`[@Unit Cost]` refers to that same header in the current row. The special
selectors are recognized only by the exact bracket contents `#Headers` and
`#Data`.

Formula literals are:

- the finite number grammar from [Numbers](#111-numbers), without a leading
  sign (signs are operators);
- case-insensitive bare `TRUE` and `FALSE`. A following `!` or `[` instead
  makes `true` or `false` a contextual sheet or table identifier;
- the core error tokens from [Errors](#113-errors); and
- double-quoted text. Within formula text, `""` represents one `"` and a bare
  newline or unmatched `"` is invalid. Backslash has no special meaning.

Function names contain ASCII letters, digits, and underscores, begin with a
letter, and are case-insensitive. Canonical spelling is uppercase. Bare
workbook names use the lowercase identifier grammar in section 4.1 and remain
case-sensitive. A function call is distinguished from a name by its following
`(`. Commas separate function arguments; comma unions and array literals are
not part of this profile.

A syntactically malformed formula makes the document invalid and produces an
`MS2202` diagnostic connected to both the formula source span and its cell.
Malformed formulas are not converted into a new runtime error value. Unknown
function or workbook names are syntactically valid and are handled during
resolution and evaluation.

### 13.3 Operators and precedence

From highest to lowest precedence, portable A1 formulas support:

1. Parentheses, literals, references, and function calls
2. Exponentiation: `^`
3. Unary signs: `+`, `-`
4. Multiplication and division: `*`, `/`
5. Addition and subtraction: `+`, `-`
6. String concatenation: `&`
7. Comparisons: `=`, `<>`, `<`, `<=`, `>`, `>=`

Exponentiation associates right-to-left. The other binary arithmetic and
concatenation operators associate left-to-right. Comparisons do not chain: an
unparenthesized expression such as `1<2<3` is invalid. Unary signs may appear on
the right of exponentiation. Consequently, `-2^2` is `-(2^2)`, `(-2)^2` is
`4`, and `2^-2` is `0.25`.

Arithmetic operands use this numeric coercion:

| Input | Numeric value |
| --- | --- |
| Number | Unchanged |
| Blank | `0` |
| Boolean | `TRUE` is `1`; `FALSE` is `0` |
| Text, Date, DateTime | `#VALUE!` |
| Error | The same error |

Division by zero returns `#DIV/0!`. `0^0` is `1`; zero raised to a negative
power returns `#DIV/0!`; and a negative base raised to a non-integral power
returns `#NUM!`. Any arithmetic result that is NaN or infinite returns
`#NUM!`.

Concatenation converts Blank to empty text, Number to its canonical finite
number spelling, Boolean to `TRUE` or `FALSE`, Date to `YYYY-MM-DD`, and
DateTime to its canonical RFC 3339 spelling with its stored offset. Text is
unchanged and Error propagates.

Equality compares values of the same type exactly. Blank equals only Blank,
and text comparison is case-sensitive lexicographic comparison by Unicode
scalar value without normalization. Values of different non-error types are
unequal; `<>` is the negation of `=`. DateTime equality compares both the
represented instant and the stored UTC offset, so two spellings of the same
instant with different offsets are unequal. Ordering comparisons require two
values of the same type and support Number, Text, Boolean (`FALSE` before
`TRUE`), Date (civil chronology), and DateTime (instant chronology, regardless
of stored offset). Other ordering comparisons return `#VALUE!`. Errors
propagate before comparison.

### 13.4 References and ranges

Formulas may reference:

- cells and ranges on the current sheet;
- cells and ranges using stable sheet identifiers;
- workbook named ranges;
- table columns and regions; and
- current-row table cells.

A sheet qualifier applies to an entire reference, as in `inputs!A1:B5`.
Qualifying only one range endpoint is invalid. Absolute markers affect copying
and structural editing but not lookup of the authored formula: `$A$1`, `$A1`,
and `A$1` all read `A1` before a copy adjustment.

A reference's authored syntax determines its kind; resolved cardinality does
not change it. Cell syntax such as `A1` evaluates to one scalar. Any explicit
range or area syntax, including `A1:A1`, a named target authored as
`sheet!A1:A1`, and a table column or region that currently has one row,
evaluates to an internal
rectangular Range traversed in row-major order. There is no implicit
intersection or implicit array result: using a Range where a scalar is required
returns `#VALUE!`. Only functions whose signatures accept ranges may consume
one. This distinction remains stable when a table grows or shrinks.

Structured selectors `#Headers` and `#Data` use that exact spelling. Table and
header names are case-sensitive; `]]` represents `]` within a header. A
current-row reference is resolvable only for a formula evaluated in a data row
of that same table. A qualifier on `table[@Header]` MUST identify the current
table. An unresolved sheet, table, header, or invalid current-row context
produces `MS2103` during validation and `#REF!` if evaluation is requested. An
unresolved bare workbook name produces `MS2103` and evaluates to `#NAME?`.

External workbook references, whole-row or whole-column references, range
unions, intersections, and network references are not part of the core.

### 13.5 Evaluation and error propagation

Formula evaluation has the scalar types Blank, Text, Number, Boolean, Date,
DateTime, and Error, plus the internal Range described above. It does not add a
date serial-number type or equate Blank with empty Text.

Required operands and function arguments are evaluated left-to-right. Ranges
are traversed row-major. Unless a function explicitly inspects or counts an
error, the first evaluated error is returned; errors have no severity ranking.
`IF`, `IFERROR`, `AND`, and `OR` are the lazy exceptions described below.

Runtime failures use these errors:

| Condition | Result |
| --- | --- |
| Division or modulo by zero | `#DIV/0!` |
| Lookup has no match | `#N/A` |
| Unknown function or workbook name | `#NAME?` |
| Non-finite result or numeric/date domain failure | `#NUM!` |
| Unresolved or out-of-bounds reference | `#REF!` |
| Wrong type, arity, or range shape | `#VALUE!` |
| Circular dependency | `#CIRC!` |

A calculator MUST discover dependencies from every syntactic reference,
including references in a branch that may not be evaluated. It MUST evaluate
acyclic dependencies in dependency order. Every formula cell in a strongly
connected component, including a self-loop, returns `#CIRC!`; dependents
outside that component observe and propagate that error normally. Iterative
calculation is an extension.

Formulas are pure and MUST NOT perform I/O. A calculator MUST NOT silently
substitute cached values for unsupported formulas because core files do not
contain authoritative caches.

### 13.6 Required functions in `portable-a1@1`

The initial function set is deliberately compact:

| Category | Functions |
| --- | --- |
| Aggregation & Conditional | `SUM`, `AVERAGE`, `MIN`, `MAX`, `COUNT`, `COUNTA`, `COUNTBLANK`, `PRODUCT`, `SUMPRODUCT`, `COUNTIF`, `SUMIF`, `AVERAGEIF`, `COUNTIFS`, `SUMIFS`, `AVERAGEIFS` |
| Statistics | `MEDIAN`, `LARGE`, `SMALL`, `RANK`, `RANK.EQ`, `RANK.AVG`, `VAR`, `VAR.S`, `VARP`, `VAR.P`, `STDEV`, `STDEV.S`, `STDEVP`, `STDEV.P`, `PERCENTILE`, `PERCENTILE.INC`, `PERCENTILE.EXC`, `QUARTILE`, `QUARTILE.INC`, `QUARTILE.EXC` |
| Logic | `IF`, `AND`, `OR`, `XOR`, `NOT`, `IFERROR`, `IFNA`, `IFS`, `SWITCH` |
| Math & Trig | `ABS`, `ROUND`, `ROUNDUP`, `ROUNDDOWN`, `TRUNC`, `INT`, `MOD`, `SQRT`, `SQRTPI`, `POWER`, `SIGN`, `CEILING`, `CEILING.MATH`, `FLOOR`, `FLOOR.MATH`, `MROUND`, `EVEN`, `ODD`, `QUOTIENT`, `PI`, `EXP`, `LN`, `LOG`, `LOG10`, `SIN`, `COS`, `TAN`, `ASIN`, `ACOS`, `ATAN`, `ATAN2`, `DEGREES`, `RADIANS`, `FACT`, `GCD`, `LCM`, `COMBIN`, `PERMUT` |
| Text | `CONCAT`, `CONCATENATE`, `TEXTJOIN`, `LEFT`, `RIGHT`, `MID`, `LEN`, `LOWER`, `UPPER`, `PROPER`, `TRIM`, `CLEAN`, `SUBSTITUTE`, `REPLACE`, `FIND`, `SEARCH`, `EXACT`, `REPT`, `VALUE`, `NUMBERVALUE`, `T`, `CHAR`, `CODE` |
| Lookup & Reference | `INDEX`, `MATCH`, `VLOOKUP`, `HLOOKUP`, `XLOOKUP`, `LOOKUP`, `CHOOSE`, `ROWS`, `COLUMNS` |
| Pure Dates | `DATE`, `YEAR`, `MONTH`, `DAY`, `DAYS`, `DATEDIF`, `EDATE`, `EOMONTH`, `WEEKDAY`, `WEEKNUM`, `ISOWEEKNUM`, `NETWORKDAYS`, `WORKDAY`, `DATEVALUE` |
| Financial | `PMT`, `PV`, `FV`, `NPV`, `IRR`, `NPER`, `RATE`, `SLN`, `DB` |
| Inspection | `ISBLANK`, `ISNUMBER`, `ISTEXT`, `ISERROR`, `ISNA`, `ISERR`, `ISLOGICAL`, `ISNONTEXT`, `TYPE`, `N`, `NA` |

Function names are matched ASCII case-insensitively and may contain dotted
namespace segments (such as `STDEV.S` or `CEILING.MATH`) when immediately
followed (ignoring formula whitespace) by `(`. Dots remain invalid in bare
workbook names, sheet IDs, and cell references.

Except where stated otherwise, an arity mismatch returns `#VALUE!`, a required
scalar receiving a range returns `#VALUE!`, and an evaluated Error propagates.

#### 13.6.1 Aggregation, conditional aggregation, and statistics

The aggregation functions take one or more scalar or range arguments and
flatten ranges row-major. `SUM`, `AVERAGE`, `MIN`, `MAX`, `PRODUCT`, and the
statistical functions use Number values, ignore Blank, Text, Boolean, Date, and
DateTime values, and propagate Error. `SUM` and `PRODUCT` return `0` if there
are no numbers; `AVERAGE` returns `#DIV/0!`; `MIN` and `MAX` return `#VALUE!`;
and `MEDIAN`, `PERCENTILE*`, `QUARTILE*`, `LARGE`, and `SMALL` return `#NUM!`
when no numbers are available. `VAR`/`VAR.S` and `STDEV`/`STDEV.S` require at
least 2 numbers (`#DIV/0!` otherwise); `VARP`/`VAR.P` and `STDEVP`/`STDEV.P`
require at least 1 (`#DIV/0!` otherwise). Accumulation that becomes non-finite
returns `#NUM!`.

`COUNT` counts Number values, ignores non-error values of every other type, and
propagates Error. `COUNTA` counts every non-Blank value, including empty Text
and Error; `COUNTBLANK` counts Blank cells without propagating errors.
`SUMPRODUCT` multiplies corresponding elements of equal-shaped ranges (treating
non-numbers as `0` and propagating Error) and sums the products.

`COUNTIF`, `SUMIF`, `AVERAGEIF`, `COUNTIFS`, `SUMIFS`, and `AVERAGEIFS` accept
equal-shaped criteria and target ranges. Criteria support typed equality,
comparison prefixes (`=`, `<>`, `<`, `<=`, `>`, `>=`), and ASCII
case-insensitive wildcards (`*`, `?`, and `~`-escaped literals) evaluated in
bounded time without backtracking blowup.

#### 13.6.2 Logic

Logical coercion keeps Boolean unchanged, treats Blank and numeric zero as
false, and treats every other Number as true. Text, Date, DateTime, and Range in
a scalar position return `#VALUE!`.

`IF(condition, when_true, when_false)` evaluates the condition and exactly one
branch. `IFERROR(value, fallback)` returns `fallback` only when `value`
evaluates to any Error; `IFNA(value, fallback)` catches only `#N/A`; unused
branches are not evaluated. `IFS(cond1, val1, ...)` and
`SWITCH(expr, case1, val1, ...[, default])` evaluate branches lazily and return
`#N/A` if no branch matches. `NOT` accepts exactly one scalar.

`AND`, `OR`, and `XOR` accept one or more scalar or range arguments and traverse
them left-to-right and row-major, applying logical coercion to each value. `AND`
short-circuits on false and `OR` on true; `XOR` evaluates all elements and
returns true when an odd number are true. An error encountered first propagates.

#### 13.6.3 Math and trigonometry

`ABS(value)`, `INT(value)`, `SIGN(value)`, `SQRT(value)`, `SQRTPI(value)`,
`EVEN(value)`, `ODD(value)`, `EXP(value)`, `LN(value)`, `LOG10(value)`,
`SIN`, `COS`, `TAN`, `ASIN`, `ACOS`, `ATAN`, `DEGREES`, `RADIANS`, and
`FACT(n)` accept one numerically coercible scalar (`PI()` takes zero
arguments). `INT` rounds toward negative infinity; `MOD(number, divisor)` uses
`number - divisor * floor(number / divisor)` (`#DIV/0!` on zero divisor);
`QUOTIENT(n, d)` truncates toward zero; `POWER(a, b)` matches `^`; `ATAN2(x, y)`
uses spreadsheet `(x, y)` argument order; `LOG(x[, base])` defaults `base` to
`10`. `CEILING`, `FLOOR`, `MROUND`, `CEILING.MATH`, and `FLOOR.MATH` round to
multiples of significance. `GCD`, `LCM`, `COMBIN`, and `PERMUT` operate on
truncated non-negative integers within exact IEEE 754 integer range.

`ROUND(number, digits)`, `ROUNDUP(number, digits)`, `ROUNDDOWN(number, digits)`,
and `TRUNC(number[, digits])` (`digits` defaulting to `0` for `TRUNC`) use
decimal-digit rounding. `digits` MUST be an integral Number from `-308` through
`308`; otherwise the result is `#NUM!`. Positive digits select decimal places
and negative digits select places to the left of the decimal point. `ROUND`
breaks exact halfway cases away from zero, `ROUNDUP` moves away from zero, and
`ROUNDDOWN`/`TRUNC` move toward zero. These operations start with the exact
binary64 input value and return the nearest representable finite binary64
result; a non-finite intermediate or result is `#NUM!`.

#### 13.6.4 Text

`CONCAT` and `TEXTJOIN(delimiter, ignore_empty, ...)` flatten ranges row-major
and apply the concatenation conversion from section 13.3; `CONCATENATE` joins
scalars. The other text functions take scalar input and use that same
conversion.

`LEFT(text[, count])` and `RIGHT(text[, count])` default `count` to `1`.
`MID(text, start, count)` and `REPLACE(old, start, count, new)` use a one-based
`start`. Counts MUST be non-negative integral Numbers and `start` MUST be a
positive integral Number; violations return `#NUM!`. A position beyond the end
returns empty Text. Positions and `LEN` count Unicode scalar values, not bytes,
UTF-16 code units, or grapheme clusters.

`LOWER`, `UPPER`, and `PROPER` change only ASCII `A` through `Z` or `a` through
`z`; non-ASCII text is unchanged. `TRIM` removes leading and trailing U+0020
SPACE characters and collapses each internal run of U+0020 to one. `CLEAN`
strips ASCII control characters `U+0000` through `U+001F`. `FIND` is
case-sensitive; `SEARCH` is ASCII case-insensitive with `*`/`?`/`~` wildcards.
`SUBSTITUTE`, `EXACT`, `REPT`, `VALUE`, `NUMBERVALUE`, `T`, `CHAR`, and `CODE`
provide deterministic string transformation and explicit-separator numeric
parsing, enforcing text-byte budgets before allocation.

#### 13.6.5 Lookup

`INDEX(array, index)` requires a one-row or one-column range and uses one-based
row-major position. `INDEX(array, row, column)` accepts any finite rectangular
range and uses one-based row and column positions. Indices MUST be positive
integral Numbers; an index outside the range returns `#REF!`, while a wrong
shape or type returns `#VALUE!`. The selected cell's calculated typed value is
returned.

`MATCH(value, array[, match_type])` requires a one-row or one-column range and
scans in its natural order. The omitted `match_type` is `0`; `0` is the only
mode in this profile and any other value returns `#VALUE!`. Matching uses the
equality rules in section 13.3 and returns the one-based position of the first
match. An error encountered before a match propagates. No match returns
`#N/A`.

`VLOOKUP`, `HLOOKUP`, `LOOKUP`, and `XLOOKUP` perform column, row, or vector
lookups (with `XLOOKUP` supporting lazy `if_not_found`, `match_mode` in
`{-1, 0, 1, 2}`, and `search_mode` in `{-2, -1, 1, 2}`). `CHOOSE(index, ...)`
evaluates only the selected branch. `ROWS` and `COLUMNS` return range
dimensions (`1` for non-error scalars).

#### 13.6.6 Pure dates

`DATE(year, month, day)` requires three integral Numbers and constructs a strict
proleptic Gregorian date. Years are `1` through `9999`; month and day MUST form
a valid date and are not normalized across boundaries. This constructor does
not admit authored scalar date year `0000`. Invalid inputs return `#NUM!`.
`DATEVALUE(text)` parses strict ISO `YYYY-MM-DD` dates in `0001` through `9999`.

`YEAR`, `MONTH`, `DAY`, `WEEKDAY`, `WEEKNUM`, and `ISOWEEKNUM` inspect a Date or
DateTime (using civil components in the DateTime's stored offset, never a host
timezone). `DAYS`, `DATEDIF`, `EDATE`, `EOMONTH`, `NETWORKDAYS`, and `WORKDAY`
perform pure calendar arithmetic over proleptic Gregorian dates in years `1`
through `9999`.

#### 13.6.7 Financial

`PMT`, `PV`, `FV`, `NPV`, `IRR`, `NPER`, `RATE`, `SLN`, and `DB` implement
standard deterministic time-value-of-money and depreciation formulas. Iterative
solvers (`IRR`, `RATE`) are strictly step-bounded and return `#NUM!` when they
do not converge.

#### 13.6.8 Inspection

`ISBLANK`, `ISNUMBER`, `ISTEXT`, `ISLOGICAL`, `ISNONTEXT`, `ISERROR`, `ISNA`,
`ISERR`, and `TYPE` inspect one value without propagating an Error. Only the
named type returns true; in particular, empty Text is not Blank. `N(value)`
converts scalars numerically (returning `0` for Text, Blank, Date, and DateTime)
and propagates Errors. `NA()` takes zero arguments and returns `#N/A`.

Volatile, external-I/O, and dynamic-reference functions such as `NOW`, `TODAY`,
`RAND`, `RANDBETWEEN`, `OFFSET`, `INDIRECT`, and `WEBSERVICE` are deliberately
excluded from the core profile so identical source always produces identical
results.

## 14. Formula fills

`@fill` concisely applies a formula over a finite target range:

```text
@fill C2:C100 =A2*B2
@fill costs[Subtotal] =[@Cost]*[@Quantity]
```

- `@fill` is sheet-scoped and MUST follow the block or table that owns its
  target.
- The target MUST resolve to a finite contiguous range or table column.
- The target's entire concrete footprint MUST be contained in exactly one
  preceding block or table footprint on the current sheet. A table-column
  target is owned by that table and denotes only its data cells, never its
  header. A fill MUST NOT straddle, extend beyond, or be contained by more than
  one source footprint.
- Every target cell MUST be blank in its source block.
- For A1 formulas, the formula is interpreted at the target's top-left cell and
  copied using conventional relative and absolute reference adjustment.
- A table formula is evaluated separately in each data row.
- A fill that conflicts with a nonblank source cell is invalid.

The fill directive is part of core formula support because it avoids repeating
the same formula across thousands of CSV records.

## 15. Styles

Styles are reusable workbook-scoped declarations:

```text
@style header bold=true fill="#e8eef7" align=center
@style money number=currency currency="USD" decimals=2 align=right
@style note italic=true text-color="#666666" wrap=true
```

Draft 0.1 style properties are:

| Property | Values |
| --- | --- |
| `bold`, `italic`, `wrap` | Boolean |
| `text-color`, `fill` | `#RRGGBB` or `#RRGGBBAA` string |
| `font-size` | Positive number in points |
| `align` | `left`, `center`, `right`, `general` |
| `valign` | `top`, `middle`, `bottom` |
| `number` | `general`, `integer`, `decimal`, `percent`, `currency`, `date`, `datetime` |
| `decimals` | Integer from 0 through 15 |
| `currency` | Uppercase alpha-3 assignment from the frozen ISO 4217 policy below |

`decimals` is meaningful with `decimal`, `percent`, and `currency`. `currency`
is required when `number=currency`.

For Draft 0.1, a currency string MUST be one of the 307 alpha-3 assignments in
the union of SIX ISO 4217 [List One](https://www.six-group.com/dam/download/financial-information/data-center/iso-currrency/lists/list-one.xml)
and [List Three](https://www.six-group.com/dam/download/financial-information/data-center/iso-currrency/lists/list-three.xml)
published on 2026-01-01. The frozen union includes current, historical or
withdrawn, fund, metal, and special-purpose assignments, including `BGN`,
`XCG`, `ZWG`, `XTS`, and `XXX`. It does not accept unofficial market
conventions such as `CNH`, arbitrary placeholders such as `ZZZ`, or a
non-uppercase spelling. Implementations MUST vendor this fixed set or an
equivalent snapshot; style validation MUST NOT perform a network lookup.

A style is applied within the current sheet:

```text
@apply A1:D1 header
@apply costs[#Headers] header
@apply costs[Cost] money
@apply B2:B10 money note
```

Styles in one `@apply` are merged left-to-right. If multiple `@apply`
directives affect a cell, later directives override earlier directives one
property at a time. An application with no renderer MUST preserve styles even
if it cannot display them.

Conditional formatting, borders, fonts by family, merged cells, and themes are
extensions in 0.1.

## 16. Row and column geometry

The current sheet may define column width and row height:

```text
@column A width=18
@column B:D width=12
@row 1 height=24
@row 2:10 height=18
```

- Column width is measured in approximate `0` character units, consistent with
  common spreadsheet interfaces.
- Row height is measured in points.
- Width and height MUST be positive finite numbers.
- Later declarations override earlier declarations for overlapping rows or
  columns.

Hidden rows, hidden columns, grouping, and automatic-fit state are extensions.

## 17. Extensions

Extensions add declarative semantics without expanding the core grammar.

An optional capability is declared with `@use`:

```text
@use charts@1
```

A capability required to interpret the workbook is declared with `@require`:

```text
@require actuarial_functions@1
```

An extension instance is an opaque block:

```text
@extension charts@1 "revenue"
type=bar
source=summary!A1:B13
@end
```

- Extension IDs use an identifier followed by `@` and a positive major version.
- `@use` and `@require` are permitted only before the first `@sheet` and are
  workbook-scoped. `@extension` is permitted either before the first `@sheet`
  (workbook scope) or within a sheet (that sheet's scope); parsers and editors
  MUST retain that scope.
- A capability base identifier MUST have at most one declaration across
  `@use` and `@require`. Repeating a declaration, declaring multiple major
  versions, or declaring the same capability as both optional and required is
  invalid.
- The quoted instance name is locally meaningful to the extension.
- Within one scope, an `(extension ID, instance name)` pair MUST be unique.
- The payload is every byte after the directive newline through the newline
  before the first physical line equal to `@end`.
- A payload that needs a literal `@end` line MUST encode or escape it according
  to its extension's rules.
- A lossless editor MUST preserve an unknown payload byte-for-byte.
- An unsupported `@use` MAY be skipped with a visible warning.
- An unsupported `@require` MUST prevent calculation or rendering from being
  presented as complete.
- A parser MAY still expose the core workbook model when a required extension
  is unsupported.

### 17.1 Registry resolution and diagnostics

An extension registry is a host-owned, trusted mapping from one **exact**
extension ID (for example, `assertions@1`) to one implementation. An
implementation registered for `assertions@1` does not support `assertions@2`,
and a registry MUST NOT select a "nearest" major version. Registering the same
exact ID more than once is a host configuration error; the host MUST reject the
duplicate rather than making registration order observable.

The following diagnostics make registry resolution observable to people and
tools:

| Code | Severity | Condition |
| --- | --- | --- |
| `MS3101` | error | a declared `@require` capability is unavailable |
| `MS3102` | warning | a declared `@use` capability is unavailable |
| `MS3103` | warning | an `@extension` instance has no declaration for its exact ID |

`MS3103` does not make an otherwise well-formed extension block invalid. The
core MUST retain that block as opaque source data, whether or not another
extension with the same base identifier but a different major is declared.
When a required capability is unavailable, the parser may expose the core
workbook, but `calculation_complete` and `rendering_complete` MUST both be
false. Optional unavailable capabilities do not make either completeness flag
false. Registry diagnostics MUST be deterministic: order them by source span,
then code, and cap any extension-supplied diagnostic list with an explicit
truncation diagnostic rather than silently dropping entries.

Extension support is evaluated against the application's extension registry.
An empty registry supports no extension IDs: every `@use` produces a visible
warning and every `@require` produces an error. Unsupported extension instances
remain syntactically valid opaque data and MUST be retained; their presence does
not change the warning/error behavior of the corresponding capability
declaration.

Workbooks do not contain plugin URLs or executable plugin code. They MUST NOT
cause an application to install, download, or run a plugin automatically.

### 17.2 Implementation plugin surface

A runtime MAY expose hooks equivalent to:

```text
registerExtensionParser(id, parser)
registerFormulaFunctions(namespace, functions)
registerRenderer(id, renderer)
registerConverter(id, converter)
```

The API names and host language are not normative. The security boundary is:
the user or host application installs implementation code; the workbook only
contains declarative content referring to it.

An extension implementation is trusted static or link-time host code in Draft
0.1. Dynamic loading, workbook-selected paths, network fetches, subprocesses,
and automatic installation are outside the extension model. A host passes an
extension parser only its opaque payload and a read-only workbook view; any
extension result, including diagnostics, is bounded by host-configured limits.

### 17.3 `assertions@1` demonstration extension

`assertions@1` is the reference demonstration of a declarative extension. Its
payload is UTF-8 text containing zero or more physical lines in this grammar:

```text
assert <target> <operator> <literal>
```

`assert` is lowercase. Exactly one ASCII space separates the four tokens. A
`target` is one concrete A1 cell, not a range. In a sheet-scoped instance it
is an unqualified coordinate such as `B2`; in a workbook-scoped instance it
MUST be an explicitly qualified core reference such as `inputs!B2`.
`operator` is exactly one of `=`, `!=`, `<`, `<=`, `>`, or `>=`. A `literal`
uses the scalar spelling in section 11, except that a textual literal is a JSON
string and `blank` denotes a blank cell. Formula literals are forbidden. Empty
payloads and lines beginning with `#` are permitted; every other nonempty line
is invalid. A malformed line produces `MS3202`, a failed comparison produces
`MS3201`, and a configured payload, line, target, range-area, or diagnostic
limit produces `MS3203`; the latter must stop that extension instance before
unbounded work occurs.

Assertions run after core calculation and only observe a typed calculated or
authored scalar. `=` and `!=` compare kind and value exactly; ordered operators
require two finite numbers, two dates, or two offset datetimes. A type mismatch
is a failed assertion, not a coercion. Assertions do not modify a workbook,
register functions, access external state, or affect source serialization.

## 18. Canonical serialization

Canonical serialization exists to make generated files reproducible and Git
diffs stable. It is an explicit operation; editors SHOULD preserve local source
spelling during ordinary edits.

Canonical output MUST preserve the source form. A bare CSV document remains
bare CSV: it serializes only its records, uses the scalar and formula rules
below, applies minimal CSV quoting, and uses LF. It terminates the final CSV
record with exactly one newline; immediately preceding newlines that represent
trailing blank records MUST remain. Aligned-grid and Markdown-table documents
likewise retain their source form and follow sections 5.2 and 5.3. An implicit
document does not gain a version header, sheet declaration, block declaration,
or `@end` terminator.

Canonical output for an extended document MUST:

1. Use UTF-8 without a byte-order mark.
2. Use LF line endings outside opaque extension payload bytes, and one final
   newline.
3. Write the normalized version header first.
4. Use one blank line between top-level declarations and sheet sections.
5. Use lowercase directive names and identifiers.
6. Use uppercase A1 column letters.
7. Use JSON escaping for directive strings.
8. Use canonical scalar spellings and minimal required CSV quoting.
9. Preserve authored directive order, property order, comments in their
   attached positions, sheet order, block order, table row order, and style
   application order.
10. Preserve explicitly authored `@book` properties, including properties set
    to their Draft 0.1 defaults, and do not synthesize properties that were
    omitted from the source.
11. Normalize directive whitespace and values. Implementations limited to
    Milestone 1 MAY preserve formula-body spelling; a Milestone 2 canonicalizer
    MUST use the formula rules below.
12. Normalize isolated CRLF line endings to LF in opaque extension payloads
    while preserving all other payload bytes. A CRLF is isolated when its
    carriage return is not itself immediately preceded, within the payload,
    by a carriage return.
13. Exclude save times, generator versions, random IDs, and other volatile
    metadata unless explicitly authored as extension data.

Item 12 is scoped to isolated CRLF because normalizing a CRLF that follows a
carriage return would leave that carriage return against the new LF, and a
second canonicalization would read the pair as a line ending and delete a
payload byte the item promises to preserve. Leaving the run whole is what
makes canonical output idempotent for every payload, and it is the one place
canonical output may retain a CRLF.

For `portable-a1@1`, canonical formula output MUST be produced from the parsed
AST and MUST:

- begin with exactly one `=` and contain no insignificant whitespace;
- use uppercase function names, Boolean literals, and A1 column letters while
  retaining lowercase stable sheet, name, and table identifiers;
- retain authored `$` markers and emit decimal row numbers without leading
  zeroes;
- use the shortest finite decimal spelling that round-trips to the formula's
  binary64 Number value, and use the canonical core error tokens;
- delimit text with `"`, encode an embedded `"` as `""`, and preserve every
  other text scalar exactly;
- emit structured selectors with exact `#Headers`, `#Data`, and `@` spelling,
  preserve header content exactly, and encode `]` within a header as `]]`;
- separate function arguments with `,` and emit binary and unary operators
  without surrounding whitespace; and
- remove redundant parentheses while retaining every parenthesis required to
  preserve the AST under the precedence and associativity rules in section
  13.3. In particular, it MUST preserve distinctions such as `-(2^2)` versus
  `(-2)^2`, right-associative exponentiation, and the operand order of
  non-associative operators.

Canonicalizing a formula MUST NOT resolve names, expand ranges, materialize a
fill, or otherwise replace authored reference syntax with calculated targets.

A canonicalizer MUST NOT reorder directives, properties, table rows, sheets,
style applications, comments, or other constructs for which order or placement
has meaning. A lossless no-op open-save cycle is not canonical serialization
and MUST preserve opaque extension payload bytes, including their original line
endings, exactly.

## 19. Lossless editing and source maps

A conforming editor maintains both a semantic workbook model and source
locations.

At minimum, source mappings SHOULD identify:

- each directive;
- every CSV field;
- each formula token stream;
- each comment and blank-line region; and
- each opaque extension payload.

When a user changes one cell, the editor SHOULD replace only that field and any
CSV quoting required for its record. It SHOULD NOT regenerate unaffected blocks
or reorder declarations.

Unknown optional extensions and comments MUST survive a lossless open-save
cycle. A tool that cannot meet this requirement MUST identify itself as a
canonicalizing or lossy writer before overwriting the source.

Structural spreadsheet actions require source-aware behavior:

- inserting rows into a table changes that table body;
- moving a block changes its anchor rather than manufacturing empty cells;
- renaming a sheet label does not rewrite formulas;
- changing a sheet identifier rewrites every identifier reference atomically;
- inserting cells adjusts A1 references according to spreadsheet semantics;
  and
- a named range is updated at its declaration rather than expanded in formulas.

### 19.1 Transactional edit contract

An edit-capable implementation applies an explicit transaction to a parsed,
valid source document. A transaction MUST either commit all of its semantic
operations and source patches or commit none of them. It MUST NOT return a
partly applied workbook after a failed validation, failed precondition, or
resource-limit diagnostic.

A committed edit result MUST contain:

- the semantic operations that were applied;
- a patch plan of byte ranges in the original source;
- the resulting semantic workbook and diagnostics; and
- an inverse transaction suitable for undo.

Each patch is a half-open UTF-8 byte range `[start, end)` plus replacement
bytes. Patch ranges MUST be sorted by increasing `start`, MUST NOT overlap,
and are interpreted against the same original source snapshot. Insertions have
`start = end`. Applying the complete plan in descending range order produces
the result without invalidating a later offset. A no-op transaction MUST return
an empty patch plan.

An editor MUST preserve all bytes outside its patch plan. In particular, an
edit that does not target an opaque extension MUST preserve its payload,
including original line endings, byte-for-byte. A lossless edit MUST NOT use
canonical serialization as an implementation shortcut.

#### 19.1.1 Authored-cell replacement and table append

`SetCell(sheet, coordinate, value)` is defined only for an existing authored
CSV field. It replaces that one field token, including only the quoting needed
for the replacement value under section 9.1. The operation MUST preserve the
rest of the CSV record, surrounding source spelling, and every unrelated
block. An authored blank field is an existing field and may be replaced.

`SetCell` MUST refuse an absent coordinate, a coordinate represented only by an
`@fill` virtual cell, and a coordinate whose containing CSV field cannot be
uniquely identified. It MUST NOT materialize a new block, split or grow an
unnamed block, or replace a formula merely because its calculated display value
was selected. Setting a formula replaces the authored formula field text; it
does not canonicalize adjacent formulas or resolve the formula to a value.

`AppendTableRow(table, fields)` appends exactly one CSV record to an existing
table. `fields` MUST have the table's header width, and each field is encoded
using section 9.1. The record MUST be inserted immediately before that table's
own physical `@end`, using the table body's line-ending convention when one is
available. The operation MUST NOT append to an unnamed block, another table,
or after a sheet boundary.

#### 19.1.2 Stable identifiers, labels, and references

`RenameSheetLabel(sheet, label)` changes only the quoted label in that sheet's
`@sheet` declaration. Labels are presentation text; this operation MUST NOT
rewrite formulas, names, comments, strings, or extension payloads.

`RenameSheetId(old, new)` and `RenameNameId(old, new)` are atomic identifier
transactions. `new` MUST be valid and unused in its namespace. In addition to
the declaration, the editor MUST rewrite every resolved core reference token
whose semantic target is the renamed sheet or name, including formula fields,
`@fill` formulas, and `@name` definitions where applicable. It MUST NOT rewrite
text literals, comments, labels, opaque extension payloads, or an unrelated
identifier that merely has the same byte spelling. A transaction that cannot
locate every required core reference MUST fail without patches rather than
leave stale references.

Changing a named-range target is a declaration edit. It MUST update the named
range definition and MUST NOT expand the name into every formula use.

#### 19.1.3 Block movement and reference policy

`MoveBlock(sheet, source_footprint, destination_anchor)` is defined only when
`source_footprint` exactly matches one declared `@block` or `@table` footprint.
Moving a subset of a block or table, a range crossing two footprints, an absent
range, or a destination that overlaps another footprint MUST be refused. The
source patch changes the owning block or table anchor; it MUST NOT manufacture
blank cells or rewrite its CSV body.

Moving a complete footprint preserves dependency identity as follows:

1. Every A1 reference endpoint that denotes a cell in the moved footprint is
   rewritten to the corresponding destination coordinate, regardless of `$`
   markers. This applies to references outside and inside the moved footprint.
2. For an A1 endpoint outside the moved footprint but written in a formula that
   itself moves with the footprint, the row and column displacement is applied
   only to relative endpoint components. `$` fixes the corresponding component.
3. A range endpoint is handled independently under rules 1 and 2. The editor
   MUST preserve range ordering; if a rewrite would invert an endpoint order or
   produce an invalid coordinate, the move MUST fail atomically.

The same policy applies to direct A1 targets in named-range definitions. Table
and sheet identifiers remain stable when a block moves and therefore do not
need textual rewriting. Draft 0.1 intentionally does not define insertion or
deletion of arbitrary rows, columns, or partial cells; implementations MUST
report those requests as unsupported rather than infer broader spreadsheet
semantics from `MoveBlock`.

#### 19.1.4 Styles

`ApplyStyle(sheet, target, style)` refers to an existing workbook-scoped style
identifier and creates one focused `@apply target style` directive in the
target sheet. It MUST NOT mutate or widen an existing application, because that
could restyle cells outside the requested target. The new directive is placed
after the last authored `@apply` in that sheet, or after the last sheet item if
the sheet has none, preserving nearby line-ending and indentation conventions.

An editor MAY offer `DefineStyle` as a separate transaction. It MUST either
reuse an existing style with exactly the requested declared properties or add a
new valid, unused style declaration before the first sheet. It MUST NOT modify
an existing named style to satisfy a one-range formatting request. Styles are
compared by their declared core property map; order and whitespace are not a
reason to duplicate a style.

#### 19.1.5 Undo, redo, external changes, and rebasing

The inverse returned for a committed transaction MUST restore the immediately
previous semantic source state when its post-transaction preconditions still
hold. Redo reapplies the original transaction only when its pre-transaction
preconditions hold. Undo and redo are transactions and therefore use the same
atomic validation and patch-plan rules as a new edit.

Before applying a patch plan, an editor MUST compare a source fingerprint and
the expected bytes of every affected span with the current file. If either no
longer matches, it MUST reparse the current source before doing anything else.
It MAY rebase the semantic transaction only when every targeted stable object
still resolves uniquely, all operation-specific preconditions hold, and a new
validated patch plan can be calculated from the current source. Otherwise it
MUST return a conflict diagnostic and no patches. It MUST NOT overwrite an
externally changed file with a stale full-document snapshot.

Operation preconditions that capture authored scalars MUST compare them by
exact typed value. DateTime comparison follows section 13.3 and includes the
stored UTC offset; number comparison is by binary64 representation, so `-0`
and `0`, which section 11.1 gives distinct canonical spellings, are distinct
captured values. An external respelling that changes only the offset of a
captured instant, or exchanges `-0` and `0` in a captured cell, therefore
changed that precondition and MUST produce a conflict rather than a rebase. A
respelling that preserves the exact typed value, such as `1` rewritten as
`1.00`, MUST NOT.

### 19.2 Semantic diff and equivalence

`semantic_diff(left, right)` compares parsed semantic projections and reports
added, removed, and changed core objects by stable sheet, table, name, style,
and coordinate identities. It MUST report a parse or validation failure for an
input that cannot produce a complete semantic projection.

Two valid documents are core-semantically equivalent when they have the same
workbook settings; ordered sheets with the same identifiers and labels; the
same authored cells, table definitions, fills, names, styles, geometry, and
resolved style effects; and formulas with equivalent `portable-a1@1` ASTs.
Comments, blank lines, directive whitespace, CSV quoting choices, source line
endings, and equivalent formula spelling do not make documents semantically
different. Sheet order, table row order, formula versus scalar kind, authored
blank versus absence, and style precedence do make them different.

Opaque extensions are not interpreted by the core. A semantic diff MUST still
report a changed extension declaration, scope, placement, or payload bytes as
an opaque-extension change; it MUST NOT claim the documents are fully
equivalent when those bytes differ. The diff output SHOULD include a concise
human explanation and stable structured object identifiers suitable for tools.

## 20. Conformance

### 20.1 Core parser

A conforming core parser MUST:

- select bare CSV, aligned-grid, Markdown-table, or extended source form from
  content rather than filename;
- accept every rectangular bare CSV document as the implicit `sheet1` workbook
  defined in section 5.1;
- accept every rectangular aligned-grid document as that same implicit
  workbook, following section 5.2;
- accept every rectangular Markdown-table document as that same implicit
  workbook, following section 5.3;
- accept every valid 0.1 core document;
- reject invalid core syntax with a line and column or byte range;
- build the workbook, sheets, sparse blocks, tables, values, names, formulas,
  styles, and extension declarations;
- detect duplicate identifiers, overlaps, invalid targets, and unresolved
  references; and
- retain opaque extension payloads.

### 20.2 Calculator

A conforming `portable-a1@1` calculator MUST:

- implement the formula grammar and required function surface;
- produce the defined errors rather than host-language exceptions;
- detect circular references; and
- pass the formula profile's conformance corpus once that corpus is published.

### 20.3 Renderer

A conforming renderer MUST:

- preserve sheet order and cell coordinates;
- display core scalar and calculated values;
- apply core styles, row heights, and column widths materially as specified;
- distinguish blanks from empty strings; and
- visibly report unsupported required extensions.

Pixel-identical output is not required.

### 20.4 Browser session and GUI

An implementation that claims browser-session conformance MUST expose the
workbook through a revisioned session. It MAY choose its own programming
language, UI framework, and public method names, but it MUST provide the
following observable capabilities as bounded, batched operations:

- workbook metadata, including sheets in source order, stable sheet IDs,
  labels, names, and diagnostics;
- a visible-region projection for one bounded rectangular coordinate range;
- calculation for a bounded set of targets or regions; and
- source-aware semantic edits that return the resulting revision, diagnostics,
  and the lossless patch plan described in section 19.1.

The public binding MUST provide generated TypeScript declarations for those
operations and their data records. The declarations MUST represent identifiers,
coordinates, source byte spans, diagnostic codes, values, and optional values
without requiring a JavaScript consumer to know a Rust layout or pointer.

#### 20.4.1 Sparse visible regions

A general browser binding MAY permit callers to select response layers. The
reference `marksheet-worker@1` profile instead accepts a sheet ID and an
inclusive, finite row-and-column rectangle at the session revision, and always
returns the complete standard projection: authored values, virtual fills,
calculated values, resolved presentation, effective geometry, source links,
and diagnostics. The response MUST identify the revision and sheet it
represents. It MUST return only sparse authored cells, virtual fill cells,
calculated results, and style or geometry intervals that intersect the
requested rectangle. It MUST NOT enumerate coordinates absent from both source
and fills merely to describe a blank grid.

An authored blank field is a returned authored cell whose value is Blank; it is
not interchangeable with an absent coordinate. A virtual cell MUST identify
its destination coordinate and its owning `@fill` directive, and MUST NOT
pretend to have an authored CSV-field source span. A response MAY return
compact rectangles or runs for styles and geometry, but their intersection with
the requested rectangle MUST have exactly the same presentation effect as the
underlying directives.

Visible-region work MUST be bounded by the request limits and the sparse items
that intersect it, not by the greatest used row or column of the sheet. A
renderer MAY create default visual rows and columns for the viewport and a
finite overscan margin, but it MUST NOT allocate a matrix covering the sheet
extent. A request exceeding a configured viewport limit MUST fail with a
diagnostic or explicit limit result before such an allocation is attempted.

For each returned cell, a browser session MUST keep these concepts distinct:

1. the authored scalar, Blank, or formula source, when an authored field
   exists;
2. the virtual formula origin, when a fill supplies the cell;
3. the calculated typed value and error state, when calculation was requested;
   and
4. the resolved presentation style and effective row/column geometry.

The resolved style is computed by merging styles within one `@apply`
left-to-right and then applying later overlapping `@apply` directives one
property at a time, as required by section 15. Effective column width and row
height are resolved independently, with later overlapping declarations taking
precedence as required by section 16. An unspecified property or geometry value
MUST remain distinguishable from a renderer's visual default.

Calculated values are display data, not editable source. Editing a formula
cell MUST target its authored formula field; editing a fill-only virtual cell
MUST be refused under the same rule as `SetCell` in section 19.1.1. Number
formatting MAY be a renderer concern, but it MUST NOT replace the typed
calculated value exposed to clients.

#### 20.4.2 Source links, navigation, and edits

Every authored cell and formula reported by a session MUST carry a source link
to its CSV field and, when available, its formula-token span. Every virtual
cell MUST link to the relevant fill directive and destination coordinate.
Every diagnostic shown by the browser MUST retain its primary source span and
related source or cell locations supplied by the core. Selecting a cell,
formula-bar value, name, or diagnostic MUST be able to navigate to the linked
source span when one exists.

Sheet tabs MUST follow workbook source order. A name box MUST resolve an
entered coordinate, finite range, or declared name using the active workbook
revision and report an invalid or ambiguous target without changing selection.
A formula bar MUST show the authored formula source, including its leading
`=`, rather than a calculated replacement. A synchronized source view is
optional, but when present it MUST display the exact session source bytes and
must update only through a reparse or a committed source patch; it MUST NOT
silently canonicalize unrelated source.

Basic style and geometry controls MUST use the same source-aware transaction
boundary as cell and name edits. A successful GUI edit therefore yields a
focused patch plan and a new revision; a failed edit leaves both the visible
session state and source bytes unchanged.

#### 20.4.3 Worker protocol, revisions, and cancellation

Browser implementations MUST run parsing and calculation away from the UI
thread. Worker messages MUST carry a versioned protocol identifier, a client
request ID, and the revision against which the request was made. Replies MUST
echo enough of that identity for a client to discard stale results. A protocol
identifier of `marksheet-worker@1` is reserved for the reference browser
binding.

A source replacement or committed edit creates a new revision. A cancelled,
superseded, or stale parse/calculation request MUST NOT replace the active
workbook, calculation results, diagnostics, source links, or selection state.
Cancellation is best-effort for CPU work, but its observable result MUST be
either an explicit cancellation reply or a reply that the client can prove is
stale from its request ID and revision. A failed parse MAY return recovered
diagnostics, but it MUST NOT be represented as a valid editable workbook.

#### 20.4.4 Local-file external-change protection

When a browser session opens a local file, it MUST retain the exact source
bytes and fingerprint on which its revision is based. Before writing, it MUST
compare the current file bytes with that base snapshot. If they differ, it MUST
reparse the current file before any write and MAY rebase the pending semantic
transaction only under the conditions in section 19.1.5. Otherwise it MUST
report a conflict, perform no write, and make the external change visible to
the user. It MUST NOT overwrite an externally changed file with an in-memory
full-document snapshot.

A successful local save writes only the source produced by the validated patch
plan or an explicit user-requested canonicalization. A no-op save MUST NOT
write a replacement document merely because it was opened in the browser.

### 20.5 Lossless editor

A conforming lossless editor MUST satisfy the preservation requirements in
[Lossless editing and source maps](#19-lossless-editing-and-source-maps).
An editor that implements transactions MUST additionally satisfy section 19.1;
an implementation that exposes semantic diff MUST apply section 19.2.

### 20.6 Converter

A converter MUST emit a `marksheet-conversion@1` report. The report contains
the source and destination format identifiers and versions, a deterministic
ordered list of feature outcomes, diagnostics, and a top-level `fidelity` of
`lossless`, `lossy`, or `unsupported`. Every feature outcome has a stable
feature ID, an outcome (`exact`, `approximated`, `omitted`, or `unsupported`),
and an optional cell, range, table, sheet, or source location. Formula
outcomes additionally state whether the formula was preserved, translated, or
replaced. Unknown target content encountered during import is an omission or
unsupported outcome; it MUST NOT disappear without a report entry.

`lossless` is permitted only when every feature outcome is `exact` and there
are no warning or error diagnostics. Any approximation or omission requires
`lossy`; any failed required conversion capability or resource limit requires
`unsupported`. A converter MUST NOT write a successful destination artifact
when fidelity is `unsupported`. Reports are ordered by source location, then
feature ID, then outcome, so equal inputs and options produce byte-equivalent
JSON reports.

The format descriptors for the two implicit visual destinations are
`{"format":"marksheet","version":"aligned-grid@0.1"}` and
`{"format":"marksheet","version":"markdown-table@0.1"}`. A converter from
semantic Marksheet IR to either destination MUST select one finite rectangle:
exactly one named table, or one sheet plus an explicit range. A CLI MAY infer
the complete implicit A1 block when the admitted source is bare CSV,
aligned-grid, or Markdown-table; it MUST NOT infer a used range from an
extended workbook.

Both visual targets require at least two columns so their content signatures
remain unambiguous. The selected upper-left cell becomes A1, absent cells
inside the rectangle become authored blanks, and fill-derived cells become
individual formulas. A report MUST disclose selection relocation, fill
materialization, holes, source content outside the selection, and omitted
workbook structure or presentation. It MAY report the latter as one grouped
`workbook_features_outside_selection` outcome. Fidelity is lossless only when
the source semantic model is already equivalent to the destination's implicit
single `sheet1` / `"Sheet 1"` A1 block.

For a selected CSV or visual-table export, every retained formula reference
MUST be a cell or finite A1 range wholly inside the selected rectangle on the
selected sheet. An explicit qualifier for that same sheet is permitted; a
cross-sheet reference, workbook name, or structured table reference MUST
refuse the export rather than become dangling target content. A fill-derived
formula is first materialized at its source coordinate. The selected rectangle
and all retained formulas are then relocated to the implicit A1 grid, and an
explicit selected-sheet qualifier becomes `sheet1`. The report records a
formula whose spelling changes through this relocation as translated.

Aligned-grid export uses the canonical transport rules in section 5.2.
Markdown-table export uses compact borders and an unaligned `---` delimiter
row. It MUST refuse a value with a physical LF or CR, significant edge ASCII
space or tab, or a header spelling that would expose a whitespace-qualified
U+2502 and select aligned-grid instead. Every generated visual artifact MUST
be admitted again as its requested source form before it is written.

The initial XLSX profile supports workbook sheet order and labels, scalar
cells, portable-profile formulas that map exactly, rectangular tables and
headers, named ranges, Draft 0.1 core styles, and row/column geometry. It
explicitly reports macros, external links, pivots, charts, unsupported formula
functions, conditional formatting, merged cells, themes, borders, font-family
choices, rich text and phonetic annotations, data validation, hidden/grouped
dimensions, and other advanced formatting. Importers MUST also report any
unsupported OOXML part instead of assuming it is harmless.

Every parsed OPC relationship part MUST have exactly one `Relationships` root
in the OPC relationships namespace, with only direct `Relationship` children
in that same namespace. A `Relationship` MAY use either an empty element or
matching start/end tags. Wrappers, nested relationships, an absent or wrong
root, and meaningful character data are invalid-package errors rather than a
source of relationship metadata. This structural admission is independent of
feature support: a structurally direct relationship on an unconsumed part
remains eligible for the profile's ordinary treatment of incomplete or
unsupported metadata.

Before resolving workbook sheet relationships, an XLSX importer MUST reject a
`sheet` with a missing, malformed, zero, or duplicate `sheetId`, or a duplicate
sheet relationship ID. A `sheetId` is a nonzero OOXML unsigned integer and both
it and the relationship ID are workbook-wide identities; these are
invalid-package errors at the workbook part rather than lossy conversions.

An XLSX worksheet part MUST have exactly one outer `worksheet` element and
exactly one direct `sheetData` child. Rows are direct `sheetData` children and
cells are direct row children; likewise, `col` is a direct `cols` child and
`tablePart` is a direct `tableParts` child. A semantic element below an
unrelated wrapper, or any missing, duplicate, or nested `sheetData`, is an
invalid-package error rather than a source of cells, geometry, or table
relationships. Unsupported direct children of `worksheet` remain reportable
conversion loss. Markup-compatibility preprocessing occurs before this check,
so a valid `mc:ProcessContent` wrapper does not manufacture invalid nesting.

The `ht` and `width` attributes on explicit OOXML row and column declarations
are XML Schema doubles, but Draft 0.1 geometry is strictly positive. An XLSX
importer MUST accept a finite zero, including negative zero, without emitting a
Marksheet geometry declaration and MUST report `zero_row_height` or
`zero_column_width` loss as appropriate. This loss is independent of the
existing report for `hidden`, `bestFit`, or other dimension metadata, and zero
has the same treatment when that metadata is absent. On declarations carrying
an explicit `ht` or `width`, negative or non-finite dimensions and invalid row
or column bounds remain rejected package content; bounds MUST be validated
before the zero is omitted. Worksheet-level geometry defaults, including
zero-height state, MUST be reported as unsupported and MUST NOT be expanded
into individual geometry declarations.

An OOXML table `ref` includes its totals rows, but a Marksheet table contains
only one header row and its data body. The XLSX importer MUST parse
`headerRowCount` and `totalsRowCount` as unsigned integers using their OOXML
defaults of `1` and `0`, and MUST reject malformed values or a range whose row
count is smaller than their sum. Before translating formulas or materializing
tables, the importer MUST reject a package with duplicate worksheet
`tablePart` relationship IDs, a table target resolved by more than one
`tablePart` relationship, or overlapping full table `ref` rectangles on one
worksheet. These are invalid-package errors at the relevant worksheet
relationship or table part, not lossy table conversions. A non-`1` header count
cannot be represented
as a Marksheet table: the importer MUST retain its worksheet cells as ordinary
blocks, omit that table structure, and report the header configuration. A
current-row structured formula whose table context is lost by this degradation
MUST have each resolvable affected reference translated to its same-row A1 cell
with reported formula translation; it MUST NOT retain a live current-row
reference outside a table data row. For an
otherwise importable table, a nonzero totals count is authoritative even when
`totalsRowShown` is false: the importer MUST remove that many bottom rows from
the destination table, leave their cells and styles as ordinary sheet content,
and report one `table_totals` omission for the dynamic totals configuration it
cannot preserve. Calculated-column fills, structured `[#Data]` references, and
table-footprint ownership then cover only the reduced header-and-data range.
If a portable formula in an excluded totals cell contains a current-row
structured selector, the importer MUST translate each such reference to typed
`#VALUE!` and report the formula translation: retaining the selector would
remove its totals-row context and turn it into an invalid Marksheet current-row
reference. The surrounding expression MUST remain live so error handling and
unreached branches retain their Excel semantics. This translation MUST NOT
erase independent loss evidence for a shared, array, or data-table formula
mode flattened during the same cell's import.

More generally, parsing a portable XLSX formula body does not by itself make a
current-row selector valid in the destination workbook. After retained table
topology and final identifiers are known, an importer MUST retain a
`[@Header]` or `table[@Header]` selector only in a retained table data-row
formula or a calculated-column fill for that same table, and only when `Header`
is an exact retained header. The XLSX importer materializes calculated columns
only as table-column fills; if that mapping ever gains coordinate fills, it
MUST derive their owning table-data context before retaining a current-row
selector. A selector in a block, table header, wrong table, or missing header
MUST have only that AST node translated to typed `#REF!`; its surrounding
portable expression remains live and an XLSX cache remains nonauthoritative.
The report MUST mark this as a lossy `portable_formulas` translation, retract
any superseded exact formula claim, and preserve independent formula-mode loss
evidence.

XLSX and Marksheet use different structured-selector escape grammars. In an
XLSX selector, an apostrophe escapes literal `'`, `[`, `]`, `#`, and `@` in a
column header; in Marksheet only a closing bracket is doubled. An XLSX importer
MUST decode a complete XLSX selector to its typed column, region, or
current-row meaning before rendering portable source. In particular,
`sales['#Items]` is the column named `#Items`, not text beginning with an
apostrophe, while unescaped `sales[#Data]` and `sales[#Headers]` remain
regions. The empty selector `sales[]` means `sales[#Data]`; the representable
nested spellings `sales[[Header]]`, `[@[Header]]`,
`sales[[#Data],[Header]]`, and `sales[[#This Row],[Header]]` lower to the same
typed simple column or current-row selectors. A multi-item selector without a
portable equivalent, malformed apostrophe escaping, or an escaped column whose
Marksheet spelling would be retyped as a region (`#Data` or `#Headers`) or a
current-row selector (a leading `@`) MUST use the existing unsupported-formula
cache/replacement path with formula-loss evidence; it MUST NOT silently change
the selector kind or report an exact formula translation. Typed table-column
defined-name targets remain eligible because they retain their column kind
outside portable formula text.

ASCII readability spaces immediately inside an XLSX selector bracket level are
syntax, not header data: for example, `sales[ Amount ]` and
`sales[[#Data], [ Amount ]]` select `Amount`. Export still rejects a typed
header that begins or ends with ASCII space because Excel cannot emit that as a
literal simple-column header.

Where an XLSX table header is resolvable, lookup MUST prefer an exact spelling
and otherwise use the unique Unicode-lowercased declared header, retaining
that declaration spelling in portable formulas and table-column name targets.
If canonicalizing a portable column would retype it as `#Data`, `#Headers`, or
a current-row selector, that formula node MUST instead become typed `#REF!`;
a typed table-column name target remains eligible. An ambiguous folded
inventory is not a valid resolution.

An XLSX writer MUST render typed column headers with XLSX apostrophe escapes
in formula cells, calculated-column bodies, fills, and table-column defined
names. It MUST preserve unescaped `#Data` and `#Headers` only for typed
regions. A source table-column reference whose header is empty or begins or
ends with an ASCII space MUST be rejected for XLSX export rather than emitted
as an invalid simple selector. The converter MUST apply its formula-string
resource limit after spelling translation as well as before it; a post-
translation overflow is a resource-limit error, not an unsupported-formula
cache fallback.

In an XLSX calculated column, a plain `[Header]` or `table[Header]` selector
can take Excel implicit-intersection semantics that differ from Marksheet's
table-range semantics. An importer MUST retain explicit current-row `@`
selectors when otherwise eligible, but MUST NOT present a calculated-column
formula containing a plain table-column selector as an exact Marksheet fill.
It MUST omit that fill and translate affected retained body selector nodes to
`#REF!` with formula-loss evidence, preserving enclosing portable expressions.
Only body cells that carried an XLSX formula record may be reconstructed from
the declaration; scalar-only table cells remain scalar. Any reconstructed
formula uses the original body's relative-A1 position, and counts against the
same configured formula resource budget as the source formula record.

An explicit `totalsRowShown=false` with a zero count is inert and MUST NOT by
itself make conversion lossy.

Writers in common use spell an empty table `autoFilter` over either the full
source `ref` or the header-and-data range that excludes totals rows. The XLSX
profile accepts either spelling as range-consistent because Marksheet does not
retain empty filter UI configuration and both identify the same imported data
columns. A different filter range remains an explicit `table_filter_range`
omission, and actual filtering or sorting content remains a
`table_filters_and_sorting` omission.

An OOXML pattern fill maps to the Draft 0.1 flat `fill` property only when its
`patternType` is `solid` and its foreground is a supported direct RGB color.
`none` or an omitted `patternType` means no fill even when an inert foreground
color is present. Other pattern types MUST NOT be flattened to their foreground
color. The conventional reserved `gray125` entry in the fill table has no
conversion effect while unused; a cell format that references it MUST omit the
destination fill and report `xlsx_style_pattern_fill` loss at that cell format.

For an XLSX formula record, absent `t` and `t="normal"` are the same ordinary
mode. The only other recognized mode values are `shared`, `array`, and
`dataTable`; any other `t` is a malformed package. The `ca` recalculation flag
on any recognized mode, and the array-only `aca` flag, are valid Boolean
metadata but have no retained effect because Marksheet recalculates formulas.
Mode-specific storage attributes — `si` on shared formulas; `ref` on shared,
array, and data-table formulas; and the data-table evaluation attributes
`dt2D`, `dtr`, `r1`, `r2`, `del1`, and `del2` — are recognized only under
their own mode, where formula-level conversion outcomes carry their fidelity
instead of generic attribute losses; on any other mode they remain
unsupported-worksheet-attribute losses. `xml:space` is valid only as `default`
or `preserve` and does not alter the importer's verbatim formula-text
treatment. The `bx` assign-value-to-name
attribute is not neutral metadata: its side effect is not modeled and remains
an explicit unsupported-worksheet-attribute loss rather than an exact formula
claim.

That `xml:space` rule is XML's, not the formula record's, so it binds every
element an importer accepts the attribute on: an inline or shared-string `<t>`
text run MUST accept only `default` or `preserve`, and neither value alters the
importer's verbatim text treatment. An unqualified `space` attribute is a
different, foreign attribute wherever it appears — it is never interchangeable
with `xml:space` — and remains an unsupported-attribute loss rather than an
accepted whitespace declaration.

Calculators never rely on XLSX formula caches: a Marksheet formula has no
authoritative cached result. During XLSX import only, an importer MAY materialize
an explicitly present direct formula-cell `<v>` cache as a typed scalar snapshot
when an ordinary formula body, an identified shared-formula group master body,
or a strict single-cell `t="array"` master cannot be parsed or is outside
`portable-a1@1`. An identified shared master has `t="shared"` and a valid
`si` group index. A strict array master has a finite A1 `ref` entirely inside
the XLSX grid and its cell coordinate is exactly the range start. A compatible
single-cell array formula remains a formula. A recovered shared master is not a
source for its group: its followers retain only their own direct cached
snapshots and each replacement remains separately reported. A missing or
malformed shared `si` does not authorize shared-master snapshot recovery.

A strict multi-cell array master with a direct explicit cache MUST instead
materialize that master cache as a typed scalar and retain the existing follower
scalar cells; the importer MUST NOT create live formula, spill, or array-group
semantics. It MUST record one lossy `portable_formulas` replacement at the
array range, even when the master body is portable. An absent cache, a nested
non-direct `<v>`, a missing, malformed, out-of-grid, or non-master `ref` does
not authorize this recovery and retains ordinary formula handling.

An OOXML `t="dataTable"` formula is an Excel what-if result grid, not a normal
formula body: its `r1`/`r2` inputs are repeatedly substituted across the
declared result range. The importer MUST NOT make its lexical `<f>` text live,
including when that text happens to parse as `portable-a1@1`. An explicitly
present direct `<v>` on such a record, including an empty `<v></v>`, MAY be
materialized as a typed scalar snapshot using the normal scalar and
date/format-coercion rules. An absent or nested non-direct `<v>` instead
becomes the normal `#NAME?` formula replacement. A finite in-grid `ref` whose
start is the formula cell identifies a strict data-table master and is used
only to locate one lossy `portable_formulas` replacement at that range;
missing, malformed, out-of-grid, or non-master `ref` values locate that
replacement at the formula cell. The importer MUST NOT infer a data-table
group, spill, `@fill`, dependency, or input-cell semantics from `ref`, `r1`,
`r2`, `dt2D`, `dtr`, `del1`, `del2`, or `ca`. Stored scalar follower cells
remain ordinary scalar cells. Re-export writes retained scalar values normally
and does not recreate `t="dataTable"` semantics.

Every authorized snapshot uses the normal XLSX scalar and date/format coercion
rules. An explicitly present empty `<v></v>` still authorizes a snapshot and is
typed by those normal scalar rules (an untyped numeric cache is Blank); an
absent `<v>` does not authorize a snapshot and retains the importer's ordinary
formula-rejection behavior, except that a data table has no ordinary formula
body and uses its `#NAME?` replacement. This XLSX import recovery does not make
malformed Marksheet formula source valid: authored Marksheet formulas remain
subject to section 13.2. A portable XLSX table calculated-column declaration
MAY lower its body to an `@fill`; if doing so supersedes a body-cell snapshot,
the importer retracts stale scalar coercion evidence. Its data-table
`portable_formulas` replacement remains, because it records discarded source
semantics rather than a scalar value the fill may have replaced.

An XLSX `t="e"` cell whose direct nonempty value is a Marksheet core error
token uses that core Error value. Excel-only error tokens `#NULL!`,
`#GETTING_DATA`, `#SPILL!`, `#CALC!`, `#FIELD!`, `#BLOCKED!`, `#CONNECT!`,
`#UNKNOWN!`, `#BUSY!`, `#PYTHON!`, and `#TIMEOUT!` have no separate core error
categories. An importer MUST retain each of those exact spellings as the core
`#VALUE!` Error, emit one lossy `scalar_cells` outcome at that cell which names
both the source token and its `#VALUE!` replacement, and re-export the retained
value as native `t="e"` / `#VALUE!`. The mapping preserves ordinary Error
propagation but not Excel's category. It does not extend Marksheet scalar or
formula-error syntax: every other `t="e"` spelling, including an empty,
malformed, or case-variant value, remains a rejected XLSX package. A live
portable formula ignores its XLSX cache as usual; when an unsupported formula
is recovered from one of these error caches, its formula-replacement outcome
and scalar-error outcome are both retained. A calculated-column `@fill` that
later owns the body cell retracts the scalar-error outcome with other replaced
body-scalar evidence.

For a finite numeric cell in Excel's 1900 date system whose normalized number
format is `date` or `datetime`, a serial in `[60, 61)` denotes Excel's
fictitious 1900-02-29. An importer MUST retain that value as a Number under its
existing date or datetime style rather than map it to a real Marksheet calendar
value. While that scalar is retained, it MUST report one serial-specific lossy
scalar-cell outcome at that cell; style-normalization outcomes remain separate.
If a later calculated-column `@fill` takes ownership of that body cell, the
importer retracts its stale scalar outcome with all other replaced body-scalar
evidence; it also retracts a superseded formula-cache snapshot. A
corresponding XLSX re-export writes the retained Number under that style,
preserving the serial's numeric value and Excel display intent. This exception
does not apply to the 1904 date system or to other finite serials, which use the
normal date and datetime coercion rules.

For an eligible XLSX numeric date or datetime serial, an importer MUST round
the fractional day to the nearest Marksheet nanosecond before constructing a
datetime. When that rounding equals one whole day, it MUST carry into the next
serial day and use `00:00:00`, rather than rejecting or serializing an invalid
`24:00:00` time. This carry does not widen the 1900-system `[60, 61)` exception:
the immediately preceding binary64 serial remains before the fictitious day and
uses ordinary conversion.

An XLSX `t="d"` cell value is an ISO 8601 date, time, or datetime (ISO 29500-1
§18.17.4); the schema types `<v>` as a string, so this is a prose restriction
rather than a schema type. A date-only value MUST use the authored date profile
of §11.2, so a sign-prefixed, unpadded, or otherwise non-conforming spelling is
a rejected package rather than a silently normalized date. A datetime's UTC
offset is optional — §18.17.4 defines the content as a local date and time
and is silent on offsets — and Strict producers routinely omit it. An importer
MUST accept the offsetless datetime spelling and complete it with the UTC offset
a numeric date serial already assumes. Because DateTime equality compares the
stored offset as well as the instant, that completion is not an exact transfer:
the importer MUST report one approximated scalar-cell outcome at that cell. A
stated offset assumes nothing and MUST report no such outcome.

The end-of-day spelling `24:00:00`, with an absent or all-zero fractional part,
names the midnight that starts the following day and MUST carry to it, as a
serial fraction that rounds to a whole day does. Any other minute, second, or a
nonzero fraction is not that spelling and remains rejected.

Once the offsetless and end-of-day spellings have been completed, the remaining
boundaries are the authored scalar datetime profile of §11.2: an importer MUST
NOT admit a completed `t="d"` value that authored Marksheet source would
reject, including a leap-second spelling, more than nine fractional-second
digits, an out-of-range offset, and any date/time separator or UTC designator
other than `T` and `Z`. Marksheet's offset range (§11.2) is wider than
`xsd:dateTime`'s ±14:00; a representable out-of-schema offset is admitted
exactly rather than rejected.

A bare ISO 8601 time, and a datetime written to minute accuracy such as
`2013-05-24T18:00`, have no Marksheet scalar: the core model has no time value
and MUST NOT invent the missing date or seconds. An importer MUST reject that
content as unsupported (`unsupported_package`) rather than as a malformed
package (`invalid_package`), because the package itself is conformant. Unlike
an unrepresentable error category, a time cannot be degraded without inventing
a date or changing the value's type, so it is rejected rather than retained. A
spelling the model cannot hold for calendar-range reasons — a year outside
`0000`–`9999`, including one an end-of-day carry produces — remains a rejected
package rather than unsupported content, because Marksheet's authored profile,
not the package, fixes that range.

An XLSX exporter MUST write a datetime whose stored offset is UTC in the
offsetless local spelling of §18.17.4, which defines `t="d"` content as a
local date and time and is silent on offsets. Nothing is lost by doing so —
the completion rule above reads that spelling back as the identical value — so
the exporter MUST NOT report a scalar-cell loss for it. A round trip therefore
reads the exporter's own spelling back through the completion rule: the
reader cannot know which producer wrote it, so the reported approximation
describes the reader's ignorance rather than a loss, and the completed value
is identical. A non-UTC offset has no
local spelling that preserves the instant, and the offset is part of the value,
so an exporter MUST write that offset exactly rather than shift the instant to
UTC; such a spelling remains outside §18.17.4's local profile. A date MUST stay
date-only: an exporter MUST NOT promote it to a midnight datetime.

An XLSX `t="b"` cell value is a Boolean; as with `t="d"`, `<v>` is
string-typed, so this is a prose restriction. An importer MUST accept exactly
`0`, `1`, `true`, and `false` — the `xsd:boolean` lexical space every Boolean
attribute in the package already uses, though Office itself writes only `0`
and `1` — and
MUST treat each as an exact scalar that reports no loss outcome. Every other
spelling, including `TRUE`, remains a rejected package. Nothing collapses the
whitespace in a string-typed `<v>`, so `<v> 1 </v>` remains a rejected package
too.

An XLSX sheet-scoped defined name has no direct Draft 0.1 representation. When
its target is otherwise a supported fully absolute cell, fully absolute finite
range, or table column, an XLSX importer MUST promote it to a uniquely assigned
workbook-scoped name and MUST report that scope widening as an approximation.
Workbook-scoped names MUST
claim their identifiers first. Every promoted local name MUST then receive a
distinct identifier that does not reuse its unqualified XLSX spelling, so an
unqualified formula on another sheet cannot begin resolving merely because the
scope was widened. Any destination identifier generated while normalizing or
disambiguating an XLSX name MUST avoid capturing an otherwise-unresolved
formula name token, including after disambiguation from a table identifier.
An unqualified XLSX table display name used as a formula reference MUST be
translated to that table's assigned `[#Data]` structured reference before this
generated-name no-capture rule is applied. Formula translation MUST apply
Excel's case-insensitive,
local-first lookup: the current sheet's local name shadows a same-spelled
workbook name, while an explicit `Sheet!Name` reference reaches that sheet's
local name and loses the now-redundant qualifier. If that referenced sheet has
no such local name, the qualified reference is unresolved; it MUST NOT fall
back to either the formula's current-sheet local or a workbook name. Other
unqualified references retain the workbook name. A promoted name with an
unqualified fully absolute finite A1 target uses its owning sheet as the target
qualifier. A relative or mixed A1 target MUST NOT be promoted as a fixed target;
because Draft 0.1 names cannot preserve its caller-relative semantics, it
follows the omission policy below.

If a sheet-scoped name's target cannot be represented, the importer MUST omit
that one name and replace every formula that resolves to that local scope using
the same `#NAME?` and `portable_formulas` policy as an omitted workbook-scoped
name. A same-spelled workbook name remains usable from formulas whose Excel
lookup does not select the omitted local name. Duplicate names are compared
case-insensitively within each individual local scope; the same spelling MAY
coexist in different sheet scopes and with a workbook-scoped name.
An XLSX defined-name spelling, including a built-in or sheet-scoped spelling,
that collides case-insensitively with an XLSX table display name remains a
package namespace conflict, even when that table cannot otherwise be imported.
Conversely, when the identifier assigned to a global XLSX name or promoted
local name collides with a retained table identifier, the importer MUST
disambiguate that name identifier deterministically after table identifiers are
known. The importer MUST rewrite typed name references in cells and fills to
the final name identifier, report the name-ID change as an approximation, and
MUST NOT reject otherwise valid source because of its own temporary spelling.

An XLSX writer MUST produce deterministic package bytes: fixed ZIP member
order, fixed timestamps, stable relationship identifiers, stable XML attribute
ordering, LF XML line endings, and no generator, save-time, random, or host
metadata. It MUST reject, with report diagnostics, input archives exceeding
configured limits for archive bytes, member count, uncompressed bytes, XML
depth, worksheets, cells, shared strings, formulas, or style records; it MUST
not silently truncate imported content.

The reference converter uses `MS4101` for a refused conversion resource limit,
`MS4102` for a reported approximation or omission, and `MS4103` for a CSV
request without one explicit table or sheet-range selection. `MS4104` reports
a CSV import request without an explicit Marksheet target sheet identifier and
label. `MS4105` reports another rejected conversion source or unsupported
required conversion capability, including a malformed package or invalid
semantic workbook. `MS4106` reports a missing, ambiguous, or malformed
selection for a visual tabular export. These codes are stable at the
`marksheet-conversion@1` boundary.

Bare CSV has the faithful workbook default defined in section 5.1 and is opened
directly by a Marksheet parser; that operation is not import or conversion. A
CSV export request from an extended workbook MUST still select exactly one named
table or one sheet plus an explicit concrete range; a selection that is absent,
ambiguous, crosses sheets, or has no authored or virtual rectangle is rejected.
The conversion report identifies the selection and reports omitted workbook
features outside it.

The separate CSV-import converter remains useful for placing external CSV into
an explicitly chosen sheet, anchor, or named table while producing a conversion
report. That converter requires the caller to supply its target sheet identifier
and label. Its target requirement does not apply when a parser opens a bare CSV
document as the implicit workbook.

### 20.7 Automation and coding-harness profile

The reference process automation profile uses versioned JSON envelopes. A
machine-facing success exits 0, a semantic refusal, validation failure, or
reported difference exits 1, and an operational I/O or serialization failure
exits 2. An exit-1 command that promises structured output MUST still emit one
complete envelope and MUST NOT emit a partial JSON document.

`marksheet-check@1`, `marksheet-inspect@1`, `marksheet-get@1`,
`marksheet-edit@1`, and `marksheet-format@1` identify the initial validation,
inspection, query, focused-edit, and canonical-formatting envelopes. Each
contains `version`, `profile`, `status`, and ordered diagnostics where
applicable. Source fingerprints exposed to browser
or JSON-number consumers encode the 64-bit hash as lowercase hexadecimal text,
not a potentially lossy JavaScript number.

An inspection reports workbook settings, ordered sheets, tables, names,
extension declarations and instances, and diagnostics. It MUST NOT expose
opaque extension payload bytes. A query target is one stable workbook name,
one stable table ID, or `sheet-id!A1` / `sheet-id!A1:B2`. Labels do not replace
stable sheet IDs in this interface. Query cells distinguish authored, virtual,
and absent source provenance and MAY include a typed calculated value.

A source-aware `set` operation accepts only a target resolving to exactly one
existing authored cell. It MUST refuse an absent cell, virtual fill cell,
range-shaped name, or ambiguous target rather than invent source placement.
An append-table-row operation accepts one strict scalar spelling per table
column in header order. Successful mutating envelopes contain the exact ordered
byte patches applied, before/after source fingerprints, and diagnostics. The
host MUST compare current bytes with the planned snapshot immediately before
replacement and MUST perform no write on conflict. Replacement is atomic at
the local-file boundary. Trusted extension assertions are post-edit validation,
not an edit admission boundary: an applied edit that leaves assertion errors
uses `status:"committed_invalid"`, `changed:true`, `valid:false`, includes the
post-edit diagnostics, and exits 1. A tool adapter MUST preserve that committed
state explicitly rather than label it as a refusal, because retrying a
non-idempotent append could duplicate data.

Canonical formatting is admission-checked on its own result. A formatting
envelope MUST NOT report validity it did not verify: the canonical result MUST
pass the same admission gate its input passed, and a host that cannot produce
an admissible canonical result MUST report `status:"invalid"` with
`changed:false` and perform no write rather than replace an admissible
workbook. Admission covers parse validity, capability completeness, and formula
validity. Trusted extension assertions are outside it, because a failed
assertion holds identically before and after a rewrite and is therefore an
authoring outcome rather than a formatting defect; formatting such a workbook
succeeds and continues to report `valid:false`. Diagnostics in a mutating
envelope are reported against the bytes the command produced. Because
`marksheet-format@1` does not carry the bytes of an uncommitted proposal, a
refused format MUST NOT report source positions relative to that proposal;
diagnostics remain scoped to the unchanged input and `error.kind` identifies
an `invalid_result` formatter defect.

The optional `marksheet-tools@1` local server exposes `check`, `inspect`,
`get`, `set`, `append_table_row`, `calculate`, `format`, `convert`, and
`semantic_diff`. Every request uses an explicit path resolved after symlinks
within one configured workspace. The server MUST reject paths outside that
workspace, bound request/response bytes, and provide no workbook-triggered
network, executable, clock, randomness, installation, or plugin-discovery
surface. Harness-specific packages adapt installation layout only; they MUST
reference the canonical skill and tool schema rather than fork authoring
guidance.

The reference JSON-lines adapter treats the configured project as a
cooperative local workspace. It detects exact-byte content races before
mutation, but a host that must defend against another process concurrently
renaming workspace ancestors MUST add an operating-system sandbox or
descriptor-relative filesystem bridge; pathname admission alone is not a
multi-tenant filesystem boundary.

## 21. Security and resource handling

- Core parsing and formula evaluation require no network access.
- Core formulas MUST NOT access files, environment variables, clocks, random
  sources, processes, or the network.
- Applications MUST treat extension payloads as untrusted data.
- Applications MUST NOT automatically install plugins requested by a workbook.
- Parsers and calculators SHOULD provide configurable limits for input bytes,
  CSV field size, formula depth, dependency count, and evaluation work.
- Exceeding a limit MUST produce a diagnostic rather than truncation or a
  partially trusted result.
- Renderers MUST escape text appropriately for their output environment.

## 22. Informative grammar sketch

This sketch describes the outer language; it does not replace the normative
rules above or the CSV grammar.

```ebnf
document          = header, newline, { pre_sheet_item }, sheet, { sheet } ;
header            = "#!marksheet", space, version ;
version           = digits, ".", digits ;

pre_sheet_item    = blank | comment | book | style | name |
                    use | require | extension ;
sheet             = sheet_header, newline, { sheet_item } ;
sheet_item        = blank | comment | block | table | fill |
                    apply | column | row | extension ;

block             = "@block", space, cell, space, "csv", newline,
                    csv_body, "@end", newline ;
table             = "@table", space, identifier, space, cell, space,
                    "csv", newline, csv_body, "@end", newline ;

identifier        = lower, { lower | digit | "_" } ;
comment           = "#", { unicode_scalar }, newline ;
blank             = newline ;
```

## 23. Complete example

See [`examples/budget.ms`](examples/budget.ms) for a complete Draft 0.1
workbook.
