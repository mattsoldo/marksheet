//! Ergonomic CLI workflows: flexible `calc` with styled terminal tables,
//! first-class `test` runner for `assertions@1`, `align` for visual tables,
//! `promote` to extended `.ms`, and `init` workbook scaffolding.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

use marksheet_calc::{
    CalcEngine, CalcLimits, CalculationRequest, ReferenceCalcEngine,
    eval::CalcValue,
    prepare::{PrepareLimits, PreparedWorkbook},
};
use marksheet_extensions::{
    ASSERTION_FAILED_DIAGNOSTIC, ASSERTION_LIMIT_DIAGNOSTIC, ASSERTION_MALFORMED_DIAGNOSTIC,
    ExtensionLimits, ExtensionRegistry,
};
use marksheet_model::{
    BlockEncoding, Coordinate, HorizontalAlignment, LineIndex, NumberFormat, Range, Severity,
    SheetId, SheetItem, StyleProperties, Value, canonical_number,
};
use marksheet_syntax::SourceForm;
use marksheet_view::{ViewLimits, VisibleRegionRequest, WorkbookView};
use serde::Serialize;

use crate::{
    BlockDialect, CalcOutputFormat, InitTemplate, OutputFormat, automation, commands, render,
};

const MAX_TABLE_CELLS: u64 = 100_000;

/// Options for flexible `marksheet calc`.
pub(crate) struct CalcOptions<'a> {
    pub(crate) path: &'a Path,
    pub(crate) sheet: Option<SheetId>,
    pub(crate) range: Option<Range>,
    pub(crate) target: Option<&'a str>,
    pub(crate) format: CalcOutputFormat,
    pub(crate) raw: bool,
}

