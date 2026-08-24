#![allow(clippy::too_many_lines)] // The streaming CSV state machine is clearer kept contiguous.

use std::collections::{BTreeMap, BTreeSet};

use marksheet_calc::{
    PreparedWorkbook,
    formula::{
        A1Move, Expr, ExprKind, FormulaRewrite, FormulaTemplate, ParseLimits, Reference,
        format_formula, parse, rewrite_formula,
    },
    prepare::{PrepareLimits, PreparedSheet},
};
use marksheet_model::{
    Block, Cell, Coordinate, FormulaSource, Range, Sheet, SheetId, SheetItem, Table, TableId,
    Value, Workbook, canonical_number,
};
use time::format_description::well_known::Rfc3339;

use crate::{
    Conversion, ConversionEvent, ConversionFailure, ConversionFeature, ConversionLimits,
    ConversionLocation, ConversionReport, ConversionResult, ConvertError, ConvertErrorCode,
    FormatDescriptor, FormulaDisposition, FormulaEvent,
    formula_profile::validate_formula_expression,
};

/// CSV export cannot infer a used range. Callers must name one finite source.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CsvExportSelection {
    Range { sheet: SheetId, range: Range },
    Table { table: TableId },
}

/// CSV import always creates one sheet and one explicitly shaped item.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CsvImportSelection {
    /// The CSV dimensions must exactly match this destination range.
    Range {
        sheet: SheetId,
        label: String,
        range: Range,
    },
    /// The first CSV row is the table header.
    Table {
        sheet: SheetId,
        label: String,
        table: TableId,
        anchor: Coordinate,
    },
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum CsvState {
    Start,
    Unquoted,
    Quoted,
    AfterQuote,
}

/// Exports exactly the requested table or rectangle using Marksheet scalar
/// spellings and RFC 4180 quoting. Output always uses LF and a terminal LF.
///
/// # Errors
///
/// Returns an error for an unresolved selection, invalid workbook, malformed
/// formula fill, or resource limit. No partial byte vector is returned.
pub fn export_csv(
    workbook: &Workbook,
    selection: &CsvExportSelection,
    limits: ConversionLimits,
) -> ConversionResult<Vec<u8>> {
    export_csv_inner(workbook, selection, limits).map_err(|error| {
        let feature = if error.code == ConvertErrorCode::InvalidSelection {
            "csv_selection"
        } else {
            "source_workbook"
        };
        ConversionFailure::new(
            error,
            FormatDescriptor::marksheet_ir(),
            FormatDescriptor::csv(),
            feature,
        )
    })
}

fn export_csv_inner(
    workbook: &Workbook,
    selection: &CsvExportSelection,
    limits: ConversionLimits,
) -> Result<Conversion<Vec<u8>>, ConvertError> {
    if workbook.sheets.len() > limits.max_sheets {
        return Err(resource("sheet count exceeds the configured limit"));
    }
    let prepared = PreparedWorkbook::build(
        workbook,
        PrepareLimits {
            max_range_cells: limits.max_cells,
            max_virtual_cells: limits.max_cells,
        },
    )
    .map_err(|error| invalid_workbook(format!("workbook cannot be projected: {error}")))?;

    let (sheet, range, table_selection) = match selection {
        CsvExportSelection::Range { sheet, range } => (
            prepared.sheet(sheet).ok_or_else(|| {
                ConvertError::new(
                    ConvertErrorCode::InvalidSelection,
                    format!("unknown sheet {sheet}"),
                )
            })?,
            *range,
            None,
        ),
        CsvExportSelection::Table { table } => {
            let table_index = prepared.table(table).ok_or_else(|| {
                ConvertError::new(
                    ConvertErrorCode::InvalidSelection,
                    format!("unknown table {table}"),
                )
            })?;
            let owner = prepared
                .sheet(&table_index.sheet)
                .ok_or_else(|| invalid_workbook("prepared table has no owning sheet".to_owned()))?;
            (owner, table_index.footprint, Some(table.clone()))
        }
    };

    let width = range
        .width()
        .map_err(|error| invalid_selection(error.to_string()))?;
    let height = range
        .height()
        .map_err(|error| invalid_selection(error.to_string()))?;
    let area = width
        .checked_mul(height)
        .ok_or_else(|| resource("CSV selection area overflows u64"))?;
    if area > limits.max_cells {
        return Err(resource("CSV selection exceeds the configured cell limit"));
    }
    if matches!(selection, CsvExportSelection::Range { .. })
        && !range_has_selected_cell(sheet, range)
    {
        return Err(invalid_selection(format!(
            "selected range {range} contains no authored or fill-derived cell"
        )));
    }

    let mut report =
        ConversionReport::new(FormatDescriptor::marksheet_ir(), FormatDescriptor::csv());
    match selection {
        CsvExportSelection::Range { sheet, range } => report.exact_event(
            ConversionEvent::new(
                ConversionFeature::Other("selected_range".to_owned()),
                "the explicitly selected rectangle was exported",
            )
            .at(ConversionLocation::range(sheet.clone(), *range)),
        ),
        CsvExportSelection::Table { table } => report.exact_event(
            ConversionEvent::new(
                ConversionFeature::Other("selected_table".to_owned()),
                "the explicitly selected table rectangle was exported",
            )
            .at(ConversionLocation::table(table.clone())),
        ),
    }
    let mut output = Vec::new();
    let mut formula_count = 0_u64;
    for row in range.start.row..=range.end.row {
        for column in range.start.column..=range.end.column {
            if column != range.start.column {
                push_bounded(&mut output, b",", limits)?;
            }
            let coordinate = Coordinate { column, row };
            let projected = project_selected_cell(
                sheet,
                range,
                coordinate,
                &workbook.settings.formula_profile,
                limits,
                &mut formula_count,
            )?;
            if let Some(value) = projected.value {
                let spelling = scalar_spelling(&value)?;
                // Bare CSV has no escape for a carriage return: a quoted CR is
                // the literal byte, which SPEC section 2 rejects as a line
                // ending (`MS1102`) and which `parse_csv` below refuses on the
                // way back in. Reading the artifact would also silently rewrite
                // the value, so refuse the export the way the canonical
                // serializer (`MS2201`) and the focused editor already do.
                if spelling.contains('\r') {
                    return Err(
                        invalid_workbook("a carriage return has no bare CSV spelling")
                            .at(ConversionLocation::cell(sheet.id.clone(), coordinate)),
                    );
                }
                let encoded = quote_csv(
                    &spelling,
                    field_position(range, coordinate, width, &output, &spelling),
                );
                push_bounded(&mut output, encoded.as_bytes(), limits)?;
                if let Value::Formula(formula) = value {
                    report.formula(FormulaEvent {
                        disposition: projected
                            .formula_disposition
                            .expect("formula projections carry a disposition"),
                        source: (!projected.materialized_fill).then_some(
                            projected
                                .source_formula
                                .expect("formula projections retain source spelling"),
                        ),
                        destination: Some(formula.as_str().to_owned()),
                        locations: vec![ConversionLocation::cell(sheet.id.clone(), coordinate)],
                    });
                }
            }
        }
        push_bounded(&mut output, b"\n", limits)?;
    }

    let omission_location = if let Some(table) = table_selection {
        ConversionLocation::table(table)
    } else {
        ConversionLocation::range(sheet.id.clone(), range)
    };
    // Post-export re-admission. The field guards in `quote_csv` keep the
    // rich-profile marker, a byte-order mark, and the aligned-grid delimiter
    // signature out of the positions that select another source form, and a
    // record with a sibling field always carries the comma that declines
    // aligned-grid selection. Markdown-table selection reads physical lines
    // rather than CSV records, so a quoted multiline first record can still
    // present the signature, and no quoting can withdraw it. Refuse rather
    // than write an artifact that re-opens as a different workbook. The CLI
    // additionally re-admits every artifact through the real parser.
    if selects_markdown_table(&output) {
        return Err(invalid_workbook(
            "the exported CSV would re-open as a Markdown table rather than bare CSV",
        )
        .at(omission_location));
    }
    record_csv_omissions(workbook, &mut report, omission_location);
    Ok(Conversion {
        value: output,
        report: report.finish(),
    })
}

/// Imports strict UTF-8 RFC 4180 CSV into one explicitly selected range or
/// table. The operation is atomic and performs no file I/O.
///
/// # Errors
///
/// Returns an error for malformed/ragged CSV, invalid scalar spellings,
/// selection dimension mismatch, invalid table headers, or resource limits.
pub fn import_csv(
    bytes: &[u8],
    selection: &CsvImportSelection,
    limits: ConversionLimits,
) -> ConversionResult<Workbook> {
    import_csv_inner(bytes, selection, limits).map_err(|error| {
        ConversionFailure::new(
            error,
            FormatDescriptor::csv(),
            FormatDescriptor::marksheet_ir(),
            "source_csv",
        )
    })
}

