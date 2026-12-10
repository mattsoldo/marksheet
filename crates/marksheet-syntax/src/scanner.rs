//! Bytewise scanner for outer Marksheet syntax and embedded CSV.

use crate::cst::{
    AlignedField, AlignedGrid, AlignedRecord, BareCsv, Cst, CsvBlock, CsvField, CsvKind, CsvRecord,
    Directive, ExtensionBlock, Line, MarkdownAlignment, MarkdownDelimiterField,
    MarkdownDelimiterRecord, MarkdownField, MarkdownRecord, MarkdownTable, Node, Span,
};
use crate::diagnostic::error;
use crate::{DiagnosticCollector, SourceForm, SyntaxLimits};
use marksheet_model::{BlockEncoding, Coordinate, TableId};

pub(crate) struct ScanResult {
    pub cst: Cst,
    pub source_form: SourceForm,
}

pub(crate) fn scan(
    source: &[u8],
    limits: &SyntaxLimits,
    diagnostics: &mut DiagnosticCollector,
) -> ScanResult {
    if limits
        .max_input_bytes
        .is_some_and(|maximum| source.len() > maximum)
    {
        let maximum = limits.max_input_bytes.expect("checked above");
        diagnostics.resource_limit(
            "MS1101",
            format!("syntax input exceeds the limit of {maximum} bytes"),
            Span::new(maximum.min(source.len()), source.len()),
        );
        return empty_scan(source, source_form_before_admission(source));
    }
    if let Some(maximum) = limits.max_physical_lines {
        if let Some(excess) = first_excess_physical_line(source, maximum) {
            diagnostics.resource_limit(
                "MS1101",
                format!("syntax input exceeds the limit of {maximum} physical lines"),
                excess,
            );
            return empty_scan(source, source_form_before_admission(source));
        }
    }

    let source_form = detect_source_form(source);

    let mut scanner = Scanner {
        source,
        limits,
        offset: 0,
        nodes: Vec::new(),
        diagnostics,
        csv_cells: 0,
    };

    // The marker after a BOM still selects the rich grammar for useful
    // recovery, but a BOM is never valid Marksheet source, including bare
    // CSV.  It remains in the lossless source and first-field spelling.
    if source.starts_with(&[0xef, 0xbb, 0xbf]) {
        scanner.diagnostics.push(error(
            "MS1002",
            "UTF-8 byte-order marks are not permitted",
            Span::new(0, 3),
        ));
    }
    if !scanner.diagnostics.is_terminal() {
        if let Err(utf8_error) = std::str::from_utf8(source) {
            let start = utf8_error.valid_up_to();
            let end = utf8_error
                .error_len()
                .map_or(source.len(), |len| start + len);
            scanner.diagnostics.push(error(
                "MS1003",
                "document is not valid UTF-8",
                Span::new(start, end),
            ));
        }
    }

    if !scanner.diagnostics.is_terminal() {
        match source_form {
            SourceForm::Extended => scanner.run(),
            SourceForm::AlignedGrid => scanner.scan_aligned_grid(),
            SourceForm::MarkdownTable => scanner.scan_markdown_table(),
            SourceForm::BareCsv => scanner.scan_bare_csv(),
        }
    }
    ScanResult {
        cst: Cst {
            nodes: scanner.nodes,
            span: Span::new(0, source.len()),
        },
        source_form,
    }
}

/// Returns the only source form that can be recognized without scanning an
/// unadmitted payload. A resource-limited document never exposes a workbook,
/// so markerless input retains the neutral CSV recovery profile until a host
/// retries it with sufficient limits.
fn source_form_before_admission(source: &[u8]) -> SourceForm {
    if is_extended_document(source) {
        SourceForm::Extended
    } else {
        SourceForm::BareCsv
    }
}

/// Content, not a filename extension, selects the rich grammar.  A BOM is
/// considered only for detecting an attempted rich document so that it can be
/// diagnosed there; it remains CSV data for every other input.
fn is_extended_document(source: &[u8]) -> bool {
    source
        .strip_prefix(&[0xef, 0xbb, 0xbf])
        .unwrap_or(source)
        .starts_with(b"#!marksheet")
}

/// Selects the content-defined source form.  This precedence is observable:
/// a malformed rich header never falls through to aligned or CSV, and the
/// markerless aligned signature is considered only after rich selection.
pub(crate) fn detect_source_form(source: &[u8]) -> SourceForm {
    if is_extended_document(source) {
        SourceForm::Extended
    } else if is_aligned_grid_document(source) {
        SourceForm::AlignedGrid
    } else if is_markdown_table_document(source) {
        SourceForm::MarkdownTable
    } else {
        SourceForm::BareCsv
    }
}

fn is_aligned_grid_document(source: &[u8]) -> bool {
    let start = usize::from(source.starts_with(&[0xef, 0xbb, 0xbf])) * 3;
    if start >= source.len() {
        return false;
    }
    // A valid CSV record with an actual comma is ordinary CSV, even if one
    // field contains a delimiter-shaped bar. This retains the documented
    // narrow collision: only a one-column CSV record can be reinterpreted as
    // an aligned grid. Grid authors can JSON-quote a comma-containing cell.
    if first_csv_record_has_comma(source, start) {
        return false;
    }
    let line = physical_line(source, start);
    has_aligned_delimiter(source, line.content)
}

/// Returns whether the first RFC 4180-style CSV record is well-formed and
/// contains a comma delimiter. The parser's regular CSV diagnostics remain
/// authoritative; this allocation-free pass only makes source-form selection
/// conservative for otherwise valid multi-column CSV.
///
/// Quoted fields may span physical lines. A lone CR, a quote in an unquoted
/// field, or bytes after a closing quote make the record ineligible for CSV
/// precedence, allowing the aligned detector to recover malformed candidates.
fn first_csv_record_has_comma(source: &[u8], mut cursor: usize) -> bool {
    let mut has_comma = false;
    loop {
        if cursor >= source.len() {
            return has_comma;
        }
        if source[cursor] == b'"' {
            cursor += 1;
            let mut closed = false;
            while cursor < source.len() {
                match source[cursor] {
                    b'"' if source.get(cursor + 1) == Some(&b'"') => cursor += 2,
                    b'"' => {
                        cursor += 1;
                        closed = true;
                        break;
                    }
                    b'\r' if source.get(cursor + 1) != Some(&b'\n') => return false,
                    _ => cursor += 1,
                }
            }
            if !closed {
                return false;
            }
        } else {
            while cursor < source.len() && !matches!(source[cursor], b',' | b'\n' | b'\r') {
                if source[cursor] == b'"' {
                    return false;
                }
                cursor += 1;
            }
        }

        match source.get(cursor) {
            None | Some(b'\n') => return has_comma,
            Some(b',') => {
                has_comma = true;
                cursor += 1;
            }
            Some(b'\r') if source.get(cursor + 1) == Some(&b'\n') => return has_comma,
            Some(_) => return false,
        }
    }
}

