#![allow(clippy::format_push_string)] // XML is assembled in one bounded schema-ordered buffer.
#![allow(clippy::too_many_lines)] // Part writers intentionally mirror OOXML element order.
#![allow(clippy::uninlined_format_args)] // Positional fields keep long XML templates readable.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Seek, SeekFrom, Write},
};

use marksheet_calc::formula::{
    A1Reference, Expr, ExprKind, ParseLimits, Reference, StructuredReference,
    parse as parse_formula,
};
use marksheet_model::{
    ApplyTarget, CellError, Color, Coordinate, FillTarget, HorizontalAlignment, NameTarget,
    NumberFormat, SheetItem, StyleProperties, TableId, TableRegion, Value, VerticalAlignment,
    Workbook, canonical_number,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use crate::{
    Conversion, ConversionEvent, ConversionFailure, ConversionFeature, ConversionLimits,
    ConversionLocation, ConversionReport, ConversionResult, ConvertError, ConvertErrorCode,
    FormatDescriptor, FormulaDisposition, formula_profile::validate_formula_expression,
};

use super::{
    structured::{render_excel_column_selector, render_excel_structured_selector},
    xml::{escape_attribute, escape_text, is_xml_character},
};
use crate::project::{
    ProjectedSheet, ProjectedTable, ProjectedWorkbook, RowGeometryWorkBudget, XLSX_MAX_COLUMN,
    XLSX_MAX_ROW, effective_column_runs, effective_row_heights, project,
};

const XML_HEADER: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>";
const MAIN_NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const REL_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

#[derive(Clone, Debug)]
struct FormulaSymbols {
    sheet_labels: BTreeMap<String, String>,
    table_names: BTreeMap<String, String>,
    name_names: BTreeMap<String, String>,
}

/// Formula spellings that a generated XLSX table or defined-name alias must
/// not capture. Store just the canonical numeric suffix rather than every
/// formula name token: only these two generated alias families can change
/// name resolution.
#[derive(Default)]
struct FallbackAliasReservations {
    names: BTreeSet<usize>,
    tables: BTreeSet<usize>,
}

/// Converts Marksheet IR to a deterministic, minimal OOXML workbook.
///
/// # Errors
///
/// Rejects invalid IR, coordinates outside the XLSX grid, unsupported scalar
/// encodings that cannot be honestly approximated, and resource limits.
pub fn export_xlsx(workbook: &Workbook, limits: ConversionLimits) -> ConversionResult<Vec<u8>> {
    export_xlsx_inner(workbook, limits).map_err(|error| {
        ConversionFailure::new(
            error,
            FormatDescriptor::marksheet_ir(),
            FormatDescriptor::xlsx(),
            "source_workbook",
        )
    })
}

fn export_xlsx_inner(
    workbook: &Workbook,
    limits: ConversionLimits,
) -> Result<Conversion<Vec<u8>>, ConvertError> {
    let mut report =
        ConversionReport::new(FormatDescriptor::marksheet_ir(), FormatDescriptor::xlsx());
    let projected = project(workbook, limits)?;
    let sheet_labels = export_sheet_labels(&projected, &mut report);
    let fallback_aliases = fallback_alias_reservations(workbook, &projected, limits);
    let name_names = export_name_names(workbook, &projected, &fallback_aliases, &mut report);
    let table_names = export_table_names(&projected, &name_names, &fallback_aliases, &mut report);
    let symbols = FormulaSymbols {
        sheet_labels: projected
            .sheets
            .iter()
            .zip(&sheet_labels)
            .map(|(sheet, label)| (sheet.id.to_string(), label.clone()))
            .collect(),
        table_names: table_names.clone(),
        name_names: name_names.clone(),
    };
    let styles = collect_styles(&projected, &mut report, limits)?;
    if styles.definitions.len() > limits.max_styles {
        return Err(resource(
            "resolved XLSX style count exceeds the configured limit",
        ));
    }

    let table_count: usize = projected
        .sheets
        .iter()
        .map(|sheet| sheet.tables.len())
        .sum();
    if table_count > limits.max_tables {
        return Err(resource("XLSX table count exceeds the configured limit"));
    }

    let mut parts = vec![
        ("[Content_Types].xml".to_owned(), content_types(&projected)),
        ("_rels/.rels".to_owned(), root_relationships()),
        (
            "xl/workbook.xml".to_owned(),
            workbook_xml(&projected, &sheet_labels, &table_names, &name_names, limits)?,
        ),
        (
            "xl/_rels/workbook.xml.rels".to_owned(),
            workbook_relationships(projected.sheets.len()),
        ),
        ("xl/styles.xml".to_owned(), styles_xml(&styles.definitions)),
    ];

    let mut next_table_part = 1_usize;
    // Worksheet XML is built before the ZIP sink can enforce its byte cap.
    // Share one geometry-expansion budget across sheets so range-shaped row
    // declarations cannot allocate one large height map per worksheet first.
    let mut row_geometry_budget = RowGeometryWorkBudget::for_export(limits);
    for (sheet_index, sheet) in projected.sheets.iter().enumerate() {
        let table_parts: Vec<usize> =
            (next_table_part..next_table_part + sheet.tables.len()).collect();
        let sheet_path = format!("xl/worksheets/sheet{}.xml", sheet_index + 1);
        parts.push((
            sheet_path,
            worksheet_xml(
                sheet,
                &styles,
                &table_parts,
                &symbols,
                limits,
                &mut row_geometry_budget,
                &mut report,
            )?,
        ));
        if !table_parts.is_empty() {
            parts.push((
                format!("xl/worksheets/_rels/sheet{}.xml.rels", sheet_index + 1),
                worksheet_relationships(&table_parts),
            ));
        }
        for (table, part_index) in sheet.tables.iter().zip(table_parts) {
            let display_name = table_names.get(&table.id.to_string()).ok_or_else(|| {
                ConvertError::new(
                    ConvertErrorCode::Internal,
                    "projected table has no deterministic export name",
                )
            })?;
            parts.push((
                format!("xl/tables/table{part_index}.xml"),
                table_xml(
                    table,
                    display_name,
                    part_index,
                    &table_fill_formulas(&workbook.sheets[sheet_index], &table.id),
                    &symbols,
                    limits,
                )?,
            ));
        }
        next_table_part += sheet.tables.len();
    }

    record_exact_features(workbook, &projected, &table_names, &mut report);
    record_omissions(workbook, &projected, &mut report);
    let bytes = write_zip(parts, limits)?;
    Ok(Conversion {
        value: bytes,
        report: report.finish(),
    })
}

fn content_types(workbook: &ProjectedWorkbook) -> Vec<u8> {
    let mut xml = format!(
        "{XML_HEADER}<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/><Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/><Override PartName=\"/xl/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml\"/>"
    );
    let mut table_index = 1;
    for (sheet_index, sheet) in workbook.sheets.iter().enumerate() {
        xml.push_str(&format!("<Override PartName=\"/xl/worksheets/sheet{}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>", sheet_index + 1));
        for _ in &sheet.tables {
            xml.push_str(&format!("<Override PartName=\"/xl/tables/table{table_index}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.table+xml\"/>"));
            table_index += 1;
        }
    }
    xml.push_str("</Types>");
    xml.into_bytes()
}

fn root_relationships() -> Vec<u8> {
    format!("{XML_HEADER}<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/></Relationships>").into_bytes()
}

fn workbook_relationships(sheet_count: usize) -> Vec<u8> {
    let mut xml = format!(
        "{XML_HEADER}<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">"
    );
    for index in 0..sheet_count {
        xml.push_str(&format!("<Relationship Id=\"rId{}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet{}.xml\"/>", index + 1, index + 1));
    }
    xml.push_str(&format!("<Relationship Id=\"rId{}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/>", sheet_count + 1));
    xml.push_str("</Relationships>");
    xml.into_bytes()
}

fn workbook_xml(
    projected: &ProjectedWorkbook,
    labels: &[String],
    table_names: &BTreeMap<String, String>,
    name_names: &BTreeMap<String, String>,
    limits: ConversionLimits,
) -> Result<Vec<u8>, ConvertError> {
    let mut xml = format!(
        "{XML_HEADER}<workbook xmlns=\"{MAIN_NS}\" xmlns:r=\"{REL_NS}\"><workbookPr date1904=\"0\"/><sheets>"
    );
    for (index, label) in labels.iter().enumerate() {
        xml.push_str(&format!(
            "<sheet name=\"{}\" sheetId=\"{}\" r:id=\"rId{}\"/>",
            escape_attribute(label),
            index + 1,
            index + 1
        ));
    }
    xml.push_str("</sheets>");
    if !projected.names.is_empty() {
        xml.push_str("<definedNames>");
        for name in &projected.names {
            let export_name = name_names.get(name.id.as_str()).ok_or_else(|| {
                ConvertError::new(
                    ConvertErrorCode::Internal,
                    "projected name has no deterministic export name",
                )
            })?;
            let target = name_target_formula(&name.target, projected, labels, table_names, limits)?;
            xml.push_str(&format!(
                "<definedName name=\"{}\">{}</definedName>",
                escape_attribute(export_name),
                escape_text(&target)
            ));
        }
        xml.push_str("</definedNames>");
    }
    // Full calculation on open avoids stale or nondeterministic cached values.
    xml.push_str("<calcPr calcId=\"0\" fullCalcOnLoad=\"1\" forceFullCalc=\"1\"/></workbook>");
    Ok(xml.into_bytes())
}

fn name_target_formula(
    target: &NameTarget,
    workbook: &ProjectedWorkbook,
    labels: &[String],
    table_names: &BTreeMap<String, String>,
    limits: ConversionLimits,
) -> Result<String, ConvertError> {
    let target = match target {
        NameTarget::Cell(target) => {
            check_reference_coordinate(target.coordinate)?;
            let label = label_for_sheet(&target.sheet, workbook, labels)?;
            Ok(format!(
                "{}!{}",
                quote_sheet(label),
                absolute_coordinate(target.coordinate)
            ))
        }
        NameTarget::Range(target) => {
            check_reference_coordinate(target.range.start)?;
            check_reference_coordinate(target.range.end)?;
            let label = label_for_sheet(&target.sheet, workbook, labels)?;
            Ok(format!(
                "{}!{}",
                quote_sheet(label),
                absolute_range(target.range)
            ))
        }
        NameTarget::TableColumn { table, header } => {
            let table = table_names.get(table.as_str()).ok_or_else(|| {
                ConvertError::new(
                    ConvertErrorCode::InvalidWorkbook,
                    format!("name refers to unresolved table {table}"),
                )
            })?;
            Ok(format!(
                "{table}{}",
                render_excel_column_selector(header).map_err(|error| {
                    invalid_workbook(format!(
                        "table-column name cannot be written as an Excel structured reference: {error}"
                    ))
                })?
            ))
        }
    }?;
    if target.len() > limits.max_string_bytes {
        return Err(resource(
            "translated defined-name target exceeds the configured string limit",
        ));
    }
    Ok(target)
}

fn label_for_sheet<'a>(
    id: &marksheet_model::SheetId,
    workbook: &'a ProjectedWorkbook,
    labels: &'a [String],
) -> Result<&'a str, ConvertError> {
    workbook
        .sheets
        .iter()
        .position(|sheet| &sheet.id == id)
        .and_then(|index| labels.get(index))
        .map(String::as_str)
        .ok_or_else(|| {
            ConvertError::new(
                ConvertErrorCode::InvalidWorkbook,
                format!("unresolved sheet {id}"),
            )
        })
}

fn worksheet_relationships(table_parts: &[usize]) -> Vec<u8> {
    let mut xml = format!(
        "{XML_HEADER}<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">"
    );
    for (relationship, part) in table_parts.iter().enumerate() {
        xml.push_str(&format!("<Relationship Id=\"rId{}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/table\" Target=\"../tables/table{part}.xml\"/>", relationship + 1));
    }
    xml.push_str("</Relationships>");
    xml.into_bytes()
}

fn worksheet_xml(
    sheet: &ProjectedSheet,
    styles: &ExportStyles,
    table_parts: &[usize],
    symbols: &FormulaSymbols,
    limits: ConversionLimits,
    row_geometry_budget: &mut RowGeometryWorkBudget,
    report: &mut ConversionReport,
) -> Result<Vec<u8>, ConvertError> {
    let mut xml = format!("{XML_HEADER}<worksheet xmlns=\"{MAIN_NS}\" xmlns:r=\"{REL_NS}\">");
    let columns = effective_column_runs(&sheet.columns);
    if !columns.is_empty() {
        xml.push_str("<cols>");
        for (start, end, width) in columns {
            xml.push_str(&format!(
                "<col min=\"{start}\" max=\"{end}\" width=\"{}\" customWidth=\"1\"/>",
                number(width)?
            ));
        }
        xml.push_str("</cols>");
    }

    let row_heights = effective_row_heights(&sheet.rows, limits.max_cells, row_geometry_budget)?;
    let mut rows: BTreeSet<u64> = row_heights.keys().copied().collect();
    rows.extend(sheet.cells.keys().map(|coordinate| coordinate.row));
    rows.extend(sheet.styles.keys().map(|coordinate| coordinate.row));
    let mut coordinates_by_row = BTreeMap::<u64, BTreeSet<Coordinate>>::new();
    for coordinate in sheet.cells.keys().chain(sheet.styles.keys()) {
        coordinates_by_row
            .entry(coordinate.row)
            .or_default()
            .insert(*coordinate);
    }
    xml.push_str("<sheetData>");
    for row in rows {
        if let Some(height) = row_heights.get(&row) {
            xml.push_str(&format!(
                "<row r=\"{row}\" ht=\"{}\" customHeight=\"1\">",
                number(*height)?
            ));
        } else {
            xml.push_str(&format!("<row r=\"{row}\">"));
        }
        for coordinate in coordinates_by_row.get(&row).into_iter().flatten() {
            let style_index = styles
                .by_cell
                .get(&(sheet.id.to_string(), *coordinate))
                .copied()
                .unwrap_or(0);
            let value = sheet.cells.get(coordinate).map(|cell| &cell.value);
            let mut context = CellWriteContext {
                sheet: &sheet.id,
                symbols,
                limits,
                report,
            };
            cell_xml(&mut xml, *coordinate, value, style_index, &mut context)?;
        }
        xml.push_str("</row>");
    }
    xml.push_str("</sheetData>");
    if !table_parts.is_empty() {
        xml.push_str(&format!("<tableParts count=\"{}\">", table_parts.len()));
        for index in 0..table_parts.len() {
            xml.push_str(&format!("<tablePart r:id=\"rId{}\"/>", index + 1));
        }
        xml.push_str("</tableParts>");
    }
    xml.push_str("</worksheet>");
    Ok(xml.into_bytes())
}

