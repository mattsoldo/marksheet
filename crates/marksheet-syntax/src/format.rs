//! Explicit canonical formatting for validated documents.

use marksheet_calc::{
    formula::{ParseLimits, format_formula, parse},
    prepare::PORTABLE_A1_V1,
};
use marksheet_model::{Coordinate, Range, Value, canonical_number};

use crate::ParsedDocument;
use crate::cst::{
    AlignedGrid, CsvBlock, CsvRecord, Directive, ExtensionBlock, MarkdownAlignment, MarkdownRecord,
    MarkdownTable, Node,
};
use crate::diagnostic::Diagnostic;
use crate::tokens::{split_target_and_rest, split_tokens};

/// Canonicalizes a valid document. Invalid documents are returned unchanged by
/// omission: callers receive the diagnostics and can refuse a destructive
/// rewrite.
///
/// # Errors
///
/// Returns the document diagnostics when an error makes canonical rewriting
/// unsafe.
pub fn canonicalize(document: &ParsedDocument) -> Result<Vec<u8>, Vec<Diagnostic>> {
    if document.has_errors() {
        return Err(document.diagnostics.clone());
    }
    let source = document.source_bytes();
    let canonicalize_formulas = document
        .workbook
        .as_ref()
        .is_some_and(|workbook| workbook.settings.formula_profile == PORTABLE_A1_V1);
    let mut output = Vec::with_capacity(source.len());
    for node in &document.cst.nodes {
        match node {
            Node::Header(_) => output.extend_from_slice(b"#!marksheet 0.1\n"),
            Node::Comment(line) => push_line(&mut output, &source[line.content.range()]),
            Node::Blank(_) => output.push(b'\n'),
            Node::Recovery(_) => unreachable!("valid documents contain no recovery nodes"),
            Node::Directive(directive) => {
                if text(source, directive.name) == "sheet" {
                    ensure_one_blank_line(&mut output);
                }
                format_directive(&mut output, source, directive, canonicalize_formulas);
            }
            Node::CsvBlock(block) => {
                format_csv_block(&mut output, source, block, canonicalize_formulas);
            }
            Node::BareCsv(csv) => {
                format_csv_records(
                    &mut output,
                    &csv.records,
                    false,
                    true,
                    canonicalize_formulas,
                );
            }
            Node::AlignedGrid(grid) => {
                format_aligned_grid(&mut output, grid, canonicalize_formulas);
            }
            Node::MarkdownTable(table) => {
                format_markdown_table(&mut output, source, table, canonicalize_formulas);
            }
            Node::Extension(extension) => {
                format_extension(&mut output, source, extension, canonicalize_formulas);
            }
        }
    }
    // A bare CSV record is delimited by its line ending.  Removing every
    // trailing newline here would erase trailing blank records that were
    // deliberately represented by the CSV parser.  `format_csv_records`
    // always writes the canonical terminating newline for a non-empty bare
    // document, so preserve that complete record sequence as-is.
    if document.is_bare_csv() || document.is_aligned_grid() || document.is_markdown_table() {
        return Ok(output);
    }
    while output.last() == Some(&b'\n') {
        output.pop();
    }
    output.push(b'\n');
    Ok(output)
}

fn format_markdown_table(
    output: &mut Vec<u8>,
    source: &[u8],
    table: &MarkdownTable,
    canonicalize_formulas: bool,
) {
    if table.header.is_none() || table.delimiter.is_none() {
        return;
    }
    let bordered = canonical_markdown_table_candidate(table, canonicalize_formulas, true);
    if markdown_source_selects(&bordered) {
        output.extend_from_slice(&bordered);
        return;
    }

    // A valid RFC 4180 quoted field can shield the first-row aligned marker
    // even though Markdown does not decode its doubled quotes. A compact,
    // unbordered candidate preserves that quoted field across physical rows
    // while retaining canonical cell and formula spelling.
    let unbordered =
        canonical_unbordered_markdown_table_candidate(source, table, canonicalize_formulas);
    if markdown_source_selects(&unbordered) {
        output.extend_from_slice(&unbordered);
        return;
    }

    // Canonicalization must never silently change source form. This fallback
    // is reachable only for a shielding spelling that cannot be reconstructed
    // without changing Markdown cell values.
    push_canonical_line_endings(output, &source[table.body.range()]);
    if output.last() != Some(&b'\n') {
        output.push(b'\n');
    }
}

