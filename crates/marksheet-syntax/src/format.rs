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
                    b',',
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
        #[cfg(debug_assertions)]
        assert_markerless_output_readmits(document, &output, canonicalize_formulas);
        return Ok(output);
    }
    while output.last() == Some(&b'\n') {
        output.pop();
    }
    output.push(b'\n');
    #[cfg(debug_assertions)]
    assert_extended_output_readmits(document, &output);
    Ok(output)
}

/// Re-admits markerless canonical output and checks that it re-opens as the
/// same source form carrying the same cell values.
///
/// `marksheet-convert`'s CSV exporter and the CLI's format gate both re-admit
/// their artifacts; this is the canonicalizer's equivalent. It is
/// `debug_assertions`-only on purpose. The check costs a second full parse and
/// lowering of the output, which would roughly double the release cost of
/// `fmt` on its hot path, and a violated invariant has no correct release
/// recovery: quoting is the only lever the formatter has, so once the emitted
/// bytes select another grammar there is no other spelling to fall back to,
/// and `canonicalize` must not report a formatter defect as a document
/// diagnostic the document does not have. A failure here is a defect in this
/// module, so a debug panic is the honest outcome.
#[cfg(debug_assertions)]
fn assert_markerless_output_readmits(
    document: &ParsedDocument,
    output: &[u8],
    canonicalize_formulas: bool,
) {
    if !(document.is_bare_csv() || document.is_aligned_grid() || document.is_markdown_table()) {
        return;
    }
    let reparsed = crate::parse(output);
    let printed = String::from_utf8_lossy(output);
    assert_eq!(
        reparsed.source_form(),
        document.source_form(),
        "canonical formatting changed the source form of {:?} into {printed:?}",
        String::from_utf8_lossy(document.source_bytes())
    );
    assert_eq!(
        markerless_canonical_values(document, canonicalize_formulas),
        markerless_canonical_values(&reparsed, canonicalize_formulas),
        "canonical formatting changed the cell values of {:?} into {printed:?}",
        String::from_utf8_lossy(document.source_bytes())
    );
}

/// Re-admits extended canonical output and checks that it re-opens as an
/// extended document meaning the same thing.
///
/// The extended form is the only one that carries `@name`, `@table`, `@style`,
/// `@apply`, `@fill`, `@column`, `@row`, and `@extension` directives, so it is
/// the only form where a directive-level rewrite can change meaning. Cell
/// spelling alone cannot see that: collapsing a one-cell named range into a
/// named cell leaves every cell untouched and still changes what the workbook
/// means. The comparison is therefore the lowered workbook, on the axis
/// [`crate::semantics::workbook_semantics`] defines.
///
/// The `debug_assertions` rationale is the one
/// [`assert_markerless_output_readmits`] documents: a second parse and
/// lowering of the output on `fmt`'s hot path, guarding an invariant whose
/// violation is a defect in this module rather than a document diagnostic.
#[cfg(debug_assertions)]
fn assert_extended_output_readmits(document: &ParsedDocument, output: &[u8]) {
    let reparsed = crate::parse(output);
    let printed = String::from_utf8_lossy(output);
    assert_eq!(
        reparsed.source_form(),
        document.source_form(),
        "canonical formatting changed the source form of {:?} into {printed:?}",
        String::from_utf8_lossy(document.source_bytes())
    );
    let (Some(before), Some(after)) = (&document.workbook, &reparsed.workbook) else {
        // A document that lowered to a workbook must still lower to one; a
        // document that did not lower has no semantics to compare.
        assert!(
            document.workbook.is_none(),
            "canonical formatting stopped {:?} from lowering to a workbook as {printed:?}",
            String::from_utf8_lossy(document.source_bytes())
        );
        return;
    };
    let source = String::from_utf8_lossy(document.source_bytes());
    crate::semantics::assert_semantics_preserved(
        "canonical formatting",
        &crate::semantics::SemanticSide {
            label: "source",
            source: Some(source.as_ref()),
            workbook: before,
        },
        &crate::semantics::SemanticSide {
            label: "canonical output",
            source: Some(printed.as_ref()),
            workbook: after,
        },
    );
}

