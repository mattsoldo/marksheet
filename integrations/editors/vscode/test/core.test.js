"use strict";

const assert = require("node:assert/strict");
const test = require("node:test");
const { canPublishValidation, columnName, createUtf8ByteToUtf16Mapper, createValidationGeneration, parseProtocol, previewGrid, previewHtml, utf8ByteToUtf16Offset } = require("../core");

test("maps multiple UTF-8 diagnostic spans to VS Code UTF-16 offsets", () => {
  const text = "α│😀\\né";
  const byteToUtf16 = createUtf8ByteToUtf16Mapper(text);
  assert.deepEqual([
    [byteToUtf16(0), byteToUtf16(2)],
    [byteToUtf16(2), byteToUtf16(5)],
    [byteToUtf16(5), byteToUtf16(9)],
    [byteToUtf16(10), byteToUtf16(12)],
  ], [[0, 1], [1, 2], [2, 4], [5, 6]]);
  assert.equal(utf8ByteToUtf16Offset("A│😀B", 4), 2);
  assert.equal(utf8ByteToUtf16Offset("A│😀B", 8), 4);
});

test("invalidates superseded and closed document validations", () => {
  const generations = createValidationGeneration();
  const key = "untitled:marksheet";
  const first = generations.begin(key);
  const replacement = generations.begin(key);
  assert.equal(generations.isCurrent(key, first), false);
  assert.equal(generations.isCurrent(key, replacement), true);
  generations.invalidate(key);
  assert.equal(generations.isCurrent(key, replacement), false);

  const document = { isClosed: false, version: 1 };
  assert.equal(canPublishValidation(document, 1, () => true), true);
  document.version = 2;
  assert.equal(canPublishValidation(document, 1, () => true), false);
  document.isClosed = true;
  assert.equal(canPublishValidation(document, 2, () => true), false);
  assert.equal(canPublishValidation({ isClosed: false, version: 2 }, 2, () => false), false);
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
