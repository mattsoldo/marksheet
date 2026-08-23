# `@marksheet/visual-grid`

Bounded, dependency-free recognition and decoding for Marksheet visual-grid
blocks. It implements the portable contract in
[`../visual-grid-vectors.json`](../visual-grid-vectors.json) and is shared by
the parser-specific Markdown integrations in this directory.

This package recognizes at least two rectangular rows. That conservative block
boundary is intended for opt-in Markdown renderers; it does not replace the
complete Marksheet document parser or expose spreadsheet semantics.