fn import_csv_inner(
    bytes: &[u8],
    selection: &CsvImportSelection,
    limits: ConversionLimits,
) -> Result<Conversion<Workbook>, ConvertError> {
    limits.check_input(bytes.len())?;
    if bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
        return Err(invalid_csv(
            "UTF-8 BOM is not accepted by the strict CSV profile",
        ));
    }
    let rows = parse_csv(bytes, limits)?;
    let height = u64::try_from(rows.len()).map_err(|_| resource("CSV row count overflow"))?;
    let width = u64::try_from(rows[0].len()).map_err(|_| resource("CSV width overflow"))?;
    let anchor = match selection {
        CsvImportSelection::Range { range, .. } => range.start,
        CsvImportSelection::Table { anchor, .. } => *anchor,
    };
    let formulas = rows
        .iter()
        .enumerate()
        .flat_map(|(row, values)| {
            values
                .iter()
                .enumerate()
                .filter_map(move |(column, value)| match value {
                    Value::Formula(formula) => Some((row, column, formula.as_str().to_owned())),
                    _ => None,
                })
        })
        .collect::<Vec<_>>();

    validate_csv_formulas(
        &formulas,
        anchor,
        &sheet_id_for_selection(selection),
        limits,
    )?;

    let (sheet_id, label, item) = match selection {
        CsvImportSelection::Range {
            sheet,
            label,
            range,
        } => {
            let expected_width = range
                .width()
                .map_err(|error| invalid_selection(error.to_string()))?;
            let expected_height = range
                .height()
                .map_err(|error| invalid_selection(error.to_string()))?;
            if width != expected_width || height != expected_height {
                return Err(invalid_selection(format!(
                    "CSV is {width}x{height}, but selected range {range} is {expected_width}x{expected_height}"
                )));
            }
            let block = Block::new(range.start, into_cells(rows))
                .map_err(|error| invalid_csv(error.to_string()))?;
            (sheet.clone(), label.clone(), SheetItem::Block(block))
        }
        CsvImportSelection::Table {
            sheet,
            label,
            table,
            anchor,
        } => {
            validate_headers(&rows)?;
            let block = Block::new(*anchor, into_cells(rows))
                .map_err(|error| invalid_csv(error.to_string()))?;
            block
                .footprint()
                .map_err(|error| invalid_selection(error.to_string()))?;
            (
                sheet.clone(),
                label.clone(),
                SheetItem::Table(Table {
                    id: table.clone(),
                    block,
                    origin: None,
                }),
            )
        }
    };

    let workbook = Workbook {
        sheets: vec![Sheet {
            id: sheet_id.clone(),
            label,
            items: vec![item],
            origin: None,
        }],
        ..Workbook::default()
    };
    let mut report =
        ConversionReport::new(FormatDescriptor::csv(), FormatDescriptor::marksheet_ir());
    let target_location = match selection {
        CsvImportSelection::Range { range, .. } => {
            ConversionLocation::range(sheet_id.clone(), *range)
        }
        CsvImportSelection::Table { table, .. } => {
            ConversionLocation::table_on_sheet(sheet_id.clone(), table.clone())
        }
    };
    report.exact_event(
        ConversionEvent::new(
            ConversionFeature::Other("csv_target".to_owned()),
            "CSV was placed into the explicitly selected sheet target",
        )
        .at(target_location),
    );
    report.exact_event(ConversionEvent::new(
        ConversionFeature::Cell,
        format!("imported {width} columns and {height} rows without inference"),
    ));
    if matches!(selection, CsvImportSelection::Table { .. }) {
        report.exact_event(ConversionEvent::new(
            ConversionFeature::Table,
            "the explicit target table and header row were created",
        ));
    }
    for (row, column, formula) in formulas {
        let coordinate = anchor
            .offset(
                u64::try_from(column).unwrap_or(u64::MAX),
                u64::try_from(row).unwrap_or(u64::MAX),
            )
            .map_err(|error| invalid_selection(error.to_string()))?;
        report.formula(FormulaEvent {
            disposition: FormulaDisposition::Preserved,
            source: Some(formula.clone()),
            destination: Some(formula),
            locations: vec![ConversionLocation::cell(sheet_id.clone(), coordinate)],
        });
    }
    Ok(Conversion {
        value: workbook,
        report: report.finish(),
    })
}

/// One selected source cell after fill materialization and formula relocation.
///
/// A selected export is represented as the implicit A1 grid on `sheet1`.
/// Consequently, callers must use this projection rather than copying a
/// source value directly: formula identities have to be relocated with the
/// selected rectangle.
#[derive(Clone, Debug)]
pub(crate) struct SelectedCellProjection {
    pub value: Option<Value>,
    pub source_formula: Option<String>,
    pub formula_disposition: Option<FormulaDisposition>,
    pub materialized_fill: bool,
}

/// Projects one source coordinate into the selected implicit A1 grid.
///
/// Virtual fill formulas are bound at `coordinate` before relocation. Every
/// formula reference must resolve to an A1 cell or finite range entirely
/// within `selection` on `sheet`; names, structured references, other sheets,
/// and outside references cannot survive the one-sheet selected export.
pub(crate) fn project_selected_cell(
    sheet: &PreparedSheet,
    selection: Range,
    coordinate: Coordinate,
    formula_profile: &str,
    limits: ConversionLimits,
    formula_count: &mut u64,
) -> Result<SelectedCellProjection, ConvertError> {
    let materialized_fill = sheet.virtual_cell(coordinate).is_some();
    let formula_present = materialized_fill
        || sheet
            .authored_cell(coordinate)
            .is_some_and(|authored| matches!(authored.cell.value, Value::Formula(_)));
    if formula_present {
        *formula_count = formula_count
            .checked_add(1)
            .ok_or_else(|| resource("selected formula count overflow"))?;
        if *formula_count > limits.max_formulas {
            return Err(resource(
                "selected formula count exceeds the configured limit",
            ));
        }
        if formula_profile != "portable-a1@1" {
            return Err(unsupported(format!(
                "formula-bearing selected export does not support source profile {formula_profile:?}"
            ))
            .at(ConversionLocation::cell(sheet.id.clone(), coordinate)));
        }
    }
    let value = selected_value(sheet, coordinate, limits)?;
    let Some(value) = value else {
        return Ok(SelectedCellProjection {
            value: None,
            source_formula: None,
            formula_disposition: None,
            materialized_fill: false,
        });
    };
    let Value::Formula(formula) = value else {
        return Ok(SelectedCellProjection {
            value: Some(value),
            source_formula: None,
            formula_disposition: None,
            materialized_fill: false,
        });
    };

    check_string_bytes(formula.as_str(), limits)?;

    let relocated = relocate_selected_formula(&formula, sheet, selection, coordinate, limits)?;
    let formula_disposition = if materialized_fill || relocated != formula {
        FormulaDisposition::Translated
    } else {
        FormulaDisposition::Preserved
    };
    Ok(SelectedCellProjection {
        value: Some(Value::Formula(relocated)),
        source_formula: Some(formula.as_str().to_owned()),
        formula_disposition: Some(formula_disposition),
        materialized_fill,
    })
}

fn selected_value(
    sheet: &PreparedSheet,
    coordinate: Coordinate,
    limits: ConversionLimits,
) -> Result<Option<Value>, ConvertError> {
    if let Some(virtual_cell) = sheet.virtual_cell(coordinate) {
        let parse_limits = formula_parse_limits(limits);
        let parsed = parse(virtual_cell.formula.as_str(), &parse_limits)
            .map_err(|error| invalid_workbook(format!("invalid fill formula: {error}")))?;
        let adjusted = FormulaTemplate::new(virtual_cell.fill_anchor, parsed)
            .bind(coordinate)
            .map_err(|error| invalid_workbook(format!("fill adjustment failed: {error}")))?;
        let source = format_formula(&adjusted)
            .map_err(|error| invalid_workbook(format!("fill formatting failed: {error}")))?;
        return FormulaSource::new(source)
            .map(Value::Formula)
            .map(Some)
            .map_err(|error| invalid_workbook(error.to_string()));
    }
    Ok(sheet
        .authored_cell(coordinate)
        .map(|authored| authored.cell.value.clone()))
}

