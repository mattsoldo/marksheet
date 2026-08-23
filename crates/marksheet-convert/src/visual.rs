use marksheet_calc::{
    PreparedWorkbook,
    prepare::{PrepareLimits, PreparedSheet},
};
use marksheet_model::{
    Block, Coordinate, Footprint, Range, SheetId, SheetItem, Value, Workbook, WorkbookSettings,
};

use crate::{
    Conversion, ConversionEvent, ConversionFailure, ConversionFeature, ConversionLimits,
    ConversionLocation, ConversionReport, ConversionResult, ConvertError, ConvertErrorCode,
    FormatDescriptor,
    csv::{
        CsvExportSelection, range_has_selected_cell, scalar_spelling, selected_value,
        validate_csv_export_formula,
    },
};

/// A finite rectangle selected for export to an implicit tabular source form.
pub type GridExportSelection = CsvExportSelection;

/// Exports one selected rectangle as canonical aligned-grid Marksheet source.
///
/// The result always uses compact `cell │ cell` rows, LF line endings, and
/// a terminal LF. A selection needs at least two columns so the source carries
/// the aligned-grid signature.
///
/// # Errors
///
/// Returns an error for an unresolved or one-column selection, invalid source
/// workbook, unsupported formula profile, or configured resource limit.
pub fn export_aligned_grid(
    workbook: &Workbook,
    selection: &GridExportSelection,
    limits: ConversionLimits,
) -> ConversionResult<Vec<u8>> {
    export_aligned_grid_inner(workbook, selection, limits).map_err(|error| {
        let feature = match error.code {
            ConvertErrorCode::InvalidSelection => "tabular_selection",
            ConvertErrorCode::UnsupportedPackage => "aligned_grid_target_profile",
            ConvertErrorCode::ResourceLimit | ConvertErrorCode::OutputLimit => "resource_limit",
            _ => "source_workbook",
        };
        ConversionFailure::new(
            error,
            FormatDescriptor::marksheet_ir(),
            FormatDescriptor::aligned_grid(),
            feature,
        )
    })
}

#[allow(clippy::too_many_lines)] // Selection, encoding, and fidelity are one atomic traversal.
fn export_aligned_grid_inner(
    workbook: &Workbook,
    selection: &GridExportSelection,
    limits: ConversionLimits,
) -> Result<Conversion<Vec<u8>>, ConvertError> {
    let prepared = prepare(workbook, limits)?;
    let (sheet, range, table_selection) = resolve_selection(&prepared, selection)?;
    let width = range
        .width()
        .map_err(|error| invalid_selection(error.to_string()))?;
    let height = range
        .height()
        .map_err(|error| invalid_selection(error.to_string()))?;
    if width < 2 {
        return Err(unsupported(
            "aligned-grid export requires a selection with at least two columns",
        )
        .at(selection_location(selection, &sheet.id, range)));
    }
    check_area(width, height, limits)?;
    if matches!(selection, GridExportSelection::Range { .. })
        && !range_has_selected_cell(sheet, range)
    {
        return Err(invalid_selection(format!(
            "selected range {range} contains no authored or fill-derived cell"
        )));
    }

    let location = selection_location(selection, &sheet.id, range);
    let mut report = ConversionReport::new(
        FormatDescriptor::marksheet_ir(),
        FormatDescriptor::aligned_grid(),
    );
    report.exact_event(
        ConversionEvent::new(
            if table_selection {
                "selected_table"
            } else {
                "selected_range"
            },
            "the explicitly selected rectangle was exported",
        )
        .at(location.clone()),
    );

    let mut output = Vec::new();
    let mut formula_count = 0_u64;
    let mut materialized_fill = false;
    for row in range.start.row..=range.end.row {
        for column in range.start.column..=range.end.column {
            if column != range.start.column {
                push_bounded(&mut output, " │ ".as_bytes(), limits)?;
            }
            let coordinate = Coordinate { column, row };
            materialized_fill |= sheet.virtual_cell(coordinate).is_some();
            let value = selected_value(sheet, coordinate, limits)?.unwrap_or(Value::Blank);
            if let Value::Formula(formula) = &value {
                formula_count = formula_count
                    .checked_add(1)
                    .ok_or_else(|| resource("formula count overflow"))?;
                if formula_count > limits.max_formulas {
                    return Err(resource("formula count exceeds the configured limit"));
                }
                if workbook.settings.formula_profile != "portable-a1@1" {
                    return Err(unsupported(format!(
                        "formula-bearing aligned-grid export does not support source profile {:?}",
                        workbook.settings.formula_profile
                    ))
                    .at(ConversionLocation::cell(sheet.id.clone(), coordinate)));
                }
                validate_csv_export_formula(formula.as_str(), &sheet.id, coordinate, limits)?;
            }
            let spelling = scalar_spelling(&value)?;
            if spelling.len() > limits.max_string_bytes {
                return Err(resource(
                    "decoded cell spelling exceeds the configured string limit",
                ));
            }
            let first_row = row == range.start.row;
            let first_cell = first_row && column == range.start.column;
            let encoded = encode_aligned(&spelling, first_row, first_cell)?;
            push_bounded(&mut output, encoded.as_bytes(), limits)?;
        }
        push_bounded(&mut output, b"\n", limits)?;
    }

    report.exact_event(
        ConversionEvent::new(
            ConversionFeature::Cell,
            "selected scalar values were preserved in aligned-grid transport",
        )
        .at(location.clone()),
    );
    if formula_count != 0 {
        report.exact_event(
            ConversionEvent::new(
                ConversionFeature::Formula,
                format!("{formula_count} portable formula spellings were preserved"),
            )
            .at(location.clone()),
        );
    }
    if materialized_fill {
        report.approximate(
            ConversionEvent::new(
                "fill_materialization",
                "fill-derived formulas were materialized as individual cells",
            )
            .at(location.clone()),
        );
    }
    if !is_equivalent_implicit_grid(workbook, selection, range) {
        report.omit(
            ConversionEvent::new(
                "workbook_features_outside_selection",
                "the implicit grid retains selected scalar cells but omits workbook structure, presentation, identity, or content outside the selection",
            )
            .at(location),
        );
    }
    Ok(Conversion {
        value: output,
        report: report.finish(),
    })
}