pub(crate) fn is_markdown_table_document(source: &[u8]) -> bool {
    let start = usize::from(source.starts_with(&[0xef, 0xbb, 0xbf])) * 3;
    if start >= source.len() {
        return false;
    }
    let header = physical_line(source, start);
    if header.span.end >= source.len() {
        return false;
    }
    let delimiter = physical_line(source, header.span.end);
    let Some(header_width) = visit_markdown_fields(source, header.content, |_| true) else {
        return false;
    };
    if header_width < 2 {
        return false;
    }
    visit_markdown_fields(source, delimiter.content, |field| {
        markdown_alignment(&source[trim_horizontal(source, field).range()]).is_some()
    }) == Some(header_width)
}

/// Tests only the first structural boundary without retaining every boundary
/// in a potentially huge first row. Full parsing collects delimiters only
/// after configured input and line limits have admitted the document.
fn has_aligned_delimiter(source: &[u8], content: Span) -> bool {
    match valid_aligned_json_cell(source, content.start, content.end) {
        Some(AlignedJsonCellEnd::RowEdge) => return false,
        Some(AlignedJsonCellEnd::Delimiter(_)) => return true,
        None => {}
    }

    // RFC-quoted CSV fields may themselves contain a qualified U+2502. Keep a
    // quoted region opaque only after confirming its legal close; malformed
    // quoting must not hide the aligned signature. This preserves valid CSV
    // without giving ordinary commas priority over an authored delimiter.
    let mut cursor = content.start;
    let mut csv_field_start = true;
    while cursor < content.end {
        if source[cursor] == b'"' && csv_field_start {
            if let Some(after_quote) = valid_rfc_quoted_field_end(source, cursor) {
                cursor = after_quote;
                csv_field_start = false;
                continue;
            }
        }
        if qualified_aligned_delimiter(source, cursor, content) {
            return true;
        }
        csv_field_start = source[cursor] == b',';
        cursor += 1;
    }
    false
}

/// Returns the byte after a legal closing quote for an RFC 4180 field. The
/// scanner intentionally does not provisionally shield an unterminated or
/// otherwise malformed quote. A multiline field may extend beyond the first
/// physical row even though only that row supplies aligned-grid candidates.
fn valid_rfc_quoted_field_end(source: &[u8], start: usize) -> Option<usize> {
    let mut cursor = start.checked_add(1)?;
    while cursor < source.len() {
        if source[cursor] == b'\r' && source.get(cursor + 1) != Some(&b'\n') {
            return None;
        }
        if source[cursor] != b'"' {
            cursor += 1;
            continue;
        }
        if source.get(cursor + 1) == Some(&b'"') {
            cursor += 2;
            continue;
        }
        let after = cursor + 1;
        return (after == source.len()
            || matches!(source.get(after), Some(b',' | b'\n'))
            || (source.get(after) == Some(&b'\r') && source.get(after + 1) == Some(&b'\n')))
        .then_some(after);
    }
    None
}

fn empty_scan(source: &[u8], source_form: SourceForm) -> ScanResult {
    ScanResult {
        cst: Cst {
            nodes: Vec::new(),
            span: Span::new(0, source.len()),
        },
        source_form,
    }
}

fn first_excess_physical_line(source: &[u8], maximum: usize) -> Option<Span> {
    let mut offset = 0;
    let mut lines = 0;
    while offset < source.len() {
        let line = physical_line(source, offset);
        if lines == maximum {
            return Some(line.span);
        }
        lines = lines.saturating_add(1);
        offset = line.span.end;
    }
    None
}

struct Scanner<'source, 'diagnostics> {
    source: &'source [u8],
    limits: &'source SyntaxLimits,
    offset: usize,
    nodes: Vec<Node>,
    diagnostics: &'diagnostics mut DiagnosticCollector,
    csv_cells: usize,
}

impl Scanner<'_, '_> {
    fn run(&mut self) {
        let mut first = true;
        while self.offset < self.source.len() && !self.diagnostics.is_terminal() {
            let line = physical_line(self.source, self.offset);
            if !self.diagnose_line_ending(line) {
                break;
            }
            let content = &self.source[line.content.range()];

            if first && content.starts_with(b"#!marksheet") {
                self.nodes.push(Node::Header(line));
                self.offset = line.span.end;
            } else if content.is_empty() {
                self.nodes.push(Node::Blank(line));
                self.offset = line.span.end;
            } else if content.starts_with(b"#") {
                self.nodes.push(Node::Comment(line));
                self.offset = line.span.end;
            } else if content.starts_with(b"@") {
                let directive = split_directive(line, self.source);
                let name = &self.source[directive.name.range()];
                if name == b"block" || name == b"table" {
                    self.scan_csv(
                        directive,
                        if name == b"block" {
                            CsvKind::Block
                        } else {
                            CsvKind::Table
                        },
                    );
                } else if name == b"extension" {
                    self.scan_extension(directive);
                } else {
                    self.nodes.push(Node::Directive(directive));
                    self.offset = line.span.end;
                }
            } else {
                self.diagnostics.push(error(
                    "MS1101",
                    "expected a directive, comment, or blank line",
                    line.content,
                ));
                if self.diagnostics.is_terminal() {
                    break;
                }
                self.nodes.push(Node::Recovery(line));
                self.offset = line.span.end;
            }
            first = false;
        }
    }

    fn scan_bare_csv(&mut self) {
        let body = Span::new(0, self.source.len());
        let mut retain_limited_container = false;
        let records =
            if self.limits.max_csv_field_bytes.is_none() && self.limits.max_csv_cells.is_none() {
                parse_csv(self.source, body, b',', self.diagnostics).0
            } else if let Err(limit) =
                check_csv_limits(self.source, body, b',', self.limits, &mut self.csv_cells)
            {
                self.diagnostics
                    .resource_limit("MS1102", limit.message, limit.span);
                retain_limited_container = true;
                Vec::new()
            } else {
                parse_csv(self.source, body, b',', self.diagnostics).0
            };
        if self.diagnostics.is_terminal() && !retain_limited_container {
            return;
        }
        self.nodes.push(Node::BareCsv(BareCsv {
            body,
            records,
            span: body,
        }));
        self.offset = self.source.len();
    }

    fn scan_aligned_grid(&mut self) {
        let body = Span::new(0, self.source.len());
        let mut retain_limited_container = false;
        let records =
            if self.limits.max_csv_field_bytes.is_none() && self.limits.max_csv_cells.is_none() {
                parse_aligned_grid(self.source, body, self.diagnostics)
            } else if let Err(limit) =
                check_aligned_grid_limits(self.source, body, self.limits, &mut self.csv_cells)
            {
                self.diagnostics
                    .resource_limit("MS1102", limit.message, limit.span);
                retain_limited_container = true;
                Vec::new()
            } else {
                parse_aligned_grid(self.source, body, self.diagnostics)
            };
        if self.diagnostics.is_terminal() && !retain_limited_container {
            return;
        }
        self.nodes.push(Node::AlignedGrid(AlignedGrid {
            body,
            records,
            span: body,
        }));
        self.offset = self.source.len();
    }