/// Runs `marksheet calc` supporting:
/// - classic `--sheet <id> --range <A1:B4>`
/// - positional target (`summary!A1:B4`, `total_costs`, `costs`)
/// - `--sheet <id>` alone (calculates that sheet's content extent)
/// - zero selectors (calculates every non-empty sheet's content extent)
#[allow(clippy::too_many_lines)]
pub(crate) fn calc_flexible(options: &CalcOptions<'_>) -> Result<ExitCode, commands::CliError> {
    if options.target.is_some() && (options.sheet.is_some() || options.range.is_some()) {
        return Err(commands::CliError::InvalidUsage(
            "cannot combine positional target with --sheet or --range".to_owned(),
        ));
    }
    if options.sheet.is_some() != options.range.is_some() {
        return Err(commands::CliError::InvalidUsage(
            "--sheet and --range must be provided together (or omit both for whole-workbook calculation, or pass a positional target such as sheet!A1:B4)".to_owned(),
        ));
    }

    // Preserve the exact legacy contract when classic flags and formats are used.
    if let (Some(sheet), Some(range)) = (&options.sheet, options.range) {
        if options.format != CalcOutputFormat::Table {
            return commands::calculate(options.path, sheet.clone(), range, options.format);
        }
    }

    let source = commands::read_source(options.path)?;
    let document = commands::parse_with_extensions(&source);
    if document.parsed.has_non_formula_errors() || !document.capabilities_complete {
        render::render_human(
            options.path,
            document.parsed.source_bytes(),
            &document.diagnostics,
        )
        .map_err(commands::CliError::Render)?;
        return Ok(ExitCode::from(1));
    }
    let workbook = document
        .parsed
        .workbook
        .as_ref()
        .ok_or(commands::CliError::MissingWorkbook)?;

    let selections = resolve_calc_selections(&document, workbook, options)?;
    if selections.is_empty() {
        if options.format == CalcOutputFormat::Json {
            render::print_stdout("{\"version\":\"marksheet-calc-workbook@1\",\"profile\":\"portable-a1@1\",\"sheets\":[]}\n")
                .map_err(commands::CliError::Render)?;
        }
        return Ok(ExitCode::SUCCESS);
    }

    // Single selection with non-table format reuses the exact single-selection renderer.
    if selections.len() == 1
        && options.format != CalcOutputFormat::Table
        && (options.target.is_some() || options.sheet.is_some())
    {
        let (sheet, range) = selections.into_iter().next().expect("single selection");
        return render_single_selection(
            options.path,
            &document,
            workbook,
            sheet,
            range,
            options.format,
        );
    }

    let engine = ReferenceCalcEngine::new();
    let report = engine.prepare(workbook, CalcLimits::default());
    let Some(mut calculation) = report.calculation else {
        let mut diagnostics = document.diagnostics;
        let mut formula_diagnostics = report.diagnostics;
        commands::filter_duplicate_formula_diagnostics(&document.parsed, &mut formula_diagnostics);
        diagnostics.extend(formula_diagnostics);
        commands::sort_and_deduplicate_diagnostics(&mut diagnostics);
        render::render_human(options.path, document.parsed.source_bytes(), &diagnostics)
            .map_err(commands::CliError::Render)?;
        return Ok(ExitCode::from(1));
    };

    let mut view = WorkbookView::from_document(&document.parsed, ViewLimits::default()).ok();
    let mut diagnostics = document.diagnostics.clone();
    let mut rendered_sections = Vec::with_capacity(selections.len());
    let mut json_sheets = Vec::with_capacity(selections.len());

    for (sheet, range) in selections {
        let count = range_area(range)?;
        if count > MAX_TABLE_CELLS && options.format == CalcOutputFormat::Table {
            return Err(commands::CliError::InvalidUsage(format!(
                "selection {sheet}!{range} ({count} cells) exceeds the {MAX_TABLE_CELLS}-cell table display limit; specify a smaller --range or target"
            )));
        }
        let request = CalculationRequest::new(sheet.clone(), range);
        let result = engine.calculate(&mut calculation, &request);
        diagnostics.extend(result.diagnostics.iter().cloned());
        if result.cells.len() as u64 != count {
            commands::sort_and_deduplicate_diagnostics(&mut diagnostics);
            render::render_human(options.path, document.parsed.source_bytes(), &diagnostics)
                .map_err(commands::CliError::Render)?;
            return Ok(ExitCode::from(1));
        }

        match options.format {
            CalcOutputFormat::Table => {
                let styles = resolve_styles_for_region(view.as_mut(), &sheet, range);
                let label = workbook
                    .sheets
                    .iter()
                    .find(|s| s.id == sheet)
                    .map(|s| s.label.as_str());
                rendered_sections.push(format_pretty_table(
                    &request,
                    label,
                    &result,
                    &styles,
                    options.raw,
                ));
            }
            CalcOutputFormat::Text | CalcOutputFormat::Csv => {
                let text = render::format_calculation(&request, &result, options.format)
                    .map_err(commands::CliError::Serialize)?;
                rendered_sections.push(text);
            }
            CalcOutputFormat::Json => {
                let raw_json =
                    render::format_calculation(&request, &result, CalcOutputFormat::Json)
                        .map_err(commands::CliError::Serialize)?;
                let parsed_value: serde_json::Value =
                    serde_json::from_str(&raw_json).map_err(commands::CliError::Serialize)?;
                json_sheets.push(parsed_value);
            }
        }
    }

    commands::sort_and_deduplicate_diagnostics(&mut diagnostics);
    if options.format == CalcOutputFormat::Json {
        let envelope = serde_json::json!({
            "version": "marksheet-calc-workbook@1",
            "profile": "portable-a1@1",
            "sheets": json_sheets,
        });
        let output =
            serde_json::to_string_pretty(&envelope).map_err(commands::CliError::Serialize)?;
        render::print_stdout(&format!("{output}\n")).map_err(commands::CliError::Render)?;
    } else {
        let separator = if options.format == CalcOutputFormat::Csv {
            ""
        } else {
            "\n"
        };
        let combined = rendered_sections.join(separator);
        render::print_stdout(&combined).map_err(commands::CliError::Render)?;
    }

    if !diagnostics.is_empty() {
        render::render_human(options.path, document.parsed.source_bytes(), &diagnostics)
            .map_err(commands::CliError::Render)?;
    }
    Ok(commands::exit_for_diagnostics(&diagnostics))
}

fn render_single_selection(
    path: &Path,
    document: &commands::CliParsedDocument,
    workbook: &marksheet_model::Workbook,
    sheet: SheetId,
    range: Range,
    format: CalcOutputFormat,
) -> Result<ExitCode, commands::CliError> {
    let engine = ReferenceCalcEngine::new();
    let report = engine.prepare(workbook, CalcLimits::default());
    let Some(mut calculation) = report.calculation else {
        let mut diagnostics = document.diagnostics.clone();
        let mut formula_diagnostics = report.diagnostics;
        commands::filter_duplicate_formula_diagnostics(&document.parsed, &mut formula_diagnostics);
        diagnostics.extend(formula_diagnostics);
        commands::sort_and_deduplicate_diagnostics(&mut diagnostics);
        render::render_human(path, document.parsed.source_bytes(), &diagnostics)
            .map_err(commands::CliError::Render)?;
        return Ok(ExitCode::from(1));
    };

    let request = CalculationRequest::new(sheet, range);
    let result = engine.calculate(&mut calculation, &request);
    let mut diagnostics = document.diagnostics.clone();
    diagnostics.extend(result.diagnostics.iter().cloned());
    commands::sort_and_deduplicate_diagnostics(&mut diagnostics);
    let expected = range_area(range)?;
    if result.cells.len() as u64 != expected {
        render::render_human(path, document.parsed.source_bytes(), &diagnostics)
            .map_err(commands::CliError::Render)?;
        return Ok(ExitCode::from(1));
    }
    let output = render::format_calculation(&request, &result, format)
        .map_err(commands::CliError::Serialize)?;
    render::print_stdout(&output).map_err(commands::CliError::Render)?;
    if !diagnostics.is_empty() {
        render::render_human(path, document.parsed.source_bytes(), &diagnostics)
            .map_err(commands::CliError::Render)?;
    }
    Ok(commands::exit_for_diagnostics(&diagnostics))
}

