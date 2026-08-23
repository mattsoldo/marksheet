# `@marksheet/marked-visual-grid`

An opt-in [Marked](https://marked.js.org/) extension for rendering Marksheet's
native visual-grid form as accessible, body-only HTML tables.

```js
import { Marked } from "marked";
import marksheetVisualGrid from "@marksheet/marked-visual-grid";

const markdown = new Marked().use(marksheetVisualGrid());
markdown.parse("Item │ Cost\nRent │ 1500\n");
```

The extension requires at least two rectangular rows, escapes decoded cell
text instead of interpreting inline Markdown, rejects comma-delimited first
records, and enforces bounded row, column, and cell sizes. It does not parse
formulas or otherwise act as a spreadsheet runtime.

Options are `maxSourceBytes` (8 MiB), `maxRows` (4096), `maxColumns` (4096),
and `maxCellBytes` (1 MiB). This package is local release material, not yet a
published npm artifact.