    fn scan_markdown_table(&mut self) {
        let body = Span::new(0, self.source.len());
        let mut retain_limited_container = false;
        let parsed =
            if self.limits.max_csv_field_bytes.is_none() && self.limits.max_csv_cells.is_none() {
                parse_markdown_table(self.source, body, self.diagnostics)
            } else if let Err(limit) =
                check_markdown_table_limits(self.source, body, self.limits, &mut self.csv_cells)
            {
                self.diagnostics
                    .resource_limit("MS1102", limit.message, limit.span);
                retain_limited_container = true;
                None
            } else {
                parse_markdown_table(self.source, body, self.diagnostics)
            };
        if self.diagnostics.is_terminal() && !retain_limited_container {
            return;
        }
        let (header, delimiter, records) = parsed.map_or((None, None, Vec::new()), |parsed| {
            (Some(parsed.0), Some(parsed.1), parsed.2)
        });
        self.nodes.push(Node::MarkdownTable(MarkdownTable {
            body,
            header,
            delimiter,
            records,
            span: body,
        }));
        self.offset = self.source.len();
    }

    /// Only LF and CRLF are valid line endings, so a lone carriage return is an
    /// error rather than a third spelling that canonical output would silently
    /// rewrite. The CSV layer reports the same problem for records.
    fn diagnose_line_ending(&mut self, line: Line) -> bool {
        if &self.source[line.newline.range()] == b"\r" {
            self.diagnostics.push(error(
                "MS1004",
                "bare carriage return is not a valid line ending",
                line.newline,
            ));
        }
        !self.diagnostics.is_terminal()
    }

    fn scan_csv(&mut self, directive: Directive, kind: CsvKind) {
        let block_start = directive.line.span.start;
        let body_start = directive.line.span.end;
        let encoding = block_encoding(self.source, directive.arguments);
        let delimiter = encoding.delimiter();
        // Once a recognized CSV-bearing directive has a malformed header, its
        // body is recovery-owned.  In particular, an unterminated quote in
        // that body must not make an exact `@end` look like CSV data and leak
        // directive-looking lines into the outer scanner.  Lowering still
        // owns the header diagnostic; scanning only chooses a safe boundary.
        let (body_end, terminator) = if csv_header_requires_recovery(self.source, &directive, kind)
        {
            find_csv_recovery_terminator(self.source, body_start)
        } else {
            find_csv_terminator(self.source, body_start, delimiter)
        };
        let body = Span::new(body_start, body_end);
        let mut retain_limited_container = false;
        let (records, malformed_csv) =
            if self.limits.max_csv_field_bytes.is_none() && self.limits.max_csv_cells.is_none() {
                parse_csv(self.source, body, delimiter, self.diagnostics)
            } else if let Err(limit) = check_csv_limits(
                self.source,
                body,
                delimiter,
                self.limits,
                &mut self.csv_cells,
            ) {
                self.diagnostics
                    .resource_limit("MS1102", limit.message, limit.span);
                retain_limited_container = true;
                (Vec::new(), false)
            } else {
                parse_csv(self.source, body, delimiter, self.diagnostics)
            };
        if self.diagnostics.is_terminal() && !retain_limited_container {
            return;
        }
        if !self.diagnostics.is_terminal() && terminator.is_none() && !malformed_csv {
            self.diagnostics.push(error(
                "MS1102",
                "CSV block is missing its @end terminator",
                directive.line.content,
            ));
        }
        if self.diagnostics.is_terminal() && !retain_limited_container {
            return;
        }
        if !self.diagnostics.is_terminal() {
            if let Some(terminator) = terminator {
                if !self.diagnose_line_ending(terminator) {
                    return;
                }
            }
        }
        let end = terminator.map_or(self.source.len(), |line| line.span.end);
        self.nodes.push(Node::CsvBlock(CsvBlock {
            kind,
            encoding,
            directive,
            body,
            records,
            terminator,
            span: Span::new(block_start, end),
        }));
        self.offset = end;
    }

    fn scan_extension(&mut self, directive: Directive) {
        let extension_start = directive.line.span.start;
        let payload_start = directive.line.span.end;
        // SPEC section 17 makes the payload opaque and SPEC section 18 item 12
        // normalizes only CRLF inside it, so a lone carriage return between the
        // directive and `@end` is payload data rather than a line ending the
        // scanner may reject. Only the surrounding structural lines are checked.
        let (payload_end, terminator) = find_exact_terminator(self.source, payload_start);
        if terminator.is_none() {
            self.diagnostics.push(error(
                "MS1101",
                "extension body is missing its @end terminator",
                directive.line.content,
            ));
        }
        if self.diagnostics.is_terminal() {
            return;
        }
        if let Some(terminator) = terminator {
            if !self.diagnose_line_ending(terminator) {
                return;
            }
        }
        let end = terminator.map_or(self.source.len(), |line| line.span.end);
        self.nodes.push(Node::Extension(ExtensionBlock {
            directive,
            payload: Span::new(payload_start, payload_end),
            terminator,
            span: Span::new(extension_start, end),
        }));
        self.offset = end;
    }
}

fn physical_line(source: &[u8], start: usize) -> Line {
    let mut cursor = start;
    while cursor < source.len() && source[cursor] != b'\n' && source[cursor] != b'\r' {
        cursor += 1;
    }
    let content_end = cursor;
    if cursor < source.len() {
        if source[cursor] == b'\r' && source.get(cursor + 1) == Some(&b'\n') {
            cursor += 2;
        } else {
            cursor += 1;
        }
    }
    Line {
        span: Span::new(start, cursor),
        content: Span::new(start, content_end),
        newline: Span::new(content_end, cursor),
    }
}

fn split_directive(line: Line, source: &[u8]) -> Directive {
    let mut cursor = line.content.start + 1;
    // The directive name occupies the entire non-separator run.  Stopping at
    // the end of a lowercase prefix would misclassify `@blockA1` as `@block`
    // and let malformed input consume the following CSV body.
    while cursor < line.content.end && !source[cursor].is_ascii_whitespace() {
        cursor += 1;
    }
    let name = Span::new(line.content.start + 1, cursor);
    while cursor < line.content.end && source[cursor] == b' ' {
        cursor += 1;
    }
    Directive {
        line,
        name,
        arguments: Span::new(cursor, line.content.end),
    }
}

fn find_exact_terminator(source: &[u8], start: usize) -> (usize, Option<Line>) {
    let mut cursor = start;
    while cursor < source.len() {
        let line = extension_payload_line(source, cursor);
        if &source[line.content.range()] == b"@end" {
            return (line.span.start, Some(line));
        }
        cursor = line.span.end;
    }
    (source.len(), None)
}

