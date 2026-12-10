//! Command implementations.
//!
//! This module owns filesystem effects and exit-status policy. Formatting is
//! deliberately parse-first so malformed input is never overwritten.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fmt, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::atomic::{AtomicU64, Ordering},
};

use marksheet_model::{
    ByteSpan, Coordinate, Diagnostic, DiagnosticCode, LabeledSpan, Range, Severity, SheetId,
    TableId,
};

use crate::{CalcOutputFormat, ConversionTarget, DiffOutputFormat, OutputFormat};

pub(crate) struct ConvertOptions<'a> {
    pub(crate) target: ConversionTarget,
    pub(crate) output: Option<&'a Path>,
    pub(crate) sheet: Option<SheetId>,
    pub(crate) label: Option<String>,
    pub(crate) range: Option<Range>,
    pub(crate) table: Option<TableId>,
    pub(crate) anchor: Option<Coordinate>,
    pub(crate) strict: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SourceFormat {
    Marksheet,
    AlignedGrid,
    MarkdownTable,
    Xlsx,
    Csv,
}

struct ConversionSource {
    bytes: Vec<u8>,
    exceeds_limit: bool,
}

pub(crate) struct CliParsedDocument {
    pub(crate) parsed: marksheet_syntax::ParsedDocument,
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) capabilities_complete: bool,
}

/// Runs `marksheet convert` and emits exactly one machine-readable fidelity
/// report. Conversion failures are ordinary exit-one outcomes; filesystem and
/// output-stream failures retain exit two through [`CliError`].
pub(crate) fn convert(path: &Path, options: &ConvertOptions<'_>) -> Result<ExitCode, CliError> {
    let limits = marksheet_convert::ConversionLimits::default();
    let source = read_conversion_source(path, limits.max_input_bytes)?;
    let source_format = source_format(&source.bytes);
    if source.exceeds_limit {
        let error = conversion_error(
            marksheet_convert::ConvertErrorCode::ResourceLimit,
            format!(
                "input exceeds the configured {} byte conversion limit",
                limits.max_input_bytes
            ),
        );
        let report = error.unsupported_report(
            source_format.descriptor(),
            options.target.descriptor(),
            "resource_limit.input_bytes",
        );
        print_conversion_report(&report, options.output == Some(Path::new("-")))?;
        return Ok(ExitCode::from(1));
    }
    if !supported_conversion_pair(source_format, options.target) {
        let error = conversion_error(
            marksheet_convert::ConvertErrorCode::UnsupportedPackage,
            "the requested source and destination format pair is not supported",
        );
        let report = error.unsupported_report(
            source_format.descriptor(),
            options.target.descriptor(),
            "conversion",
        );
        print_conversion_report(&report, options.output == Some(Path::new("-")))?;
        return Ok(ExitCode::from(1));
    }
    let write_to_stdout = options.output == Some(Path::new("-"));
    let output = if write_to_stdout {
        None
    } else {
        let resolved = options.output.map_or_else(
            || default_conversion_output(path, source_format, options.target),
            Path::to_owned,
        );
        if path != Path::new("-") && same_conversion_target(&resolved, path) {
            return Err(CliError::OutputEqualsInput(resolved));
        }
        reject_destination_symlink(&resolved)?;
        Some(resolved)
    };

    let conversion = perform_conversion(source_format, &source.bytes, options);
    let conversion = match conversion {
        Ok(conversion) => conversion,
        Err(failure) => {
            print_conversion_report(&failure.report, write_to_stdout)?;
            return Ok(ExitCode::from(1));
        }
    };

    if conversion.report.fidelity() == marksheet_convert::Fidelity::Unsupported {
        print_conversion_report(&conversion.report, write_to_stdout)?;
        return Ok(ExitCode::from(1));
    }
    // `--strict` refuses to write anything the report already admits is not an
    // exact carry-over. The report is unchanged so the caller can still see
    // precisely which features would have been approximated or omitted.
    if options.strict && conversion.report.fidelity() != marksheet_convert::Fidelity::Lossless {
        print_conversion_report(&conversion.report, write_to_stdout)?;
        return Ok(ExitCode::from(1));
    }
    if let Some(output) = output {
        replace_atomically(&output, &conversion.value)?;
        print_conversion_report(&conversion.report, false)?;
    } else {
        let mut stdout = io::stdout().lock();
        stdout
            .write_all(&conversion.value)
            .map_err(CliError::Render)?;
        print_conversion_report(&conversion.report, true)?;
    }
    Ok(ExitCode::SUCCESS)
}

fn default_conversion_output(
    input: &Path,
    source: SourceFormat,
    target: ConversionTarget,
) -> PathBuf {
    let candidate = input.with_extension(target.extension());
    if !same_conversion_target(&candidate, input) {
        return candidate;
    }
    let tag = match target {
        ConversionTarget::AlignedGrid => Some("aligned"),
        ConversionTarget::MarkdownTable => Some("markdown"),
        ConversionTarget::Marksheet
            if matches!(
                source,
                SourceFormat::AlignedGrid | SourceFormat::MarkdownTable
            ) =>
        {
            Some("promoted")
        }
        _ => None,
    };
    let Some(tag) = tag else {
        return candidate;
    };
    let mut name = input
        .file_stem()
        .unwrap_or_else(|| OsStr::new("workbook"))
        .to_os_string();
    name.push(".");
    name.push(tag);
    name.push(".");
    name.push(target.extension());
    input.with_file_name(name)
}

const fn supported_conversion_pair(source: SourceFormat, target: ConversionTarget) -> bool {
    matches!(
        (source, target),
        (
            SourceFormat::Marksheet
                | SourceFormat::Csv
                | SourceFormat::AlignedGrid
                | SourceFormat::MarkdownTable,
            ConversionTarget::Xlsx
                | ConversionTarget::Csv
                | ConversionTarget::AlignedGrid
                | ConversionTarget::MarkdownTable
        ) | (
            SourceFormat::Xlsx
                | SourceFormat::Csv
                | SourceFormat::AlignedGrid
                | SourceFormat::MarkdownTable,
            ConversionTarget::Marksheet
        )
    )
}

fn perform_conversion(
    source_format: SourceFormat,
    source: &[u8],
    options: &ConvertOptions<'_>,
) -> marksheet_convert::ConversionResult<Vec<u8>> {
    let limits = marksheet_convert::ConversionLimits::default();
    match (source_format, options.target) {
        (
            SourceFormat::Marksheet
            | SourceFormat::Csv
            | SourceFormat::AlignedGrid
            | SourceFormat::MarkdownTable,
            ConversionTarget::Xlsx,
        ) => {
            reject_csv_options(options).map_err(|error| {
                cli_conversion_failure(source_format, options.target, error, options)
            })?;
            let workbook = validated_workbook(source, options.strict).map_err(|error| {
                cli_conversion_failure(source_format, options.target, error, options)
            })?;
            marksheet_convert::export_xlsx(&workbook, limits)
        }
        (
            SourceFormat::Marksheet
            | SourceFormat::Csv
            | SourceFormat::AlignedGrid
            | SourceFormat::MarkdownTable,
            ConversionTarget::Csv,
        ) => {
            let workbook = validated_workbook(source, options.strict).map_err(|error| {
                cli_conversion_failure(source_format, options.target, error, options)
            })?;
            let selection = csv_export_selection(options).map_err(|error| {
                cli_conversion_failure(source_format, options.target, error, options)
            })?;
            let conversion = marksheet_convert::export_csv(&workbook, &selection, limits)?;
            validate_csv_export(&conversion.value).map_err(|error| {
                cli_conversion_failure(source_format, options.target, error, options)
            })?;
            Ok(conversion)
        }
        (
            SourceFormat::Marksheet
            | SourceFormat::Csv
            | SourceFormat::AlignedGrid
            | SourceFormat::MarkdownTable,
            ConversionTarget::AlignedGrid | ConversionTarget::MarkdownTable,
        ) => export_visual_source(source_format, source, options, limits),
        (SourceFormat::Xlsx, ConversionTarget::Marksheet) => {
            reject_csv_options(options).map_err(|error| {
                cli_conversion_failure(source_format, options.target, error, options)
            })?;
            let imported = marksheet_convert::import_xlsx(source, limits)?;
            let value = serialize_imported_workbook(&imported.value).map_err(|error| {
                cli_conversion_failure(source_format, options.target, error, options)
            })?;
            Ok(marksheet_convert::Conversion {
                value,
                report: imported.report,
            })
        }
        (SourceFormat::Csv, ConversionTarget::Marksheet) => {
            let document = parse_with_extensions(source);
            if !has_conversion_selection_options(options) {
                if is_valid_bare_csv_document(&document) {
                    return promote_bare_csv(&document.parsed, limits);
                }
                return Err(invalid_bare_csv_promotion_failure(&document));
            }
            let selection = csv_import_selection(options).map_err(|error| {
                cli_conversion_failure(source_format, options.target, error, options)
            })?;
            let imported = marksheet_convert::import_csv(source, &selection, limits)?;
            let value = serialize_imported_workbook(&imported.value).map_err(|error| {
                cli_conversion_failure(source_format, options.target, error, options)
            })?;
            // A CSV reshape changes the implicit sheet identity. Re-admit the
            // generated source before it can be written, and refuse new
            // evaluation errors such as a now-stale `sheet1!A1` reference.
            // Existing `#CIRC!` and `#NAME?` outcomes keep the established
            // CSV-import policy in both modes. `--strict` remains a report
            // fidelity gate; it does not reject an otherwise lossless import.
            validated_workbook(&value, false).map_err(|error| {
                cli_conversion_failure(source_format, options.target, error, options)
            })?;
            reject_new_evaluation_outcomes(&document, &value).map_err(|error| {
                cli_conversion_failure(source_format, options.target, error, options)
            })?;
            Ok(marksheet_convert::Conversion {
                value,
                report: imported.report,
            })
        }
        (SourceFormat::AlignedGrid, ConversionTarget::Marksheet) => {
            promote_aligned_source(source, options, limits)
        }
        (SourceFormat::MarkdownTable, ConversionTarget::Marksheet) => {
            promote_markdown_source(source, options, limits)
        }
        _ => Err(cli_conversion_failure(
            source_format,
            options.target,
            conversion_error(
                marksheet_convert::ConvertErrorCode::UnsupportedPackage,
                "the requested source and destination format pair is not supported",
            ),
            options,
        )),
    }
}

