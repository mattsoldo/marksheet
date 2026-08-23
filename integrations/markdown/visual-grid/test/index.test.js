import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

import {
  DEFAULT_LIMITS,
  parseVisualGrid,
  parseVisualGridRow,
  resolveVisualGridLimits,
} from "../index.js";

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

test("defaults omitted limits and rejects non-finite configurations", () => {
  assert.deepEqual(resolveVisualGridLimits({ maxRows: undefined }), DEFAULT_LIMITS);
  assert.equal(resolveVisualGridLimits({ maxRows: null }), null);
  assert.equal(resolveVisualGridLimits({ maxRows: Number.NaN }), null);
  assert.equal(resolveVisualGridLimits({ maxRows: Number.POSITIVE_INFINITY }), null);
});

function countedString(value) {
  let indexedReads = 0;
  const source = new Proxy({}, {
    get(_target, property) {
      if (typeof property === "string" && /^(?:0|[1-9]\d*)$/.test(property)) {
        indexedReads += 1;
        return value[Number(property)];
      }
      if (property === "length") return value.length;
      if (property === Symbol.toPrimitive) return () => value;
      const member = value[property];
      return typeof member === "function" ? member.bind(value) : member;
    },
  });
  return { source, reads: () => indexedReads };
}

test("leading padding is scanned a bounded linear number of times", () => {
  const measure = (padding) => {
    const counted = countedString(`${" ".repeat(padding)}A │ B`);
    assert.deepEqual(parseVisualGridRow(counted.source), ["A", "B"]);
    return counted.reads();
  };

  const small = measure(1024);
  const large = measure(2048);
  assert.ok(large < small * 3, `doubling padding grew indexed reads from ${small} to ${large}`);
  assert.ok(large < 2048 * 12, `2048 padding characters required ${large} indexed reads`);
});
