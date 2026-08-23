"use strict";

const assert = require("node:assert/strict");
const test = require("node:test");
const { columnName, parseProtocol, previewGrid, previewHtml, utf8ByteToUtf16Offset } = require("../core");

test("maps UTF-8 diagnostic bytes to VS Code UTF-16 offsets", () => {
  assert.equal(utf8ByteToUtf16Offset("A│😀B", 4), 2);
  assert.equal(utf8ByteToUtf16Offset("A│😀B", 8), 4);
});

test("validates protocol versions", () => {
  assert.equal(parseProtocol('{"version":"marksheet-check@1"}', "marksheet-check@1").version, "marksheet-check@1");
  assert.throws(() => parseProtocol('{"version":"other"}', "marksheet-check@1"));
});

test("builds column names and trims the preview to populated cells", () => {
  assert.equal(columnName(1), "A");
  assert.equal(columnName(27), "AA");
  const calculation = {
    cells: [
      { coordinate: "A1", value: { kind: "text", value: "<Name>" } },
      { coordinate: "B2", value: { kind: "number", value: 3 } },
      { coordinate: "C4", value: { kind: "blank" } }
    ]
  };
  assert.deepEqual(previewGrid(calculation), [["<Name>", ""], ["", "3"]]);
  const html = previewHtml("a&b.ms", "Sheet 1", "A1:C4", calculation);
  assert.match(html, /a&amp;b\.ms/);
  assert.match(html, /&lt;Name&gt;/);
  assert.doesNotMatch(html, /<script/);
});
