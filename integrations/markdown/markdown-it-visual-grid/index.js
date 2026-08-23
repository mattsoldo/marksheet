import {
  DEFAULT_LIMITS,
  firstCsvRecordHasComma,
  parseVisualGrid,
  parseVisualGridRow,
} from "@marksheet/visual-grid";

export { parseVisualGrid, parseVisualGridRow } from "@marksheet/visual-grid";

function visualGridRule(options) {
  return function visualGrid(state, startLine, endLine, silent) {
    if (state.sCount[startLine] - state.blkIndent >= 4) return false;
    const rowSource = (line) => state.src.slice(
      state.bMarks[line] + state.tShift[line],
      state.eMarks[line],
    );
    const firstSource = rowSource(startLine);
    if (firstCsvRecordHasComma(firstSource)) return false;
    const first = parseVisualGridRow(firstSource, options);
    if (!first) return false;

    const rows = [first];
    let nextLine = startLine + 1;
    while (nextLine < endLine && rows.length < options.maxRows) {
      if (state.isEmpty(nextLine)) break;
      const source = rowSource(nextLine);
      const row = parseVisualGridRow(source, options);
      if (!row) break;
      if (row.length !== first.length) return false;
      rows.push(row);
      nextLine += 1;
    }
    if (rows.length === options.maxRows && nextLine < endLine && !state.isEmpty(nextLine)) {
      const overflowRow = parseVisualGridRow(rowSource(nextLine), options);
      if (overflowRow) return false;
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
  };
}

export default function marksheetVisualGrid(markdown, userOptions = {}) {
  const options = { ...DEFAULT_LIMITS, ...userOptions };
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