fn export_visual_source(
    source_format: SourceFormat,
    source: &[u8],
    options: &ConvertOptions<'_>,
    limits: marksheet_convert::ConversionLimits,
) -> marksheet_convert::ConversionResult<Vec<u8>> {
    let source_document = parse_with_extensions(source);
    let workbook = validated_workbook(source, options.strict)
        .map_err(|error| cli_conversion_failure(source_format, options.target, error, options))?;
    let selection = grid_export_selection(source_format, options, &workbook)
        .map_err(|error| cli_conversion_failure(source_format, options.target, error, options))?;
    let conversion = match options.target {
        ConversionTarget::AlignedGrid => {
            marksheet_convert::export_aligned_grid(&workbook, &selection, limits)
        }
        ConversionTarget::MarkdownTable => {
            marksheet_convert::export_markdown_table(&workbook, &selection, limits)
        }
        _ => unreachable!("visual export is called only for a visual target"),
    }?;
    validate_visual_export(&conversion.value, options.target)
        .map_err(|error| cli_conversion_failure(source_format, options.target, error, options))?;
    reject_new_visual_evaluation_outcomes(
        &source_document,
        &workbook,
        &selection,
        &conversion.value,
    )
    .map_err(|error| cli_conversion_failure(source_format, options.target, error, options))?;
    Ok(conversion)
}

fn reject_new_visual_evaluation_outcomes(
    source: &CliParsedDocument,
    workbook: &marksheet_model::Workbook,
    selection: &marksheet_convert::GridExportSelection,
    candidate_source: &[u8],
) -> Result<(), marksheet_convert::ConvertError> {
    let (source_sheet, source_range) = grid_selection_extent(workbook, selection)?;
    let source_workbook = source.parsed.workbook.as_ref().ok_or_else(|| {
        marksheet_convert::ConvertError::invalid_workbook(
            "visual export source did not retain a semantic workbook",
        )
    })?;
    let candidate = parse_with_extensions(candidate_source);
    let candidate_workbook = candidate.parsed.workbook.as_ref().ok_or_else(|| {
        marksheet_convert::ConvertError::invalid_workbook(
            "visual export candidate did not retain a semantic workbook",
        )
    })?;
    let candidate_anchor = csv_item_anchor(candidate_workbook, "visual export candidate")?;

    let mut unresolved = BTreeMap::<String, usize>::new();
    let mut cycles = BTreeMap::<Vec<(u64, u64)>, usize>::new();
    for diagnostic in validate_parsed_formulas(&source.parsed, source_workbook)
        .into_iter()
        .filter(|diagnostic| {
            diagnostic.severity == Severity::Error
                && is_evaluation_outcome(&diagnostic.code)
                && diagnostic.context.as_ref().is_some_and(|context| {
                    context.sheet.as_ref() == Some(&source_sheet)
                        && context.cell.is_some_and(|cell| source_range.contains(cell))
                })
        })
    {
        if diagnostic.code.as_str() == marksheet_calc::UNRESOLVED_REFERENCE_DIAGNOSTIC {
            *unresolved.entry(diagnostic.message).or_default() += 1;
        } else if let Ok(shape) = normalized_cycle_shape(&diagnostic, source_range.start) {
            *cycles.entry(shape).or_default() += 1;
        }
    }

    for diagnostic in validate_parsed_formulas(&candidate.parsed, candidate_workbook)
        .into_iter()
        .filter(|diagnostic| {
            diagnostic.severity == Severity::Error && is_evaluation_outcome(&diagnostic.code)
        })
    {
        if diagnostic.code.as_str() == marksheet_calc::UNRESOLVED_REFERENCE_DIAGNOSTIC {
            if !consume_existing_evaluation_outcome(&mut unresolved, &diagnostic.message) {
                return Err(marksheet_convert::ConvertError::invalid_workbook(format!(
                    "visual export introduced {}: {}",
                    diagnostic.code, diagnostic.message
                )));
            }
        } else if !consume_existing_evaluation_outcome(
            &mut cycles,
            &normalized_cycle_shape(&diagnostic, candidate_anchor)?,
        ) {
            return Err(marksheet_convert::ConvertError::invalid_workbook(format!(
                "visual export introduced {}: {}",
                diagnostic.code, diagnostic.message
            )));
        }
    }
    Ok(())
}

fn grid_selection_extent(
    workbook: &marksheet_model::Workbook,
    selection: &marksheet_convert::GridExportSelection,
) -> Result<(SheetId, Range), marksheet_convert::ConvertError> {
    match selection {
        marksheet_convert::GridExportSelection::Range { sheet, range } => {
            Ok((sheet.clone(), *range))
        }
        marksheet_convert::GridExportSelection::Table { table } => workbook
            .sheets
            .iter()
            .find_map(|sheet| {
                sheet.items.iter().find_map(|item| {
                    let marksheet_model::SheetItem::Table(candidate) = item else {
                        return None;
                    };
                    (candidate.id == *table).then_some((sheet, candidate))
                })
            })
            .ok_or_else(invalid_grid_export_selection)
            .and_then(|(sheet, table)| {
                table
                    .block
                    .footprint()
                    .and_then(marksheet_model::Footprint::range)
                    .map(|range| (sheet.id.clone(), range))
                    .map_err(|error| {
                        marksheet_convert::ConvertError::invalid_workbook(error.to_string())
                    })
            }),
    }
}

fn grid_export_selection(
    source_format: SourceFormat,
    options: &ConvertOptions<'_>,
    workbook: &marksheet_model::Workbook,
) -> Result<marksheet_convert::GridExportSelection, marksheet_convert::ConvertError> {
    if !has_conversion_selection_options(options)
        && matches!(
            source_format,
            SourceFormat::Csv | SourceFormat::AlignedGrid | SourceFormat::MarkdownTable
        )
    {
        let [sheet] = workbook.sheets.as_slice() else {
            return Err(invalid_grid_export_selection());
        };
        let [marksheet_model::SheetItem::Block(block)] = sheet.items.as_slice() else {
            return Err(invalid_grid_export_selection());
        };
        let range = block
            .footprint()
            .and_then(marksheet_model::Footprint::range)
            .map_err(|error| {
                conversion_error(
                    marksheet_convert::ConvertErrorCode::InvalidSelection,
                    error.to_string(),
                )
            })?;
        return Ok(marksheet_convert::GridExportSelection::Range {
            sheet: sheet.id.clone(),
            range,
        });
    }
    if options.label.is_some() || options.anchor.is_some() {
        return Err(invalid_grid_export_selection());
    }
    match (&options.table, &options.sheet, options.range) {
        (Some(table), None, None) => Ok(marksheet_convert::GridExportSelection::Table {
            table: table.clone(),
        }),
        (None, Some(sheet), Some(range)) => Ok(marksheet_convert::GridExportSelection::Range {
            sheet: sheet.clone(),
            range,
        }),
        _ => Err(invalid_grid_export_selection()),
    }
}

/// Bare CSV is itself a Marksheet source form, so a written CSV artifact must
/// still be admitted as that form. The exporter keeps the rich, aligned-grid,
/// and Markdown-table signatures out of the positions that select another
/// form; this gate mirrors [`validate_visual_export`] and refuses an artifact
/// that would nonetheless re-open as a different or invalid document.
fn validate_csv_export(source: &[u8]) -> Result<(), marksheet_convert::ConvertError> {
    let document = parse_with_extensions(source);
    if document.parsed.is_bare_csv()
        && document.parsed.workbook.is_some()
        && !document.parsed.has_errors()
        && document.capabilities_complete
    {
        return Ok(());
    }
    let codes = document
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == Severity::Error)
        .take(8)
        .map(|diagnostic| diagnostic.code.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Err(conversion_error(
        marksheet_convert::ConvertErrorCode::InvalidWorkbook,
        format!("generated CSV did not reparse as a bare CSV document ({codes})"),
    ))
}

fn validate_visual_export(
    source: &[u8],
    target: ConversionTarget,
) -> Result<(), marksheet_convert::ConvertError> {
    let document = parse_with_extensions(source);
    let requested_form = match target {
        ConversionTarget::AlignedGrid => document.parsed.is_aligned_grid(),
        ConversionTarget::MarkdownTable => document.parsed.is_markdown_table(),
        _ => false,
    };
    if requested_form
        && document.parsed.workbook.is_some()
        && !document.parsed.has_errors()
        && document.capabilities_complete
    {
        return Ok(());
    }
    let codes = document
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == Severity::Error)
        .take(8)
        .map(|diagnostic| diagnostic.code.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Err(conversion_error(
        marksheet_convert::ConvertErrorCode::InvalidWorkbook,
        format!("generated visual table did not reparse as the requested source form ({codes})"),
    ))
}

fn promote_aligned_source(
    source: &[u8],
    options: &ConvertOptions<'_>,
    limits: marksheet_convert::ConversionLimits,
) -> marksheet_convert::ConversionResult<Vec<u8>> {
    let document = parse_with_extensions(source);
    // Parser resource exhaustion is terminal and must not be hidden by a
    // later option-shape rejection.
    if document.parsed.resource_limit_exceeded() {
        return Err(invalid_aligned_grid_promotion_failure(&document));
    }
    if has_conversion_selection_options(options) {
        return Err(aligned_grid_promotion_failure(
            marksheet_convert::ConvertError::invalid_selection(
                "aligned-grid promotion does not accept CSV selection options",
            ),
        ));
    }
    if document.parsed.workbook.is_some() && !document.parsed.has_errors() {
        return promote_aligned_grid(&document.parsed, limits);
    }
    Err(invalid_aligned_grid_promotion_failure(&document))
}

fn promote_markdown_source(
    source: &[u8],
    options: &ConvertOptions<'_>,
    limits: marksheet_convert::ConversionLimits,
) -> marksheet_convert::ConversionResult<Vec<u8>> {
    let document = parse_with_extensions(source);
    if document.parsed.resource_limit_exceeded() {
        return Err(invalid_markdown_table_promotion_failure(&document));
    }
    if has_conversion_selection_options(options) {
        return Err(markdown_table_promotion_failure(
            marksheet_convert::ConvertError::invalid_selection(
                "Markdown-table promotion does not accept CSV selection options",
            ),
        ));
    }
    if document.parsed.workbook.is_some() && !document.parsed.has_errors() {
        return promote_markdown_table(&document.parsed, limits);
    }
    Err(invalid_markdown_table_promotion_failure(&document))
}

