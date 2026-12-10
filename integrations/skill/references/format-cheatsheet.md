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

Run `marksheet align file.ms` to align columns cleanly. Use a whole-cell JSON
string when leading or trailing space, tabs, controls, or a potentially
structural `│` belong to the cell value.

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

The filename extension does not select the form. Promote a markerless file
explicitly with `marksheet promote file.csv --encoding pipe` only when an
explicitly requested feature requires extended syntax.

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

## Sparse cells and tables (`pipe` or `csv`)

Block and table bodies support `pipe` (`|`, default for readable hand-authored
workbooks) and `csv` (`,`), both using RFC 4180 quoting and ending with a
physical `@end` line outside quoted data:

```marksheet
@block F1 pipe
Setting|Value
Tax rate|0.2
@end

@table costs A1 pipe
Item|Cost|Quantity|Subtotal
Rent|1500|1|
Utilities|200|1|
@end
```

Absence differs from an authored blank field. Empty text is written as `'`.
Text that looks typed uses a leading apostrophe, such as `'00123` or
`'=SUM(A1:A2)`. Numbers canonicalize in plain decimal notation for exponents
`-6 <= e < 21` and scientific notation outside that range.

## Formulas, fills, and references (`portable-a1@1`)

```marksheet
@fill costs[Subtotal] =[@Cost]*[@Quantity]

@block A1 pipe
Metric|Value
Total|=SUM(costs[Subtotal])
After tax|=B2*(1-tax_rate)
@end
```

- A1 references may be relative or absolute: `A1`, `$A1`, `A$1`, `$A$1`.
- Sheet references use the stable sheet ID: `inputs!G2`.
- Structured references include `costs[Cost]`, `costs[#Headers]`, and current
  row `[@Cost]` inside table formulas.
- `portable-a1@1` includes **148 pure deterministic Excel-compatible functions**:
  - Aggregation & Conditional: `SUM`, `AVERAGE`, `MIN`, `MAX`, `COUNT`, `COUNTA`, `COUNTBLANK`, `PRODUCT`, `SUMPRODUCT`, `COUNTIF`, `SUMIF`, `AVERAGEIF`, `COUNTIFS`, `SUMIFS`, `AVERAGEIFS`
  - Statistics: `MEDIAN`, `LARGE`, `SMALL`, `RANK`, `RANK.EQ`, `RANK.AVG`, `VAR`, `VAR.S`, `VARP`, `VAR.P`, `STDEV`, `STDEV.S`, `STDEVP`, `STDEV.P`, `PERCENTILE`, `PERCENTILE.INC`, `PERCENTILE.EXC`, `QUARTILE`, `QUARTILE.INC`, `QUARTILE.EXC`
  - Logic: `IF`, `AND`, `OR`, `XOR`, `NOT`, `IFERROR`, `IFNA`, `IFS`, `SWITCH`
  - Math & Trig: `ABS`, `ROUND`, `ROUNDUP`, `ROUNDDOWN`, `TRUNC`, `INT`, `MOD`, `SQRT`, `SQRTPI`, `POWER`, `SIGN`, `CEILING`, `CEILING.MATH`, `FLOOR`, `FLOOR.MATH`, `MROUND`, `EVEN`, `ODD`, `QUOTIENT`, `PI`, `EXP`, `LN`, `LOG`, `LOG10`, `SIN`, `COS`, `TAN`, `ASIN`, `ACOS`, `ATAN`, `ATAN2`, `DEGREES`, `RADIANS`, `FACT`, `GCD`, `LCM`, `COMBIN`, `PERMUT`
  - Text: `CONCAT`, `CONCATENATE`, `TEXTJOIN`, `LEFT`, `RIGHT`, `MID`, `LEN`, `LOWER`, `UPPER`, `PROPER`, `TRIM`, `CLEAN`, `SUBSTITUTE`, `REPLACE`, `FIND`, `SEARCH`, `EXACT`, `REPT`, `VALUE`, `NUMBERVALUE`, `T`, `CHAR`, `CODE`
  - Lookup: `INDEX`, `MATCH`, `VLOOKUP`, `HLOOKUP`, `XLOOKUP`, `LOOKUP`, `CHOOSE`, `ROWS`, `COLUMNS`
  - Pure Dates: `DATE`, `YEAR`, `MONTH`, `DAY`, `DAYS`, `DATEDIF`, `EDATE`, `EOMONTH`, `WEEKDAY`, `WEEKNUM`, `ISOWEEKNUM`, `NETWORKDAYS`, `WORKDAY`, `DATEVALUE`
  - Financial: `PMT`, `PV`, `FV`, `NPV`, `IRR`, `NPER`, `RATE`, `SLN`, `DB`
  - Inspection: `ISBLANK`, `ISNUMBER`, `ISTEXT`, `ISERROR`, `ISNA`, `ISERR`, `ISLOGICAL`, `ISNONTEXT`, `TYPE`, `N`, `NA`
- Volatile, network, and dynamic-reference functions (`TODAY`, `NOW`, `RAND`,
  `OFFSET`, `INDIRECT`, `WEBSERVICE`) are intentionally excluded.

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

## Extensions & Assertions

```marksheet
@use assertions@1
@extension assertions@1 "checks"
assert B2 = 2060
assert B4 >= 1600
@end
```

Run `marksheet test workbook.ms` to validate the workbook and execute every
`assertions@1` block. Optional unsupported extensions are preserved with
warnings; unsupported required extensions make calculation incomplete.
