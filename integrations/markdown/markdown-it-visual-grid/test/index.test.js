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
  assert.match(markdown.render("<div │ B\n1 │ 2\n"), /marksheet-visual-grid/);
  assert.doesNotMatch(
    new MarkdownIt({ html: true }).use(marksheetVisualGrid).render("<div │ B\n1 │ 2\n"),
    /marksheet-visual-grid/,
  );
});

test("honors heading, list, and blockquote boundaries and nested containers", () => {
  const markdown = new MarkdownIt().use(marksheetVisualGrid);
  const headings = markdown.render("# A │ B\n# 1 │ 2\n");
  assert.doesNotMatch(headings, /marksheet-visual-grid/);
  assert.equal(headings.match(/<h1>/g)?.length, 2);

  const afterHeading = markdown.render("A │ B\n1 │ 2\n# Heading │ text\n");
  assert.equal(afterHeading.match(/marksheet-visual-grid/g)?.length, 1);
  assert.match(afterHeading, /<h1>Heading │ text<\/h1>/);

  const list = markdown.render("- A │ B\n  1 │ 2\n- C │ D\n  3 │ 4\n");
  assert.equal(list.match(/<ul>/g)?.length, 1);
  assert.equal(list.match(/marksheet-visual-grid/g)?.length, 2);

  const blockquote = markdown.render("A │ B\n1 │ 2\n> Q │ R\n> 3 │ 4\n");
  assert.equal(blockquote.match(/marksheet-visual-grid/g)?.length, 2);
  assert.match(blockquote, /<blockquote>\n<table class="marksheet-visual-grid">/);

  const html = new MarkdownIt({ html: true }).use(marksheetVisualGrid).render(
    'A │ B\n1 │ 2\n<script data-x="a │ b">\nx\n</script>\nC │ D\n3 │ 4\n',
  );
  assert.equal(html.match(/marksheet-visual-grid/g)?.length, 2);
  assert.match(html, /<script data-x="a │ b">/);
});

test("rejects a whole candidate after malformed or over-limit grid continuations", () => {
  const malformed = new MarkdownIt().use(marksheetVisualGrid)
    .render('A │ B\n1 │ 2\n"bad │ 3\n');
  assert.doesNotMatch(malformed, /marksheet-visual-grid/);

  const oversized = new MarkdownIt().use(marksheetVisualGrid, { maxCellBytes: 3 })
    .render("A │ B\n1 │ 2\nlong │ 3\n");
  assert.doesNotMatch(oversized, /marksheet-visual-grid/);

  const tooMany = new MarkdownIt().use(marksheetVisualGrid, { maxRows: 2 })
    .render("A │ B\n1 │ 2\n3 │ 4\n");
  assert.doesNotMatch(tooMany, /marksheet-visual-grid/);

  const tooWide = new MarkdownIt().use(marksheetVisualGrid, { maxColumns: 2 })
    .render("A │ B\n1 │ 2\n3 │ 4 │ 5\n");
  assert.doesNotMatch(tooWide, /marksheet-visual-grid/);

  const tooManyBytes = new MarkdownIt().use(marksheetVisualGrid, { maxSourceBytes: 15 })
    .render("A │ B\n1 │ 2\n");
  assert.doesNotMatch(tooManyBytes, /marksheet-visual-grid/);

  const normalizedCrlf = new MarkdownIt().use(marksheetVisualGrid, { maxSourceBytes: 16 })
    .render("A │ B\r\n1 │ 2\r\n");
  assert.doesNotMatch(normalizedCrlf, /marksheet-visual-grid/);

  for (const maxRows of [Number.NaN, Number.POSITIVE_INFINITY]) {
    const invalid = new MarkdownIt().use(marksheetVisualGrid, { maxRows })
      .render("A │ B\n1 │ 2\n");
    assert.doesNotMatch(invalid, /marksheet-visual-grid/);
  }
});
