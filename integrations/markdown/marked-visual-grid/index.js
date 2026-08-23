import {
  DEFAULT_LIMITS,
  firstCsvRecordHasComma,
  hasVisualGridDelimiter,
  parseVisualGridRow,
} from "@marksheet/visual-grid";

const encoder = new TextEncoder();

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

function markdownBlockStart(source) {
  return /^(?: {0,3}(?:>{1}|#{1,6}(?:[ \t]|$)|(?:[*+-]|\d{1,9}[.)])(?:[ \t]|$)|`{3,}|~{3,})|(?: {4}|\t))/.test(source);
}

function tokenizeVisualGrid(source, limits) {
  if (/^(?: {4}|\t)/.test(source)) return null;

  const firstLine = physicalLine(source, 0);
  if (
    !firstLine
    || markdownBlockStart(firstLine.text)
    || firstCsvRecordHasComma(firstLine.text)
  ) return null;
  const first = parseVisualGridRow(firstLine.text, limits);
  if (!first) return null;
  if (limits.maxRows < 2) return null;

  const rows = [first];
  let offset = firstLine.next;
  let sourceBytes = encoder.encode(source.slice(0, offset)).length;
  if (sourceBytes > limits.maxSourceBytes) return null;
  while (offset < source.length) {
    const line = physicalLine(source, offset);
    if (!line) return null;
    if (line.text === "" || markdownBlockStart(line.text)) break;
    const row = parseVisualGridRow(line.text, limits);
    if (!row) {
      if (hasVisualGridDelimiter(line.text)) return null;
      break;
    }
    if (row.length !== first.length) return null;
    if (rows.length >= limits.maxRows) return null;
    sourceBytes += encoder.encode(source.slice(offset, line.next)).length;
    if (sourceBytes > limits.maxSourceBytes) return null;
    rows.push(row);
    offset = line.next;
  }

  if (rows.length < 2) return null;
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