fn canonical_markdown_table_candidate(
    table: &MarkdownTable,
    canonicalize_formulas: bool,
    bordered: bool,
) -> Vec<u8> {
    let (Some(header), Some(delimiter)) = (&table.header, &table.delimiter) else {
        return Vec::new();
    };
    let mut candidate = Vec::new();
    format_markdown_record(&mut candidate, header, canonicalize_formulas, bordered);
    format_markdown_delimiter(&mut candidate, delimiter, bordered);
    for record in &table.records {
        format_markdown_record(&mut candidate, record, canonicalize_formulas, bordered);
    }
    candidate
}

fn canonical_unbordered_markdown_table_candidate(
    source: &[u8],
    table: &MarkdownTable,
    canonicalize_formulas: bool,
) -> Vec<u8> {
    let (Some(header), Some(delimiter)) = (&table.header, &table.delimiter) else {
        return Vec::new();
    };
    if !markdown_header_uses_json_aligned_shield(source, header) {
        return canonical_markdown_table_candidate(table, canonicalize_formulas, false);
    }

    let mut candidate = canonical_json_shielded_markdown_header(header, canonicalize_formulas)
        .unwrap_or_else(|| source[header.span.range()].to_vec());
    candidate.push(b'\n');
    format_markdown_delimiter(&mut candidate, delimiter, false);
    for record in &table.records {
        format_markdown_record(&mut candidate, record, canonicalize_formulas, false);
    }
    candidate
}

fn markdown_source_selects(candidate: &[u8]) -> bool {
    crate::scanner::detect_source_form(candidate) == crate::SourceForm::MarkdownTable
}

fn format_markdown_delimiter(
    output: &mut Vec<u8>,
    delimiter: &crate::cst::MarkdownDelimiterRecord,
    bordered: bool,
) {
    if bordered {
        output.push(b'|');
    }
    for (index, field) in delimiter.fields.iter().enumerate() {
        if index != 0 {
            output.push(b'|');
        }
        output.extend_from_slice(match field.alignment {
            MarkdownAlignment::None => b"---",
            MarkdownAlignment::Left => b":---",
            MarkdownAlignment::Right => b"---:",
            MarkdownAlignment::Center => b":---:",
        });
    }
    if bordered {
        output.push(b'|');
    }
    output.push(b'\n');
}

fn format_markdown_record(
    output: &mut Vec<u8>,
    record: &MarkdownRecord,
    canonicalize_formulas: bool,
    bordered: bool,
) {
    if bordered {
        output.push(b'|');
    }
    for (index, field) in record.fields.iter().enumerate() {
        if index != 0 {
            output.push(b'|');
        }
        format_markdown_field(output, &field.decoded, canonicalize_formulas);
    }
    if bordered {
        output.push(b'|');
    }
    output.push(b'\n');
}

fn format_markdown_field(output: &mut Vec<u8>, decoded: &str, canonicalize_formulas: bool) {
    let scalar = canonical_scalar(&Value::from_csv_field(decoded), canonicalize_formulas);
    for byte in scalar.bytes() {
        if matches!(byte, b'\\' | b'|') {
            output.push(b'\\');
        }
        output.push(byte);
    }
}

fn markdown_header_uses_json_aligned_shield(source: &[u8], header: &MarkdownRecord) -> bool {
    let spelling = &source[header.span.range()];
    serde_json::from_slice::<String>(spelling).is_ok()
        && std::str::from_utf8(spelling).is_ok_and(contains_qualified_aligned_delimiter)
}

/// Appends source-preserved RFC-shielded Markdown rows with canonical LF line
/// endings. Valid documents cannot reach this helper with a lone CR.
fn push_canonical_line_endings(output: &mut Vec<u8>, source: &[u8]) {
    let mut cursor = 0;
    while cursor < source.len() {
        if source[cursor] == b'\r' && source.get(cursor + 1) == Some(&b'\n') {
            output.push(b'\n');
            cursor += 2;
        } else {
            output.push(source[cursor]);
            cursor += 1;
        }
    }
}