fn cli_conversion_failure(
    source: SourceFormat,
    target: ConversionTarget,
    error: marksheet_convert::ConvertError,
    options: &ConvertOptions<'_>,
) -> marksheet_convert::ConversionFailure {
    let feature = conversion_error_feature(source, target, error.code, options);
    marksheet_convert::ConversionFailure::new(
        error,
        source.descriptor(),
        target.descriptor(),
        feature,
    )
}

fn serialize_imported_workbook(
    workbook: &marksheet_model::Workbook,
) -> Result<Vec<u8>, marksheet_convert::ConvertError> {
    marksheet_syntax::serialize_workbook(workbook).map_err(|diagnostics| {
        let detail = diagnostics.first().map_or_else(
            || "semantic workbook cannot be serialized".to_owned(),
            |diagnostic| format!("{}: {}", diagnostic.code, diagnostic.message),
        );
        conversion_error(
            marksheet_convert::ConvertErrorCode::InvalidWorkbook,
            format!("imported workbook cannot be serialized as Marksheet: {detail}"),
        )
    })
}

/// Diagnostics that report a *defined evaluation outcome* rather than a broken
/// document. SPEC section 13 gives each of these a runtime error value —
/// `MS2103` evaluates to `#REF!` or `#NAME?`, `MS2303` to `#CIRC!` — and a
/// spreadsheet GUI stores such workbooks happily, so refusing to convert one
/// would leave the importer able to produce a workbook the exporter rejects.
/// `--strict` restores the stricter contract for callers that want it.
///
/// Everything else stays fatal in both modes. A malformed formula (`MS2202`)
/// "makes the document invalid" per section 13.2 rather than becoming a runtime
/// error, and the compile and resource-limit codes mean the calculator could not
/// finish its analysis at all.
fn is_evaluation_outcome(code: &DiagnosticCode) -> bool {
    matches!(
        code.as_str(),
        marksheet_calc::UNRESOLVED_REFERENCE_DIAGNOSTIC | marksheet_calc::FORMULA_CYCLE_DIAGNOSTIC
    )
}

/// A caller-selected CSV import target can change the meaning of a formerly
/// valid bare formula. Preserve established evaluation outcomes, but do not
/// write a reshape that introduces a new one. Formula locations are expected
/// to change after serialization. An unresolved reference's message remains
/// stable and therefore identifies the exact reference; cycle membership is
/// matched by each participant's coordinate relative to the imported item
/// anchor, which survives a sheet rename but detects an unsafe reshape.
fn reject_new_evaluation_outcomes(
    source: &CliParsedDocument,
    candidate_source: &[u8],
) -> Result<(), marksheet_convert::ConvertError> {
    let candidate = parse_with_extensions(candidate_source);
    let source_workbook = source.parsed.workbook.as_ref().ok_or_else(|| {
        marksheet_convert::ConvertError::invalid_workbook(
            "bare CSV source did not retain a semantic workbook",
        )
    })?;
    let candidate_workbook = candidate.parsed.workbook.as_ref().ok_or_else(|| {
        marksheet_convert::ConvertError::invalid_workbook(
            "reshaped CSV did not retain a semantic workbook",
        )
    })?;
    let source_anchor = csv_item_anchor(source_workbook, "bare CSV source")?;
    let candidate_anchor = csv_item_anchor(candidate_workbook, "reshaped CSV")?;

    let mut unresolved = BTreeMap::<String, usize>::new();
    let mut cycles = BTreeMap::<Vec<(u64, u64)>, usize>::new();
    for diagnostic in validate_parsed_formulas(&source.parsed, source_workbook)
        .into_iter()
        .filter(|diagnostic| {
            diagnostic.severity == Severity::Error && is_evaluation_outcome(&diagnostic.code)
        })
    {
        if diagnostic.code.as_str() == marksheet_calc::UNRESOLVED_REFERENCE_DIAGNOSTIC {
            *unresolved.entry(diagnostic.message).or_default() += 1;
        } else {
            *cycles
                .entry(normalized_cycle_shape(&diagnostic, source_anchor)?)
                .or_default() += 1;
        }
    }
    for diagnostic in validate_parsed_formulas(&candidate.parsed, candidate_workbook)
        .into_iter()
        .filter(|diagnostic| {
            diagnostic.severity == Severity::Error && is_evaluation_outcome(&diagnostic.code)
        })
    {
        if diagnostic.code.as_str() == marksheet_calc::UNRESOLVED_REFERENCE_DIAGNOSTIC {
            if !consume_existing_evaluation_outcome(&mut unresolved, &diagnostic.message) {
                return Err(marksheet_convert::ConvertError::invalid_workbook(format!(
                    "CSV reshape introduced {}: {}",
                    diagnostic.code, diagnostic.message
                )));
            }
        } else if !consume_existing_evaluation_outcome(
            &mut cycles,
            &normalized_cycle_shape(&diagnostic, candidate_anchor)?,
        ) {
            return Err(marksheet_convert::ConvertError::invalid_workbook(format!(
                "CSV reshape introduced {}: {}",
                diagnostic.code, diagnostic.message
            )));
        }
    }
    Ok(())
}

fn consume_existing_evaluation_outcome<K: Ord>(existing: &mut BTreeMap<K, usize>, key: &K) -> bool {
    let Some(count) = existing.get_mut(key) else {
        return false;
    };
    if *count == 0 {
        return false;
    }
    *count -= 1;
    true
}

fn csv_item_anchor(
    workbook: &marksheet_model::Workbook,
    description: &str,
) -> Result<Coordinate, marksheet_convert::ConvertError> {
    let [sheet] = workbook.sheets.as_slice() else {
        return Err(marksheet_convert::ConvertError::invalid_workbook(format!(
            "{description} did not contain exactly one sheet"
        )));
    };
    let [item] = sheet.items.as_slice() else {
        return Err(marksheet_convert::ConvertError::invalid_workbook(format!(
            "{description} did not contain exactly one CSV item"
        )));
    };
    match item {
        marksheet_model::SheetItem::Block(block)
        | marksheet_model::SheetItem::Table(marksheet_model::Table { block, .. }) => {
            Ok(block.anchor)
        }
        _ => Err(marksheet_convert::ConvertError::invalid_workbook(format!(
            "{description} did not contain a CSV block or table"
        ))),
    }
}

fn normalized_cycle_shape(
    diagnostic: &Diagnostic,
    anchor: Coordinate,
) -> Result<Vec<(u64, u64)>, marksheet_convert::ConvertError> {
    let primary = diagnostic
        .context
        .as_ref()
        .and_then(|context| context.cell)
        .ok_or_else(|| {
            marksheet_convert::ConvertError::invalid_workbook(
                "cycle diagnostic did not identify its primary cell",
            )
        })?;
    let mut members = BTreeSet::from([relative_cycle_coordinate(primary, anchor)?]);
    for related in &diagnostic.related {
        let label = related.span.label.as_deref().ok_or_else(|| {
            marksheet_convert::ConvertError::invalid_workbook(
                "cycle diagnostic did not identify a related cell",
            )
        })?;
        let (_, coordinate) = label.rsplit_once('!').ok_or_else(|| {
            marksheet_convert::ConvertError::invalid_workbook(
                "cycle diagnostic used an invalid related-cell label",
            )
        })?;
        let coordinate = Coordinate::parse(coordinate).map_err(|error| {
            marksheet_convert::ConvertError::invalid_workbook(format!(
                "cycle diagnostic used an invalid related-cell coordinate: {error}"
            ))
        })?;
        members.insert(relative_cycle_coordinate(coordinate, anchor)?);
    }
    Ok(members.into_iter().collect())
}

fn relative_cycle_coordinate(
    coordinate: Coordinate,
    anchor: Coordinate,
) -> Result<(u64, u64), marksheet_convert::ConvertError> {
    coordinate
        .column
        .checked_sub(anchor.column)
        .zip(coordinate.row.checked_sub(anchor.row))
        .ok_or_else(|| {
            marksheet_convert::ConvertError::invalid_workbook(
                "cycle participant lies outside the imported CSV item",
            )
        })
}

fn validated_workbook(
    source: &[u8],
    strict: bool,
) -> Result<marksheet_model::Workbook, marksheet_convert::ConvertError> {
    let mut document = parse_with_extensions(source);
    if document.parsed.resource_limit_exceeded() {
        let detail = document
            .parsed
            .diagnostics
            .iter()
            .rev()
            .find(|diagnostic| diagnostic.severity == Severity::Error)
            .map_or_else(
                || "configured Marksheet parser limit exceeded".to_owned(),
                |diagnostic| format!("{}: {}", diagnostic.code, diagnostic.message),
            );
        return Err(conversion_error(
            marksheet_convert::ConvertErrorCode::ResourceLimit,
            format!("Marksheet input exceeds a configured parser limit ({detail})"),
        ));
    }
    if document.parsed.has_non_formula_errors() || !document.capabilities_complete {
        let codes = document
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity == Severity::Error)
            .take(8)
            .map(|diagnostic| diagnostic.code.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(conversion_error(
            marksheet_convert::ConvertErrorCode::InvalidWorkbook,
            format!("Marksheet input is incomplete or invalid ({codes})"),
        ));
    }
    let workbook = document.parsed.workbook.take().ok_or_else(|| {
        conversion_error(
            marksheet_convert::ConvertErrorCode::InvalidWorkbook,
            "Marksheet input did not produce a semantic workbook",
        )
    })?;
    let mut formula_diagnostics = document
        .parsed
        .diagnostics
        .iter()
        .filter(|diagnostic| {
            diagnostic.severity == Severity::Error
                && diagnostic.code.as_str() == marksheet_calc::formula::FORMULA_SYNTAX_DIAGNOSTIC
        })
        .cloned()
        .collect::<Vec<_>>();
    formula_diagnostics.extend(validate_parsed_formulas(&document.parsed, &workbook));
    if let Some(diagnostic) = formula_diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == Severity::Error)
        .find(|diagnostic| strict || !is_evaluation_outcome(&diagnostic.code))
    {
        return Err(conversion_error(
            marksheet_convert::ConvertErrorCode::InvalidWorkbook,
            format!(
                "Marksheet formula validation failed ({}: {}){}",
                diagnostic.code,
                diagnostic.message,
                if strict && is_evaluation_outcome(&diagnostic.code) {
                    "; this formula evaluates to a defined error value and is \
                     accepted without --strict"
                } else {
                    ""
                }
            ),
        ));
    }
    Ok(workbook)
}