fn resolve_calc_selections(
    document: &commands::CliParsedDocument,
    workbook: &marksheet_model::Workbook,
    options: &CalcOptions<'_>,
) -> Result<Vec<(SheetId, Range)>, commands::CliError> {
    if let (Some(sheet), Some(range)) = (&options.sheet, options.range) {
        return Ok(vec![(sheet.clone(), range)]);
    }
    if let Some(target) = options.target {
        let prepared = PreparedWorkbook::build(workbook, PrepareLimits::default())
            .map_err(|error| commands::CliError::InvalidUsage(error.to_string()))?;
        let resolved = automation::resolve_target(&prepared, target)
            .map_err(commands::CliError::InvalidUsage)?;
        return Ok(vec![(resolved.sheet, resolved.range)]);
    }
    let view = WorkbookView::from_document(&document.parsed, ViewLimits::default())
        .map_err(|error| commands::CliError::InvalidUsage(error.to_string()))?;
    let mut selections = Vec::new();
    for summary in &view.summary().sheets {
        if let Some(filter_sheet) = &options.sheet {
            if &summary.id != filter_sheet {
                continue;
            }
        }
        if let Some(extent) = summary.extent {
            selections.push((summary.id.clone(), extent));
        }
    }
    if let Some(filter_sheet) = &options.sheet {
        if !workbook
            .sheets
            .iter()
            .any(|sheet| &sheet.id == filter_sheet)
        {
            return Err(commands::CliError::InvalidUsage(format!(
                "sheet {filter_sheet} does not exist"
            )));
        }
    }
    Ok(selections)
}

fn resolve_styles_for_region(
    view: Option<&mut WorkbookView>,
    sheet: &SheetId,
    range: Range,
) -> BTreeMap<Coordinate, StyleProperties> {
    let mut map = BTreeMap::new();
    let Some(view) = view else {
        return map;
    };
    let request = VisibleRegionRequest {
        sheet: sheet.clone(),
        range,
        calculate: false,
    };
    if let Ok(region) = view.visible_region(&request) {
        for cell in region.cells {
            map.insert(cell.coordinate, cell.style.properties);
        }
    }
    map
}

fn format_pretty_table(
    request: &CalculationRequest,
    sheet_label: Option<&str>,
    result: &marksheet_calc::CalculationResult,
    styles: &BTreeMap<Coordinate, StyleProperties>,
    raw: bool,
) -> String {
    let columns = usize::try_from(request.range.width().expect("validated selection width"))
        .expect("bounded width");
    let mut rows_text: Vec<Vec<(String, bool)>> = Vec::new();
    let mut col_widths = vec![1usize; columns];

    for row in result.cells.chunks(columns) {
        let mut rendered_row = Vec::with_capacity(columns);
        for (col_idx, cell) in row.iter().enumerate() {
            let style = styles.get(&cell.cell.coordinate);
            let formatted = if raw {
                format_raw_cell(&cell.value)
            } else {
                format_styled_cell(&cell.value, style)
            };
            let right_align = should_right_align(&cell.value, style);
            col_widths[col_idx] = col_widths[col_idx].max(formatted.chars().count());
            rendered_row.push((formatted, right_align));
        }
        rows_text.push(rendered_row);
    }

    let mut output = String::new();
    if let Some(label) = sheet_label {
        let _ = writeln!(output, "{} ({}) — {}", request.sheet, label, request.range);
    } else {
        let _ = writeln!(output, "{}!{}", request.sheet, request.range);
    }

    for (row_idx, row) in rows_text.iter().enumerate() {
        for (col_idx, (text, right_align)) in row.iter().enumerate() {
            if col_idx > 0 {
                output.push_str(" │ ");
            }
            let width = col_widths[col_idx];
            let pad = width.saturating_sub(text.chars().count());
            if *right_align {
                for _ in 0..pad {
                    output.push(' ');
                }
                output.push_str(text);
            } else {
                output.push_str(text);
                if col_idx + 1 < columns {
                    for _ in 0..pad {
                        output.push(' ');
                    }
                }
            }
        }
        output.push('\n');
        // Emit a clean header rule under row 0 when multiple rows are displayed.
        if row_idx == 0 && rows_text.len() > 1 {
            for (col_idx, &width) in col_widths.iter().enumerate() {
                if col_idx > 0 {
                    output.push_str("─┼─");
                }
                for _ in 0..width.max(1) {
                    output.push('─');
                }
            }
            output.push('\n');
        }
    }
    output
}