fn canonical_json_shielded_markdown_header(
    header: &MarkdownRecord,
    canonicalize_formulas: bool,
) -> Option<Vec<u8>> {
    let scalars = header
        .fields
        .iter()
        .map(|field| {
            canonical_scalar(
                &Value::from_csv_field(&field.decoded),
                canonicalize_formulas,
            )
        })
        .collect::<Vec<_>>();
    if !scalars.first()?.starts_with('"') || !scalars.last()?.ends_with('"') {
        return None;
    }

    let mut candidate = Vec::new();
    for (index, scalar) in scalars.iter().enumerate() {
        if index != 0 {
            candidate.push(b'|');
        }
        let mut cursor = 0;
        while cursor < scalar.len() {
            let byte = scalar.as_bytes()[cursor];
            let is_outer_quote = byte == b'"'
                && ((index == 0 && cursor == 0)
                    || (index + 1 == scalars.len() && cursor + 1 == scalar.len()));
            if is_outer_quote {
                candidate.push(byte);
                cursor += 1;
            } else if byte == b'\\' && scalar.as_bytes().get(cursor + 1) == Some(&b'"') {
                // Markdown preserves a backslash before a quote, while JSON
                // needs that same pair to keep the quote inside the string.
                candidate.extend_from_slice(b"\\\"");
                cursor += 2;
            } else if byte == b'\\' {
                // Both grammars decode a doubled backslash to one.
                candidate.extend_from_slice(b"\\\\");
                cursor += 1;
            } else if byte == b'"' || byte == b'|' || byte.is_ascii_control() {
                return None;
            } else {
                candidate.push(byte);
                cursor += 1;
            }
        }
    }
    (serde_json::from_slice::<String>(&candidate).is_ok()
        && std::str::from_utf8(&candidate).is_ok_and(contains_qualified_aligned_delimiter))
    .then_some(candidate)
}

fn format_aligned_grid(output: &mut Vec<u8>, grid: &AlignedGrid, canonicalize_formulas: bool) {
    for (row_index, record) in grid.records.iter().enumerate() {
        for (column_index, field) in record.fields.iter().enumerate() {
            if column_index != 0 {
                output.extend_from_slice(b" \xe2\x94\x82 ");
            }
            let scalar = canonical_scalar(
                &Value::from_csv_field(&field.decoded),
                canonicalize_formulas,
            );
            let protect_source_form = row_index == 0
                && (scalar.contains(',')
                    || (column_index == 0
                        && (scalar.starts_with("#!marksheet") || scalar.starts_with('\u{feff}'))));
            output.extend_from_slice(
                aligned_quote(&scalar, protect_source_form)
                    .expect("validated UTF-8 scalar values always JSON-encode")
                    .as_bytes(),
            );
        }
        output.push(b'\n');
    }
}

fn ensure_one_blank_line(output: &mut Vec<u8>) {
    while output.ends_with(b"\n\n") {
        output.pop();
    }
    if !output.is_empty() && output.last() == Some(&b'\n') {
        output.push(b'\n');
    }
}

fn push_line(output: &mut Vec<u8>, content: &[u8]) {
    output.extend_from_slice(content);
    output.push(b'\n');
}

fn format_directive(
    output: &mut Vec<u8>,
    source: &[u8],
    directive: &Directive,
    canonicalize_formulas: bool,
) {
    let name = text(source, directive.name);
    output.push(b'@');
    output.extend_from_slice(name.as_bytes());
    let arguments = text(source, directive.arguments);
    if !arguments.is_empty() {
        output.push(b' ');
        output
            .extend_from_slice(format_arguments(name, arguments, canonicalize_formulas).as_bytes());
    }
    output.push(b'\n');
}

fn format_csv_block(
    output: &mut Vec<u8>,
    source: &[u8],
    block: &CsvBlock,
    canonicalize_formulas: bool,
) {
    format_directive(output, source, &block.directive, canonicalize_formulas);
    format_csv_records(output, &block.records, true, false, canonicalize_formulas);
    output.extend_from_slice(b"@end\n");
}