pub(crate) fn scalar_spelling(value: &Value) -> Result<String, ConvertError> {
    match value {
        Value::Blank => Ok(String::new()),
        Value::Text(text) => {
            let already_text =
                matches!(Value::parse_strict(text), Ok(Value::Text(parsed)) if parsed == *text);
            Ok(if already_text {
                text.clone()
            } else {
                format!("'{text}")
            })
        }
        Value::Number(number) => canonical_number(*number)
            .map_err(|error| invalid_workbook(format!("invalid number: {error}"))),
        Value::Boolean(value) => Ok(value.to_string()),
        Value::Date(value) => Ok(value.to_string()),
        Value::DateTime(value) => value
            .format(&Rfc3339)
            .map_err(|error| invalid_workbook(format!("invalid datetime: {error}"))),
        Value::Formula(formula) => Ok(formula.as_str().to_owned()),
        Value::Error(error) => Ok(error.token().to_owned()),
    }
}

/// Where a field sits in the exported artifact, which decides whether an
/// otherwise unquoted spelling must be quoted so the bytes keep selecting the
/// bare CSV source form. This mirrors `FieldContext` in `marksheet-edit` and
/// the canonical formatter's record-position guards in `marksheet-syntax`;
/// like the formatter's `bare_records_would_select_markdown`, the
/// Markdown-row decision judges the actually emitted first record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CsvFieldPosition {
    /// A field that cannot influence source-form selection.
    Interior,
    /// The first field of the selection's first record (`range.start`, not
    /// necessarily A1) in an artifact whose first record has at least two
    /// fields. That record's comma already declines aligned-grid selection,
    /// so only the byte-zero markers need protection.
    FirstRecordFirstField,
    /// The sole field of the artifact's first record, which is additionally
    /// eligible for the markerless aligned-grid signature of SPEC section 5.2.
    FirstRecordSoleField,
    /// The sole field of the artifact's second record where leaving it
    /// unquoted would complete a Markdown-table signature (SPEC section 5.3).
    MarkdownDelimiterRow,
}

/// Classifies one exported field, testing the emitted prefix for the
/// Markdown-table signature exactly as the canonical formatter tests its own
/// candidate records.
fn field_position(
    range: Range,
    coordinate: Coordinate,
    width: u64,
    emitted: &[u8],
    spelling: &str,
) -> CsvFieldPosition {
    if coordinate.column == range.start.column && coordinate.row == range.start.row {
        return if width == 1 {
            CsvFieldPosition::FirstRecordSoleField
        } else {
            CsvFieldPosition::FirstRecordFirstField
        };
    }
    if width != 1 || coordinate.row.checked_sub(range.start.row) != Some(1) {
        return CsvFieldPosition::Interior;
    }
    // The second physical line of the artifact carries the Markdown delimiter
    // signature. Judge the real emitted bytes so a multiline first record is
    // measured on its own physical lines, and force quoting only when quoting
    // actually withdraws the signature; the export gate refuses the rest.
    let plain = quote_csv(spelling, CsvFieldPosition::Interior);
    if !selects_markdown_table(&markdown_candidate(emitted, &plain)) {
        return CsvFieldPosition::Interior;
    }
    let quoted = quote_csv(spelling, CsvFieldPosition::MarkdownDelimiterRow);
    if selects_markdown_table(&markdown_candidate(emitted, &quoted)) {
        return CsvFieldPosition::Interior;
    }
    CsvFieldPosition::MarkdownDelimiterRow
}

fn markdown_candidate(emitted: &[u8], field: &str) -> Vec<u8> {
    let mut candidate = Vec::with_capacity(emitted.len() + field.len() + 1);
    candidate.extend_from_slice(emitted);
    candidate.extend_from_slice(field.as_bytes());
    candidate.push(b'\n');
    candidate
}