/// Split opaque extension payloads only at the structural line endings the
/// format recognizes. A lone carriage return remains payload data, including
/// when the following bytes happen to spell `@end`.
fn extension_payload_line(source: &[u8], start: usize) -> Line {
    let line_feed = source[start..]
        .iter()
        .position(|byte| *byte == b'\n')
        .map(|relative| start + relative);
    let span_end = line_feed.map_or(source.len(), |offset| offset + 1);
    let content_end = line_feed.map_or(source.len(), |offset| {
        if source.get(offset.wrapping_sub(1)) == Some(&b'\r') {
            offset - 1
        } else {
            offset
        }
    });
    Line {
        span: Span::new(start, span_end),
        content: Span::new(start, content_end),
        newline: Span::new(content_end, span_end),
    }
}

/// Locate `@end` while deliberately tracking only quote state needed for the
/// outer boundary. Detailed CSV errors are emitted by `parse_csv`.
fn find_csv_terminator(source: &[u8], start: usize, delimiter: u8) -> (usize, Option<Line>) {
    let mut cursor = start;
    let mut in_quotes = false;
    let mut at_field_start = true;
    while cursor < source.len() {
        let line = physical_line(source, cursor);
        if !in_quotes && &source[line.content.range()] == b"@end" {
            return (line.span.start, Some(line));
        }

        let mut index = line.content.start;
        while index < line.content.end {
            match source[index] {
                b'"' if in_quotes && source.get(index + 1) == Some(&b'"') => index += 1,
                b'"' if in_quotes => in_quotes = false,
                b'"' if at_field_start => {
                    in_quotes = true;
                    at_field_start = false;
                }
                byte if byte == delimiter && !in_quotes => at_field_start = true,
                _ if !in_quotes => at_field_start = false,
                _ => {}
            }
            index += 1;
        }
        if !in_quotes {
            at_field_start = true;
        }
        cursor = line.span.end;
    }
    (source.len(), None)
}

/// Locate an exact physical `@end` for a recognized CSV directive whose
/// header is malformed.  This intentionally ignores CSV quote state: the
/// header cannot produce a semantic block/table, but its body still needs one
/// deterministic recovery boundary so outer directives never escape it.
fn find_csv_recovery_terminator(source: &[u8], start: usize) -> (usize, Option<Line>) {
    let mut cursor = start;
    while cursor < source.len() {
        let line = physical_line(source, cursor);
        if &source[line.content.range()] == b"@end" {
            return (line.span.start, Some(line));
        }
        cursor = line.span.end;
    }
    (source.len(), None)
}

/// Whether a recognized `@block`/`@table` header cannot form the static CSV
/// grammar.  The lowerer remains the source of diagnostics and semantic
/// validation; this byte-level check only selects recovery termination.
///
/// The CSV header has no internal whitespace grammar, so any whitespace other
/// than an outer U+0020 separator makes it malformed.  Static checks for the
/// token count, literal encoding, anchor, and table identifier cover the rest
/// of the header shapes that cannot safely rely on CSV quote state.
fn csv_header_requires_recovery(source: &[u8], directive: &Directive, kind: CsvKind) -> bool {
    let arguments = &source[directive.arguments.range()];
    if arguments
        .iter()
        .any(|byte| byte.is_ascii_whitespace() && *byte != b' ')
    {
        return true;
    }
    if let Ok(arguments) = std::str::from_utf8(arguments) {
        if arguments
            .chars()
            .any(|character| character.is_whitespace() && character != ' ')
        {
            return true;
        }
    } else {
        return true;
    }

    let tokens = arguments
        .split(|byte| *byte == b' ')
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>();
    let expected = if kind == CsvKind::Block { 2 } else { 3 };
    if tokens.len() != expected || !matches!(tokens.last().copied(), Some(b"csv" | b"pipe")) {
        return true;
    }

    let anchor_index = usize::from(kind == CsvKind::Table);
    if std::str::from_utf8(tokens[anchor_index])
        .ok()
        .and_then(|value| Coordinate::parse(value).ok())
        .is_none()
    {
        return true;
    }

    kind == CsvKind::Table
        && std::str::from_utf8(tokens[0])
            .ok()
            .and_then(|value| TableId::parse(value).ok())
            .is_none()
}

const ALIGNED_DELIMITER: &[u8; 3] = &[0xe2, 0x94, 0x82];

/// Finds every structural aligned-grid delimiter in one physical row.
///
/// A valid JSON string shields an otherwise qualified bar only when that
/// string is the complete trimmed cell.  If the string is malformed, this
/// deliberately falls back to ordinary delimiter scanning so an invalid quote
/// cannot hide the signature that selected the aligned form.
fn aligned_delimiters(source: &[u8], content: Span) -> Vec<usize> {
    let mut delimiters = Vec::new();
    let mut segment_start = content.start;
    while let Some(delimiter) = next_aligned_delimiter(source, segment_start, content) {
        delimiters.push(delimiter);
        segment_start = delimiter + ALIGNED_DELIMITER.len();
    }
    delimiters
}

fn next_aligned_delimiter(source: &[u8], segment_start: usize, content: Span) -> Option<usize> {
    if let Some(cell_end) = valid_aligned_json_cell(source, segment_start, content.end) {
        return match cell_end {
            AlignedJsonCellEnd::RowEdge => None,
            AlignedJsonCellEnd::Delimiter(delimiter) => Some(delimiter),
        };
    }
    first_qualified_aligned_delimiter(source, segment_start, content)
}

enum AlignedJsonCellEnd {
    RowEdge,
    Delimiter(usize),
}

/// Returns the first delimiter after a valid whole-cell JSON string, if the
/// current segment begins with one.  `None` means this segment is unquoted or
/// malformed and its qualified delimiters are structural.
fn valid_aligned_json_cell(
    source: &[u8],
    segment_start: usize,
    line_end: usize,
) -> Option<AlignedJsonCellEnd> {
    let mut token_start = segment_start;
    while token_start < line_end && is_ascii_horizontal_whitespace(source[token_start]) {
        token_start += 1;
    }
    if source.get(token_start) != Some(&b'"') {
        return None;
    }
    let token_end = json_string_end(source, token_start, line_end)?;
    valid_json_string_bytes(&source[token_start..token_end]).then_some(())?;

    let mut after = token_end;
    while after < line_end && is_ascii_horizontal_whitespace(source[after]) {
        after += 1;
    }
    if after == line_end {
        return Some(AlignedJsonCellEnd::RowEdge);
    }
    qualified_aligned_delimiter(source, after, Span::new(segment_start, line_end))
        .then_some(AlignedJsonCellEnd::Delimiter(after))
}