fn csv_export_selection(
    options: &ConvertOptions<'_>,
) -> Result<marksheet_convert::CsvExportSelection, marksheet_convert::ConvertError> {
    if options.label.is_some() || options.anchor.is_some() {
        return Err(invalid_csv_export_selection());
    }
    match (&options.table, &options.sheet, options.range) {
        (Some(table), None, None) => Ok(marksheet_convert::CsvExportSelection::Table {
            table: table.clone(),
        }),
        (None, Some(sheet), Some(range)) => Ok(marksheet_convert::CsvExportSelection::Range {
            sheet: sheet.clone(),
            range,
        }),
        _ => Err(invalid_csv_export_selection()),
    }
}

fn csv_import_selection(
    options: &ConvertOptions<'_>,
) -> Result<marksheet_convert::CsvImportSelection, marksheet_convert::ConvertError> {
    let (Some(sheet), Some(label)) = (&options.sheet, &options.label) else {
        return Err(missing_csv_import_target());
    };
    if label.is_empty() {
        return Err(missing_csv_import_target());
    }
    match (&options.table, options.anchor, options.range) {
        (Some(table), Some(anchor), None) => Ok(marksheet_convert::CsvImportSelection::Table {
            sheet: sheet.clone(),
            label: label.clone(),
            table: table.clone(),
            anchor,
        }),
        (None, None, Some(range)) => Ok(marksheet_convert::CsvImportSelection::Range {
            sheet: sheet.clone(),
            label: label.clone(),
            range,
        }),
        _ => Err(missing_csv_import_target()),
    }
}

/// Bare CSV already has a complete Marksheet semantic projection. Converting
/// it to the rich form is therefore a source transformation, not a CSV import:
/// the payload must retain its spelling, including record endings and scalar
/// source forms. Selector-free conversion retains the implicit sheet identity;
/// callers that provide a complete selector use the explicit CSV import path.
fn promote_bare_csv(
    document: &marksheet_syntax::ParsedDocument,
    limits: marksheet_convert::ConversionLimits,
) -> marksheet_convert::ConversionResult<Vec<u8>> {
    let value = marksheet_syntax::promote_bare_csv(document).map_err(|error| {
        bare_csv_promotion_failure(marksheet_convert::ConvertError::invalid_workbook(format!(
            "bare CSV promotion failed: {error}"
        )))
    })?;

    if u64::try_from(value.len()).unwrap_or(u64::MAX) > limits.max_output_bytes {
        return Err(bare_csv_promotion_failure(
            marksheet_convert::ConvertError::new(
                marksheet_convert::ConvertErrorCode::OutputLimit,
                "promoted Marksheet exceeds the configured output limit",
            ),
        ));
    }

    // Re-admit the generated rich document, but do not feed the payload to the
    // generic importer merely to construct a report. That importer correctly
    // enforces its narrower portable evaluator profile for semantic imports;
    // a source-preserving profile promotion must retain every syntactically
    // valid bare formula, including runtime-handled unknown functions.
    validate_promoted_marksheet(&value).map_err(bare_csv_promotion_failure)?;
    Ok(marksheet_convert::Conversion {
        value,
        report: marksheet_convert::bare_csv_promotion_report(),
    })
}

fn promote_aligned_grid(
    document: &marksheet_syntax::ParsedDocument,
    limits: marksheet_convert::ConversionLimits,
) -> marksheet_convert::ConversionResult<Vec<u8>> {
    let output_len = marksheet_syntax::aligned_grid_promotion_len(document).map_err(|error| {
        aligned_grid_promotion_failure(marksheet_convert::ConvertError::invalid_workbook(format!(
            "aligned-grid promotion failed: {error}"
        )))
    })?;
    if u64::try_from(output_len).unwrap_or(u64::MAX) > limits.max_output_bytes {
        return Err(aligned_grid_promotion_failure(
            marksheet_convert::ConvertError::new(
                marksheet_convert::ConvertErrorCode::OutputLimit,
                "promoted Marksheet exceeds the configured output limit",
            ),
        ));
    }
    let value = marksheet_syntax::promote_aligned_grid(document).map_err(|error| {
        aligned_grid_promotion_failure(marksheet_convert::ConvertError::invalid_workbook(format!(
            "aligned-grid promotion failed: {error}"
        )))
    })?;
    debug_assert_eq!(value.len(), output_len);
    validate_promoted_marksheet(&value).map_err(aligned_grid_promotion_failure)?;
    Ok(marksheet_convert::Conversion {
        value,
        report: marksheet_convert::aligned_grid_promotion_report(),
    })
}

fn promote_markdown_table(
    document: &marksheet_syntax::ParsedDocument,
    limits: marksheet_convert::ConversionLimits,
) -> marksheet_convert::ConversionResult<Vec<u8>> {
    let output_len = marksheet_syntax::markdown_table_promotion_len(document).map_err(|error| {
        markdown_table_promotion_failure(marksheet_convert::ConvertError::invalid_workbook(
            format!("Markdown-table promotion failed: {error}"),
        ))
    })?;
    if u64::try_from(output_len).unwrap_or(u64::MAX) > limits.max_output_bytes {
        return Err(markdown_table_promotion_failure(
            marksheet_convert::ConvertError::new(
                marksheet_convert::ConvertErrorCode::OutputLimit,
                "promoted Marksheet exceeds the configured output limit",
            ),
        ));
    }
    let value = marksheet_syntax::promote_markdown_table(document).map_err(|error| {
        markdown_table_promotion_failure(marksheet_convert::ConvertError::invalid_workbook(
            format!("Markdown-table promotion failed: {error}"),
        ))
    })?;
    debug_assert_eq!(value.len(), output_len);
    validate_promoted_marksheet(&value).map_err(markdown_table_promotion_failure)?;
    Ok(marksheet_convert::Conversion {
        value,
        report: marksheet_convert::markdown_table_promotion_report(),
    })
}

fn is_valid_bare_csv_document(document: &CliParsedDocument) -> bool {
    document.parsed.is_bare_csv()
        && document.parsed.workbook.is_some()
        && !document.parsed.has_errors()
}

fn invalid_bare_csv_promotion_failure(
    document: &CliParsedDocument,
) -> marksheet_convert::ConversionFailure {
    let codes = document
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == Severity::Error)
        .take(8)
        .map(|diagnostic| diagnostic.code.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if document.parsed.resource_limit_exceeded() {
        return bare_csv_promotion_failure(marksheet_convert::ConvertError::new(
            marksheet_convert::ConvertErrorCode::ResourceLimit,
            format!("bare CSV source exceeds a configured parser limit ({codes})"),
        ));
    }
    let detail = if codes.is_empty() {
        "bare CSV source is incomplete or invalid".to_owned()
    } else {
        format!("bare CSV source is incomplete or invalid ({codes})")
    };
    bare_csv_promotion_failure(marksheet_convert::ConvertError::new(
        marksheet_convert::ConvertErrorCode::InvalidCsv,
        detail,
    ))
}

fn invalid_aligned_grid_promotion_failure(
    document: &CliParsedDocument,
) -> marksheet_convert::ConversionFailure {
    let codes = document
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == Severity::Error)
        .take(8)
        .map(|diagnostic| diagnostic.code.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let code = if document.parsed.resource_limit_exceeded() {
        marksheet_convert::ConvertErrorCode::ResourceLimit
    } else {
        marksheet_convert::ConvertErrorCode::InvalidWorkbook
    };
    aligned_grid_promotion_failure(marksheet_convert::ConvertError::new(
        code,
        format!("aligned-grid source is incomplete or invalid ({codes})"),
    ))
}

fn invalid_markdown_table_promotion_failure(
    document: &CliParsedDocument,
) -> marksheet_convert::ConversionFailure {
    let codes = document
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == Severity::Error)
        .take(8)
        .map(|diagnostic| diagnostic.code.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let code = if document.parsed.resource_limit_exceeded() {
        marksheet_convert::ConvertErrorCode::ResourceLimit
    } else {
        marksheet_convert::ConvertErrorCode::InvalidWorkbook
    };
    markdown_table_promotion_failure(marksheet_convert::ConvertError::new(
        code,
        format!("Markdown-table source is incomplete or invalid ({codes})"),
    ))
}

fn validate_promoted_marksheet(source: &[u8]) -> Result<(), marksheet_convert::ConvertError> {
    let document = parse_with_extensions(source);
    if document.parsed.resource_limit_exceeded() {
        return Err(conversion_error(
            marksheet_convert::ConvertErrorCode::ResourceLimit,
            "promoted Marksheet exceeds a configured parser limit",
        ));
    }
    if document.parsed.workbook.is_some()
        && !document.parsed.has_errors()
        && document.capabilities_complete
    {
        return Ok(());
    }
    let codes = document
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == Severity::Error)
        .take(8)
        .map(|diagnostic| diagnostic.code.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Err(conversion_error(
        marksheet_convert::ConvertErrorCode::InvalidWorkbook,
        format!("promoted Marksheet is incomplete or invalid ({codes})"),
    ))
}

const fn has_conversion_selection_options(options: &ConvertOptions<'_>) -> bool {
    options.sheet.is_some()
        || options.label.is_some()
        || options.range.is_some()
        || options.table.is_some()
        || options.anchor.is_some()
}

fn bare_csv_promotion_failure(
    error: marksheet_convert::ConvertError,
) -> marksheet_convert::ConversionFailure {
    marksheet_convert::ConversionFailure::new(
        error,
        marksheet_convert::FormatDescriptor::csv(),
        marksheet_convert::FormatDescriptor::marksheet_ir(),
        "bare_csv_promotion",
    )
}

fn aligned_grid_promotion_failure(
    error: marksheet_convert::ConvertError,
) -> marksheet_convert::ConversionFailure {
    marksheet_convert::ConversionFailure::new(
        error,
        marksheet_convert::FormatDescriptor::aligned_grid(),
        marksheet_convert::FormatDescriptor::marksheet_ir(),
        "aligned_grid_promotion",
    )
}

fn markdown_table_promotion_failure(
    error: marksheet_convert::ConvertError,
) -> marksheet_convert::ConversionFailure {
    marksheet_convert::ConversionFailure::new(
        error,
        marksheet_convert::FormatDescriptor::markdown_table(),
        marksheet_convert::FormatDescriptor::marksheet_ir(),
        "markdown_table_promotion",
    )
}

fn reject_csv_options(options: &ConvertOptions<'_>) -> Result<(), marksheet_convert::ConvertError> {
    if options.sheet.is_some()
        || options.label.is_some()
        || options.range.is_some()
        || options.table.is_some()
        || options.anchor.is_some()
    {
        return Err(conversion_error(
            marksheet_convert::ConvertErrorCode::InvalidSelection,
            "CSV selection options are only valid when CSV is the source or destination",
        ));
    }
    Ok(())
}

