import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

import { parseVisualGrid } from "../index.js";

const vectors = JSON.parse(await readFile(new URL("../../visual-grid-vectors.json", import.meta.url)));

test("portable vectors agree on source recognition and decoded cells", () => {
  assert.equal(vectors.version, "marksheet-visual-grid-vectors@1");
  for (const fixture of vectors.cases) {
    const parsed = parseVisualGrid(fixture.source);
    if (fixture.form === "aligned_grid" && fixture.diagnostics.length === 0) {
      assert.deepEqual(parsed, fixture.decoded, fixture.id);
    } else {
      assert.equal(parsed, null, fixture.id);
    }
  }
});

test("enforces configured row, column, and cell limits", () => {
  assert.equal(parseVisualGrid("A │ B\n1 │ 2\n", { maxSourceBytes: 3 }), null);
  assert.equal(parseVisualGrid("A │ B\n1 │ 2\n", { maxRows: 1 }), null);
  assert.equal(parseVisualGrid("A │ B\n1 │ 2\n", { maxColumns: 1 }), null);
  assert.equal(parseVisualGrid("long │ B\n1 │ 2\n", { maxCellBytes: 3 }), null);
});