/// Validates a complete JSON string without allocating its decoded value.
/// Source-form probing runs before configured parser limits so it may retain
/// the selected profile on a limited parse; it therefore must stay constant
/// space even for an oversized first field.
fn valid_json_string_bytes(bytes: &[u8]) -> bool {
    if bytes.len() < 2
        || bytes.first() != Some(&b'"')
        || bytes.last() != Some(&b'"')
        || std::str::from_utf8(bytes).is_err()
    {
        return false;
    }
    let mut cursor = 1;
    let end = bytes.len() - 1;
    while cursor < end {
        match bytes[cursor] {
            0x00..=0x1f | b'"' => return false,
            b'\\' => {
                cursor += 1;
                let Some(escape) = bytes.get(cursor).copied() else {
                    return false;
                };
                match escape {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => cursor += 1,
                    b'u' => {
                        let Some(first) = json_hex_quad(bytes, cursor + 1, end) else {
                            return false;
                        };
                        cursor += 5;
                        if (0xd800..=0xdbff).contains(&first) {
                            if bytes.get(cursor..cursor + 2) != Some(b"\\u") {
                                return false;
                            }
                            let Some(second) = json_hex_quad(bytes, cursor + 2, end) else {
                                return false;
                            };
                            if !(0xdc00..=0xdfff).contains(&second) {
                                return false;
                            }
                            cursor += 6;
                        } else if (0xdc00..=0xdfff).contains(&first) {
                            return false;
                        }
                    }
                    _ => return false,
                }
            }
            _ => cursor += 1,
        }
    }
    true
}

fn json_hex_quad(bytes: &[u8], start: usize, end: usize) -> Option<u16> {
    let digits = bytes.get(start..start.checked_add(4)?)?;
    if start + 4 > end {
        return None;
    }
    digits.iter().try_fold(0_u16, |value, byte| {
        let digit = match byte {
            b'0'..=b'9' => u16::from(byte - b'0'),
            b'a'..=b'f' => u16::from(byte - b'a' + 10),
            b'A'..=b'F' => u16::from(byte - b'A' + 10),
            _ => return None,
        };
        Some(value * 16 + digit)
    })
}

/// Locates an unescaped closing quote without treating malformed JSON as
/// valid. Full validation is performed by the caller.
fn json_string_end(source: &[u8], start: usize, end: usize) -> Option<usize> {
    let mut cursor = start + 1;
    while cursor < end {
        match source[cursor] {
            b'\\' => cursor = cursor.checked_add(2)?,
            b'"' => return Some(cursor + 1),
            _ => cursor += 1,
        }
    }
    None
}

fn first_qualified_aligned_delimiter(source: &[u8], start: usize, content: Span) -> Option<usize> {
    let mut cursor = start;
    while cursor + ALIGNED_DELIMITER.len() <= content.end {
        if qualified_aligned_delimiter(source, cursor, content) {
            return Some(cursor);
        }
        cursor += 1;
    }
    None
}

fn qualified_aligned_delimiter(source: &[u8], position: usize, content: Span) -> bool {
    source.get(position..position + ALIGNED_DELIMITER.len()) == Some(ALIGNED_DELIMITER)
        && (position == content.start || is_ascii_horizontal_whitespace(source[position - 1]))
        && (position + ALIGNED_DELIMITER.len() == content.end
            || is_ascii_horizontal_whitespace(source[position + ALIGNED_DELIMITER.len()]))
}

const fn is_ascii_horizontal_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t')
}

// One state machine owns quote transitions and exact spans; splitting it into
// passes would risk disagreement at malformed recovery boundaries.
struct CsvLimit {
    message: String,
    span: Span,
}

fn check_csv_limits(
    source: &[u8],
    body: Span,
    delimiter: u8,
    limits: &SyntaxLimits,
    total_cells: &mut usize,
) -> Result<(), CsvLimit> {
    if body.is_empty() {
        return Ok(());
    }

    let mut cursor = body.start;
    let mut field_start = cursor;
    let mut in_quotes = false;
    let mut at_field_start = true;
    let mut pending_field = true;

    while cursor < body.end {
        if in_quotes {
            if source[cursor] == b'"' && source.get(cursor + 1) == Some(&b'"') {
                cursor += 2;
            } else {
                if source[cursor] == b'"' {
                    in_quotes = false;
                }
                cursor += 1;
            }
            check_csv_field_bytes(field_start, cursor, limits.max_csv_field_bytes)?;
            continue;
        }

        match source[cursor] {
            b'"' if at_field_start => {
                in_quotes = true;
                at_field_start = false;
                pending_field = true;
                cursor += 1;
                check_csv_field_bytes(field_start, cursor, limits.max_csv_field_bytes)?;
            }
            byte if byte == delimiter => {
                accept_csv_cell(
                    Span::new(field_start, cursor),
                    total_cells,
                    limits.max_csv_cells,
                )?;
                cursor += 1;
                field_start = cursor;
                at_field_start = true;
                pending_field = true;
            }
            b'\r' | b'\n' => {
                accept_csv_cell(
                    Span::new(field_start, cursor),
                    total_cells,
                    limits.max_csv_cells,
                )?;
                if source[cursor] == b'\r' && source.get(cursor + 1) == Some(&b'\n') {
                    cursor += 2;
                } else {
                    cursor += 1;
                }
                field_start = cursor;
                at_field_start = true;
                pending_field = false;
            }
            _ => {
                at_field_start = false;
                pending_field = true;
                cursor += 1;
                check_csv_field_bytes(field_start, cursor, limits.max_csv_field_bytes)?;
            }
        }
    }

    if pending_field {
        accept_csv_cell(
            Span::new(field_start, body.end),
            total_cells,
            limits.max_csv_cells,
        )?;
    }
    Ok(())
}

fn check_aligned_grid_limits(
    source: &[u8],
    body: Span,
    limits: &SyntaxLimits,
    total_cells: &mut usize,
) -> Result<(), CsvLimit> {
    let mut cursor = body.start;
    while cursor < body.end {
        let line = physical_line(source, cursor);
        let mut segment_start = line.content.start;
        loop {
            let delimiter = next_aligned_delimiter(source, segment_start, line.content);
            let segment_end = delimiter.unwrap_or(line.content.end);
            check_csv_field_bytes(segment_start, segment_end, limits.max_csv_field_bytes)?;
            accept_csv_cell(
                Span::new(segment_start, segment_end),
                total_cells,
                limits.max_csv_cells,
            )?;
            let Some(delimiter) = delimiter else {
                break;
            };
            segment_start = delimiter + ALIGNED_DELIMITER.len();
        }
        cursor = line.span.end;
    }
    Ok(())
}