fn format_csv_records(
    output: &mut Vec<u8>,
    records: &[CsvRecord],
    protect_end: bool,
    protect_rich_marker: bool,
    canonicalize_formulas: bool,
) {
    let protect_markdown_signature =
        protect_rich_marker && bare_records_would_select_markdown(records, canonicalize_formulas);
    for (row_index, record) in records.iter().enumerate() {
        for (index, field) in record.fields.iter().enumerate() {
            if index != 0 {
                output.push(b',');
            }
            let scalar = canonical_scalar(
                &Value::from_csv_field(&field.decoded),
                canonicalize_formulas,
            );
            let must_quote_end = protect_end && record.fields.len() == 1 && scalar == "@end";
            // The grammar is selected from byte zero.  A canonical text scalar
            // can lose its apostrophe escape, so protect a bare document from
            // silently becoming a rich document when it is formatted.
            let must_quote_rich_marker = protect_rich_marker
                && row_index == 0
                && index == 0
                && (scalar.starts_with("#!marksheet") || scalar.starts_with('\u{feff}'));
            // A first-row one-field bare CSV record is otherwise eligible for
            // aligned-grid selection. Keep a delimiter-shaped scalar quoted so
            // canonicalization cannot split one cell into an aligned row.
            let must_quote_aligned_signature = protect_rich_marker
                && row_index == 0
                && record.fields.len() == 1
                && contains_qualified_aligned_delimiter(&scalar);
            let must_quote_markdown_signature = protect_markdown_signature
                && row_index == 1
                && index == 0
                && record.fields.len() == 1;
            output.extend_from_slice(
                csv_quote(
                    &scalar,
                    must_quote_end
                        || must_quote_rich_marker
                        || must_quote_aligned_signature
                        || must_quote_markdown_signature,
                )
                .as_bytes(),
            );
        }
        output.push(b'\n');
    }
}

fn bare_records_would_select_markdown(records: &[CsvRecord], canonicalize_formulas: bool) -> bool {
    let [header, delimiter, ..] = records else {
        return false;
    };
    let ([header_field], [delimiter_field]) =
        (header.fields.as_slice(), delimiter.fields.as_slice())
    else {
        return false;
    };
    let header = canonical_scalar(
        &Value::from_csv_field(&header_field.decoded),
        canonicalize_formulas,
    );
    let delimiter = canonical_scalar(
        &Value::from_csv_field(&delimiter_field.decoded),
        canonicalize_formulas,
    );
    let mut candidate = Vec::with_capacity(header.len() + delimiter.len() + 2);
    candidate.extend_from_slice(csv_quote(&header, false).as_bytes());
    candidate.push(b'\n');
    candidate.extend_from_slice(csv_quote(&delimiter, false).as_bytes());
    candidate.push(b'\n');
    crate::scanner::is_markdown_table_document(&candidate)
}

fn contains_qualified_aligned_delimiter(value: &str) -> bool {
    const DELIMITER: &[u8] = &[0xe2, 0x94, 0x82];
    let bytes = value.as_bytes();
    let mut offset = 0;
    while offset + DELIMITER.len() <= bytes.len() {
        if bytes[offset..].starts_with(DELIMITER)
            && (offset == 0 || matches!(bytes[offset - 1], b' ' | b'\t'))
            && (offset + DELIMITER.len() == bytes.len()
                || matches!(bytes[offset + DELIMITER.len()], b' ' | b'\t'))
        {
            return true;
        }
        offset += 1;
    }
    false
}

fn format_extension(
    output: &mut Vec<u8>,
    source: &[u8],
    extension: &ExtensionBlock,
    canonicalize_formulas: bool,
) {
    format_directive(output, source, &extension.directive, canonicalize_formulas);
    normalize_line_endings(output, &source[extension.payload.range()]);
    output.extend_from_slice(b"@end\n");
}