pub(crate) fn quote_csv(value: &str, position: CsvFieldPosition) -> String {
    let selects_other_form = match position {
        CsvFieldPosition::Interior => false,
        CsvFieldPosition::FirstRecordFirstField => starts_with_source_form_marker(value),
        CsvFieldPosition::FirstRecordSoleField => {
            starts_with_source_form_marker(value) || contains_qualified_aligned_delimiter(value)
        }
        CsvFieldPosition::MarkdownDelimiterRow => true,
    };
    if selects_other_form
        || value
            .bytes()
            .any(|byte| matches!(byte, b',' | b'"' | b'\r' | b'\n'))
    {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}

fn starts_with_source_form_marker(value: &str) -> bool {
    value.starts_with("#!marksheet") || value.starts_with('\u{feff}')
}

/// Mirrors the aligned-grid delimiter rule of SPEC section 5.2, matching
/// `marksheet-syntax`'s scanner and the identical guard in `marksheet-edit`.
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

/// Mirrors `is_markdown_table_document` in `marksheet-syntax`'s scanner.
///
/// `marksheet-convert` does not depend on the syntax crate, so the content
/// signature is duplicated here the way `marksheet-edit` duplicates the
/// aligned-grid delimiter rule. `markdown_signature_matches_the_reference_parser`
/// cross-checks this predicate against the real parser.
fn selects_markdown_table(source: &[u8]) -> bool {
    let start = usize::from(source.starts_with(&[0xef, 0xbb, 0xbf])) * 3;
    if start >= source.len() {
        return false;
    }
    let (header, header_end) = physical_line(source, start);
    if header_end >= source.len() {
        return false;
    }
    let (delimiter, _) = physical_line(source, header_end);
    let Some(header_width) = visit_markdown_fields(header, |_| true) else {
        return false;
    };
    if header_width < 2 {
        return false;
    }
    visit_markdown_fields(delimiter, |field| {
        is_markdown_alignment(trim_horizontal(field))
    }) == Some(header_width)
}

/// Returns one physical line's content and the offset of the next line.
fn physical_line(source: &[u8], start: usize) -> (&[u8], usize) {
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
    (&source[start..content_end], cursor)
}

/// Visits every Markdown cell of one line, returning the field count unless the
/// visitor rejects a field. Optional edge pipes are structural, and `\|` and
/// `\\` escape their following byte.
fn visit_markdown_fields(line: &[u8], mut visitor: impl FnMut(&[u8]) -> bool) -> Option<usize> {
    let (trimmed_start, trimmed_end) = trim_horizontal_bounds(line);
    let mut content_start = 0;
    let mut fields_end = line.len();
    if trimmed_start < trimmed_end && line[trimmed_start] == b'|' {
        content_start = trimmed_start + 1;
    }
    if trimmed_start < trimmed_end
        && trimmed_end > content_start
        && line[trimmed_end - 1] == b'|'
        && !markdown_pipe_is_escaped(line, trimmed_start, trimmed_end - 1)
    {
        fields_end = trimmed_end - 1;
    }

    let mut count = 0_usize;
    let mut field_start = content_start;
    let mut cursor = content_start;
    while cursor < fields_end {
        if line[cursor] == b'\\'
            && cursor + 1 < fields_end
            && matches!(line[cursor + 1], b'\\' | b'|')
        {
            cursor += 2;
            continue;
        }
        if line[cursor] == b'|' {
            if !visitor(&line[field_start..cursor]) {
                return None;
            }
            count = count.checked_add(1)?;
            field_start = cursor + 1;
        }
        cursor += 1;
    }
    if !visitor(&line[field_start..fields_end]) {
        return None;
    }
    count.checked_add(1)
}

fn markdown_pipe_is_escaped(line: &[u8], start: usize, pipe: usize) -> bool {
    let mut cursor = pipe;
    while cursor > start && line[cursor - 1] == b'\\' {
        cursor -= 1;
    }
    (pipe - cursor) % 2 == 1
}

fn trim_horizontal(bytes: &[u8]) -> &[u8] {
    let (start, end) = trim_horizontal_bounds(bytes);
    &bytes[start..end]
}

fn trim_horizontal_bounds(bytes: &[u8]) -> (usize, usize) {
    let mut start = 0;
    while start < bytes.len() && matches!(bytes[start], b' ' | b'\t') {
        start += 1;
    }
    let mut end = bytes.len();
    while end > start && matches!(bytes[end - 1], b' ' | b'\t') {
        end -= 1;
    }
    (start, end)
}

fn is_markdown_alignment(token: &[u8]) -> bool {
    let left = token.first() == Some(&b':');
    let right = token.last() == Some(&b':');
    let start = usize::from(left);
    let Some(end) = token.len().checked_sub(usize::from(right)) else {
        return false;
    };
    end >= start + 3 && token[start..end].iter().all(|byte| *byte == b'-')
}

/// Decodes RFC 4180 records without checking for a byte-order mark: the BOM
/// gate is `import_csv_inner`'s responsibility, run before this function is
/// reached. A second caller that skips that gate silently admits a marked
/// document instead of rejecting it — fuzzing found that this function alone
/// accepts `b"\xef\xbb\xbfa"` as a single `Text("\u{feff}a")` field.
fn parse_csv(bytes: &[u8], limits: ConversionLimits) -> Result<Vec<Vec<Value>>, ConvertError> {
    let source = std::str::from_utf8(bytes).map_err(|_| invalid_csv("CSV must be valid UTF-8"))?;
    if source.is_empty() {
        return Err(invalid_csv("CSV must contain at least one record"));
    }

    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut state = CsvState::Start;
    let mut chars = source.chars().peekable();
    let mut cells = 0_u64;
    let mut ended_record = false;

    while let Some(character) = chars.next() {
        ended_record = false;
        match state {
            CsvState::Start => match character {
                '"' => state = CsvState::Quoted,
                ',' => finish_field(&mut row, &mut field, limits, &mut cells)?,
                '\n' => {
                    finish_field(&mut row, &mut field, limits, &mut cells)?;
                    finish_row(&mut rows, &mut row)?;
                    ended_record = true;
                }
                '\r' if chars.peek() == Some(&'\n') => {
                    chars.next();
                    finish_field(&mut row, &mut field, limits, &mut cells)?;
                    finish_row(&mut rows, &mut row)?;
                    ended_record = true;
                }
                '\r' => {
                    return Err(invalid_csv(
                        "a carriage return must be followed by line feed",
                    ));
                }
                _ => {
                    field.push(character);
                    check_field(&field, limits)?;
                    state = CsvState::Unquoted;
                }
            },
            CsvState::Unquoted => match character {
                ',' => {
                    finish_field(&mut row, &mut field, limits, &mut cells)?;
                    state = CsvState::Start;
                }
                '\n' => {
                    finish_field(&mut row, &mut field, limits, &mut cells)?;
                    finish_row(&mut rows, &mut row)?;
                    state = CsvState::Start;
                    ended_record = true;
                }
                '\r' if chars.peek() == Some(&'\n') => {
                    chars.next();
                    finish_field(&mut row, &mut field, limits, &mut cells)?;
                    finish_row(&mut rows, &mut row)?;
                    state = CsvState::Start;
                    ended_record = true;
                }
                '\r' => {
                    return Err(invalid_csv(
                        "a carriage return must be followed by line feed",
                    ));
                }
                '"' => return Err(invalid_csv("a quote inside an unquoted field is invalid")),
                _ => {
                    field.push(character);
                    check_field(&field, limits)?;
                }
            },
            CsvState::Quoted => {
                match character {
                    '"' => state = CsvState::AfterQuote,
                    // RFC 4180 permits CRLF inside a quoted field. The CSV
                    // transport spelling is normalized to Marksheet's LF
                    // text convention; CRLF outside quotes remains a record
                    // delimiter in the states above.
                    '\r' if chars.peek() == Some(&'\n') => {
                        chars.next();
                        field.push('\n');
                        check_field(&field, limits)?;
                    }
                    '\r' => {
                        return Err(invalid_csv(
                            "a carriage return must be followed by line feed",
                        ));
                    }
                    _ => {
                        field.push(character);
                        check_field(&field, limits)?;
                    }
                }
            }
            CsvState::AfterQuote => match character {
                '"' => {
                    field.push('"');
                    check_field(&field, limits)?;
                    state = CsvState::Quoted;
                }
                ',' => {
                    finish_field(&mut row, &mut field, limits, &mut cells)?;
                    state = CsvState::Start;
                }
                '\n' => {
                    finish_field(&mut row, &mut field, limits, &mut cells)?;
                    finish_row(&mut rows, &mut row)?;
                    state = CsvState::Start;
                    ended_record = true;
                }
                '\r' if chars.peek() == Some(&'\n') => {
                    chars.next();
                    finish_field(&mut row, &mut field, limits, &mut cells)?;
                    finish_row(&mut rows, &mut row)?;
                    state = CsvState::Start;
                    ended_record = true;
                }
                '\r' => {
                    return Err(invalid_csv(
                        "a carriage return must be followed by line feed",
                    ));
                }
                _ => return Err(invalid_csv("characters after a closing quote are invalid")),
            },
        }
    }
    if state == CsvState::Quoted {
        return Err(invalid_csv("quoted field is not terminated"));
    }
    if !ended_record {
        finish_field(&mut row, &mut field, limits, &mut cells)?;
        finish_row(&mut rows, &mut row)?;
    }
    if rows.is_empty() {
        return Err(invalid_csv("CSV must contain at least one record"));
    }
    let width = rows[0].len();
    if rows.iter().any(|candidate| candidate.len() != width) {
        return Err(invalid_csv("CSV records must have equal field counts"));
    }
    Ok(rows)
}

pub(crate) fn range_has_selected_cell(sheet: &PreparedSheet, range: Range) -> bool {
    sheet
        .authored_cells
        .keys()
        .chain(sheet.virtual_cells.keys())
        .any(|coordinate| range.contains(*coordinate))
}

fn sheet_id_for_selection(selection: &CsvImportSelection) -> SheetId {
    match selection {
        CsvImportSelection::Range { sheet, .. } | CsvImportSelection::Table { sheet, .. } => {
            sheet.clone()
        }
    }
}

fn validate_csv_formulas(
    formulas: &[(usize, usize, String)],
    anchor: Coordinate,
    sheet: &SheetId,
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    let formula_count =
        u64::try_from(formulas.len()).map_err(|_| resource("CSV formula count overflow"))?;
    if formula_count > limits.max_formulas {
        return Err(resource("CSV formula count exceeds the configured limit"));
    }
    let parse_limits = formula_parse_limits(limits);
    for (row, column, source) in formulas {
        let coordinate = anchor
            .offset(
                u64::try_from(*column).map_err(|_| resource("CSV column index overflow"))?,
                u64::try_from(*row).map_err(|_| resource("CSV row index overflow"))?,
            )
            .map_err(|error| invalid_selection(error.to_string()))?;
        let parsed = parse(source, &parse_limits).map_err(|error| {
            invalid_csv(format!("formula is not valid portable-a1@1: {error}"))
                .at(ConversionLocation::cell(sheet.clone(), coordinate))
        })?;
        validate_formula_expression(&parsed.expression).map_err(|error| {
            invalid_csv(error.to_string()).at(ConversionLocation::cell(sheet.clone(), coordinate))
        })?;
    }
    Ok(())
}

pub(crate) fn validate_csv_export_formula(
    source: &str,
    sheet: &SheetId,
    coordinate: Coordinate,
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    let parsed = parse(source, &formula_parse_limits(limits)).map_err(|error| {
        invalid_workbook(format!("formula is not valid portable-a1@1: {error}"))
            .at(ConversionLocation::cell(sheet.clone(), coordinate))
    })?;
    validate_formula_expression(&parsed.expression).map_err(|error| {
        invalid_workbook(error.to_string()).at(ConversionLocation::cell(sheet.clone(), coordinate))
    })
}

fn relocate_selected_formula(
    formula: &FormulaSource,
    sheet: &PreparedSheet,
    selection: Range,
    coordinate: Coordinate,
    limits: ConversionLimits,
) -> Result<FormulaSource, ConvertError> {
    let parsed = parse(formula.as_str(), &formula_parse_limits(limits)).map_err(|error| {
        invalid_workbook(format!("formula is not valid portable-a1@1: {error}"))
            .at(ConversionLocation::cell(sheet.id.clone(), coordinate))
    })?;
    validate_formula_expression(&parsed.expression).map_err(|error| {
        invalid_workbook(error.to_string())
            .at(ConversionLocation::cell(sheet.id.clone(), coordinate))
    })?;
    validate_selected_formula_references(&parsed.expression, &sheet.id, selection).map_err(
        |message| {
            invalid_workbook(message).at(ConversionLocation::cell(sheet.id.clone(), coordinate))
        },
    )?;
    preflight_relocated_formula_size(formula, &parsed.expression, &sheet.id, selection, limits)
        .map_err(|message| {
            resource(message).at(ConversionLocation::cell(sheet.id.clone(), coordinate))
        })?;

    let destination = Coordinate::parse("A1").expect("A1 is a valid public coordinate");
    let rewrites = [
        FormulaRewrite::MoveA1 {
            movement: A1Move {
                moved_sheet: sheet.id.clone(),
                source: selection,
                destination,
                formula_sheet: sheet.id.clone(),
                formula_origin: Some(coordinate),
            },
        },
        FormulaRewrite::RenameSheet {
            from: sheet.id.clone(),
            to: SheetId::parse("sheet1").expect("sheet1 is a valid sheet identifier"),
        },
    ];
    let relocated = rewrite_formula(formula, &rewrites).map_err(|error| {
        invalid_workbook(format!("formula relocation failed: {error}"))
            .at(ConversionLocation::cell(sheet.id.clone(), coordinate))
    })?;
    check_string_bytes(relocated.source.as_str(), limits)?;
    validate_csv_export_formula(relocated.source.as_str(), &sheet.id, coordinate, limits)?;
    Ok(relocated.source)
}

/// `rewrite_formula` owns a source-preserving patch engine with its own
/// default parser cap. Measure the exact byte result of its selected-grid
/// patches before handing it the source, so the rewriter cannot allocate an
/// unbounded qualifier expansion and a smaller caller limit does not reject a
/// formula whose moved A1 tokens compensate for that expansion.
fn preflight_relocated_formula_size(
    formula: &FormulaSource,
    expression: &Expr,
    selected_sheet: &SheetId,
    selection: Range,
    limits: ConversionLimits,
) -> Result<(), String> {
    // `rewrite_formula` parses both its input and output with these exact
    // defaults. Check the input first so a looser caller-supplied conversion
    // limit cannot defer a default-parser resource failure until after the
    // patch engine begins its work.
    parse(formula.as_str(), &ParseLimits::default()).map_err(|error| {
        format!("selected formula exceeds the relocation rewrite parser limit: {error}")
    })?;

    let tokens = marksheet_calc::formula::lex(formula.as_str()).map_err(|error| {
        format!("selected formula cannot be tokenized for relocation sizing: {error}")
    })?;
    let mut patches = BTreeMap::new();
    collect_relocation_patch_sizes(expression, selected_sheet, selection, &tokens, &mut patches)?;
    let relocated_bytes = patches.into_iter().try_fold(
        formula.as_str().len(),
        |length, (span, replacement_bytes)| {
            let source_bytes = usize::try_from(span.len())
                .map_err(|_| "selected formula patch span exceeds platform size".to_owned())?;
            length
                .checked_sub(source_bytes)
                .and_then(|length| length.checked_add(replacement_bytes))
                .ok_or_else(|| "relocated formula size overflows".to_owned())
        },
    )?;
    let rewrite_limit = ParseLimits::default().max_source_bytes;
    let maximum = limits.max_string_bytes.min(rewrite_limit);
    if relocated_bytes > maximum {
        return Err(format!(
            "relocated formula is {relocated_bytes} bytes; selected export limit is {maximum} bytes"
        ));
    }
    Ok(())
}

fn collect_relocation_patch_sizes(
    expression: &Expr,
    selected_sheet: &SheetId,
    selection: Range,
    tokens: &[marksheet_calc::formula::Token],
    patches: &mut BTreeMap<marksheet_model::ByteSpan, usize>,
) -> Result<(), String> {
    match &expression.kind {
        ExprKind::Literal { .. } => Ok(()),
        ExprKind::Unary { operand, .. } => {
            collect_relocation_patch_sizes(operand, selected_sheet, selection, tokens, patches)
        }
        ExprKind::Binary { left, right, .. } => {
            collect_relocation_patch_sizes(left, selected_sheet, selection, tokens, patches)?;
            collect_relocation_patch_sizes(right, selected_sheet, selection, tokens, patches)
        }
        ExprKind::Call { call } => {
            for argument in &call.arguments {
                collect_relocation_patch_sizes(
                    argument,
                    selected_sheet,
                    selection,
                    tokens,
                    patches,
                )?;
            }
            Ok(())
        }
        ExprKind::Reference { reference } => match reference {
            Reference::Cell { sheet, address } => collect_reference_patch_sizes(
                expression.span,
                sheet.as_ref(),
                std::slice::from_ref(address),
                selected_sheet,
                selection,
                tokens,
                patches,
            ),
            Reference::Range(range) => {
                let cells = [range.start.clone(), range.end.clone()];
                collect_reference_patch_sizes(
                    expression.span,
                    range.sheet.as_ref(),
                    &cells,
                    selected_sheet,
                    selection,
                    tokens,
                    patches,
                )
            }
            Reference::Name { .. } | Reference::Structured(_) => Ok(()),
        },
    }
}

#[allow(clippy::too_many_arguments)] // Mirrors the rewrite engine's one-reference patch step.
fn collect_reference_patch_sizes(
    reference_span: marksheet_model::ByteSpan,
    sheet: Option<&SheetId>,
    addresses: &[marksheet_calc::formula::A1Reference],
    selected_sheet: &SheetId,
    selection: Range,
    tokens: &[marksheet_calc::formula::Token],
    patches: &mut BTreeMap<marksheet_model::ByteSpan, usize>,
) -> Result<(), String> {
    if sheet == Some(selected_sheet) {
        let qualifier = tokens
            .iter()
            .find(|token| token.span.start == reference_span.start)
            .filter(|token| matches!(token.kind, marksheet_calc::formula::TokenKind::Word(_)))
            .ok_or_else(|| "selected formula qualifier token is missing".to_owned())?;
        insert_relocation_patch_size(patches, qualifier.span, "sheet1".len())?;
    }

    let cells: Vec<_> = tokens
        .iter()
        .filter(|token| {
            reference_span.start <= token.span.start
                && token.span.end <= reference_span.end
                && matches!(token.kind, marksheet_calc::formula::TokenKind::Cell(_))
        })
        .collect();
    if cells.len() != addresses.len() {
        return Err(format!(
            "selected formula has {} A1 token(s) for {} parsed endpoint(s)",
            cells.len(),
            addresses.len()
        ));
    }
    for (token, address) in cells.into_iter().zip(addresses) {
        let relocated = relocated_coordinate(address.coordinate, selection)?;
        let replacement_bytes = relocated.column_name().len()
            + relocated.row.to_string().len()
            + usize::from(address.column_absolute)
            + usize::from(address.row_absolute);
        insert_relocation_patch_size(patches, token.span, replacement_bytes)?;
    }
    Ok(())
}

fn insert_relocation_patch_size(
    patches: &mut BTreeMap<marksheet_model::ByteSpan, usize>,
    span: marksheet_model::ByteSpan,
    replacement_bytes: usize,
) -> Result<(), String> {
    if let Some(previous) = patches.insert(span, replacement_bytes) {
        if previous != replacement_bytes {
            return Err("selected formula has conflicting relocation patches".to_owned());
        }
    }
    Ok(())
}

fn relocated_coordinate(coordinate: Coordinate, selection: Range) -> Result<Coordinate, String> {
    let column = coordinate
        .column
        .checked_sub(selection.start.column)
        .and_then(|offset| offset.checked_add(1))
        .ok_or_else(|| "selected formula coordinate cannot be relocated".to_owned())?;
    let row = coordinate
        .row
        .checked_sub(selection.start.row)
        .and_then(|offset| offset.checked_add(1))
        .ok_or_else(|| "selected formula coordinate cannot be relocated".to_owned())?;
    Coordinate::new(column, row)
        .map_err(|error| format!("selected formula coordinate cannot be relocated: {error}"))
}

fn validate_selected_formula_references(
    expression: &Expr,
    selected_sheet: &SheetId,
    selection: Range,
) -> Result<(), String> {
    match &expression.kind {
        ExprKind::Literal { .. } => Ok(()),
        ExprKind::Unary { operand, .. } => {
            validate_selected_formula_references(operand, selected_sheet, selection)
        }
        ExprKind::Binary { left, right, .. } => {
            validate_selected_formula_references(left, selected_sheet, selection)?;
            validate_selected_formula_references(right, selected_sheet, selection)
        }
        ExprKind::Call { call } => {
            for argument in &call.arguments {
                validate_selected_formula_references(argument, selected_sheet, selection)?;
            }
            Ok(())
        }
        ExprKind::Reference { reference } => {
            validate_selected_formula_reference(reference, selected_sheet, selection)
        }
    }
}

fn validate_selected_formula_reference(
    reference: &Reference,
    selected_sheet: &SheetId,
    selection: Range,
) -> Result<(), String> {
    match reference {
        Reference::Cell { sheet, address } => {
            validate_selected_formula_sheet(sheet.as_ref(), selected_sheet)?;
            validate_selected_formula_coordinate(address.coordinate, selection)
        }
        Reference::Range(range) => {
            validate_selected_formula_sheet(range.sheet.as_ref(), selected_sheet)?;
            validate_selected_formula_coordinate(range.start.coordinate, selection)?;
            validate_selected_formula_coordinate(range.end.coordinate, selection)
        }
        Reference::Name { name } => Err(format!(
            "selected export cannot relocate workbook name reference {name}"
        )),
        Reference::Structured(_) => {
            Err("selected export cannot relocate structured table references".to_owned())
        }
    }
}

fn validate_selected_formula_sheet(
    referenced_sheet: Option<&SheetId>,
    selected_sheet: &SheetId,
) -> Result<(), String> {
    if let Some(referenced_sheet) = referenced_sheet {
        if referenced_sheet != selected_sheet {
            return Err(format!(
                "selected export cannot relocate a reference to sheet {referenced_sheet}; only {selected_sheet} is selected"
            ));
        }
    }
    Ok(())
}

fn validate_selected_formula_coordinate(
    coordinate: Coordinate,
    selection: Range,
) -> Result<(), String> {
    if selection.contains(coordinate) {
        return Ok(());
    }
    Err(format!(
        "selected export cannot relocate A1 reference {coordinate} outside selected range {selection}"
    ))
}

fn formula_parse_limits(limits: ConversionLimits) -> ParseLimits {
    ParseLimits {
        max_source_bytes: limits.max_string_bytes,
        max_tokens: limits.max_string_bytes.min(100_000),
        max_depth: limits.max_xml_depth.max(1),
        max_nodes: limits.max_string_bytes.min(100_000),
        max_function_arguments: limits.max_string_bytes.min(10_000),
    }
}

fn check_string_bytes(value: &str, limits: ConversionLimits) -> Result<(), ConvertError> {
    if value.len() > limits.max_string_bytes {
        return Err(resource(
            "decoded cell string exceeds the configured string limit",
        ));
    }
    Ok(())
}

fn finish_field(
    row: &mut Vec<Value>,
    field: &mut String,
    limits: ConversionLimits,
    cells: &mut u64,
) -> Result<(), ConvertError> {
    check_field(field, limits)?;
    *cells = cells
        .checked_add(1)
        .ok_or_else(|| resource("CSV cell count overflow"))?;
    if *cells > limits.max_cells {
        return Err(resource("CSV cell count exceeds the configured limit"));
    }
    let value = Value::parse_strict(field).map_err(|error| invalid_csv(error.to_string()))?;
    row.push(value);
    field.clear();
    Ok(())
}

fn finish_row(rows: &mut Vec<Vec<Value>>, row: &mut Vec<Value>) -> Result<(), ConvertError> {
    if row.is_empty() {
        return Err(invalid_csv("CSV record has no fields"));
    }
    rows.push(std::mem::take(row));
    Ok(())
}

fn check_field(field: &str, limits: ConversionLimits) -> Result<(), ConvertError> {
    if field.len() > limits.max_string_bytes {
        return Err(resource(
            "decoded CSV field exceeds the configured string limit",
        ));
    }
    Ok(())
}

fn validate_headers(rows: &[Vec<Value>]) -> Result<(), ConvertError> {
    let mut headers = BTreeSet::new();
    for value in &rows[0] {
        let Value::Text(header) = value else {
            return Err(invalid_csv("every table header must be text"));
        };
        if header.is_empty() {
            return Err(invalid_csv("table headers must not be empty"));
        }
        if !headers.insert(header) {
            return Err(invalid_csv("table headers must be unique"));
        }
    }
    Ok(())
}

fn into_cells(rows: Vec<Vec<Value>>) -> Vec<Vec<Cell>> {
    rows.into_iter()
        .map(|row| row.into_iter().map(Cell::new).collect())
        .collect()
}

fn record_csv_omissions(
    _workbook: &Workbook,
    report: &mut ConversionReport,
    location: ConversionLocation,
) {
    report.omit(
        ConversionEvent::new(
            ConversionFeature::Other("workbook_features_outside_selection".to_owned()),
            "CSV contains only selected scalar fields; workbook structure and presentation are omitted",
        )
        .at(location),
    );
}

fn push_bounded(
    output: &mut Vec<u8>,
    bytes: &[u8],
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    let new_len = output
        .len()
        .checked_add(bytes.len())
        .ok_or_else(|| ConvertError::new(ConvertErrorCode::OutputLimit, "output size overflow"))?;
    if u64::try_from(new_len).unwrap_or(u64::MAX) > limits.max_output_bytes {
        return Err(ConvertError::new(
            ConvertErrorCode::OutputLimit,
            "CSV output exceeds the configured limit",
        ));
    }
    output.extend_from_slice(bytes);
    Ok(())
}

fn invalid_csv(message: impl Into<String>) -> ConvertError {
    ConvertError::new(ConvertErrorCode::InvalidCsv, message)
}

fn invalid_selection(message: impl Into<String>) -> ConvertError {
    ConvertError::new(ConvertErrorCode::InvalidSelection, message)
}

fn invalid_workbook(message: impl Into<String>) -> ConvertError {
    ConvertError::new(ConvertErrorCode::InvalidWorkbook, message)
}

fn unsupported(message: impl Into<String>) -> ConvertError {
    ConvertError::new(ConvertErrorCode::UnsupportedPackage, message)
}

fn resource(message: impl Into<String>) -> ConvertError {
    ConvertError::new(ConvertErrorCode::ResourceLimit, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use marksheet_model::{CellError, Sheet};
    use time::{Date, Month, OffsetDateTime};

    fn sheet_id() -> SheetId {
        SheetId::parse("data").unwrap()
    }

    fn export_range(range: &str) -> CsvExportSelection {
        CsvExportSelection::Range {
            sheet: sheet_id(),
            range: Range::parse(range).unwrap(),
        }
    }

    fn range_selection(range: &str) -> CsvImportSelection {
        CsvImportSelection::Range {
            sheet: sheet_id(),
            label: "Data".to_owned(),
            range: Range::parse(range).unwrap(),
        }
    }

    fn export_workbook(anchor: &str, rows: Vec<Vec<Value>>) -> Workbook {
        Workbook {
            sheets: vec![Sheet {
                id: sheet_id(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        Coordinate::parse(anchor).unwrap(),
                        rows.into_iter()
                            .map(|row| row.into_iter().map(Cell::new).collect())
                            .collect(),
                    )
                    .unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        }
    }

    #[test]
    fn strict_parser_handles_quotes_newlines_and_crlf() {
        let imported = import_csv(
            b"name,note\r\nAda,\"one, \"\"two\"\"\r\nthree\"\r\n",
            &range_selection("A1:B2"),
            ConversionLimits::default(),
        )
        .unwrap();
        let SheetItem::Block(block) = &imported.value.sheets[0].items[0] else {
            panic!("expected block")
        };
        assert_eq!(
            block.cells[1][1].value,
            Value::Text("one, \"two\"\nthree".to_owned())
        );
    }

    #[test]
    fn rejects_non_portable_formula_with_its_destination_location() {
        let error = import_csv(
            b"name,value\nAda,=A1#\n",
            &range_selection("A1:B2"),
            ConversionLimits::default(),
        )
        .expect_err("dynamic-array suffix is outside portable-a1@1");

        assert_eq!(error.code, ConvertErrorCode::InvalidCsv);
        assert!(error.message.contains("portable-a1@1"));
        assert_eq!(
            error.location,
            Some(ConversionLocation::cell(
                sheet_id(),
                Coordinate::parse("B2").unwrap(),
            ))
        );
    }

    #[test]
    fn rejects_csv_formula_count_over_the_configured_limit() {
        let error = import_csv(
            b"=A1\n",
            &range_selection("A1"),
            ConversionLimits {
                max_formulas: 0,
                ..ConversionLimits::default()
            },
        )
        .expect_err("formula-bearing cells are bounded independently");

        assert_eq!(error.code, ConvertErrorCode::ResourceLimit);
    }

    #[test]
    fn rejects_formula_arity_mismatch_on_import_and_export() {
        let imported = import_csv(
            b"\"=IF(TRUE,1)\"\n",
            &range_selection("A1"),
            ConversionLimits::default(),
        )
        .expect_err("CSV import must enforce the evaluator function signature");
        assert_eq!(imported.code, ConvertErrorCode::InvalidCsv);
        assert!(
            imported.message.contains("exactly 3 arguments"),
            "{}",
            imported.message
        );

        let workbook = Workbook {
            sheets: vec![Sheet {
                id: sheet_id(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![vec![Cell::new(Value::Formula(
                            FormulaSource::new("=IF(TRUE,1)").unwrap(),
                        ))]],
                    )
                    .unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        };
        let exported = export_csv(
            &workbook,
            &CsvExportSelection::Range {
                sheet: sheet_id(),
                range: Range::parse("A1").unwrap(),
            },
            ConversionLimits::default(),
        )
        .expect_err("CSV export must enforce the evaluator function signature");
        assert_eq!(exported.code, ConvertErrorCode::InvalidWorkbook);
        assert!(
            exported.message.contains("exactly 3 arguments"),
            "{}",
            exported.message
        );
    }

    #[test]
    fn rejects_malformed_and_ragged_csv_atomically() {
        for bytes in [b"a,\"unterminated".as_slice(), b"a,b\n1\n", b"a\rb\n"] {
            assert!(
                import_csv(
                    bytes,
                    &range_selection("A1:B2"),
                    ConversionLimits::default()
                )
                .is_err()
            );
        }
    }

    #[test]
    fn scalar_spelling_round_trips_all_scalar_kinds() {
        let date = Date::from_calendar_date(2026, Month::August, 16).unwrap();
        let datetime = OffsetDateTime::parse("2026-08-16T12:34:56+02:00", &Rfc3339).unwrap();
        let values = vec![
            Value::Blank,
            Value::Text(String::new()),
            Value::Text("true".to_owned()),
            Value::Text("'leading".to_owned()),
            Value::Number(-0.0),
            Value::Boolean(true),
            Value::Date(date),
            Value::DateTime(datetime),
            Value::Formula(FormulaSource::new("=SUM(A1,2)").unwrap()),
            Value::Error(CellError::Reference),
        ];
        for value in values {
            let spelling = scalar_spelling(&value).unwrap();
            assert_eq!(Value::parse_strict(&spelling).unwrap(), value, "{spelling}");
        }
    }

    #[test]
    fn explicit_range_preserves_absent_edges() {
        let workbook = Workbook {
            sheets: vec![Sheet {
                id: sheet_id(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        Coordinate::parse("B2").unwrap(),
                        vec![vec![Cell::new(Value::Number(1.0))]],
                    )
                    .unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        };
        let converted = export_csv(
            &workbook,
            &CsvExportSelection::Range {
                sheet: sheet_id(),
                range: Range::parse("A1:C3").unwrap(),
            },
            ConversionLimits::default(),
        )
        .unwrap();
        assert_eq!(converted.value, b",,\n,1,\n,,\n");
        assert!(!converted.report.is_lossless());
    }

    #[test]
    fn csv_export_quotes_first_field_profile_selectors_and_byte_order_marks() {
        let workbook = Workbook {
            sheets: vec![Sheet {
                id: sheet_id(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![vec![Cell::new(Value::Text(
                            "#!marksheet remains data".to_owned(),
                        ))]],
                    )
                    .unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        };

        let converted = export_csv(
            &workbook,
            &CsvExportSelection::Range {
                sheet: sheet_id(),
                range: Range::parse("A1").unwrap(),
            },
            ConversionLimits::default(),
        )
        .unwrap();

        assert_eq!(converted.value, b"\"#!marksheet remains data\"\n");
        assert!(marksheet_syntax::parse(&converted.value).is_bare_csv());

        let bom_text = quote_csv("\u{feff}still text", CsvFieldPosition::FirstRecordSoleField);
        assert_eq!(bom_text, "\"\u{feff}still text\"");
        let parsed = marksheet_syntax::parse(bom_text.as_bytes());
        assert!(parsed.is_bare_csv());
        assert!(!parsed.has_errors());
    }

    /// Re-opens an exported artifact and returns its bare CSV grid, asserting
    /// the bytes are still admitted as the bare source form.
    fn reopened_grid(bytes: &[u8]) -> Vec<Vec<Value>> {
        let parsed = marksheet_syntax::parse(bytes);
        assert!(parsed.is_bare_csv(), "{:?}", parsed.source_form());
        assert!(!parsed.has_errors());
        let workbook = parsed.workbook.expect("bare CSV lowers to a workbook");
        let SheetItem::Block(block) = &workbook.sheets[0].items[0] else {
            panic!("expected an implicit block")
        };
        block
            .cells
            .iter()
            .map(|row| row.iter().map(|cell| cell.value.clone()).collect())
            .collect()
    }

    #[test]
    fn csv_export_quotes_a_first_record_aligned_delimiter_signature() {
        let workbook = export_workbook("A1", vec![vec![Value::Text("A \u{2502} B".to_owned())]]);
        let converted =
            export_csv(&workbook, &export_range("A1"), ConversionLimits::default()).unwrap();

        assert_eq!(converted.value, "\"A \u{2502} B\"\n".as_bytes());
        assert_eq!(
            reopened_grid(&converted.value),
            vec![vec![Value::Text("A \u{2502} B".to_owned())]]
        );

        // A row edge qualifies a delimiter just as a space or tab does, while
        // an unqualified delimiter is ordinary cell data that must stay bare.
        for spelling in [
            "A \u{2502} B",
            "\u{2502} B",
            "A \u{2502}",
            "\u{2502}",
            "a\t\u{2502}\tb",
        ] {
            assert!(
                quote_csv(spelling, CsvFieldPosition::FirstRecordSoleField).starts_with('"'),
                "{spelling}"
            );
        }
        for spelling in ["a\u{2502}b", "a\u{2502} b", "plain"] {
            assert_eq!(
                quote_csv(spelling, CsvFieldPosition::FirstRecordSoleField),
                spelling
            );
        }
    }

    #[test]
    fn csv_export_quotes_a_markdown_table_delimiter_signature() {
        let workbook = export_workbook(
            "A1",
            vec![
                vec![Value::Text("a|b".to_owned())],
                vec![Value::Text("---|---".to_owned())],
            ],
        );
        let converted = export_csv(
            &workbook,
            &export_range("A1:A2"),
            ConversionLimits::default(),
        )
        .unwrap();

        assert_eq!(converted.value, b"a|b\n\"---|---\"\n");
        assert_eq!(
            reopened_grid(&converted.value),
            vec![
                vec![Value::Text("a|b".to_owned())],
                vec![Value::Text("---|---".to_owned())],
            ]
        );

        // Edge pipes and alignment colons are part of the same signature.
        let edged = export_workbook(
            "A1",
            vec![
                vec![Value::Text("|a|b|".to_owned())],
                vec![Value::Text("|:---|---:|".to_owned())],
            ],
        );
        let converted =
            export_csv(&edged, &export_range("A1:A2"), ConversionLimits::default()).unwrap();
        assert_eq!(converted.value, b"|a|b|\n\"|:---|---:|\"\n");
        assert_eq!(
            reopened_grid(&converted.value),
            vec![
                vec![Value::Text("|a|b|".to_owned())],
                vec![Value::Text("|:---|---:|".to_owned())],
            ]
        );
    }

    #[test]
    fn csv_export_keeps_form_neutral_spellings_unquoted() {
        // A sibling field supplies the comma that declines aligned-grid
        // selection, and a lone alignment-shaped record completes no
        // Markdown-table signature. Neither may acquire defensive quotes.
        let wide = export_workbook(
            "A1",
            vec![vec![
                Value::Text("A \u{2502} B".to_owned()),
                Value::Text("x".to_owned()),
            ]],
        );
        let converted =
            export_csv(&wide, &export_range("A1:B1"), ConversionLimits::default()).unwrap();
        assert_eq!(converted.value, "A \u{2502} B,x\n".as_bytes());
        assert_eq!(
            reopened_grid(&converted.value),
            vec![vec![
                Value::Text("A \u{2502} B".to_owned()),
                Value::Text("x".to_owned()),
            ]]
        );

        let narrow = export_workbook(
            "A1",
            vec![
                vec![Value::Text("x".to_owned())],
                vec![Value::Text("---".to_owned())],
            ],
        );
        let converted =
            export_csv(&narrow, &export_range("A1:A2"), ConversionLimits::default()).unwrap();
        assert_eq!(converted.value, b"x\n---\n");
        assert_eq!(
            reopened_grid(&converted.value),
            vec![
                vec![Value::Text("x".to_owned())],
                vec![Value::Text("---".to_owned())],
            ]
        );
    }

    #[test]
    fn markdown_signature_matches_the_reference_parser() {
        // Every case avoids the higher-precedence rich and aligned-grid
        // signatures, so the parser selects Markdown exactly when this
        // duplicated predicate does.
        for case in [
            b"a|b\n---|---\n".as_slice(),
            b"a|b\n\"---|---\"\n",
            b"a|b\n---|---",
            b"a|b\r\n---|---\r\n",
            b"a|b\n---|--\n",
            b"a|b|c\n---|---|---\n",
            b"|a|b|\n|:---|---:|\n",
            b"a|b\n:-:|---\n",
            b"a|b\n:---:|:---:\n",
            b"a\\|b|c\n---|---\n",
            b"a|b\n--- | ---\n",
            b"a|b\n",
            b"a|b",
            b"x\n---|---\n",
            b"\"a|b\n---|---\n\"\n",
            b"a,b\n---|---\n",
            b"",
            b"\n\n",
        ] {
            assert_eq!(
                selects_markdown_table(case),
                marksheet_syntax::parse(case).is_markdown_table(),
                "{}",
                String::from_utf8_lossy(case)
            );
        }
    }

    #[test]
    fn csv_export_refuses_a_carriage_return_without_a_bare_csv_spelling() {
        let workbook = export_workbook("A1", vec![vec![Value::Text("one\rtwo".to_owned())]]);
        let error = export_csv(&workbook, &export_range("A1"), ConversionLimits::default())
            .expect_err("bare CSV has no spelling for a carriage return");

        assert_eq!(error.code, ConvertErrorCode::InvalidWorkbook);
        assert!(
            error.message.contains("carriage return"),
            "{}",
            error.message
        );
        assert_eq!(
            error.location,
            Some(ConversionLocation::cell(
                sheet_id(),
                Coordinate::parse("A1").unwrap(),
            ))
        );
    }

    #[test]
    fn csv_export_refuses_a_multiline_markdown_table_signature() {
        let workbook = export_workbook("A1", vec![vec![Value::Text("a|b\n---|---\n".to_owned())]]);
        let error = export_csv(&workbook, &export_range("A1"), ConversionLimits::default())
            .expect_err("a quoted multiline field must not carry a Markdown-table signature");

        assert_eq!(error.code, ConvertErrorCode::InvalidWorkbook);
        assert!(error.message.contains("Markdown"), "{}", error.message);
    }

    #[test]
    fn explicit_range_without_a_cell_is_rejected() {
        let workbook = Workbook {
            sheets: vec![Sheet {
                id: sheet_id(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![vec![Cell::new(Value::Number(1.0))]],
                    )
                    .unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        };

        let error = export_csv(
            &workbook,
            &CsvExportSelection::Range {
                sheet: sheet_id(),
                range: Range::parse("Z99").unwrap(),
            },
            ConversionLimits::default(),
        )
        .expect_err("an unrelated rectangle is not an exportable selection");
        assert_eq!(error.code, ConvertErrorCode::InvalidSelection);
    }

    #[test]
    fn explicit_table_selection_remains_valid() {
        let table = TableId::parse("items").unwrap();
        let workbook = Workbook {
            sheets: vec![Sheet {
                id: sheet_id(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Table(Table {
                    id: table.clone(),
                    block: Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![vec![Cell::new(Value::Text("name".to_owned()))]],
                    )
                    .unwrap(),
                    origin: None,
                })],
                origin: None,
            }],
            ..Workbook::default()
        };

        let converted = export_csv(
            &workbook,
            &CsvExportSelection::Table { table },
            ConversionLimits::default(),
        )
        .expect("a selected table has an explicit, exportable footprint");
        assert_eq!(converted.value, b"name\n");
    }

    #[test]
    fn table_headers_are_explicit_not_inferred() {
        let selection = CsvImportSelection::Table {
            sheet: sheet_id(),
            label: "Data".to_owned(),
            table: TableId::parse("items").unwrap(),
            anchor: Coordinate::parse("A1").unwrap(),
        };
        assert!(import_csv(b"name,name\na,b\n", &selection, ConversionLimits::default()).is_err());
        assert!(
            import_csv(
                b"name,value\na,1\n",
                &selection,
                ConversionLimits::default()
            )
            .is_ok()
        );
    }

    #[test]
    fn csv_export_relocates_selected_a1_formulas_to_its_implicit_grid() {
        let workbook = export_workbook(
            "B2",
            vec![
                vec![
                    Value::Number(1.0),
                    Value::Formula(FormulaSource::new("=B2+data!B3:C3").unwrap()),
                ],
                vec![Value::Number(2.0), Value::Number(3.0)],
            ],
        );
        let converted = export_csv(
            &workbook,
            &CsvExportSelection::Range {
                sheet: sheet_id(),
                range: Range::parse("B2:C3").unwrap(),
            },
            ConversionLimits::default(),
        )
        .unwrap();

        assert_eq!(converted.value, b"1,=A1+sheet1!A2:B2\n2,3\n");
        assert!(converted.report.outcomes().iter().any(|outcome| {
            outcome.feature == "portable_formulas"
                && outcome.formula == Some(FormulaDisposition::Translated)
                && outcome.locations
                    == vec![ConversionLocation::cell(
                        sheet_id(),
                        Coordinate::parse("C2").unwrap(),
                    )]
        }));
    }

    #[test]
    fn csv_export_rejects_formula_references_outside_the_selected_grid() {
        for formula in ["=A1", "=other!B2", "=named_total", "=items[Value]"] {
            let workbook = export_workbook(
                "B2",
                vec![vec![
                    Value::Number(1.0),
                    Value::Formula(FormulaSource::new(formula).unwrap()),
                ]],
            );
            let error = export_csv(
                &workbook,
                &CsvExportSelection::Range {
                    sheet: sheet_id(),
                    range: Range::parse("B2:C2").unwrap(),
                },
                ConversionLimits::default(),
            )
            .expect_err(formula);
            assert_eq!(error.code, ConvertErrorCode::InvalidWorkbook, "{formula}");
            assert_eq!(
                error.location,
                Some(ConversionLocation::cell(
                    sheet_id(),
                    Coordinate::parse("C2").unwrap(),
                )),
                "{formula}"
            );
        }
    }

    #[test]
    fn csv_export_rejects_nonportable_formula_profiles_before_parsing_formula_spelling() {
        let mut workbook = export_workbook(
            "A1",
            vec![vec![
                Value::Formula(FormulaSource::new("=A1#").unwrap()),
                Value::Blank,
            ]],
        );
        workbook.settings.formula_profile = "vendor-a1@1".to_owned();

        let error = export_csv(
            &workbook,
            &CsvExportSelection::Range {
                sheet: sheet_id(),
                range: Range::parse("A1:B1").unwrap(),
            },
            ConversionLimits::default(),
        )
        .expect_err("nonportable source profiles are rejected before portable parsing");

        assert_eq!(error.code, ConvertErrorCode::UnsupportedPackage);
        assert!(error.message.contains("vendor-a1@1"));
        assert_eq!(
            error.location,
            Some(ConversionLocation::cell(
                sheet_id(),
                Coordinate::parse("A1").unwrap(),
            ))
        );
    }

    #[test]
    fn csv_projection_materializes_fills_at_their_source_coordinate_before_relocation() {
        let workbook = Workbook {
            sheets: vec![Sheet {
                id: sheet_id(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("B2").unwrap(),
                            vec![
                                vec![Cell::new(Value::Blank), Cell::new(Value::Blank)],
                                vec![Cell::new(Value::Blank), Cell::new(Value::Blank)],
                            ],
                        )
                        .unwrap(),
                    ),
                    SheetItem::Fill(marksheet_model::Fill {
                        target: marksheet_model::FillTarget::Range(Range::parse("C3").unwrap()),
                        formula: FormulaSource::new("=B2").unwrap(),
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };

        let converted = export_csv(
            &workbook,
            &CsvExportSelection::Range {
                sheet: sheet_id(),
                range: Range::parse("B2:C3").unwrap(),
            },
            ConversionLimits::default(),
        )
        .unwrap();

        assert_eq!(converted.value, b",\n,=A1\n");
        assert!(converted.report.outcomes().iter().any(|outcome| {
            outcome.feature == "portable_formulas"
                && outcome.formula == Some(FormulaDisposition::Translated)
                && outcome.locations
                    == vec![ConversionLocation::cell(
                        sheet_id(),
                        Coordinate::parse("C3").unwrap(),
                    )]
        }));
    }

    #[test]
    fn csv_projection_counts_materialized_fill_formulas_against_the_export_budget() {
        let workbook = Workbook {
            sheets: vec![Sheet {
                id: sheet_id(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("B2").unwrap(),
                            vec![vec![Cell::new(Value::Blank), Cell::new(Value::Blank)]],
                        )
                        .unwrap(),
                    ),
                    SheetItem::Fill(marksheet_model::Fill {
                        target: marksheet_model::FillTarget::Range(Range::parse("B2:C2").unwrap()),
                        formula: FormulaSource::new("=B2").unwrap(),
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };
        let error = export_csv(
            &workbook,
            &CsvExportSelection::Range {
                sheet: sheet_id(),
                range: Range::parse("B2:C2").unwrap(),
            },
            ConversionLimits {
                max_formulas: 1,
                ..ConversionLimits::default()
            },
        )
        .expect_err("both virtual cells count as projected formulas");
        assert_eq!(error.code, ConvertErrorCode::ResourceLimit);
    }
}
