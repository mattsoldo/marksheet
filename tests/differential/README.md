# Independent Python formula oracle

This is the first calculator differential slice. `python_oracle.py` is a
Python standard-library-only implementation: it does not import Rust source,
invoke the Marksheet CLI, use Wasm/FFI, consume generated bindings, or reuse a
production parser or evaluator. The wrapper invokes Python in isolated mode,
without bytecode output or user-site packages.

It consumes only these raw formula fixtures:

- `tests/formula/eval/operators.json` (28 cases)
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
