"use strict";

const assert = require("node:assert/strict");
const test = require("node:test");
const { canPublishValidation, columnName, createValidationGeneration, isAutomaticDocument, isCandidateDocument, parseProtocol, previewGrid, previewHtml, utf8ByteOffsetsToUtf16Offsets, utf8ByteToUtf16Offset } = require("../core");

test("maps multiple UTF-8 diagnostic spans to VS Code UTF-16 offsets", () => {
  const text = "α│😀\\né";
  assert.deepEqual(utf8ByteOffsetsToUtf16Offsets(text, []), []);
  assert.deepEqual(utf8ByteOffsetsToUtf16Offsets(text, [0, 2, 2, 5, 5, 9, 10, 12]), [0, 1, 1, 2, 2, 4, 5, 6]);
  assert.deepEqual(utf8ByteOffsetsToUtf16Offsets(text, [10, 12, 5, 9, 0, 2]), [5, 6, 2, 4, 0, 1]);
  assert.equal(utf8ByteToUtf16Offset("A│😀B", 4), 2);
  assert.equal(utf8ByteToUtf16Offset("A│😀B", 8), 4);
});

test("filters documents to Marksheet candidate file names or language mode", () => {
  assert.equal(isCandidateDocument({ languageId: "plaintext", fileName: "book.csv" }), true);
  assert.equal(isCandidateDocument({ languageId: "plaintext", fileName: "notes.txt" }), false);
  assert.equal(isCandidateDocument({ languageId: "marksheet", fileName: "book.data" }), true);
  assert.equal(isAutomaticDocument({ languageId: "csv", fileName: "book.csv" }), false);
  assert.equal(isAutomaticDocument({ languageId: "markdown", fileName: "book.md" }), false);
  assert.equal(isAutomaticDocument({ languageId: "marksheet", fileName: "book.csv" }), true);
});

test("invalidates superseded and closed document validations", () => {
  const generations = createValidationGeneration();
  const key = "untitled:marksheet";
  const first = generations.begin(key);
  const replacement = generations.begin(key);
  assert.equal(generations.isCurrent(key, first), false);
  assert.equal(generations.isCurrent(key, replacement), true);
  generations.close(key);
  assert.equal(generations.isCurrent(key, replacement), false);
  const reopened = generations.begin(key);
  assert.notEqual(reopened, replacement);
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