fn should_right_align(value: &CalcValue, style: Option<&StyleProperties>) -> bool {
    if let Some(align) = style.and_then(|s| s.align) {
        return align == HorizontalAlignment::Right;
    }
    matches!(value, CalcValue::Number(_))
}

fn format_raw_cell(value: &CalcValue) -> String {
    match value {
        CalcValue::Blank => String::new(),
        CalcValue::Text(text) => sanitize_terminal_cell(text),
        CalcValue::Number(number) => {
            canonical_number(*number).unwrap_or_else(|_| number.to_string())
        }
        CalcValue::Boolean(true) => "TRUE".to_owned(),
        CalcValue::Boolean(false) => "FALSE".to_owned(),
        CalcValue::Date(date) => date.to_string(),
        CalcValue::DateTime(dt) => dt.to_string(),
        CalcValue::Error(error) => error.to_string(),
    }
}

fn format_styled_cell(value: &CalcValue, style: Option<&StyleProperties>) -> String {
    let CalcValue::Number(number) = value else {
        return format_raw_cell(value);
    };
    let Some(style) = style else {
        return format_raw_cell(value);
    };
    let decimals = style.decimals.map_or(2usize, usize::from);
    match style.number {
        Some(NumberFormat::Integer) => format_grouped(*number, 0),
        Some(NumberFormat::Decimal) => format_grouped(*number, decimals),
        Some(NumberFormat::Percent) => {
            let dec = style.decimals.map_or(1usize, usize::from);
            format!("{}%", format_grouped(*number * 100.0, dec))
        }
        Some(NumberFormat::Currency) => {
            let formatted = format_grouped(number.abs(), decimals);
            let sign = if *number < 0.0 { "-" } else { "" };
            match style.currency.as_deref() {
                Some("USD") => format!("{sign}${formatted}"),
                Some("EUR") => format!("{sign}€{formatted}"),
                Some("GBP") => format!("{sign}£{formatted}"),
                Some("JPY") => format!("{sign}¥{formatted}"),
                Some(code) => format!("{sign}{code} {formatted}"),
                None => format!("{sign}{formatted}"),
            }
        }
        _ => format_raw_cell(value),
    }
}

fn format_grouped(value: f64, decimals: usize) -> String {
    let normalized = if value == 0.0 { 0.0 } else { value };
    let negative = normalized.is_sign_negative();
    let raw = format!("{:.decimals$}", normalized.abs());
    let (integer, fraction) = raw
        .split_once('.')
        .map_or((raw.as_str(), None), |(i, f)| (i, Some(f)));
    let mut grouped = String::with_capacity(raw.len() + integer.len() / 3 + 1);
    if negative {
        grouped.push('-');
    }
    let digits = integer.as_bytes();
    for (idx, &digit) in digits.iter().enumerate() {
        let remaining = digits.len() - idx;
        if idx > 0 && remaining % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(char::from(digit));
    }
    if let Some(fraction) = fraction {
        grouped.push('.');
        grouped.push_str(fraction);
    }
    grouped
}

fn sanitize_terminal_cell(text: &str) -> String {
    if text.contains(['\t', '\n', '\r']) {
        format!("{text:?}")
    } else {
        text.to_owned()
    }
}

fn range_area(range: Range) -> Result<u64, commands::CliError> {
    range
        .width()
        .ok()
        .and_then(|width| range.height().ok()?.checked_mul(width))
        .ok_or(commands::CliError::InvalidRange(range))
}