/// Returns the canonical scalar spelling of every cell in the single implicit
/// block a markerless document lowers to, or `None` when it did not lower to
/// exactly that shape.
///
/// Canonical spelling, not the raw `Value`, is the content this rewrite must
/// preserve: canonicalizing a formula deliberately rewrites the source
/// spelling a `Value::Formula` carries.
#[cfg(debug_assertions)]
fn markerless_canonical_values(
    document: &ParsedDocument,
    canonicalize_formulas: bool,
) -> Option<Vec<Vec<String>>> {
    let workbook = document.workbook.as_ref()?;
    let [sheet] = workbook.sheets.as_slice() else {
        return None;
    };
    let [marksheet_model::SheetItem::Block(block)] = sheet.items.as_slice() else {
        return None;
    };
    Some(
        block
            .cells
            .iter()
            .map(|row| {
                row.iter()
                    .map(|cell| canonical_scalar(&cell.value, canonicalize_formulas))
                    .collect()
            })
            .collect(),
    )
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
    format_csv_records(
        output,
        &block.records,
        block.encoding.delimiter(),
        true,
        false,
        canonicalize_formulas,
    );
    output.extend_from_slice(b"@end\n");
}

fn format_csv_records(
    output: &mut Vec<u8>,
    records: &[CsvRecord],
    delimiter: u8,
    protect_end: bool,
    protect_rich_marker: bool,
    canonicalize_formulas: bool,
) {
    let protect_markdown_signature =
        protect_rich_marker && bare_records_would_select_markdown(records, canonicalize_formulas);
    for (row_index, record) in records.iter().enumerate() {
        for (index, field) in record.fields.iter().enumerate() {
            if index != 0 {
                output.push(delimiter);
            }
            let scalar = canonical_scalar(
                &Value::from_csv_field(&field.decoded),
                canonicalize_formulas,
            );
            let must_quote_end = protect_end && record.fields.len() == 1 && scalar == "@end";
            let must_quote_source_form_marker = protect_rich_marker
                && row_index == 0
                && index == 0
                && first_field_selects_other_source_form(&scalar, record.fields.len() == 1);
            let must_quote_markdown_signature = protect_markdown_signature
                && row_index == 1
                && index == 0
                && record.fields.len() == 1;
            output.extend_from_slice(
                delimited_quote(
                    &scalar,
                    must_quote_end
                        || must_quote_source_form_marker
                        || must_quote_markdown_signature,
                    delimiter,
                )
                .as_bytes(),
            );
        }
        output.push(b'\n');
    }
}

/// Reports whether the first field of a bare document's first record must be
/// quoted so the emitted bytes keep selecting the bare CSV grammar.
///
/// The grammar is selected from byte zero.  A canonical text scalar can lose
/// its apostrophe escape, so a bare document must not silently become a rich
/// document when it is formatted.  A first-row one-field record is otherwise
/// eligible for aligned-grid selection too, so a delimiter-shaped scalar stays
/// quoted rather than being split into an aligned row.
fn first_field_selects_other_source_form(scalar: &str, sole_field: bool) -> bool {
    scalar.starts_with("#!marksheet")
        || scalar.starts_with('\u{feff}')
        || (sole_field && contains_qualified_aligned_delimiter(scalar))
}

/// Reports whether leaving the second record's sole field unquoted would make
/// the emitted document re-open as a Markdown table.
///
/// Markdown selection reads physical lines rather than CSV records, so the
/// candidate must carry the header spelling the formatter is actually about to
/// emit: force-quoting the header changes the raw pipe count of its line, and
/// judging the unforced spelling instead both drops quotes the emitted bytes
/// still need and adds quotes they no longer need. `field_position` in
/// `marksheet-convert`'s CSV exporter makes the same emitted-prefix judgement.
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
    let emitted_header = csv_quote(
        &header,
        first_field_selects_other_source_form(&header, true),
    );

    // Force quoting only where it actually withdraws the signature: a
    // spelling that already declines Markdown selection needs no protection.
    // The second clause is defensive symmetry with the mirrored guards in
    // `marksheet-convert` and `marksheet-edit`: a quoted delimiter row always
    // starts its physical line with a quote, which no alignment token
    // admits, so today it cannot be the deciding factor.
    markdown_candidate_selects(&emitted_header, &csv_quote(&delimiter, false))
        && !markdown_candidate_selects(&emitted_header, &csv_quote(&delimiter, true))
}

