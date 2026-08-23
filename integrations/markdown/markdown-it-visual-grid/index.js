import {
  firstCsvRecordHasComma,
  hasVisualGridDelimiter,
  parseVisualGrid,
  parseVisualGridRow,
  resolveVisualGridLimits,
} from "@marksheet/visual-grid";

export { parseVisualGrid, parseVisualGridRow } from "@marksheet/visual-grid";

const encoder = new TextEncoder();
const htmlBlockStart = new RegExp(
  "^ {0,3}(?:<!--|<\\?|<![A-Z]|<!\\[CDATA\\[|"
    + "</?(?:address|article|aside|base|basefont|blockquote|body|caption|center|"
    + "col|colgroup|dd|details|dialog|dir|div|dl|dt|fieldset|figcaption|figure|"
    + "footer|form|frame|frameset|h[1-6]|head|header|hr|html|iframe|legend|li|"
    + "link|main|menu|menuitem|meta|nav|noframes|ol|optgroup|option|p|param|"
    + "pre|script|search|section|style|summary|table|tbody|td|tfoot|th|thead|"
    + "title|tr|track|ul)(?:[ \\t]|/?>|$)|<(?:script|pre|style|textarea)(?:[ \\t]|>|$))",
  "i",
);

function encodedLineBytes(state, line, source) {
  let bytes = encoder.encode(source).length;
  const ending = state.src.slice(state.eMarks[line], state.eMarks[line] + 2);
  // markdown-it normalizes line endings before block rules run. Count every
  // retained newline as the largest admitted spelling so CRLF cannot bypass
  // a byte limit merely because the host changed it to LF first.
  if (ending.startsWith("\n") || ending.startsWith("\r")) bytes += 2;
  return bytes;
}

function markdownBlockStart(source, htmlEnabled) {
  return /^(?: {0,3}(?:>|#{1,6}(?:[ \t]|$)|(?:[*+-]|\d{1,9}[.)])(?:[ \t]|$)|`{3,}|~{3,})|(?: {4}|\t))/.test(source)
    || (htmlEnabled && htmlBlockStart.test(source));
}

function visualGridRule(options) {
  function visualGrid(state, startLine, endLine, silent) {
    if (!options) return false;
    if (state.sCount[startLine] - state.blkIndent >= 4) return false;
    const rowSource = (line) => state.src.slice(
      state.bMarks[line] + state.tShift[line],
      state.eMarks[line],
    );
    const firstSource = rowSource(startLine);
    const htmlEnabled = state.md.options.html;
    if (markdownBlockStart(firstSource, htmlEnabled) || firstCsvRecordHasComma(firstSource)) {
      return false;
    }
    if (
      (state.parentType === "root" || state.parentType === "paragraph")
      && startLine > 0
      && !state.isEmpty(startLine - 1)
      && state.sCount[startLine - 1] >= state.blkIndent
      && !markdownBlockStart(rowSource(startLine - 1), htmlEnabled)
      && hasVisualGridDelimiter(rowSource(startLine - 1))
    ) return false;
    const first = parseVisualGridRow(firstSource, options);
    if (!first) return false;
    if (options.maxRows < 2) return false;

    const rows = [first];
    let sourceBytes = encodedLineBytes(state, startLine, firstSource);
    if (sourceBytes > options.maxSourceBytes) return false;
    let nextLine = startLine + 1;
    while (nextLine < endLine) {
      if (state.isEmpty(nextLine)) break;
      if (state.sCount[nextLine] - state.blkIndent >= 4) break;
      const source = rowSource(nextLine);
      if (markdownBlockStart(source, htmlEnabled)) break;
      const row = parseVisualGridRow(source, options);
      if (!row) {
        if (hasVisualGridDelimiter(source)) return false;
        break;
      }
      if (row.length !== first.length) return false;
      if (rows.length >= options.maxRows) return false;
      sourceBytes += encodedLineBytes(state, nextLine, source);
      if (sourceBytes > options.maxSourceBytes) return false;
      rows.push(row);
      nextLine += 1;
    }
    if (rows.length < 2) return false;
    if (silent) return true;

    let token = state.push("visual_grid_open", "table", 1);
    token.map = [startLine, nextLine];
    state.push("visual_grid_body_open", "tbody", 1);
    for (const row of rows) {
      state.push("visual_grid_row_open", "tr", 1);
      for (const cell of row) {
        token = state.push("visual_grid_cell", "td", 0);
        token.content = cell;
      }
      state.push("visual_grid_row_close", "tr", -1);
    }
    state.push("visual_grid_body_close", "tbody", -1);
    state.push("visual_grid_close", "table", -1);
    state.line = nextLine;
    return true;
  }
  return visualGrid;
}

export default function marksheetVisualGrid(markdown, userOptions = {}) {
  const options = resolveVisualGridLimits(userOptions);
  markdown.block.ruler.before("paragraph", "marksheet_visual_grid", visualGridRule(options), {
    alt: ["paragraph", "reference", "blockquote", "list"],
  });
  markdown.renderer.rules.visual_grid_open = () => '<table class="marksheet-visual-grid"><tbody>\n';
  markdown.renderer.rules.visual_grid_body_open = () => "";
  markdown.renderer.rules.visual_grid_row_open = () => "<tr>";
  markdown.renderer.rules.visual_grid_cell = (tokens, index) => `<td>${markdown.utils.escapeHtml(tokens[index].content)}</td>`;
  markdown.renderer.rules.visual_grid_row_close = () => "</tr>\n";
  markdown.renderer.rules.visual_grid_body_close = () => "</tbody>";
  markdown.renderer.rules.visual_grid_close = () => "</table>\n";
}
