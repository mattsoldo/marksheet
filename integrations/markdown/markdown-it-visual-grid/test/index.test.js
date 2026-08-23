import assert from "node:assert/strict";
import test from "node:test";

import MarkdownIt from "markdown-it";
import marksheetVisualGrid from "../index.js";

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