struct CellWriteContext<'a> {
    sheet: &'a marksheet_model::SheetId,
    symbols: &'a FormulaSymbols,
    limits: ConversionLimits,
    report: &'a mut ConversionReport,
}

fn cell_xml(
    xml: &mut String,
    coordinate: Coordinate,
    value: Option<&Value>,
    style_index: usize,
    context: &mut CellWriteContext<'_>,
) -> Result<(), ConvertError> {
    let style = if style_index == 0 {
        String::new()
    } else {
        format!(" s=\"{style_index}\"")
    };
    match value {
        // A style-only `<c/>` carries presentation without inventing a
        // Marksheet scalar. Authored Blank uses an explicit empty `<v/>`, so
        // our importer can preserve the otherwise unobservable distinction.
        None => {
            xml.push_str(&format!("<c r=\"{coordinate}\"{style}/>"));
        }
        Some(Value::Blank) => {
            xml.push_str(&format!("<c r=\"{coordinate}\"{style}><v/></c>"));
        }
        Some(Value::Text(text)) => {
            if !text.chars().all(is_xml_character) {
                return Err(ConvertError::new(
                    ConvertErrorCode::UnsupportedPackage,
                    "text contains a control character that XML cannot represent",
                )
                .at(ConversionLocation::cell(context.sheet.clone(), coordinate)));
            }
            let preserve = if text.starts_with(char::is_whitespace)
                || text.ends_with(char::is_whitespace)
                || text.is_empty()
            {
                " xml:space=\"preserve\""
            } else {
                ""
            };
            xml.push_str(&format!(
                "<c r=\"{coordinate}\"{style} t=\"inlineStr\"><is><t{preserve}>{}</t></is></c>",
                escape_text(text)
            ));
        }
        Some(Value::Number(value)) => {
            xml.push_str(&format!(
                "<c r=\"{coordinate}\"{style}><v>{}</v></c>",
                canonical_number(*value).map_err(|error| invalid_workbook(error.to_string()))?
            ));
        }
        Some(Value::Boolean(value)) => {
            xml.push_str(&format!(
                "<c r=\"{coordinate}\"{style} t=\"b\"><v>{}</v></c>",
                u8::from(*value)
            ));
        }
        Some(Value::Date(value)) => {
            xml.push_str(&format!(
                "<c r=\"{coordinate}\"{style} t=\"d\"><v>{value}</v></c>"
            ));
        }
        Some(Value::DateTime(value)) => {
            xml.push_str(&format!(
                "<c r=\"{coordinate}\"{style} t=\"d\"><v>{}</v></c>",
                escape_text(&iso_datetime_cell_text(*value)?)
            ));
        }
        Some(Value::Formula(formula)) => {
            let translated = translate_formula(formula.as_str(), context.symbols, context.limits)?;
            xml.push_str(&format!(
                "<c r=\"{coordinate}\"{style}><f>{}</f></c>",
                escape_text(&translated)
            ));
        }
        Some(Value::Error(error)) => {
            let token = if *error == CellError::Circular {
                context.report.approximate(
                    ConversionEvent::new(
                        ConversionFeature::Cell,
                        "#CIRC! has no native XLSX scalar and was represented as #VALUE!",
                    )
                    .at(ConversionLocation::cell(context.sheet.clone(), coordinate)),
                );
                CellError::Value.token()
            } else {
                error.token()
            };
            xml.push_str(&format!(
                "<c r=\"{coordinate}\"{style} t=\"e\"><v>{token}</v></c>"
            ));
        }
    }
    Ok(())
}

/// Spells a scalar datetime for the `<v>` of a `t="d"` cell.
///
/// ECMA-376 §18.17.4 defines that content as a local ISO 8601 datetime and
/// is silent on offsets, so a UTC-offset value is written in that offsetless
/// local spelling. Nothing is lost: import completes a missing
/// offset with `Z`, so the offsetless spelling reads back as the identical
/// value, and consumers that only accept the local profile keep seeing a
/// datetime rather than a string.
///
/// A non-UTC offset is preserved exactly instead — shifting the instant to
/// reach a local spelling would change the value, which the offset is part of
/// — even though such a spelling stays outside §18.17.4's local profile.
///
/// `Rfc3339` already normalizes the fractional second to its minimal digits
/// and spells a UTC offset as exactly the trailing `Z`, so dropping that
/// suffix is the whole difference between the two spellings.
fn iso_datetime_cell_text(value: OffsetDateTime) -> Result<String, ConvertError> {
    let encoded = value
        .format(&Rfc3339)
        .map_err(|error| invalid_workbook(format!("invalid datetime: {error}")))?;
    if value.offset().is_utc()
        && let Some(local) = encoded.strip_suffix('Z')
    {
        return Ok(local.to_owned());
    }
    Ok(encoded)
}

fn table_xml(
    table: &ProjectedTable,
    display_name: &str,
    index: usize,
    calculated: &BTreeMap<String, String>,
    symbols: &FormulaSymbols,
    limits: ConversionLimits,
) -> Result<Vec<u8>, ConvertError> {
    let mut xml = format!(
        "{XML_HEADER}<table xmlns=\"{MAIN_NS}\" id=\"{index}\" name=\"{}\" displayName=\"{}\" ref=\"{}\" headerRowCount=\"1\"><autoFilter ref=\"{}\"/><tableColumns count=\"{}\">",
        escape_attribute(display_name),
        escape_attribute(display_name),
        table.range,
        table.range,
        table.headers.len()
    );
    for (column, header) in table.headers.iter().enumerate() {
        if let Some(formula) = calculated.get(header) {
            xml.push_str(&format!(
                "<tableColumn id=\"{}\" name=\"{}\"><calculatedColumnFormula>{}</calculatedColumnFormula></tableColumn>",
                column + 1,
                escape_attribute(header),
                escape_text(&translate_formula(formula, symbols, limits)?)
            ));
        } else {
            xml.push_str(&format!(
                "<tableColumn id=\"{}\" name=\"{}\"/>",
                column + 1,
                escape_attribute(header)
            ));
        }
    }
    xml.push_str("</tableColumns></table>");
    Ok(xml.into_bytes())
}

#[derive(Clone, Debug)]
struct ExportStyles {
    definitions: Vec<StyleProperties>,
    by_cell: BTreeMap<(String, Coordinate), usize>,
}

