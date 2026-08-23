import {
  firstCsvRecordHasComma,
  hasVisualGridDelimiter,
  parseVisualGridRow,
  resolveVisualGridLimits,
} from "@marksheet/visual-grid";

const encoder = new TextEncoder();
const REJECTED_CANDIDATE = Symbol("rejected visual-grid candidate");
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
  return { text: source.slice(offset, end), next, terminated: end < source.length };
}

function encodedLineBytes(line) {
  // Marked normalizes CRLF before extension tokenizers run. Conservatively
  // charge two bytes for every remaining newline so the original spelling
  // cannot exceed maxSourceBytes after being normalized to LF.
  return encoder.encode(line.text).length + (line.terminated ? 2 : 0);
}

function markdownBlockStart(source) {
  return /^(?: {0,3}(?:>|#{1,6}(?:[ \t]|$)|(?:[*+-]|\d{1,9}[.)])(?:[ \t]|$)|`{3,}|~{3,})|(?: {4}|\t))/.test(source)
    || htmlBlockStart.test(source);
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
  if (!first) {
    return hasVisualGridDelimiter(firstLine.text) ? REJECTED_CANDIDATE : null;
  }
  if (limits.maxRows < 2) return REJECTED_CANDIDATE;

  const rows = [first];
  let offset = firstLine.next;
  let sourceBytes = encodedLineBytes(firstLine);
  if (sourceBytes > limits.maxSourceBytes) return REJECTED_CANDIDATE;
  while (offset < source.length) {
    const line = physicalLine(source, offset);
    if (!line) return REJECTED_CANDIDATE;
    if (line.text === "" || markdownBlockStart(line.text)) break;
    const row = parseVisualGridRow(line.text, limits);
    if (!row) {
      if (hasVisualGridDelimiter(line.text)) return REJECTED_CANDIDATE;
      break;
    }
    if (row.length !== first.length) return REJECTED_CANDIDATE;
    if (rows.length >= limits.maxRows) return REJECTED_CANDIDATE;
    sourceBytes += encodedLineBytes(line);
    if (sourceBytes > limits.maxSourceBytes) return REJECTED_CANDIDATE;
    rows.push(row);
    offset = line.next;
  }

  if (rows.length < 2) return null;
  return { raw: source.slice(0, offset), rows };
}

export default function marksheetVisualGrid(userOptions = {}) {
  const limits = resolveVisualGridLimits(userOptions);
  const rejectedScopes = new WeakSet();
  return {
    extensions: [{
      name: "marksheetVisualGrid",
      level: "block",
      tokenizer(source, tokens) {
        if (!limits) return undefined;
        if (rejectedScopes.has(tokens)) {
          const line = physicalLine(source, 0);
          if (line?.text === "") {
            if (/^\n[ \t]*\n/.test(source)) rejectedScopes.delete(tokens);
            return undefined;
          }
          if (
            line
            && !markdownBlockStart(line.text)
            && hasVisualGridDelimiter(line.text)
          ) return undefined;
          rejectedScopes.delete(tokens);
        }
        const token = tokenizeVisualGrid(source, limits);
        if (token === REJECTED_CANDIDATE) {
          rejectedScopes.add(tokens);
          return undefined;
        }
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