fn prepare(
    workbook: &Workbook,
    limits: ConversionLimits,
) -> Result<PreparedWorkbook, ConvertError> {
    if workbook.sheets.len() > limits.max_sheets {
        return Err(resource("sheet count exceeds the configured limit"));
    }
    PreparedWorkbook::build(
        workbook,
        PrepareLimits {
            max_range_cells: limits.max_cells,
            max_virtual_cells: limits.max_cells,
        },
    )
    .map_err(|error| invalid_workbook(format!("workbook cannot be projected: {error}")))
}

fn resolve_selection<'a>(
    prepared: &'a PreparedWorkbook,
    selection: &GridExportSelection,
) -> Result<(&'a PreparedSheet, Range, bool), ConvertError> {
    match selection {
        GridExportSelection::Range { sheet, range } => Ok((
            prepared
                .sheet(sheet)
                .ok_or_else(|| invalid_selection(format!("unknown sheet {sheet}")))?,
            *range,
            false,
        )),
        GridExportSelection::Table { table } => {
            let index = prepared
                .table(table)
                .ok_or_else(|| invalid_selection(format!("unknown table {table}")))?;
            let owner = prepared
                .sheet(&index.sheet)
                .ok_or_else(|| invalid_workbook("prepared table has no owning sheet".to_owned()))?;
            Ok((owner, index.footprint, true))
        }
    }
}

fn check_area(width: u64, height: u64, limits: ConversionLimits) -> Result<(), ConvertError> {
    let area = width
        .checked_mul(height)
        .ok_or_else(|| resource("grid selection area overflows u64"))?;
    if area > limits.max_cells {
        return Err(resource("grid selection exceeds the configured cell limit"));
    }
    Ok(())
}

fn selection_location(
    selection: &GridExportSelection,
    sheet: &SheetId,
    range: Range,
) -> ConversionLocation {
    match selection {
        GridExportSelection::Range { .. } => ConversionLocation::range(sheet.clone(), range),
        GridExportSelection::Table { table } => {
            ConversionLocation::table_on_sheet(sheet.clone(), table.clone())
        }
    }
}

fn encode_aligned(
    spelling: &str,
    protect_first_row: bool,
    protect_first_cell: bool,
) -> Result<String, ConvertError> {
    let edge_hws = spelling
        .as_bytes()
        .first()
        .is_some_and(|byte| matches!(byte, b' ' | b'\t'))
        || spelling
            .as_bytes()
            .last()
            .is_some_and(|byte| matches!(byte, b' ' | b'\t'));
    let quote = edge_hws
        || spelling.starts_with('"')
        || spelling.chars().any(char::is_control)
        || spelling.contains('│')
        || (protect_first_row && spelling.contains(','))
        || (protect_first_cell
            && (spelling.starts_with("#!marksheet") || spelling.starts_with('\u{feff}')));
    if quote {
        serde_json::to_string(spelling).map_err(|error| {
            ConvertError::new(
                ConvertErrorCode::Internal,
                format!("aligned-grid cell cannot be JSON encoded: {error}"),
            )
        })
    } else {
        Ok(spelling.to_owned())
    }
}

