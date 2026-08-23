import {
  DEFAULT_LIMITS,
  firstCsvRecordHasComma,
  parseVisualGridRow,
} from "@marksheet/visual-grid";

function escapeHtml(value) {
  return value
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

function physicalLine(source, offset) {
  let end = offset;
  while (end < source.length && source[end] !== "\n" && source[end] !== "\r") end += 1;
  if (end < source.length && source[end] === "\r" && source[end + 1] !== "\n") return null;
  const next = end === source.length ? end : end + (source[end] === "\r" ? 2 : 1);
  return { text: source.slice(offset, end), next };
}

function tokenizeVisualGrid(source, limits) {
  if (/^(?: {4}|\t)/.test(source)) return null;

  const firstLine = physicalLine(source, 0);
  if (!firstLine || firstCsvRecordHasComma(firstLine.text)) return null;
  const first = parseVisualGridRow(firstLine.text, limits);
  if (!first) return null;

  const rows = [first];
  let offset = firstLine.next;
  while (offset < source.length && rows.length < limits.maxRows) {
    const line = physicalLine(source, offset);
    if (!line || line.text === "") break;
    const row = parseVisualGridRow(line.text, limits);
    if (!row) break;
    if (row.length !== first.length) return null;
    rows.push(row);
    offset = line.next;
  }

  if (rows.length < 2) return null;
  if (rows.length === limits.maxRows && offset < source.length) {
    const overflow = physicalLine(source, offset);
    if (overflow && overflow.text !== "" && parseVisualGridRow(overflow.text, limits)) return null;
  }
  return { raw: source.slice(0, offset), rows };
}

export default function marksheetVisualGrid(userOptions = {}) {
  const limits = { ...DEFAULT_LIMITS, ...userOptions };
  return {
    extensions: [{
      name: "marksheetVisualGrid",
      level: "block",
      tokenizer(source) {
        const token = tokenizeVisualGrid(source, limits);
        return token && { type: "marksheetVisualGrid", ...token };
      },
      renderer(token) {
        const rows = token.rows
          .map((row) => `<tr>${row.map((cell) => `<td>${escapeHtml(cell)}</td>`).join("")}</tr>\n`)
          .join("");
        return `<table class="marksheet-visual-grid"><tbody>\n${rows}</tbody></table>\n`;
      },
    }],
  };
}