fn check_markdown_table_limits(
    source: &[u8],
    body: Span,
    limits: &SyntaxLimits,
    total_cells: &mut usize,
) -> Result<(), CsvLimit> {
    let mut cursor = body.start;
    let mut first = true;
    while cursor < body.end {
        let line = physical_line(source, cursor);
        let content = if first && source.starts_with(&[0xef, 0xbb, 0xbf]) {
            Span::new(3, line.content.end)
        } else {
            line.content
        };
        let mut failure = None;
        let visited = visit_markdown_fields(source, content, |segment| {
            if let Err(error) =
                check_csv_field_bytes(segment.start, segment.end, limits.max_csv_field_bytes)
                    .and_then(|()| accept_csv_cell(segment, total_cells, limits.max_csv_cells))
            {
                failure = Some(error);
                return false;
            }
            true
        });
        if let Some(failure) = failure {
            return Err(failure);
        }
        if visited.is_none() {
            return Err(CsvLimit {
                message: "Markdown table field count exceeds addressable resource limits"
                    .to_owned(),
                span: line.content,
            });
        }
        first = false;
        cursor = line.span.end;
    }
    Ok(())
}

fn check_csv_field_bytes(
    field_start: usize,
    field_end: usize,
    maximum: Option<usize>,
) -> Result<(), CsvLimit> {
    if maximum.is_some_and(|maximum| field_end - field_start > maximum) {
        let maximum = maximum.expect("checked above");
        return Err(CsvLimit {
            message: format!("grid field exceeds the limit of {maximum} raw bytes"),
            span: Span::new(field_start, field_end),
        });
    }
    Ok(())
}