fn collect_styles(
    workbook: &ProjectedWorkbook,
    _report: &mut ConversionReport,
    limits: ConversionLimits,
) -> Result<ExportStyles, ConvertError> {
    let mut definitions = vec![StyleProperties::default()];
    for sheet in &workbook.sheets {
        let mut coordinates: BTreeSet<Coordinate> = sheet.styles.keys().copied().collect();
        coordinates.extend(sheet.cells.keys().copied());
        for coordinate in coordinates {
            let style = sheet.styles.get(&coordinate).cloned().unwrap_or_default();
            if style == StyleProperties::default() {
                continue;
            }
            if style
                .font_size
                .is_some_and(|value| !value.is_finite() || value <= 0.0)
            {
                return Err(invalid_workbook(
                    "style font size must be finite and positive",
                ));
            }
            if !definitions.iter().any(|candidate| candidate == &style) {
                definitions.push(style);
            }
            if definitions.len() > limits.max_styles {
                return Err(resource(
                    "resolved XLSX style count exceeds the configured limit",
                ));
            }
        }
    }
    let mut keyed_definitions = definitions
        .drain(1..)
        .map(|style| {
            style_sort_key(&style)
                .map(|key| (key, style))
                .map_err(|error| invalid_workbook(error.to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    keyed_definitions.sort_by(|left, right| left.0.cmp(&right.0));
    definitions.extend(keyed_definitions.into_iter().map(|(_, style)| style));

    let mut by_cell = BTreeMap::new();
    for sheet in &workbook.sheets {
        let mut coordinates: BTreeSet<Coordinate> = sheet.styles.keys().copied().collect();
        coordinates.extend(sheet.cells.keys().copied());
        for coordinate in coordinates {
            let style = sheet.styles.get(&coordinate).cloned().unwrap_or_default();
            if style == StyleProperties::default() {
                continue;
            }
            let index = definitions
                .iter()
                .position(|candidate| candidate == &style)
                .expect("every resolved style was collected before indexing");
            by_cell.insert((sheet.id.to_string(), coordinate), index);
        }
    }
    Ok(ExportStyles {
        definitions,
        by_cell,
    })
}

/// Produces the shared deterministic order for styles that Marksheet can
/// represent. Import uses this key after dropping duplicate OOXML `cellXfs`;
/// export uses the same order after resolving styles at cells. Keeping the
/// order independent of an XLSX style-table ordinal or cell traversal makes
/// `xlsx_style_N` identifiers stable across a round trip.
pub(super) fn style_sort_key(
    style: &StyleProperties,
) -> Result<String, marksheet_model::CanonicalNumberError> {
    fn option_bool(value: Option<bool>) -> char {
        match value {
            None => '0',
            Some(false) => '1',
            Some(true) => '2',
        }
    }
    fn option_string(value: Option<&str>, output: &mut String) {
        match value {
            None => output.push('N'),
            Some(value) => {
                output.push('S');
                output.push_str(&value.len().to_string());
                output.push(':');
                output.push_str(value);
            }
        }
    }
    let mut key = String::new();
    key.push(option_bool(style.bold));
    key.push(option_bool(style.italic));
    key.push(option_bool(style.wrap));
    option_string(style.text_color.as_ref().map(Color::as_str), &mut key);
    option_string(style.fill.as_ref().map(Color::as_str), &mut key);
    option_string(
        style
            .font_size
            .map(canonical_number)
            .transpose()?
            .as_deref(),
        &mut key,
    );
    key.push(match style.align {
        None => '0',
        Some(HorizontalAlignment::Left) => '1',
        Some(HorizontalAlignment::Center) => '2',
        Some(HorizontalAlignment::Right) => '3',
        Some(HorizontalAlignment::General) => '4',
    });
    key.push(match style.valign {
        None => '0',
        Some(VerticalAlignment::Top) => '1',
        Some(VerticalAlignment::Middle) => '2',
        Some(VerticalAlignment::Bottom) => '3',
    });
    key.push(match style.number {
        None => '0',
        Some(NumberFormat::General) => '1',
        Some(NumberFormat::Integer) => '2',
        Some(NumberFormat::Decimal) => '3',
        Some(NumberFormat::Percent) => '4',
        Some(NumberFormat::Currency) => '5',
        Some(NumberFormat::Date) => '6',
        Some(NumberFormat::DateTime) => '7',
    });
    option_string(
        style.decimals.map(|value| value.to_string()).as_deref(),
        &mut key,
    );
    option_string(style.currency.as_deref(), &mut key);
    Ok(key)
}

fn styles_xml(styles: &[StyleProperties]) -> Vec<u8> {
    let mut xml = format!("{XML_HEADER}<styleSheet xmlns=\"{MAIN_NS}\">");
    let custom_formats: Vec<(usize, u32, String)> = styles
        .iter()
        .enumerate()
        .filter_map(|(index, style)| {
            custom_number_format(index, style).map(|(id, code)| (index, id, code))
        })
        .collect();
    if !custom_formats.is_empty() {
        xml.push_str(&format!("<numFmts count=\"{}\">", custom_formats.len()));
        for (_, id, code) in &custom_formats {
            xml.push_str(&format!(
                "<numFmt numFmtId=\"{id}\" formatCode=\"{}\"/>",
                escape_attribute(code)
            ));
        }
        xml.push_str("</numFmts>");
    }
    xml.push_str(&format!("<fonts count=\"{}\">", styles.len()));
    for style in styles {
        xml.push_str("<font>");
        if style.bold == Some(true) {
            xml.push_str("<b/>");
        }
        if style.italic == Some(true) {
            xml.push_str("<i/>");
        }
        if let Some(size) = style.font_size {
            xml.push_str(&format!("<sz val=\"{}\"/>", size));
        }
        if let Some(color) = &style.text_color {
            xml.push_str(&format!("<color rgb=\"{}\"/>", argb(color)));
        }
        xml.push_str("</font>");
    }
    xml.push_str("</fonts>");
    xml.push_str(&format!("<fills count=\"{}\"><fill><patternFill patternType=\"none\"/></fill><fill><patternFill patternType=\"gray125\"/></fill>", styles.len() + 2));
    for style in styles {
        if let Some(color) = &style.fill {
            xml.push_str(&format!("<fill><patternFill patternType=\"solid\"><fgColor rgb=\"{}\"/><bgColor indexed=\"64\"/></patternFill></fill>", argb(color)));
        } else {
            xml.push_str("<fill><patternFill patternType=\"none\"/></fill>");
        }
    }
    xml.push_str("</fills><borders count=\"1\"><border><left/><right/><top/><bottom/><diagonal/></border></borders><cellStyleXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\"/></cellStyleXfs>");
    xml.push_str(&format!("<cellXfs count=\"{}\">", styles.len()));
    for (index, style) in styles.iter().enumerate() {
        let num_fmt = custom_formats
            .iter()
            .find(|(style_index, _, _)| *style_index == index)
            .map_or_else(|| built_in_number_format(style), |(_, id, _)| *id);
        let fill_id = if style.fill.is_some() { index + 2 } else { 0 };
        xml.push_str(&format!("<xf numFmtId=\"{num_fmt}\" fontId=\"{index}\" fillId=\"{fill_id}\" borderId=\"0\" xfId=\"0\" applyFont=\"1\" applyFill=\"1\" applyNumberFormat=\"1\""));
        let alignment = alignment_xml(style);
        if alignment.is_empty() {
            xml.push_str("/>");
        } else {
            xml.push_str(" applyAlignment=\"1\">");
            xml.push_str(&alignment);
            xml.push_str("</xf>");
        }
    }
    xml.push_str("</cellXfs><cellStyles count=\"1\"><cellStyle name=\"Normal\" xfId=\"0\" builtinId=\"0\"/></cellStyles></styleSheet>");
    xml.into_bytes()
}

fn custom_number_format(index: usize, style: &StyleProperties) -> Option<(u32, String)> {
    custom_number_format_code(style)
        .map(|code| (164 + u32::try_from(index).unwrap_or(u32::MAX), code))
}

/// Renders the `numFmt` format code this exporter emits for a style, or `None`
/// when the style is carried by a built-in `numFmtId` instead. The importer
/// reuses it to decide whether a source format survives the projection.
pub(super) fn custom_number_format_code(style: &StyleProperties) -> Option<String> {
    match style.number {
        Some(NumberFormat::Currency) => Some(format!(
            "[$-{}]#,##0{}",
            style.currency.as_deref().unwrap_or("USD"),
            fraction_pattern(style.decimals.unwrap_or(2))
        )),
        Some(NumberFormat::Decimal | NumberFormat::Percent) if style.decimals.is_some() => {
            Some(format!(
                "0{}{}",
                fraction_pattern(style.decimals.unwrap_or(0)),
                if style.number == Some(NumberFormat::Percent) {
                    "%"
                } else {
                    ""
                }
            ))
        }
        _ => None,
    }
}

fn fraction_pattern(decimals: u8) -> String {
    if decimals == 0 {
        String::new()
    } else {
        format!(".{}", "0".repeat(usize::from(decimals)))
    }
}

pub(super) fn built_in_number_format(style: &StyleProperties) -> u32 {
    match style.number {
        None | Some(NumberFormat::General) => 0,
        Some(NumberFormat::Integer) => 1,
        Some(NumberFormat::Decimal) => 2,
        Some(NumberFormat::Percent) => 10,
        Some(NumberFormat::Currency) => 4,
        Some(NumberFormat::Date) => 14,
        Some(NumberFormat::DateTime) => 22,
    }
}

fn alignment_xml(style: &StyleProperties) -> String {
    let horizontal = style.align.map(|value| match value {
        HorizontalAlignment::Left => "left",
        HorizontalAlignment::Center => "center",
        HorizontalAlignment::Right => "right",
        HorizontalAlignment::General => "general",
    });
    let vertical = style.valign.map(|value| match value {
        VerticalAlignment::Top => "top",
        VerticalAlignment::Middle => "center",
        VerticalAlignment::Bottom => "bottom",
    });
    if horizontal.is_none() && vertical.is_none() && style.wrap.is_none() {
        return String::new();
    }
    format!(
        "<alignment{}{}{} />",
        horizontal.map_or_else(String::new, |value| format!(" horizontal=\"{value}\"")),
        vertical.map_or_else(String::new, |value| format!(" vertical=\"{value}\"")),
        style.wrap.map_or_else(String::new, |value| format!(
            " wrapText=\"{}\"",
            u8::from(value)
        ))
    )
}

fn argb(color: &Color) -> String {
    let value = color.as_str().trim_start_matches('#');
    if value.len() == 6 {
        format!("FF{}", value.to_ascii_uppercase())
    } else {
        // Marksheet is RRGGBBAA; SpreadsheetML is AARRGGBB.
        format!("{}{}", &value[6..8], &value[..6]).to_ascii_uppercase()
    }
}

fn export_sheet_labels(workbook: &ProjectedWorkbook, report: &mut ConversionReport) -> Vec<String> {
    let mut used = BTreeSet::new();
    let mut derived_ids = BTreeSet::new();
    let mut labels = Vec::new();
    for (index, sheet) in workbook.sheets.iter().enumerate() {
        let mut label = sheet.label.clone();
        if !valid_sheet_label(&label) || used.contains(&sheet_label_key(&label)) {
            label = sanitized_sheet_label(&sheet.label, index + 1, &used);
            report.approximate(
                ConversionEvent::new(
                    ConversionFeature::Sheet,
                    format!("sheet label {:?} was exported as {label:?}", sheet.label),
                )
                .at(ConversionLocation::Sheet {
                    sheet: sheet.id.clone(),
                }),
            );
        }
        let derived = derived_sheet_id(&label, &mut derived_ids);
        if derived != sheet.id.as_str() {
            report.approximate(
                ConversionEvent::new(
                    ConversionFeature::Sheet,
                    format!(
                        "stable sheet ID {} is not representable; importing label {label:?} derives {derived}",
                        sheet.id
                    ),
                )
                .at(ConversionLocation::Sheet {
                    sheet: sheet.id.clone(),
                }),
            );
        }
        used.insert(sheet_label_key(&label));
        labels.push(label);
    }
    labels
}

fn derived_sheet_id(label: &str, used: &mut BTreeSet<String>) -> String {
    let mut base = String::new();
    for character in label.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_' {
            base.push(character);
        } else if !base.ends_with('_') {
            base.push('_');
        }
    }
    base = base.trim_matches('_').to_owned();
    if !base.starts_with(|character: char| character.is_ascii_lowercase()) {
        base = format!("x_{base}");
    }
    if base == "x_" || base.is_empty() {
        "sheet".clone_into(&mut base);
    }
    let mut candidate = base.clone();
    for suffix in 2_u64.. {
        if used.insert(candidate.clone()) {
            return candidate;
        }
        candidate = format!("{base}_{suffix}");
    }
    unreachable!("unbounded identifier suffix space")
}

fn export_table_names(
    workbook: &ProjectedWorkbook,
    name_names: &BTreeMap<String, String>,
    fallback_aliases: &FallbackAliasReservations,
    report: &mut ConversionReport,
) -> BTreeMap<String, String> {
    let mut result = BTreeMap::new();
    // XLSX table display names and workbook defined names share one
    // case-insensitive namespace. Defined names are assigned first because
    // table targets in those definitions must refer to the final table map.
    let mut used: BTreeSet<_> = name_names
        .values()
        .map(|name| name.to_ascii_lowercase())
        .collect();
    // Keep later retained table spellings out of fallback allocation without
    // making each table collide with its own reservation.
    let retained: BTreeSet<_> = workbook
        .sheets
        .iter()
        .flat_map(|sheet| &sheet.tables)
        .map(|table| table.id.as_str())
        .filter(|name| valid_table_name(name))
        .map(str::to_ascii_lowercase)
        .collect();
    let mut ordinal = 1;
    for sheet in &workbook.sheets {
        for table in &sheet.tables {
            let source = table.id.to_string();
            let mut candidate = source.clone();
            if !valid_table_name(&candidate)
                || used.contains(&candidate.to_ascii_lowercase())
                || generated_alias_suffix(&candidate, "ms_table_")
                    .is_some_and(|suffix| fallback_aliases.tables.contains(&suffix))
            {
                candidate = next_table_name(ordinal, &used, &retained, &fallback_aliases.tables);
                report.approximate(
                    ConversionEvent::new(
                        ConversionFeature::Table,
                        format!("table {source} was exported as {candidate}"),
                    )
                    .at(ConversionLocation::table(table.id.clone())),
                );
            }
            used.insert(candidate.to_ascii_lowercase());
            result.insert(source, candidate);
            ordinal += 1;
        }
    }
    result
}

fn next_table_name(
    start: usize,
    used: &BTreeSet<String>,
    retained: &BTreeSet<String>,
    reserved: &BTreeSet<usize>,
) -> String {
    for suffix in start.. {
        let candidate = format!("ms_table_{suffix}");
        if !used.contains(&candidate.to_ascii_lowercase())
            && !retained.contains(&candidate.to_ascii_lowercase())
            && !reserved.contains(&suffix)
        {
            return candidate;
        }
    }
    unreachable!("unbounded table-name suffix space")
}

fn export_name_names(
    workbook: &Workbook,
    projected: &ProjectedWorkbook,
    fallback_aliases: &FallbackAliasReservations,
    report: &mut ConversionReport,
) -> BTreeMap<String, String> {
    let mut result = BTreeMap::new();
    // XLSX tables and workbook defined names share a case-insensitive
    // namespace. Reserve every name that can be retained verbatim before
    // assigning a fallback: an earlier unrepresentable Marksheet name must
    // never take the spelling a later name or a table already owns.
    let mut used: BTreeSet<_> = workbook
        .names
        .iter()
        .map(|name| name.id.as_str())
        .filter(|name| valid_defined_name(name))
        .map(str::to_ascii_lowercase)
        .chain(
            projected
                .sheets
                .iter()
                .flat_map(|sheet| &sheet.tables)
                .map(|table| table.id.as_str())
                .filter(|name| valid_table_name(name))
                .map(str::to_ascii_lowercase),
        )
        .collect();
    for (ordinal, name) in workbook.names.iter().enumerate() {
        let source = name.id.to_string();
        let mut candidate = source.clone();
        if !valid_defined_name(&candidate) {
            candidate = next_defined_name(ordinal + 1, &used, &fallback_aliases.names);
            report.approximate(
                ConversionEvent::new(
                    ConversionFeature::Name,
                    format!("name {source} was rewritten as {candidate}"),
                )
                .at(name.origin.map_or_else(
                    || ConversionLocation::source(format!("@name {}", name.id)),
                    |origin| ConversionLocation::source_span(origin.span),
                )),
            );
        }
        used.insert(candidate.to_ascii_lowercase());
        result.insert(source, candidate);
    }
    result
}

fn next_defined_name(start: usize, used: &BTreeSet<String>, reserved: &BTreeSet<usize>) -> String {
    for suffix in start.. {
        let candidate = format!("ms_name_{suffix}");
        if !used.contains(&candidate.to_ascii_lowercase()) && !reserved.contains(&suffix) {
            return candidate;
        }
    }
    unreachable!("unbounded defined-name suffix space")
}

fn fallback_alias_reservations(
    workbook: &Workbook,
    projected: &ProjectedWorkbook,
    limits: ConversionLimits,
) -> FallbackAliasReservations {
    // When every source spelling is directly representable, neither allocator
    // can introduce a new alias, so avoid a second formula parse entirely.
    let generated_aliases_possible = workbook
        .names
        .iter()
        .any(|name| !valid_defined_name(name.id.as_str()))
        || projected
            .sheets
            .iter()
            .flat_map(|sheet| &sheet.tables)
            .any(|table| !valid_table_name(table.id.as_str()));
    if !generated_aliases_possible {
        return FallbackAliasReservations::default();
    }
    let parse_limits = formula_parse_limits(limits);
    let mut result = FallbackAliasReservations::default();
    for sheet in &workbook.sheets {
        for item in &sheet.items {
            match item {
                SheetItem::Block(block)
                | SheetItem::Table(marksheet_model::Table { block, .. }) => {
                    for row in &block.cells {
                        for cell in row {
                            if let Value::Formula(formula) = &cell.value {
                                collect_formula_alias_reservations(
                                    formula.as_str(),
                                    &parse_limits,
                                    &mut result,
                                );
                            }
                        }
                    }
                }
                SheetItem::Fill(fill) => {
                    collect_formula_alias_reservations(
                        fill.formula.as_str(),
                        &parse_limits,
                        &mut result,
                    );
                }
                SheetItem::Apply(_)
                | SheetItem::ColumnGeometry(_)
                | SheetItem::RowGeometry(_)
                | SheetItem::Extension(_) => {}
            }
        }
    }
    result
}

fn collect_formula_alias_reservations(
    source: &str,
    limits: &ParseLimits,
    output: &mut FallbackAliasReservations,
) {
    let Ok(formula) = parse_formula(source, limits) else {
        return;
    };
    collect_formula_alias_reservations_from_expression(&formula.expression, output);
}

fn collect_formula_alias_reservations_from_expression(
    expression: &Expr,
    output: &mut FallbackAliasReservations,
) {
    match &expression.kind {
        ExprKind::Reference {
            reference: Reference::Name { name },
        } => {
            if let Some(suffix) = generated_alias_suffix(name.as_str(), "ms_name_") {
                output.names.insert(suffix);
            }
            if let Some(suffix) = generated_alias_suffix(name.as_str(), "ms_table_") {
                output.tables.insert(suffix);
            }
        }
        ExprKind::Unary { operand, .. } => {
            collect_formula_alias_reservations_from_expression(operand, output);
        }
        ExprKind::Binary { left, right, .. } => {
            collect_formula_alias_reservations_from_expression(left, output);
            collect_formula_alias_reservations_from_expression(right, output);
        }
        ExprKind::Call { call } => {
            for argument in &call.arguments {
                collect_formula_alias_reservations_from_expression(argument, output);
            }
        }
        ExprKind::Literal { .. } | ExprKind::Reference { .. } => {}
    }
}

fn generated_alias_suffix(value: &str, prefix: &str) -> Option<usize> {
    let suffix = value.strip_prefix(prefix)?;
    let number = suffix.parse::<usize>().ok()?;
    (number > 0 && !suffix.starts_with('0')).then_some(number)
}

fn table_fill_formulas(
    sheet: &marksheet_model::Sheet,
    table: &TableId,
) -> BTreeMap<String, String> {
    sheet
        .items
        .iter()
        .filter_map(|item| {
            let SheetItem::Fill(fill) = item else {
                return None;
            };
            let FillTarget::TableColumn {
                table: target,
                header,
            } = &fill.target
            else {
                return None;
            };
            (target == table).then(|| (header.clone(), fill.formula.as_str().to_owned()))
        })
        .collect()
}

fn translate_formula(
    source: &str,
    symbols: &FormulaSymbols,
    limits: ConversionLimits,
) -> Result<String, ConvertError> {
    let parse_limits = formula_parse_limits(limits);
    let formula = parse_formula(source, &parse_limits).map_err(|error| {
        ConvertError::new(
            ConvertErrorCode::InvalidWorkbook,
            format!("formula is not valid portable-a1@1: {error}"),
        )
    })?;
    validate_formula_expression(&formula.expression).map_err(|error| {
        ConvertError::new(ConvertErrorCode::UnsupportedPackage, error.to_string())
    })?;
    let mut replacements = Vec::new();
    let mut replacement_bytes = 0_usize;
    collect_reference_replacements(
        &formula.expression,
        symbols,
        source.len(),
        limits.max_string_bytes,
        &mut replacement_bytes,
        &mut replacements,
    )?;
    replacements.sort_by_key(|(start, _, _)| *start);
    for pair in replacements.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(ConvertError::new(
                ConvertErrorCode::Internal,
                "formula reference spans overlap",
            ));
        }
    }
    // The portable source includes `=` while XLSX stores only its body. A
    // saturating increment keeps `usize::MAX` usable as the conventional
    // effectively-unbounded public limit.
    let maximum_source_length = limits.max_string_bytes.saturating_add(1);
    let mut translated = String::with_capacity(source.len());
    let mut copied_end = 0;
    for (start, end, replacement) in replacements {
        if end > source.len()
            || start > end
            || start < copied_end
            || !source.is_char_boundary(start)
            || !source.is_char_boundary(end)
        {
            return Err(ConvertError::new(
                ConvertErrorCode::Internal,
                "formula reference span is outside its source",
            ));
        }
        append_translated_formula_fragment(
            &mut translated,
            &source[copied_end..start],
            maximum_source_length,
        )?;
        append_translated_formula_fragment(&mut translated, &replacement, maximum_source_length)?;
        copied_end = end;
    }
    append_translated_formula_fragment(
        &mut translated,
        &source[copied_end..],
        maximum_source_length,
    )?;
    let body = translated.strip_prefix('=').ok_or_else(|| {
        ConvertError::new(
            ConvertErrorCode::InvalidWorkbook,
            "formula source is missing its leading equals sign",
        )
    })?;
    if body.len() > limits.max_string_bytes {
        return Err(resource(
            "translated formula exceeds the configured formula string limit",
        ));
    }
    Ok(body.to_owned())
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

fn append_translated_formula_fragment(
    translated: &mut String,
    fragment: &str,
    maximum_source_length: usize,
) -> Result<(), ConvertError> {
    let length = translated
        .len()
        .checked_add(fragment.len())
        .ok_or_else(|| resource("translated formula string length overflow"))?;
    if length > maximum_source_length {
        return Err(resource(
            "translated formula exceeds the configured formula string limit",
        ));
    }
    translated.push_str(fragment);
    Ok(())
}

fn collect_reference_replacements(
    expression: &Expr,
    symbols: &FormulaSymbols,
    source_bytes: usize,
    maximum_body_bytes: usize,
    replacement_bytes: &mut usize,
    output: &mut Vec<(usize, usize, String)>,
) -> Result<(), ConvertError> {
    match &expression.kind {
        ExprKind::Reference { reference } => {
            let start = usize::try_from(expression.span.start).map_err(|_| {
                ConvertError::new(ConvertErrorCode::Internal, "formula span exceeds usize")
            })?;
            let end = usize::try_from(expression.span.end).map_err(|_| {
                ConvertError::new(ConvertErrorCode::Internal, "formula span exceeds usize")
            })?;
            let replacement = render_excel_reference(reference, symbols)?;
            *replacement_bytes = replacement_bytes
                .checked_add(replacement.len())
                .ok_or_else(|| resource("translated formula replacement length overflow"))?;
            // Before retaining every rendered replacement, prove that their
            // total can still fit beside a source-sized collection of spans in
            // the final bounded formula. This keeps a source at the configured
            // limit from allocating unbounded identifier/header expansions.
            let replacement_budget =
                source_bytes.saturating_add(maximum_body_bytes.saturating_add(1));
            if *replacement_bytes > replacement_budget {
                return Err(resource(
                    "translated formula exceeds the configured formula string limit",
                ));
            }
            output.push((start, end, replacement));
        }
        ExprKind::Unary { operand, .. } => {
            collect_reference_replacements(
                operand,
                symbols,
                source_bytes,
                maximum_body_bytes,
                replacement_bytes,
                output,
            )?;
        }
        ExprKind::Binary { left, right, .. } => {
            collect_reference_replacements(
                left,
                symbols,
                source_bytes,
                maximum_body_bytes,
                replacement_bytes,
                output,
            )?;
            collect_reference_replacements(
                right,
                symbols,
                source_bytes,
                maximum_body_bytes,
                replacement_bytes,
                output,
            )?;
        }
        ExprKind::Call { call } => {
            for argument in &call.arguments {
                collect_reference_replacements(
                    argument,
                    symbols,
                    source_bytes,
                    maximum_body_bytes,
                    replacement_bytes,
                    output,
                )?;
            }
        }
        ExprKind::Literal { .. } => {}
    }
    Ok(())
}

fn render_excel_reference(
    reference: &Reference,
    symbols: &FormulaSymbols,
) -> Result<String, ConvertError> {
    match reference {
        Reference::Cell { sheet, address } => {
            check_reference_coordinate(address.coordinate)?;
            Ok(format!(
                "{}{}",
                sheet
                    .as_ref()
                    .map(|sheet| excel_sheet_prefix(sheet.as_str(), symbols))
                    .transpose()?
                    .unwrap_or_default(),
                render_a1(address)
            ))
        }
        Reference::Range(range) => {
            check_reference_coordinate(range.start.coordinate)?;
            check_reference_coordinate(range.end.coordinate)?;
            Ok(format!(
                "{}{}:{}",
                range
                    .sheet
                    .as_ref()
                    .map(|sheet| excel_sheet_prefix(sheet.as_str(), symbols))
                    .transpose()?
                    .unwrap_or_default(),
                render_a1(&range.start),
                render_a1(&range.end)
            ))
        }
        Reference::Name { name } => symbols.name_names.get(name.as_str()).cloned().map_or_else(
            || {
                // An undeclared name has no defined name to point at, but its
                // own spelling is a valid Excel name, and Excel resolves it to
                // `#NAME?` -- exactly the value SPEC section 13 requires.
                // Writing it through is therefore faithful, not lossy.
                if valid_defined_name(name.as_str()) {
                    Ok(name.as_str().to_owned())
                } else {
                    Err(invalid_workbook(format!(
                        "formula refers to unresolved name {name}"
                    )))
                }
            },
            Ok,
        ),
        Reference::Structured(reference) => match reference {
            StructuredReference::Column { table, .. }
            | StructuredReference::Region { table, .. } => Ok(format!(
                "{}{}",
                mapped_table_name(table, symbols)?,
                render_excel_structured_selector(reference).map_err(|error| {
                    invalid_workbook(format!(
                        "formula structured reference cannot be written to Excel: {error}"
                    ))
                })?,
            )),
            StructuredReference::CurrentRow { table, .. } => Ok(format!(
                "{}{}",
                table
                    .as_ref()
                    .map(|table| mapped_table_name(table, symbols))
                    .transpose()?
                    .unwrap_or_default(),
                render_excel_structured_selector(reference).map_err(|error| {
                    invalid_workbook(format!(
                        "formula structured reference cannot be written to Excel: {error}"
                    ))
                })?,
            )),
        },
    }
}

fn mapped_table_name<'a>(
    table: &TableId,
    symbols: &'a FormulaSymbols,
) -> Result<&'a str, ConvertError> {
    symbols
        .table_names
        .get(table.as_str())
        .map(String::as_str)
        .ok_or_else(|| invalid_workbook(format!("formula refers to unresolved table {table}")))
}