/// Runs `marksheet test`: validates syntax, formulas, and executes all
/// `assertions@1` blocks with crisp pass/fail summaries.
#[allow(clippy::too_many_lines)]
pub(crate) fn test_workbook(
    path: &Path,
    format: OutputFormat,
) -> Result<ExitCode, commands::CliError> {
    let source = commands::read_source(path)?;
    let registry = ExtensionRegistry::with_assertions();
    let parsed = marksheet_syntax::parse_with_options_and_limits(
        &source,
        &commands::cli_parse_options(),
        &commands::cli_syntax_limits(),
    );

    let mut diagnostics = parsed.diagnostics.clone();
    let mut assertions_total = 0usize;
    let mut assertions_failed = 0usize;
    let mut assertion_blocks = 0usize;
    let mut capabilities_complete = true;

    if let Some(workbook) = parsed.workbook.as_ref() {
        let ext_report = registry.validate(workbook, &ExtensionLimits::default());
        capabilities_complete = ext_report.capabilities_complete;
        assertions_total = ext_report.work.targets;
        assertion_blocks = ext_report
            .instances
            .iter()
            .filter(|instance| {
                instance.capability.id.as_str() == "assertions" && instance.capability.major == 1
            })
            .count();
        for ext_diag in &ext_report.diagnostics {
            if ext_diag.diagnostic.code.as_str() == ASSERTION_FAILED_DIAGNOSTIC {
                assertions_failed = assertions_failed.saturating_add(1);
            }
        }
        diagnostics.extend(
            ext_report
                .diagnostics
                .into_iter()
                .filter(|d| {
                    !matches!(
                        d.diagnostic.code.as_str(),
                        marksheet_extensions::AVAILABILITY_REQUIRED_DIAGNOSTIC
                            | marksheet_extensions::AVAILABILITY_WARNING_DIAGNOSTIC
                    )
                })
                .map(|d| d.diagnostic),
        );
        if !parsed.has_non_formula_errors() && capabilities_complete {
            diagnostics.extend(commands::validate_parsed_formulas(&parsed, workbook));
        }
    }
    commands::sort_and_deduplicate_diagnostics(&mut diagnostics);

    let has_errors = !capabilities_complete
        || diagnostics
            .iter()
            .any(|diagnostic| diagnostic.severity == Severity::Error);
    let assertion_malformed = diagnostics
        .iter()
        .filter(|d| {
            matches!(
                d.code.as_str(),
                ASSERTION_MALFORMED_DIAGNOSTIC | ASSERTION_LIMIT_DIAGNOSTIC
            )
        })
        .count();
    let assertions_passed = assertions_total.saturating_sub(assertions_failed);
    let succeeded = !has_errors;

    match format {
        OutputFormat::Human => {
            let status_label = if succeeded { "PASS" } else { "FAIL" };
            let summary = if assertions_total == 0 && assertion_blocks == 0 {
                if succeeded {
                    format!(
                        "{status_label} {} (workbook valid; 0 assertions)\n",
                        path.display()
                    )
                } else {
                    format!(
                        "{status_label} {} (workbook validation failed; 0 assertions)\n",
                        path.display()
                    )
                }
            } else {
                format!(
                    "{status_label} {} ({assertions_passed}/{assertions_total} assertions passed, {assertions_failed} failed{})\n",
                    path.display(),
                    if assertion_malformed > 0 {
                        format!(", {assertion_malformed} malformed")
                    } else {
                        String::new()
                    }
                )
            };
            render::print_stdout(&summary).map_err(commands::CliError::Render)?;
            if !diagnostics.is_empty() {
                render::render_human(path, &source, &diagnostics)
                    .map_err(commands::CliError::Render)?;
            }
        }
        OutputFormat::Json => {
            let line_index = std::str::from_utf8(&source).ok().map(LineIndex::new);
            let json_diags: Vec<_> = diagnostics
                .iter()
                .map(|d| render::JsonDiagnostic::from_diagnostic(d, line_index.as_ref()))
                .collect();
            let payload = TestOutput {
                version: "marksheet-test@1",
                profile: "portable-a1@1",
                status: if succeeded { "pass" } else { "fail" },
                path: path.display().to_string(),
                assertion_blocks,
                assertions_total,
                assertions_passed,
                assertions_failed,
                diagnostics: json_diags,
            };
            let output =
                serde_json::to_string_pretty(&payload).map_err(commands::CliError::Serialize)?;
            render::print_stdout(&format!("{output}\n")).map_err(commands::CliError::Render)?;
        }
    }

    Ok(if succeeded {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

#[derive(Serialize)]
struct TestOutput {
    version: &'static str,
    profile: &'static str,
    status: &'static str,
    path: String,
    assertion_blocks: usize,
    assertions_total: usize,
    assertions_passed: usize,
    assertions_failed: usize,
    diagnostics: Vec<render::JsonDiagnostic>,
}

/// Runs `marksheet align`: whole-column visual alignment for aligned-grid (`│`)
/// and Markdown-table (`|`) workbooks with semantic-equivalence verification.
pub(crate) fn align_workbook(
    path: &Path,
    check: bool,
    output: Option<&Path>,
) -> Result<ExitCode, commands::CliError> {
    if output.is_none() && path != Path::new("-") {
        commands::reject_symlink(path)?;
    }
    let source = commands::read_source(path)?;
    let document = commands::parse_with_extensions(&source);
    if document.parsed.has_errors() || !document.capabilities_complete {
        render::render_human(path, document.parsed.source_bytes(), &document.diagnostics)
            .map_err(commands::CliError::Render)?;
        return Ok(ExitCode::from(1));
    }
    let workbook = document
        .parsed
        .workbook
        .as_ref()
        .ok_or(commands::CliError::MissingWorkbook)?;

    let aligned = match document.parsed.source_form() {
        SourceForm::AlignedGrid => align_aligned_grid(&source, workbook)?,
        SourceForm::MarkdownTable => align_markdown_table(&source, workbook)?,
        SourceForm::Extended | SourceForm::BareCsv => {
            return Err(commands::CliError::InvalidUsage(
                "marksheet align operates on aligned-grid (│) or Markdown-table (|) files; use `marksheet fmt` for extended .ms or bare CSV".to_owned(),
            ));
        }
    };

    // Verify the aligned bytes reparse to a semantically identical workbook.
    let reparsed = commands::parse_with_extensions(&aligned);
    if reparsed.parsed.has_errors() || !reparsed.capabilities_complete {
        return Err(commands::CliError::InvalidUsage(
            "aligned output failed re-validation; original file was left untouched".to_owned(),
        ));
    }
    let reparsed_wb = reparsed
        .parsed
        .workbook
        .as_ref()
        .ok_or(commands::CliError::MissingWorkbook)?;
    let diff = marksheet_edit::diff::SemanticDiff::between(workbook, reparsed_wb);
    if !diff.is_empty() {
        return Err(commands::CliError::InvalidUsage(
            "aligned output changed workbook semantics; original file was left untouched"
                .to_owned(),
        ));
    }

    if check {
        if source == aligned {
            return Ok(ExitCode::SUCCESS);
        }
        render::print_stderr(&format!("{} is not column-aligned", path.display()))
            .map_err(commands::CliError::Render)?;
        return Ok(ExitCode::from(1));
    }

    write_or_stdout(path, output, &aligned, Some(&source))?;
    Ok(ExitCode::SUCCESS)
}

fn align_aligned_grid(
    source: &[u8],
    workbook: &marksheet_model::Workbook,
) -> Result<Vec<u8>, commands::CliError> {
    let text = std::str::from_utf8(source)
        .map_err(|_| commands::CliError::InvalidUsage("input is not valid UTF-8".to_owned()))?;
    let Some(SheetItem::Block(block)) = workbook.sheets.first().and_then(|s| s.items.first())
    else {
        return Err(commands::CliError::MissingWorkbook);
    };
    let mut raw_rows: Vec<Vec<String>> = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let cells: Vec<String> = line.split('│').map(|seg| seg.trim().to_owned()).collect();
        raw_rows.push(cells);
    }
    if raw_rows.len() != block.cells.len() {
        return Err(commands::CliError::InvalidUsage(
            "cannot align aligned-grid file with non-uniform rows".to_owned(),
        ));
    }
    let col_count = raw_rows.first().map_or(0, Vec::len);
    let mut widths = vec![0usize; col_count];
    for row in &raw_rows {
        for (i, cell) in row.iter().enumerate() {
            if i < col_count {
                widths[i] = widths[i].max(cell.chars().count());
            }
        }
    }
    let mut out = String::new();
    for (row_idx, row) in raw_rows.iter().enumerate() {
        for (col_idx, token) in row.iter().enumerate() {
            if col_idx > 0 {
                out.push_str(" │ ");
            }
            let width = widths[col_idx];
            let pad = width.saturating_sub(token.chars().count());
            let is_numeric = block
                .cells
                .get(row_idx)
                .and_then(|r| r.get(col_idx))
                .is_some_and(|c| matches!(c.value, Value::Number(_)));
            if is_numeric {
                for _ in 0..pad {
                    out.push(' ');
                }
                out.push_str(token);
            } else {
                out.push_str(token);
                if col_idx + 1 < col_count {
                    for _ in 0..pad {
                        out.push(' ');
                    }
                }
            }
        }
        out.push('\n');
    }
    Ok(out.into_bytes())
}

fn align_markdown_table(
    source: &[u8],
    workbook: &marksheet_model::Workbook,
) -> Result<Vec<u8>, commands::CliError> {
    let text = std::str::from_utf8(source)
        .map_err(|_| commands::CliError::InvalidUsage("input is not valid UTF-8".to_owned()))?;
    let Some(SheetItem::Block(block)) = workbook.sheets.first().and_then(|s| s.items.first())
    else {
        return Err(commands::CliError::MissingWorkbook);
    };
    let lines: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
    if lines.len() < 2 {
        return Err(commands::CliError::InvalidUsage(
            "Markdown table must contain a header and delimiter row".to_owned(),
        ));
    }
    let parsed_lines: Vec<Vec<String>> =
        lines.iter().map(|line| split_markdown_row(line)).collect();
    let col_count = parsed_lines[0].len();
    let mut widths = vec![3usize; col_count];
    for (idx, row) in parsed_lines.iter().enumerate() {
        if idx == 1 {
            continue;
        }
        for (c, cell) in row.iter().enumerate() {
            if c < col_count {
                widths[c] = widths[c].max(cell.chars().count());
            }
        }
    }

    let mut out = String::new();
    for (line_idx, row) in parsed_lines.iter().enumerate() {
        out.push_str("| ");
        for (col_idx, token) in row.iter().enumerate() {
            if col_idx > 0 {
                out.push_str(" | ");
            }
            let width = widths[col_idx];
            if line_idx == 1 {
                let left_colon = token.starts_with(':');
                let right_colon = token.ends_with(':');
                let dash_count = width
                    .saturating_sub(usize::from(left_colon) + usize::from(right_colon))
                    .max(1);
                if left_colon {
                    out.push(':');
                }
                for _ in 0..dash_count {
                    out.push('-');
                }
                if right_colon {
                    out.push(':');
                }
            } else {
                let data_row_idx = if line_idx == 0 { 0 } else { line_idx - 1 };
                let is_numeric = block
                    .cells
                    .get(data_row_idx)
                    .and_then(|r| r.get(col_idx))
                    .is_some_and(|c| matches!(c.value, Value::Number(_)));
                let pad = width.saturating_sub(token.chars().count());
                if is_numeric {
                    for _ in 0..pad {
                        out.push(' ');
                    }
                    out.push_str(token);
                } else {
                    out.push_str(token);
                    for _ in 0..pad {
                        out.push(' ');
                    }
                }
            }
        }
        out.push_str(" |\n");
    }
    Ok(out.into_bytes())
}

fn split_markdown_row(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let body = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let body = body.strip_suffix('|').unwrap_or(body);
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut chars = body.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            current.push(ch);
            if let Some(next) = chars.next() {
                current.push(next);
            }
        } else if ch == '|' {
            cells.push(current.trim().to_owned());
            current.clear();
        } else {
            current.push(ch);
        }
    }
    cells.push(current.trim().to_owned());
    cells
}