fn accept_csv_cell(
    span: Span,
    total_cells: &mut usize,
    maximum: Option<usize>,
) -> Result<(), CsvLimit> {
    let next = total_cells.checked_add(1).ok_or_else(|| CsvLimit {
        message: "grid cell count exceeds addressable resource limits".to_owned(),
        span,
    })?;
    if maximum.is_some_and(|maximum| next > maximum) {
        let maximum = maximum.expect("checked above");
        return Err(CsvLimit {
            message: format!("grid cell count exceeds the limit of {maximum}"),
            span,
        });
    }
    *total_cells = next;
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn parse_csv(
    source: &[u8],
    body: Span,
    delimiter: u8,
    diagnostics: &mut DiagnosticCollector,
) -> (Vec<CsvRecord>, bool) {
    let mut malformed = false;
    let mut records = Vec::new();
    if body.is_empty() {
        return (records, malformed);
    }

    let mut cursor = body.start;
    let mut record_start = cursor;
    let mut fields = Vec::new();
    while cursor < body.end {
        let field_start = cursor;
        let quoted = source[cursor] == b'"';
        let mut decoded = Vec::new();
        let mut closed_quote = !quoted;
        if quoted {
            cursor += 1;
            while cursor < body.end {
                if source[cursor] == b'"' {
                    if cursor + 1 < body.end && source[cursor + 1] == b'"' {
                        decoded.push(b'"');
                        cursor += 2;
                    } else {
                        cursor += 1;
                        closed_quote = true;
                        break;
                    }
                } else if source[cursor] == b'\r' {
                    // An embedded record always decodes to LF, so no raw
                    // carriage return can reach a value or canonical output.
                    let carriage_return = cursor;
                    cursor += 1;
                    if cursor < body.end && source[cursor] == b'\n' {
                        cursor += 1;
                    } else {
                        malformed = true;
                        diagnostics.push(error(
                            "MS1102",
                            "bare carriage return is not a valid line ending",
                            Span::new(carriage_return, cursor),
                        ));
                        if diagnostics.resource_limit_exceeded() {
                            return (Vec::new(), true);
                        }
                    }
                    decoded.push(b'\n');
                } else {
                    decoded.push(source[cursor]);
                    cursor += 1;
                }
            }
            if !closed_quote {
                malformed = true;
                diagnostics.push(error(
                    "MS1102",
                    "CSV body ends inside a quoted field",
                    Span::new(field_start, body.end),
                ));
                if diagnostics.resource_limit_exceeded() {
                    return (Vec::new(), true);
                }
            }
        } else {
            while cursor < body.end
                && source[cursor] != delimiter
                && source[cursor] != b'\n'
                && source[cursor] != b'\r'
            {
                if source[cursor] == b'"' {
                    malformed = true;
                    diagnostics.push(error(
                        "MS1102",
                        "a quote in an unquoted CSV field is invalid",
                        Span::new(cursor, cursor + 1),
                    ));
                    if diagnostics.resource_limit_exceeded() {
                        return (Vec::new(), true);
                    }
                }
                decoded.push(source[cursor]);
                cursor += 1;
            }
        }

        if quoted
            && closed_quote
            && cursor < body.end
            && source[cursor] != delimiter
            && !matches!(source[cursor], b'\n' | b'\r')
        {
            let invalid_start = cursor;
            while cursor < body.end
                && source[cursor] != delimiter
                && source[cursor] != b'\n'
                && source[cursor] != b'\r'
            {
                cursor += 1;
            }
            malformed = true;
            diagnostics.push(error(
                "MS1102",
                "unexpected bytes after the closing CSV quote",
                Span::new(invalid_start, cursor),
            ));
            if diagnostics.resource_limit_exceeded() {
                return (Vec::new(), true);
            }
        }

        let field_end = cursor;
        let decoded = String::from_utf8_lossy(&decoded).into_owned();
        fields.push(CsvField {
            span: Span::new(field_start, field_end),
            decoded,
            quoted,
        });

        if cursor >= body.end {
            records.push(CsvRecord {
                span: Span::new(record_start, cursor),
                fields,
                newline: Span::new(cursor, cursor),
            });
            break;
        }
        if source[cursor] == delimiter {
            cursor += 1;
            // A delimiter at the end of the body denotes a final blank field.
            if cursor == body.end {
                fields.push(CsvField {
                    span: Span::new(cursor, cursor),
                    decoded: String::new(),
                    quoted: false,
                });
                records.push(CsvRecord {
                    span: Span::new(record_start, cursor),
                    fields,
                    newline: Span::new(cursor, cursor),
                });
                break;
            }
            continue;
        }

        let newline_start = cursor;
        if source[cursor] == b'\r' {
            cursor += 1;
            if cursor < body.end && source[cursor] == b'\n' {
                cursor += 1;
            } else {
                malformed = true;
                diagnostics.push(error(
                    "MS1102",
                    "bare carriage return is not a valid line ending",
                    Span::new(newline_start, cursor),
                ));
                if diagnostics.resource_limit_exceeded() {
                    return (Vec::new(), true);
                }
            }
        } else {
            cursor += 1;
        }
        records.push(CsvRecord {
            span: Span::new(record_start, newline_start),
            fields,
            newline: Span::new(newline_start, cursor),
        });
        fields = Vec::new();
        record_start = cursor;
        // The newline immediately before @end belongs to the last record and
        // does not manufacture another empty CSV record.
        if cursor == body.end {
            break;
        }
    }

    (records, malformed)
}

/// Selects the scanner dialect before semantic validation. Invalid or quoted
/// encoding tokens keep CSV recovery; lowering emits the precise diagnostic.
fn block_encoding(source: &[u8], arguments: Span) -> BlockEncoding {
    source[arguments.range()]
        .split(u8::is_ascii_whitespace)
        .rfind(|token| !token.is_empty())
        .and_then(|token| std::str::from_utf8(token).ok())
        .and_then(BlockEncoding::parse)
        .unwrap_or_default()
}

/// Parses the aligned form one physical row at a time.  It intentionally does
/// not reuse RFC 4180 decoding: aligned quotes are JSON strings, and the
/// retained segment/padding spans make a local edit possible without
/// reformatting a whole row.
fn parse_aligned_grid(
    source: &[u8],
    body: Span,
    diagnostics: &mut DiagnosticCollector,
) -> Vec<AlignedRecord> {
    let mut records = Vec::new();
    let mut cursor = body.start;
    while cursor < body.end {
        let line = physical_line(source, cursor);
        if &source[line.newline.range()] == b"\r" {
            diagnostics.push(error(
                "MS1004",
                "bare carriage return is not a valid line ending",
                line.newline,
            ));
            if diagnostics.resource_limit_exceeded() {
                return Vec::new();
            }
        }

        let delimiters = aligned_delimiters(source, line.content);
        let mut fields = Vec::with_capacity(delimiters.len() + 1);
        let mut segment_start = line.content.start;
        for delimiter in delimiters
            .into_iter()
            .chain(std::iter::once(line.content.end))
        {
            fields.push(parse_aligned_field(
                source,
                Span::new(segment_start, delimiter),
                diagnostics,
            ));
            if diagnostics.resource_limit_exceeded() {
                return Vec::new();
            }
            segment_start = delimiter.saturating_add(ALIGNED_DELIMITER.len());
        }
        records.push(AlignedRecord {
            span: line.content,
            fields,
            newline: line.newline,
        });
        cursor = line.span.end;
    }
    records
}

fn parse_aligned_field(
    source: &[u8],
    segment: Span,
    diagnostics: &mut DiagnosticCollector,
) -> AlignedField {
    let mut token_start = segment.start;
    while token_start < segment.end && is_ascii_horizontal_whitespace(source[token_start]) {
        token_start += 1;
    }
    let mut token_end = segment.end;
    while token_end > token_start && is_ascii_horizontal_whitespace(source[token_end - 1]) {
        token_end -= 1;
    }
    let token = Span::new(token_start, token_end);
    let (decoded, quoted) = if source.get(token.start) == Some(&b'"') {
        if let Ok(decoded) = serde_json::from_slice::<String>(&source[token.range()]) {
            (decoded, true)
        } else {
            diagnostics.push(error(
                "MS1103",
                "aligned quoted cell must be exactly one valid JSON string",
                token,
            ));
            (
                String::from_utf8_lossy(&source[token.range()]).into_owned(),
                false,
            )
        }
    } else {
        (
            String::from_utf8_lossy(&source[token.range()]).into_owned(),
            false,
        )
    };
    AlignedField {
        segment,
        token,
        leading_padding: Span::new(segment.start, token.start),
        trailing_padding: Span::new(token.end, segment.end),
        decoded,
        quoted,
    }
}

fn parse_markdown_table(
    source: &[u8],
    body: Span,
    diagnostics: &mut DiagnosticCollector,
) -> Option<(MarkdownRecord, MarkdownDelimiterRecord, Vec<MarkdownRecord>)> {
    let header_line = physical_line(source, body.start);
    if !diagnose_implicit_line_ending(source, header_line, diagnostics) {
        return None;
    }
    let header_content =
        if header_line.content.start == 0 && source.starts_with(&[0xef, 0xbb, 0xbf]) {
            Span::new(3, header_line.content.end)
        } else {
            header_line.content
        };
    let header = parse_markdown_record(source, header_line, header_content);

    let delimiter_line = physical_line(source, header_line.span.end);
    if !diagnose_implicit_line_ending(source, delimiter_line, diagnostics) {
        return None;
    }
    let delimiter = parse_markdown_delimiter_record(source, delimiter_line);

    let mut records = Vec::new();
    let mut cursor = delimiter_line.span.end;
    while cursor < body.end {
        let line = physical_line(source, cursor);
        if !diagnose_implicit_line_ending(source, line, diagnostics) {
            return None;
        }
        records.push(parse_markdown_record(source, line, line.content));
        cursor = line.span.end;
    }
    Some((header, delimiter, records))
}

fn diagnose_implicit_line_ending(
    source: &[u8],
    line: Line,
    diagnostics: &mut DiagnosticCollector,
) -> bool {
    if &source[line.newline.range()] == b"\r" {
        diagnostics.push(error(
            "MS1004",
            "bare carriage return is not a valid line ending",
            line.newline,
        ));
    }
    !diagnostics.resource_limit_exceeded()
}

fn parse_markdown_record(source: &[u8], line: Line, content: Span) -> MarkdownRecord {
    let mut fields = Vec::new();
    let width = visit_markdown_fields(source, content, |segment| {
        fields.push(parse_markdown_field(source, segment));
        true
    });
    debug_assert_eq!(width, Some(fields.len()));
    MarkdownRecord {
        span: line.content,
        fields,
        newline: line.newline,
    }
}

fn parse_markdown_delimiter_record(source: &[u8], line: Line) -> MarkdownDelimiterRecord {
    let mut fields = Vec::new();
    let width = visit_markdown_fields(source, line.content, |segment| {
        let token = trim_horizontal(source, segment);
        fields.push(MarkdownDelimiterField {
            segment,
            token,
            leading_padding: Span::new(segment.start, token.start),
            trailing_padding: Span::new(token.end, segment.end),
            alignment: markdown_alignment(&source[token.range()])
                .expect("the source-form signature validates delimiter tokens"),
        });
        true
    });
    debug_assert_eq!(width, Some(fields.len()));
    MarkdownDelimiterRecord {
        span: line.content,
        fields,
        newline: line.newline,
    }
}

fn parse_markdown_field(source: &[u8], segment: Span) -> MarkdownField {
    let token = trim_horizontal(source, segment);
    let mut decoded = Vec::with_capacity(token.len());
    let mut cursor = token.start;
    while cursor < token.end {
        if source[cursor] == b'\\'
            && cursor + 1 < token.end
            && matches!(source[cursor + 1], b'\\' | b'|')
        {
            decoded.push(source[cursor + 1]);
            cursor += 2;
        } else {
            decoded.push(source[cursor]);
            cursor += 1;
        }
    }
    MarkdownField {
        segment,
        token,
        leading_padding: Span::new(segment.start, token.start),
        trailing_padding: Span::new(token.end, segment.end),
        decoded: String::from_utf8_lossy(&decoded).into_owned(),
    }
}

fn visit_markdown_fields(
    source: &[u8],
    content: Span,
    mut visitor: impl FnMut(Span) -> bool,
) -> Option<usize> {
    let trimmed = trim_horizontal(source, content);
    let mut content_start = content.start;
    let mut fields_end = content.end;
    if trimmed.start < trimmed.end && source[trimmed.start] == b'|' {
        content_start = trimmed.start + 1;
    }
    if trimmed.start < trimmed.end
        && trimmed.end > content_start
        && source[trimmed.end - 1] == b'|'
        && !markdown_pipe_is_escaped(source, trimmed.start, trimmed.end - 1)
    {
        fields_end = trimmed.end - 1;
    }

    let mut count = 0_usize;
    let mut field_start = content_start;
    let mut cursor = content_start;
    while cursor < fields_end {
        if source[cursor] == b'\\'
            && cursor + 1 < fields_end
            && matches!(source[cursor + 1], b'\\' | b'|')
        {
            cursor += 2;
            continue;
        }
        if source[cursor] == b'|' {
            if !visitor(Span::new(field_start, cursor)) {
                return None;
            }
            count = count.checked_add(1)?;
            field_start = cursor + 1;
        }
        cursor += 1;
    }
    if !visitor(Span::new(field_start, fields_end)) {
        return None;
    }
    count.checked_add(1)
}

fn markdown_pipe_is_escaped(source: &[u8], start: usize, pipe: usize) -> bool {
    let mut cursor = pipe;
    while cursor > start && source[cursor - 1] == b'\\' {
        cursor -= 1;
    }
    (pipe - cursor) % 2 == 1
}

fn trim_horizontal(source: &[u8], span: Span) -> Span {
    let mut start = span.start;
    while start < span.end && is_ascii_horizontal_whitespace(source[start]) {
        start += 1;
    }
    let mut end = span.end;
    while end > start && is_ascii_horizontal_whitespace(source[end - 1]) {
        end -= 1;
    }
    Span::new(start, end)
}

fn markdown_alignment(token: &[u8]) -> Option<MarkdownAlignment> {
    let left = token.first() == Some(&b':');
    let right = token.last() == Some(&b':');
    let start = usize::from(left);
    let end = token.len().checked_sub(usize::from(right))?;
    (end >= start + 3 && token[start..end].iter().all(|byte| *byte == b'-')).then_some(
        match (left, right) {
            (false, false) => MarkdownAlignment::None,
            (true, false) => MarkdownAlignment::Left,
            (false, true) => MarkdownAlignment::Right,
            (true, true) => MarkdownAlignment::Center,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan_unbounded(source: &[u8]) -> (ScanResult, Vec<marksheet_model::Diagnostic>) {
        let mut diagnostics = DiagnosticCollector::new(None);
        let result = scan(source, &SyntaxLimits::unbounded(), &mut diagnostics);
        (result, diagnostics.into_diagnostics())
    }

    #[test]
    fn csv_terminator_inside_multiline_quote_is_data() {
        let source = b"#!marksheet 0.1\n@sheet s \"S\"\n@block A1 csv\n\"a\n@end\nb\",x\n@end\n";
        let (result, _) = scan_unbounded(source);
        let Node::CsvBlock(block) = &result.cst.nodes[2] else {
            panic!("expected CSV block");
        };
        assert_eq!(block.records.len(), 1);
        assert_eq!(block.records[0].fields[0].decoded, "a\n@end\nb");
        assert!(block.terminator.is_some());
    }

    #[test]
    fn extension_payload_is_completely_opaque() {
        let source =
            b"#!marksheet 0.1\r\n@extension charts@1 \"x\"\r\n  invalid \xff bytes\r\n@end\r\n";
        let (result, diagnostics) = scan_unbounded(source);
        let Node::Extension(extension) = &result.cst.nodes[1] else {
            panic!("expected extension");
        };
        assert_eq!(
            &source[extension.payload.range()],
            b"  invalid \xff bytes\r\n"
        );
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code.as_str() == "MS1003")
        );
    }

    #[test]
    fn input_limit_diagnostic_does_not_claim_an_unknown_full_source_size() {
        let source = b"#!marksheet 0.1\n";
        let mut diagnostics = DiagnosticCollector::new(None);
        let limits = SyntaxLimits {
            max_input_bytes: Some(source.len() - 1),
            ..SyntaxLimits::unbounded()
        };

        let _ = scan(source, &limits, &mut diagnostics);
        let diagnostics = diagnostics.into_diagnostics();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code.as_str(), "MS1101");
        assert_eq!(
            diagnostics[0].message,
            "syntax input exceeds the limit of 15 bytes"
        );
        assert!(!diagnostics[0].message.contains("16 bytes"));
    }

    #[test]
    fn bare_carriage_return_before_end_text_does_not_terminate_extension() {
        let source = b"#!marksheet 0.1\n@extension charts@1 \"x\"\nalpha\r@end\n@end\n";
        let (result, diagnostics) = scan_unbounded(source);
        let Node::Extension(extension) = &result.cst.nodes[1] else {
            panic!("expected extension");
        };
        assert_eq!(&source[extension.payload.range()], b"alpha\r@end\n");
        assert_eq!(
            extension
                .terminator
                .map(|line| &source[line.content.range()]),
            Some(b"@end".as_slice())
        );
        assert!(diagnostics.is_empty());
    }

    #[test]
    fn every_byte_belongs_to_exactly_one_top_level_node() {
        let source = b"#!marksheet 0.1\n# hi\n\n@sheet s \"S\"\n@block A1 csv\na,b\n@end\n";
        let (result, _) = scan_unbounded(source);
        let spans: Vec<_> = result.cst.nodes.iter().map(Node::span).collect();
        assert_eq!(spans.first().map(|span| span.start), Some(0));
        assert_eq!(spans.last().map(|span| span.end), Some(source.len()));
        assert!(
            spans
                .windows(2)
                .all(|window| window[0].end == window[1].start)
        );
    }

    #[test]
    fn directive_name_requires_a_separator_before_its_arguments() {
        let source = b"#!marksheet 0.1\n@blockA1 csv\nvalue\n@end\n@fillA1 =1\n@applyA1 style\n@columnA width=1\n@row1 height=1\n";
        let (result, _) = scan_unbounded(source);
        let directives = result
            .cst
            .nodes
            .iter()
            .filter_map(|node| match node {
                Node::Directive(directive) => Some(directive),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(
            directives
                .iter()
                .map(|directive| &source[directive.name.range()])
                .collect::<Vec<_>>(),
            [
                b"blockA1".as_slice(),
                b"end".as_slice(),
                b"fillA1".as_slice(),
                b"applyA1".as_slice(),
                b"columnA".as_slice(),
                b"row1".as_slice(),
            ]
        );
        assert_eq!(
            &source[directives[0].arguments.range()],
            b"csv",
            "the argument span must begin after the separating space"
        );
        assert!(
            result
                .cst
                .nodes
                .iter()
                .all(|node| !matches!(node, Node::CsvBlock(_))),
            "a malformed @block-prefixed directive must not consume recovery lines as CSV"
        );
        assert!(
            result
                .cst
                .nodes
                .iter()
                .any(|node| matches!(node, Node::Recovery(line) if &source[line.content.range()] == b"value")),
            "the malformed block body remains an ordinary recoverable line"
        );
    }
}