fn excel_sheet_prefix(sheet: &str, symbols: &FormulaSymbols) -> Result<String, ConvertError> {
    symbols
        .sheet_labels
        .get(sheet)
        .map(|label| format!("{}!", quote_sheet(label)))
        .ok_or_else(|| invalid_workbook(format!("formula refers to unresolved sheet {sheet}")))
}

fn render_a1(reference: &A1Reference) -> String {
    format!(
        "{}{}{}{}",
        if reference.column_absolute { "$" } else { "" },
        reference.coordinate.column_name(),
        if reference.row_absolute { "$" } else { "" },
        reference.coordinate.row
    )
}

fn check_reference_coordinate(coordinate: Coordinate) -> Result<(), ConvertError> {
    if coordinate.column > XLSX_MAX_COLUMN || coordinate.row > XLSX_MAX_ROW {
        return Err(ConvertError::new(
            ConvertErrorCode::UnsupportedPackage,
            format!("reference {coordinate} exceeds the XLSX grid"),
        ));
    }
    Ok(())
}

fn valid_sheet_label(label: &str) -> bool {
    !label.is_empty()
        && label.chars().count() <= 31
        && !label
            .chars()
            .any(|character| "[]:*?/\\".contains(character))
        && label.chars().all(is_xml_character)
        && !label.starts_with('\'')
        && !label.ends_with('\'')
}

fn sanitized_sheet_label(label: &str, ordinal: usize, used: &BTreeSet<String>) -> String {
    let mut base: String = label
        .chars()
        .filter(|character| {
            !"[]:*?/\\".contains(*character) && *character != '\'' && is_xml_character(*character)
        })
        .take(24)
        .collect();
    if base.is_empty() {
        "Sheet".clone_into(&mut base);
    }
    for suffix in ordinal.. {
        let candidate = format!("{base}_{suffix}");
        if candidate.chars().count() <= 31 && !used.contains(&sheet_label_key(&candidate)) {
            return candidate;
        }
    }
    unreachable!("unbounded suffix space")
}

/// Returns the worksheet-name key used for XLSX case-insensitive comparisons.
///
/// The importer uses Unicode lowercase keys when it resolves worksheet labels
/// and rejects duplicates. Keep export allocation on that exact key so an
/// exported package cannot contain a pair of labels that the importer rejects
/// on its next pass (for example, Ä and ä).
fn sheet_label_key(label: &str) -> String {
    label.to_lowercase()
}

fn valid_defined_name(value: &str) -> bool {
    let mut characters = value.chars();
    matches!(characters.next(), Some(first) if first.is_ascii_alphabetic() || first == '_')
        && value.chars().count() <= 255
        && characters
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '.'))
        // Shares the importer's and serializer's single definition, so a name
        // that survived import is not renamed on the way back out.
        && !marksheet_model::resembles_cell_address(value)
        && !matches!(value.to_ascii_lowercase().as_str(), "r" | "c")
}

fn valid_table_name(value: &str) -> bool {
    let mut characters = value.chars();
    matches!(characters.next(), Some(first) if first.is_ascii_alphabetic() || first == '_')
        && value.chars().count() <= 255
        && characters
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '.'))
        && !resembles_xlsx_a1_address(value)
        && !resembles_r1c1_address(value)
        && !matches!(value.to_ascii_lowercase().as_str(), "r" | "c")
}

fn resembles_xlsx_a1_address(value: &str) -> bool {
    Coordinate::parse(value).is_ok_and(|coordinate| {
        coordinate.column <= XLSX_MAX_COLUMN && coordinate.row <= XLSX_MAX_ROW
    })
}

fn resembles_r1c1_address(value: &str) -> bool {
    let upper = value.to_ascii_uppercase();
    let Some(rest) = upper.strip_prefix('R') else {
        return false;
    };
    let Some((row, column)) = rest.split_once('C') else {
        return false;
    };
    !row.is_empty()
        && !column.is_empty()
        && row.bytes().all(|byte| byte.is_ascii_digit())
        && column.bytes().all(|byte| byte.is_ascii_digit())
}

fn quote_sheet(label: &str) -> String {
    format!("'{}'", label.replace('\'', "''"))
}

fn absolute_coordinate(coordinate: Coordinate) -> String {
    format!("${}${}", coordinate.column_name(), coordinate.row)
}

/// Renders a name target's range, keeping the `:` even when both endpoints
/// are the same cell. `$A$1` and `$A$1:$A$1` cover one coordinate but are
/// different kinds in Marksheet (SPEC §13.4), so collapsing the spelling
/// would reimport a named range as a named cell and change how the name
/// evaluates in scalar position.
fn absolute_range(range: marksheet_model::Range) -> String {
    format!(
        "{}:{}",
        absolute_coordinate(range.start),
        absolute_coordinate(range.end)
    )
}