/// Runs `marksheet promote`: explicitly promotes bare CSV, aligned-grid, or
/// Markdown-table input to extended `#!marksheet 0.1` syntax with chosen
/// `pipe` or `csv` block encoding and optional sheet ID/label.
pub(crate) fn promote_workbook(
    path: &Path,
    encoding: BlockDialect,
    sheet_id: Option<SheetId>,
    label: Option<String>,
    output: Option<&Path>,
) -> Result<ExitCode, commands::CliError> {
    let source = commands::read_source(path)?;
    let document = commands::parse_with_extensions(&source);
    if document.parsed.has_errors() || !document.capabilities_complete {
        render::render_human(path, document.parsed.source_bytes(), &document.diagnostics)
            .map_err(commands::CliError::Render)?;
        return Ok(ExitCode::from(1));
    }
    if document.parsed.source_form() == SourceForm::Extended {
        return Err(commands::CliError::InvalidUsage(
            "source is already in extended #!marksheet 0.1 form".to_owned(),
        ));
    }
    let mut workbook = document
        .parsed
        .workbook
        .clone()
        .ok_or(commands::CliError::MissingWorkbook)?;

    let block_encoding = match encoding {
        BlockDialect::Pipe => BlockEncoding::Pipe,
        BlockDialect::Csv => BlockEncoding::Csv,
    };
    if let Some(sheet) = workbook.sheets.first_mut() {
        if let Some(id) = sheet_id {
            sheet.id = id;
        }
        if let Some(custom_label) = label {
            sheet.label = custom_label;
        }
        for item in &mut sheet.items {
            match item {
                SheetItem::Block(block) => block.encoding = block_encoding,
                SheetItem::Table(table) => table.block.encoding = block_encoding,
                _ => {}
            }
        }
    }

    let promoted = match marksheet_syntax::serialize_workbook(&workbook) {
        Ok(bytes) => bytes,
        Err(diagnostics) => {
            render::render_human(path, document.parsed.source_bytes(), &diagnostics)
                .map_err(commands::CliError::Render)?;
            return Ok(ExitCode::from(1));
        }
    };
    let reparsed = commands::parse_with_extensions(&promoted);
    if reparsed.parsed.has_errors() || !reparsed.capabilities_complete {
        render::render_human(path, &promoted, &reparsed.diagnostics)
            .map_err(commands::CliError::Render)?;
        return Ok(ExitCode::from(1));
    }

    let default_target = if output.is_none() && path != Path::new("-") {
        Some(default_promote_output(path))
    } else {
        None
    };
    let effective_output = output.or(default_target.as_deref());
    write_or_stdout(path, effective_output, &promoted, None)?;
    Ok(ExitCode::SUCCESS)
}