/// Rewrites CRLF to LF inside an opaque extension payload and copies every
/// other byte verbatim.
///
/// SPEC section 18 item 12 normalizes only CRLF here; a lone carriage return is
/// unknown payload data that SPEC section 17 requires a lossless editor to keep
/// byte-for-byte, so canonical output must not rewrite it either.
fn normalize_line_endings(output: &mut Vec<u8>, bytes: &[u8]) {
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
            output.push(b'\n');
            index += 2;
        } else {
            output.push(bytes[index]);
            index += 1;
        }
    }
}

fn format_arguments(name: &str, arguments: &str, canonicalize_formulas: bool) -> String {
    match name {
        "name" => arguments.split_once(" = ").map_or_else(
            || arguments.to_owned(),
            |(id, target)| format!("{id} = {}", canonical_target(target.trim())),
        ),
        "fill" => split_target_and_rest(arguments).map_or_else(
            || arguments.to_owned(),
            |(target, formula)| {
                format!(
                    "{} {}",
                    canonical_target(target),
                    canonical_formula(formula, canonicalize_formulas)
                )
            },
        ),
        "column" => format_geometry(arguments, canonical_column_range),
        "row" => format_geometry(arguments, canonical_row_range),
        _ => canonical_tokens(arguments, |index, token| {
            if holds_identifier(name, index) {
                token.to_owned()
            } else {
                canonical_token(token)
            }
        }),
    }
}

/// Reports whether an argument position holds a stable identifier rather than
/// a cell target.
///
/// `canonical_target` rewrites A1-shaped text to its upper-case spelling, which
/// is correct for anchors and references but would rewrite identifiers such as
/// `q1` or `data1` into spellings the `[a-z][a-z0-9_]*` identifier grammar
/// rejects, turning a valid workbook into an invalid one.
fn holds_identifier(directive: &str, index: usize) -> bool {
    match directive {
        "sheet" | "table" | "style" => index == 0,
        "apply" => index > 0,
        _ => false,
    }
}

fn format_geometry(arguments: &str, format_target: fn(&str) -> Option<String>) -> String {
    canonical_tokens(arguments, |index, token| {
        if index == 0 {
            if let Some(formatted) = format_target(token) {
                return formatted;
            }
        }
        canonical_token(token)
    })
}

/// Rewrites each argument token, leaving arguments that cannot be tokenized
/// untouched rather than dropping them.
fn canonical_tokens(arguments: &str, format_token: impl Fn(usize, &str) -> String) -> String {
    split_tokens(arguments).map_or_else(
        |_| arguments.to_owned(),
        |tokens| {
            tokens
                .iter()
                .enumerate()
                .map(|(index, token)| format_token(index, token.text))
                .collect::<Vec<_>>()
                .join(" ")
        },
    )
}

fn canonical_column_range(value: &str) -> Option<String> {
    let (first, second) = value.split_once(':').unwrap_or((value, value));
    let first = Coordinate::parse(&format!("{first}1")).ok()?;
    let second = Coordinate::parse(&format!("{second}1")).ok()?;
    let start = Coordinate {
        column: first.column.min(second.column),
        row: 1,
    }
    .column_name();
    let end = Coordinate {
        column: first.column.max(second.column),
        row: 1,
    }
    .column_name();
    Some(if start == end {
        start
    } else {
        format!("{start}:{end}")
    })
}

fn canonical_row_range(value: &str) -> Option<String> {
    let (first, second) = value.split_once(':').unwrap_or((value, value));
    let first = first.parse::<u64>().ok()?;
    let second = second.parse::<u64>().ok()?;
    let start = first.min(second);
    let end = first.max(second);
    Some(if start == end {
        start.to_string()
    } else {
        format!("{start}:{end}")
    })
}

fn canonical_token(token: &str) -> String {
    // A quoted argument is one JSON string, so an `=` inside it never starts a
    // property and must not be split off as a key.
    if token.starts_with('"') {
        return canonical_json_string(token);
    }
    if let Some((key, value)) = token.split_once('=') {
        return format!("{key}={}", canonical_property_value(value));
    }
    canonical_target(token)
}