fn invalid_csv_export_selection() -> marksheet_convert::ConvertError {
    conversion_error(
        marksheet_convert::ConvertErrorCode::InvalidSelection,
        "CSV export requires exactly one `--table`, or `--sheet` together with `--range`",
    )
}

fn invalid_grid_export_selection() -> marksheet_convert::ConvertError {
    conversion_error(
        marksheet_convert::ConvertErrorCode::InvalidSelection,
        "visual table export requires exactly `--table`, or `--sheet` with `--range`; an implicit CSV, aligned-grid, or Markdown-table source may omit the selector",
    )
}

fn missing_csv_import_target() -> marksheet_convert::ConvertError {
    marksheet_convert::ConvertError::invalid_selection(
        "CSV import requires `--sheet` and non-empty `--label`, plus either `--range` or `--table` with `--anchor`",
    )
}

fn conversion_error(
    code: marksheet_convert::ConvertErrorCode,
    message: impl Into<String>,
) -> marksheet_convert::ConvertError {
    marksheet_convert::ConvertError::new(code, message)
}

fn conversion_error_feature(
    source: SourceFormat,
    target: ConversionTarget,
    code: marksheet_convert::ConvertErrorCode,
    options: &ConvertOptions<'_>,
) -> &'static str {
    if source == SourceFormat::Csv
        && target == ConversionTarget::Marksheet
        && !has_complete_csv_import_target(options)
    {
        return "csv_import_target";
    }
    match (source, target, code) {
        (
            _,
            ConversionTarget::AlignedGrid | ConversionTarget::MarkdownTable,
            marksheet_convert::ConvertErrorCode::InvalidSelection,
        ) => "tabular_selection",
        (
            SourceFormat::Marksheet
            | SourceFormat::Csv
            | SourceFormat::AlignedGrid
            | SourceFormat::MarkdownTable,
            ConversionTarget::Csv,
            marksheet_convert::ConvertErrorCode::InvalidSelection,
        ) => "csv_selection",
        (
            _,
            _,
            marksheet_convert::ConvertErrorCode::ResourceLimit
            | marksheet_convert::ConvertErrorCode::OutputLimit,
        ) => "resource_limit",
        (_, _, marksheet_convert::ConvertErrorCode::InvalidWorkbook) => "source_workbook",
        _ => "conversion",
    }
}

fn has_complete_csv_import_target(options: &ConvertOptions<'_>) -> bool {
    options.sheet.is_some()
        && options
            .label
            .as_ref()
            .is_some_and(|label| !label.is_empty())
        && matches!(
            (&options.table, options.anchor, options.range),
            (Some(_), Some(_), None) | (None, None, Some(_))
        )
}

fn print_conversion_report(
    report: &marksheet_convert::ConversionReport,
    to_stderr: bool,
) -> Result<(), CliError> {
    let output = serde_json::to_string_pretty(report).map_err(CliError::Serialize)?;
    if to_stderr {
        crate::render::print_stderr(&output).map_err(CliError::Render)
    } else {
        crate::render::print_stdout(&format!("{output}\n")).map_err(CliError::Render)
    }
}

impl SourceFormat {
    fn descriptor(self) -> marksheet_convert::FormatDescriptor {
        match self {
            Self::Marksheet => marksheet_convert::FormatDescriptor::marksheet_ir(),
            Self::AlignedGrid => marksheet_convert::FormatDescriptor::aligned_grid(),
            Self::MarkdownTable => marksheet_convert::FormatDescriptor::markdown_table(),
            Self::Xlsx => marksheet_convert::FormatDescriptor::xlsx(),
            Self::Csv => marksheet_convert::FormatDescriptor::csv(),
        }
    }
}

impl ConversionTarget {
    const fn extension(self) -> &'static str {
        match self {
            Self::Marksheet | Self::AlignedGrid | Self::MarkdownTable => "ms",
            Self::Xlsx => "xlsx",
            Self::Csv => "csv",
        }
    }

    fn descriptor(self) -> marksheet_convert::FormatDescriptor {
        match self {
            Self::Marksheet => marksheet_convert::FormatDescriptor::marksheet_ir(),
            Self::Xlsx => marksheet_convert::FormatDescriptor::xlsx(),
            Self::Csv => marksheet_convert::FormatDescriptor::csv(),
            Self::AlignedGrid => marksheet_convert::FormatDescriptor::aligned_grid(),
            Self::MarkdownTable => marksheet_convert::FormatDescriptor::markdown_table(),
        }
    }
}

/// Selects conversion input semantics from bytes, never a filename extension.
///
/// Successful Marksheet admission always takes priority over ZIP magic: valid
/// bare CSV is allowed to begin with the ZIP signature. A signature only
/// selects the XLSX converter when the Marksheet parser did not produce a
/// valid semantic workbook, preserving normal diagnostics for malformed or
/// binary ZIP packages.
fn source_format(source: &[u8]) -> SourceFormat {
    let document = parse_with_extensions(source);
    let valid_marksheet = document.parsed.workbook.is_some() && !document.parsed.has_errors();
    if valid_marksheet {
        return if document.parsed.is_bare_csv() {
            SourceFormat::Csv
        } else if document.parsed.is_aligned_grid() {
            SourceFormat::AlignedGrid
        } else if document.parsed.is_markdown_table() {
            SourceFormat::MarkdownTable
        } else {
            SourceFormat::Marksheet
        };
    }
    // Markerless table selection is irrevocable even when later rows are
    // malformed. Do not let binary-looking bytes reroute its diagnostics
    // through the XLSX package reader.
    if document.parsed.is_aligned_grid() || document.parsed.is_markdown_table() {
        return if document.parsed.is_aligned_grid() {
            SourceFormat::AlignedGrid
        } else {
            SourceFormat::MarkdownTable
        };
    }
    if is_zip_package(source) {
        return SourceFormat::Xlsx;
    }
    if document.parsed.is_bare_csv() {
        SourceFormat::Csv
    } else if document.parsed.is_aligned_grid() {
        SourceFormat::AlignedGrid
    } else if document.parsed.is_markdown_table() {
        SourceFormat::MarkdownTable
    } else {
        SourceFormat::Marksheet
    }
}

/// ZIP has three legal first-record signatures. OOXML validation remains the
/// converter's responsibility, so malformed ZIP candidates produce its normal
/// structured package diagnostics rather than being misparsed as text.
const fn is_zip_package(source: &[u8]) -> bool {
    matches!(
        source,
        [b'P', b'K', 3, 4, ..] | [b'P', b'K', 5, 6, ..] | [b'P', b'K', 7, 8, ..]
    )
}

fn read_conversion_source(path: &Path, max_bytes: u64) -> Result<ConversionSource, CliError> {
    let read_limit = max_bytes.saturating_add(1);
    let initial_capacity = usize::try_from(max_bytes.min(64 * 1024)).unwrap_or(64 * 1024);
    let mut bytes = Vec::with_capacity(initial_capacity);
    if path == Path::new("-") {
        io::stdin()
            .lock()
            .take(read_limit)
            .read_to_end(&mut bytes)
            .map_err(|source| CliError::Read {
                path: path.to_owned(),
                source,
            })?;
    } else {
        let file = fs::File::open(path).map_err(|source| CliError::Read {
            path: path.to_owned(),
            source,
        })?;
        file.take(read_limit)
            .read_to_end(&mut bytes)
            .map_err(|source| CliError::Read {
                path: path.to_owned(),
                source,
            })?;
    }
    let exceeds_limit = u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_bytes;
    Ok(ConversionSource {
        bytes,
        exceeds_limit,
    })
}

/// Runs `marksheet check`.
pub(crate) fn check(path: &Path, format: OutputFormat) -> Result<ExitCode, CliError> {
    let source = read_source(path)?;
    let diagnostics = diagnostics_for_source(&source);

    crate::render::render(path, &source, &diagnostics, format).map_err(CliError::Render)?;

    Ok(exit_for_diagnostics(&diagnostics))
}

/// Validates in-memory source through the same capability and formula path as
/// `marksheet check`. Editor integrations use this boundary so unsaved buffers
/// never require a second parser implementation.
pub(crate) fn diagnostics_for_source(source: &[u8]) -> Vec<Diagnostic> {
    let document = parse_with_extensions(source);
    let mut diagnostics = document.diagnostics.clone();
    if !document.parsed.has_non_formula_errors() && document.capabilities_complete {
        if let Some(workbook) = document.parsed.workbook.as_ref() {
            diagnostics.extend(validate_parsed_formulas(&document.parsed, workbook));
            sort_and_deduplicate_diagnostics(&mut diagnostics);
        }
    }
    diagnostics
}

/// Validates the calculation-specific portion of an otherwise structurally
/// valid workbook. Syntax lowering already source-locates malformed portable
/// formulas; this whole-workbook pass adds resolution, dependency, and cycle
/// diagnostics without calculating a selected range.
pub(crate) fn validate_formulas(workbook: &marksheet_model::Workbook) -> Vec<Diagnostic> {
    use marksheet_calc::CalcEngine;

    marksheet_calc::ReferenceCalcEngine::new()
        .prepare(workbook, marksheet_calc::CalcLimits::default())
        .diagnostics
}

/// Runs whole-workbook formula compilation after syntax lowering and removes
/// only calculator diagnostics already represented by a source-exact lowering
/// `MS2202`. Other compile diagnostics, including resource failures sharing
/// that code, remain visible.
pub(crate) fn validate_parsed_formulas(
    document: &marksheet_syntax::ParsedDocument,
    workbook: &marksheet_model::Workbook,
) -> Vec<Diagnostic> {
    let mut diagnostics = validate_formulas(workbook);
    filter_duplicate_formula_diagnostics(document, &mut diagnostics);
    diagnostics
}

pub(crate) fn filter_duplicate_formula_diagnostics(
    document: &marksheet_syntax::ParsedDocument,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let lowered = document
        .diagnostics
        .iter()
        .filter(|diagnostic| {
            diagnostic.severity == Severity::Error
                && diagnostic.code.as_str() == marksheet_calc::formula::FORMULA_SYNTAX_DIAGNOSTIC
        })
        .map(|diagnostic| diagnostic.primary.span)
        .collect::<BTreeSet<_>>();
    if lowered.is_empty() {
        return;
    }
    diagnostics.retain(|diagnostic| {
        diagnostic.code.as_str() != marksheet_calc::formula::FORMULA_SYNTAX_DIAGNOSTIC
            || !source_span_index_overlaps(&lowered, diagnostic.primary.span)
    });
}