fn is_equivalent_implicit_grid(
    workbook: &Workbook,
    selection: &GridExportSelection,
    range: Range,
) -> bool {
    if !matches!(selection, GridExportSelection::Range { .. })
        || workbook.settings != WorkbookSettings::default()
        || !workbook.styles.is_empty()
        || !workbook.names.is_empty()
        || !workbook.extensions.is_empty()
        || !workbook.extension_instances.is_empty()
        || workbook.sheets.len() != 1
        || range.start != Coordinate::parse("A1").expect("A1 is valid")
    {
        return false;
    }
    let sheet = &workbook.sheets[0];
    if sheet.id.as_str() != "sheet1" || sheet.label != "Sheet 1" || sheet.items.len() != 1 {
        return false;
    }
    let SheetItem::Block(block) = &sheet.items[0] else {
        return false;
    };
    block_matches_range(block, range)
}

fn block_matches_range(block: &Block, range: Range) -> bool {
    block
        .footprint()
        .and_then(Footprint::range)
        .is_ok_and(|footprint| footprint == range)
}

fn push_bounded(
    output: &mut Vec<u8>,
    bytes: &[u8],
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    let next = output
        .len()
        .checked_add(bytes.len())
        .ok_or_else(|| output_limit("visual grid output size overflow"))?;
    if u64::try_from(next).unwrap_or(u64::MAX) > limits.max_output_bytes {
        return Err(output_limit(
            "visual grid output exceeds the configured limit",
        ));
    }
    output.extend_from_slice(bytes);
    Ok(())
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

fn output_limit(message: impl Into<String>) -> ConvertError {
    ConvertError::new(ConvertErrorCode::OutputLimit, message)
}

#[cfg(test)]
mod tests {
    use marksheet_model::{Cell, FormulaSource, Sheet};

    use super::*;

    fn workbook(rows: Vec<Vec<Value>>) -> Workbook {
        Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("sheet1").unwrap(),
                label: "Sheet 1".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        Coordinate::parse("A1").unwrap(),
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

    fn selection(range: &str) -> GridExportSelection {
        GridExportSelection::Range {
            sheet: SheetId::parse("sheet1").unwrap(),
            range: Range::parse(range).unwrap(),
        }
    }

    #[test]
    fn aligned_grid_quotes_every_source_form_collision() {
        let source = workbook(vec![
            vec![
                Value::Text("#!marksheet note".to_owned()),
                Value::Text("Last, First".to_owned()),
                Value::Formula(FormulaSource::new("=SUM(A2,B2)").unwrap()),
            ],
            vec![
                Value::Text(" edge ".to_owned()),
                Value::Text("A │ B".to_owned()),
                Value::Text("line\r\nnext".to_owned()),
            ],
        ]);
        let converted =
            export_aligned_grid(&source, &selection("A1:C2"), ConversionLimits::default()).unwrap();
        assert_eq!(converted.report.fidelity(), crate::Fidelity::Lossless);
        assert_eq!(
            String::from_utf8(converted.value).unwrap(),
            "\"#!marksheet note\" │ \"Last, First\" │ \"=SUM(A2,B2)\"\n\" edge \" │ \"A │ B\" │ \"line\\r\\nnext\"\n"
        );
    }

    #[test]
    fn aligned_grid_rejects_one_column_and_honors_output_limit() {
        let source = workbook(vec![vec![Value::Text("A".to_owned())]]);
        let error = export_aligned_grid(&source, &selection("A1"), ConversionLimits::default())
            .unwrap_err();
        assert_eq!(error.report.diagnostics()[0].code, "MS4105");

        let source = workbook(vec![vec![
            Value::Text("A".to_owned()),
            Value::Text("B".to_owned()),
        ]]);
        let error = export_aligned_grid(
            &source,
            &selection("A1:B1"),
            ConversionLimits {
                max_output_bytes: 5,
                ..ConversionLimits::default()
            },
        )
        .unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::OutputLimit);
    }
}
