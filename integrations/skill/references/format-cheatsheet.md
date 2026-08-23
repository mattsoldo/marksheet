# Marksheet Draft 0.1 cheatsheet

Marksheet has four source forms selected from the contents, in this order:

1. `#!marksheet` at byte zero reserves extended syntax.
2. A valid first logical CSV record with a real comma rules out only
   aligned-grid selection. A whole-cell JSON string or complete RFC 4180
   quoted field also shields any `│` it contains from the aligned-grid probe.
3. Otherwise, a qualified visible `│` on the first physical row selects
   aligned-grid.
4. If aligned-grid did not select, a portable Markdown header and delimiter
   in the first two physical rows selects Markdown-table.
5. Every other nonempty document starts as bare RFC 4180 CSV.

The three markerless forms are implicit workbooks with sheet ID `sheet1`, label
`Sheet 1`, and one unnamed block at `A1`. Directives and comments have no
special meaning in those forms.

Aligned-grid is the native human-readable step beyond CSV. A `│` is structural
only when ASCII space or tab appears immediately on both sides (or the relevant
side is a row edge). Surrounding ASCII horizontal whitespace is delimiter
padding, not cell content:

```text
Item      │ Cost │ Quantity
Rent      │ 1500 │ 1
Utilities │  200 │ 1
```

Every row has the same width. Use a whole-cell JSON string when leading or
trailing space, tabs, controls, or a potentially structural `│` belong to the
cell value.

A Markdown table is also valid for copy and paste when its first two rows are
a header and portable delimiter, it has at least two columns, and all body rows
have exactly that width:

```markdown
| Item | Cost |
| --- | ---: |
| Rent | 1500 |
```

The delimiter row is metadata rather than workbook data. `\|` encodes a cell
pipe and `\\` encodes a backslash; other inline Markdown remains literal text.

Extended documents begin at byte zero with:

```marksheet
#!marksheet 0.1
```

The filename extension does not select the form. Because `#!marksheet` at byte
zero is reserved, a bare CSV first field beginning with that text must be CSV
quoted; a first field beginning U+FEFF must likewise be quoted so it cannot
encode as a forbidden byte-order mark. Writers also protect data that would
accidentally form an aligned or Markdown signature. Preserve the current source
form during ordinary edits; promote a markerless document only when an
explicitly requested feature requires it.

## Workbook declarations

```marksheet
@book locale="en-US" timezone="UTC" formula-profile="portable-a1@1"
@style money number=currency currency="USD" decimals=2 align=right
@name tax_rate = inputs!G2
@use assertions@1
```

Identifiers use `[a-z][a-z0-9_]*`. A sheet label is separate from its stable
identifier:

```marksheet
@sheet inputs "Budget Inputs"
```

## Sparse cells and tables

Block and table bodies use strict RFC 4180 CSV and end with a physical `@end`
line outside quoted data.

```marksheet
@block F1 csv
Setting,Value
Tax rate,0.2
@end

@table costs A1 csv
Item,Cost,Quantity,Subtotal
Rent,1500,1,
Utilities,200,1,
@end
```

Absence differs from an authored blank field. Empty text is written as `'`.
Text that looks typed uses a leading apostrophe, such as `'00123` or
`'=SUM(A1:A2)`.

## Formulas, fills, and references

```marksheet
@fill costs[Subtotal] =[@Cost]*[@Quantity]

@block A1 csv
Metric,Value
Total,=SUM(costs[Subtotal])
After tax,=B2*(1-tax_rate)
@end
```

- A1 references may be relative or absolute: `A1`, `$A1`, `A$1`, `$A$1`.
- Sheet references use the stable sheet ID: `inputs!G2`.
- Structured references include `costs[Cost]`, `costs[#Headers]`, and current
  row `[@Cost]` inside table formulas.
- Formula strings use the `portable-a1@1` profile; validate function names and
  arities with `marksheet check` rather than assuming Excel compatibility.

## Presentation and geometry

```marksheet
@apply costs[#Headers] header
@apply costs[Cost] money
@column A width=18
@column B:D width=12
@row 1 height=22
```

Later focused declarations win for the properties they set. Presentation does
not author absent cells.

## Extensions

```marksheet
@use assertions@1
@extension assertions@1 "checks"
assert inputs!A1 >= 0
@end
```

Optional unsupported extensions are preserved with warnings. Unsupported
required extensions make calculation/rendering incomplete. Payload text is
opaque to the core and cannot request code installation or network access.