fn number(value: f64) -> Result<String, ConvertError> {
    canonical_number(value).map_err(|error| invalid_workbook(error.to_string()))
}

fn record_exact_features(
    source: &Workbook,
    projected: &ProjectedWorkbook,
    table_names: &BTreeMap<String, String>,
    report: &mut ConversionReport,
) {
    report.exact_event(ConversionEvent::new(
        ConversionFeature::Sheet,
        "sheet order and labels were represented in workbook.xml",
    ));
    report.exact_event(ConversionEvent::new(
        ConversionFeature::Cell,
        "sparse scalar cells were represented without a dense used range",
    ));
    if projected.sheets.iter().any(|sheet| {
        sheet
            .cells
            .values()
            .any(|cell| matches!(cell.value, Value::Formula(_)))
    }) {
        report.exact_event(
            ConversionEvent::new(
                ConversionFeature::Formula,
                "portable formulas were translated to OOXML formula elements",
            )
            .formula(FormulaDisposition::Translated),
        );
    }
    for table in projected.sheets.iter().flat_map(|sheet| &sheet.tables) {
        if table_names
            .get(table.id.as_str())
            .is_some_and(|name| name == table.id.as_str())
        {
            report.exact_event(
                ConversionEvent::new(
                    ConversionFeature::Table,
                    "table rectangle and ordered headers were represented as a native XLSX table",
                )
                .at(ConversionLocation::table(table.id.clone())),
            );
        }
    }
    for name in &source.names {
        if valid_defined_name(name.id.as_str()) {
            report.exact_event(
                ConversionEvent::new(
                    ConversionFeature::Name,
                    "single-target workbook name was represented as a defined name",
                )
                .at(name.origin.map_or_else(
                    || ConversionLocation::source(format!("@name {}", name.id)),
                    |origin| ConversionLocation::source_span(origin.span),
                )),
            );
        }
    }
    if projected
        .sheets
        .iter()
        .any(|sheet| !sheet.styles.is_empty())
    {
        report.exact_event(ConversionEvent::new(
            ConversionFeature::Style,
            "resolved core style properties were represented as cell formats",
        ));
    }
    if source.sheets.iter().any(|sheet| {
        sheet.items.iter().any(|item| {
            matches!(
                item,
                SheetItem::ColumnGeometry(_) | SheetItem::RowGeometry(_)
            )
        })
    }) {
        report.exact_event(ConversionEvent::new(
            ConversionFeature::ColumnWidth,
            "effective row heights and column width runs were represented",
        ));
    }
}

fn record_omissions(
    source: &Workbook,
    projected: &ProjectedWorkbook,
    report: &mut ConversionReport,
) {
    for (source_sheet, projected_sheet) in source.sheets.iter().zip(&projected.sheets) {
        for item in &source_sheet.items {
            let SheetItem::Apply(apply) = item else {
                continue;
            };
            let ApplyTarget::Table { table, region } = &apply.target else {
                continue;
            };
            if !matches!(region, TableRegion::Data | TableRegion::Column { .. }) {
                continue;
            }
            let Some(projected_table) = projected_sheet
                .tables
                .iter()
                .find(|candidate| &candidate.id == table)
            else {
                continue;
            };
            if projected_table.range.start.row != projected_table.range.end.row {
                continue;
            }
            report.omit(
                ConversionEvent::new(
                    ConversionFeature::Style,
                    "header-only table data style has no current cells; XLSX omitted the future-data style application",
                )
                .at(apply.origin.map_or_else(
                    || ConversionLocation::table_on_sheet(source_sheet.id.clone(), table.clone()),
                    |origin| ConversionLocation::source_span(origin.span),
                )),
            );
        }
    }
    for declaration in &source.extensions {
        let directive = if declaration.required {
            "@require"
        } else {
            "@use"
        };
        report.omit(
            ConversionEvent::new(
                ConversionFeature::Other(format!(
                    "extension.{}",
                    declaration.capability.id.as_str()
                )),
                format!(
                    "{directive} {}@{} declaration has no OOXML representation",
                    declaration.capability.id.as_str(),
                    declaration.capability.major
                ),
            )
            .at(declaration.origin.map_or_else(
                || {
                    ConversionLocation::source(format!(
                        "{directive} {}@{}",
                        declaration.capability.id.as_str(),
                        declaration.capability.major
                    ))
                },
                |origin| ConversionLocation::source_span(origin.span),
            )),
        );
    }
    for sheet in &source.sheets {
        for item in &sheet.items {
            let SheetItem::Fill(fill) = item else {
                continue;
            };
            let FillTarget::Range(range) = fill.target else {
                continue;
            };
            report.approximate(
                ConversionEvent::new(
                    ConversionFeature::Formula,
                    "coordinate @fill was expanded into destination-specific cell formulas",
                )
                .formula(FormulaDisposition::Translated)
                .at(ConversionLocation::range(sheet.id.clone(), range)),
            );
        }
    }
    for extension in source
        .extension_instances
        .iter()
        .chain(source.sheets.iter().flat_map(|sheet| {
            sheet.items.iter().filter_map(|item| match item {
                SheetItem::Extension(extension) => Some(extension),
                _ => None,
            })
        }))
    {
        report.omit(
            ConversionEvent::new(
                ConversionFeature::Other(format!("extension.{}", extension.capability.id.as_str())),
                format!(
                    "{} are outside the initial XLSX profile",
                    extension.capability.id.as_str()
                ),
            )
            .at(ConversionLocation::source(format!(
                "@extension {}@{} \"{}\"",
                extension.capability.id.as_str(),
                extension.capability.major,
                extension.name
            ))),
        );
    }
    if source.settings != marksheet_model::WorkbookSettings::default() {
        report.omit(ConversionEvent::new(ConversionFeature::WorkbookSettings, "non-default workbook locale, timezone, or formula profile has no native OOXML representation"));
    }
}

fn write_zip(
    parts: Vec<(String, Vec<u8>)>,
    limits: ConversionLimits,
) -> Result<Vec<u8>, ConvertError> {
    let total = parts.iter().try_fold(0_u64, |total, (_, bytes)| {
        total
            .checked_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX))
            .ok_or_else(|| resource("OOXML part size overflow"))
    })?;
    if total > limits.max_zip_total_uncompressed_bytes {
        return Err(resource(
            "generated OOXML parts exceed the uncompressed limit",
        ));
    }
    for (name, bytes) in &parts {
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > limits.max_zip_entry_uncompressed_bytes
        {
            return Err(resource(format!(
                "generated part {name} exceeds the per-entry limit"
            )));
        }
    }
    let cursor = BoundedCursor::new(limits.max_output_bytes);
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::DEFAULT
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(6))
        .unix_permissions(0o644)
        .large_file(false);
    for (name, bytes) in parts {
        writer.start_file(name, options).map_err(zip_error)?;
        writer.write_all(&bytes).map_err(|error| {
            ConvertError::new(
                ConvertErrorCode::Internal,
                format!("cannot write XLSX part: {error}"),
            )
        })?;
    }
    writer.finish().map_err(zip_error)?.into_result()
}

struct BoundedCursor {
    data: Vec<u8>,
    position: u64,
    virtual_len: u64,
    limit: u64,
    overflowed: bool,
}

impl BoundedCursor {
    fn new(limit: u64) -> Self {
        Self {
            data: Vec::new(),
            position: 0,
            virtual_len: 0,
            limit,
            overflowed: false,
        }
    }

    fn into_result(self) -> Result<Vec<u8>, ConvertError> {
        if self.overflowed {
            Err(ConvertError::new(
                ConvertErrorCode::OutputLimit,
                "generated XLSX exceeds the configured output limit",
            ))
        } else {
            Ok(self.data)
        }
    }
}

impl Write for BoundedCursor {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let byte_count = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let end = self.position.saturating_add(byte_count);
        if end > self.limit {
            self.overflowed = true;
        }
        let stored_end = end.min(self.limit);
        if self.position < stored_end {
            let start = usize::try_from(self.position).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "XLSX output position exceeds usize",
                )
            })?;
            let finish = usize::try_from(stored_end).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "XLSX output position exceeds usize",
                )
            })?;
            if self.data.len() < finish {
                self.data.resize(finish, 0);
            }
            self.data[start..finish].copy_from_slice(&bytes[..finish - start]);
        }
        self.position = end;
        self.virtual_len = self.virtual_len.max(end);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for BoundedCursor {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let next = match position {
            SeekFrom::Start(value) => i128::from(value),
            SeekFrom::Current(value) => i128::from(self.position) + i128::from(value),
            SeekFrom::End(value) => i128::from(self.virtual_len) + i128::from(value),
        };
        let next = u64::try_from(next)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid XLSX output seek"))?;
        if next > self.limit {
            self.overflowed = true;
        }
        self.position = next;
        Ok(next)
    }
}

#[allow(clippy::needless_pass_by_value)] // `map_err` supplies an owned error.
fn zip_error(error: zip::result::ZipError) -> ConvertError {
    ConvertError::new(
        ConvertErrorCode::Internal,
        format!("cannot construct XLSX ZIP: {error}"),
    )
}