fn canonical_property_value(value: &str) -> String {
    if value.starts_with('"') {
        return canonical_json_string(value);
    }
    if let Ok(number) = value.parse::<f64>() {
        return canonical_number(number).unwrap_or_else(|_| value.to_owned());
    }
    value.to_owned()
}

fn canonical_json_string(value: &str) -> String {
    serde_json::from_str::<String>(value)
        .ok()
        .and_then(|decoded| serde_json::to_string(&decoded).ok())
        .unwrap_or_else(|| value.to_owned())
}

fn canonical_target(target: &str) -> String {
    if let Some((sheet, range)) = target.split_once('!') {
        if let Ok(range) = Range::parse(range) {
            return format!("{sheet}!{range}");
        }
    }
    if let Ok(range) = Range::parse(target) {
        return range.to_string();
    }
    target.to_owned()
}

fn canonical_scalar(value: &Value, canonicalize_formulas: bool) -> String {
    match value {
        Value::Blank => String::new(),
        Value::Text(text) => {
            if matches!(Value::from_csv_field(text), Value::Text(ref parsed) if parsed == text)
                && !text.starts_with('\'')
            {
                text.clone()
            } else {
                format!("'{text}")
            }
        }
        Value::Number(number) => canonical_number(*number)
            .expect("validated Marksheet source values contain only finite numbers"),
        Value::Boolean(boolean) => boolean.to_string(),
        Value::Date(date) => date.to_string(),
        Value::DateTime(datetime) => datetime
            .format(&time::format_description::well_known::Rfc3339)
            .expect("semantic datetimes are representable as RFC 3339"),
        Value::Formula(formula) => canonical_formula(formula.as_str(), canonicalize_formulas),
        Value::Error(error) => error.to_string(),
    }
}

/// Formats a formula only for the portable Marksheet-owned profile.
///
/// Canonical formatting must never turn malformed source into a different,
/// plausible formula. Formula diagnostics normally make the enclosing document
/// ineligible for formatting, but retaining the original spelling here keeps
/// this boundary safe if a caller uses a partially validated document.
fn canonical_formula(source: &str, canonicalize_formulas: bool) -> String {
    if !canonicalize_formulas {
        return source.to_owned();
    }
    let Ok(formula) = parse(source, &ParseLimits::default()) else {
        return source.to_owned();
    };
    format_formula(&formula).unwrap_or_else(|_| source.to_owned())
}

