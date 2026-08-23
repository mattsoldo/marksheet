import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

import { Marked } from "marked";
import marksheetVisualGrid from "../index.js";

const vectors = JSON.parse(await readFile(new URL("../../visual-grid-vectors.json", import.meta.url)));

function renderer(options) {
  return new Marked().use(marksheetVisualGrid(options));
}

test("adapter recognition agrees with every portable vector", () => {
  for (const fixture of vectors.cases) {
    const rendered = renderer().parse(fixture.source);
    const expected = fixture.form === "aligned_grid" && fixture.diagnostics.length === 0;
    assert.equal(rendered.includes('class="marksheet-visual-grid"'), expected, fixture.id);
  }
});

test("renders a body-only escaped table without inline Markdown", () => {
  const html = renderer().parse("Name │ Note\nTea │ **hot** & <safe>\n");
  assert.equal(
    html,
    '<table class="marksheet-visual-grid"><tbody>\n'
      + "<tr><td>Name</td><td>Note</td></tr>\n"
      + "<tr><td>Tea</td><td>**hot** &amp; &lt;safe&gt;</td></tr>\n"
      + "</tbody></table>\n",
  );
  assert.doesNotMatch(html, /<thead>|<strong>/);
});

test("does not steal CSV, unqualified bars, single rows, or ragged grids", () => {
  const markdown = renderer();
  assert.equal(markdown.parse("A │ B\n"), "<p>A │ B</p>\n");
  assert.equal(
    markdown.parse("Last, First │ Age\nDoe, Jane │ 30\n"),
    "<p>Last, First │ Age\nDoe, Jane │ 30</p>\n",
  );
  assert.equal(markdown.parse("a│b\nc│d\n"), "<p>a│b\nc│d</p>\n");
  assert.equal(markdown.parse("A │ B\nonly-one\n"), "<p>A │ B\nonly-one</p>\n");
});

test("supports JSON cell transport and enforces limits", () => {
  assert.match(renderer().parse('"x│y" │ " line "\n1 │ 2\n'), /<td>x│y<\/td><td> line <\/td>/);
  assert.equal(renderer({ maxRows: 1 }).parse("A │ B\n1 │ 2\n"), "<p>A │ B\n1 │ 2</p>\n");
  assert.equal(renderer({ maxColumns: 1 }).parse("A │ B\n1 │ 2\n"), "<p>A │ B\n1 │ 2</p>\n");
  assert.equal(renderer({ maxCellBytes: 3 }).parse("long │ B\n1 │ 2\n"), "<p>long │ B\n1 │ 2</p>\n");
});

test("recognizes a grid after an ordinary blank-line-delimited block", () => {
  assert.equal(
    renderer().parse("Introduction.\n\nA │ B\n1 │ 2\n"),
    "<p>Introduction.</p>\n"
      + '<table class="marksheet-visual-grid"><tbody>\n'
      + "<tr><td>A</td><td>B</td></tr>\n"
      + "<tr><td>1</td><td>2</td></tr>\n"
      + "</tbody></table>\n",
  );
});

test("honors heading, list, and blockquote boundaries and nested containers", () => {
  const markdown = renderer();
  const headings = markdown.parse("# A │ B\n# 1 │ 2\n");
  assert.doesNotMatch(headings, /marksheet-visual-grid/);
  assert.equal(headings.match(/<h1>/g)?.length, 2);

  const afterHeading = markdown.parse("A │ B\n1 │ 2\n# Heading │ text\n");
  assert.equal(afterHeading.match(/marksheet-visual-grid/g)?.length, 1);
  assert.match(afterHeading, /<h1>Heading │ text<\/h1>/);

  const list = markdown.parse("- A │ B\n  1 │ 2\n- C │ D\n  3 │ 4\n");
  assert.equal(list.match(/<ul>/g)?.length, 1);
  assert.equal(list.match(/marksheet-visual-grid/g)?.length, 2);

  const blockquote = markdown.parse("A │ B\n1 │ 2\n> Q │ R\n> 3 │ 4\n");
  assert.equal(blockquote.match(/marksheet-visual-grid/g)?.length, 2);
  assert.match(blockquote, /<blockquote>\n<table class="marksheet-visual-grid">/);

  const html = markdown.parse(
    'A │ B\n1 │ 2\n<script data-x="a │ b">\nx\n</script>\nC │ D\n3 │ 4\n',
  );
  assert.equal(html.match(/marksheet-visual-grid/g)?.length, 2);
  assert.match(html, /<script data-x="a │ b">/);
});

