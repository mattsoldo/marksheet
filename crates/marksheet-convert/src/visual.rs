use marksheet_calc::{
    PreparedWorkbook,
    prepare::{PrepareError, PrepareLimits, PreparedSheet},
};
use marksheet_model::{
    Block, Coordinate, Footprint, Range, SheetId, SheetItem, Value, Workbook, WorkbookSettings,
};

use crate::{
    Conversion, ConversionEvent, ConversionFailure, ConversionFeature, ConversionLimits,
    ConversionLocation, ConversionReport, ConversionResult, ConvertError, ConvertErrorCode,
    FormatDescriptor, FormulaDisposition, FormulaEvent,
    csv::{CsvExportSelection, project_selected_cell, scalar_spelling},
};

/// A finite rectangle selected for export to an implicit tabular source form.
pub type GridExportSelection = CsvExportSelection;

#[derive(Clone, Copy)]
enum VisualTarget {
    AlignedGrid,
    MarkdownTable,
}

impl VisualTarget {
    fn descriptor(self) -> FormatDescriptor {
        match self {
            Self::AlignedGrid => FormatDescriptor::aligned_grid(),
            Self::MarkdownTable => FormatDescriptor::markdown_table(),
        }
    }

    const fn feature(self) -> &'static str {
        match self {
            Self::AlignedGrid => "aligned_grid_target_profile",
            Self::MarkdownTable => "markdown_table_target_profile",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::AlignedGrid => "aligned-grid",
            Self::MarkdownTable => "Markdown-table",
        }
    }
}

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
    export_visual_grid(workbook, selection, limits, VisualTarget::AlignedGrid)
}

/// Exports one selected rectangle as canonical Markdown-table Marksheet source.
///
/// The first selected row is the Markdown header and remains ordinary workbook
/// data. The generated delimiter row uses no alignment metadata.
///
/// # Errors
///
/// Returns an error when the selection is narrower than two columns or a cell
/// cannot be represented without changing its Marksheet scalar spelling.
pub fn export_markdown_table(
    workbook: &Workbook,
    selection: &GridExportSelection,
    limits: ConversionLimits,
) -> ConversionResult<Vec<u8>> {
    export_visual_grid(workbook, selection, limits, VisualTarget::MarkdownTable)
}

fn export_visual_grid(
    workbook: &Workbook,
    selection: &GridExportSelection,
    limits: ConversionLimits,
    target: VisualTarget,
) -> ConversionResult<Vec<u8>> {
    export_visual_grid_inner(workbook, selection, limits, target).map_err(|error| {
        let feature = match error.code {
            ConvertErrorCode::InvalidSelection => "tabular_selection",
            ConvertErrorCode::UnsupportedPackage => target.feature(),
            ConvertErrorCode::ResourceLimit | ConvertErrorCode::OutputLimit => "resource_limit",
            _ => "source_workbook",
        };
        ConversionFailure::new(
            error,
            FormatDescriptor::marksheet_ir(),
            target.descriptor(),
            feature,
        )
    })
}