fn source_span_index_overlaps(index: &BTreeSet<ByteSpan>, candidate: ByteSpan) -> bool {
    if candidate.start >= candidate.end {
        return false;
    }
    // Lowering contributes at most one diagnostic per disjoint authored
    // formula token, so the predecessor is the only possible overlap.
    index
        .range(
            ..ByteSpan {
                start: candidate.end,
                end: 0,
            },
        )
        .next_back()
        .is_some_and(|span| span.end > candidate.start)
}

/// Parses with the exact capabilities installed in this executable, then lets
/// the same registry validate every opaque instance. Keeping this in one
/// function prevents commands from accidentally accepting a workbook under a
/// different extension environment.
pub(crate) fn parse_with_extensions(source: &[u8]) -> CliParsedDocument {
    let registry = marksheet_extensions::ExtensionRegistry::with_assertions();
    let options = cli_parse_options();
    let limits = cli_syntax_limits();
    let parsed = marksheet_syntax::parse_with_options_and_limits(source, &options, &limits);
    let mut diagnostics = parsed.diagnostics.clone();
    let mut capabilities_complete = true;
    if let Some(workbook) = parsed.workbook.as_ref() {
        let report = registry.validate(workbook, &marksheet_extensions::ExtensionLimits::default());
        capabilities_complete = report.capabilities_complete;
        diagnostics.extend(
            report
                .diagnostics
                .into_iter()
                // Availability is already source-located by lowering using
                // this registry's exact capability set. Prefer that narrower
                // declaration-token span over the registry's directive span.
                .filter(|diagnostic| {
                    !matches!(
                        diagnostic.diagnostic.code.as_str(),
                        marksheet_extensions::AVAILABILITY_REQUIRED_DIAGNOSTIC
                            | marksheet_extensions::AVAILABILITY_WARNING_DIAGNOSTIC
                    )
                })
                .map(|diagnostic| diagnostic.diagnostic),
        );
    }
    sort_and_deduplicate_diagnostics(&mut diagnostics);
    CliParsedDocument {
        parsed,
        diagnostics,
        capabilities_complete,
    }
}

/// The bounded parser policy shared by every direct CLI Marksheet command.
///
/// Keeping this in one gateway means source admission and parser admission use
/// the same byte ceiling. Automation routes deliberately retain their own
/// bounded-reader policy and call this parser gateway after admission.
pub(crate) fn cli_syntax_limits() -> marksheet_syntax::SyntaxLimits {
    marksheet_syntax::SyntaxLimits::default()
}

pub(crate) fn cli_parse_options() -> marksheet_syntax::ParseOptions {
    let registry = marksheet_extensions::ExtensionRegistry::with_assertions();
    let supported_extensions = registry
        .capabilities()
        .into_iter()
        .map(|capability| format!("{}@{}", capability.id, capability.major))
        .collect();
    marksheet_syntax::ParseOptions {
        supported_extensions,
    }
}

pub(crate) fn sort_and_deduplicate_diagnostics(diagnostics: &mut Vec<Diagnostic>) {
    diagnostics.sort_by(|left, right| {
        diagnostic_sort_key(left)
            .cmp(&diagnostic_sort_key(right))
            .then_with(|| left.primary.label.cmp(&right.primary.label))
            .then_with(|| left.message.cmp(&right.message))
    });
    diagnostics.dedup_by(|right, left| diagnostic_identity(left) == diagnostic_identity(right));
}

fn diagnostic_sort_key(diagnostic: &Diagnostic) -> (u64, u64, &str, u8) {
    (
        diagnostic.primary.span.start,
        diagnostic.primary.span.end,
        diagnostic.code.as_str(),
        severity_rank(diagnostic.severity),
    )
}

fn diagnostic_identity(diagnostic: &Diagnostic) -> (u64, u64, &str, Severity, &str) {
    (
        diagnostic.primary.span.start,
        diagnostic.primary.span.end,
        diagnostic.code.as_str(),
        diagnostic.severity,
        diagnostic.message.as_str(),
    )
}

const fn severity_rank(severity: Severity) -> u8 {
    match severity {
        Severity::Error => 0,
        Severity::Warning => 1,
        Severity::Info => 2,
    }
}

/// Runs `marksheet calc` for one explicit sheet selection.
pub(crate) fn calculate(
    path: &Path,
    sheet: SheetId,
    range: Range,
    format: CalcOutputFormat,
) -> Result<ExitCode, CliError> {
    use marksheet_calc::engine::CalcEngine;

    let source = read_source(path)?;
    let document = parse_with_extensions(&source);
    if document.parsed.has_non_formula_errors() || !document.capabilities_complete {
        crate::render::render_human(path, document.parsed.source_bytes(), &document.diagnostics)
            .map_err(CliError::Render)?;
        return Ok(ExitCode::from(1));
    }
    let workbook = document
        .parsed
        .workbook
        .as_ref()
        .ok_or(CliError::MissingWorkbook)?;

    let engine = marksheet_calc::engine::ReferenceCalcEngine::new();
    let report = engine.prepare(workbook, marksheet_calc::engine::CalcLimits::default());
    let Some(mut calculation) = report.calculation else {
        let mut diagnostics = document.diagnostics;
        let mut formula_diagnostics = report.diagnostics;
        filter_duplicate_formula_diagnostics(&document.parsed, &mut formula_diagnostics);
        diagnostics.extend(formula_diagnostics);
        sort_and_deduplicate_diagnostics(&mut diagnostics);
        crate::render::render_human(path, document.parsed.source_bytes(), &diagnostics)
            .map_err(CliError::Render)?;
        return Ok(ExitCode::from(1));
    };

    let request = marksheet_calc::engine::CalculationRequest::new(sheet, range);
    let result = engine.calculate(&mut calculation, &request);
    let mut diagnostics = document.diagnostics;
    diagnostics.extend(result.diagnostics.iter().cloned());
    sort_and_deduplicate_diagnostics(&mut diagnostics);
    let expected_cells = range_cell_count(range)?;
    if result.cells.len() as u64 != expected_cells {
        crate::render::render_human(path, document.parsed.source_bytes(), &diagnostics)
            .map_err(CliError::Render)?;
        return Ok(ExitCode::from(1));
    }

    let output = crate::render::format_calculation(&request, &result, format)
        .map_err(CliError::Serialize)?;
    crate::render::print_stdout(&output).map_err(CliError::Render)?;
    if !diagnostics.is_empty() {
        crate::render::render_human(path, document.parsed.source_bytes(), &diagnostics)
            .map_err(CliError::Render)?;
    }

    Ok(exit_for_diagnostics(&diagnostics))
}

/// Runs `marksheet diff`.
///
/// Comparison is intentionally gated on both complete, formula-valid workbook
/// projections. This avoids a tempting but incorrect fallback to source text
/// when one side is malformed or asks for unsupported calculation semantics.
pub(crate) fn diff(
    old_path: &Path,
    new_path: &Path,
    format: DiffOutputFormat,
) -> Result<ExitCode, CliError> {
    let old_source = read_source(old_path)?;
    let new_source = read_source(new_path)?;
    let old = parse_with_extensions(&old_source);
    let new = parse_with_extensions(&new_source);

    let mut diagnostics = Vec::new();
    collect_document_diagnostics(old_path, &old, &mut diagnostics);
    collect_document_diagnostics(new_path, &new, &mut diagnostics);
    if !diagnostics.is_empty() {
        crate::render::render_diff_diagnostics(&diagnostics, format).map_err(CliError::Render)?;
        return Ok(ExitCode::from(1));
    }

    // `collect_document_diagnostics` established that both documents have a
    // complete workbook projection before semantic comparison begins.
    let old_workbook = old
        .parsed
        .workbook
        .as_ref()
        .expect("complete diff input has a workbook projection");
    let new_workbook = new
        .parsed
        .workbook
        .as_ref()
        .expect("complete diff input has a workbook projection");
    let semantic_diff = marksheet_edit::diff::SemanticDiff::between(old_workbook, new_workbook);
    let unsupported: Vec<_> = semantic_diff
        .changes
        .iter()
        .filter_map(|change| match change {
            marksheet_edit::diff::SemanticChange::UnsupportedComparison(issue) => Some(issue),
            _ => None,
        })
        .collect();
    if !unsupported.is_empty() {
        let diagnostics = unsupported
            .into_iter()
            .map(|issue| crate::render::DiffDiagnostic {
                path: old_path,
                source: old.parsed.source_bytes(),
                diagnostic: unsupported_comparison_diagnostic(issue),
            })
            .collect::<Vec<_>>();
        crate::render::render_diff_diagnostics(&diagnostics, format).map_err(CliError::Render)?;
        return Ok(ExitCode::from(1));
    }

    let output =
        crate::render::format_semantic_diff(&semantic_diff, format).map_err(CliError::Serialize)?;
    crate::render::print_stdout(&output).map_err(CliError::Render)?;
    if semantic_diff.is_empty() {
        Ok(ExitCode::SUCCESS)
    } else {
        // Deliberately match conventional `diff`: a real difference is a
        // useful nonzero condition, while I/O and serialization failures are
        // reserved for the top-level exit status 2.
        Ok(ExitCode::from(1))
    }
}

fn collect_document_diagnostics<'a>(
    path: &'a Path,
    document: &'a CliParsedDocument,
    output: &mut Vec<crate::render::DiffDiagnostic<'a>>,
) {
    let incomplete = document.parsed.has_non_formula_errors() || !document.capabilities_complete;
    if incomplete {
        output.extend(
            document
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.severity == Severity::Error)
                .map(|diagnostic| crate::render::DiffDiagnostic {
                    path,
                    source: document.parsed.source_bytes(),
                    diagnostic: diagnostic.clone(),
                }),
        );
    }
    if !incomplete {
        output.extend(
            document
                .diagnostics
                .iter()
                .filter(|diagnostic| {
                    diagnostic.severity == Severity::Error
                        && diagnostic.code.as_str()
                            == marksheet_calc::formula::FORMULA_SYNTAX_DIAGNOSTIC
                })
                .map(|diagnostic| crate::render::DiffDiagnostic {
                    path,
                    source: document.parsed.source_bytes(),
                    diagnostic: diagnostic.clone(),
                }),
        );
        if let Some(workbook) = document.parsed.workbook.as_ref() {
            output.extend(
                validate_parsed_formulas(&document.parsed, workbook)
                    .into_iter()
                    .filter(|diagnostic| diagnostic.severity == Severity::Error)
                    .map(|diagnostic| crate::render::DiffDiagnostic {
                        path,
                        source: document.parsed.source_bytes(),
                        diagnostic,
                    }),
            );
        } else {
            output.push(crate::render::DiffDiagnostic {
                path,
                source: document.parsed.source_bytes(),
                diagnostic: incomplete_projection_diagnostic(),
            });
        }
    }
}