fn markdown_candidate_selects(emitted_header: &str, delimiter_field: &str) -> bool {
    let mut candidate = Vec::with_capacity(emitted_header.len() + delimiter_field.len() + 2);
    candidate.extend_from_slice(emitted_header.as_bytes());
    candidate.push(b'\n');
    candidate.extend_from_slice(delimiter_field.as_bytes());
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

/// Rewrites an isolated CRLF to LF inside an opaque extension payload and
/// copies every other byte verbatim.
///
/// SPEC section 18 item 12 normalizes only an isolated CRLF here — one whose
/// carriage return is not itself immediately preceded by a carriage return. A
/// lone carriage return is unknown payload data that SPEC section 17 requires a
/// lossless editor to keep byte-for-byte, so canonical output must not rewrite
/// it either, and `\r\r\n` is a lone carriage return followed by CRLF.
/// Rewriting that CRLF would leave the surviving carriage return against the
/// new LF, so a second canonicalization would read the pair as a line ending
/// and delete a payload byte item 12 promises to preserve. Skipping it is what
/// makes this function idempotent: the bytes it emits never contain an isolated
/// CRLF for a second pass to rewrite.
///
/// The payload always begins just after a directive's terminating LF, so an
/// opening CRLF at index zero is never preceded by a carriage return.
fn normalize_line_endings(output: &mut Vec<u8>, bytes: &[u8]) {
    let mut index = 0;
    while index < bytes.len() {
        let isolated_crlf = bytes[index] == b'\r'
            && bytes.get(index + 1) == Some(&b'\n')
            && (index == 0 || bytes[index - 1] != b'\r');
        if isolated_crlf {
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
            |(id, target)| format!("{id} = {}", canonical_name_target(target.trim())),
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

/// Canonicalizes a `@name` target, whose spelling carries the reference's
/// kind rather than merely locating cells.
///
/// `sheet!A1` declares a scalar named cell, while `sheet!A1:A1` declares a
/// one-cell named range that still yields `#VALUE!` in scalar position (SPEC
/// section 13.4). Collapsing the second spelling through `Display for Range`
/// the way [`canonical_target`] does would rewrite the declaration into a
/// named cell, so formatting would change what the workbook means. An
/// `@apply`, `@fill`, or anchor target carries no such kind and keeps the
/// collapsed canonical spelling.
fn canonical_name_target(target: &str) -> String {
    if let Some((sheet, reference)) = target.split_once('!') {
        // Cell syntax is tried first, matching how names are lowered, so only
        // a target that is not already a plain coordinate is spelled out as a
        // range.
        if Coordinate::parse(reference).is_err() {
            if let Ok(range) = Range::parse(reference) {
                return format!("{sheet}!{}:{}", range.start, range.end);
            }
        }
    }
    canonical_target(target)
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
    delimited_quote(value, force, b',')
}

fn delimited_quote(value: &str, force: bool, delimiter: u8) -> String {
    if force
        || value
            .bytes()
            .any(|byte| byte == delimiter || matches!(byte, b'"' | b'\n' | b'\r'))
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
    use marksheet_model::{NameId, NameTarget, SheetItem, Value};

    use super::{canonical_property_value, canonicalize};
    use crate::parse;

    /// The declared name targets of a document, in identifier order. This is
    /// the semantic axis a canonical rewrite must not disturb.
    fn name_targets(source: &[u8]) -> Vec<(NameId, NameTarget)> {
        let mut targets = parse(source)
            .workbook
            .expect("valid document lowers to a workbook")
            .names
            .iter()
            .map(|name| (name.id.clone(), name.target.clone()))
            .collect::<Vec<_>>();
        targets.sort_by(|left, right| left.0.cmp(&right.0));
        targets
    }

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

    /// A `@name` target's spelling is its kind (SPEC section 13.4): `data!A1`
    /// declares a scalar named cell and `data!A1:A1` a one-cell named range
    /// that still yields `#VALUE!` in scalar position. Canonical formatting
    /// may upper-case a target but must not collapse the range spelling, which
    /// would rewrite what the workbook computes. An `@apply` target carries no
    /// such kind and keeps the collapsed spelling.
    #[test]
    fn canonical_formatting_preserves_a_one_cell_named_range() {
        let source = b"#!marksheet 0.1\n@name one_range = data!a1:a1\n@name one_cell = data!a1\n@name wide = data!a1:b2\n@style money bold=true\n\n@sheet data \"Data\"\n@apply a1:a1 money\n@block A1 csv\nValue\n1\n@end\n";

        let formatted = canonical(source);
        let text = String::from_utf8(formatted.clone()).expect("canonical output is UTF-8");

        assert!(text.contains("@name one_range = data!A1:A1\n"), "{text}");
        assert!(text.contains("@name one_cell = data!A1\n"), "{text}");
        assert!(text.contains("@name wide = data!A1:B2\n"), "{text}");
        // A style application covers the same cells under either spelling, so
        // it keeps the collapsed canonical form.
        assert!(text.contains("@apply A1 money\n"), "{text}");

        let reparsed = parse(&formatted);
        assert!(!reparsed.has_errors(), "{text}");
        let names = reparsed.workbook.expect("valid workbook").names;
        for name in &names {
            let expected_range = name.id.as_str() != "one_cell";
            assert_eq!(
                matches!(name.target, NameTarget::Range(_)),
                expected_range,
                "{} kept the wrong kind: {text}",
                name.id
            );
        }
    }

    /// Formatting a workbook must be semantics-preserving and stable, so the
    /// declared name targets survive the rewrite unchanged and a second pass
    /// changes nothing.
    #[test]
    fn canonical_name_target_formatting_is_semantics_preserving_and_idempotent() {
        let source = b"#!marksheet 0.1\n@name one_range = data!a1:a1\n@name one_cell = data!a1\n@sheet data \"Data\"\n@block A1 csv\nValue\n1\n@end\n";

        let formatted = canonical(source);

        assert_eq!(name_targets(source), name_targets(&formatted));
        assert_eq!(canonical(&formatted), formatted);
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
        let source = b"#!marksheet 0.1\n@style tiny font-size=0.0000001\n@sheet s \"Sheet\"\n@column a width=0.0000001\n@row 1 height=100000000000000000000\n@row 2 height=1000000000000000000000\n";

        let once = canonical(source);
        assert_eq!(
            once,
            b"#!marksheet 0.1\n@style tiny font-size=1e-7\n\n@sheet s \"Sheet\"\n@column A width=1e-7\n@row 1 height=100000000000000000000\n@row 2 height=1e21\n"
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

    /// Header spellings crossing every first-field force-quote trigger (rich
    /// marker, byte-order mark, qualified aligned delimiter, none) with the
    /// raw pipe counts that decide Markdown-table selection.
    const MARKDOWN_SIGNATURE_HEADERS: &[&str] = &[
        "a|b",
        "x|y|z",
        "#!marksheet|a|b",
        "#!marksheet|a|b|",
        "|#!marksheet|a|b|",
        "\u{feff}a|b",
        "\u{feff}a|b|",
        "\u{feff}a|",
        "|a|",
        "|a \u{2502} b|",
        "a \u{2502} b|c",
        "a \u{2502} b|c|",
        "#!marksheet a \u{2502} b|c|d",
    ];

    /// Second-record spellings, both delimiter-shaped and not, at the widths
    /// that can match or miss each header candidate above.
    const MARKDOWN_SIGNATURE_DELIMITERS: &[&str] = &[
        "---|---",
        "---|---|---",
        ":---|---:|:---:",
        "--- | ---",
        "---",
        "a|b",
        "not-a-delimiter",
    ];

    /// Builds a bare CSV document whose records carry exactly `values`. Every
    /// field is RFC-quoted, which keeps the source itself out of the
    /// Markdown-table and aligned-grid signatures without changing any value.
    fn quoted_bare_source(values: &[&str]) -> Vec<u8> {
        let mut source = String::new();
        for value in values {
            source.push('"');
            source.push_str(&value.replace('"', "\"\""));
            source.push_str("\"\n");
        }
        source.into_bytes()
    }

    /// Cell values of the single implicit block a markerless document lowers
    /// to. This is the semantic content canonical formatting must preserve.
    fn implicit_values(source: &[u8]) -> Vec<Vec<Value>> {
        let document = parse(source);
        assert!(
            !document.has_errors(),
            "expected a valid document: {:?}",
            document.diagnostics
        );
        let workbook = document.workbook.as_ref().expect("valid workbook");
        let [sheet] = workbook.sheets.as_slice() else {
            panic!("expected one implicit sheet");
        };
        let [SheetItem::Block(block)] = sheet.items.as_slice() else {
            panic!("expected one implicit block");
        };
        block
            .cells
            .iter()
            .map(|row| row.iter().map(|cell| cell.value.clone()).collect())
            .collect()
    }

    /// Rebuilds canonical output with the second record's protective quotes
    /// removed, or `None` when that record is unquoted or its quoting is
    /// intrinsic to RFC 4180 rather than a source-form guard.
    fn without_delimiter_row_quotes(canonical: &[u8]) -> Option<Vec<u8>> {
        let text = std::str::from_utf8(canonical).ok()?;
        let mut lines = text.split_inclusive('\n');
        let header = lines.next()?;
        let second = lines.next()?;
        let rest = lines.collect::<String>();
        let inner = second
            .strip_suffix('\n')?
            .strip_prefix('"')?
            .strip_suffix('"')?;
        if inner
            .bytes()
            .any(|byte| matches!(byte, b',' | b'"' | b'\n' | b'\r'))
        {
            return None;
        }
        Some(format!("{header}{inner}\n{rest}").into_bytes())
    }

    #[test]
    fn force_quoted_bare_header_keeps_the_markdown_delimiter_row_protected() {
        // A1 carries the qualified aligned delimiter that force-quotes the
        // header, so the emitted header exposes two raw pipes that the
        // unforced spelling hides inside Markdown's border columns.
        let source = "\"|a \u{2502} b|\"\n\"---|---|---\"\n".as_bytes();
        let document = parse(source);
        assert!(document.is_bare_csv());
        assert!(!document.has_errors(), "{:?}", document.diagnostics);

        let once = canonicalize(&document).expect("valid document");
        assert_eq!(once, "\"|a \u{2502} b|\"\n\"---|---|---\"\n".as_bytes());

        let reparsed = parse(&once);
        assert!(
            reparsed.is_bare_csv(),
            "canonical bare CSV must not become a Markdown table: {}",
            String::from_utf8_lossy(&once)
        );
        assert_eq!(implicit_values(source), implicit_values(&once));
        assert_eq!(canonicalize(&reparsed).expect("valid document"), once);
    }

    #[test]
    fn force_quoted_bare_header_that_withdraws_the_signature_needs_no_extra_quoting() {
        // Forcing the rich-marker quotes exposes the trailing border pipe as a
        // fourth Markdown column, so the three-column delimiter row no longer
        // completes the signature and must stay unquoted.
        let source = b"\"#!marksheet|a|b|\"\n\"---|---|---\"\n";
        let document = parse(source);
        assert!(document.is_bare_csv());
        assert!(!document.has_errors(), "{:?}", document.diagnostics);

        let once = canonicalize(&document).expect("valid document");
        assert_eq!(once, b"\"#!marksheet|a|b|\"\n---|---|---\n");

        let reparsed = parse(&once);
        assert!(reparsed.is_bare_csv(), "{}", String::from_utf8_lossy(&once));
        assert_eq!(implicit_values(source), implicit_values(&once));
        assert_eq!(canonicalize(&reparsed).expect("valid document"), once);
    }

    // The matrix compares raw scalar values, which is exact for the
    // text/number spellings it holds today; a formula entry would be
    // rewritten by canonicalization and needs `canonical_scalar`
    // comparison instead.
    #[test]
    fn bare_csv_markdown_signature_quoting_is_value_form_and_quote_stable() {
        for header in MARKDOWN_SIGNATURE_HEADERS {
            for delimiter in MARKDOWN_SIGNATURE_DELIMITERS {
                for trailing in [None, Some("z")] {
                    let mut values = vec![*header, *delimiter];
                    values.extend(trailing);
                    let source = quoted_bare_source(&values);
                    let document = parse(&source);
                    assert!(document.is_bare_csv(), "{values:?}");
                    assert!(
                        !document.has_errors(),
                        "{values:?}: {:?}",
                        document.diagnostics
                    );

                    let once = canonicalize(&document).expect("valid document");
                    let printed = String::from_utf8_lossy(&once).into_owned();
                    let reparsed = parse(&once);
                    assert!(
                        reparsed.is_bare_csv(),
                        "canonical formatting changed source form for {values:?}: {printed:?}"
                    );
                    assert!(
                        !reparsed.has_errors(),
                        "canonical formatting invalidated {values:?}: {:?}",
                        reparsed.diagnostics
                    );
                    assert_eq!(
                        implicit_values(&source),
                        implicit_values(&once),
                        "canonical formatting changed values for {values:?}: {printed:?}"
                    );
                    assert_eq!(
                        canonicalize(&reparsed).expect("valid document"),
                        once,
                        "canonical formatting is not idempotent for {values:?}: {printed:?}"
                    );

                    let Some(unquoted) = without_delimiter_row_quotes(&once) else {
                        continue;
                    };
                    let relaxed = parse(&unquoted);
                    assert!(
                        !relaxed.is_bare_csv() || relaxed.has_errors(),
                        "protective quoting was not needed for {values:?}: {printed:?}"
                    );
                }
            }
        }
    }
}