fn invalid_workbook(message: impl Into<String>) -> ConvertError {
    ConvertError::new(ConvertErrorCode::InvalidWorkbook, message)
}
fn resource(message: impl Into<String>) -> ConvertError {
    ConvertError::new(ConvertErrorCode::ResourceLimit, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use marksheet_calc::{
        CalcEngine, CalcLimits, CalculationRequest, ReferenceCalcEngine, eval::CalcValue,
    };
    use marksheet_model::{
        Apply, ApplyTarget, Block, Cell, ExtensionDeclaration, ExtensionId, Fill, FormulaSource,
        Name, NameId, Range, RowGeometry, RowRange, Sheet, SheetCoordinate, SheetId, SheetRange,
        Style, StyleId, Table, TableId, TableRegion,
    };
    use marksheet_syntax::parse;
    use std::io::{Cursor, Read};
    use time::{Date, Month, PrimitiveDateTime, Time, UtcOffset};
    use zip::ZipArchive;

    fn workbook() -> Workbook {
        Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![vec![
                            Cell::new(Value::Text("hello".to_owned())),
                            Cell::new(Value::Number(2.0)),
                        ]],
                    )
                    .unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        }
    }

    fn parsed_workbook(source: &str) -> Workbook {
        let parsed = parse(source.as_bytes());
        assert!(!parsed.has_errors(), "{:?}", parsed.diagnostics);
        parsed.workbook.expect("valid source lowers to a workbook")
    }

    fn package_text(bytes: &[u8], name: &str) -> String {
        let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut entry = archive.by_name(name).unwrap();
        let mut content = String::new();
        entry.read_to_string(&mut content).unwrap();
        content
    }

    fn structured_table_workbook(table_id: &str, name_id: &str) -> Workbook {
        let table_id = TableId::parse(table_id).unwrap();
        Workbook {
            names: vec![Name {
                id: NameId::parse(name_id).unwrap(),
                target: NameTarget::TableColumn {
                    table: table_id.clone(),
                    header: "Amount".to_owned(),
                },
                origin: None,
            }],
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Table(Table {
                        id: table_id.clone(),
                        block: Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![
                                vec![Cell::new(Value::Text("Amount".to_owned()))],
                                vec![Cell::new(Value::Number(2.0))],
                            ],
                        )
                        .unwrap(),
                        origin: None,
                    }),
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("C1").unwrap(),
                            vec![vec![Cell::new(Value::Formula(
                                FormulaSource::new(format!("=SUM({table_id}[Amount])")).unwrap(),
                            ))]],
                        )
                        .unwrap(),
                    ),
                ],
                origin: None,
            }],
            ..Workbook::default()
        }
    }

    #[test]
    fn table_name_validation_uses_the_bounded_xlsx_grid() {
        for valid in ["Table1", "Tabelle1", "XFE1", "A1048577"] {
            assert!(
                valid_table_name(valid),
                "{valid} is not an XLSX cell address"
            );
        }
        for invalid in ["XFD1048576", "R1C1", "r", "c"] {
            assert!(!valid_table_name(invalid), "{invalid} is reserved by XLSX");
        }
        assert!(valid_table_name(&"a".repeat(255)));
        assert!(!valid_table_name(&"a".repeat(256)));
    }

    #[test]
    fn defined_name_validation_uses_excel_length_limit() {
        assert!(valid_defined_name(&"a".repeat(255)));
        assert!(!valid_defined_name(&"a".repeat(256)));
    }

    #[test]
    fn generated_alias_reservations_match_only_canonical_suffixes() {
        assert_eq!(generated_alias_suffix("ms_name_1", "ms_name_"), Some(1));
        assert_eq!(generated_alias_suffix("ms_table_42", "ms_table_"), Some(42));
        for spelling in [
            "ms_name_0",
            "ms_name_01",
            "ms_name_1x",
            "ms_name_",
            "other_1",
        ] {
            assert_eq!(
                generated_alias_suffix(spelling, "ms_name_"),
                None,
                "{spelling}"
            );
        }
    }

    /// A name authored as `sheet!A1:A1` is a range in Marksheet, while
    /// `sheet!A1` is a scalar cell (SPEC §13.4). The defined-name spelling has
    /// to keep the two apart or the round trip silently rewrites evaluation
    /// semantics while reporting an exact name.
    #[test]
    fn single_cell_named_range_round_trips_as_a_range() {
        let source = Workbook {
            names: vec![
                Name {
                    id: NameId::parse("one_cell").unwrap(),
                    target: NameTarget::Cell(SheetCoordinate {
                        sheet: SheetId::parse("inputs").unwrap(),
                        coordinate: Coordinate::parse("A1").unwrap(),
                    }),
                    origin: None,
                },
                Name {
                    id: NameId::parse("one_range").unwrap(),
                    target: NameTarget::Range(SheetRange {
                        sheet: SheetId::parse("inputs").unwrap(),
                        range: Range::parse("A1:A1").unwrap(),
                    }),
                    origin: None,
                },
            ],
            sheets: vec![Sheet {
                id: SheetId::parse("inputs").unwrap(),
                label: "Inputs".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![vec![
                            Cell::new(Value::Number(5.0)),
                            Cell::new(Value::Formula(FormulaSource::new("=one_cell").unwrap())),
                            Cell::new(Value::Formula(FormulaSource::new("=one_range").unwrap())),
                            Cell::new(Value::Formula(
                                FormulaSource::new("=INDEX(one_range,1)").unwrap(),
                            )),
                        ]],
                    )
                    .unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        };

        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let workbook = package_text(&exported.value, "xl/workbook.xml");
        assert!(
            workbook.contains("<definedName name=\"one_cell\">'Inputs'!$A$1</definedName>"),
            "{workbook}"
        );
        assert!(
            workbook.contains("<definedName name=\"one_range\">'Inputs'!$A$1:$A$1</definedName>"),
            "{workbook}"
        );

        let imported = crate::import_xlsx(&exported.value, ConversionLimits::default()).unwrap();
        assert_eq!(
            imported
                .value
                .names
                .iter()
                .map(|name| (name.id.as_str().to_owned(), name.target.clone()))
                .collect::<Vec<_>>(),
            source
                .names
                .iter()
                .map(|name| (name.id.as_str().to_owned(), name.target.clone()))
                .collect::<Vec<_>>()
        );

        for (stage, report) in [("export", &exported.report), ("import", &imported.report)] {
            let named: Vec<_> = report
                .outcomes()
                .iter()
                .filter(|event| event.feature == "named_ranges")
                .collect();
            assert_eq!(named.len(), 2, "{stage}: {named:?}");
            assert!(
                named
                    .iter()
                    .all(|event| event.outcome == crate::FeatureOutcome::Exact),
                "{stage}: {named:?}"
            );
        }

        let engine = ReferenceCalcEngine;
        let mut calculation = engine
            .prepare(&imported.value, CalcLimits::default())
            .calculation
            .unwrap();
        let calculated = engine.calculate(
            &mut calculation,
            &CalculationRequest::new(
                SheetId::parse("inputs").unwrap(),
                Range::parse("B1:D1").unwrap(),
            ),
        );
        assert_eq!(
            calculated
                .cells
                .iter()
                .map(|cell| cell.value.clone())
                .collect::<Vec<_>>(),
            vec![
                CalcValue::Number(5.0),
                CalcValue::Error(CellError::Value),
                CalcValue::Number(5.0),
            ]
        );
    }

    #[test]
    fn fallback_defined_names_do_not_alias_later_names_on_reimport() {
        let source = Workbook {
            names: vec![
                Name {
                    id: NameId::parse("r").unwrap(),
                    target: NameTarget::Cell(SheetCoordinate {
                        sheet: SheetId::parse("data").unwrap(),
                        coordinate: Coordinate::parse("A1").unwrap(),
                    }),
                    origin: None,
                },
                Name {
                    id: NameId::parse("c").unwrap(),
                    target: NameTarget::Cell(SheetCoordinate {
                        sheet: SheetId::parse("data").unwrap(),
                        coordinate: Coordinate::parse("B1").unwrap(),
                    }),
                    origin: None,
                },
                Name {
                    id: NameId::parse("ms_name_2").unwrap(),
                    target: NameTarget::Cell(SheetCoordinate {
                        sheet: SheetId::parse("data").unwrap(),
                        coordinate: Coordinate::parse("C1").unwrap(),
                    }),
                    origin: None,
                },
            ],
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![vec![
                            Cell::new(Value::Number(1.0)),
                            Cell::new(Value::Number(2.0)),
                            Cell::new(Value::Number(4.0)),
                            Cell::new(Value::Formula(
                                FormulaSource::new("=r+c+ms_name_2").unwrap(),
                            )),
                        ]],
                    )
                    .unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        };

        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let workbook = package_text(&exported.value, "xl/workbook.xml");
        assert!(workbook.contains("<definedName name=\"ms_name_1\">'Data'!$A$1</definedName>"));
        assert!(workbook.contains("<definedName name=\"ms_name_3\">'Data'!$B$1</definedName>"));
        assert!(workbook.contains("<definedName name=\"ms_name_2\">'Data'!$C$1</definedName>"));
        assert!(
            package_text(&exported.value, "xl/worksheets/sheet1.xml")
                .contains("<f>ms_name_1+ms_name_3+ms_name_2</f>")
        );

        let imported = crate::import_xlsx(&exported.value, ConversionLimits::default()).unwrap();
        assert_eq!(
            imported
                .value
                .names
                .iter()
                .map(|name| name.id.as_str())
                .collect::<Vec<_>>(),
            ["ms_name_1", "ms_name_3", "ms_name_2"]
        );
        let engine = ReferenceCalcEngine;
        let mut calculation = engine
            .prepare(&imported.value, CalcLimits::default())
            .calculation
            .unwrap();
        let calculated = engine.calculate(
            &mut calculation,
            &CalculationRequest::new(SheetId::parse("data").unwrap(), Range::parse("D1").unwrap()),
        );
        assert_eq!(calculated.cells[0].value, CalcValue::Number(7.0));
    }

    #[test]
    fn fallback_defined_names_do_not_capture_unresolved_formula_names() {
        let source = Workbook {
            names: vec![Name {
                id: NameId::parse("r").unwrap(),
                target: NameTarget::Cell(SheetCoordinate {
                    sheet: SheetId::parse("data").unwrap(),
                    coordinate: Coordinate::parse("A1").unwrap(),
                }),
                origin: None,
            }],
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![vec![
                            Cell::new(Value::Number(1.0)),
                            Cell::new(Value::Formula(FormulaSource::new("=ms_name_1").unwrap())),
                        ]],
                    )
                    .unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        };

        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let workbook = package_text(&exported.value, "xl/workbook.xml");
        assert!(workbook.contains("<definedName name=\"ms_name_2\">'Data'!$A$1</definedName>"));
        assert!(!workbook.contains("<definedName name=\"ms_name_1\">"));
        assert!(
            package_text(&exported.value, "xl/worksheets/sheet1.xml").contains("<f>ms_name_1</f>")
        );

        let imported = crate::import_xlsx(&exported.value, ConversionLimits::default()).unwrap();
        let engine = ReferenceCalcEngine;
        let mut calculation = engine
            .prepare(&imported.value, CalcLimits::default())
            .calculation
            .unwrap();
        let calculated = engine.calculate(
            &mut calculation,
            &CalculationRequest::new(SheetId::parse("data").unwrap(), Range::parse("B1").unwrap()),
        );
        assert_eq!(calculated.cells[0].value, CalcValue::Error(CellError::Name));
    }

    #[test]
    fn fallback_defined_names_leave_retained_table_names_available() {
        let source = structured_table_workbook("ms_name_1", "r");
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();

        assert!(
            package_text(&exported.value, "xl/tables/table1.xml")
                .contains("name=\"ms_name_1\" displayName=\"ms_name_1\"")
        );
        assert!(
            package_text(&exported.value, "xl/workbook.xml")
                .contains("<definedName name=\"ms_name_2\">ms_name_1[Amount]</definedName>")
        );
        assert!(
            package_text(&exported.value, "xl/worksheets/sheet1.xml")
                .contains("<f>SUM(ms_name_1[Amount])</f>")
        );
    }

    #[test]
    fn fallback_table_names_do_not_capture_unresolved_formula_names() {
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Table(Table {
                        id: TableId::parse("r").unwrap(),
                        block: Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![
                                vec![Cell::new(Value::Text("Amount".to_owned()))],
                                vec![Cell::new(Value::Number(1.0))],
                            ],
                        )
                        .unwrap(),
                        origin: None,
                    }),
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("C1").unwrap(),
                            vec![vec![Cell::new(Value::Formula(
                                FormulaSource::new("=ms_table_1").unwrap(),
                            ))]],
                        )
                        .unwrap(),
                    ),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };

        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let first_table = package_text(&exported.value, "xl/tables/table1.xml");
        assert!(
            first_table.contains("name=\"ms_table_2\" displayName=\"ms_table_2\""),
            "{first_table}"
        );
        assert!(
            package_text(&exported.value, "xl/worksheets/sheet1.xml").contains("<f>ms_table_1</f>")
        );

        let imported = crate::import_xlsx(&exported.value, ConversionLimits::default()).unwrap();
        let engine = ReferenceCalcEngine;
        let mut calculation = engine
            .prepare(&imported.value, CalcLimits::default())
            .calculation
            .unwrap();
        let calculated = engine.calculate(
            &mut calculation,
            &CalculationRequest::new(SheetId::parse("data").unwrap(), Range::parse("C1").unwrap()),
        );
        assert_eq!(calculated.cells[0].value, CalcValue::Error(CellError::Name));
    }

    #[test]
    fn fallback_table_names_leave_later_retained_table_names_available() {
        let table = |id: &str, anchor: &str| Table {
            id: TableId::parse(id).unwrap(),
            block: Block::new(
                Coordinate::parse(anchor).unwrap(),
                vec![
                    vec![Cell::new(Value::Text("Amount".to_owned()))],
                    vec![Cell::new(Value::Number(1.0))],
                ],
            )
            .unwrap(),
            origin: None,
        };
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Table(table("c", "A1")),
                    SheetItem::Table(table("ms_table_1", "C1")),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };

        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let first_table = package_text(&exported.value, "xl/tables/table1.xml");
        assert!(
            first_table.contains("name=\"ms_table_2\" displayName=\"ms_table_2\""),
            "{first_table}"
        );
        assert!(
            package_text(&exported.value, "xl/tables/table2.xml")
                .contains("name=\"ms_table_1\" displayName=\"ms_table_1\"")
        );
        assert_eq!(
            exported
                .report
                .outcomes()
                .iter()
                .filter(|event| event.feature == "tables")
                .map(|event| event.outcome)
                .collect::<Vec<_>>(),
            [
                crate::FeatureOutcome::Approximated,
                crate::FeatureOutcome::Exact,
            ]
        );
    }

    #[test]
    fn overlength_defined_name_fallback_avoids_retained_names() {
        let overlength = "a".repeat(256);
        let source = Workbook {
            names: vec![
                Name {
                    id: NameId::parse(&overlength).unwrap(),
                    target: NameTarget::Cell(SheetCoordinate {
                        sheet: SheetId::parse("data").unwrap(),
                        coordinate: Coordinate::parse("A1").unwrap(),
                    }),
                    origin: None,
                },
                Name {
                    id: NameId::parse("ms_name_1").unwrap(),
                    target: NameTarget::Cell(SheetCoordinate {
                        sheet: SheetId::parse("data").unwrap(),
                        coordinate: Coordinate::parse("B1").unwrap(),
                    }),
                    origin: None,
                },
            ],
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![vec![
                            Cell::new(Value::Number(1.0)),
                            Cell::new(Value::Number(2.0)),
                        ]],
                    )
                    .unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        };

        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let workbook = package_text(&exported.value, "xl/workbook.xml");
        assert!(workbook.contains("<definedName name=\"ms_name_2\">'Data'!$A$1</definedName>"));
        assert!(workbook.contains("<definedName name=\"ms_name_1\">'Data'!$B$1</definedName>"));
    }

    #[test]
    fn table1_and_structured_targets_survive_export_and_reimport() {
        let source = structured_table_workbook("table1", "amounts");
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();

        assert!(
            exported.report.is_lossless(),
            "{:?}",
            exported.report.outcomes()
        );
        assert!(
            package_text(&exported.value, "xl/tables/table1.xml")
                .contains("name=\"table1\" displayName=\"table1\"")
        );
        assert!(
            package_text(&exported.value, "xl/workbook.xml")
                .contains("<definedName name=\"amounts\">table1[Amount]</definedName>")
        );
        assert!(
            package_text(&exported.value, "xl/worksheets/sheet1.xml")
                .contains("<f>SUM(table1[Amount])</f>")
        );

        let imported = crate::import_xlsx(&exported.value, ConversionLimits::default()).unwrap();
        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        let reimported =
            crate::import_xlsx(&reexported.value, ConversionLimits::default()).unwrap();
        let table_ids = |workbook: &Workbook| {
            workbook.sheets[0]
                .items
                .iter()
                .filter_map(|item| match item {
                    SheetItem::Table(table) => Some(table.id.to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(table_ids(&imported.value), vec!["table1"]);
        assert_eq!(table_ids(&reimported.value), vec!["table1"]);
        assert_eq!(
            imported.value.names[0].target,
            reimported.value.names[0].target
        );
    }

    #[test]
    fn table_fallback_avoids_mapped_defined_names_and_updates_structured_targets() {
        let source = structured_table_workbook("a1", "ms_table_1");
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();

        assert!(
            package_text(&exported.value, "xl/tables/table1.xml")
                .contains("name=\"ms_table_2\" displayName=\"ms_table_2\"")
        );
        assert!(
            package_text(&exported.value, "xl/workbook.xml")
                .contains("<definedName name=\"ms_table_1\">ms_table_2[Amount]</definedName>")
        );
        assert!(
            package_text(&exported.value, "xl/worksheets/sheet1.xml")
                .contains("<f>SUM(ms_table_2[Amount])</f>")
        );
        let table_outcomes: Vec<_> = exported
            .report
            .outcomes()
            .iter()
            .filter(|event| event.feature == "tables")
            .map(|event| event.outcome)
            .collect();
        assert_eq!(table_outcomes, vec![crate::FeatureOutcome::Approximated]);
    }

    #[test]
    fn export_is_byte_deterministic() {
        let first = export_xlsx(&workbook(), ConversionLimits::default()).unwrap();
        let second = export_xlsx(&workbook(), ConversionLimits::default()).unwrap();
        assert_eq!(first.value, second.value);
        assert!(first.report.is_lossless());
    }

    fn scalar_row_workbook(values: Vec<Value>) -> Workbook {
        Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![values.into_iter().map(Cell::new).collect()],
                    )
                    .unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        }
    }

    fn may_24(nanosecond: u32, offset: UtcOffset) -> Value {
        Value::DateTime(
            PrimitiveDateTime::new(
                Date::from_calendar_date(2013, Month::May, 24).unwrap(),
                Time::from_hms_nano(18, 0, 0, nanosecond).unwrap(),
            )
            .assume_offset(offset),
        )
    }

    #[test]
    fn utc_datetime_cells_use_the_offsetless_local_spelling() {
        // ECMA-376 §18.17.4 gives `t="d"` content no offset semantics, so a
        // UTC-offset value is written in that local spelling. Import completes
        // the missing offset with `Z`, so the pair round trips exactly.
        let source = scalar_row_workbook(vec![
            may_24(0, UtcOffset::UTC),
            may_24(125_000_000, UtcOffset::UTC),
            may_24(123_456_789, UtcOffset::UTC),
        ]);

        let conversion = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let sheet = package_text(&conversion.value, "xl/worksheets/sheet1.xml");
        for expected in [
            "<c r=\"A1\" t=\"d\"><v>2013-05-24T18:00:00</v></c>",
            // The fractional second keeps its minimal spelling.
            "<c r=\"B1\" t=\"d\"><v>2013-05-24T18:00:00.125</v></c>",
            "<c r=\"C1\" t=\"d\"><v>2013-05-24T18:00:00.123456789</v></c>",
        ] {
            assert!(sheet.contains(expected), "{expected}\n{sheet}");
        }
        assert!(!sheet.contains("2013-05-24T18:00:00Z"), "{sheet}");
    }

    #[test]
    fn non_utc_datetime_cells_keep_their_stored_offset() {
        // A non-UTC offset has no local spelling that preserves the instant,
        // and the offset is part of the Marksheet value, so it is written out
        // rather than shifted away.
        let source = scalar_row_workbook(vec![
            may_24(0, UtcOffset::from_hms(-4, 0, 0).unwrap()),
            may_24(0, UtcOffset::from_hms(5, 30, 0).unwrap()),
        ]);

        let conversion = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let sheet = package_text(&conversion.value, "xl/worksheets/sheet1.xml");
        for expected in [
            "<c r=\"A1\" t=\"d\"><v>2013-05-24T18:00:00-04:00</v></c>",
            "<c r=\"B1\" t=\"d\"><v>2013-05-24T18:00:00+05:30</v></c>",
        ] {
            assert!(sheet.contains(expected), "{expected}\n{sheet}");
        }
    }

    #[test]
    fn date_cells_stay_date_only() {
        // A date is never promoted to a midnight datetime: the scalar carries
        // no clock time to write.
        let source = scalar_row_workbook(vec![Value::Date(
            Date::from_calendar_date(2013, Month::May, 24).unwrap(),
        )]);

        let conversion = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let sheet = package_text(&conversion.value, "xl/worksheets/sheet1.xml");
        assert!(
            sheet.contains("<c r=\"A1\" t=\"d\"><v>2013-05-24</v></c>"),
            "{sheet}"
        );
        assert!(!sheet.contains("2013-05-24T"), "{sheet}");
    }

    #[test]
    fn datetime_cells_export_losslessly() {
        // Both spellings are exact: the offsetless one because import's
        // completion rule reads back the identical value, the offsetful one
        // because it is stored verbatim. Reporting a loss here would make
        // `--strict` refuse every workbook holding a datetime.
        let source = scalar_row_workbook(vec![
            may_24(0, UtcOffset::UTC),
            may_24(0, UtcOffset::from_hms(-4, 0, 0).unwrap()),
            Value::Date(Date::from_calendar_date(2013, Month::May, 24).unwrap()),
        ]);

        let conversion = export_xlsx(&source, ConversionLimits::default()).unwrap();
        assert_eq!(conversion.report.fidelity(), crate::Fidelity::Lossless);
        assert!(conversion.report.is_lossless());
        assert!(
            conversion.report.outcomes().iter().any(|event| {
                event.feature == "scalar_cells" && event.outcome == crate::FeatureOutcome::Exact
            }),
            "{:?}",
            conversion.report.outcomes()
        );
        assert!(
            !conversion.report.outcomes().iter().any(|event| {
                event.feature == "scalar_cells" && event.outcome != crate::FeatureOutcome::Exact
            }),
            "{:?}",
            conversion.report.outcomes()
        );
    }

    #[test]
    fn coordinate_fill_is_reported_as_an_approximation() {
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![
                                vec![Cell::new(Value::Number(2.0)), Cell::new(Value::Blank)],
                                vec![Cell::new(Value::Number(3.0)), Cell::new(Value::Blank)],
                            ],
                        )
                        .unwrap(),
                    ),
                    SheetItem::Fill(Fill {
                        target: FillTarget::Range(Range::parse("B1:B2").unwrap()),
                        formula: FormulaSource::new("=A1*2").unwrap(),
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };

        let conversion = export_xlsx(&source, ConversionLimits::default()).unwrap();
        assert!(!conversion.report.is_lossless());
        assert!(conversion.report.outcomes().iter().any(|event| {
            event.outcome == crate::FeatureOutcome::Approximated
                && event.feature == "portable_formulas"
        }));
    }

    #[test]
    fn rejects_formula_and_name_references_outside_the_xlsx_grid() {
        let mut formula_workbook = workbook();
        if let SheetItem::Block(block) = &mut formula_workbook.sheets[0].items[0] {
            block.cells[0][0].value =
                Value::Formula(FormulaSource::new("=XFE1").expect("valid portable formula"));
        }
        assert_eq!(
            export_xlsx(&formula_workbook, ConversionLimits::default())
                .unwrap_err()
                .code,
            ConvertErrorCode::UnsupportedPackage
        );

        if let SheetItem::Block(block) = &mut formula_workbook.sheets[0].items[0] {
            block.cells[0][0].value =
                Value::Formula(FormulaSource::new("=XLOOKUP(A1,A1:A2,B1:B2)").unwrap());
        }
        assert_eq!(
            export_xlsx(&formula_workbook, ConversionLimits::default())
                .unwrap_err()
                .code,
            ConvertErrorCode::UnsupportedPackage
        );

        if let SheetItem::Block(block) = &mut formula_workbook.sheets[0].items[0] {
            block.cells[0][0].value = Value::Formula(FormulaSource::new("=IF(TRUE,1)").unwrap());
        }
        let failure = export_xlsx(&formula_workbook, ConversionLimits::default())
            .expect_err("known function with evaluator-incompatible arity must be rejected");
        assert_eq!(failure.code, ConvertErrorCode::UnsupportedPackage);
        assert!(failure.message.contains("exactly 3 arguments"));

        let mut name_workbook = workbook();
        name_workbook.names.push(Name {
            id: NameId::parse("too_far").unwrap(),
            target: NameTarget::Cell(SheetCoordinate {
                sheet: SheetId::parse("data").unwrap(),
                coordinate: Coordinate::parse("XFE1").unwrap(),
            }),
            origin: None,
        });
        assert_eq!(
            export_xlsx(&name_workbook, ConversionLimits::default())
                .unwrap_err()
                .code,
            ConvertErrorCode::UnsupportedPackage
        );
    }

    #[test]
    fn unrepresentable_sheet_identity_and_extension_declaration_are_lossy() {
        let mut source = workbook();
        source.sheets[0].id = SheetId::parse("s").unwrap();
        source.sheets[0].label = "Budget".to_owned();
        source.extensions.push(ExtensionDeclaration {
            capability: ExtensionId::parse("charts@1").unwrap(),
            required: false,
            origin: None,
        });

        let conversion = export_xlsx(&source, ConversionLimits::default()).unwrap();
        assert!(!conversion.report.is_lossless());
        assert!(conversion.report.outcomes().iter().any(|event| {
            event.feature == "sheets" && event.outcome == crate::FeatureOutcome::Approximated
        }));
        assert!(conversion.report.outcomes().iter().any(|event| {
            event.feature == "extension.charts" && event.outcome == crate::FeatureOutcome::Omitted
        }));
    }

    #[test]
    fn output_limit_stops_the_zip_sink_and_carries_ms4101() {
        let limits = ConversionLimits {
            max_output_bytes: 1,
            ..ConversionLimits::default()
        };
        let failure = export_xlsx(&workbook(), limits).unwrap_err();
        assert_eq!(failure.error.code, ConvertErrorCode::OutputLimit);
        assert_eq!(failure.report.fidelity(), crate::Fidelity::Unsupported);
        assert!(
            failure
                .report
                .diagnostics()
                .iter()
                .any(|diagnostic| diagnostic.code == "MS4101")
        );
    }

    #[test]
    fn aggregate_style_only_coordinates_obey_the_cell_limit() {
        let style_id = StyleId::parse("emphasis").unwrap();
        let source = Workbook {
            styles: vec![Style {
                id: style_id.clone(),
                properties: StyleProperties {
                    bold: Some(true),
                    ..StyleProperties::default()
                },
                origin: None,
            }],
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Apply(Apply {
                        target: ApplyTarget::Range(Range::single(Coordinate::parse("A1").unwrap())),
                        styles: vec![style_id.clone()],
                        origin: None,
                    }),
                    SheetItem::Apply(Apply {
                        target: ApplyTarget::Range(Range::single(Coordinate::parse("B1").unwrap())),
                        styles: vec![style_id],
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };
        let limits = ConversionLimits {
            max_cells: 1,
            ..ConversionLimits::default()
        };
        assert_eq!(
            export_xlsx(&source, limits).unwrap_err().error.code,
            ConvertErrorCode::ResourceLimit
        );
    }

    #[test]
    fn header_only_table_data_applications_are_nonfatal_style_omissions() {
        for target in ["orders[Order Date]", "orders[#Data]"] {
            let source = format!(
                "#!marksheet 0.1\n\
                 @book locale=\"en-US\" timezone=\"UTC\" formula-profile=\"portable-a1@1\"\n\n\
                 @style date number=date align=right\n\n\
                 @sheet orders \"Orders\"\n\
                 @table orders A1 csv\n\
                 Order ID,Order Date\n\
                 @end\n\
                 @apply {target} date\n"
            );
            let conversion = export_xlsx(&parsed_workbook(&source), ConversionLimits::default())
                .unwrap_or_else(|failure| panic!("{target}: {failure:?}"));

            assert_eq!(conversion.report.fidelity(), crate::Fidelity::Lossy);
            let style_outcomes = conversion
                .report
                .outcomes()
                .iter()
                .filter(|event| event.feature == "core_styles")
                .collect::<Vec<_>>();
            assert_eq!(style_outcomes.len(), 1, "{target}: {style_outcomes:?}");
            assert_eq!(
                style_outcomes[0].outcome,
                crate::FeatureOutcome::Omitted,
                "{target}: {style_outcomes:?}"
            );
            assert!(
                matches!(
                    style_outcomes[0].locations.as_slice(),
                    [crate::ConversionLocation::Source { source }] if source.starts_with("bytes:")
                ),
                "{target}: {style_outcomes:?}"
            );
            let style_diagnostics = conversion
                .report
                .diagnostics()
                .iter()
                .filter(|diagnostic| diagnostic.code == "MS4102")
                .collect::<Vec<_>>();
            assert_eq!(
                style_diagnostics.len(),
                1,
                "{target}: {style_diagnostics:?}"
            );
            assert_eq!(
                style_diagnostics[0].locations, style_outcomes[0].locations,
                "{target}: {style_diagnostics:?}"
            );

            let table = package_text(&conversion.value, "xl/tables/table1.xml");
            assert!(table.contains("ref=\"A1:B1\""), "{target}: {table}");
            let worksheet = package_text(&conversion.value, "xl/worksheets/sheet1.xml");
            assert!(!worksheet.contains("r=\"A2\""), "{target}: {worksheet}");
            assert!(!worksheet.contains("r=\"B2\""), "{target}: {worksheet}");
            crate::import_xlsx(&conversion.value, ConversionLimits::default())
                .unwrap_or_else(|failure| panic!("{target}: {failure:?}"));
        }
    }

    #[test]
    fn header_only_table_data_applications_obey_the_style_work_limit() {
        let source = parsed_workbook(
            "#!marksheet 0.1\n\
             @style date number=date\n\n\
             @sheet orders \"Orders\"\n\
             @table orders A1 csv\n\
             Order ID,Order Date\n\
             @end\n\
             @apply orders[#Data] date\n\
             @apply orders[#Data] date\n\
             @apply orders[Order Date] date\n",
        );
        let limits = ConversionLimits {
            max_cells: 2,
            ..ConversionLimits::default()
        };

        let failure = export_xlsx(&source, limits)
            .expect_err("empty style applications must consume bounded projection work");
        assert_eq!(failure.error.code, ConvertErrorCode::ResourceLimit);
        assert!(failure.error.message.contains("style application work"));
    }

    #[test]
    fn header_only_table_header_application_is_still_projected_exactly() {
        let source = parsed_workbook(
            "#!marksheet 0.1\n\
             @style header bold=true\n\n\
             @sheet orders \"Orders\"\n\
             @table orders A1 csv\n\
             Order ID,Order Date\n\
             @end\n\
             @apply orders[#Headers] header\n",
        );
        let conversion = export_xlsx(&source, ConversionLimits::default()).unwrap();

        assert!(conversion.report.is_lossless());
        assert!(conversion.report.outcomes().iter().any(|event| {
            event.feature == "core_styles" && event.outcome == crate::FeatureOutcome::Exact
        }));
        let worksheet = package_text(&conversion.value, "xl/worksheets/sheet1.xml");
        assert!(worksheet.contains("<c r=\"A1\" s=\"1\""), "{worksheet}");
        assert!(worksheet.contains("<c r=\"B1\" s=\"1\""), "{worksheet}");
    }

    #[test]
    fn header_only_table_unknown_column_remains_invalid() {
        let mut source = parsed_workbook(
            "#!marksheet 0.1\n\
             @style date number=date\n\n\
             @sheet orders \"Orders\"\n\
             @table orders A1 csv\n\
             Order ID,Order Date\n\
             @end\n\
             @apply orders[Order Date] date\n",
        );
        let SheetItem::Apply(apply) = source.sheets[0].items.last_mut().unwrap() else {
            panic!("fixture ends with an apply directive");
        };
        apply.target = ApplyTarget::Table {
            table: TableId::parse("orders").unwrap(),
            region: TableRegion::Column {
                header: "Missing".to_owned(),
            },
        };

        let failure = export_xlsx(&source, ConversionLimits::default())
            .expect_err("a missing header is not an empty valid data column");
        assert_eq!(failure.error.code, ConvertErrorCode::InvalidWorkbook);
        assert!(failure.error.message.contains("unknown"));
    }

    #[test]
    fn header_only_table_empty_target_still_requires_a_declared_style() {
        let mut source = parsed_workbook(
            "#!marksheet 0.1\n\
             @style date number=date\n\n\
             @sheet orders \"Orders\"\n\
             @table orders A1 csv\n\
             Order ID,Order Date\n\
             @end\n\
             @apply orders[Order Date] date\n",
        );
        source.styles.clear();

        let failure = export_xlsx(&source, ConversionLimits::default())
            .expect_err("an empty target must not bypass style-reference validation");
        assert_eq!(failure.error.code, ConvertErrorCode::InvalidWorkbook);
        assert!(failure.error.message.contains("unresolved style date"));
    }

    #[test]
    fn row_geometry_expansion_is_bounded_across_sheets_before_xml_allocation() {
        let source = Workbook {
            sheets: vec![
                Sheet {
                    id: SheetId::parse("first").unwrap(),
                    label: "First".to_owned(),
                    items: vec![SheetItem::RowGeometry(RowGeometry {
                        rows: RowRange::new(1, 2).unwrap(),
                        height: 18.0,
                        origin: None,
                    })],
                    origin: None,
                },
                Sheet {
                    id: SheetId::parse("second").unwrap(),
                    label: "Second".to_owned(),
                    items: vec![SheetItem::RowGeometry(RowGeometry {
                        rows: RowRange::new(1, 2).unwrap(),
                        height: 18.0,
                        origin: None,
                    })],
                    origin: None,
                },
            ],
            ..Workbook::default()
        };
        let limits = ConversionLimits {
            max_cells: 2,
            ..ConversionLimits::default()
        };

        let failure = export_xlsx(&source, limits)
            .expect_err("two independently valid geometry ranges must share one work budget");
        assert_eq!(failure.error.code, ConvertErrorCode::ResourceLimit);
        assert!(failure.error.message.contains("aggregate row geometry"));
    }

    #[test]
    fn row_geometry_respects_low_output_construction_budget() {
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![SheetItem::RowGeometry(RowGeometry {
                    rows: RowRange::new(1, 2).unwrap(),
                    height: 18.0,
                    origin: None,
                })],
                origin: None,
            }],
            ..Workbook::default()
        };
        let limits = ConversionLimits {
            max_output_bytes: 64,
            ..ConversionLimits::default()
        };

        let failure = export_xlsx(&source, limits).expect_err(
            "geometry must be rejected before building an oversized worksheet XML part",
        );
        assert_eq!(failure.error.code, ConvertErrorCode::ResourceLimit);
        assert!(failure.error.message.contains("row geometry expansion"));
    }

    #[test]
    fn table_limit_is_workbook_global() {
        let table = |sheet: &str, table: &str| Sheet {
            id: SheetId::parse(sheet).unwrap(),
            label: sheet.to_owned(),
            items: vec![SheetItem::Table(Table {
                id: TableId::parse(table).unwrap(),
                block: Block::new(
                    Coordinate::parse("A1").unwrap(),
                    vec![vec![Cell::new(Value::Text("header".to_owned()))]],
                )
                .unwrap(),
                origin: None,
            })],
            origin: None,
        };
        let source = Workbook {
            sheets: vec![table("first", "one"), table("second", "two")],
            ..Workbook::default()
        };
        let limits = ConversionLimits {
            max_tables: 1,
            ..ConversionLimits::default()
        };

        let failure = export_xlsx(&source, limits)
            .expect_err("table limits apply to the whole workbook, not each sheet");
        assert_eq!(failure.error.code, ConvertErrorCode::ResourceLimit);
        assert!(failure.error.message.contains("workbook table count"));
    }

    #[test]
    fn characters_xml_cannot_represent_are_reported_rather_than_written() {
        let mut label_workbook = workbook();
        label_workbook.sheets[0].label = "Bell\u{7}Label".to_owned();
        let conversion = export_xlsx(&label_workbook, ConversionLimits::default())
            .expect("an unrepresentable label is sanitized, not silently emitted");
        assert!(conversion.report.outcomes().iter().any(|event| {
            event.outcome == crate::FeatureOutcome::Approximated
                && event.feature == "sheets"
                && event
                    .detail
                    .as_ref()
                    .is_some_and(|detail| detail.contains("was exported as"))
        }));
        let imported = crate::import_xlsx(&conversion.value, ConversionLimits::default())
            .expect("the sanitized package is still well-formed XML");
        assert!(!imported.value.sheets[0].label.contains('\u{7}'));

        let mut text_workbook = workbook();
        if let SheetItem::Block(block) = &mut text_workbook.sheets[0].items[0] {
            block.cells[0][0].value = Value::Text("Bell\u{7}Text".to_owned());
        }
        let failure = export_xlsx(&text_workbook, ConversionLimits::default())
            .expect_err("XML has no spelling for a C0 control other than tab, LF, and CR");
        assert_eq!(failure.error.code, ConvertErrorCode::UnsupportedPackage);
        assert!(failure.error.message.contains("control character"));
    }

    #[test]
    fn unicode_case_colliding_sheet_labels_remain_importable_and_calculable() {
        let source = Workbook {
            sheets: vec![
                Sheet {
                    id: SheetId::parse("upper").unwrap(),
                    label: "Ä".to_owned(),
                    items: vec![SheetItem::Block(
                        Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![vec![Cell::new(Value::Number(2.0))]],
                        )
                        .unwrap(),
                    )],
                    origin: None,
                },
                Sheet {
                    id: SheetId::parse("lower").unwrap(),
                    label: "ä".to_owned(),
                    items: vec![SheetItem::Block(
                        Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![vec![Cell::new(Value::Number(3.0))]],
                        )
                        .unwrap(),
                    )],
                    origin: None,
                },
                Sheet {
                    id: SheetId::parse("summary").unwrap(),
                    label: "Summary".to_owned(),
                    items: vec![SheetItem::Block(
                        Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![vec![Cell::new(Value::Formula(
                                FormulaSource::new("=upper!A1+lower!A1").unwrap(),
                            ))]],
                        )
                        .unwrap(),
                    )],
                    origin: None,
                },
            ],
            ..Workbook::default()
        };

        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let workbook_xml = package_text(&exported.value, "xl/workbook.xml");
        assert!(workbook_xml.contains("name=\"Ä\""), "{workbook_xml}");
        assert!(workbook_xml.contains("name=\"ä_2\""), "{workbook_xml}");

        let imported = crate::import_xlsx(&exported.value, ConversionLimits::default())
            .expect("Unicode case-colliding labels must export to distinct XLSX labels");
        assert_eq!(
            imported
                .value
                .sheets
                .iter()
                .map(|sheet| sheet.label.as_str())
                .collect::<Vec<_>>(),
            ["Ä", "ä_2", "Summary"]
        );

        let summary = imported
            .value
            .sheets
            .iter()
            .find(|sheet| sheet.label == "Summary")
            .expect("summary sheet survives the round trip");
        let engine = ReferenceCalcEngine;
        let mut calculation = engine
            .prepare(&imported.value, CalcLimits::default())
            .calculation
            .expect("round-tripped cross-sheet references must prepare");
        let calculated = engine.calculate(
            &mut calculation,
            &CalculationRequest::new(summary.id.clone(), Range::parse("A1").unwrap()),
        );
        assert_eq!(calculated.cells[0].value, CalcValue::Number(5.0));
    }

    #[test]
    fn edge_space_table_headers_are_rejected_only_when_structured_referenced() {
        for header in [" leading", "trailing "] {
            let table = TableId::parse("sales").unwrap();
            let workbook = Workbook {
                sheets: vec![Sheet {
                    id: SheetId::parse("data").unwrap(),
                    label: "Data".to_owned(),
                    items: vec![SheetItem::Table(Table {
                        id: table.clone(),
                        block: Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![vec![Cell::new(Value::Text(header.to_owned()))]],
                        )
                        .unwrap(),
                        origin: None,
                    })],
                    origin: None,
                }],
                ..Workbook::default()
            };
            let exported = export_xlsx(&workbook, ConversionLimits::default()).unwrap();
            assert!(exported.report.is_lossless(), "{header:?}");
            assert!(
                crate::import_xlsx(&exported.value, ConversionLimits::default()).is_ok(),
                "{header:?}"
            );

            let mut formula_workbook = workbook.clone();
            formula_workbook.sheets[0].items.push(SheetItem::Block(
                Block::new(
                    Coordinate::parse("C1").unwrap(),
                    vec![vec![Cell::new(Value::Formula(
                        FormulaSource::new(format!("=sales[{header}]")).unwrap(),
                    ))]],
                )
                .unwrap(),
            ));
            let error = export_xlsx(&formula_workbook, ConversionLimits::default()).unwrap_err();
            assert_eq!(
                error.error.code,
                ConvertErrorCode::InvalidWorkbook,
                "{header:?}"
            );
            assert!(
                error.error.message.contains("structured reference"),
                "{header:?}: {error:?}"
            );

            let mut name_workbook = workbook;
            name_workbook.names.push(Name {
                id: NameId::parse("selected").unwrap(),
                target: NameTarget::TableColumn {
                    table,
                    header: header.to_owned(),
                },
                origin: None,
            });
            let error = export_xlsx(&name_workbook, ConversionLimits::default()).unwrap_err();
            assert_eq!(
                error.error.code,
                ConvertErrorCode::InvalidWorkbook,
                "{header:?}"
            );
            assert!(
                error.error.message.contains("structured reference"),
                "{header:?}: {error:?}"
            );
        }

        // Marksheet projection already rejects an empty table header before
        // XLSX emission; the codec separately guards that same invariant.
        let empty = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Table(Table {
                    id: TableId::parse("sales").unwrap(),
                    block: Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![vec![Cell::new(Value::Text(String::new()))]],
                    )
                    .unwrap(),
                    origin: None,
                })],
                origin: None,
            }],
            ..Workbook::default()
        };
        assert_eq!(
            export_xlsx(&empty, ConversionLimits::default())
                .unwrap_err()
                .error
                .code,
            ConvertErrorCode::InvalidWorkbook
        );
    }

    #[test]
    fn structured_selector_encoding_obeys_the_post_translation_formula_limit() {
        let formula = "=SUM(sales[#Items],sales[#Items])";
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Table(Table {
                        id: TableId::parse("sales").unwrap(),
                        block: Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![
                                vec![Cell::new(Value::Text("#Items".to_owned()))],
                                vec![Cell::new(Value::Number(1.0))],
                            ],
                        )
                        .unwrap(),
                        origin: None,
                    }),
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("C1").unwrap(),
                            vec![vec![Cell::new(Value::Formula(
                                FormulaSource::new(formula).unwrap(),
                            ))]],
                        )
                        .unwrap(),
                    ),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };
        let error = export_xlsx(
            &source,
            ConversionLimits {
                max_string_bytes: formula.len(),
                ..ConversionLimits::default()
            },
        )
        .unwrap_err();
        assert_eq!(error.error.code, ConvertErrorCode::ResourceLimit);
        assert!(error.error.message.contains("translated formula"));
    }

    #[test]
    fn structured_name_target_encoding_obeys_the_string_limit() {
        let table = TableId::parse("sales").unwrap();
        let source = Workbook {
            names: vec![Name {
                id: NameId::parse("items").unwrap(),
                target: NameTarget::TableColumn {
                    table: table.clone(),
                    header: "#Items".to_owned(),
                },
                origin: None,
            }],
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Table(Table {
                    id: table,
                    block: Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![
                            vec![Cell::new(Value::Text("#Items".to_owned()))],
                            vec![Cell::new(Value::Number(1.0))],
                        ],
                    )
                    .unwrap(),
                    origin: None,
                })],
                origin: None,
            }],
            ..Workbook::default()
        };
        let error = export_xlsx(
            &source,
            ConversionLimits {
                max_string_bytes: 13,
                ..ConversionLimits::default()
            },
        )
        .unwrap_err();
        assert_eq!(error.error.code, ConvertErrorCode::ResourceLimit);
        assert!(error.error.message.contains("defined-name target"));
    }
}