fn incomplete_projection_diagnostic() -> Diagnostic {
    Diagnostic {
        code: DiagnosticCode::new("MS3001").expect("registered diff diagnostic code"),
        severity: Severity::Error,
        message: "input did not produce a complete semantic workbook projection".to_owned(),
        primary: LabeledSpan {
            span: ByteSpan::default(),
            label: None,
        },
        related: Vec::new(),
        context: None,
        suggestion: None,
    }
}

fn unsupported_comparison_diagnostic(
    issue: &marksheet_edit::diff::UnsupportedComparison,
) -> Diagnostic {
    Diagnostic {
        // This diagnostic is emitted only after both parser and formula
        // validation passes succeed. It therefore describes an invariant the
        // semantic diff deliberately refuses to guess about, rather than a
        // source spelling error.
        code: DiagnosticCode::new("MS3001").expect("registered diff diagnostic code"),
        severity: Severity::Error,
        message: format!(
            "semantic comparison unsupported at {:?}: {}",
            issue.scope, issue.explanation
        ),
        primary: LabeledSpan {
            span: ByteSpan::default(),
            label: None,
        },
        related: Vec::new(),
        context: None,
        suggestion: None,
    }
}

fn range_cell_count(range: Range) -> Result<u64, CliError> {
    range
        .width()
        .ok()
        .and_then(|width| range.height().ok()?.checked_mul(width))
        .ok_or(CliError::InvalidRange(range))
}

/// Runs `marksheet fmt`.
pub(crate) fn format(path: &Path, check: bool) -> Result<ExitCode, CliError> {
    reject_symlink(path)?;
    let source = read_source(path)?;
    let document = parse_with_extensions(&source);
    if document.parsed.has_non_formula_errors() || !document.capabilities_complete {
        crate::render::render_human(path, document.parsed.source_bytes(), &document.diagnostics)
            .map_err(CliError::Render)?;
        return Ok(ExitCode::from(1));
    }
    if let Some(workbook) = document.parsed.workbook.as_ref() {
        let mut formula_diagnostics = document
            .parsed
            .diagnostics
            .iter()
            .filter(|diagnostic| {
                diagnostic.severity == Severity::Error
                    && diagnostic.code.as_str()
                        == marksheet_calc::formula::FORMULA_SYNTAX_DIAGNOSTIC
            })
            .cloned()
            .collect::<Vec<_>>();
        formula_diagnostics.extend(validate_parsed_formulas(&document.parsed, workbook));
        if formula_diagnostics
            .iter()
            .any(|diagnostic| diagnostic.severity == Severity::Error)
        {
            crate::render::render_human(path, document.parsed.source_bytes(), &formula_diagnostics)
                .map_err(CliError::Render)?;
            return Ok(ExitCode::from(1));
        }
    }

    let formatted = match marksheet_syntax::canonicalize(&document.parsed) {
        Ok(formatted) => formatted,
        Err(diagnostics) => {
            // This should normally be unreachable after `has_errors`, but the
            // formatter is allowed to reject a document if a future canonical
            // invariant cannot be represented safely.
            crate::render::render_human(path, document.parsed.source_bytes(), &diagnostics)
                .map_err(CliError::Render)?;
            return Ok(ExitCode::from(1));
        }
    };

    if source != formatted {
        if let Err(diagnostics) = validate_human_format_candidate(&formatted) {
            // Render against the candidate bytes: these diagnostics were
            // produced by reparsing the canonical result, which has not been
            // written and can differ in both spans and line structure.
            crate::render::render_human(path, &formatted, &diagnostics)
                .map_err(CliError::Render)?;
            return Ok(ExitCode::from(1));
        }
    }

    if check {
        if source == formatted {
            return Ok(ExitCode::SUCCESS);
        }
        crate::render::print_stderr(&format!("{} is not canonically formatted", path.display()))
            .map_err(CliError::Render)?;
        return Ok(ExitCode::from(1));
    }

    if source != formatted && !replace_atomically_if_current(path, &formatted, &source)? {
        crate::render::print_stderr(&format!(
            "{} changed while canonical formatting was planned; no write performed",
            path.display()
        ))
        .map_err(CliError::Render)?;
        return Ok(ExitCode::from(1));
    }
    Ok(ExitCode::SUCCESS)
}

/// Reapplies the CLI admission gate to a changed canonical candidate before
/// either reporting it as the expected result or replacing the source file.
fn validate_human_format_candidate(source: &[u8]) -> Result<(), Vec<Diagnostic>> {
    let document = parse_with_extensions(source);
    if document.parsed.has_non_formula_errors() || !document.capabilities_complete {
        return Err(document.diagnostics);
    }

    let mut formula_diagnostics = document
        .parsed
        .diagnostics
        .iter()
        .filter(|diagnostic| {
            diagnostic.severity == Severity::Error
                && diagnostic.code.as_str() == marksheet_calc::formula::FORMULA_SYNTAX_DIAGNOSTIC
        })
        .cloned()
        .collect::<Vec<_>>();
    if let Some(workbook) = document.parsed.workbook.as_ref() {
        formula_diagnostics.extend(validate_parsed_formulas(&document.parsed, workbook));
    }
    sort_and_deduplicate_diagnostics(&mut formula_diagnostics);
    if formula_diagnostics
        .iter()
        .any(|diagnostic| diagnostic.severity == Severity::Error)
    {
        Err(formula_diagnostics)
    } else {
        Ok(())
    }
}

pub(crate) fn read_source(path: &Path) -> Result<Vec<u8>, CliError> {
    let maximum = cli_syntax_limits()
        .max_input_bytes
        .expect("the direct CLI parser must retain a finite input limit");
    read_source_prefix(path, maximum)
}

/// Reads a regular source file through a bounded prefix.
///
/// The extra byte is intentional: the parser owns the resource-limit
/// diagnostic, so an oversized source follows the same structured diagnostic
/// path as any other parser limit instead of becoming an unstructured I/O
/// refusal. Accepted sources are returned byte-for-byte unchanged.
fn read_source_prefix(path: &Path, maximum_bytes: usize) -> Result<Vec<u8>, CliError> {
    let read_limit = u64::try_from(maximum_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let initial_capacity = maximum_bytes.saturating_add(1).min(64 * 1024);
    let mut contents = Vec::with_capacity(initial_capacity);
    if path == Path::new("-") {
        io::stdin()
            .lock()
            .take(read_limit)
            .read_to_end(&mut contents)
            .map_err(|source| CliError::Read {
                path: path.to_owned(),
                source,
            })?;
        return Ok(contents);
    }

    let file = fs::File::open(path).map_err(|source| CliError::Read {
        path: path.to_owned(),
        source,
    })?;
    let metadata = file.metadata().map_err(|source| CliError::Read {
        path: path.to_owned(),
        source,
    })?;
    if !metadata.is_file() {
        return Err(CliError::NonRegularFile(path.to_owned()));
    }

    file.take(read_limit)
        .read_to_end(&mut contents)
        .map_err(|source| CliError::Read {
            path: path.to_owned(),
            source,
        })?;
    Ok(contents)
}

/// Reads a regular source file (or standard input when `path` is `-`) only
/// when it fits within `maximum_bytes`.
///
/// Returning `None` lets automation commands report a structured resource
/// refusal without first retaining an oversized source in memory.
pub(crate) fn read_source_bounded(
    path: &Path,
    maximum_bytes: usize,
) -> Result<Option<Vec<u8>>, CliError> {
    if path == Path::new("-") {
        let mut contents = Vec::with_capacity(maximum_bytes.min(64 * 1024));
        io::stdin()
            .lock()
            .take(maximum_bytes as u64 + 1)
            .read_to_end(&mut contents)
            .map_err(|source| CliError::Read {
                path: path.to_owned(),
                source,
            })?;
        return Ok((contents.len() <= maximum_bytes).then_some(contents));
    }
    let file = fs::File::open(path).map_err(|source| CliError::Read {
        path: path.to_owned(),
        source,
    })?;
    let metadata = file.metadata().map_err(|source| CliError::Read {
        path: path.to_owned(),
        source,
    })?;
    if !metadata.is_file() {
        return Err(CliError::NonRegularFile(path.to_owned()));
    }
    if metadata.len() > maximum_bytes as u64 {
        return Ok(None);
    }
    let capacity = usize::try_from(metadata.len()).unwrap_or(maximum_bytes);
    let mut contents = Vec::with_capacity(capacity);
    file.take(maximum_bytes as u64 + 1)
        .read_to_end(&mut contents)
        .map_err(|source| CliError::Read {
            path: path.to_owned(),
            source,
        })?;
    if contents.len() > maximum_bytes {
        Ok(None)
    } else {
        Ok(Some(contents))
    }
}

/// Formatting replaces a directory entry, so following a symlink here would
/// replace the link itself rather than update its target. Refuse early to make
/// that surprising and potentially destructive behavior impossible.
pub(crate) fn reject_symlink(path: &Path) -> Result<(), CliError> {
    let metadata = fs::symlink_metadata(path).map_err(|source| CliError::Read {
        path: path.to_owned(),
        source,
    })?;
    if metadata.file_type().is_symlink() {
        return Err(CliError::SymbolicLink(path.to_owned()));
    }
    Ok(())
}

/// Rechecks the exact local file snapshot immediately before a planned write.
pub(crate) fn source_matches(path: &Path, expected: &[u8]) -> Result<bool, CliError> {
    reject_symlink(path)?;
    read_source_bounded(path, expected.len())
        .map(|current| current.is_some_and(|bytes| bytes == expected))
}

/// Reports whether `output` and `input` name the same on-disk file, so the
/// convert command can refuse to overwrite its own source under a different
/// spelling (a relative path against an absolute one, or a symlinked
/// alias). Plain [`PathBuf`] equality alone misses these: it only catches
/// two arguments that are the literal same string. Canonicalizing resolves
/// `.`/`..` components and symlinks (including a symlinked input) before
/// comparing, which is the property we actually need.
///
/// `input` is expected to already exist, since conversion has already read
/// it by the time this runs. `output` frequently does not exist yet, so its
/// parent directory is canonicalized instead and the file name reattached;
/// this still collapses distinct spellings of an existing sibling while
/// tolerating a destination that has not been created. When canonicalization
/// is not possible for either side, this falls back to the literal
/// comparison: a provable equality (identical path text) is still refused,
/// but the absence of proof is never treated as evidence of identity.
fn same_conversion_target(output: &Path, input: &Path) -> bool {
    if output == input {
        return true;
    }
    match (canonical_identity(output), canonical_identity(input)) {
        (Some(output_id), Some(input_id)) => output_id == input_id,
        _ => false,
    }
}

/// Best-effort canonical identity for `path`: the fully resolved path when
/// `path` itself exists, or its resolved parent joined with the original
/// file name when only the parent exists yet. Returns `None` when neither
/// can be resolved, rather than guessing.
fn canonical_identity(path: &Path) -> Option<PathBuf> {
    if let Ok(resolved) = fs::canonicalize(path) {
        return Some(resolved);
    }
    let file_name = path.file_name()?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent).ok()?;
    Some(parent.join(file_name))
}

