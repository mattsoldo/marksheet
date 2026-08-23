"use strict";

function parseProtocol(stdout, version) {
  const value = JSON.parse(stdout);
  if (!value || value.version !== version) {
    throw new Error(`expected ${version} output from marksheet`);
  }
  return value;
}

function utf8ByteToUtf16Offset(text, byteOffset) {
  const bytes = Buffer.from(text, "utf8");
  const bounded = Math.max(0, Math.min(Number(byteOffset) || 0, bytes.length));
  return bytes.subarray(0, bounded).toString("utf8").length;
}

function columnName(index) {
  let value = index;
  let result = "";
  while (value > 0) {
    value -= 1;
    result = String.fromCharCode(65 + (value % 26)) + result;
    value = Math.floor(value / 26);
  }
  return result;
}

function coordinateParts(coordinate) {
  const match = /^([A-Z]+)([1-9][0-9]*)$/.exec(coordinate);
  if (!match) throw new Error(`invalid coordinate from marksheet: ${coordinate}`);
  let column = 0;
  for (const character of match[1]) column = column * 26 + character.charCodeAt(0) - 64;
  return { row: Number(match[2]), column };
}

function displayValue(value) {
  if (!value || value.kind === "blank") return "";
  if (Object.prototype.hasOwnProperty.call(value, "value")) return String(value.value);
  if (Object.prototype.hasOwnProperty.call(value, "code")) return String(value.code);
  return value.kind || "";
}

function previewGrid(calculation) {
  const populated = calculation.cells.filter((cell) => displayValue(cell.value) !== "");
  let rows = 1;
  let columns = 1;
  for (const cell of populated) {
    const coordinate = coordinateParts(cell.coordinate);
    rows = Math.max(rows, coordinate.row);
    columns = Math.max(columns, coordinate.column);
  }
  const grid = Array.from({ length: rows }, () => Array(columns).fill(""));
  for (const cell of populated) {
    const coordinate = coordinateParts(cell.coordinate);
    grid[coordinate.row - 1][coordinate.column - 1] = displayValue(cell.value);
  }
  return grid;
}

function escapeHtml(value) {
  return String(value)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

function previewHtml(fileName, sheet, range, calculation) {
  const rows = previewGrid(calculation);
  const body = rows.map((row, rowIndex) => `<tr><th>${rowIndex + 1}</th>${row.map((cell) => `<td>${escapeHtml(cell)}</td>`).join("")}</tr>`).join("");
  const columns = rows[0].map((_, index) => `<th>${columnName(index + 1)}</th>`).join("");
  return `<!doctype html><html><head><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'"><meta name="viewport" content="width=device-width"><style>body{color:var(--vscode-editor-foreground);background:var(--vscode-editor-background);font-family:var(--vscode-font-family);padding:1rem}h1{font-size:1rem}p{color:var(--vscode-descriptionForeground)}table{border-collapse:collapse;font-family:var(--vscode-editor-font-family);font-size:var(--vscode-editor-font-size)}th,td{border:1px solid var(--vscode-panel-border);padding:.25rem .5rem;min-width:4rem;white-space:pre}th{background:var(--vscode-editorGroupHeader-tabsBackground);color:var(--vscode-descriptionForeground);font-weight:normal}</style></head><body><h1>${escapeHtml(fileName)}</h1><p>${escapeHtml(sheet)} · ${escapeHtml(range)} · calculated preview</p><table><thead><tr><th></th>${columns}</tr></thead><tbody>${body}</tbody></table></body></html>`;
}

module.exports = {
  columnName,
  parseProtocol,
  previewGrid,
  previewHtml,
  utf8ByteToUtf16Offset,
};
