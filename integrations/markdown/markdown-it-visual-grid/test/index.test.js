import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

import MarkdownIt from "markdown-it";
import marksheetVisualGrid, { parseVisualGrid } from "../index.js";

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

test("renders a body-only escaped table without interpreting inline Markdown", () => {
  const markdown = new MarkdownIt().use(marksheetVisualGrid);
  const rendered = markdown.render("Name │ Note\nTea │ **hot** & <safe>\n");
  assert.equal(
    rendered,
    '<table class="marksheet-visual-grid"><tbody>\n'
      + "<tr><td>Name</td><td>Note</td></tr>\n"
      + "<tr><td>Tea</td><td>**hot** &amp; &lt;safe&gt;</td></tr>\n"
      + "</tbody></table>\n",
  );
  assert.doesNotMatch(rendered, /<thead>|<strong>/);
});

test("requires two rectangular rows and does not steal CSV or prose", () => {
  const markdown = new MarkdownIt().use(marksheetVisualGrid);
  assert.equal(markdown.render("A │ B\n"), "<p>A │ B</p>\n");
  assert.equal(
    markdown.render("Last, First │ Age\nDoe, Jane │ 30\n"),
    "<p>Last, First │ Age\nDoe, Jane │ 30</p>\n",
  );
  assert.equal(markdown.render("a│b\nc│d\n"), "<p>a│b\nc│d</p>\n");
  assert.equal(markdown.render("A │ B\nonly-one\n"), "<p>A │ B\nonly-one</p>\n");
});

test("enforces configured row, column, and cell limits", () => {
  assert.equal(parseVisualGrid("A │ B\n1 │ 2\n", { maxRows: 1 }), null);
  assert.equal(parseVisualGrid("A │ B\n1 │ 2\n", { maxColumns: 1 }), null);
  assert.equal(parseVisualGrid("long │ B\n1 │ 2\n", { maxCellBytes: 3 }), null);
});
