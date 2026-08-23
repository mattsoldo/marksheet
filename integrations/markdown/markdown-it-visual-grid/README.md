# `@marksheet/markdown-it-visual-grid`

An experimental, opt-in `markdown-it` block plugin for Marksheet's visible
`│` grid. It renders two or more rectangular rows as a body-only HTML table:

```js
import MarkdownIt from "markdown-it"
import marksheetVisualGrid from "@marksheet/markdown-it-visual-grid"

const markdown = new MarkdownIt().use(marksheetVisualGrid)
```

The plugin follows the shared Marksheet recognition and decoding vectors. It
does not add header semantics, evaluate formulas, or interpret inline Markdown
inside cells. Cell content is HTML-escaped text. Ambiguous CSV, one-line grids,
ragged rows, malformed JSON cell transport, and configured resource-limit
violations remain ordinary Markdown source.

Options are `maxSourceBytes` (8 MiB), `maxRows` (4096), `maxColumns` (4096),
and `maxCellBytes` (1 MiB). These limits are enforced before table tokens are
emitted. If a delimiter-bearing continuation is malformed, ragged, or over a
limit, the complete candidate remains ordinary Markdown; the plugin never
renders only its valid prefix. Native Markdown block starts terminate a grid,
and grids nested inside list items or blockquotes stay inside those containers.
Explicit limits must be finite, non-negative safe integers; `undefined` uses
the default. Because markdown-it normalizes line endings before block plugins
run, each candidate newline is conservatively charged as a two-byte CRLF.

This package is local release material, not a published npm artifact. Before
an upstream or registry submission, it needs maintainer feedback and fuzzing
against the shared vectors.