fn csv_quote(value: &str, force: bool) -> String {
    if force
        || value
            .bytes()
            .any(|byte| matches!(byte, b',' | b'"' | b'\n' | b'\r'))
    {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}

/// JSON-encodes an aligned token precisely when its bare spelling could lose
/// semantic whitespace, become a delimiter, or violate the one-line cell
/// grammar.  Quoting carries scalar spelling rather than a forced Text type.
fn aligned_quote(value: &str, force: bool) -> Result<String, serde_json::Error> {
    let needs_quote = force
        || matches!(value.chars().next(), Some(' ' | '\t' | '"'))
        || matches!(value.chars().next_back(), Some(' ' | '\t'))
        || value.contains('│')
        || value.chars().any(char::is_control);
    if needs_quote {
        serde_json::to_string(value)
    } else {
        Ok(value.to_owned())
    }
}

fn text(source: &[u8], span: crate::cst::Span) -> &str {
    std::str::from_utf8(&source[span.range()]).expect("valid documents have UTF-8 CST spans")
}

#[cfg(test)]
mod tests {
    use super::{canonical_property_value, canonicalize};
    use crate::parse;

    fn canonical(source: &[u8]) -> Vec<u8> {
        let document = parse(source);
        canonicalize(&document).expect("valid document")
    }

    #[test]
    fn a1_shaped_identifiers_survive_canonical_formatting() {
        let source = b"#!marksheet 0.1\n@style h2 bold=true\n\n@sheet q1 \"Q1\"\n@table data1 A1 csv\nItem,Total\nRent,5\n@end\n@apply data1[Total] h2\n";

        let formatted = canonical(source);
        let text = String::from_utf8(formatted).expect("canonical output is UTF-8");

        assert!(text.contains("@sheet q1 \"Q1\"\n"), "{text}");
        assert!(text.contains("@table data1 A1 csv\n"), "{text}");
        assert!(text.contains("@style h2 bold=true\n"), "{text}");
        assert!(text.contains("@apply data1[Total] h2\n"), "{text}");
        assert!(
            !parse(text.as_bytes()).has_errors(),
            "canonical formatting must not invalidate a valid workbook: {text}"
        );
    }

    #[test]
    fn block_anchors_are_still_canonicalized_beside_identifiers() {
        let source = b"#!marksheet 0.1\n@sheet q1 \"Q1\"\n@table data1 b2 csv\nItem\nRent\n@end\n";

        let formatted = canonical(source);
        let text = String::from_utf8(formatted).expect("canonical output is UTF-8");

        assert!(text.contains("@table data1 B2 csv\n"), "{text}");
    }

    #[test]
    fn canonicalizes_cell_formulas_and_requotes_csv_fields() {
        let source = b"#!marksheet 0.1\n@sheet main \"Main\"\n@block A1 csv\n\"=sum ( a1 , $b$2 )\",\"= \"\"a,b\"\" & a1\",=sum ( costs[Unit Cost] )\n@end\n";

        let formatted = canonical(source);

        assert_eq!(
            formatted,
            b"#!marksheet 0.1\n\n@sheet main \"Main\"\n@block A1 csv\n\"=SUM(A1,$B$2)\",\"=\"\"a,b\"\"&A1\",=SUM(costs[Unit Cost])\n@end\n"
        );
    }

    #[test]
    fn canonicalizes_fill_formulas_without_changing_targets() {
        let source = b"#!marksheet 0.1\n@sheet main \"Main\"\n@block A1 csv\nInput,Output\n1,\n@end\n@fill B2 = sum ( a2 , 1 )\n";

        let formatted = canonical(source);

        assert!(
            String::from_utf8_lossy(&formatted).contains("@fill B2 =SUM(A2,1)\n"),
            "{}",
            String::from_utf8_lossy(&formatted)
        );
    }

    #[test]
    fn custom_formula_profiles_preserve_csv_and_fill_formula_bodies() {
        let source = b"#!marksheet 0.1\n@book formula-profile=\"vendor@1\"\n@sheet main \"Main\"\n@block A1 csv\nInput,Formula,Output\n1,=sum ( a2 ),\n@end\n@fill C2 =sum ( a2 )\n";

        let once = canonical(source);
        let text = String::from_utf8(once.clone()).expect("canonical output is UTF-8");

        assert!(text.contains("1,=sum ( a2 ),\n"), "{text}");
        assert!(text.contains("@fill C2 =sum ( a2 )\n"), "{text}");
        assert!(!text.contains("=SUM(A2)"), "{text}");

        let reparsed = parse(&once);
        assert!(
            !reparsed.has_errors(),
            "custom-profile output must remain valid: {:?}",
            reparsed.diagnostics
        );
        assert_eq!(canonicalize(&reparsed).unwrap(), once);
    }

    #[test]
    fn portable_formula_profiles_still_canonicalize_formula_bodies() {
        let source = b"#!marksheet 0.1\n@book formula-profile=\"portable-a1@1\"\n@sheet main \"Main\"\n@block A1 csv\n= sum ( a1 )\n@end\n";

        let formatted = canonical(source);

        assert!(
            String::from_utf8_lossy(&formatted).contains("=SUM(A1)\n"),
            "{}",
            String::from_utf8_lossy(&formatted)
        );
    }

    #[test]
    fn canonicalizes_name_targets_after_trailing_padding() {
        let source =
            b"#!marksheet 0.1\n@name rate = main!a1   \n@sheet main \"Main\"\n@block A1 csv\nValue\n1\n@end\n";

        let formatted = canonical(source);
        assert!(
            String::from_utf8_lossy(&formatted).contains("@name rate = main!A1\n"),
            "{}",
            String::from_utf8_lossy(&formatted)
        );
        assert!(!parse(&formatted).has_errors());
    }

    #[test]
    fn name_target_canonicalization_is_idempotent() {
        let source =
            b"#!marksheet 0.1\n@name rate = main!a1   \n@sheet main \"Main\"\n@block A1 csv\nValue\n1\n@end\n";

        let once = canonical(source);
        let twice = canonical(&once);

        assert_eq!(once, twice);
    }

    #[test]
    fn directive_numeric_properties_use_model_canonical_spelling() {
        let source = b"#!marksheet 0.1\n@style tiny font-size=0.0000001\n@sheet s \"Sheet\"\n@column a width=0.0000001\n@row 1 height=100000000000000000000\n";

        let once = canonical(source);
        assert_eq!(
            once,
            b"#!marksheet 0.1\n@style tiny font-size=1e-7\n\n@sheet s \"Sheet\"\n@column A width=1e-7\n@row 1 height=1e20\n"
        );

        let reparsed = parse(&once);
        assert!(
            !reparsed.has_errors(),
            "canonical directive properties must remain valid: {:?}",
            reparsed.diagnostics
        );
        assert_eq!(canonicalize(&reparsed).unwrap(), once);
    }

    #[test]
    fn invalid_numeric_properties_are_not_canonicalized() {
        let source = b"#!marksheet 0.1\n@style invalid font-size=.5\n@sheet s \"Sheet\"\n";
        let document = parse(source);

        assert!(document.has_errors());
        assert!(canonicalize(&document).is_err());
        assert_eq!(document.source_bytes(), source);
    }

    #[test]
    fn non_finite_property_values_keep_their_raw_spelling() {
        assert_eq!(canonical_property_value("NaN"), "NaN");
        assert_eq!(canonical_property_value("not-a-number"), "not-a-number");
    }

    #[test]
    fn formula_canonicalization_is_idempotent() {
        let source =
            b"#!marksheet 0.1\n@sheet main \"Main\"\n@block A1 csv\n\"= sum ( a1 , 1 )\"\n@end\n";

        let once = canonical(source);
        let twice = canonical(&once);

        assert_eq!(once, twice);
    }

    #[test]
    fn bare_csv_canonicalization_stays_bare_when_text_would_start_the_rich_marker() {
        let source = b"'#!marksheet still csv\n";
        let once = canonical(source);
        assert_eq!(once, b"\"#!marksheet still csv\"\n");
        let reparsed = parse(&once);
        assert!(
            reparsed.is_bare_csv(),
            "canonical CSV must not change profile"
        );
        assert_eq!(canonicalize(&reparsed).unwrap(), once);
    }

    #[test]
    fn bare_csv_canonicalization_preserves_trailing_blank_records() {
        let source = b"first\r\n\r\n\r\n";
        let once = canonical(source);
        assert_eq!(once, b"first\n\n\n");

        let reparsed = parse(&once);
        assert!(reparsed.is_bare_csv());
        assert!(
            !reparsed.has_errors(),
            "canonical bare CSV must remain valid: {:?}",
            reparsed.diagnostics
        );
        assert_eq!(canonicalize(&reparsed).unwrap(), once);
    }

    #[test]
    fn bare_csv_canonicalization_quotes_a_semantic_bom_in_the_first_field() {
        // The apostrophe makes this an authored text value without putting a
        // BOM at byte zero in the source. Canonical scalar spelling would
        // otherwise expose that BOM as the document prefix.
        let source = b"'\xef\xbb\xbfbyte-order-mark-as-text\n";
        let once = canonical(source);
        assert_eq!(once, b"\"\xef\xbb\xbfbyte-order-mark-as-text\"\n");

        let reparsed = parse(&once);
        assert!(reparsed.is_bare_csv());
        assert!(
            !reparsed.has_errors(),
            "a quoted first field must not be diagnosed as a byte-order mark: {:?}",
            reparsed.diagnostics
        );
        assert_eq!(canonicalize(&reparsed).unwrap(), once);
    }

    #[test]
    fn malformed_formula_never_rewrites_to_a_different_formula() {
        let source = b"#!marksheet 0.1\n@sheet main \"Main\"\n@block A1 csv\n=SUM(\n@end\n";
        let document = parse(source);

        assert!(canonicalize(&document).is_err());
        assert_eq!(document.source_bytes(), source);
    }
}
