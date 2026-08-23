const DEFAULT_LIMITS = Object.freeze({
  maxRows: 4096,
  maxColumns: 4096,
  maxCellBytes: 1024 * 1024,
});

const encoder = new TextEncoder();

function horizontal(character) {
  return character === " " || character === "\t";
}

function qualifiedBar(source, index) {
  return source[index] === "│"
    && (index === 0 || horizontal(source[index - 1]))
    && (index + 1 === source.length || horizontal(source[index + 1]));
}

function validUnicodeScalarString(value) {
  for (let index = 0; index < value.length; index += 1) {
    const unit = value.charCodeAt(index);
    if (unit >= 0xd800 && unit <= 0xdbff) {
      const next = value.charCodeAt(index + 1);
      if (!(next >= 0xdc00 && next <= 0xdfff)) return false;
      index += 1;
    } else if (unit >= 0xdc00 && unit <= 0xdfff) {
      return false;
    }
  }
  return true;
}

function jsonStringEnd(source, start) {
  if (source[start] !== '"') return null;
  let escaped = false;
  for (let index = start + 1; index < source.length; index += 1) {
    const character = source[index];
    if (escaped) {
      escaped = false;
    } else if (character === "\\") {
      escaped = true;
    } else if (character === '"') {
      const spelling = source.slice(start, index + 1);
      try {
        const decoded = JSON.parse(spelling);
        return typeof decoded === "string" && validUnicodeScalarString(decoded) ? index + 1 : null;
      } catch {
        return null;
      }
    }
  }
  return null;
}

function rfcQuotedFieldEnd(source, start) {
  if (source[start] !== '"') return null;
  let cursor = start + 1;
  while (cursor < source.length) {
    if (source[cursor] !== '"') {
      cursor += 1;
    } else if (source[cursor + 1] === '"') {
      cursor += 2;
    } else {
      cursor += 1;
      return cursor === source.length || source[cursor] === "," ? cursor : null;
    }
  }
  return null;
}

function firstCsvRecordHasComma(source) {
  let cursor = 0;
  let comma = false;
  while (true) {
    if (cursor >= source.length) return comma;
    if (source[cursor] === '"') {
      cursor += 1;
      let closed = false;
      while (cursor < source.length) {
        if (source[cursor] !== '"') {
          cursor += 1;
        } else if (source[cursor + 1] === '"') {
          cursor += 2;
        } else {
          cursor += 1;
          closed = true;
          break;
        }
      }
      if (!closed) return false;
    } else {
      while (cursor < source.length && source[cursor] !== ",") {
        if (source[cursor] === '"') return false;
        cursor += 1;
      }
    }
    if (cursor === source.length) return comma;
    if (source[cursor] !== ",") return false;
    comma = true;
    cursor += 1;
  }
}

function delimiterOffsets(source) {
  const offsets = [];
  let segmentStart = 0;
  let cursor = 0;
  while (cursor < source.length) {
    let tokenStart = segmentStart;
    while (tokenStart < source.length && horizontal(source[tokenStart])) tokenStart += 1;
    if (cursor === tokenStart && source[cursor] === '"') {
      const end = jsonStringEnd(source, cursor) ?? rfcQuotedFieldEnd(source, cursor);
      if (end !== null) {
        cursor = end;
        continue;
      }
    }
    if (qualifiedBar(source, cursor)) {
      offsets.push(cursor);
      segmentStart = cursor + 1;
    }
    cursor += 1;
  }
  return offsets;
}

function decodeCell(segment, maxCellBytes) {
  if (encoder.encode(segment).length > maxCellBytes) return null;
  const token = segment.replace(/^[ \t]+|[ \t]+$/g, "");
  if (!token.startsWith('"')) return token;
  try {
    const decoded = JSON.parse(token);
    return typeof decoded === "string" && validUnicodeScalarString(decoded) ? decoded : null;
  } catch {
    return null;
  }
}

export function parseVisualGridRow(source, options = {}) {
  const limits = { ...DEFAULT_LIMITS, ...options };
  const offsets = delimiterOffsets(source);
  if (offsets.length === 0) return null;
  const cells = [];
  let start = 0;
  for (const end of [...offsets, source.length]) {
    const decoded = decodeCell(source.slice(start, end), limits.maxCellBytes);
    if (decoded === null) return null;
    cells.push(decoded);
    start = end + 1;
  }
  return cells.length <= limits.maxColumns ? cells : null;
}

export function parseVisualGrid(source, options = {}) {
  const limits = { ...DEFAULT_LIMITS, ...options };
  let lineCount = 1;
  for (let index = 0; index < source.length; index += 1) {
    if (source[index] === "\r" && source[index + 1] !== "\n") return null;
    if (source[index] === "\n") {
      lineCount += 1;
      if (lineCount > limits.maxRows + 1) return null;
    }
  }
  const lines = source.replace(/\r\n/g, "\n").split("\n");
  if (lines.at(-1) === "") lines.pop();
  if (lines.length < 2 || lines.length > limits.maxRows) return null;
  if (firstCsvRecordHasComma(lines[0])) return null;
  const rows = lines.map((line) => parseVisualGridRow(line, limits));
  if (rows.some((row) => row === null)) return null;
  const width = rows[0].length;
  return rows.every((row) => row.length === width) ? rows : null;
}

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