fn default_promote_output(input: &Path) -> PathBuf {
    let candidate = input.with_extension("ms");
    if candidate != input {
        return candidate;
    }
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("workbook");
    input.with_file_name(format!("{stem}.promoted.ms"))
}

/// Runs `marksheet init`: scaffolds a ready-to-run `.ms` workbook.
pub(crate) fn init_workbook(
    path: &Path,
    template: InitTemplate,
    force: bool,
) -> Result<ExitCode, commands::CliError> {
    if path != Path::new("-") && path.exists() && !force {
        return Err(commands::CliError::FileExists(path.to_owned()));
    }
    let contents: &[u8] = match template {
        InitTemplate::Budget => TEMPLATE_BUDGET.as_bytes(),
        InitTemplate::Table => TEMPLATE_TABLE.as_bytes(),
        InitTemplate::Minimal => TEMPLATE_MINIMAL.as_bytes(),
    };
    if path == Path::new("-") {
        let mut stdout = io::stdout().lock();
        stdout
            .write_all(contents)
            .map_err(commands::CliError::Render)?;
    } else {
        commands::replace_atomically(path, contents)?;
        render::print_stdout(&format!("Created {}\n", path.display()))
            .map_err(commands::CliError::Render)?;
    }
    Ok(ExitCode::SUCCESS)
}