test("rejects a whole candidate after malformed or over-limit grid continuations", () => {
  assert.doesNotMatch(
    renderer().parse('A │ B\n1 │ 2\n"bad │ 3\n'),
    /marksheet-visual-grid/,
  );
  assert.doesNotMatch(
    renderer({ maxCellBytes: 3 }).parse("A │ B\n1 │ 2\nlong │ 3\n"),
    /marksheet-visual-grid/,
  );
  assert.doesNotMatch(
    renderer({ maxRows: 2 }).parse("A │ B\n1 │ 2\n3 │ 4\n"),
    /marksheet-visual-grid/,
  );
  assert.doesNotMatch(
    renderer({ maxColumns: 2 }).parse("A │ B\n1 │ 2\n3 │ 4 │ 5\n"),
    /marksheet-visual-grid/,
  );
  assert.doesNotMatch(
    renderer({ maxSourceBytes: 15 }).parse("A │ B\n1 │ 2\n"),
    /marksheet-visual-grid/,
  );
  assert.doesNotMatch(
    renderer({ maxSourceBytes: 16 }).parse("A │ B\r\n1 │ 2\r\n"),
    /marksheet-visual-grid/,
  );
  for (const maxRows of [Number.NaN, Number.POSITIVE_INFINITY]) {
    assert.doesNotMatch(
      renderer({ maxRows }).parse("A │ B\n1 │ 2\n"),
      /marksheet-visual-grid/,
    );
  }
});

test("does not re-enter a rejected candidate inside list scopes", () => {
  const malformed = renderer().parse(
    "- A │ B\n  1 │ 2\n  bad │ wide │ x\n  3 │ 4\n  5 │ 6\n",
  );
  assert.doesNotMatch(malformed, /marksheet-visual-grid/);

  const overRows = renderer({ maxRows: 2 }).parse(
    "- A │ B\n  1 │ 2\n  3 │ 4\n  5 │ 6\n",
  );
  assert.doesNotMatch(overRows, /marksheet-visual-grid/);

  const nested = renderer().parse(
    "- outer\n  - A │ B\n    1 │ 2\n    bad │ wide │ x\n    3 │ 4\n    5 │ 6\n",
  );
  assert.doesNotMatch(nested, /marksheet-visual-grid/);

  const afterBlank = renderer().parse(
    "- A │ B\n  1 │ 2\n  bad │ wide │ x\n\n  3 │ 4\n  5 │ 6\n",
  );
  assert.equal(afterBlank.match(/marksheet-visual-grid/g)?.length, 1);

  const sibling = renderer().parse(
    "- A │ B\n  1 │ 2\n  bad │ wide │ x\n- C │ D\n  3 │ 4\n",
  );
  assert.equal(sibling.match(/marksheet-visual-grid/g)?.length, 1);

  const reused = renderer();
  assert.doesNotMatch(reused.parse("A │ B\n1 │ 2 │ 3\n"), /marksheet-visual-grid/);
  assert.match(reused.parse("A │ B\n1 │ 2\n"), /marksheet-visual-grid/);

  for (const boundary of [
    '<script data-x="a │ b">\nx\n</script>\n',
    "<!-- a │ b -->\n",
  ]) {
    const afterHtml = renderer().parse(
      `A │ B\n1 │ 2\nbad │ wide │ x\n3 │ 4\n${boundary}C │ D\n5 │ 6\n`,
    );
    assert.equal(afterHtml.match(/marksheet-visual-grid/g)?.length, 1);
  }
});
