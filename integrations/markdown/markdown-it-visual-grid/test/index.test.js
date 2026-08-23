import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

import MarkdownIt from "markdown-it";
import marksheetVisualGrid from "../index.js";

const vectors = JSON.parse(await readFile(new URL("../../visual-grid-vectors.json", import.meta.url)));

test("adapter recognition agrees with every portable vector", () => {
  for (const fixture of vectors.cases) {
    const rendered = new MarkdownIt().use(marksheetVisualGrid).render(fixture.source);
    const expected = fixture.form === "aligned_grid" && fixture.diagnostics.length === 0;
    assert.equal(rendered.includes('class="marksheet-visual-grid"'), expected, fixture.id);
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