fn write_or_stdout(
    input_path: &Path,
    output: Option<&Path>,
    bytes: &[u8],
    expected_if_inplace: Option<&[u8]>,
) -> Result<(), commands::CliError> {
    match output {
        Some(out) if out == Path::new("-") => {
            let mut stdout = io::stdout().lock();
            stdout.write_all(bytes).map_err(commands::CliError::Render)
        }
        Some(out) => commands::replace_atomically(out, bytes),
        None if input_path == Path::new("-") => {
            let mut stdout = io::stdout().lock();
            stdout.write_all(bytes).map_err(commands::CliError::Render)
        }
        None => {
            if let Some(expected) = expected_if_inplace {
                if bytes != expected
                    && !commands::replace_atomically_if_current(input_path, bytes, expected)?
                {
                    return Err(commands::CliError::InvalidUsage(format!(
                        "{} changed while alignment was planned; no write performed",
                        input_path.display()
                    )));
                }
                Ok(())
            } else {
                commands::replace_atomically(input_path, bytes)
            }
        }
    }
}

const TEMPLATE_BUDGET: &str = "\
#!marksheet 0.1
@book locale=\"en-US\" timezone=\"UTC\" formula-profile=\"portable-a1@1\"
@use assertions@1

@style header bold=true align=center fill=\"#eef2f6\"
@style money number=currency currency=\"USD\" decimals=2 align=right
@style pct number=percent decimals=1 align=right

@name tax_rate = inputs!F2
@name total_costs = summary!B2
@name after_tax = summary!B4

@sheet inputs \"Inputs\"
@table costs A1 pipe
Item|Unit Cost|Qty|Subtotal
Compute|420|3|
Storage|180|4|
Support|250|2|
@end
@fill costs[Subtotal] =[@Unit Cost]*[@Qty]

@block F1 pipe
Tax Rate
0.20
@end

@apply costs[#Headers] header
@apply costs[Unit Cost] money
@apply costs[Subtotal] money
@apply F2 pct

@sheet summary \"Summary\"
@block A1 pipe
Metric|Value
Total costs|=SUM(costs[Subtotal])
Average item|=AVERAGE(costs[Subtotal])
After tax|=B2*(1-tax_rate)
@end

@apply A1:B1 header
@apply B2:B4 money

@extension assertions@1 \"budget_checks\"
assert B2 = 2480
assert B4 = 1984
@end
";

const TEMPLATE_TABLE: &str = "\
#!marksheet 0.1
@book locale=\"en-US\" timezone=\"UTC\" formula-profile=\"portable-a1@1\"

@style header bold=true align=center
@style money number=currency currency=\"USD\" decimals=2 align=right

@sheet main \"Estimate\"
@table tasks A1 pipe
Task|Hours|Rate|Total
Design|12|150|
Implementation|40|175|
Testing|16|150|
@end
@fill tasks[Total] =[@Hours]*[@Rate]

@block A6 pipe
Grand Total|||=SUM(tasks[Total])
@end

@apply tasks[#Headers] header
@apply tasks[Rate] money
@apply tasks[Total] money
@apply D6 money
";

const TEMPLATE_MINIMAL: &str = "\
Item     │ Qty │ Price │ Total
Design   │  12 │   150 │ =B2*C2
Build    │  40 │   175 │ =B3*C3
Total    │     │       │ =SUM(D2:D3)
";