fn reject_destination_symlink(path: &Path) -> Result<(), CliError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(CliError::OutputSymbolicLink(path.to_owned()))
        }
        Ok(_) => Ok(()),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(CliError::Read {
            path: path.to_owned(),
            source,
        }),
    }
}

pub(crate) fn exit_for_diagnostics(diagnostics: &[marksheet_model::Diagnostic]) -> ExitCode {
    if diagnostics
        .iter()
        .any(|diagnostic| diagnostic.severity == Severity::Error)
    {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

/// Replaces `path` using a sibling temporary file. On filesystems where rename
/// is atomic within a directory, observers see either the old complete source
/// or the new complete source, never a partially written workbook.
pub(crate) fn replace_atomically(path: &Path, contents: &[u8]) -> Result<(), CliError> {
    replace_atomically_inner(path, contents, None).map(|_| ())
}

/// Atomically replaces `path` only when its current bytes still match the
/// snapshot against which `contents` was planned.
pub(crate) fn replace_atomically_if_current(
    path: &Path,
    contents: &[u8],
    expected: &[u8],
) -> Result<bool, CliError> {
    replace_atomically_inner(path, contents, Some(expected))
}

fn replace_atomically_inner(
    path: &Path,
    contents: &[u8],
    expected: Option<&[u8]>,
) -> Result<bool, CliError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .ok_or_else(|| CliError::InvalidOutputPath(path.to_owned()))?;
    let existing_permissions = fs::metadata(path)
        .ok()
        .map(|metadata| metadata.permissions());
    let (temporary, mut file) = create_temporary_file(parent, file_name)?;

    let write_result = (|| -> io::Result<()> {
        if let Some(permissions) = existing_permissions {
            file.set_permissions(permissions)?;
        }
        file.write_all(contents)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(source) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(CliError::Write {
            path: temporary,
            source,
        });
    }

    if let Some(expected) = expected {
        match source_matches(path, expected) {
            Ok(true) => {}
            Ok(false) => {
                let _ = fs::remove_file(&temporary);
                return Ok(false);
            }
            Err(error) => {
                let _ = fs::remove_file(&temporary);
                return Err(error);
            }
        }
    }

    if let Err(source) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(CliError::Write {
            path: path.to_owned(),
            source,
        });
    }
    Ok(true)
}

fn create_temporary_file(
    parent: &Path,
    file_name: &std::ffi::OsStr,
) -> Result<(PathBuf, fs::File), CliError> {
    static NEXT_TEMPORARY: AtomicU64 = AtomicU64::new(0);
    let file_name = file_name.to_string_lossy();
    for _ in 0..128 {
        let sequence = NEXT_TEMPORARY.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{file_name}.marksheet-{}-{sequence}.tmp",
            std::process::id()
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(source) if source.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(CliError::Write {
                    path: candidate,
                    source,
                });
            }
        }
    }
    Err(CliError::TemporaryPath(parent.to_owned()))
}

#[derive(Debug)]
pub(crate) enum CliError {
    Read {
        path: std::path::PathBuf,
        source: io::Error,
    },
    Render(io::Error),
    Lsp(io::Error),
    Mcp(io::Error),
    Write {
        path: PathBuf,
        source: io::Error,
    },
    InvalidOutputPath(PathBuf),
    TemporaryPath(PathBuf),
    NonRegularFile(PathBuf),
    SymbolicLink(PathBuf),
    OutputSymbolicLink(PathBuf),
    OutputEqualsInput(PathBuf),
    MissingWorkbook,
    InvalidRange(Range),
    InvalidUsage(String),
    FileExists(PathBuf),
    Serialize(serde_json::Error),
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, source } => {
                write!(formatter, "could not read {}: {source}", path.display())
            }
            Self::Render(source) => write!(formatter, "could not write diagnostics: {source}"),
            Self::Lsp(source) => write!(formatter, "language server failed: {source}"),
            Self::Mcp(source) => write!(formatter, "MCP server failed: {source}"),
            Self::Write { path, source } => {
                write!(formatter, "could not write {}: {source}", path.display())
            }
            Self::InvalidOutputPath(path) => {
                write!(
                    formatter,
                    "{} does not name a workbook file",
                    path.display()
                )
            }
            Self::TemporaryPath(path) => write!(
                formatter,
                "could not allocate a temporary formatting file in {}",
                path.display()
            ),
            Self::NonRegularFile(path) => {
                write!(formatter, "{} is not a regular file", path.display())
            }
            Self::SymbolicLink(path) => write!(
                formatter,
                "refusing to format symbolic link {}; format the target directly",
                path.display()
            ),
            Self::OutputSymbolicLink(path) => write!(
                formatter,
                "refusing to replace symbolic-link destination {}",
                path.display()
            ),
            Self::OutputEqualsInput(path) => write!(
                formatter,
                "refusing to overwrite conversion input {}",
                path.display()
            ),
            Self::MissingWorkbook => {
                formatter.write_str("parsed document did not contain a workbook")
            }
            Self::InvalidRange(range) => write!(formatter, "invalid calculation range {range}"),
            Self::InvalidUsage(message) => formatter.write_str(message),
            Self::FileExists(path) => write!(
                formatter,
                "{} already exists; pass --force to overwrite",
                path.display()
            ),
            Self::Serialize(source) => write!(formatter, "could not serialize output: {source}"),
        }
    }
}

impl std::error::Error for CliError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formula_span_index_matches_exact_and_enclosing_origins() {
        let index = BTreeSet::from([ByteSpan { start: 10, end: 15 }]);

        assert!(source_span_index_overlaps(
            &index,
            ByteSpan { start: 10, end: 15 }
        ));
        assert!(source_span_index_overlaps(
            &index,
            ByteSpan { start: 5, end: 20 }
        ));
        assert!(!source_span_index_overlaps(
            &index,
            ByteSpan { start: 15, end: 20 }
        ));
    }

    #[test]
    fn expected_source_guard_refuses_stale_atomic_replacement() {
        let directory =
            std::env::temp_dir().join(format!("marksheet-atomic-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir(&directory).expect("create test directory");
        let path = directory.join("workbook.ms");
        fs::write(&path, b"current").expect("write current source");

        assert!(
            !replace_atomically_if_current(&path, b"replacement", b"stale")
                .expect("stale replacement is a normal refusal")
        );
        assert_eq!(fs::read(&path).expect("read refused source"), b"current");
        assert!(
            replace_atomically_if_current(&path, b"replacement", b"current")
                .expect("matching replacement succeeds")
        );
        assert_eq!(fs::read(&path).expect("read replacement"), b"replacement");
        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn bare_csv_promotion_respects_the_conversion_output_limit() {
        let document = marksheet_syntax::parse(b"value\n");
        let limits = marksheet_convert::ConversionLimits {
            max_output_bytes: 1,
            ..marksheet_convert::ConversionLimits::default()
        };

        let failure = promote_bare_csv(&document, limits).expect_err("promotion must be bounded");

        assert_eq!(
            failure.error.code,
            marksheet_convert::ConvertErrorCode::OutputLimit
        );
        assert_eq!(
            failure.report.fidelity(),
            marksheet_convert::Fidelity::Unsupported
        );
        assert_eq!(failure.report.diagnostics()[0].code, "MS4101");
    }

    #[test]
    fn aligned_grid_promotion_respects_the_conversion_output_limit_before_encoding() {
        let document = marksheet_syntax::parse("A │ B\nquote\"heavy │ value\n".as_bytes());
        let limits = marksheet_convert::ConversionLimits {
            max_output_bytes: 1,
            ..marksheet_convert::ConversionLimits::default()
        };

        let failure =
            promote_aligned_grid(&document, limits).expect_err("promotion must be bounded");

        assert_eq!(
            failure.error.code,
            marksheet_convert::ConvertErrorCode::OutputLimit
        );
        assert_eq!(
            failure.report.fidelity(),
            marksheet_convert::Fidelity::Unsupported
        );
        assert_eq!(failure.report.diagnostics()[0].code, "MS4101");
    }

    #[test]
    fn malformed_aligned_source_keeps_precedence_over_zip_magic() {
        assert_eq!(
            source_format(b"PK\x03\x04 \xE2\x94\x82 B\nonly-one\n"),
            SourceFormat::AlignedGrid
        );
    }

    #[test]
    fn source_prefix_preserves_bytes_and_reads_one_admission_byte() {
        let directory =
            std::env::temp_dir().join(format!("marksheet-source-prefix-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir(&directory).expect("create test directory");
        let path = directory.join("workbook.ms");
        fs::write(&path, b"abcdef").expect("write source");

        assert_eq!(
            read_source_prefix(&path, 3).expect("read bounded prefix"),
            b"abcd"
        );
        assert_eq!(
            read_source_prefix(&path, 6).expect("read accepted source"),
            b"abcdef"
        );
        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn source_prefix_rejects_nonregular_files() {
        let directory = std::env::temp_dir().join(format!(
            "marksheet-source-prefix-directory-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir(&directory).expect("create test directory");

        assert!(matches!(
            read_source_prefix(&directory, 3),
            Err(CliError::NonRegularFile(path)) if path == directory
        ));
        fs::remove_dir_all(directory).expect("remove test directory");
    }
}