#[allow(clippy::too_many_lines)] // Selection, encoding, and fidelity are one atomic traversal.
fn export_visual_grid_inner(
    workbook: &Workbook,
    selection: &GridExportSelection,
    limits: ConversionLimits,
    target: VisualTarget,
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
        return Err(unsupported(format!(
            "{} export requires a selection with at least two columns",
            target.label()
        ))
        .at(selection_location(selection, &sheet.id, range)));
    }
    check_area(width, height, limits)?;
    let location = selection_location(selection, &sheet.id, range);
    let mut report = ConversionReport::new(FormatDescriptor::marksheet_ir(), target.descriptor());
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
    let mut formula_events = Vec::new();
    let mut materialized_fill_count = 0_u64;
    let mut hole_count = 0_u64;
    for row in range.start.row..=range.end.row {
        if matches!(target, VisualTarget::MarkdownTable) {
            push_bounded(&mut output, b"|", limits)?;
        }
        for column in range.start.column..=range.end.column {
            if matches!(target, VisualTarget::AlignedGrid) && column != range.start.column {
                push_bounded(&mut output, " │ ".as_bytes(), limits)?;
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
            if projected.value.is_none() {
                hole_count = hole_count
                    .checked_add(1)
                    .ok_or_else(|| resource("selected hole count overflow"))?;
            }
            if projected.materialized_fill {
                materialized_fill_count = materialized_fill_count
                    .checked_add(1)
                    .ok_or_else(|| resource("materialized fill count overflow"))?;
            }
            let value = projected.value.unwrap_or(Value::Blank);
            check_decoded_string_limit(&value, limits)?;
            if let Value::Formula(formula) = &value {
                let disposition = projected
                    .formula_disposition
                    .expect("formula projections carry a disposition");
                if disposition == FormulaDisposition::Replaced {
                    return Err(invalid_workbook(
                        "selected projection cannot replace a portable formula",
                    ));
                }
                formula_events.push(FormulaEvent {
                    disposition,
                    source: (!projected.materialized_fill).then_some(
                        projected
                            .source_formula
                            .expect("formula projections retain source spelling"),
                    ),
                    destination: Some(formula.as_str().to_owned()),
                    locations: vec![ConversionLocation::cell(sheet.id.clone(), coordinate)],
                });
            }
            let spelling = scalar_spelling(&value)?;
            let first_row = row == range.start.row;
            let first_cell = first_row && column == range.start.column;
            let encoded = match target {
                VisualTarget::AlignedGrid => encode_aligned(&spelling, first_row, first_cell)?,
                VisualTarget::MarkdownTable => {
                    encode_markdown(&spelling, first_row).map_err(|error| {
                        error.at(ConversionLocation::cell(sheet.id.clone(), coordinate))
                    })?
                }
            };
            push_bounded(&mut output, encoded.as_bytes(), limits)?;
            if matches!(target, VisualTarget::MarkdownTable) {
                push_bounded(&mut output, b"|", limits)?;
            }
        }
        push_bounded(&mut output, b"\n", limits)?;
        if matches!(target, VisualTarget::MarkdownTable) && row == range.start.row {
            push_markdown_delimiter(&mut output, width, limits)?;
        }
    }

    report.exact_event(
        ConversionEvent::new(
            ConversionFeature::Cell,
            format!(
                "selected scalar values were preserved in {} transport",
                target.label()
            ),
        )
        .at(location.clone()),
    );
    for event in formula_events {
        report.formula(event);
    }
    if materialized_fill_count != 0 {
        report.approximate(
            ConversionEvent::new(
                "fill_materialization",
                format!(
                    "{materialized_fill_count} fill-derived formulas were materialized as individual cells"
                ),
            )
            .at(location.clone()),
        );
    }
    if hole_count != 0 {
        report.approximate(
            ConversionEvent::new(
                "hole_materialization",
                format!("{hole_count} absent selected cells were materialized as authored blanks"),
            )
            .at(location.clone()),
        );
    }
    if selection_is_relocated(&sheet.id, range) {
        report.approximate(
            ConversionEvent::new(
                "selection_relocation",
                format!(
                    "selected rectangle {range} on sheet {} was relocated to the implicit sheet1 A1 grid",
                    sheet.id
                ),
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

fn selection_is_relocated(sheet: &SheetId, range: Range) -> bool {
    sheet.as_str() != "sheet1" || range.start != Coordinate::parse("A1").expect("A1 is valid")
}

fn prepare(
    workbook: &Workbook,
    limits: ConversionLimits,
) -> Result<PreparedWorkbook, ConvertError> {
    if workbook.sheets.len() > limits.max_sheets {
        return Err(resource("sheet count exceeds the configured limit"));
    }
    preflight_workbook_strings(workbook, limits)?;
    PreparedWorkbook::build(
        workbook,
        PrepareLimits {
            max_range_cells: limits.max_cells,
            max_virtual_cells: limits.max_cells.min(limits.max_formulas),
        },
    )
    .map_err(|error| match error {
        PrepareError::RangeLimitExceeded { .. } | PrepareError::VirtualCellLimitExceeded { .. } => {
            resource(format!(
                "workbook projection exceeds a configured limit: {error}"
            ))
        }
        _ => invalid_workbook(format!("workbook cannot be projected: {error}")),
    })
}

fn preflight_workbook_strings(
    workbook: &Workbook,
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    for sheet in &workbook.sheets {
        for item in &sheet.items {
            match item {
                SheetItem::Block(block) => check_block_strings(block, limits)?,
                SheetItem::Table(table) => check_block_strings(&table.block, limits)?,
                SheetItem::Fill(fill) => check_string_bytes(fill.formula.as_str(), limits)?,
                SheetItem::Apply(_)
                | SheetItem::ColumnGeometry(_)
                | SheetItem::RowGeometry(_)
                | SheetItem::Extension(_) => {}
            }
        }
    }
    Ok(())
}

fn check_block_strings(block: &Block, limits: ConversionLimits) -> Result<(), ConvertError> {
    for row in &block.cells {
        for cell in row {
            check_decoded_string_limit(&cell.value, limits)?;
        }
    }
    Ok(())
}

fn check_decoded_string_limit(value: &Value, limits: ConversionLimits) -> Result<(), ConvertError> {
    match value {
        Value::Text(text) => check_string_bytes(text, limits),
        Value::Formula(formula) => check_string_bytes(formula.as_str(), limits),
        _ => Ok(()),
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

fn encode_markdown(spelling: &str, first_row: bool) -> Result<String, ConvertError> {
    let edge_hws = spelling
        .as_bytes()
        .first()
        .is_some_and(|byte| matches!(byte, b' ' | b'\t'))
        || spelling
            .as_bytes()
            .last()
            .is_some_and(|byte| matches!(byte, b' ' | b'\t'));
    if edge_hws
        || spelling
            .chars()
            .any(|character| matches!(character, '\r' | '\n'))
    {
        return Err(unsupported(
            "Markdown-table cells cannot represent line breaks or significant edge spaces and tabs",
        ));
    }
    let encoded = spelling.replace('\\', "\\\\").replace('|', "\\|");
    if first_row && contains_qualified_visual_bar(&encoded) {
        return Err(unsupported(
            "a Markdown-table header cannot contain a whitespace-qualified │",
        ));
    }
    Ok(encoded)
}

fn contains_qualified_visual_bar(value: &str) -> bool {
    let characters = value.chars().collect::<Vec<_>>();
    characters.windows(3).any(|window| {
        window[1] == '│' && matches!(window[0], ' ' | '\t') && matches!(window[2], ' ' | '\t')
    })
}

fn push_markdown_delimiter(
    output: &mut Vec<u8>,
    width: u64,
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    push_bounded(output, b"|", limits)?;
    for _ in 0..width {
        push_bounded(output, b"---|", limits)?;
    }
    push_bounded(output, b"\n", limits)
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
    use marksheet_model::{Cell, Fill, FillTarget, FormulaSource, Sheet};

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

    fn workbook_at(sheet: &str, anchor: &str, rows: Vec<Vec<Value>>) -> Workbook {
        Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse(sheet).unwrap(),
                label: sheet.to_owned(),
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

    fn selection_on(sheet: &str, range: &str) -> GridExportSelection {
        GridExportSelection::Range {
            sheet: SheetId::parse(sheet).unwrap(),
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
        assert!(converted.report.outcomes().iter().any(|outcome| {
            outcome.feature == "portable_formulas"
                && outcome.formula == Some(FormulaDisposition::Preserved)
        }));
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

    #[test]
    fn markdown_table_escapes_transport_without_losing_header_data() {
        let source = workbook(vec![
            vec![
                Value::Text("Name".to_owned()),
                Value::Text("Path|Pattern".to_owned()),
            ],
            vec![
                Value::Text("Ada".to_owned()),
                Value::Text(r"C:\tmp\|*.ms".to_owned()),
            ],
        ]);
        let converted =
            export_markdown_table(&source, &selection("A1:B2"), ConversionLimits::default())
                .unwrap();
        assert_eq!(converted.report.fidelity(), crate::Fidelity::Lossless);
        assert_eq!(
            String::from_utf8(converted.value).unwrap(),
            "|Name|Path\\|Pattern|\n|---|---|\n|Ada|C:\\\\tmp\\\\\\|*.ms|\n"
        );
    }

    #[test]
    fn markdown_table_rejects_unrepresentable_cells_and_header_collisions() {
        for value in [" edge", "edge\t", "line\nnext", "A │ B"] {
            let source = workbook(vec![vec![
                Value::Text(value.to_owned()),
                Value::Text("B".to_owned()),
            ]]);
            let error =
                export_markdown_table(&source, &selection("A1:B1"), ConversionLimits::default())
                    .unwrap_err();
            assert_eq!(error.report.diagnostics()[0].code, "MS4105", "{value:?}");
        }
    }

    #[test]
    fn decoded_string_limit_precedes_transport_escaping() {
        let source = workbook(vec![vec![
            Value::Text("=".to_owned()),
            Value::Text("B".to_owned()),
        ]]);
        let converted = export_aligned_grid(
            &source,
            &selection("A1:B1"),
            ConversionLimits {
                max_string_bytes: 1,
                ..ConversionLimits::default()
            },
        )
        .expect("the apostrophe text escape is transport, not decoded content");
        assert_eq!(String::from_utf8(converted.value).unwrap(), "'= │ B\n");

        let oversized = workbook(vec![vec![
            Value::Text("==".to_owned()),
            Value::Text("B".to_owned()),
        ]]);
        let error = export_aligned_grid(
            &oversized,
            &selection("A1:B1"),
            ConversionLimits {
                max_string_bytes: 1,
                ..ConversionLimits::default()
            },
        )
        .unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::ResourceLimit);
    }

    #[test]
    fn fill_expansion_uses_the_tighter_formula_budget() {
        let mut source = workbook(vec![vec![Value::Blank, Value::Blank]]);
        source.sheets[0].items.push(SheetItem::Fill(Fill {
            target: FillTarget::Range(Range::parse("A1:B1").unwrap()),
            formula: FormulaSource::new("=1").unwrap(),
            origin: None,
        }));
        let error = export_aligned_grid(
            &source,
            &selection("A1:B1"),
            ConversionLimits {
                max_formulas: 1,
                ..ConversionLimits::default()
            },
        )
        .unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::ResourceLimit);
        assert_eq!(error.report.diagnostics()[0].code, "MS4101");
    }

    #[test]
    fn visual_projection_relocates_unqualified_and_same_sheet_a1_references() {
        let source = workbook_at(
            "data",
            "B2",
            vec![
                vec![
                    Value::Number(1.0),
                    Value::Formula(FormulaSource::new("=B2+data!B3:C3").unwrap()),
                ],
                vec![Value::Number(2.0), Value::Number(3.0)],
            ],
        );
        let converted = export_aligned_grid(
            &source,
            &selection_on("data", "B2:C3"),
            ConversionLimits::default(),
        )
        .unwrap();

        assert_eq!(
            String::from_utf8(converted.value).unwrap(),
            "1 │ =A1+sheet1!A2:B2\n2 │ 3\n"
        );
        assert!(converted.report.outcomes().iter().any(|outcome| {
            outcome.feature == "portable_formulas"
                && outcome.formula == Some(FormulaDisposition::Translated)
                && outcome.locations
                    == vec![ConversionLocation::cell(
                        SheetId::parse("data").unwrap(),
                        Coordinate::parse("C2").unwrap(),
                    )]
        }));
        assert!(
            converted
                .report
                .outcomes()
                .iter()
                .any(|outcome| outcome.feature == "selection_relocation")
        );
    }

    #[test]
    fn visual_projection_relocates_absolute_and_reverse_a1_ranges_without_normalizing_them() {
        let source = workbook_at(
            "data",
            "B2",
            vec![
                vec![
                    Value::Formula(FormulaSource::new("=$B$3+B$3+$B3+SUM(C3:B2)").unwrap()),
                    Value::Number(1.0),
                ],
                vec![Value::Number(2.0), Value::Number(3.0)],
            ],
        );
        let converted = export_aligned_grid(
            &source,
            &selection_on("data", "B2:C3"),
            ConversionLimits::default(),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(converted.value).unwrap(),
            "=$A$2+A$2+$A2+SUM(B2:A1) │ 1\n2 │ 3\n"
        );
    }

    #[test]
    fn visual_projection_rejects_references_that_cannot_survive_selection() {
        for formula in ["=A1", "=other!B2", "=named_total", "=items[Value]"] {
            let source = workbook_at(
                "data",
                "B2",
                vec![vec![
                    Value::Number(1.0),
                    Value::Formula(FormulaSource::new(formula).unwrap()),
                ]],
            );
            let error = export_aligned_grid(
                &source,
                &selection_on("data", "B2:C2"),
                ConversionLimits::default(),
            )
            .expect_err(formula);
            assert_eq!(error.code, ConvertErrorCode::InvalidWorkbook, "{formula}");
            assert_eq!(
                error.location,
                Some(ConversionLocation::cell(
                    SheetId::parse("data").unwrap(),
                    Coordinate::parse("C2").unwrap(),
                )),
                "{formula}"
            );
        }
    }

    #[test]
    fn visual_projection_rejects_nonportable_formula_profiles_before_parsing_formula_spelling() {
        let mut source = workbook_at(
            "data",
            "A1",
            vec![vec![
                Value::Formula(FormulaSource::new("=A1#").unwrap()),
                Value::Blank,
            ]],
        );
        source.settings.formula_profile = "vendor-a1@1".to_owned();

        let error = export_aligned_grid(
            &source,
            &selection_on("data", "A1:B1"),
            ConversionLimits::default(),
        )
        .expect_err("nonportable source profiles are rejected before portable parsing");

        assert_eq!(error.code, ConvertErrorCode::UnsupportedPackage);
        assert_eq!(error.report.diagnostics()[0].code, "MS4105");
        assert_eq!(
            error.location,
            Some(ConversionLocation::cell(
                SheetId::parse("data").unwrap(),
                Coordinate::parse("A1").unwrap(),
            ))
        );
    }

    #[test]
    fn visual_projection_materializes_fills_at_their_source_coordinate() {
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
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
                    SheetItem::Fill(Fill {
                        target: FillTarget::Range(Range::parse("C3").unwrap()),
                        formula: FormulaSource::new("=B2").unwrap(),
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };

        let converted = export_aligned_grid(
            &source,
            &selection_on("data", "B2:C3"),
            ConversionLimits::default(),
        )
        .unwrap();
        assert_eq!(String::from_utf8(converted.value).unwrap(), " │ \n │ =A1\n");
        assert!(converted.report.outcomes().iter().any(|outcome| {
            outcome.feature == "fill_materialization"
                && outcome
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.starts_with('1'))
        }));
        assert!(converted.report.outcomes().iter().any(|outcome| {
            outcome.feature == "portable_formulas"
                && outcome.formula == Some(FormulaDisposition::Translated)
        }));
    }

    #[test]
    fn visual_projection_materializes_holes_and_allows_empty_rectangles() {
        let source = workbook_at(
            "data",
            "A1",
            vec![vec![Value::Text("outside selection".to_owned())]],
        );
        let converted = export_markdown_table(
            &source,
            &selection_on("data", "B2:C3"),
            ConversionLimits::default(),
        )
        .expect("a finite visual rectangle can consist solely of holes");
        assert_eq!(
            String::from_utf8(converted.value).unwrap(),
            "|||\n|---|---|\n|||\n"
        );
        assert!(converted.report.outcomes().iter().any(|outcome| {
            outcome.feature == "hole_materialization"
                && outcome
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.starts_with('4'))
        }));
        assert!(!converted.report.is_lossless());
    }

    #[test]
    fn visual_projection_keeps_internal_references_to_holes_as_blank_destination_cells() {
        let source = workbook_at(
            "data",
            "B2",
            vec![vec![
                Value::Number(1.0),
                Value::Formula(FormulaSource::new("=B3").unwrap()),
            ]],
        );
        let converted = export_aligned_grid(
            &source,
            &selection_on("data", "B2:C3"),
            ConversionLimits::default(),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(converted.value).unwrap(),
            "1 │ =A2\n │ \n"
        );
        assert!(converted.report.outcomes().iter().any(|outcome| {
            outcome.feature == "hole_materialization"
                && outcome
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.starts_with('2'))
        }));
    }

    #[test]
    fn visual_projection_reports_preserved_and_translated_formula_counts_separately() {
        let source = workbook_at(
            "data",
            "B2",
            vec![vec![
                Value::Formula(FormulaSource::new("=1").unwrap()),
                Value::Formula(FormulaSource::new("=B2").unwrap()),
            ]],
        );
        let converted = export_aligned_grid(
            &source,
            &selection_on("data", "B2:C2"),
            ConversionLimits::default(),
        )
        .unwrap();
        assert_eq!(String::from_utf8(converted.value).unwrap(), "=1 │ =A1\n");
        let formula_outcomes: Vec<_> = converted
            .report
            .outcomes()
            .iter()
            .filter(|outcome| outcome.feature == "portable_formulas")
            .collect();
        assert_eq!(formula_outcomes.len(), 2);
        assert!(formula_outcomes.iter().any(|outcome| {
            outcome.formula == Some(FormulaDisposition::Preserved)
                && outcome.locations
                    == vec![ConversionLocation::cell(
                        SheetId::parse("data").unwrap(),
                        Coordinate::parse("B2").unwrap(),
                    )]
        }));
        assert!(formula_outcomes.iter().any(|outcome| {
            outcome.formula == Some(FormulaDisposition::Translated)
                && outcome.locations
                    == vec![ConversionLocation::cell(
                        SheetId::parse("data").unwrap(),
                        Coordinate::parse("C2").unwrap(),
                    )]
        }));
    }

    #[test]
    fn visual_projection_enforces_the_post_rewrite_formula_string_limit() {
        let source = workbook_at(
            "a",
            "A1",
            vec![vec![
                Value::Formula(FormulaSource::new("=a!A1").unwrap()),
                Value::Blank,
            ]],
        );
        let error = export_aligned_grid(
            &source,
            &selection_on("a", "A1:B1"),
            ConversionLimits {
                max_string_bytes: 5,
                ..ConversionLimits::default()
            },
        )
        .expect_err("renaming the selected sheet expands the formula spelling");
        assert_eq!(error.code, ConvertErrorCode::ResourceLimit);
    }

    #[test]
    fn visual_projection_size_preflight_accounts_for_a1_shrinkage() {
        let source = workbook_at(
            "a",
            "Z1000",
            vec![vec![
                Value::Formula(FormulaSource::new("=a!Z1000").unwrap()),
                Value::Blank,
            ]],
        );
        let converted = export_aligned_grid(
            &source,
            &selection_on("a", "Z1000:AA1000"),
            ConversionLimits {
                max_string_bytes: 10,
                ..ConversionLimits::default()
            },
        )
        .expect("the exact relocated spelling fits the configured limit");

        assert_eq!(
            String::from_utf8(converted.value).unwrap(),
            "=sheet1!A1 │ \n"
        );
    }

    #[test]
    fn visual_projection_enforces_bound_fill_formula_limits_before_relocation() {
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("sheet1").unwrap(),
                label: "Sheet 1".to_owned(),
                items: vec![
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("A1").unwrap(),
                            (0..10).map(|_| vec![Cell::new(Value::Blank)]).collect(),
                        )
                        .unwrap(),
                    ),
                    SheetItem::Fill(Fill {
                        target: FillTarget::Range(Range::parse("A1:A10").unwrap()),
                        formula: FormulaSource::new("=A1").unwrap(),
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };

        let error = export_aligned_grid(
            &source,
            &selection("A10:B10"),
            ConversionLimits {
                max_string_bytes: 3,
                ..ConversionLimits::default()
            },
        )
        .expect_err("bound =A10 exceeds the decoded formula budget before moving to =A1");

        assert_eq!(error.code, ConvertErrorCode::ResourceLimit);
        assert_eq!(error.report.diagnostics()[0].code, "MS4101");
    }
}
