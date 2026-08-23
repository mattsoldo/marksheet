export const DEFAULT_LIMITS = Object.freeze({
  maxSourceBytes: 8 * 1024 * 1024,
  maxRows: 4096,
  maxColumns: 4096,
  maxCellBytes: 1024 * 1024,
});

const encoder = new TextEncoder();

export function resolveVisualGridLimits(options = {}) {
  const configured = options ?? {};
  const limits = {};
  for (const name of Object.keys(DEFAULT_LIMITS)) {
    const value = configured[name] === undefined ? DEFAULT_LIMITS[name] : configured[name];
    if (!Number.isSafeInteger(value) || value < 0) return null;
    limits[name] = value;
  }
  return limits;
}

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

function jsonCellBoundary(source, segmentStart) {
  let tokenStart = segmentStart;
  while (tokenStart < source.length && horizontal(source[tokenStart])) tokenStart += 1;
  if (source[tokenStart] !== '"') return null;

  const tokenEnd = jsonStringEnd(source, tokenStart);
  if (tokenEnd === null) return null;
  let after = tokenEnd;
  while (after < source.length && horizontal(source[after])) after += 1;
  if (after === source.length) return { delimiter: null };
  return qualifiedBar(source, after) ? { delimiter: after } : null;
}

export function firstCsvRecordHasComma(source) {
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

function nextDelimiter(source, segmentStart) {
  const jsonBoundary = jsonCellBoundary(source, segmentStart);
  if (jsonBoundary !== null) return jsonBoundary.delimiter;

  let tokenStart = segmentStart;
  while (tokenStart < source.length && horizontal(source[tokenStart])) tokenStart += 1;
  let cursor = segmentStart;
  while (cursor < source.length) {
    if (cursor === tokenStart && source[cursor] === '"') {
      const end = rfcQuotedFieldEnd(source, cursor);
      if (end !== null) {
        cursor = end;
        continue;
      }
    }
    if (qualifiedBar(source, cursor)) return cursor;
    cursor += 1;
  }
  return null;
}

function delimiterOffsets(source, maxColumns) {
  const offsets = [];
  let segmentStart = 0;
  while (segmentStart <= source.length) {
    const delimiter = nextDelimiter(source, segmentStart);
    if (delimiter === null) break;
    offsets.push(delimiter);
    if (offsets.length >= maxColumns) return null;
    segmentStart = delimiter + 1;
  }
  return offsets;
}

export function hasVisualGridDelimiter(source) {
  return nextDelimiter(source, 0) !== null;
}

function decodeCell(segment, maxCellBytes) {
  if (segment.length > maxCellBytes || encoder.encode(segment).length > maxCellBytes) return null;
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
  const limits = resolveVisualGridLimits(options);
  if (!limits) return null;
  if (source.length > limits.maxSourceBytes || encoder.encode(source).length > limits.maxSourceBytes) {
    return null;
  }
  const offsets = delimiterOffsets(source, limits.maxColumns);
  if (!offsets || offsets.length === 0) return null;
  const cells = [];
  let start = 0;
  for (let index = 0; index <= offsets.length; index += 1) {
    const end = index === offsets.length ? source.length : offsets[index];
    const decoded = decodeCell(source.slice(start, end), limits.maxCellBytes);
    if (decoded === null) return null;
    cells.push(decoded);
    start = end + 1;
  }
  return cells.length <= limits.maxColumns ? cells : null;
}

export function parseVisualGrid(source, options = {}) {
  const limits = resolveVisualGridLimits(options);
  if (!limits) return null;
  if (source.length > limits.maxSourceBytes || encoder.encode(source).length > limits.maxSourceBytes) {
    return null;
  }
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
