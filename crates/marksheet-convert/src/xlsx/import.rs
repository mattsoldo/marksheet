#![allow(clippy::too_many_lines)] // Streaming state machines mirror workbook, style, and sheet XML.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    ops::Bound::{Excluded, Unbounded},
};

use marksheet_calc::formula::{
    A1Copy, Expr, ExprKind, FormulaRewrite, Literal, ParseLimits, format_formula,
    parse as parse_formula, rewrite_formula,
};
use marksheet_model::{
    Apply, ApplyTarget, Block, Cell, CellError, Color, ColumnGeometry, ColumnRange, Coordinate,
    Fill, FillTarget, FormulaSource, HorizontalAlignment, Name, NameId, NameTarget, NumberFormat,
    Range, RowGeometry, RowRange, Sheet, SheetCoordinate, SheetId, SheetItem, SheetRange, Style,
    StyleId, StyleProperties, Table, TableId, Value, VerticalAlignment, Workbook,
    is_iso_4217_currency_code,
};
use quick_xml::{
    Reader,
    escape::unescape,
    events::{BytesStart, Event},
    name::ResolveResult,
    reader::NsReader,
};
use time::{Date, Duration, Month, PrimitiveDateTime, Time};

use crate::{
    Conversion, ConversionEvent, ConversionFailure, ConversionFeature, ConversionLimits,
    ConversionLocation, ConversionReport, ConversionResult, ConvertError, ConvertErrorCode,
    FormatDescriptor, FormulaDisposition,
    formula_profile::{FormulaProfileError, validate_formula_expression},
    project::effective_column_runs,
};

use super::{
    package::{Package, RelationshipKind},
    structured::{
        ExcelStructuredSelector, StructuredSelectorError, decode_excel_structured_selector,
        render_portable_selector,
    },
    xml::{
        attribute, invalid, is_xml_character, local_name, required_attribute, resource,
        xlsx_location,
    },
};

#[derive(Clone, Debug)]
struct WorkbookSheet {
    label: String,
    relationship: String,
}

#[derive(Clone, Debug)]
struct DefinedName {
    name: String,
    expression: String,
    /// Zero-based workbook sheet index for an XLSX sheet-scoped name.
    /// Marksheet has no local-name model, but retaining the scope lets formula
    /// translation respect Excel's local-first lookup during promotion or
    /// omission.
    local_sheet: Option<usize>,
}

#[derive(Clone, Debug, Default)]
struct WorkbookInfo {
    sheets: Vec<WorkbookSheet>,
    names: Vec<DefinedName>,
    date_1904: bool,
    omitted_features: BTreeSet<String>,
}

#[derive(Clone, Debug)]
struct ImportedCell {
    value: Value,
    style: usize,
    /// Retain whether the OOXML cell carried an `<f>` record even if its
    /// formula was conservatively recovered as a scalar or typed error.
    /// Calculated-column containment may only synthesize a replacement for
    /// such formula-bearing cells; table metadata must not turn unrelated
    /// body values into formulas.
    has_formula: bool,
}

/// Exact and Unicode-folded table-header inventory. Build it once from each
/// table declaration so case-insensitive Excel lookup does not rescan every
/// column for every formula reference.
#[derive(Clone, Debug, Default)]
struct TableHeaderIndex {
    exact: BTreeSet<String>,
    folded: BTreeMap<String, Option<String>>,
}

impl FromIterator<String> for TableHeaderIndex {
    fn from_iter<T: IntoIterator<Item = String>>(iter: T) -> Self {
        let mut headers = Self::default();
        for header in iter {
            let folded = header.to_lowercase();
            match headers.folded.entry(folded) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(Some(header.clone()));
                }
                std::collections::btree_map::Entry::Occupied(mut entry)
                    if entry.get().as_ref() != Some(&header) =>
                {
                    entry.insert(None);
                }
                std::collections::btree_map::Entry::Occupied(_) => {}
            }
            headers.exact.insert(header);
        }
        headers
    }
}

#[derive(Clone, Debug, Default)]
struct WorksheetData {
    cells: BTreeMap<Coordinate, ImportedCell>,
    /// Style-only OOXML cell records do not become authored Marksheet blanks.
    style_only: BTreeMap<Coordinate, usize>,
    columns: Vec<ColumnGeometry>,
    rows: Vec<RowGeometry>,
    table_relationships: Vec<String>,
    omitted_features: BTreeSet<String>,
    formula_count: u64,
}

#[derive(Clone, Copy)]
struct MergeCellsState {
    expected_count: Option<u32>,
    actual_count: u32,
    depth: usize,
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum CellTextState {
    #[default]
    None,
    Value,
    Formula,
    Inline,
}

/// The worksheet elements whose position authorizes the streaming parser to
/// materialize data or topology. Other `SpreadsheetML` content is deliberately
/// retained as opaque, reportable worksheet content.
#[derive(Clone, Copy, Eq, PartialEq)]
enum WorksheetHierarchyElement {
    Worksheet,
    SheetData,
    Row,
    Cell,
    Cols,
    Col,
    TableParts,
    TablePart,
    MergeCells,
    MergeCell,
    Value,
    Formula,
    InlineString,
    RichTextRun,
    PhoneticRun,
    Text,
    Other,
}

#[derive(Default)]
struct CellBuilder {
    coordinate: Option<Coordinate>,
    kind: Option<String>,
    style: usize,
    value: String,
    formula: String,
    inline_text: String,
    has_value: bool,
    has_formula: bool,
    /// Whether the OOXML record originally contained a direct `<f>` child.
    /// `has_formula` may be cleared while routing an unsupported shape through
    /// scalar recovery, but table containment still needs the source fact.
    source_has_formula: bool,
    formula_kind: Option<String>,
    shared_formula_index: Option<u32>,
    shared_formula_range: Option<Range>,
    array_formula_range: Option<Range>,
    data_table_formula_range: Option<Range>,
    text_state: CellTextState,
}

#[derive(Clone)]
struct SharedFormulaMaster {
    coordinate: Coordinate,
    range: Range,
    formula: FormulaSource,
}

#[derive(Clone, Debug)]
struct ImportedTable {
    display_name: String,
    /// Complete OOXML `table@ref`, including any totals rows. This remains
    /// separate from `range` because table topology is an OOXML package
    /// invariant, even where totals rows do not materialize in Marksheet.
    source_range: Range,
    /// Header and data rows only. OOXML includes any totals rows in
    /// `table@ref`, while a Marksheet table has no totals-row region.
    range: Range,
    header_row_count: u32,
    totals_row_count: u32,
    totals_range: Option<Range>,
    headers: Vec<String>,
    calculated: BTreeMap<String, String>,
    omitted_features: BTreeSet<String>,
}

#[derive(Clone, Debug)]
struct TableTopologyEntry {
    range: Range,
    part: String,
    display_name: String,
}

#[derive(Clone, Debug, Default)]
enum PatternFillKind {
    #[default]
    None,
    Solid,
    Unsupported(String),
}

#[derive(Clone, Debug, Default)]
struct FillBuilder {
    pattern: PatternFillKind,
    color: Option<Color>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum StyleSection {
    None,
    NumFmts,
    Fonts,
    Fills,
    CellStyleXfs,
    CellXfs,
    CellStyles,
}

const SPREADSHEETML_NS: &[u8] = b"http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const STRICT_SPREADSHEETML_NS: &[u8] = b"http://purl.oclc.org/ooxml/spreadsheetml/main";
const OFFICE_RELATIONSHIPS_NS: &[u8] =
    b"http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const STRICT_OFFICE_RELATIONSHIPS_NS: &[u8] =
    b"http://purl.oclc.org/ooxml/officeDocument/relationships";
const MARKUP_COMPATIBILITY_NS: &[u8] =
    b"http://schemas.openxmlformats.org/markup-compatibility/2006";
const XML_NS: &[u8] = b"http://www.w3.org/XML/1998/namespace";
/// The largest `decimals` a Draft 0.1 `@style` accepts.
const MAX_STYLE_DECIMALS: usize = 15;

/// Imports supported OOXML into source-independent Marksheet IR.
///
/// The ZIP package and every XML part are fully validated against configured
/// budgets before semantic data is exposed. Unsupported safe parts (for
/// example charts and macros) are ignored with explicit lossy outcomes;
/// external relationships, encryption, and unsafe paths are rejected.
///
/// # Errors
///
/// Returns an error without a partial workbook for malformed packages,
/// external relationships, identifier/range conflicts, and exceeded limits.
pub fn import_xlsx(bytes: &[u8], limits: ConversionLimits) -> ConversionResult<Workbook> {
    import_xlsx_inner(bytes, limits).map_err(|error| {
        let feature = if error.code == ConvertErrorCode::ResourceLimit {
            if error.message.contains("uncompressed") {
                "resource_limit.uncompressed_bytes"
            } else {
                "resource_limit"
            }
        } else {
            "source_xlsx"
        };
        ConversionFailure::new(
            error,
            FormatDescriptor::xlsx(),
            FormatDescriptor::marksheet_ir(),
            feature,
        )
    })
}

fn import_xlsx_inner(
    bytes: &[u8],
    limits: ConversionLimits,
) -> Result<Conversion<Workbook>, ConvertError> {
    let package = Package::open(bytes, limits)?;
    let workbook_part = package.workbook_part().to_owned();
    let workbook_relationships_part = package.relationship_part_name(&workbook_part);
    let mut workbook_info = parse_workbook(
        package.xml_part(&workbook_part, limits)?,
        &workbook_part,
        limits,
    )?;
    if workbook_info.sheets.is_empty() {
        return Err(invalid(&workbook_part, "workbook contains no sheets"));
    }
    if workbook_info.sheets.len() > limits.max_sheets {
        return Err(resource(
            &workbook_part,
            "sheet count exceeds the configured limit",
        ));
    }
    reject_case_insensitive_duplicates(
        workbook_info
            .sheets
            .iter()
            .map(|sheet| sheet.label.as_str()),
        &workbook_part,
        "sheet label",
    )?;

    let mut consumed_parts = BTreeSet::from([
        "[Content_Types].xml".to_owned(),
        "_rels/.rels".to_owned(),
        workbook_part.clone(),
        workbook_relationships_part.clone(),
    ]);

    let workbook_relationships =
        package.required_relationships(&workbook_relationships_part, &workbook_part, limits)?;
    let relationship_map: BTreeMap<_, _> = workbook_relationships
        .iter()
        .map(|relationship| (relationship.id.as_str(), relationship))
        .collect();
    let styles_part = workbook_relationships
        .iter()
        .find(|relationship| relationship.recognized_kind() == Some(RelationshipKind::Styles))
        .map(|relationship| relationship.target.as_str());
    let shared_part = workbook_relationships
        .iter()
        .find(|relationship| {
            relationship.recognized_kind() == Some(RelationshipKind::SharedStrings)
        })
        .map(|relationship| relationship.target.as_str());
    let mut report =
        ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
    record_consumed_part_omissions(
        &workbook_part,
        std::mem::take(&mut workbook_info.omitted_features),
        &mut report,
    );
    let styles_part_name = styles_part.unwrap_or("xl/styles.xml");
    let (style_definitions, default_font) = if let Some(part) = styles_part {
        consumed_parts.insert(part.to_owned());
        let parsed = parse_styles(package.xml_part(part, limits)?, part, limits)?;
        record_consumed_part_omissions(part, parsed.unsupported, &mut report);
        record_dropped_number_formats(part, &parsed.dropped_number_formats, &mut report);
        record_dropped_pattern_fills(part, &parsed.dropped_pattern_fills, &mut report);
        (parsed.definitions, parsed.default_font)
    } else {
        (vec![StyleProperties::default()], StyleProperties::default())
    };
    if style_definitions.len() > limits.max_styles {
        return Err(resource(
            styles_part_name,
            "style count exceeds the configured limit",
        ));
    }
    // OOXML formats every record that names no other cell format with
    // `cellXfs[0]`, and this importer already reads it when interpreting cell
    // values. Marksheet has no workbook-wide default style, so an entry that
    // formats records beyond the workbook's default font is materialized on
    // each imported record rather than dropped. `cellXfs[0]` that merely
    // restates the default font -- which every mainstream writer emits -- is
    // the document's base appearance, not per-record styling; materializing it
    // would put an explicit style on every cell of every ordinary workbook.
    let default_format_is_significant = style_definitions
        .first()
        .is_some_and(|properties| *properties != default_font);
    if !default_format_is_significant && default_font != StyleProperties::default() {
        report.approximate(
            ConversionEvent::new(
                ConversionFeature::Style,
                "the workbook default font is not represented; Marksheet text renders in the host default",
            )
            .at(xlsx_location(styles_part_name, Some("fonts[0]"))),
        );
    }
    // Style identifiers number the styles this import declares, densely from
    // zero, rather than echoing raw cellXfs ordinals. The exporter emits an
    // explicit default format before the declared styles, so ordinal-derived
    // identifiers would shift by one on every export/re-import and the same
    // workbook would never reach a byte-stable round trip.
    let style_index_offset = usize::from(!default_format_is_significant);
    let mut style_interner = ImportedStyleInterner::new(
        style_definitions
            .iter()
            .skip(style_index_offset)
            .cloned()
            .collect(),
    );
    if default_format_is_significant {
        report.approximate(
            ConversionEvent::new(
                ConversionFeature::Style,
                "the XLSX default cell format was applied to every imported cell record because Marksheet has no workbook-wide default style",
            )
            .at(xlsx_location(styles_part_name, Some("cellXfs[0]"))),
        );
    }
    let shared_strings = if let Some(part) = shared_part {
        consumed_parts.insert(part.to_owned());
        let (strings, unsupported) =
            parse_shared_strings(package.xml_part(part, limits)?, part, limits)?;
        record_consumed_part_omissions(part, unsupported, &mut report);
        strings
    } else {
        Vec::new()
    };

    let sheet_ids = derive_sheet_ids(&workbook_info.sheets, &workbook_part, &mut report);
    // Only worksheets are resolvable by label. A chart or dialog sheet is
    // omitted below, so leaving it here would let a formula translate against
    // a sheet that never reaches the destination: the report would claim the
    // formula was translated while the workbook it produced could not be
    // written back out. Leaving it unresolved instead lets the formula degrade
    // to `#REF!`, which is what SPEC section 13.4 requires.
    let sheet_label_ids: BTreeMap<String, SheetId> = workbook_info
        .sheets
        .iter()
        .zip(&sheet_ids)
        .filter(|(sheet, _)| {
            relationship_map
                .get(sheet.relationship.as_str())
                .is_some_and(|relationship| {
                    relationship.recognized_kind() == Some(RelationshipKind::Worksheet)
                })
        })
        .map(|(sheet, id)| (sheet.label.to_lowercase(), id.clone()))
        .collect();
    // Defined names are numbered before any sheet is read because formula
    // bodies have to be translated to the Marksheet spelling of the name they
    // reach, and worksheets are parsed first. `import_names` reuses this
    // assignment, so the two views of a name can never disagree.
    let mut name_ids = assign_name_identifiers(&workbook_info.names)?;
    let mut local_name_ids = assign_local_name_identifiers(
        &workbook_info.names,
        &workbook_info.sheets,
        &name_ids,
        &workbook_part,
    )?;
    // Some valid XLSX name spellings need a generated Marksheet identifier
    // (for example, `My.Sales` becomes `my_sales`). A token that did not
    // resolve to that XLSX name must keep its #NAME semantics rather than
    // becoming a reference merely because it happens to spell the generated
    // destination identifier. Local IDs are all generated for the same reason.
    let generated_name_spellings: BTreeSet<_> = name_ids
        .iter()
        .filter(|(source, id)| *source != id.as_str())
        .map(|(_, id)| id.as_str().to_owned())
        .chain(
            local_name_ids
                .by_sheet
                .iter()
                .flat_map(|names| names.values())
                .map(|name| name.as_str().to_owned()),
        )
        .collect();
    let mut skipped_sheets = BTreeSet::<SheetId>::new();
    let mut table_ids = BTreeSet::new();
    let mut omitted_tables = BTreeSet::new();
    // XLSX table display names share a case-insensitive namespace with every
    // defined name, even if the table itself later degrades to plain cells.
    // Keep the raw package namespace separate from `table_name_map`, which
    // deliberately contains only tables Marksheet can represent.
    let mut raw_table_display_names = BTreeSet::new();
    let mut table_name_map = BTreeMap::<String, TableId>::new();
    let mut table_headers = BTreeMap::<TableId, TableHeaderIndex>::new();
    let mut fill_outcomes = FillOutcomes::new();
    let mut current_row_rewrites = CurrentRowFormulaRewrites::default();
    let mut implicit_intersection_rewrites = ImplicitIntersectionFormulaRewrites::default();
    let mut sheets = Vec::with_capacity(workbook_info.sheets.len());
    let mut total_cells = 0_u64;
    let mut total_formulas = 0_u64;
    let mut total_tables = 0_usize;
    let worksheet_parts: BTreeSet<String> = workbook_relationships
        .iter()
        .filter(|relationship| relationship.recognized_kind() == Some(RelationshipKind::Worksheet))
        .map(|relationship| relationship.target.clone())
        .collect();
    // Formula bodies are streamed before their worksheet tables are
    // materialized, but Excel treats a bare table display name as `[#Data]`.
    // Preflight table names in the same order as the materialization pass so
    // that typed table references stay distinct from a normalized global name
    // that temporarily shares its Marksheet spelling.
    let mut bare_table_names = BTreeMap::<String, TableId>::new();
    let mut preflight_table_ids = BTreeMap::<String, TableId>::new();
    let mut preflight_table_count = 0_usize;
    // A table part belongs to one worksheet. Keep the resolved package part
    // spelling so relationship-target aliases cannot materialize the same
    // table more than once under different relationship IDs.
    let mut table_target_sources = BTreeMap::<String, (String, String)>::new();
    for source_sheet in &workbook_info.sheets {
        let relationship = relationship_map
            .get(source_sheet.relationship.as_str())
            .ok_or_else(|| invalid(&workbook_part, "sheet relationship is unresolved"))?;
        if relationship.recognized_kind() != Some(RelationshipKind::Worksheet) {
            continue;
        }
        let sheet_part = relationship.target.as_str();
        let remaining_table_budget = limits.max_tables.saturating_sub(preflight_table_count);
        let table_relationships = worksheet_table_relationships(
            package.xml_part(sheet_part, limits)?,
            sheet_part,
            remaining_table_budget,
        )?;
        if table_relationships.is_empty() {
            continue;
        }
        let rels_part = package.relationship_part_name(sheet_part);
        let sheet_relationships = package.required_relationships(&rels_part, sheet_part, limits)?;
        let sheet_relationship_map: BTreeMap<_, _> = sheet_relationships
            .iter()
            .map(|relationship| (relationship.id.as_str(), relationship))
            .collect();
        let mut topology = Vec::with_capacity(table_relationships.len());
        for relationship_id in table_relationships {
            let relationship = sheet_relationship_map
                .get(relationship_id.as_str())
                .ok_or_else(|| {
                    invalid(sheet_part, "table relationship is unresolved")
                        .at(xlsx_location(sheet_part, Some(&relationship_id)))
                })?;
            if relationship.recognized_kind() != Some(RelationshipKind::Table) {
                return Err(
                    invalid(sheet_part, "tablePart relationship does not target a table")
                        .at(xlsx_location(sheet_part, Some(&relationship_id))),
                );
            }
            if let Some((first_sheet, first_relationship)) = table_target_sources.insert(
                relationship.target.clone(),
                (sheet_part.to_owned(), relationship_id.clone()),
            ) {
                return Err(ConvertError::new(
                    ConvertErrorCode::InvalidPackage,
                    format!(
                        "tablePart relationship {relationship_id:?} resolves to table target {:?}, which is already used by relationship {first_relationship:?} on worksheet {first_sheet:?}",
                        relationship.target
                    ),
                )
                .at(xlsx_location(&rels_part, Some(&relationship_id))));
            }
            preflight_table_count = preflight_table_count
                .checked_add(1)
                .ok_or_else(|| resource(sheet_part, "workbook table count overflow"))?;
            if preflight_table_count > limits.max_tables {
                return Err(resource(
                    sheet_part,
                    "workbook table count exceeds the configured limit",
                ));
            }
            let table = parse_table(
                package.xml_part(&relationship.target, limits)?,
                &relationship.target,
                limits,
            )?;
            topology.push(TableTopologyEntry {
                range: table.source_range,
                part: relationship.target.clone(),
                display_name: table.display_name,
            });
        }
        reject_overlapping_table_ranges(&topology)?;
        for table in topology {
            let folded_table_name = table.display_name.to_lowercase();
            if !raw_table_display_names.insert(folded_table_name.clone()) {
                return Err(invalid(
                    &table.part,
                    "duplicate case-insensitive table display name",
                ));
            }
            let table_id =
                unique_identifier::<TableId>(&table.display_name, "xlsx_table", &mut table_ids)?;
            bare_table_names.insert(folded_table_name, table_id.clone());
            preflight_table_ids.insert(table.part, table_id);
        }
    }

    for (sheet_index, source_sheet) in workbook_info.sheets.iter().enumerate() {
        let relationship = relationship_map
            .get(source_sheet.relationship.as_str())
            .ok_or_else(|| invalid(&workbook_part, "sheet relationship is unresolved"))?;
        // A workbook may hold chart sheets and dialog sheets alongside its
        // worksheets. They carry no cells, so there is nothing for Marksheet to
        // represent; the sheet is omitted and the rest of the workbook imports.
        if relationship.recognized_kind() != Some(RelationshipKind::Worksheet) {
            report.omit(
                ConversionEvent::new(
                    ConversionFeature::Sheet,
                    format!(
                        "sheet {:?} is not a worksheet and holds no cells",
                        source_sheet.label
                    ),
                )
                .at(xlsx_location(&workbook_part, Some(&source_sheet.label))),
            );
            skipped_sheets.insert(sheet_ids[sheet_index].clone());
            continue;
        }
        let sheet_part = relationship.target.as_str();
        consumed_parts.insert(sheet_part.to_owned());
        // Excel resolves an unqualified name against the current sheet's local
        // scope before the workbook scope. Keeping the two maps separate also
        // avoids cloning every global name once per worksheet.
        let formula_names = FormulaNames {
            sheets: &sheet_label_ids,
            names: &name_ids,
            local_names: &local_name_ids.by_sheet[sheet_index],
            qualified_local_names: &local_name_ids.qualified,
            generated_name_spellings: &generated_name_spellings,
            bare_table_names: &bare_table_names,
        };
        let context = WorksheetParseContext {
            shared_strings: &shared_strings,
            styles: &style_definitions,
            default_format_is_significant,
            sheet_id: &sheet_ids[sheet_index],
            formula_names,
            date_1904: workbook_info.date_1904,
            limits,
        };
        let mut worksheet = parse_worksheet(
            package.xml_part(sheet_part, limits)?,
            sheet_part,
            &context,
            &mut report,
        )?;
        total_formulas = total_formulas
            .checked_add(worksheet.formula_count)
            .ok_or_else(|| resource(sheet_part, "workbook formula count overflow"))?;
        if total_formulas > limits.max_formulas {
            return Err(resource(
                sheet_part,
                "workbook formula count exceeds the configured limit",
            ));
        }
        let worksheet_records = worksheet
            .cells
            .len()
            .checked_add(worksheet.style_only.len())
            .ok_or_else(|| resource(sheet_part, "worksheet cell record count overflow"))?;
        total_cells = total_cells
            .checked_add(u64::try_from(worksheet_records).unwrap_or(u64::MAX))
            .ok_or_else(|| resource(sheet_part, "workbook cell count overflow"))?;
        if total_cells > limits.max_cells {
            return Err(resource(
                sheet_part,
                "workbook cell count exceeds the configured limit",
            ));
        }

        let sheet_relationships = if worksheet.table_relationships.is_empty() {
            Vec::new()
        } else {
            let rels_part = package.relationship_part_name(sheet_part);
            consumed_parts.insert(rels_part.clone());
            package.required_relationships(&rels_part, sheet_part, limits)?
        };
        let sheet_relationship_map: BTreeMap<_, _> = sheet_relationships
            .iter()
            .map(|relationship| (relationship.id.as_str(), relationship))
            .collect();
        let mut imported_tables = Vec::new();
        for relationship_id in &worksheet.table_relationships {
            let relationship = sheet_relationship_map
                .get(relationship_id.as_str())
                .ok_or_else(|| invalid(sheet_part, "table relationship is unresolved"))?;
            if relationship.recognized_kind() != Some(RelationshipKind::Table) {
                return Err(invalid(
                    sheet_part,
                    "tablePart relationship does not target a table",
                ));
            }
            let table = parse_table(
                package.xml_part(&relationship.target, limits)?,
                &relationship.target,
                limits,
            )?;
            consumed_parts.insert(relationship.target.clone());
            imported_tables.push((table, relationship.target.clone()));
        }
        total_tables = total_tables
            .checked_add(imported_tables.len())
            .ok_or_else(|| resource(sheet_part, "workbook table count overflow"))?;
        if total_tables > limits.max_tables {
            return Err(resource(
                sheet_part,
                "workbook table count exceeds the configured limit",
            ));
        }

        // The worksheet is parsed once, while its tables are materialized
        // below. Keep formula provenance indexed once per sheet so an
        // adversarial workbook cannot turn one cell inventory scan into one
        // scan per table.
        let formula_bearing_cells: BTreeSet<_> = worksheet
            .cells
            .iter()
            .filter_map(|(coordinate, cell)| cell.has_formula.then_some(*coordinate))
            .collect();
        let mut table_cells = BTreeSet::new();
        let mut items = Vec::new();
        for (mut table, part) in imported_tables {
            record_consumed_part_omissions(
                &part,
                std::mem::take(&mut table.omitted_features),
                &mut report,
            );
            let folded_table_name = table.display_name.to_lowercase();
            let table_id = preflight_table_ids.get(&part).cloned().ok_or_else(|| {
                ConvertError::new(
                    ConvertErrorCode::Internal,
                    "preflighted XLSX table is missing its destination identifier",
                )
                .at(xlsx_location(&part, None))
            })?;
            if table.header_row_count != 1 {
                if let Some(totals_range) = table.totals_range {
                    replace_current_row_formulas_in_range(
                        &mut worksheet.cells,
                        totals_range,
                        &sheet_ids[sheet_index],
                        limits,
                        &part,
                        &table_id,
                        CurrentRowRewrite::Error(CellError::Value),
                        CurrentRowRewriteReason::Totals,
                        &mut current_row_rewrites,
                    )?;
                }
                replace_current_row_formulas_in_range(
                    &mut worksheet.cells,
                    table.range,
                    &sheet_ids[sheet_index],
                    limits,
                    &part,
                    &table_id,
                    CurrentRowRewrite::SameRowCells {
                        first_column: table.range.start.column,
                        headers: &table.headers,
                    },
                    CurrentRowRewriteReason::HeaderConfiguration,
                    &mut current_row_rewrites,
                )?;
                report.omit(
                    ConversionEvent::new(
                        ConversionFeature::Table,
                        format!(
                            "table {:?} was imported as plain cells because headerRowCount={} cannot be represented by a Marksheet table",
                            table.display_name, table.header_row_count
                        ),
                    )
                    .at(xlsx_location(&part, Some(&table.display_name))),
                );
                omitted_tables.insert(table_id);
                continue;
            }
            // The table part declares its headers, and the worksheet repeats
            // them as cells. Writers do let the two drift -- a numeric or blank
            // header cell under a named column is common in exported
            // workbooks -- so a table that does not agree with its own sheet is
            // dropped back to plain cells rather than failing the workbook. The
            // data still imports; only the table structure is lost.
            let mut headers_agree = true;
            for (offset, expected) in table.headers.iter().enumerate() {
                let column = table
                    .range
                    .start
                    .column
                    .checked_add(u64::try_from(offset).unwrap_or(u64::MAX))
                    .ok_or_else(|| resource(&part, "table header coordinate overflow"))?;
                let coordinate = Coordinate {
                    column,
                    row: table.range.start.row,
                };
                if !matches!(
                    worksheet.cells.get(&coordinate),
                    Some(ImportedCell { value: Value::Text(actual), .. }) if actual == expected
                ) {
                    headers_agree = false;
                    break;
                }
            }
            if !headers_agree {
                if let Some(totals_range) = table.totals_range {
                    replace_current_row_formulas_in_range(
                        &mut worksheet.cells,
                        totals_range,
                        &sheet_ids[sheet_index],
                        limits,
                        &part,
                        &table_id,
                        CurrentRowRewrite::Error(CellError::Value),
                        CurrentRowRewriteReason::Totals,
                        &mut current_row_rewrites,
                    )?;
                }
                replace_current_row_formulas_in_range(
                    &mut worksheet.cells,
                    table.range,
                    &sheet_ids[sheet_index],
                    limits,
                    &part,
                    &table_id,
                    CurrentRowRewrite::SameRowCells {
                        first_column: table.range.start.column,
                        headers: &table.headers,
                    },
                    CurrentRowRewriteReason::HeaderMismatch,
                    &mut current_row_rewrites,
                )?;
                report.omit(
                    ConversionEvent::new(
                        ConversionFeature::Table,
                        format!(
                            "table {:?} was imported as plain cells because its header row does \
                             not match the headers its table part declares",
                            table.display_name
                        ),
                    )
                    .at(xlsx_location(&part, Some(&table.display_name))),
                );
                omitted_tables.insert(table_id);
                continue;
            }
            if table_id.as_str() != table.display_name {
                report.approximate(
                    ConversionEvent::new(
                        ConversionFeature::Table,
                        format!(
                            "XLSX table {:?} was assigned Marksheet ID {table_id}",
                            table.display_name
                        ),
                    )
                    .at(xlsx_location(&part, Some(&table.display_name))),
                );
            }
            table_name_map.insert(folded_table_name, table_id.clone());
            table_headers.insert(table_id.clone(), table.headers.iter().cloned().collect());
            let table_width = table
                .range
                .width()
                .map_err(|error| invalid(&part, &error.to_string()))?;
            let table_height = table
                .range
                .height()
                .map_err(|error| invalid(&part, &error.to_string()))?;
            let table_cell_count = table_width
                .checked_mul(table_height)
                .ok_or_else(|| resource(&part, "table cell count overflow"))?;
            total_cells = total_cells
                .checked_add(table_cell_count)
                .ok_or_else(|| resource(&part, "workbook cell count overflow"))?;
            if total_cells > limits.max_cells {
                return Err(resource(
                    &part,
                    "dense table materialization exceeds the workbook cell limit",
                ));
            }
            let mut cells = rectangular_cells(&worksheet.cells, table.range, limits)?;
            let mut fills = Vec::new();
            for (header, formula) in &table.calculated {
                total_formulas = total_formulas
                    .checked_add(1)
                    .ok_or_else(|| resource(&part, "workbook formula count overflow"))?;
                if total_formulas > limits.max_formulas {
                    return Err(resource(
                        &part,
                        "workbook formula count exceeds the configured limit",
                    ));
                }
                let column_index = table
                    .headers
                    .iter()
                    .position(|candidate| candidate == header)
                    .ok_or_else(|| {
                        invalid(&part, "calculated column has no matching table header")
                    })?;
                if cells.len() == 1 {
                    report.omit(
                        ConversionEvent::new(
                            ConversionFeature::Formula,
                            "header-only calculated column has no Marksheet fill destination",
                        )
                        .at(xlsx_location(&part, Some(header))),
                    );
                    continue;
                }
                let translated = translate_excel_formula(
                    formula,
                    formula_names,
                    limits.max_string_bytes,
                    Some(&table_id),
                )
                .map_err(|()| {
                    resource(
                        &part,
                        "translated formula exceeds the configured formula string limit",
                    )
                })?;
                // A calculated-column body Marksheet cannot parse is unsupported
                // content in one column, not a broken package: the column keeps
                // the values Excel cached and only the @fill is dropped, exactly
                // as for a body that parses but leaves the portable profile.
                let parsed = match translated.selector_error {
                    Some(error) => {
                        report.approximate(
                            ConversionEvent::new(
                                ConversionFeature::Formula,
                                format!(
                                    "calculated-column formula has an unrepresentable Excel structured-reference selector ({error}) and was not converted to @fill"
                                ),
                            )
                            .formula(FormulaDisposition::Replaced)
                            .at(xlsx_location(&part, Some(header))),
                        );
                        continue;
                    }
                    None => match parse_portable_formula(&translated.source, limits) {
                        Ok(parsed) => parsed,
                        Err(error) => {
                            report.approximate(
                            ConversionEvent::new(
                                ConversionFeature::Formula,
                                format!(
                                    "calculated-column formula is outside portable-a1@1 syntax ({error}) and was not converted to @fill"
                                ),
                            )
                            .formula(FormulaDisposition::Replaced)
                            .at(xlsx_location(&part, Some(header))),
                        );
                            continue;
                        }
                    },
                };
                if !formula_references_in_xlsx_grid(&parsed.expression) {
                    return Err(invalid(
                        &part,
                        "calculated-column formula reference exceeds the XLSX grid",
                    ));
                }
                if let Err(error) = validate_formula_expression(&parsed.expression) {
                    report.approximate(
                        ConversionEvent::new(
                            ConversionFeature::Formula,
                            format!(
                                "calculated-column formula is outside the portable profile ({error}) and was not converted to @fill"
                            ),
                        )
                        .formula(FormulaDisposition::Replaced)
                        .at(xlsx_location(&part, Some(header))),
                    );
                    continue;
                }
                // In an Excel calculated column, a bare or qualified column
                // selector can be implicitly intersected with the current row.
                // Marksheet gives a column selector range semantics instead.
                // Keep explicit `[@Header]` selectors, but decline the
                // ambiguous shape rather than creating an exact-looking @fill
                // with a different dependency graph.
                if expression_contains_structured_column(&parsed.expression) {
                    implicit_intersection_rewrites.record_many(
                        &sheet_ids[sheet_index],
                        replace_calculated_column_structured_references(
                            &mut cells,
                            table.range,
                            column_index,
                            &part,
                            limits,
                            &formula_bearing_cells,
                            translated.source.as_str(),
                        )?,
                    );
                    report.approximate(
                        ConversionEvent::new(
                            ConversionFeature::Formula,
                            "calculated-column formula uses an Excel table-column selector with implicit-intersection semantics and was not converted to @fill",
                        )
                        .formula(FormulaDisposition::Replaced)
                        .at(xlsx_location(&part, Some(header))),
                    );
                    continue;
                }
                let formula = FormulaSource::new(translated.source).map_err(|error| {
                    invalid(
                        &part,
                        &format!("invalid calculated-column formula: {error}"),
                    )
                })?;
                let outcome_location = xlsx_location(&part, Some(header));
                let column_offset = u64::try_from(column_index)
                    .map_err(|error| invalid(&part, &error.to_string()))?;
                let body_top = table
                    .range
                    .start
                    .offset(column_offset, 1)
                    .map_err(|error| invalid(&part, &error.to_string()))?;
                let body_bottom = Coordinate::new(body_top.column, table.range.end.row)
                    .map_err(|error| invalid(&part, &error.to_string()))?;
                let fill_outcome = FillOutcome {
                    location: outcome_location.clone(),
                    sheet: sheet_ids[sheet_index].clone(),
                    body: Range::new(body_top, body_bottom),
                };
                let superseded_snapshots: Vec<_> = report
                    .outcomes()
                    .iter()
                    .filter(|outcome| {
                        outcome.feature == "portable_formulas"
                            && outcome.formula == Some(FormulaDisposition::Replaced)
                            && outcome.detail.as_deref().is_some_and(|detail| {
                                detail.starts_with(
                                    "unsupported Excel formula was replaced by its explicit cached scalar snapshot",
                                ) || detail.starts_with(
                                    "multi-cell array formula was replaced by its explicit cached scalar snapshot",
                                )
                            })
                    })
                    .flat_map(|outcome| outcome.locations.iter())
                    .filter(|location| fill_outcome.covers(location))
                    .cloned()
                    .collect();
                // The table's calculated-column declaration owns every body
                // row that the @fill replaces. Withdraw a cached snapshot's
                // formula claim, but preserve other formula-mode evidence
                // (such as array or shared-formula flattening) that still
                // describes the lossy XLSX input after the fill takes over.
                for location in superseded_snapshots {
                    report.retract(ConversionFeature::Formula, |candidate| {
                        *candidate == location
                    });
                    let detail = if matches!(location, ConversionLocation::Range { .. }) {
                        "multi-cell array formula snapshot was superseded by the table calculated-column @fill"
                    } else {
                        "unsupported worksheet body formula result was superseded by the table calculated-column @fill"
                    };
                    report.approximate(
                        ConversionEvent::new(ConversionFeature::Formula, detail)
                            .formula(FormulaDisposition::Replaced)
                            .at(location),
                    );
                }
                // A calculated-column fill replaces every body scalar, not
                // just cells that carried an unsupported formula cache. Any
                // per-cell scalar coercion (including the fictitious 1900
                // serial recovery) would otherwise claim a value that the
                // imported table no longer retains.
                report.retract(ConversionFeature::Cell, |candidate| {
                    fill_outcome.covers(candidate)
                });
                for row in cells.iter_mut().skip(1) {
                    row[column_index] = Cell::new(Value::Blank);
                }
                fills.push(Fill {
                    target: FillTarget::TableColumn {
                        table: table_id.clone(),
                        header: header.clone(),
                    },
                    formula,
                    origin: None,
                });
                fill_outcomes.insert((table_id.clone(), header.clone()), fill_outcome);
                report.exact_event(
                    ConversionEvent::new(
                        ConversionFeature::Formula,
                        "table calculated-column formula was translated to an exact @fill",
                    )
                    .formula(FormulaDisposition::Translated)
                    .at(outcome_location),
                );
            }
            if let Some(totals_range) = table.totals_range {
                replace_current_row_formulas_in_range(
                    &mut worksheet.cells,
                    totals_range,
                    &sheet_ids[sheet_index],
                    limits,
                    &part,
                    &table_id,
                    CurrentRowRewrite::Error(CellError::Value),
                    CurrentRowRewriteReason::Totals,
                    &mut current_row_rewrites,
                )?;
            }
            for row in table.range.start.row..=table.range.end.row {
                for column in table.range.start.column..=table.range.end.column {
                    table_cells.insert(Coordinate { column, row });
                }
            }
            items.push(SheetItem::Table(Table {
                id: table_id.clone(),
                block: Block::new(table.range.start, cells)
                    .map_err(|error| invalid(&part, &error.to_string()))?,
                origin: None,
            }));
            items.extend(fills.into_iter().map(SheetItem::Fill));
            report.exact_event(
                ConversionEvent::new(
                    ConversionFeature::Table,
                    if table.totals_row_count == 0 {
                        "native XLSX table rectangle and ordered headers were imported".to_owned()
                    } else {
                        format!(
                            "native XLSX table header and data rectangle were imported while {} totals row(s) remained ordinary cells",
                            table.totals_row_count
                        )
                    },
                )
                .at(ConversionLocation::table_on_sheet(
                    sheet_ids[sheet_index].clone(),
                    table_id.clone(),
                )),
            );
        }
        for (coordinate, imported) in &worksheet.cells {
            if !table_cells.contains(coordinate) {
                items.push(SheetItem::Block(
                    Block::new(*coordinate, vec![vec![Cell::new(imported.value.clone())]])
                        .map_err(|error| invalid(sheet_part, &error.to_string()))?,
                ));
            }
        }
        for (coordinate, style) in
            styled_cells_in_grid_order(&worksheet, default_format_is_significant)
        {
            if let Some(style_id) =
                style_interner.intern(style - style_index_offset, styles_part_name)?
            {
                items.push(SheetItem::Apply(Apply {
                    target: ApplyTarget::Range(Range::single(coordinate)),
                    styles: vec![style_id],
                    origin: None,
                }));
            }
        }
        for (start, end, width) in effective_column_runs(&worksheet.columns) {
            items.push(SheetItem::ColumnGeometry(ColumnGeometry {
                columns: ColumnRange::new(start, end)
                    .map_err(|error| invalid(sheet_part, &error.to_string()))?,
                width,
                origin: None,
            }));
        }
        items.extend(worksheet.rows.drain(..).map(SheetItem::RowGeometry));
        for feature in worksheet.omitted_features {
            report.omit(
                ConversionEvent::new(
                    ConversionFeature::Other(feature),
                    "worksheet feature is outside the initial Marksheet conversion profile",
                )
                .at(xlsx_location(sheet_part, None)),
            );
        }
        sheets.push(Sheet {
            id: sheet_ids[sheet_index].clone(),
            label: source_sheet.label.clone(),
            items,
            origin: None,
        });
    }

    if sheets.is_empty() {
        return Err(ConvertError::new(
            ConvertErrorCode::UnsupportedPackage,
            "workbook contains no worksheet that Marksheet can represent",
        )
        .at(xlsx_location(&workbook_part, None)));
    }

    implicit_intersection_rewrites.apply(&mut report);
    current_row_rewrites.apply(&mut report);

    let (styles, style_ids) = style_interner.finish(styles_part_name)?;
    for sheet in &mut sheets {
        for item in &mut sheet.items {
            if let SheetItem::Apply(apply) = item {
                for style in &mut apply.styles {
                    *style = style_ids.get(style).cloned().ok_or_else(|| {
                        ConvertError::new(
                            ConvertErrorCode::Internal,
                            "interned XLSX style is missing from its canonical mapping",
                        )
                    })?;
                }
            }
        }
    }
    let retained_table_ids: BTreeSet<_> = table_name_map
        .values()
        .map(|id| id.as_str().to_owned())
        .collect();
    disambiguate_global_name_ids(
        &mut name_ids,
        &local_name_ids,
        &retained_table_ids,
        &mut sheets,
        &workbook_part,
        limits,
    )?;
    disambiguate_local_name_ids(
        &mut local_name_ids,
        &name_ids,
        &retained_table_ids,
        &mut sheets,
        &workbook_part,
        limits,
    )?;
    // Formula spelling is now final: table IDs and both global and local name
    // IDs have been disambiguated, while fills still retain their source
    // locations for fidelity reporting. A current-row selector is only valid
    // in a retained table data row or table-column fill, so normalize any
    // remaining invalid contexts before later omission passes inspect formula
    // references by their final IDs.
    normalize_current_row_formula_contexts(
        &mut sheets,
        &table_headers,
        &fill_outcomes,
        &workbook_part,
        limits,
        &mut report,
    )?;
    let ImportedNames { names, omitted } = import_names(
        &workbook_info.names,
        &name_ids,
        &local_name_ids,
        &workbook_info.sheets,
        &sheet_ids,
        &raw_table_display_names,
        &table_name_map,
        &table_headers,
        &skipped_sheets,
        &workbook_part,
        &mut report,
    )?;
    if !omitted.is_empty() {
        replace_formulas_referencing_omissions(
            &mut sheets,
            OmittedFormulaReferences::Names(&omitted),
            &fill_outcomes,
            limits,
            &mut report,
        )?;
    }
    if !omitted_tables.is_empty() {
        replace_formulas_referencing_omissions(
            &mut sheets,
            OmittedFormulaReferences::Tables(&omitted_tables),
            &fill_outcomes,
            limits,
            &mut report,
        )?;
    }
    let workbook = Workbook {
        styles,
        names,
        sheets,
        ..Workbook::default()
    };

    report.exact_event(ConversionEvent::new(
        ConversionFeature::Sheet,
        "worksheet order and labels were imported",
    ));
    if workbook_info.date_1904 {
        report.exact_event(ConversionEvent::new(
            ConversionFeature::WorkbookSettings,
            "1904 date-system serials were translated to absolute dates and datetimes",
        ));
    }
    report.exact_event(ConversionEvent::new(
        ConversionFeature::Cell,
        "supported sparse XLSX scalar cells were imported",
    ));
    if !workbook.styles.is_empty() {
        report.exact_event(ConversionEvent::new(
            ConversionFeature::Style,
            "supported cell format properties were imported",
        ));
    }
    if workbook.sheets.iter().any(|sheet| {
        sheet.items.iter().any(|item| {
            matches!(
                item,
                SheetItem::ColumnGeometry(_) | SheetItem::RowGeometry(_)
            )
        })
    }) {
        report.exact_event(ConversionEvent::new(
            ConversionFeature::ColumnWidth,
            "column widths and row heights were imported",
        ));
    }
    record_unconsumed_package_content(
        &package,
        &consumed_parts,
        &workbook_part,
        &worksheet_parts,
        limits,
        &mut report,
    )?;
    Ok(Conversion {
        value: workbook,
        report: report.finish(),
    })
}

fn parse_workbook(
    bytes: &[u8],
    part: &str,
    limits: ConversionLimits,
) -> Result<WorkbookInfo, ConvertError> {
    let prepared = prepare_consumed_part(bytes, part)?;
    let bytes = prepared.bytes.as_ref();
    validate_consumed_part_namespaces(bytes, part)?;
    let mut reader = Reader::from_reader(bytes);
    let mut info = WorkbookInfo {
        omitted_features: scan_workbook_unsupported(bytes, part)?,
        ..WorkbookInfo::default()
    };
    prepared.record(
        "unknown_workbook_content",
        "unknown_workbook_content",
        &mut info.omitted_features,
    );
    let mut current_name: Option<String> = None;
    let mut name_text = String::new();
    let mut current_name_scope = None;
    // OOXML sheet IDs and relationship IDs identify the workbook topology,
    // independently of the labels we use to derive Marksheet identifiers.
    // Reject duplicate or malformed source identities before a relationship
    // lookup could silently collapse two `<sheet>` entries onto one target.
    let mut sheet_ids = BTreeSet::new();
    let mut sheet_relationships = BTreeSet::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(element) | Event::Empty(element))
                if local_name(element.name().as_ref()) == b"workbookPr" =>
            {
                info.date_1904 = attribute(&reader, &element, b"date1904", part)?
                    .map(|value| parse_bool(&value, part))
                    .transpose()?
                    .unwrap_or(false);
            }
            Ok(Event::Start(element) | Event::Empty(element))
                if local_name(element.name().as_ref()) == b"sheet" =>
            {
                if info.sheets.len() >= limits.max_sheets {
                    return Err(resource(part, "sheet count exceeds the configured limit"));
                }
                let label = required_attribute(&reader, &element, b"name", part)?;
                if label.len() > limits.max_string_bytes {
                    return Err(resource(part, "sheet label exceeds the string limit"));
                }
                let sheet_id_text =
                    attribute(&reader, &element, b"sheetId", part)?.ok_or_else(|| {
                        invalid(part, "sheet is missing required sheetId attribute")
                            .at(xlsx_location(part, Some("sheetId")))
                    })?;
                let sheet_id = sheet_id_text.parse::<u32>().map_err(|_| {
                    invalid(part, "sheetId is not a valid unsigned integer")
                        .at(xlsx_location(part, Some(&sheet_id_text)))
                })?;
                if sheet_id == 0 {
                    return Err(invalid(part, "sheetId must be a nonzero unsigned integer")
                        .at(xlsx_location(part, Some(&sheet_id_text))));
                }
                if !sheet_ids.insert(sheet_id) {
                    return Err(invalid(part, "duplicate sheetId")
                        .at(xlsx_location(part, Some(&sheet_id_text))));
                }
                let relationship = required_attribute(&reader, &element, b"id", part)?;
                if !sheet_relationships.insert(relationship.clone()) {
                    return Err(invalid(part, "duplicate sheet relationship identifier")
                        .at(xlsx_location(part, Some(&relationship))));
                }
                info.sheets.push(WorkbookSheet {
                    label,
                    relationship,
                });
            }
            // A defined name cannot contain another one. Rejecting the nested
            // open, rather than silently overwriting the outer declaration and
            // failing later on the unbalanced close, keeps the self-closing and
            // expanded spellings answering for nesting alike.
            Ok(Event::Start(element)) if local_name(element.name().as_ref()) == b"definedName" => {
                if current_name.is_some() {
                    return Err(invalid(part, "nested definedName elements are invalid"));
                }
                let (name, local_sheet) = parse_defined_name_header(&reader, &element, part)?;
                current_name_scope = local_sheet;
                current_name = Some(name);
                name_text.clear();
            }
            // `<definedName name="Foo"/>` declares the same empty target as
            // `<definedName name="Foo"></definedName>`. Both spellings have to
            // reach the name importer, which reports the unrepresentable
            // target, rather than dropping the declaration unreported.
            Ok(Event::Empty(element)) if local_name(element.name().as_ref()) == b"definedName" => {
                if current_name.is_some() {
                    return Err(invalid(part, "nested definedName elements are invalid"));
                }
                let (name, local_sheet) = parse_defined_name_header(&reader, &element, part)?;
                info.names.push(DefinedName {
                    name,
                    expression: String::new(),
                    local_sheet,
                });
            }
            Ok(Event::Text(text)) if current_name.is_some() => {
                append_text(&mut name_text, &text, part, limits)?;
            }
            Ok(Event::GeneralRef(reference)) if current_name.is_some() => {
                append_reference(&mut name_text, &reference, part, limits)?;
            }
            Ok(Event::End(element)) if local_name(element.name().as_ref()) == b"definedName" => {
                let name = current_name
                    .take()
                    .ok_or_else(|| invalid(part, "definedName closes without opening"))?;
                info.names.push(DefinedName {
                    name,
                    expression: name_text.clone(),
                    local_sheet: current_name_scope.take(),
                });
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => return Err(invalid(part, &format!("malformed workbook XML: {error}"))),
        }
    }
    Ok(info)
}

/// Reads the identity a `<definedName>` declares. Shared by the paired and
/// self-closing spellings so both agree on the attribute order they validate.
fn parse_defined_name_header(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    part: &str,
) -> Result<(String, Option<usize>), ConvertError> {
    let local_sheet = attribute(reader, element, b"localSheetId", part)?
        .map(|value| {
            value
                .parse::<usize>()
                .map_err(|_| invalid(part, "definedName localSheetId is invalid"))
        })
        .transpose()?;
    let name = required_attribute(reader, element, b"name", part)?;
    Ok((name, local_sheet))
}

fn scan_workbook_unsupported(bytes: &[u8], part: &str) -> Result<BTreeSet<String>, ConvertError> {
    let mut reader = Reader::from_reader(bytes);
    let mut unsupported = BTreeSet::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(element) | Event::Empty(element)) => {
                let qualified_name = element.name();
                let name = local_name(qualified_name.as_ref());
                let allowed_attributes: &[&[u8]] = match name {
                    b"workbookPr" => &[b"date1904"],
                    b"sheet" => &[b"name", b"sheetId", b"id", b"state"],
                    b"definedName" => &[b"name", b"localSheetId"],
                    b"calcPr" => &[b"calcId", b"fullCalcOnLoad", b"forceFullCalc"],
                    _ => &[],
                };
                match name {
                    b"workbookViews" | b"workbookView" => {
                        unsupported.insert("workbook_views".to_owned());
                    }
                    b"workbook" | b"workbookPr" | b"sheets" | b"sheet" | b"definedNames"
                    | b"definedName" | b"calcPr" => {}
                    _ => {
                        unsupported.insert("unknown_workbook_content".to_owned());
                    }
                }
                if name == b"sheet"
                    && attribute(&reader, &element, b"state", part)?
                        .is_some_and(|state| state != "visible")
                {
                    unsupported.insert("sheet_visibility".to_owned());
                }
                if name == b"calcPr" {
                    let calc_id = attribute(&reader, &element, b"calcId", part)?;
                    let full_calc = attribute(&reader, &element, b"fullCalcOnLoad", part)?
                        .map(|value| parse_bool(&value, part))
                        .transpose()?;
                    let force_full_calc = attribute(&reader, &element, b"forceFullCalc", part)?
                        .map(|value| parse_bool(&value, part))
                        .transpose()?;
                    if calc_id.as_deref() != Some("0")
                        || full_calc != Some(true)
                        || force_full_calc != Some(true)
                    {
                        unsupported.insert("workbook_calculation_properties".to_owned());
                    }
                }
                if element_has_unsupported_attributes(&element, allowed_attributes, part)? {
                    unsupported.insert("unsupported_workbook_attributes".to_owned());
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => {
                return Err(invalid(
                    part,
                    &format!("malformed workbook XML during feature inventory: {error}"),
                ));
            }
        }
    }
    Ok(unsupported)
}

fn parse_shared_strings(
    bytes: &[u8],
    part: &str,
    limits: ConversionLimits,
) -> Result<(Vec<String>, BTreeSet<String>), ConvertError> {
    let prepared = prepare_consumed_part(bytes, part)?;
    let bytes = prepared.bytes.as_ref();
    validate_consumed_part_namespaces(bytes, part)?;
    let mut reader = Reader::from_reader(bytes);
    let mut strings = Vec::new();
    let mut unsupported = scan_shared_string_unsupported(bytes, part)?;
    prepared.record(
        "xlsx_shared_string_unknown_content",
        "xlsx_shared_string_unknown_content",
        &mut unsupported,
    );
    let mut current: Option<String> = None;
    let mut inside_text = false;
    // A phonetic run annotates the adjacent visible spelling; it is not part
    // of the cell value. Keep its nested `<t>` out of the flattened string.
    let mut phonetic_run_depth = 0_usize;
    loop {
        match reader.read_event() {
            // A shared string cannot contain another one. Rejecting the nested
            // open, rather than only the unbalanced close it used to produce,
            // keeps `<si/>` and `<si></si>` answering for nesting alike.
            Ok(Event::Start(element)) if local_name(element.name().as_ref()) == b"si" => {
                if current.is_some() {
                    return Err(invalid(part, "nested shared string elements are invalid"));
                }
                current = Some(String::new());
            }
            // `<si/>` is a valid empty shared string. It still occupies an
            // index, so skipping it would shift every later string onto the
            // wrong cell.
            Ok(Event::Empty(element)) if local_name(element.name().as_ref()) == b"si" => {
                if current.is_some() {
                    return Err(invalid(part, "nested shared string elements are invalid"));
                }
                push_shared_string(&mut strings, "", &mut unsupported, part, limits)?;
            }
            Ok(Event::Start(element)) if local_name(element.name().as_ref()) == b"t" => {
                inside_text = phonetic_run_depth == 0;
            }
            Ok(Event::Start(element)) if local_name(element.name().as_ref()) == b"rPh" => {
                phonetic_run_depth = phonetic_run_depth
                    .checked_add(1)
                    .ok_or_else(|| resource(part, "shared-string phonetic nesting overflow"))?;
                unsupported.insert("xlsx_shared_string_phonetics".to_owned());
            }
            Ok(Event::Start(element) | Event::Empty(element))
                if matches!(local_name(element.name().as_ref()), b"r" | b"rPr") =>
            {
                unsupported.insert("xlsx_shared_string_rich_text".to_owned());
            }
            Ok(Event::Start(element) | Event::Empty(element))
                if matches!(local_name(element.name().as_ref()), b"rPh" | b"phoneticPr") =>
            {
                unsupported.insert("xlsx_shared_string_phonetics".to_owned());
            }
            Ok(Event::Text(text)) if inside_text => {
                if let Some(current) = &mut current {
                    append_text(current, &text, part, limits)?;
                }
            }
            Ok(Event::CData(text)) if inside_text => {
                if let Some(current) = &mut current {
                    append_cdata(current, &text, part, limits)?;
                }
            }
            Ok(Event::GeneralRef(reference)) if inside_text => {
                if let Some(current) = &mut current {
                    append_reference(current, &reference, part, limits)?;
                }
            }
            Ok(Event::End(element)) if local_name(element.name().as_ref()) == b"t" => {
                inside_text = false;
            }
            Ok(Event::End(element)) if local_name(element.name().as_ref()) == b"rPh" => {
                phonetic_run_depth = phonetic_run_depth
                    .checked_sub(1)
                    .ok_or_else(|| invalid(part, "phonetic run closes without opening"))?;
            }
            Ok(Event::End(element)) if local_name(element.name().as_ref()) == b"si" => {
                let text = current
                    .take()
                    .ok_or_else(|| invalid(part, "shared string closes without opening"))?;
                push_shared_string(&mut strings, &text, &mut unsupported, part, limits)?;
            }
            Ok(Event::DocType(_)) => {
                return Err(ConvertError::new(
                    ConvertErrorCode::UnsupportedPackage,
                    "DOCTYPE is not accepted in shared strings",
                ));
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => {
                return Err(invalid(
                    part,
                    &format!("malformed shared strings XML: {error}"),
                ));
            }
        }
    }
    Ok((strings, unsupported))
}

/// Appends one completed shared string, whatever spelling declared it, so the
/// normalization, line-ending evidence, and count limit apply to every entry.
fn push_shared_string(
    strings: &mut Vec<String>,
    text: &str,
    unsupported: &mut BTreeSet<String>,
    part: &str,
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    if text.contains('\r') {
        unsupported.insert("xlsx_text_line_endings".to_owned());
    }
    strings.push(normalize_cell_text(text).into_owned());
    if strings.len() > limits.max_shared_strings {
        return Err(resource(
            part,
            "shared string count exceeds the configured limit",
        ));
    }
    Ok(())
}

fn scan_shared_string_unsupported(
    bytes: &[u8],
    part: &str,
) -> Result<BTreeSet<String>, ConvertError> {
    let mut reader = Reader::from_reader(bytes);
    let mut unsupported = BTreeSet::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(element) | Event::Empty(element)) => {
                let qualified_name = element.name();
                let name = local_name(qualified_name.as_ref());
                let allowed_attributes: &[&[u8]] = match name {
                    b"sst" => &[b"count", b"uniqueCount"],
                    b"t" => &[b"space"],
                    _ => &[],
                };
                // `<t>` is the shared-string part's `xml:space` carrier, and it
                // answers to the same rule as a worksheet `<t>` or `<f>`.
                if name == b"t" {
                    validate_xml_space(&reader, &element, part)?;
                }
                match name {
                    b"r" | b"rPr" | b"b" | b"i" | b"u" | b"strike" | b"sz" | b"color"
                    | b"rFont" | b"family" | b"scheme" | b"vertAlign" => {
                        unsupported.insert("xlsx_shared_string_rich_text".to_owned());
                    }
                    b"rPh" | b"phoneticPr" => {
                        unsupported.insert("xlsx_shared_string_phonetics".to_owned());
                    }
                    b"sst" | b"si" | b"t" => {}
                    _ => {
                        unsupported.insert("xlsx_shared_string_unknown_content".to_owned());
                    }
                }
                if element_has_unsupported_attributes(&element, allowed_attributes, part)? {
                    unsupported.insert("xlsx_shared_string_unsupported_attributes".to_owned());
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => {
                return Err(invalid(
                    part,
                    &format!("malformed shared strings XML during feature inventory: {error}"),
                ));
            }
        }
    }
    Ok(unsupported)
}

fn record_consumed_part_omissions(
    part: &str,
    unsupported: BTreeSet<String>,
    report: &mut ConversionReport,
) {
    for feature in unsupported {
        report.omit(
            ConversionEvent::new(
                ConversionFeature::Other(feature),
                "OOXML subfeature in a consumed part is not represented in Marksheet",
            )
            .at(xlsx_location(part, None)),
        );
    }
}

/// Emits one approximated `core_styles` outcome per source cell format whose
/// number format the Marksheet style model cannot reproduce.
fn record_dropped_number_formats(
    part: &str,
    dropped: &[DroppedNumberFormat],
    report: &mut ConversionReport,
) {
    for format in dropped {
        let detail = match &format.code {
            Some(code) => format!(
                "XLSX number format {} ({code:?}) has no exact Marksheet equivalent",
                format.id
            ),
            None => format!(
                "built-in XLSX number format {} has no exact Marksheet equivalent",
                format.id
            ),
        };
        report.approximate(ConversionEvent::new(ConversionFeature::Style, detail).at(
            xlsx_location(part, Some(&format!("cellXfs[{}]", format.index))),
        ));
    }
}

/// Emits one omitted `xlsx_style_pattern_fill` outcome per source cell format
/// that references the reserved `gray125` pattern. Merely declaring the
/// canonical reserved fill table entry is inert and stays report-neutral.
fn record_dropped_pattern_fills(
    part: &str,
    dropped: &[DroppedPatternFill],
    report: &mut ConversionReport,
) {
    for fill in dropped {
        report.omit(
            ConversionEvent::new(
                ConversionFeature::Other("xlsx_style_pattern_fill".to_owned()),
                format!(
                    "XLSX cell format references fillId {} with patternType {:?}; Marksheet can represent only a flat solid fill, so this pattern fill was omitted",
                    fill.fill_id, fill.pattern
                ),
            )
            .at(xlsx_location(
                part,
                Some(&format!("cellXfs[{}]", fill.index)),
            )),
        );
    }
}

fn record_unsupported_style_element(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    part: &str,
    section: StyleSection,
    unsupported: &mut BTreeSet<String>,
) -> Result<(), ConvertError> {
    let qualified_name = element.name();
    let name = local_name(qualified_name.as_ref());
    let allowed_attributes: &[&[u8]] = match name {
        b"numFmts" | b"fonts" | b"fills" | b"borders" | b"cellStyleXfs" | b"cellXfs"
        | b"cellStyles" | b"dxfs" => &[b"count"],
        b"numFmt" => &[b"numFmtId", b"formatCode"],
        b"b" | b"i" | b"u" | b"strike" | b"outline" | b"shadow" | b"condense" | b"extend" => {
            &[b"val"]
        }
        b"sz" | b"name" | b"vertAlign" | b"charset" | b"family" | b"scheme" => &[b"val"],
        b"color" | b"fgColor" | b"bgColor" => &[b"rgb", b"theme", b"tint", b"indexed", b"auto"],
        b"patternFill" => &[b"patternType"],
        b"gradientFill" => &[b"type", b"degree", b"left", b"right", b"top", b"bottom"],
        b"xf" => &[
            b"numFmtId",
            b"fontId",
            b"fillId",
            b"borderId",
            b"xfId",
            b"applyFont",
            b"applyFill",
            b"applyNumberFormat",
            b"applyAlignment",
            b"applyProtection",
        ],
        b"alignment" => &[
            b"horizontal",
            b"vertical",
            b"wrapText",
            b"textRotation",
            b"shrinkToFit",
            b"indent",
            b"relativeIndent",
            b"justifyLastLine",
            b"readingOrder",
        ],
        b"cellStyle" => &[b"name", b"xfId", b"builtinId", b"hidden", b"customBuiltin"],
        b"tableStyles" => &[b"count", b"defaultTableStyle", b"defaultPivotStyle"],
        _ => &[],
    };
    match name {
        b"tableStyles"
            if parse_usize_attribute(reader, element, b"count", part)?
                .is_some_and(|count| count > 0)
                || element_has_any_attribute(
                    reader,
                    element,
                    part,
                    &[b"defaultTableStyle", b"defaultPivotStyle"],
                )? =>
        {
            unsupported.insert("xlsx_style_table_defaults".to_owned());
        }
        b"tableStyle" | b"tableStyleElement" => {
            unsupported.insert("xlsx_style_table_defaults".to_owned());
        }
        b"dxfs"
            if parse_usize_attribute(reader, element, b"count", part)?
                .is_some_and(|count| count > 0) =>
        {
            unsupported.insert("xlsx_style_differential_formats".to_owned());
        }
        b"dxf" => {
            unsupported.insert("xlsx_style_differential_formats".to_owned());
        }
        b"styleSheet" | b"numFmts" | b"numFmt" | b"fonts" | b"font" | b"b" | b"i" | b"u"
        | b"strike" | b"outline" | b"shadow" | b"condense" | b"extend" | b"sz" | b"name"
        | b"vertAlign" | b"charset" | b"family" | b"scheme" | b"color" | b"fills" | b"fill"
        | b"patternFill" | b"gradientFill" | b"fgColor" | b"bgColor" | b"borders" | b"border"
        | b"left" | b"right" | b"top" | b"bottom" | b"diagonal" | b"cellStyleXfs" | b"cellXfs"
        | b"xf" | b"alignment" | b"protection" | b"cellStyles" | b"cellStyle" | b"tableStyles"
        | b"dxfs" => {}
        _ => {
            unsupported.insert("xlsx_style_unknown_content".to_owned());
        }
    }
    if element_has_unsupported_attributes(element, allowed_attributes, part)? {
        unsupported.insert("xlsx_style_unsupported_attributes".to_owned());
    }
    if section == StyleSection::Fonts
        && matches!(
            name,
            b"name"
                | b"u"
                | b"strike"
                | b"outline"
                | b"shadow"
                | b"condense"
                | b"extend"
                | b"vertAlign"
                | b"charset"
                | b"family"
                | b"scheme"
        )
    {
        unsupported.insert("xlsx_style_font_metadata".to_owned());
    }
    if section == StyleSection::Fills && name == b"gradientFill" {
        unsupported.insert("xlsx_style_gradient_fill".to_owned());
    }
    if section == StyleSection::Fills
        && name == b"patternFill"
        && attribute(reader, element, b"patternType", part)?
            .is_some_and(|pattern| !matches!(pattern.as_str(), "none" | "gray125" | "solid"))
    {
        unsupported.insert("xlsx_style_pattern_fill".to_owned());
    }
    let exported_background_sentinel = name == b"bgColor"
        && attribute(reader, element, b"indexed", part)?.as_deref() == Some("64")
        && !element_has_any_attribute(reader, element, part, &[b"theme", b"tint", b"auto"])?;
    if section == StyleSection::Fills && name == b"bgColor" {
        let is_exported_sentinel = exported_background_sentinel;
        if !is_exported_sentinel {
            unsupported.insert("xlsx_style_pattern_fill".to_owned());
        }
    }
    if matches!(name, b"color" | b"fgColor" | b"bgColor")
        && style_color_has_unsupported_attributes(reader, element, part)?
        && !exported_background_sentinel
    {
        unsupported.insert("xlsx_style_theme_or_indexed_color".to_owned());
        if section == StyleSection::None {
            unsupported.insert("xlsx_style_borders".to_owned());
        }
    }
    if section == StyleSection::CellXfs && name == b"alignment" {
        let horizontal = attribute(reader, element, b"horizontal", part)?;
        let vertical = attribute(reader, element, b"vertical", part)?;
        if horizontal.as_deref().is_some_and(|value| {
            matches!(
                value,
                "fill" | "justify" | "centerContinuous" | "distributed"
            )
        }) || vertical
            .as_deref()
            .is_some_and(|value| matches!(value, "justify" | "distributed"))
        {
            unsupported.insert("xlsx_style_advanced_alignment".to_owned());
        }
        for unsupported_attribute in [
            b"textRotation".as_slice(),
            b"shrinkToFit".as_slice(),
            b"indent".as_slice(),
            b"relativeIndent".as_slice(),
            b"justifyLastLine".as_slice(),
            b"readingOrder".as_slice(),
        ] {
            if attribute(reader, element, unsupported_attribute, part)?.is_some() {
                unsupported.insert("xlsx_style_advanced_alignment".to_owned());
                break;
            }
        }
    }
    if section == StyleSection::CellXfs && name == b"protection" {
        unsupported.insert("xlsx_style_protection".to_owned());
    }
    if section == StyleSection::CellXfs
        && name == b"xf"
        && parse_usize_attribute(reader, element, b"borderId", part)?.is_some_and(|id| id > 0)
    {
        unsupported.insert("xlsx_style_borders".to_owned());
    }
    if name == b"cellStyleXfs" && parse_usize_attribute(reader, element, b"count", part)? != Some(1)
    {
        unsupported.insert("xlsx_style_base_formats".to_owned());
    }
    if section == StyleSection::CellStyleXfs && name == b"xf" {
        let canonical = attributes_equal(
            reader,
            element,
            part,
            &[
                (b"numFmtId", "0"),
                (b"fontId", "0"),
                (b"fillId", "0"),
                (b"borderId", "0"),
            ],
        )? && !element_has_any_attribute(
            reader,
            element,
            part,
            &[
                b"xfId",
                b"applyFont",
                b"applyFill",
                b"applyNumberFormat",
                b"applyAlignment",
                b"applyProtection",
            ],
        )?;
        if !canonical {
            unsupported.insert("xlsx_style_base_formats".to_owned());
        }
    }
    if section == StyleSection::CellStyleXfs && matches!(name, b"alignment" | b"protection") {
        unsupported.insert("xlsx_style_base_formats".to_owned());
    }
    if name == b"cellStyles" && parse_usize_attribute(reader, element, b"count", part)? != Some(1) {
        unsupported.insert("xlsx_style_named_styles".to_owned());
    }
    if section == StyleSection::CellStyles && name == b"cellStyle" {
        let canonical = attribute(reader, element, b"name", part)?.as_deref() == Some("Normal")
            && attribute(reader, element, b"xfId", part)?.as_deref() == Some("0")
            && attribute(reader, element, b"builtinId", part)?.as_deref() == Some("0")
            && !element_has_any_attribute(reader, element, part, &[b"hidden", b"customBuiltin"])?;
        if !canonical {
            unsupported.insert("xlsx_style_named_styles".to_owned());
        }
    }
    if section == StyleSection::CellXfs && name == b"xf" {
        let required_true = attributes_are_true(
            reader,
            element,
            part,
            &[b"applyFont", b"applyFill", b"applyNumberFormat"],
        )?;
        let canonical_ids = attribute(reader, element, b"xfId", part)?.as_deref() == Some("0")
            && attribute(reader, element, b"borderId", part)?.as_deref() == Some("0");
        let alignment_flag = attribute(reader, element, b"applyAlignment", part)?;
        let supported_alignment_flag = alignment_flag
            .as_deref()
            .is_none_or(|value| matches!(value, "1" | "true"));
        if !required_true
            || !canonical_ids
            || !supported_alignment_flag
            || attribute(reader, element, b"applyProtection", part)?.is_some()
        {
            unsupported.insert("xlsx_style_apply_flags".to_owned());
        }
    }
    let border_metadata = name == b"border"
        && element_has_any_attribute(
            reader,
            element,
            part,
            &[b"diagonalUp", b"diagonalDown", b"outline"],
        )?;
    let styled_edge = matches!(name, b"left" | b"right" | b"top" | b"bottom" | b"diagonal")
        && attribute(reader, element, b"style", part)?.is_some();
    if section == StyleSection::None && (border_metadata || styled_edge) {
        unsupported.insert("xlsx_style_borders".to_owned());
    }
    Ok(())
}

fn element_has_any_attribute(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    part: &str,
    names: &[&[u8]],
) -> Result<bool, ConvertError> {
    for name in names {
        if attribute(reader, element, name, part)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn attributes_equal(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    part: &str,
    expected: &[(&[u8], &str)],
) -> Result<bool, ConvertError> {
    for (name, expected_value) in expected {
        if attribute(reader, element, name, part)?.as_deref() != Some(*expected_value) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn attributes_are_true(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    part: &str,
    names: &[&[u8]],
) -> Result<bool, ConvertError> {
    for name in names {
        let Some(value) = attribute(reader, element, name, part)? else {
            return Ok(false);
        };
        if !parse_bool(&value, part)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn style_color_has_unsupported_attributes(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    part: &str,
) -> Result<bool, ConvertError> {
    for name in [
        b"theme".as_slice(),
        b"tint".as_slice(),
        b"indexed".as_slice(),
        b"auto".as_slice(),
    ] {
        if attribute(reader, element, name, part)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A `cellXfs` number format that the Marksheet style model cannot carry back
/// out unchanged, reported once per source cell format.
#[derive(Clone, Debug)]
struct DroppedNumberFormat {
    index: usize,
    id: u32,
    code: Option<String>,
}

/// A referenced `gray125` pattern fill that the flat Marksheet fill model
/// cannot carry, reported once per source cell format.
#[derive(Clone, Debug)]
struct DroppedPatternFill {
    index: usize,
    fill_id: usize,
    pattern: String,
}

struct ParsedCellFormat {
    properties: StyleProperties,
    clamped_decimals: bool,
    dropped_number_format: Option<u32>,
    dropped_pattern_fill: Option<(usize, String)>,
}

#[derive(Clone, Debug)]
struct ParsedStyles {
    definitions: Vec<StyleProperties>,
    unsupported: BTreeSet<String>,
    dropped_number_formats: Vec<DroppedNumberFormat>,
    dropped_pattern_fills: Vec<DroppedPatternFill>,
    /// What a record formatted with the workbook default font and nothing
    /// else looks like: the properties `fonts[0]` alone implies.
    default_font: StyleProperties,
}

/// Interns the styles actually applied by an imported workbook. OOXML may
/// contain duplicate or unused `cellXfs` records, while the XLSX exporter
/// emits only unique resolved non-default styles. Delaying IDs until every
/// applied source format is known lets this import use that same canonical
/// subset and order.
struct ImportedStyleInterner {
    source: Vec<StyleProperties>,
    used: BTreeSet<usize>,
}

impl ImportedStyleInterner {
    fn new(source: Vec<StyleProperties>) -> Self {
        Self {
            source,
            used: BTreeSet::new(),
        }
    }

    fn intern(&mut self, index: usize, part: &str) -> Result<Option<StyleId>, ConvertError> {
        let style = self
            .source
            .get(index)
            .ok_or_else(|| invalid(part, "cell format index is out of bounds"))?;
        if *style == StyleProperties::default() {
            return Ok(None);
        }
        self.used.insert(index);
        Ok(Some(style_id(index)?))
    }

    fn finish(self, part: &str) -> Result<(Vec<Style>, BTreeMap<StyleId, StyleId>), ConvertError> {
        let mut definitions = Vec::<StyleProperties>::new();
        for index in &self.used {
            let properties = &self.source[*index];
            if !definitions.iter().any(|candidate| candidate == properties) {
                definitions.push(properties.clone());
            }
        }
        let mut keyed_definitions = definitions
            .into_iter()
            .map(|properties| {
                super::export::style_sort_key(&properties)
                    .map(|key| (key, properties))
                    .map_err(|error| invalid(part, &error.to_string()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        keyed_definitions.sort_by(|left, right| left.0.cmp(&right.0));
        let definitions = keyed_definitions
            .into_iter()
            .map(|(_, properties)| properties)
            .collect::<Vec<_>>();

        let mut identifiers = BTreeMap::new();
        for source_index in self.used {
            let canonical_index = definitions
                .iter()
                .position(|candidate| candidate == &self.source[source_index])
                .expect("used source style was retained in the canonical set");
            identifiers.insert(style_id(source_index)?, style_id(canonical_index)?);
        }
        let styles = definitions
            .into_iter()
            .enumerate()
            .map(|(index, properties)| {
                Ok(Style {
                    id: style_id(index)?,
                    properties,
                    origin: None,
                })
            })
            .collect::<Result<Vec<_>, ConvertError>>()?;
        Ok((styles, identifiers))
    }
}

fn parse_styles(
    bytes: &[u8],
    part: &str,
    limits: ConversionLimits,
) -> Result<ParsedStyles, ConvertError> {
    let prepared = prepare_consumed_part(bytes, part)?;
    let bytes = prepared.bytes.as_ref();
    validate_consumed_part_namespaces(bytes, part)?;
    let mut reader = Reader::from_reader(bytes);
    let mut section = StyleSection::None;
    let mut num_formats = BTreeMap::<u32, String>::new();
    let mut fonts = Vec::<StyleProperties>::new();
    let mut fills = Vec::<FillBuilder>::new();
    let mut xfs = Vec::<StyleProperties>::new();
    let mut dropped_number_formats = Vec::<DroppedNumberFormat>::new();
    let mut dropped_pattern_fills = Vec::<DroppedPatternFill>::new();
    let mut current_xf_number_format: Option<u32> = None;
    let mut current_xf_pattern_fill: Option<(usize, String)> = None;
    let mut unsupported = BTreeSet::new();
    let mut clamped_decimals = false;
    prepared.record(
        "xlsx_style_unknown_content",
        "xlsx_style_unknown_content",
        &mut unsupported,
    );
    let mut base_xfs = 0_usize;
    let mut expected_num_formats = None;
    let mut expected_fonts = None;
    let mut expected_fills = None;
    let mut expected_base_xfs = None;
    let mut expected_xfs = None;
    let mut expected_cell_styles = None;
    let mut cell_styles = 0_usize;
    let mut current_font: Option<StyleProperties> = None;
    let mut current_fill: Option<FillBuilder> = None;
    let mut current_xf: Option<StyleProperties> = None;
    loop {
        match reader.read_event() {
            Ok(Event::Start(element)) => {
                record_unsupported_style_element(
                    &reader,
                    &element,
                    part,
                    section,
                    &mut unsupported,
                )?;
                match local_name(element.name().as_ref()) {
                    b"numFmts" => {
                        section = StyleSection::NumFmts;
                        expected_num_formats =
                            declared_style_count(&reader, &element, part, limits)?;
                    }
                    b"fonts" => {
                        section = StyleSection::Fonts;
                        expected_fonts = declared_style_count(&reader, &element, part, limits)?;
                    }
                    b"fills" => {
                        section = StyleSection::Fills;
                        expected_fills = declared_style_count(&reader, &element, part, limits)?;
                    }
                    b"cellStyleXfs" => {
                        section = StyleSection::CellStyleXfs;
                        expected_base_xfs = declared_style_count(&reader, &element, part, limits)?;
                    }
                    b"cellXfs" => {
                        section = StyleSection::CellXfs;
                        expected_xfs = declared_style_count(&reader, &element, part, limits)?;
                    }
                    b"cellStyles" => {
                        section = StyleSection::CellStyles;
                        expected_cell_styles =
                            declared_style_count(&reader, &element, part, limits)?;
                    }
                    b"font" if section == StyleSection::Fonts => {
                        current_font = Some(StyleProperties::default());
                    }
                    b"fill" if section == StyleSection::Fills => {
                        current_fill = Some(FillBuilder::default());
                    }
                    b"xf" if section == StyleSection::CellStyleXfs => {
                        base_xfs = base_xfs
                            .checked_add(1)
                            .ok_or_else(|| resource(part, "base style count overflow"))?;
                    }
                    b"xf" if section == StyleSection::CellXfs => {
                        let parsed = xf_style(
                            &reader,
                            &element,
                            part,
                            &fonts,
                            &fills,
                            &num_formats,
                            base_xfs,
                        )?;
                        clamped_decimals |= parsed.clamped_decimals;
                        current_xf = Some(parsed.properties);
                        current_xf_number_format = parsed.dropped_number_format;
                        current_xf_pattern_fill = parsed.dropped_pattern_fill;
                    }
                    b"alignment" if section == StyleSection::CellXfs => {
                        if let Some(style) = &mut current_xf {
                            read_alignment(&reader, &element, part, style)?;
                        }
                    }
                    b"cellStyle" if section == StyleSection::CellStyles => {
                        cell_styles = cell_styles
                            .checked_add(1)
                            .ok_or_else(|| resource(part, "named style count overflow"))?;
                    }
                    _ => update_style_component(
                        &reader,
                        &element,
                        part,
                        section,
                        &mut current_font,
                        &mut current_fill,
                        &mut num_formats,
                    )?,
                }
            }
            Ok(Event::Empty(element)) => {
                record_unsupported_style_element(
                    &reader,
                    &element,
                    part,
                    section,
                    &mut unsupported,
                )?;
                let qualified_name = element.name();
                let element_name = local_name(qualified_name.as_ref());
                if matches!(
                    element_name,
                    b"numFmts" | b"fonts" | b"fills" | b"cellStyleXfs" | b"cellXfs" | b"cellStyles"
                ) {
                    let table = std::str::from_utf8(element_name)
                        .map_err(|_| invalid(part, "style table name is not UTF-8"))?;
                    let expected = declared_style_count(&reader, &element, part, limits)?;
                    validate_declared_style_count(expected, 0, part, table)?;
                } else if element_name == b"font" && section == StyleSection::Fonts {
                    fonts.push(StyleProperties::default());
                } else if element_name == b"fill" && section == StyleSection::Fills {
                    fills.push(FillBuilder::default());
                } else if element_name == b"xf" && section == StyleSection::CellStyleXfs {
                    base_xfs = base_xfs
                        .checked_add(1)
                        .ok_or_else(|| resource(part, "base style count overflow"))?;
                } else if element_name == b"xf" && section == StyleSection::CellXfs {
                    let parsed = xf_style(
                        &reader,
                        &element,
                        part,
                        &fonts,
                        &fills,
                        &num_formats,
                        base_xfs,
                    )?;
                    clamped_decimals |= parsed.clamped_decimals;
                    record_dropped_number_format(
                        &mut dropped_number_formats,
                        xfs.len(),
                        parsed.dropped_number_format,
                        &num_formats,
                    );
                    record_dropped_pattern_fill(
                        &mut dropped_pattern_fills,
                        xfs.len(),
                        parsed.dropped_pattern_fill,
                    );
                    xfs.push(parsed.properties);
                } else if element_name == b"alignment" && section == StyleSection::CellXfs {
                    if let Some(style) = &mut current_xf {
                        read_alignment(&reader, &element, part, style)?;
                    }
                } else if element_name == b"cellStyle" && section == StyleSection::CellStyles {
                    cell_styles = cell_styles
                        .checked_add(1)
                        .ok_or_else(|| resource(part, "named style count overflow"))?;
                } else {
                    update_style_component(
                        &reader,
                        &element,
                        part,
                        section,
                        &mut current_font,
                        &mut current_fill,
                        &mut num_formats,
                    )?;
                }
            }
            Ok(Event::End(element)) => match local_name(element.name().as_ref()) {
                b"font" if section == StyleSection::Fonts => fonts.push(
                    current_font
                        .take()
                        .ok_or_else(|| invalid(part, "font closes without opening"))?,
                ),
                b"fill" if section == StyleSection::Fills => fills.push(
                    current_fill
                        .take()
                        .ok_or_else(|| invalid(part, "fill closes without opening"))?,
                ),
                b"xf" if section == StyleSection::CellXfs => {
                    let style = current_xf
                        .take()
                        .ok_or_else(|| invalid(part, "cell format closes without opening"))?;
                    record_dropped_number_format(
                        &mut dropped_number_formats,
                        xfs.len(),
                        current_xf_number_format.take(),
                        &num_formats,
                    );
                    record_dropped_pattern_fill(
                        &mut dropped_pattern_fills,
                        xfs.len(),
                        current_xf_pattern_fill.take(),
                    );
                    xfs.push(style);
                }
                b"numFmts" | b"fonts" | b"fills" | b"cellStyleXfs" | b"cellXfs" | b"cellStyles" => {
                    section = StyleSection::None;
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => return Err(invalid(part, &format!("malformed styles XML: {error}"))),
        }
        if num_formats
            .len()
            .max(fonts.len())
            .max(fills.len())
            .max(base_xfs)
            .max(xfs.len())
            .max(cell_styles)
            > limits.max_styles
        {
            return Err(resource(part, "style table exceeds the configured limit"));
        }
    }
    validate_declared_style_count(expected_num_formats, num_formats.len(), part, "numFmts")?;
    validate_declared_style_count(expected_fonts, fonts.len(), part, "fonts")?;
    validate_declared_style_count(expected_fills, fills.len(), part, "fills")?;
    validate_declared_style_count(expected_base_xfs, base_xfs, part, "cellStyleXfs")?;
    validate_declared_style_count(expected_xfs, xfs.len(), part, "cellXfs")?;
    validate_declared_style_count(expected_cell_styles, cell_styles, part, "cellStyles")?;
    if xfs.is_empty() {
        return Err(invalid(part, "styles part contains no cell formats"));
    }
    if clamped_decimals {
        // A format declaring more decimal places than `@style` can express is
        // narrowed rather than carried, so the workbook is not an exact
        // carry-over and must not be reported as one.
        unsupported.insert("xlsx_style_decimal_precision".to_owned());
    }
    Ok(ParsedStyles {
        definitions: xfs,
        unsupported,
        dropped_number_formats,
        dropped_pattern_fills,
        default_font: fonts.first().cloned().unwrap_or_default(),
    })
}

fn record_dropped_number_format(
    dropped: &mut Vec<DroppedNumberFormat>,
    index: usize,
    id: Option<u32>,
    num_formats: &BTreeMap<u32, String>,
) {
    if let Some(id) = id {
        dropped.push(DroppedNumberFormat {
            index,
            id,
            code: num_formats.get(&id).cloned(),
        });
    }
}

fn record_dropped_pattern_fill(
    dropped: &mut Vec<DroppedPatternFill>,
    index: usize,
    loss: Option<(usize, String)>,
) {
    if let Some((fill_id, pattern)) = loss {
        dropped.push(DroppedPatternFill {
            index,
            fill_id,
            pattern,
        });
    }
}

fn declared_style_count(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    part: &str,
    limits: ConversionLimits,
) -> Result<Option<usize>, ConvertError> {
    let count = parse_usize_attribute(reader, element, b"count", part)?;
    if count.is_some_and(|count| count > limits.max_styles) {
        return Err(resource(
            part,
            "declared style table count exceeds the configured limit",
        ));
    }
    Ok(count)
}

fn validate_declared_style_count(
    expected: Option<usize>,
    actual: usize,
    part: &str,
    table: &str,
) -> Result<(), ConvertError> {
    if expected.is_some_and(|expected| expected != actual) {
        return Err(invalid(
            part,
            &format!("declared {table} count does not match its entries"),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn update_style_component(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    part: &str,
    section: StyleSection,
    current_font: &mut Option<StyleProperties>,
    current_fill: &mut Option<FillBuilder>,
    num_formats: &mut BTreeMap<u32, String>,
) -> Result<(), ConvertError> {
    match section {
        StyleSection::NumFmts if local_name(element.name().as_ref()) == b"numFmt" => {
            let id = parse_u32_attribute(reader, element, b"numFmtId", part)?
                .ok_or_else(|| invalid(part, "custom number format has no ID"))?;
            let code = required_attribute(reader, element, b"formatCode", part)?;
            if num_formats.insert(id, code).is_some() {
                return Err(invalid(part, "duplicate custom number format ID"));
            }
        }
        StyleSection::Fonts => {
            if let Some(font) = current_font {
                update_font_component(reader, element, part, font)?;
            }
        }
        StyleSection::Fills if local_name(element.name().as_ref()) == b"patternFill" => {
            if let Some(fill) = current_fill {
                fill.pattern = match attribute(reader, element, b"patternType", part)?.as_deref() {
                    None | Some("none") => PatternFillKind::None,
                    Some("solid") => PatternFillKind::Solid,
                    Some(pattern) => PatternFillKind::Unsupported(pattern.to_owned()),
                };
            }
        }
        StyleSection::Fills if local_name(element.name().as_ref()) == b"fgColor" => {
            if let Some(fill) = current_fill {
                if let Some(rgb) = attribute(reader, element, b"rgb", part)? {
                    fill.color = Some(parse_argb(&rgb, part)?);
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn xf_style(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    part: &str,
    fonts: &[StyleProperties],
    fills: &[FillBuilder],
    num_formats: &BTreeMap<u32, String>,
    base_xfs: usize,
) -> Result<ParsedCellFormat, ConvertError> {
    let font_id = parse_usize_attribute(reader, element, b"fontId", part)?.unwrap_or(0);
    let fill_id = parse_usize_attribute(reader, element, b"fillId", part)?.unwrap_or(0);
    let number_id = parse_u32_attribute(reader, element, b"numFmtId", part)?.unwrap_or(0);
    let mut style = fonts
        .get(font_id)
        .cloned()
        .ok_or_else(|| invalid(part, "cell format fontId is out of bounds"))?;
    if fill_id >= fills.len() {
        return Err(invalid(part, "cell format fillId is out of bounds"));
    }
    if number_id >= 164 && !num_formats.contains_key(&number_id) {
        return Err(invalid(
            part,
            "cell format numFmtId does not reference a declared custom format",
        ));
    }
    if let Some(base_id) = parse_usize_attribute(reader, element, b"xfId", part)? {
        if base_id >= base_xfs {
            return Err(invalid(part, "cell format xfId is out of bounds"));
        }
    }
    let pattern_fill_loss = match &fills[fill_id].pattern {
        PatternFillKind::Solid => {
            style.fill.clone_from(&fills[fill_id].color);
            None
        }
        PatternFillKind::Unsupported(pattern) if pattern == "gray125" => {
            Some((fill_id, pattern.clone()))
        }
        PatternFillKind::None | PatternFillKind::Unsupported(_) => None,
    };
    let custom = num_formats.get(&number_id);
    let mut clamped_decimals = false;
    apply_number_format(&mut style, number_id, custom, &mut clamped_decimals);
    let loss = number_format_loss(&style, number_id, custom);
    Ok(ParsedCellFormat {
        properties: style,
        clamped_decimals,
        dropped_number_format: loss,
        dropped_pattern_fill: pattern_fill_loss,
    })
}

fn read_alignment(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    part: &str,
    style: &mut StyleProperties,
) -> Result<(), ConvertError> {
    style.align = match attribute(reader, element, b"horizontal", part)?.as_deref() {
        Some("left") => Some(HorizontalAlignment::Left),
        Some("center") => Some(HorizontalAlignment::Center),
        Some("right") => Some(HorizontalAlignment::Right),
        Some("general") => Some(HorizontalAlignment::General),
        _ => None,
    };
    style.valign = match attribute(reader, element, b"vertical", part)?.as_deref() {
        Some("top") => Some(VerticalAlignment::Top),
        Some("center") => Some(VerticalAlignment::Middle),
        Some("bottom") => Some(VerticalAlignment::Bottom),
        _ => None,
    };
    style.wrap = attribute(reader, element, b"wrapText", part)?
        .map(|value| parse_bool(&value, part))
        .transpose()?;
    Ok(())
}

/// Strips bracketed sections (`[Red]`, `[$-409]`, `[>=100]`, ...), quoted literal text
/// (`"days"`), and backslash-escaped characters (`\d`) from a custom number format code, so a
/// date-token scan only sees actual format placeholders instead of decorative or literal
/// content that happens to contain the letters `y`/`d`/`h`/`s`.
fn strip_format_literals(code: &str) -> String {
    let mut significant = String::with_capacity(code.len());
    let mut chars = code.chars();
    let mut in_brackets = false;
    let mut in_quotes = false;
    while let Some(character) = chars.next() {
        if in_quotes {
            in_quotes = character != '"';
            continue;
        }
        if in_brackets {
            in_brackets = character != ']';
            continue;
        }
        match character {
            '"' => in_quotes = true,
            '[' => in_brackets = true,
            '\\' => {
                chars.next();
            }
            _ => significant.push(character),
        }
    }
    significant
}

/// Normalizes an in-cell hard line break to LF.
///
/// Writers disagree on how to store one: Excel and Google Sheets both emit CR
/// in places, sometimes as the `_x000D_` escape. Marksheet's CSV decoding maps
/// a CRLF inside a quoted field to a single LF (SPEC section 6.3), so a CR that
/// reached the model could never survive a round trip -- the serializer refuses
/// it precisely because reading the document back would yield LF. Normalizing
/// on the way in keeps the value representable and preserves what the cell
/// actually meant.
fn normalize_cell_text(text: &str) -> Cow<'_, str> {
    if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

/// Extracts an ISO 4217 code from an OOXML currency section, which spells the
/// currency as `[$<symbol>-<LCID>]`: `[$£-809]` from a UK locale, `[$-409]`
/// with no symbol at all, or occasionally the ISO code itself in `[$USD]`.
///
/// The locale identifier is the reliable half, because a symbol can be
/// ambiguous — `$` alone is used by a dozen currencies. Only unambiguous
/// symbols are trusted on their own; anything still undetermined returns
/// `None` so the caller can fall back rather than invent a code.
fn currency_code(format: &str) -> Option<String> {
    let section = format.split_once("[$")?.1.split_once(']')?.0;
    let (symbol, locale) = section
        .rsplit_once('-')
        .map_or((section, ""), |(symbol, locale)| (symbol, locale));

    // The exporter uses the OOXML form `[$-GBP]`, where the post-hyphen
    // token is an ISO code rather than a hexadecimal locale identifier.
    let locale = locale.trim();
    if let Some(code) = iso_4217_code(locale) {
        return Some(code);
    }

    let language =
        u32::from_str_radix(locale.trim_start_matches("0x"), 16).map_or(0, |value| value & 0xFFFF);
    if let Some(code) = match language {
        0x0409 => Some("USD"),
        0x1409 => Some("NZD"),
        0x4409 => Some("MYR"),
        0x0809 => Some("GBP"),
        0x0C09 => Some("AUD"),
        0x1009 => Some("CAD"),
        0x1809 | 0x0407 | 0x040C | 0x0410 | 0x0413 | 0x040A | 0x0816 | 0x040B | 0x0408 => {
            Some("EUR")
        }
        0x0411 => Some("JPY"),
        0x0804 => Some("CNY"),
        0x1004 => Some("SGD"),
        0x0412 => Some("KRW"),
        0x0419 => Some("RUB"),
        0x0439 | 0x4009 => Some("INR"),
        0x0416 => Some("BRL"),
        0x041D => Some("SEK"),
        0x0414 => Some("NOK"),
        0x0406 => Some("DKK"),
        0x0807 | 0x100C => Some("CHF"),
        _ => None,
    } {
        return Some(code.to_owned());
    }

    let symbol = symbol.trim();
    // A three-letter run is only a currency code if it is actually one; the
    // section can hold arbitrary literal text, so `[$ZZZ]` must not become
    // `currency="ZZZ"`. SPEC section 15 requires an ISO 4217 code.
    if let Some(code) = iso_4217_code(symbol) {
        return Some(code);
    }
    match symbol {
        "£" => Some("GBP".to_owned()),
        "€" => Some("EUR".to_owned()),
        "₹" => Some("INR".to_owned()),
        "₩" => Some("KRW".to_owned()),
        "₽" => Some("RUB".to_owned()),
        "₪" => Some("ILS".to_owned()),
        _ => None,
    }
}

fn iso_4217_code(token: &str) -> Option<String> {
    if token.len() != 3 || !token.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return None;
    }
    let upper = token.to_ascii_uppercase();
    is_iso_4217_currency_code(&upper).then_some(upper)
}

fn apply_number_format(
    style: &mut StyleProperties,
    id: u32,
    custom: Option<&String>,
    clamped_decimals: &mut bool,
) {
    match id {
        0 => {}
        1 => style.number = Some(NumberFormat::Integer),
        2 => style.number = Some(NumberFormat::Decimal),
        9 | 10 => style.number = Some(NumberFormat::Percent),
        14..=17 => style.number = Some(NumberFormat::Date),
        18..=22 => style.number = Some(NumberFormat::DateTime),
        _ => {
            let Some(code) = custom else { return };
            let lowercase = code.to_ascii_lowercase();
            // Bracketed sections ([Red], [$-409], [>=100], ...) and quoted literal text carry
            // color/condition/locale/decorative content, not format tokens -- a "d" in "[Red]"
            // or a "y" in "[Yellow]" must not be read as a date token.
            let significant = strip_format_literals(&lowercase);
            if lowercase.contains('%') {
                style.number = Some(NumberFormat::Percent);
                style.decimals = Some(fraction_digits(&lowercase));
            } else if lowercase.contains("[$") && significant.contains(['0', '#']) {
                // SPEC requires an ISO 4217 code whenever `number=currency`, so
                // a format whose currency cannot be identified is kept as a
                // plain decimal rather than emitted as a style this project's
                // own serializer would reject.
                match currency_code(code) {
                    Some(currency) => {
                        style.number = Some(NumberFormat::Currency);
                        style.currency = Some(currency);
                        // Unlike a Marksheet-authored `Currency` style, which
                        // defaults to two decimal places when omitted, an XLSX
                        // number format spells its precision explicitly. Keep
                        // zero as an explicit value so `#,##0` cannot become
                        // `#,##0.00` after an XLSX -> Marksheet -> XLSX cycle.
                        style.decimals = Some(fraction_digits(&significant));
                    }
                    None => style.number = Some(NumberFormat::Decimal),
                }
            } else if significant.contains('y') || significant.contains('d') {
                style.number = Some(if significant.contains('h') || significant.contains('s') {
                    NumberFormat::DateTime
                } else {
                    NumberFormat::Date
                });
            } else if lowercase.contains(['0', '#']) {
                style.number = Some(NumberFormat::Decimal);
                style.decimals = Some(fraction_digits(&lowercase));
            }
            // Marksheet's `decimals` property accepts 0 through 15, so a
            // longer run is clamped rather than carried through to a style the
            // serializer would reject. Real statistical workbooks do go past
            // it: the ONS inflation tables carry a 21-decimal format. A code
            // with no fraction part keeps the digit count derived above, so an
            // explicit zero-decimal format still re-imports exactly.
            // Decimal precision belongs only to numeric styles. A date/time
            // format may use a fractional-second token such as `.000`, but
            // that is not the Marksheet `decimals` property (SPEC §15).
            if matches!(
                style.number,
                Some(NumberFormat::Decimal | NumberFormat::Percent | NumberFormat::Currency)
            ) {
                if let Some((_, fraction)) = significant.split_once('.') {
                    let declared = fraction
                        .chars()
                        .take_while(|character| *character == '0')
                        .count();
                    if declared > MAX_STYLE_DECIMALS {
                        *clamped_decimals = true;
                    }
                    style.decimals =
                        Some(u8::try_from(declared.min(MAX_STYLE_DECIMALS)).unwrap_or(u8::MAX));
                }
            }
        }
    }
}

/// Counts the fixed decimal places a numeric format code requests. A code
/// without a fractional section requests none, which is distinct from a style
/// that leaves the decimal count unspecified.
fn fraction_digits(code: &str) -> u8 {
    code.split_once('.').map_or(0, |(_, fraction)| {
        u8::try_from(
            fraction
                .chars()
                .take_while(|character| *character == '0')
                .count(),
        )
        .unwrap_or(u8::MAX)
    })
}

/// Reports the `numFmtId` whenever the Marksheet style it produced would not
/// re-export as the same OOXML number format. Comparing against the exporter's
/// own rendering keeps a Marksheet-authored workbook exact while every format
/// this profile cannot carry stays visible in the conversion report.
fn number_format_loss(style: &StyleProperties, id: u32, custom: Option<&String>) -> Option<u32> {
    let rendered = super::export::custom_number_format_code(style);
    let reversible = match custom {
        Some(code) => rendered.is_some_and(|rendered| rendered == *code),
        None => rendered.is_none() && super::export::built_in_number_format(style) == id,
    };
    (!reversible).then_some(id)
}

struct WorksheetParseContext<'a> {
    shared_strings: &'a [String],
    styles: &'a [StyleProperties],
    default_format_is_significant: bool,
    sheet_id: &'a SheetId,
    formula_names: FormulaNames<'a>,
    date_1904: bool,
    limits: ConversionLimits,
}

/// The spellings an Excel formula body has to be rewritten to: sheet labels and
/// defined names both become their assigned Marksheet identifiers, which are
/// lowercase and may differ from what the XLSX says.
#[derive(Clone, Copy, Debug)]
struct FormulaNames<'a> {
    sheets: &'a BTreeMap<String, SheetId>,
    /// Workbook-scoped defined names.
    names: &'a BTreeMap<String, NameId>,
    /// Local defined names for the formula's owning worksheet.
    local_names: &'a BTreeMap<String, NameId>,
    /// Sheet-label/name pairs for local defined names, including promoted and
    /// ultimately omitted targets, used by explicit `Sheet!Name` references.
    qualified_local_names: &'a BTreeMap<(String, String), NameId>,
    /// Generated destination IDs that must not capture an otherwise
    /// unresolved bare XLSX name token. This includes local-name promotion and
    /// normalized global XLSX names whose spelling cannot be reused directly.
    generated_name_spellings: &'a BTreeSet<String>,
    /// Raw XLSX table display names and their final destination IDs. A bare
    /// table name is Excel's shorthand for its data body, not a defined name.
    bare_table_names: &'a BTreeMap<String, TableId>,
}

/// Lists a worksheet's table relationships before formulas are translated.
///
/// A bare Excel table name is an implicit `[#Data]` reference. Table IDs must
/// therefore be assigned in the same worksheet/table order before the
/// streaming formula pass, even though table materialization still happens
/// after the cells have been read.
fn worksheet_table_relationships(
    bytes: &[u8],
    part: &str,
    max_relationships: usize,
) -> Result<Vec<String>, ConvertError> {
    let prepared = prepare_consumed_part(bytes, part)?;
    let bytes = prepared.bytes.as_ref();
    validate_consumed_part_namespaces(bytes, part)?;
    let mut reader = Reader::from_reader(bytes);
    let mut relationships = Vec::new();
    let mut seen = BTreeSet::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(element) | Event::Empty(element))
                if local_name(element.name().as_ref()) == b"tablePart" =>
            {
                if relationships.len() >= max_relationships {
                    return Err(resource(
                        part,
                        "workbook table count exceeds the configured limit",
                    ));
                }
                let relationship = required_attribute(&reader, &element, b"id", part)?;
                if !seen.insert(relationship.clone()) {
                    return Err(invalid(part, "duplicate tablePart relationship identifier")
                        .at(xlsx_location(part, Some(&relationship))));
                }
                relationships.push(relationship);
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => {
                return Err(invalid(part, &format!("malformed worksheet XML: {error}")));
            }
        }
    }
    Ok(relationships)
}

/// Rejects intersecting OOXML table rectangles before their cells or formulas
/// are materialized. A sweep over row starts keeps only tables whose row span
/// reaches the next candidate; accepted active column spans are disjoint, so
/// their predecessor is sufficient to find an overlap in logarithmic time.
fn reject_overlapping_table_ranges(tables: &[TableTopologyEntry]) -> Result<(), ConvertError> {
    let mut ordered: Vec<_> = (0..tables.len()).collect();
    ordered.sort_unstable_by_key(|&index| {
        let range = tables[index].range;
        (
            range.start.row,
            range.start.column,
            range.end.row,
            range.end.column,
        )
    });
    let mut active_by_column = BTreeMap::<u64, usize>::new();
    let mut expiring_columns = BTreeMap::<u64, Vec<u64>>::new();

    for index in ordered {
        let table = &tables[index];
        let expired_rows: Vec<_> = expiring_columns
            .range(..table.range.start.row)
            .map(|(&row, _)| row)
            .collect();
        for row in expired_rows {
            for column in expiring_columns
                .remove(&row)
                .expect("expired table topology row was retained")
            {
                active_by_column.remove(&column);
            }
        }

        if let Some((_, &previous_index)) = active_by_column
            .range(..=table.range.end.column)
            .next_back()
        {
            let previous = &tables[previous_index];
            if previous.range.end.column >= table.range.start.column {
                return Err(ConvertError::new(
                    ConvertErrorCode::InvalidPackage,
                    format!(
                        "table {:?} range {} overlaps table {:?} range {}",
                        table.display_name, table.range, previous.display_name, previous.range
                    ),
                )
                .at(xlsx_location(&table.part, Some(&table.display_name))));
            }
        }

        let replaced = active_by_column.insert(table.range.start.column, index);
        debug_assert!(replaced.is_none(), "overlapping table ranges were admitted");
        expiring_columns
            .entry(table.range.end.row)
            .or_default()
            .push(table.range.start.column);
    }
    Ok(())
}

fn parse_worksheet(
    bytes: &[u8],
    part: &str,
    context: &WorksheetParseContext<'_>,
    report: &mut ConversionReport,
) -> Result<WorksheetData, ConvertError> {
    let prepared = prepare_consumed_part(bytes, part)?;
    let bytes = prepared.bytes.as_ref();
    validate_consumed_part_namespaces(bytes, part)?;
    validate_worksheet_hierarchy(bytes, part)?;
    let mut reader = Reader::from_reader(bytes);
    let mut worksheet = WorksheetData::default();
    prepared.record(
        "worksheet_extensions",
        "unknown_worksheet_content",
        &mut worksheet.omitted_features,
    );
    let mut cell: Option<CellBuilder> = None;
    // Counts open elements below the current `<c>`. Only a direct `<v>` child
    // is a cell value cache; a value-looking element nested in unsupported
    // markup must not turn an absent cache into a formula snapshot.
    let mut cell_content_depth = 0_usize;
    // OOXML `<rPh>` runs annotate an inline string's visible spelling. Their
    // nested text is phonetic metadata, not a second cell-text fragment.
    let mut inline_phonetic_depth = 0_usize;
    let mut shared_formula_cells = Vec::<CellBuilder>::new();
    let mut xml_depth = 0_usize;
    let mut merge_cells = None;
    loop {
        match reader.read_event() {
            Ok(Event::Start(element)) => {
                xml_depth = xml_depth
                    .checked_add(1)
                    .ok_or_else(|| resource(part, "XML depth overflow"))?;
                let qualified_name = element.name();
                let name = local_name(qualified_name.as_ref());
                if cell.is_some() && name != b"c" {
                    cell_content_depth += 1;
                }
                let direct_cell_child = cell.is_some() && cell_content_depth == 1;
                let formula_kind = record_unsupported_worksheet_element(
                    &reader,
                    &element,
                    enclosing_cell(cell.as_ref(), name),
                    part,
                    &mut worksheet.omitted_features,
                )?;
                match name {
                    b"c" => {
                        let coordinate =
                            Coordinate::parse(&required_attribute(&reader, &element, b"r", part)?)
                                .map_err(|error| invalid(part, &error.to_string()))?;
                        check_excel_coordinate(coordinate, part)?;
                        cell = Some(CellBuilder {
                            coordinate: Some(coordinate),
                            kind: attribute(&reader, &element, b"t", part)?,
                            style: parse_usize_attribute(&reader, &element, b"s", part)?
                                .unwrap_or(0),
                            ..CellBuilder::default()
                        });
                        cell_content_depth = 0;
                        inline_phonetic_depth = 0;
                    }
                    b"v" if direct_cell_child => {
                        if let Some(cell) = &mut cell {
                            cell.has_value = true;
                            cell.text_state = CellTextState::Value;
                        }
                    }
                    b"f" if direct_cell_child => {
                        if let Some(cell) = &mut cell {
                            cell.has_formula = true;
                            cell.source_has_formula = true;
                            cell.formula_kind = formula_kind;
                            cell.shared_formula_index = shared_formula_index(
                                &reader,
                                &element,
                                cell.formula_kind.as_deref(),
                                part,
                            )?;
                            cell.shared_formula_range = shared_formula_range(
                                &reader,
                                &element,
                                cell.formula_kind.as_deref(),
                                part,
                            )?;
                            cell.array_formula_range = array_formula_range(
                                &reader,
                                &element,
                                cell.formula_kind.as_deref(),
                                part,
                            )?;
                            cell.data_table_formula_range = data_table_formula_range(
                                &reader,
                                &element,
                                cell.formula_kind.as_deref(),
                                part,
                            )?;
                            cell.text_state = CellTextState::Formula;
                        }
                    }
                    b"rPh" => {
                        inline_phonetic_depth =
                            inline_phonetic_depth.checked_add(1).ok_or_else(|| {
                                resource(part, "inline-string phonetic nesting overflow")
                            })?;
                    }
                    b"t" if inline_phonetic_depth == 0 => {
                        if let Some(cell) = &mut cell {
                            cell.text_state = CellTextState::Inline;
                        }
                    }
                    b"row" => {
                        record_unsupported_dimension_attributes(
                            &reader,
                            &element,
                            part,
                            "row_attributes",
                            &mut worksheet.omitted_features,
                        )?;
                        read_row_geometry(
                            &reader,
                            &element,
                            part,
                            &mut worksheet.rows,
                            &mut worksheet.omitted_features,
                        )?;
                    }
                    b"col" => {
                        record_unsupported_dimension_attributes(
                            &reader,
                            &element,
                            part,
                            "column_attributes",
                            &mut worksheet.omitted_features,
                        )?;
                        read_column_geometry(
                            &reader,
                            &element,
                            part,
                            &mut worksheet.columns,
                            &mut worksheet.omitted_features,
                        )?;
                    }
                    b"tablePart" => worksheet
                        .table_relationships
                        .push(required_attribute(&reader, &element, b"id", part)?),
                    b"mergeCells" => {
                        if merge_cells.is_some() {
                            return Err(invalid(part, "nested mergeCells elements are invalid"));
                        }
                        merge_cells = Some(MergeCellsState {
                            expected_count: parse_u32_attribute(&reader, &element, b"count", part)?,
                            actual_count: 0,
                            depth: xml_depth,
                        });
                        worksheet.omitted_features.insert("merged_cells".to_owned());
                    }
                    b"mergeCell" => {
                        parse_merge_cell_ref(&reader, &element, part)?;
                        record_merge_cell(&mut merge_cells, xml_depth, part)?;
                        worksheet.omitted_features.insert("merged_cells".to_owned());
                    }
                    b"conditionalFormatting" => {
                        worksheet
                            .omitted_features
                            .insert("conditional_formatting".to_owned());
                    }
                    b"drawing" => {
                        worksheet.omitted_features.insert("drawing".to_owned());
                    }
                    b"dataValidations" | b"dataValidation" => {
                        worksheet
                            .omitted_features
                            .insert("data_validation".to_owned());
                    }
                    b"hyperlinks" | b"hyperlink" => {
                        worksheet.omitted_features.insert("hyperlinks".to_owned());
                    }
                    b"sheetProtection" | b"protectedRanges" | b"protectedRange" => {
                        worksheet
                            .omitted_features
                            .insert("sheet_protection".to_owned());
                    }
                    b"autoFilter" => {
                        worksheet.omitted_features.insert("auto_filter".to_owned());
                    }
                    b"legacyDrawing" | b"oleObjects" | b"oleObject" | b"controls" | b"control" => {
                        worksheet
                            .omitted_features
                            .insert("embedded_objects".to_owned());
                    }
                    b"extLst" => {
                        worksheet
                            .omitted_features
                            .insert("worksheet_extensions".to_owned());
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(element)) => {
                let element_depth = xml_depth
                    .checked_add(1)
                    .ok_or_else(|| resource(part, "XML depth overflow"))?;
                let direct_cell_child = cell.is_some() && cell_content_depth == 0;
                let qualified_name = element.name();
                let name = local_name(qualified_name.as_ref());
                let formula_kind = record_unsupported_worksheet_element(
                    &reader,
                    &element,
                    enclosing_cell(cell.as_ref(), name),
                    part,
                    &mut worksheet.omitted_features,
                )?;
                match name {
                    b"c" => {
                        let coordinate =
                            Coordinate::parse(&required_attribute(&reader, &element, b"r", part)?)
                                .map_err(|error| invalid(part, &error.to_string()))?;
                        check_excel_coordinate(coordinate, part)?;
                        let style =
                            parse_usize_attribute(&reader, &element, b"s", part)?.unwrap_or(0);
                        insert_style_only(
                            &mut worksheet,
                            coordinate,
                            style,
                            context.styles,
                            context.default_format_is_significant,
                            part,
                            context.limits,
                        )?;
                    }
                    b"v" if direct_cell_child => {
                        if let Some(cell) = &mut cell {
                            cell.has_value = true;
                        }
                    }
                    b"f" if direct_cell_child => {
                        if let Some(cell) = &mut cell {
                            cell.has_formula = true;
                            cell.source_has_formula = true;
                            cell.formula_kind = formula_kind;
                            cell.shared_formula_index = shared_formula_index(
                                &reader,
                                &element,
                                cell.formula_kind.as_deref(),
                                part,
                            )?;
                            cell.shared_formula_range = shared_formula_range(
                                &reader,
                                &element,
                                cell.formula_kind.as_deref(),
                                part,
                            )?;
                            cell.array_formula_range = array_formula_range(
                                &reader,
                                &element,
                                cell.formula_kind.as_deref(),
                                part,
                            )?;
                            cell.data_table_formula_range = data_table_formula_range(
                                &reader,
                                &element,
                                cell.formula_kind.as_deref(),
                                part,
                            )?;
                        }
                    }
                    b"row" => {
                        record_unsupported_dimension_attributes(
                            &reader,
                            &element,
                            part,
                            "row_attributes",
                            &mut worksheet.omitted_features,
                        )?;
                        read_row_geometry(
                            &reader,
                            &element,
                            part,
                            &mut worksheet.rows,
                            &mut worksheet.omitted_features,
                        )?;
                    }
                    b"col" => {
                        record_unsupported_dimension_attributes(
                            &reader,
                            &element,
                            part,
                            "column_attributes",
                            &mut worksheet.omitted_features,
                        )?;
                        read_column_geometry(
                            &reader,
                            &element,
                            part,
                            &mut worksheet.columns,
                            &mut worksheet.omitted_features,
                        )?;
                    }
                    b"tablePart" => worksheet
                        .table_relationships
                        .push(required_attribute(&reader, &element, b"id", part)?),
                    b"mergeCells" => {
                        if merge_cells.is_some() {
                            return Err(invalid(part, "nested mergeCells elements are invalid"));
                        }
                        parse_u32_attribute(&reader, &element, b"count", part)?;
                        return Err(invalid(
                            part,
                            "mergeCells must contain at least one mergeCell",
                        ));
                    }
                    b"mergeCell" => {
                        parse_merge_cell_ref(&reader, &element, part)?;
                        record_merge_cell(&mut merge_cells, element_depth, part)?;
                        worksheet.omitted_features.insert("merged_cells".to_owned());
                    }
                    b"conditionalFormatting" => {
                        worksheet
                            .omitted_features
                            .insert("conditional_formatting".to_owned());
                    }
                    b"drawing" => {
                        worksheet.omitted_features.insert("drawing".to_owned());
                    }
                    b"dataValidations" | b"dataValidation" => {
                        worksheet
                            .omitted_features
                            .insert("data_validation".to_owned());
                    }
                    b"hyperlinks" | b"hyperlink" => {
                        worksheet.omitted_features.insert("hyperlinks".to_owned());
                    }
                    b"sheetProtection" | b"protectedRanges" | b"protectedRange" => {
                        worksheet
                            .omitted_features
                            .insert("sheet_protection".to_owned());
                    }
                    b"autoFilter" => {
                        worksheet.omitted_features.insert("auto_filter".to_owned());
                    }
                    b"legacyDrawing" | b"oleObjects" | b"oleObject" | b"controls" | b"control" => {
                        worksheet
                            .omitted_features
                            .insert("embedded_objects".to_owned());
                    }
                    b"extLst" => {
                        worksheet
                            .omitted_features
                            .insert("worksheet_extensions".to_owned());
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(text)) => {
                if let Some(cell) = &mut cell {
                    match cell.text_state {
                        CellTextState::None => {}
                        CellTextState::Value => {
                            append_text(&mut cell.value, &text, part, context.limits)?;
                        }
                        CellTextState::Formula => {
                            append_text(&mut cell.formula, &text, part, context.limits)?;
                        }
                        CellTextState::Inline => {
                            append_text(&mut cell.inline_text, &text, part, context.limits)?;
                        }
                    }
                }
            }
            Ok(Event::CData(text)) => {
                if let Some(cell) = &mut cell {
                    match cell.text_state {
                        CellTextState::None => {}
                        CellTextState::Value => {
                            append_cdata(&mut cell.value, &text, part, context.limits)?;
                        }
                        CellTextState::Formula => {
                            append_cdata(&mut cell.formula, &text, part, context.limits)?;
                        }
                        CellTextState::Inline => {
                            append_cdata(&mut cell.inline_text, &text, part, context.limits)?;
                        }
                    }
                }
            }
            Ok(Event::GeneralRef(reference)) => {
                if let Some(cell) = &mut cell {
                    match cell.text_state {
                        CellTextState::None => {}
                        CellTextState::Value => {
                            append_reference(&mut cell.value, &reference, part, context.limits)?;
                        }
                        CellTextState::Formula => {
                            append_reference(&mut cell.formula, &reference, part, context.limits)?;
                        }
                        CellTextState::Inline => {
                            append_reference(
                                &mut cell.inline_text,
                                &reference,
                                part,
                                context.limits,
                            )?;
                        }
                    }
                }
            }
            Ok(Event::End(element)) => {
                let qualified_name = element.name();
                let name = local_name(qualified_name.as_ref());
                match name {
                    b"mergeCells" => {
                        let state = merge_cells
                            .take()
                            .ok_or_else(|| invalid(part, "mergeCells closes without opening"))?;
                        if state.depth != xml_depth {
                            return Err(invalid(part, "mergeCells nesting is invalid"));
                        }
                        finish_merge_cells(state, part)?;
                    }
                    b"rPh" => {
                        inline_phonetic_depth =
                            inline_phonetic_depth.checked_sub(1).ok_or_else(|| {
                                invalid(part, "inline phonetic run closes without opening")
                            })?;
                    }
                    b"v" | b"f" | b"t" => {
                        if let Some(cell) = &mut cell {
                            cell.text_state = CellTextState::None;
                        }
                    }
                    b"c" => {
                        let mut builder = cell
                            .take()
                            .ok_or_else(|| invalid(part, "cell closes without opening"))?;
                        let coordinate = builder.coordinate.expect("cell builder has coordinate");
                        if builder.style >= context.styles.len() {
                            return Err(invalid(part, "cell style index is out of bounds"));
                        }
                        if builder.has_formula {
                            worksheet.formula_count =
                                worksheet.formula_count.checked_add(1).ok_or_else(|| {
                                    resource(part, "worksheet formula count overflow")
                                })?;
                            if worksheet.formula_count > context.limits.max_formulas {
                                return Err(resource(
                                    part,
                                    "worksheet formula count exceeds the configured limit",
                                ));
                            }
                        }
                        let style_only = !builder.has_value
                            && !builder.has_formula
                            && matches!(builder.kind.as_deref(), None | Some("n"));
                        // Shared-formula cells are deferred so followers can see
                        // a master written later in the XML. Charge that bounded
                        // staging area alongside already-materialized records;
                        // otherwise a low `max_cells` limit would only fail after
                        // retaining an unbounded number of builders.
                        if !style_only
                            || builder.style != 0
                            || context.default_format_is_significant
                        {
                            check_worksheet_record_capacity(
                                &worksheet,
                                shared_formula_cells.len(),
                                part,
                                context.limits,
                            )?;
                        }
                        if style_only {
                            insert_style_only(
                                &mut worksheet,
                                coordinate,
                                builder.style,
                                context.styles,
                                context.default_format_is_significant,
                                part,
                                context.limits,
                            )?;
                        } else if builder.formula_kind.as_deref() == Some("shared") {
                            // OOXML permits a shared-formula follower to appear
                            // before its master. Keep the complete cell record
                            // until the part has been read, rather than treating
                            // an empty follower body as a permanently missing
                            // formula and collapsing it to Excel's cached value.
                            shared_formula_cells.push(builder);
                        } else {
                            if builder.formula_kind.as_deref() == Some("dataTable") {
                                // A what-if data table substitutes its r1/r2 inputs across an
                                // OOXML-owned result grid. That is not a portable formula body,
                                // even when a producer puts formula-looking text in `<f>`, so it
                                // must never create a live Marksheet dependency.
                                let location = strict_data_table_master_range(&builder, coordinate)
                                    .map_or_else(
                                        || {
                                            ConversionLocation::cell(
                                                context.sheet_id.clone(),
                                                coordinate,
                                            )
                                        },
                                        |range| {
                                            ConversionLocation::range(
                                                context.sheet_id.clone(),
                                                range,
                                            )
                                        },
                                    );
                                report.approximate(
                                    ConversionEvent::new(
                                        ConversionFeature::Formula,
                                        "Excel data-table formula was discarded because Marksheet has no what-if data-table semantics",
                                    )
                                    .formula(FormulaDisposition::Replaced)
                                    .at(location),
                                );
                                let value = if builder.has_value {
                                    // An explicitly present direct `<v>`, including an empty
                                    // one, is a frozen scalar result. Its ordinary scalar
                                    // coercion still applies, including date-number handling.
                                    cell_value(
                                        builder.kind.as_deref(),
                                        &builder.value,
                                        true,
                                        "",
                                        false,
                                        None,
                                        &builder.inline_text,
                                        context
                                            .styles
                                            .get(builder.style)
                                            .unwrap_or(&StyleProperties::default()),
                                        context.shared_strings,
                                        context.sheet_id,
                                        context.formula_names,
                                        context.date_1904,
                                        coordinate,
                                        part,
                                        context.limits,
                                        report,
                                    )?
                                } else {
                                    // A data table has no normal formula body to recover. A
                                    // missing direct cache is therefore an explicit unsupported
                                    // formula result, never an invented blank snapshot.
                                    Value::Error(CellError::Name)
                                };
                                insert_cell(
                                    &mut worksheet,
                                    coordinate,
                                    value,
                                    builder.source_has_formula,
                                    builder.style,
                                    context.styles,
                                    part,
                                    context.limits,
                                )?;
                                cell_content_depth = 0;
                                xml_depth = xml_depth.checked_sub(1).ok_or_else(|| {
                                    invalid(part, "XML closes an element that was not open")
                                })?;
                                continue;
                            }
                            let strict_array_range =
                                strict_array_master_range(&builder, coordinate);
                            if let Some(range) =
                                strict_array_range.filter(|range| range.start != range.end)
                            {
                                if builder.has_value {
                                    // Marksheet has no array-group or spill semantics. A
                                    // strictly local multi-cell array with a direct master
                                    // cache is therefore frozen as scalar cells, even when
                                    // its body would otherwise be portable.
                                    report.approximate(
                                        ConversionEvent::new(
                                            ConversionFeature::Formula,
                                            "multi-cell array formula was replaced by its explicit cached scalar snapshot because Marksheet has no array-spill semantics",
                                        )
                                        .formula(FormulaDisposition::Replaced)
                                        .at(ConversionLocation::range(
                                            context.sheet_id.clone(),
                                            range,
                                        )),
                                    );
                                    builder.formula.clear();
                                    builder.has_formula = false;
                                    builder.formula_kind = None;
                                }
                            } else if strict_array_range.is_some()
                                && builder.has_value
                                && !builder.formula.is_empty()
                                && !formula_is_portable(
                                    &builder.formula,
                                    context.formula_names,
                                    context.sheet_id,
                                    coordinate,
                                    part,
                                    context.limits,
                                )?
                            {
                                // A strict single-cell array has no group to flatten. Keep a
                                // compatible formula, but allow the same direct-cache recovery
                                // as an ordinary unsupported formula.
                                builder.formula_kind = None;
                            }
                            let value = cell_value(
                                builder.kind.as_deref(),
                                &builder.value,
                                builder.has_value,
                                &builder.formula,
                                builder.has_formula,
                                builder.formula_kind.as_deref(),
                                &builder.inline_text,
                                context
                                    .styles
                                    .get(builder.style)
                                    .unwrap_or(&StyleProperties::default()),
                                context.shared_strings,
                                context.sheet_id,
                                context.formula_names,
                                context.date_1904,
                                coordinate,
                                part,
                                context.limits,
                                report,
                            )?;
                            insert_cell(
                                &mut worksheet,
                                coordinate,
                                value,
                                builder.source_has_formula,
                                builder.style,
                                context.styles,
                                part,
                                context.limits,
                            )?;
                        }
                        cell_content_depth = 0;
                        inline_phonetic_depth = 0;
                    }
                    _ => {}
                }
                if name != b"c" && cell.is_some() && cell_content_depth > 0 {
                    cell_content_depth -= 1;
                }
                xml_depth = xml_depth
                    .checked_sub(1)
                    .ok_or_else(|| invalid(part, "XML closes an element that was not open"))?;
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => return Err(invalid(part, &format!("malformed worksheet XML: {error}"))),
        }
    }
    if cell.is_some() {
        return Err(invalid(part, "worksheet ended inside a cell"));
    }
    if merge_cells.is_some() {
        return Err(invalid(part, "worksheet ended inside mergeCells"));
    }
    resolve_shared_formulas(&mut worksheet, &shared_formula_cells, context, part, report)?;
    Ok(worksheet)
}

/// Rejects worksheet XML whose semantic elements have been moved out of their
/// `SpreadsheetML` parents. The streaming importer below intentionally matches
/// local names so it can support both strict and transitional OOXML. Without
/// this pass, a `row`, `c`, `col`, or `tablePart` hidden beneath unrelated
/// markup could be mistaken for the real worksheet content.
fn validate_worksheet_hierarchy(bytes: &[u8], part: &str) -> Result<(), ConvertError> {
    let mut reader = Reader::from_reader(bytes);
    let mut open = Vec::new();
    let mut saw_root = false;
    let mut closed_root = false;
    let mut saw_sheet_data = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(element)) => {
                let node = worksheet_hierarchy_element(local_name(element.name().as_ref()));
                admit_worksheet_hierarchy_element(
                    node,
                    open.last().copied(),
                    &mut saw_root,
                    closed_root,
                    &mut saw_sheet_data,
                    part,
                )?;
                open.try_reserve(1)
                    .map_err(|_| resource(part, "worksheet XML hierarchy exceeds memory"))?;
                open.push(node);
            }
            Ok(Event::Empty(element)) => {
                let node = worksheet_hierarchy_element(local_name(element.name().as_ref()));
                admit_worksheet_hierarchy_element(
                    node,
                    open.last().copied(),
                    &mut saw_root,
                    closed_root,
                    &mut saw_sheet_data,
                    part,
                )?;
                if node == WorksheetHierarchyElement::Worksheet {
                    closed_root = true;
                }
            }
            Ok(Event::End(element)) => {
                let node = worksheet_hierarchy_element(local_name(element.name().as_ref()));
                let opened = open.pop().ok_or_else(|| {
                    invalid(part, "worksheet closes an element that was not open")
                })?;
                if opened != node
                    && (opened != WorksheetHierarchyElement::Other
                        || node != WorksheetHierarchyElement::Other)
                {
                    return Err(invalid(part, "worksheet XML closes a mismatched element"));
                }
                if opened == WorksheetHierarchyElement::Worksheet {
                    closed_root = true;
                }
            }
            Ok(Event::Text(text)) => {
                let text_bytes: &[u8] = text.as_ref();
                if open.is_empty() && contains_non_whitespace(text_bytes) {
                    return Err(invalid(part, "worksheet has text outside its root element"));
                }
            }
            Ok(Event::CData(_)) => {
                // XML permits whitespace character data around a document
                // element, but not a CDATA section in the prolog or epilog.
                if open.is_empty() {
                    return Err(invalid(part, "worksheet has text outside its root element"));
                }
            }
            Ok(Event::GeneralRef(_)) if open.is_empty() => {
                return Err(invalid(part, "worksheet has text outside its root element"));
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => {
                return Err(invalid(
                    part,
                    &format!("malformed worksheet XML during hierarchy validation: {error}"),
                ));
            }
        }
    }

    if !open.is_empty() {
        return Err(invalid(
            part,
            "worksheet ended before its root element closed",
        ));
    }
    if !saw_root || !closed_root {
        return Err(invalid(
            part,
            "worksheet is missing its worksheet root element",
        ));
    }
    if !saw_sheet_data {
        return Err(invalid(
            part,
            "worksheet must contain exactly one direct sheetData child",
        ));
    }
    Ok(())
}

fn contains_non_whitespace(bytes: &[u8]) -> bool {
    bytes.iter().any(|byte| !byte.is_ascii_whitespace())
}

fn worksheet_hierarchy_element(name: &[u8]) -> WorksheetHierarchyElement {
    match name {
        b"worksheet" => WorksheetHierarchyElement::Worksheet,
        b"sheetData" => WorksheetHierarchyElement::SheetData,
        b"row" => WorksheetHierarchyElement::Row,
        b"c" => WorksheetHierarchyElement::Cell,
        b"cols" => WorksheetHierarchyElement::Cols,
        b"col" => WorksheetHierarchyElement::Col,
        b"tableParts" => WorksheetHierarchyElement::TableParts,
        b"tablePart" => WorksheetHierarchyElement::TablePart,
        b"mergeCells" => WorksheetHierarchyElement::MergeCells,
        b"mergeCell" => WorksheetHierarchyElement::MergeCell,
        b"v" => WorksheetHierarchyElement::Value,
        b"f" => WorksheetHierarchyElement::Formula,
        b"is" => WorksheetHierarchyElement::InlineString,
        b"r" => WorksheetHierarchyElement::RichTextRun,
        b"rPh" => WorksheetHierarchyElement::PhoneticRun,
        b"t" => WorksheetHierarchyElement::Text,
        _ => WorksheetHierarchyElement::Other,
    }
}

fn admit_worksheet_hierarchy_element(
    node: WorksheetHierarchyElement,
    parent: Option<WorksheetHierarchyElement>,
    saw_root: &mut bool,
    closed_root: bool,
    saw_sheet_data: &mut bool,
    part: &str,
) -> Result<(), ConvertError> {
    if !*saw_root {
        if node != WorksheetHierarchyElement::Worksheet || parent.is_some() {
            return Err(invalid(
                part,
                "worksheet is missing its worksheet root element",
            ));
        }
        *saw_root = true;
        return Ok(());
    }
    if closed_root || parent.is_none() {
        return Err(invalid(part, "worksheet has more than one root element"));
    }
    if node == WorksheetHierarchyElement::Worksheet {
        return Err(invalid(part, "worksheet root element cannot be nested"));
    }

    let required_parent = match node {
        WorksheetHierarchyElement::SheetData
        | WorksheetHierarchyElement::Cols
        | WorksheetHierarchyElement::TableParts
        | WorksheetHierarchyElement::MergeCells => Some(WorksheetHierarchyElement::Worksheet),
        WorksheetHierarchyElement::Row => Some(WorksheetHierarchyElement::SheetData),
        WorksheetHierarchyElement::Cell => Some(WorksheetHierarchyElement::Row),
        WorksheetHierarchyElement::Col => Some(WorksheetHierarchyElement::Cols),
        WorksheetHierarchyElement::TablePart => Some(WorksheetHierarchyElement::TableParts),
        WorksheetHierarchyElement::MergeCell => Some(WorksheetHierarchyElement::MergeCells),
        WorksheetHierarchyElement::Value
        | WorksheetHierarchyElement::Formula
        | WorksheetHierarchyElement::InlineString => Some(WorksheetHierarchyElement::Cell),
        WorksheetHierarchyElement::RichTextRun | WorksheetHierarchyElement::PhoneticRun => {
            Some(WorksheetHierarchyElement::InlineString)
        }
        WorksheetHierarchyElement::Text
        | WorksheetHierarchyElement::Worksheet
        | WorksheetHierarchyElement::Other => None,
    };
    if let Some(required_parent) = required_parent {
        if parent != Some(required_parent) {
            return Err(invalid(
                part,
                "worksheet semantic element appears below an invalid parent",
            ));
        }
    }
    if node == WorksheetHierarchyElement::Text
        && !matches!(
            parent,
            Some(
                WorksheetHierarchyElement::InlineString
                    | WorksheetHierarchyElement::RichTextRun
                    | WorksheetHierarchyElement::PhoneticRun
            )
        )
    {
        return Err(invalid(
            part,
            "worksheet text element appears below an invalid parent",
        ));
    }
    if node == WorksheetHierarchyElement::SheetData {
        if *saw_sheet_data {
            return Err(invalid(
                part,
                "worksheet must contain exactly one direct sheetData child",
            ));
        }
        *saw_sheet_data = true;
    }
    Ok(())
}

fn record_merge_cell(
    merge_cells: &mut Option<MergeCellsState>,
    depth: usize,
    part: &str,
) -> Result<(), ConvertError> {
    let state = merge_cells
        .as_mut()
        .ok_or_else(|| invalid(part, "mergeCell is outside mergeCells"))?;
    if state.depth.checked_add(1) != Some(depth) {
        return Err(invalid(
            part,
            "mergeCell must be a direct child of mergeCells",
        ));
    }
    state.actual_count = state
        .actual_count
        .checked_add(1)
        .ok_or_else(|| invalid(part, "mergeCell count overflows u32"))?;
    Ok(())
}

fn finish_merge_cells(state: MergeCellsState, part: &str) -> Result<(), ConvertError> {
    if state.actual_count == 0 {
        return Err(invalid(
            part,
            "mergeCells must contain at least one mergeCell",
        ));
    }
    if state
        .expected_count
        .is_some_and(|expected| expected != state.actual_count)
    {
        return Err(invalid(
            part,
            "mergeCells count does not match its mergeCell entries",
        ));
    }
    Ok(())
}

/// Extracts the finite OOXML shared-formula group identifier. A missing or
/// malformed identifier leaves the cell available for a cached-value fallback
/// rather than making the rest of an otherwise-readable worksheet unusable.
fn shared_formula_index(
    reader: &Reader<&[u8]>,
    element: &BytesStart<'_>,
    formula_kind: Option<&str>,
    part: &str,
) -> Result<Option<u32>, ConvertError> {
    if formula_kind != Some("shared") {
        return Ok(None);
    }
    Ok(attribute(reader, element, b"si", part)?.and_then(|index| index.parse().ok()))
}

/// Captures the master group's OOXML footprint. Shared-formula followers are
/// valid only inside this rectangle, so an absent or malformed footprint is
/// intentionally not broadened into a whole-sheet group.
fn shared_formula_range(
    reader: &Reader<&[u8]>,
    element: &BytesStart<'_>,
    formula_kind: Option<&str>,
    part: &str,
) -> Result<Option<Range>, ConvertError> {
    formula_range(reader, element, formula_kind, "shared", part)
}

/// Captures an array master's finite OOXML footprint. It remains untrusted
/// until the cell coordinate is confirmed as the range start below.
fn array_formula_range(
    reader: &Reader<&[u8]>,
    element: &BytesStart<'_>,
    formula_kind: Option<&str>,
    part: &str,
) -> Result<Option<Range>, ConvertError> {
    formula_range(reader, element, formula_kind, "array", part)
}

/// Captures a data table's declared result grid for loss-reporting only. The
/// grid does not authorize array, fill, or dependency semantics in Marksheet.
fn data_table_formula_range(
    reader: &Reader<&[u8]>,
    element: &BytesStart<'_>,
    formula_kind: Option<&str>,
    part: &str,
) -> Result<Option<Range>, ConvertError> {
    formula_range(reader, element, formula_kind, "dataTable", part)
}

fn formula_range(
    reader: &Reader<&[u8]>,
    element: &BytesStart<'_>,
    formula_kind: Option<&str>,
    expected_kind: &str,
    part: &str,
) -> Result<Option<Range>, ConvertError> {
    if formula_kind != Some(expected_kind) {
        return Ok(None);
    }
    Ok(
        attribute(reader, element, b"ref", part)?.and_then(|reference| {
            parse_xlsx_absolute_range(&reference).filter(|range| {
                coordinate_in_xlsx_grid(range.start) && coordinate_in_xlsx_grid(range.end)
            })
        }),
    )
}

/// Parses the finite, optional-absolute A1 grammar OOXML uses for formula
/// master `ref` attributes. Stripping every dollar sign would accidentally accept
/// malformed spellings such as `A$$1` as a trusted footprint.
fn parse_xlsx_absolute_range(reference: &str) -> Option<Range> {
    let (start, end) = match reference.split_once(':') {
        Some((start, end)) if !end.contains(':') => (start, end),
        Some(_) => return None,
        None => (reference, reference),
    };
    Some(Range::new(
        parse_xlsx_absolute_coordinate(start)?,
        parse_xlsx_absolute_coordinate(end)?,
    ))
}

fn parse_xlsx_absolute_coordinate(reference: &str) -> Option<Coordinate> {
    let reference = reference.strip_prefix('$').unwrap_or(reference);
    let column_bytes = reference
        .bytes()
        .take_while(u8::is_ascii_alphabetic)
        .count();
    if column_bytes == 0 {
        return None;
    }
    let (column, row) = reference.split_at(column_bytes);
    let row = row.strip_prefix('$').unwrap_or(row);
    if row.is_empty() || !row.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Coordinate::parse(&format!("{column}{row}")).ok()
}

/// A cache can freeze an array group only when the OOXML master is exactly the
/// start of a finite local `ref`; accepting a range that merely contains the
/// cell would turn a malformed or follower record into an invented group.
fn strict_array_master_range(builder: &CellBuilder, coordinate: Coordinate) -> Option<Range> {
    if builder.formula_kind.as_deref() != Some("array") {
        return None;
    }
    let range = builder.array_formula_range?;
    (range.start == coordinate).then_some(range)
}

/// A data-table `ref` is useful only to say which what-if result grid was
/// discarded. It never creates a live group or permits a non-master record to
/// claim the master's range.
fn strict_data_table_master_range(builder: &CellBuilder, coordinate: Coordinate) -> Option<Range> {
    if builder.formula_kind.as_deref() != Some("dataTable") {
        return None;
    }
    let range = builder.data_table_formula_range?;
    (range.start == coordinate).then_some(range)
}

/// Determines whether an array body's source can stay live in Marksheet.
/// This mirrors `cell_value`'s admission checks so a strict single-cell array
/// can use the ordinary direct-cache recovery only after compatibility fails.
fn formula_is_portable(
    formula: &str,
    formula_names: FormulaNames<'_>,
    sheet: &SheetId,
    coordinate: Coordinate,
    part: &str,
    limits: ConversionLimits,
) -> Result<bool, ConvertError> {
    let translated = translate_excel_formula(formula, formula_names, limits.max_string_bytes, None)
        .map_err(|()| {
            resource(
                part,
                "translated formula exceeds the configured formula string limit",
            )
        })?;
    if translated.selector_error.is_some() {
        return Ok(false);
    }
    let Ok(parsed) = parse_portable_formula(&translated.source, limits) else {
        return Ok(false);
    };
    if !formula_references_in_xlsx_grid(&parsed.expression) {
        return Err(invalid(part, "formula reference exceeds the XLSX grid")
            .at(ConversionLocation::cell(sheet.clone(), coordinate)));
    }
    Ok(validate_formula_expression(&parsed.expression).is_ok())
}

/// Materializes OOXML's storage-only shared-formula compression into ordinary
/// portable formulas. Both passes deliberately happen after the worksheet XML
/// is read: a valid follower is allowed to precede its group master in the
/// part, and each follower must be adjusted from the master's coordinate.
fn resolve_shared_formulas(
    worksheet: &mut WorksheetData,
    shared_formula_cells: &[CellBuilder],
    context: &WorksheetParseContext<'_>,
    part: &str,
    report: &mut ConversionReport,
) -> Result<(), ConvertError> {
    let mut masters = BTreeMap::<u32, SharedFormulaMaster>::new();
    let mut unavailable_masters = BTreeSet::<u32>::new();

    // A shared cell with a body is a group master. Import it first so every
    // follower has the same translated portable source, independent of XML
    // order. A repeated or unsupported master makes the group unavailable:
    // retaining the cached follower values is safer than choosing one source
    // formula and silently inventing a dependency graph.
    for builder in shared_formula_cells
        .iter()
        .filter(|builder| !builder.formula.is_empty())
    {
        let coordinate = builder.coordinate.expect("cell builder has coordinate");
        let value = cell_value(
            builder.kind.as_deref(),
            &builder.value,
            // A rejected shared master may retain its direct cache as a scalar,
            // but only the `Value::Formula` case below can become the group's
            // source. The cache therefore preserves the master's stored scalar
            // without inventing a live dependency for its followers.
            builder.has_value,
            &builder.formula,
            true,
            if builder.shared_formula_index.is_some() {
                None
            } else {
                builder.formula_kind.as_deref()
            },
            &builder.inline_text,
            context
                .styles
                .get(builder.style)
                .unwrap_or(&StyleProperties::default()),
            context.shared_strings,
            context.sheet_id,
            context.formula_names,
            context.date_1904,
            coordinate,
            part,
            context.limits,
            report,
        )?;
        if let Some(shared_index) = builder.shared_formula_index {
            let Some(formula) = (match &value {
                Value::Formula(formula) => Some(formula.clone()),
                _ => None,
            }) else {
                unavailable_masters.insert(shared_index);
                masters.remove(&shared_index);
                insert_cell(
                    worksheet,
                    coordinate,
                    value,
                    builder.source_has_formula,
                    builder.style,
                    context.styles,
                    part,
                    context.limits,
                )?;
                continue;
            };
            let Some(range) = builder
                .shared_formula_range
                .filter(|range| range.contains(coordinate))
            else {
                unavailable_masters.insert(shared_index);
                masters.remove(&shared_index);
                insert_cell(
                    worksheet,
                    coordinate,
                    value,
                    builder.source_has_formula,
                    builder.style,
                    context.styles,
                    part,
                    context.limits,
                )?;
                continue;
            };
            if !unavailable_masters.contains(&shared_index)
                && masters
                    .insert(
                        shared_index,
                        SharedFormulaMaster {
                            coordinate,
                            range,
                            formula,
                        },
                    )
                    .is_some()
            {
                unavailable_masters.insert(shared_index);
                masters.remove(&shared_index);
            }
        }
        insert_cell(
            worksheet,
            coordinate,
            value,
            builder.source_has_formula,
            builder.style,
            context.styles,
            part,
            context.limits,
        )?;
    }

    for builder in shared_formula_cells
        .iter()
        .filter(|builder| builder.formula.is_empty())
    {
        let coordinate = builder.coordinate.expect("cell builder has coordinate");
        let mut fallback_reason = match builder.shared_formula_index {
            None => "shared formula follower has no valid group identifier".to_owned(),
            Some(shared_index) if unavailable_masters.contains(&shared_index) => {
                "shared formula group has no supported unique master".to_owned()
            }
            Some(shared_index) if !masters.contains_key(&shared_index) => {
                "shared formula group has no master body".to_owned()
            }
            Some(_) => String::new(),
        };
        let expanded = builder
            .shared_formula_index
            .filter(|shared_index| !unavailable_masters.contains(shared_index))
            .and_then(|shared_index| masters.get(&shared_index))
            .and_then(|master| {
                if !master.range.contains(coordinate) {
                    "shared formula follower lies outside the master footprint"
                        .clone_into(&mut fallback_reason);
                    return None;
                }
                let rewritten = rewrite_formula(
                    &master.formula,
                    &[FormulaRewrite::CopyA1 {
                        copy: A1Copy {
                            origin: master.coordinate,
                            target: coordinate,
                        },
                    }],
                );
                match rewritten {
                    Ok(rewritten)
                        if rewritten.source.as_str().len() <= context.limits.max_string_bytes =>
                    {
                        Some(rewritten.source)
                    }
                    Ok(_) => {
                        "shared formula expansion exceeds the configured string limit"
                            .clone_into(&mut fallback_reason);
                        None
                    }
                    Err(error) => {
                        fallback_reason = format!(
                            "shared formula cannot be safely expanded for this follower ({error})"
                        );
                        None
                    }
                }
            });
        let value = if let Some(formula) = expanded {
            report.exact_event(
                ConversionEvent::new(
                    ConversionFeature::Formula,
                    "shared formula follower was expanded from its group master",
                )
                .formula(FormulaDisposition::Translated)
                .at(ConversionLocation::cell(
                    context.sheet_id.clone(),
                    coordinate,
                )),
            );
            Value::Formula(formula)
        } else {
            shared_formula_cached_value(
                builder,
                context,
                coordinate,
                part,
                &fallback_reason,
                report,
            )?
        };
        insert_cell(
            worksheet,
            coordinate,
            value,
            builder.source_has_formula,
            builder.style,
            context.styles,
            part,
            context.limits,
        )?;
    }
    Ok(())
}

/// Falls back to the cached scalar only after the shared group could not be
/// expanded. This never fabricates a formula for a missing, invalid, or
/// unrepresentable master, while keeping the loss visible at the follower.
fn shared_formula_cached_value(
    builder: &CellBuilder,
    context: &WorksheetParseContext<'_>,
    coordinate: Coordinate,
    part: &str,
    reason: &str,
    report: &mut ConversionReport,
) -> Result<Value, ConvertError> {
    if !builder.has_value {
        report.approximate(
            ConversionEvent::new(
                ConversionFeature::Formula,
                format!(
                    "{reason}; formula was replaced with #NAME? because it has no explicit direct cache"
                ),
            )
            .formula(FormulaDisposition::Replaced)
            .at(ConversionLocation::cell(
                context.sheet_id.clone(),
                coordinate,
            )),
        );
        return Ok(Value::Error(CellError::Name));
    }
    report.approximate(
        ConversionEvent::new(
            ConversionFeature::Formula,
            format!("{reason}; formula was replaced by its explicit cached scalar snapshot"),
        )
        .formula(FormulaDisposition::Replaced)
        .at(ConversionLocation::cell(
            context.sheet_id.clone(),
            coordinate,
        )),
    );
    cell_value(
        builder.kind.as_deref(),
        &builder.value,
        builder.has_value,
        "",
        false,
        None,
        &builder.inline_text,
        context
            .styles
            .get(builder.style)
            .unwrap_or(&StyleProperties::default()),
        context.shared_strings,
        context.sheet_id,
        context.formula_names,
        context.date_1904,
        coordinate,
        part,
        context.limits,
        report,
    )
}

fn check_worksheet_record_capacity(
    worksheet: &WorksheetData,
    deferred_shared_cells: usize,
    part: &str,
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    let record_count = worksheet
        .cells
        .len()
        .checked_add(worksheet.style_only.len())
        .and_then(|count| count.checked_add(deferred_shared_cells))
        .ok_or_else(|| resource(part, "worksheet cell record count overflow"))?;
    if record_count >= usize::try_from(limits.max_cells).unwrap_or(usize::MAX) {
        return Err(resource(
            part,
            "worksheet cell count exceeds the configured limit",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cell_value(
    kind: Option<&str>,
    raw: &str,
    has_value: bool,
    formula: &str,
    has_formula: bool,
    formula_kind: Option<&str>,
    inline: &str,
    style: &StyleProperties,
    shared_strings: &[String],
    sheet: &SheetId,
    formula_names: FormulaNames<'_>,
    date_1904: bool,
    coordinate: Coordinate,
    part: &str,
    limits: ConversionLimits,
    report: &mut ConversionReport,
) -> Result<Value, ConvertError> {
    if !formula.is_empty() {
        let translated =
            translate_excel_formula(formula, formula_names, limits.max_string_bytes, None)
                .map_err(|()| {
                    resource(
                        part,
                        "translated formula exceeds the configured formula string limit",
                    )
                })?;
        let source = translated.source;
        let selector_error = translated.selector_error;
        check_translated_formula_limit(&source, part, limits)?;
        let parsed = selector_error
            .is_none()
            .then(|| parse_portable_formula(&source, limits));
        if parsed.as_ref().is_some_and(|result| {
            result
                .as_ref()
                .is_ok_and(|formula| !formula_references_in_xlsx_grid(&formula.expression))
        }) {
            return Err(invalid(part, "formula reference exceeds the XLSX grid")
                .at(ConversionLocation::cell(sheet.clone(), coordinate)));
        }
        let profile_error = parsed
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .and_then(|formula| validate_formula_expression(&formula.expression).err());
        if selector_error.is_some()
            || parsed.as_ref().is_some_and(Result::is_err)
            || profile_error.is_some()
        {
            let replacement = if profile_error
                .as_ref()
                .is_some_and(FormulaProfileError::is_invalid_arity)
            {
                CellError::Value
            } else {
                CellError::Name
            };
            let reason = selector_error.map_or_else(
                || {
                    profile_error.as_ref().map_or_else(
                        || "formula is outside portable-a1@1 syntax".to_owned(),
                        ToString::to_string,
                    )
                },
                |error| format!("unrepresentable Excel structured-reference selector ({error})"),
            );
            if has_value && matches!(formula_kind, None | Some("normal")) {
                report.approximate(
                    ConversionEvent::new(
                        ConversionFeature::Formula,
                        format!(
                            "unsupported Excel formula was replaced by its explicit cached scalar snapshot ({reason})"
                        ),
                    )
                    .formula(FormulaDisposition::Replaced)
                    .at(ConversionLocation::cell(sheet.clone(), coordinate)),
                );
                // Cached XLSX formula results are never calculator inputs. This
                // import-only, explicitly lossy snapshot is materialized only
                // when the original formula cannot enter portable-a1@1.
                return cell_value(
                    kind,
                    raw,
                    false,
                    "",
                    false,
                    None,
                    inline,
                    style,
                    shared_strings,
                    sheet,
                    formula_names,
                    date_1904,
                    coordinate,
                    part,
                    limits,
                    report,
                );
            }
            report.approximate(
                ConversionEvent::new(
                    ConversionFeature::Formula,
                    format!(
                        "unsupported Excel formula was replaced with {} ({reason})",
                        replacement.token()
                    ),
                )
                .formula(FormulaDisposition::Replaced)
                .at(ConversionLocation::cell(sheet.clone(), coordinate)),
            );
            return Ok(Value::Error(replacement));
        }
        let event = ConversionEvent::new(
                ConversionFeature::Formula,
                if formula_kind.is_some() {
                    "supported formula body was imported, but its shared, array, or data-table mode was flattened"
                } else {
                    "supported Excel formula was translated to portable-a1@1"
                },
            )
            .formula(FormulaDisposition::Translated)
            .at(ConversionLocation::cell(sheet.clone(), coordinate));
        if formula_kind.is_some() {
            report.approximate(event);
        } else {
            report.exact_event(event);
        }
        return FormulaSource::new(source)
            .map(Value::Formula)
            .map_err(|error| invalid(part, &error.to_string()));
    }
    if has_formula {
        if !has_value {
            report.approximate(
                ConversionEvent::new(
                    ConversionFeature::Formula,
                    "formula record without a portable body was replaced with #NAME? because it has no explicit direct cache",
                )
                .formula(FormulaDisposition::Replaced)
                .at(ConversionLocation::cell(sheet.clone(), coordinate)),
            );
            return Ok(Value::Error(CellError::Name));
        }
        report.approximate(
            ConversionEvent::new(
                ConversionFeature::Formula,
                "formula record without a portable body was replaced by its explicit cached scalar snapshot",
            )
            .formula(FormulaDisposition::Replaced)
            .at(ConversionLocation::cell(sheet.clone(), coordinate)),
        );
    }
    // The corresponding shared-string normalization is reported once per part;
    // inline and formula-cached strings are per-cell, so the coercion is
    // reported at the cell the way other scalar approximations are.
    let mut normalized_text = |text: &str| {
        if text.contains('\r') {
            report.approximate(
                ConversionEvent::new(
                    ConversionFeature::Cell,
                    "in-cell carriage return line break was normalized to a line feed",
                )
                .at(ConversionLocation::cell(sheet.clone(), coordinate)),
            );
        }
        Value::Text(normalize_cell_text(text).into_owned())
    };
    match kind {
        Some("inlineStr") => Ok(normalized_text(inline)),
        Some("s") => {
            let index = raw
                .parse::<usize>()
                .map_err(|_| invalid(part, "shared string index is not an integer"))?;
            shared_strings
                .get(index)
                .cloned()
                .map(Value::Text)
                .ok_or_else(|| invalid(part, "shared string index is out of bounds"))
        }
        Some("str") => Ok(normalized_text(raw)),
        // `<v>` is string-typed; ECMA-376 restricts this content to a Boolean
        // in prose, so a cell shares the `xsd:boolean` lexical space every
        // Boolean attribute in the package already uses.
        Some("b") => parse_bool(raw, part).map(Value::Boolean).map_err(|_| {
            ConvertError::new(
                ConvertErrorCode::InvalidPackage,
                "Boolean cell value is not an xsd:boolean",
            )
            .at(xlsx_location(part, Some(&coordinate.to_string())))
        }),
        Some("e") => import_xlsx_error_token(raw, sheet, coordinate, part, report),
        Some("d") => import_iso_date_cell(raw, sheet, coordinate, part, report),
        None | Some("n") => {
            if raw.is_empty() {
                return Ok(Value::Blank);
            }
            let number = raw
                .parse::<f64>()
                .map_err(|_| invalid(part, "numeric cell contains an invalid number"))?;
            if !number.is_finite() {
                return Err(invalid(part, "numeric cell is not finite"));
            }
            let Some(format @ (NumberFormat::Date | NumberFormat::DateTime)) = style.number else {
                return Ok(Value::Number(number));
            };
            // Excel's 1900 calendar deliberately exposes serial 60 as the
            // nonexistent 1900-02-29. Marksheet has no valid Date value for
            // that day, so retain the original finite serial instead of
            // shifting it onto a real date. Keep the imported date style: an
            // XLSX re-export then preserves both the value and its display
            // intent without inventing a calendar value.
            if !date_1904 && (60.0..61.0).contains(&number) {
                report.approximate(
                    ConversionEvent::new(
                        ConversionFeature::Cell,
                        "1900 date-system serial for Excel's fictitious 1900-02-29 was preserved numerically",
                    )
                    .at(ConversionLocation::cell(sheet.clone(), coordinate)),
                );
                return Ok(Value::Number(number));
            }
            // The serial only means a date because of its cell format, and
            // Excel's fictitious 1900 leap day makes the mapping approximate.
            let value = excel_serial(number, format == NumberFormat::DateTime, date_1904, part)?;
            report.approximate(
                ConversionEvent::new(
                    ConversionFeature::Cell,
                    "numeric cell was reinterpreted as an absolute date by its date number format",
                )
                .at(ConversionLocation::cell(sheet.clone(), coordinate)),
            );
            Ok(value)
        }
        Some(other) => Err(ConvertError::new(
            ConvertErrorCode::UnsupportedPackage,
            format!("unsupported XLSX cell type {other:?}"),
        )
        .at(xlsx_location(part, Some(&coordinate.to_string())))),
    }
}

/// Current Excel error categories that are not part of Marksheet's core model.
///
/// Keep this whitelist exact and closed: accepting arbitrary `t="e"` content
/// would turn a malformed package into an undisclosed generic error.
const UNREPRESENTABLE_XLSX_ERROR_TOKENS: [&str; 11] = [
    "#NULL!",
    "#GETTING_DATA",
    "#SPILL!",
    "#CALC!",
    "#FIELD!",
    "#BLOCKED!",
    "#CONNECT!",
    "#UNKNOWN!",
    "#BUSY!",
    "#PYTHON!",
    "#TIMEOUT!",
];

/// Imports one direct XLSX error token without broadening Marksheet's core
/// error language. Excel has error categories outside Marksheet's core subset;
/// each listed category is still an error scalar, but has no
/// distinct portable-a1@1 meaning. Keep the error behavior as `#VALUE!` and
/// report the lost category rather than rejecting the entire package.
fn import_xlsx_error_token(
    raw: &str,
    sheet: &SheetId,
    coordinate: Coordinate,
    part: &str,
    report: &mut ConversionReport,
) -> Result<Value, ConvertError> {
    if let Some(error) = CellError::parse(raw) {
        return Ok(Value::Error(error));
    }
    if UNREPRESENTABLE_XLSX_ERROR_TOKENS.contains(&raw) {
        report.approximate(
            ConversionEvent::new(
                ConversionFeature::Cell,
                format!(
                    "XLSX error token {raw} has no Marksheet core equivalent and was represented as #VALUE!"
                ),
            )
            .at(ConversionLocation::cell(sheet.clone(), coordinate)),
        );
        return Ok(Value::Error(CellError::Value));
    }
    Err(ConvertError::new(
        ConvertErrorCode::UnsupportedPackage,
        format!("unsupported XLSX error token {raw:?}"),
    )
    .at(xlsx_location(part, Some(&coordinate.to_string()))))
}

/// Imports one ISO 29500 `t="d"` cell value.
///
/// ISO 29500-1 §18.17.4 permits an ISO 8601 date, time, or datetime here. The
/// schema types `<v>` as `ST_Xstring`, so that is a prose restriction rather
/// than a schema type, and the value is validated against Marksheet's own
/// scalar profile instead of a schema datatype.
///
/// A date-only value uses the authored date profile. A datetime's UTC offset
/// is optional — §18.17.4 defines the content as local time and is silent on
/// offsets — and Strict producers routinely omit it; because a Marksheet `DateTime` carries its offset as part
/// of the value, an offsetless source is completed with `Z`, the UTC convention
/// the numeric serial path already applies to a format-dated number, and that
/// assumption is reported at the cell. A bare time has no Marksheet scalar at
/// all, so it is unsupported content rather than a malformed package.
///
/// Once the offsetless and end-of-day spellings have been completed, the
/// remaining boundaries are the model's own scalar profile, so import never
/// admits a completed value that authored Marksheet source would reject.
fn import_iso_date_cell(
    raw: &str,
    sheet: &SheetId,
    coordinate: Coordinate,
    part: &str,
    report: &mut ConversionReport,
) -> Result<Value, ConvertError> {
    let cell = || xlsx_location(part, Some(&coordinate.to_string()));
    let malformed =
        |message: &str| ConvertError::new(ConvertErrorCode::InvalidPackage, message).at(cell());
    if is_iso_time_content(raw) {
        return Err(ConvertError::new(
            ConvertErrorCode::UnsupportedPackage,
            format!("unsupported ISO 8601 time content {raw:?} in a date cell"),
        )
        .at(cell()));
    }
    if raw.len() == 10 {
        // The model owns the authored date profile: a four-digit proleptic
        // Gregorian year, zero-padded fields, and no sign prefix.
        let Ok(Value::Date(date)) = Value::parse_strict(raw) else {
            return Err(malformed("ISO date cell is not a valid ISO 8601 date"));
        };
        return Ok(Value::Date(date));
    }
    let (civil, offset) = split_iso_datetime_offset(raw);
    let carried = iso_end_of_day_midnight(civil);
    let spelling = format!(
        "{}{}",
        carried.as_deref().unwrap_or(civil),
        offset.unwrap_or("Z")
    );
    let Ok(Value::DateTime(datetime)) = Value::parse_strict(&spelling) else {
        return Err(malformed(
            "ISO datetime cell is not a valid ISO 8601 datetime",
        ));
    };
    let datetime = if carried.is_some() {
        datetime
            .checked_add(Duration::days(1))
            .ok_or_else(|| malformed("ISO datetime cell is outside the supported calendar"))?
    } else {
        datetime
    };
    if offset.is_none() {
        report.approximate(
            ConversionEvent::new(
                ConversionFeature::Cell,
                "ISO datetime cell without a UTC offset was imported at an assumed UTC offset",
            )
            .at(ConversionLocation::cell(sheet.clone(), coordinate)),
        );
    }
    Ok(Value::DateTime(datetime))
}

/// Recognizes the ISO 8601 time content §18.17.4 also permits in a `t="d"`
/// cell: a bare clock time, and a datetime written to minute accuracy.
/// Marksheet's core has no time scalar and cannot invent the missing date or
/// seconds, so this content is unsupported rather than malformed — the package
/// is conformant and only the value is unrepresentable. The recognizer stays
/// deliberately narrow so a genuinely garbled value is still reported as a
/// malformed package.
fn is_iso_time_content(raw: &str) -> bool {
    let (civil, offset) = split_iso_datetime_offset(raw);
    // The split over-recognizes an offset-shaped tail; a garbled offset makes
    // the whole value malformed rather than unsupported time content.
    if offset.is_some_and(|offset| offset != "Z" && !is_profile_bounded_offset(offset)) {
        return false;
    }
    if is_iso_clock_time(civil) {
        return true;
    }
    civil.split_once('T').is_some_and(|(date, time)| {
        matches!(Value::parse_strict(date), Ok(Value::Date(_)))
            && time.len() == 5
            && is_iso_clock_time(time)
    })
}

/// A `±HH:MM` offset tail inside the scalar profile's bounds, the widest any
/// conformant reading allows.
fn is_profile_bounded_offset(offset: &str) -> bool {
    let bytes = offset.as_bytes();
    two_digit_field_below(bytes, 1, 24) && two_digit_field_below(bytes, 4, 60)
}

/// `HH:MM`, `HH:MM:SS`, or `HH:MM:SS.<digits>` inside the ISO 8601 civil
/// ranges.
fn is_iso_clock_time(value: &str) -> bool {
    let bytes = value.as_bytes();
    if !two_digit_field_below(bytes, 0, 24)
        || bytes.get(2) != Some(&b':')
        || !two_digit_field_below(bytes, 3, 60)
    {
        return false;
    }
    if bytes.len() == 5 {
        return true;
    }
    if bytes.get(5) != Some(&b':') || !two_digit_field_below(bytes, 6, 60) {
        return false;
    }
    match bytes[8..].split_first() {
        None => true,
        Some((b'.', digits)) => !digits.is_empty() && digits.iter().all(u8::is_ascii_digit),
        Some(_) => false,
    }
}

/// A zero-padded two-digit field at `index` whose value is below `limit`.
fn two_digit_field_below(bytes: &[u8], index: usize, limit: u8) -> bool {
    bytes.get(index..index + 2).is_some_and(|field| {
        field.iter().all(u8::is_ascii_digit) && (field[0] - b'0') * 10 + (field[1] - b'0') < limit
    })
}

/// Splits an ISO 8601 datetime spelling into its civil part and the offset it
/// states, if any. Only the two offset forms the scalar profile accepts are
/// recognized; any other trailing text stays in the civil part, where the
/// scalar parser rejects it instead of it being mistaken for an offset. The
/// split deliberately over-recognizes an offset-shaped tail and relies on that
/// downstream validation rather than deciding validity itself.
fn split_iso_datetime_offset(raw: &str) -> (&str, Option<&str>) {
    if let Some(civil) = raw.strip_suffix('Z') {
        return (civil, Some("Z"));
    }
    let Some(index) = raw.len().checked_sub(6) else {
        return (raw, None);
    };
    let Some(tail) = raw.get(index..) else {
        return (raw, None);
    };
    let bytes = tail.as_bytes();
    if matches!(bytes[0], b'+' | b'-')
        && bytes[3] == b':'
        && bytes[1..3].iter().all(u8::is_ascii_digit)
        && bytes[4..6].iter().all(u8::is_ascii_digit)
    {
        return (&raw[..index], Some(tail));
    }
    (raw, None)
}

/// Rewrites the ISO 8601 end-of-day spelling `24:00:00`, with an absent or
/// all-zero fractional part, as the midnight that starts the following day —
/// the instant the spelling is defined to name. Marksheet has no hour 24, and
/// the numeric serial path already carries a fraction that rounds to a whole
/// day rather than constructing one. Any other minute, second, or a nonzero
/// fraction is not this spelling and is left for the scalar parser to reject.
fn iso_end_of_day_midnight(civil: &str) -> Option<String> {
    let (date, time) = civil.split_once('T')?;
    let fraction = time.strip_prefix("24:00:00")?;
    let zero_fraction = match fraction.strip_prefix('.') {
        None => fraction.is_empty(),
        Some(digits) => !digits.is_empty() && digits.bytes().all(|digit| digit == b'0'),
    };
    zero_fraction.then(|| format!("{date}T00:00:00{fraction}"))
}

fn parse_portable_formula(
    source: &str,
    limits: ConversionLimits,
) -> Result<marksheet_calc::formula::Formula, marksheet_calc::formula::FormulaError> {
    parse_formula(
        source,
        &ParseLimits {
            max_source_bytes: limits.max_string_bytes,
            max_tokens: limits.max_string_bytes.min(100_000),
            max_depth: limits.max_xml_depth,
            max_nodes: limits.max_string_bytes.min(100_000),
            max_function_arguments: limits.max_string_bytes.min(10_000),
        },
    )
}

/// Formula text can expand when an XLSX spelling is rewritten to generated
/// Marksheet IDs. It is not an unsupported-formula fallback: exceeding the
/// configured post-translation bound is a conversion resource failure.
fn check_translated_formula_limit(
    source: &str,
    part: &str,
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    if source.len() > limits.max_string_bytes {
        return Err(resource(
            part,
            "translated formula exceeds the configured formula string limit",
        ));
    }
    Ok(())
}

fn formula_references_in_xlsx_grid(expression: &Expr) -> bool {
    match &expression.kind {
        ExprKind::Literal { .. } => true,
        ExprKind::Reference { reference } => match reference {
            marksheet_calc::formula::Reference::Cell { address, .. } => {
                coordinate_in_xlsx_grid(address.coordinate)
            }
            marksheet_calc::formula::Reference::Range(range) => {
                coordinate_in_xlsx_grid(range.start.coordinate)
                    && coordinate_in_xlsx_grid(range.end.coordinate)
            }
            marksheet_calc::formula::Reference::Name { .. }
            | marksheet_calc::formula::Reference::Structured(_) => true,
        },
        ExprKind::Unary { operand, .. } => formula_references_in_xlsx_grid(operand),
        ExprKind::Binary { left, right, .. } => {
            formula_references_in_xlsx_grid(left) && formula_references_in_xlsx_grid(right)
        }
        ExprKind::Call { call } => call.arguments.iter().all(formula_references_in_xlsx_grid),
    }
}

/// A table-column expression inside a calculated-column formula is ambiguous:
/// Excel may implicitly intersect it with the row being filled, while portable
/// Marksheet always evaluates it as a table range. Explicit current-row
/// selectors are typed separately and remain safe to import as fills.
fn expression_contains_structured_column(expression: &Expr) -> bool {
    match &expression.kind {
        ExprKind::Literal { .. } => false,
        ExprKind::Reference { reference } => matches!(
            reference,
            marksheet_calc::formula::Reference::Structured(
                marksheet_calc::formula::StructuredReference::Column { .. }
            )
        ),
        ExprKind::Unary { operand, .. } => expression_contains_structured_column(operand),
        ExprKind::Binary { left, right, .. } => {
            expression_contains_structured_column(left)
                || expression_contains_structured_column(right)
        }
        ExprKind::Call { call } => call
            .arguments
            .iter()
            .any(expression_contains_structured_column),
    }
}

/// A calculated-column declaration applies its formula semantics to each body
/// cell. When its plain column selector is ambiguous between Excel implicit
/// intersection and Marksheet range evaluation, lower those matching body
/// formulas too; merely omitting the `@fill` would leave live formulas with
/// the wrong dependency graph in the retained table cells.
#[allow(clippy::too_many_arguments)]
fn replace_calculated_column_structured_references(
    cells: &mut [Vec<Cell>],
    table_range: Range,
    column_index: usize,
    part: &str,
    limits: ConversionLimits,
    formula_bearing_cells: &BTreeSet<Coordinate>,
    declaration_formula: &str,
) -> Result<BTreeSet<String>, ConvertError> {
    let mut parsed = parse_portable_formula(declaration_formula, limits).map_err(|error| {
        ConvertError::new(
            ConvertErrorCode::Internal,
            format!(
                "imported calculated-column formula could not be reparsed for implicit-intersection lowering: {error}"
            ),
        )
    })?;
    if !replace_structured_column_references(&mut parsed.expression) {
        return Err(ConvertError::new(
            ConvertErrorCode::Internal,
            "calculated-column selector did not lower to a structured column reference",
        ));
    }
    let rewritten = format_formula(&parsed).map_err(|error| {
        ConvertError::new(
            ConvertErrorCode::Internal,
            format!(
                "calculated-column formula could not be formatted after implicit-intersection lowering: {error}"
            ),
        )
    })?;
    if rewritten.len() > limits.max_string_bytes {
        return Err(resource(
            part,
            "calculated-column formula rewrite exceeds the formula string limit",
        ));
    }
    let declaration_formula = FormulaSource::new(rewritten).map_err(|error| {
        ConvertError::new(
            ConvertErrorCode::Internal,
            format!("calculated-column formula rewrite is not a model formula: {error}"),
        )
    })?;
    let declaration_origin = cell_offset(table_range.start, column_index, 1)?;
    let mut rewritten_cells = BTreeSet::new();
    for (row_offset, row) in cells.iter_mut().enumerate().skip(1) {
        let cell = row.get_mut(column_index).ok_or_else(|| {
            ConvertError::new(
                ConvertErrorCode::Internal,
                "calculated column is outside its rectangular table cells",
            )
        })?;
        let coordinate = cell_offset(table_range.start, column_index, row_offset)?;
        if !formula_bearing_cells.contains(&coordinate) {
            continue;
        }
        let replacement = match &mut cell.value {
            // Preserve a physical body formula's row-relative A1 spelling
            // whenever it can itself be lowered safely. Excel may store the
            // expanded calculated-column formula separately at every row.
            Value::Formula(formula) => {
                let mut body = parse_portable_formula(formula.as_str(), limits).map_err(|error| {
                    ConvertError::new(
                        ConvertErrorCode::Internal,
                        format!(
                            "imported calculated-column body formula could not be reparsed: {error}"
                        ),
                    )
                })?;
                if replace_structured_column_references(&mut body.expression) {
                    let rewritten = format_formula(&body).map_err(|error| {
                        ConvertError::new(
                            ConvertErrorCode::Internal,
                            format!(
                                "calculated-column body formula could not be formatted: {error}"
                            ),
                        )
                    })?;
                    if rewritten.len() > limits.max_string_bytes {
                        return Err(resource(
                            part,
                            "calculated-column formula rewrite exceeds the formula string limit",
                        ));
                    }
                    FormulaSource::new(rewritten).map_err(|error| {
                        ConvertError::new(
                            ConvertErrorCode::Internal,
                            format!(
                                "calculated-column body rewrite is not a model formula: {error}"
                            ),
                        )
                    })?
                } else {
                    copy_calculated_column_formula(
                        &declaration_formula,
                        declaration_origin,
                        coordinate,
                        part,
                        limits,
                    )?
                }
            }
            // A bare body selector is not valid standalone Marksheet syntax,
            // so first-pass parsing may already have materialized its cache or
            // #NAME?. The declaration is authoritative, but CopyA1 preserves
            // its relative references at the body's actual row.
            _ => copy_calculated_column_formula(
                &declaration_formula,
                declaration_origin,
                coordinate,
                part,
                limits,
            )?,
        };
        // Rebuild only cells that actually carried a formula record, never
        // unrelated cached/scalar table values.
        cell.value = Value::Formula(replacement);
        rewritten_cells.insert(coordinate.to_string());
    }
    Ok(rewritten_cells)
}

/// Accumulates all unsafe calculated columns across the workbook so report
/// supersession scans the report once instead of once per table or worksheet.
#[derive(Default)]
struct ImplicitIntersectionFormulaRewrites {
    cells: BTreeMap<SheetId, BTreeSet<String>>,
}

impl ImplicitIntersectionFormulaRewrites {
    fn record_many(&mut self, sheet: &SheetId, cells: BTreeSet<String>) {
        self.cells.entry(sheet.clone()).or_default().extend(cells);
    }

    fn covers(&self, location: &ConversionLocation) -> bool {
        matches!(location, ConversionLocation::Cell { sheet, cell }
            if self.cells.get(sheet).is_some_and(|cells| cells.contains(cell)))
    }

    fn apply(self, report: &mut ConversionReport) {
        if self.cells.is_empty() {
            return;
        }
        let retained_mode_evidence: Vec<_> = report
            .outcomes()
            .iter()
            .filter(|outcome| {
                outcome.feature == "portable_formulas"
                    && outcome.outcome == crate::FeatureOutcome::Approximated
                    && formula_storage_mode_evidence(outcome)
            })
            .flat_map(|outcome| {
                outcome
                    .locations
                    .iter()
                    .filter(|location| self.covers(location))
                    .map(|location| {
                        let mut preserved = outcome.clone();
                        preserved.locations = vec![location.clone()];
                        preserved
                    })
            })
            .collect();
        // A declaration-driven reconstruction supersedes every prior per-cell
        // formula/cache claim and scalar coercion at these cells. Retain only
        // independent storage-mode evidence (shared/array/data-table
        // flattening) after the indexed retraction, then record the actual
        // #REF! lowering.
        report.retract_cells_for_feature_groups(
            &[ConversionFeature::Formula, ConversionFeature::Cell],
            &self.cells,
        );
        for evidence in retained_mode_evidence {
            report.approximate(evidence);
        }
        for (sheet, cells) in self.cells {
            for cell in cells {
                report.approximate(
                    ConversionEvent::new(
                        ConversionFeature::Formula,
                        "calculated-column table-column selector was translated to #REF! because Excel implicit intersection cannot be represented exactly",
                    )
                    .formula(FormulaDisposition::Translated)
                    .at(ConversionLocation::Cell {
                        sheet: sheet.clone(),
                        cell,
                    }),
                );
            }
        }
    }
}

fn copy_calculated_column_formula(
    declaration: &FormulaSource,
    origin: Coordinate,
    target: Coordinate,
    part: &str,
    limits: ConversionLimits,
) -> Result<FormulaSource, ConvertError> {
    let copied = rewrite_formula(
        declaration,
        &[FormulaRewrite::CopyA1 {
            copy: A1Copy { origin, target },
        }],
    )
    .map_err(|error| {
        ConvertError::new(
            ConvertErrorCode::Internal,
            format!("calculated-column formula could not be copied to its body row: {error}"),
        )
    })?
    .source;
    if copied.as_str().len() > limits.max_string_bytes {
        return Err(resource(
            part,
            "calculated-column formula rewrite exceeds the formula string limit",
        ));
    }
    Ok(copied)
}

fn formula_storage_mode_evidence(outcome: &ConversionEvent) -> bool {
    outcome.detail.as_deref().is_some_and(|detail| {
        !detail.contains("cached scalar")
            && (detail.contains("shared, array, or data-table mode was flattened")
                || detail.contains("Excel data-table formula was discarded"))
    })
}

fn replace_structured_column_references(expression: &mut Expr) -> bool {
    if matches!(
        expression.kind,
        ExprKind::Reference {
            reference: marksheet_calc::formula::Reference::Structured(
                marksheet_calc::formula::StructuredReference::Column { .. }
            )
        }
    ) {
        expression.kind = ExprKind::Literal {
            value: Literal::Error(CellError::Reference),
        };
        return true;
    }
    match &mut expression.kind {
        ExprKind::Literal { .. } | ExprKind::Reference { .. } => false,
        ExprKind::Unary { operand, .. } => replace_structured_column_references(operand),
        ExprKind::Binary { left, right, .. } => {
            let left_replaced = replace_structured_column_references(left);
            replace_structured_column_references(right) || left_replaced
        }
        ExprKind::Call { call } => {
            let mut replaced = false;
            for argument in &mut call.arguments {
                replaced |= replace_structured_column_references(argument);
            }
            replaced
        }
    }
}

const fn coordinate_in_xlsx_grid(coordinate: Coordinate) -> bool {
    coordinate.column <= 16_384 && coordinate.row <= 1_048_576
}

fn parse_table(
    bytes: &[u8],
    part: &str,
    limits: ConversionLimits,
) -> Result<ImportedTable, ConvertError> {
    let prepared = prepare_consumed_part(bytes, part)?;
    let bytes = prepared.bytes.as_ref();
    validate_consumed_part_namespaces(bytes, part)?;
    let mut omitted_features = scan_table_unsupported(bytes, part)?;
    prepared.record(
        "table_extensions",
        "unknown_table_content",
        &mut omitted_features,
    );
    let mut reader = Reader::from_reader(bytes);
    let mut display_name = None;
    let mut range = None;
    let mut header_row_count = 1;
    let mut totals_row_count = 0;
    let mut headers = Vec::new();
    let mut calculated = BTreeMap::new();
    let mut current_header: Option<String> = None;
    let mut current_formula = String::new();
    let mut inside_calculated = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(element) | Event::Empty(element))
                if local_name(element.name().as_ref()) == b"table" =>
            {
                let name = attribute(&reader, &element, b"displayName", part)?
                    .or(attribute(&reader, &element, b"name", part)?)
                    .ok_or_else(|| invalid(part, "table name is missing"))?;
                if name.is_empty() || name.len() > limits.max_string_bytes {
                    return Err(invalid(part, "table name is empty or too long"));
                }
                display_name = Some(name);
                range = Some(
                    Range::parse(&required_attribute(&reader, &element, b"ref", part)?)
                        .map_err(|error| invalid(part, &error.to_string()))?,
                );
                header_row_count =
                    parse_u32_attribute(&reader, &element, b"headerRowCount", part)?.unwrap_or(1);
                totals_row_count =
                    parse_u32_attribute(&reader, &element, b"totalsRowCount", part)?.unwrap_or(0);
                if let Some(value) = attribute(&reader, &element, b"totalsRowShown", part)? {
                    parse_bool(&value, part)?;
                }
            }
            Ok(Event::Start(element)) if local_name(element.name().as_ref()) == b"tableColumn" => {
                let header = required_attribute(&reader, &element, b"name", part)?;
                if header.is_empty() || header.len() > limits.max_string_bytes {
                    return Err(invalid(part, "table header is empty or too long"));
                }
                // Normalized exactly like cell text, so a column name written
                // with a CR line break still matches its worksheet header cell.
                if header.contains('\r') {
                    omitted_features.insert("xlsx_text_line_endings".to_owned());
                }
                current_header = Some(normalize_cell_text(&header).into_owned());
                current_formula.clear();
            }
            Ok(Event::Empty(element)) if local_name(element.name().as_ref()) == b"tableColumn" => {
                let header = required_attribute(&reader, &element, b"name", part)?;
                if header.is_empty() || header.len() > limits.max_string_bytes {
                    return Err(invalid(part, "table header is empty or too long"));
                }
                if header.contains('\r') {
                    omitted_features.insert("xlsx_text_line_endings".to_owned());
                }
                headers.push(normalize_cell_text(&header).into_owned());
            }
            Ok(Event::Start(element))
                if local_name(element.name().as_ref()) == b"calculatedColumnFormula" =>
            {
                if current_header.is_none() {
                    return Err(invalid(
                        part,
                        "calculated formula is outside a table column",
                    ));
                }
                inside_calculated = true;
            }
            Ok(Event::Text(text)) if inside_calculated => {
                append_text(&mut current_formula, &text, part, limits)?;
            }
            Ok(Event::GeneralRef(reference)) if inside_calculated => {
                append_reference(&mut current_formula, &reference, part, limits)?;
            }
            Ok(Event::End(element))
                if local_name(element.name().as_ref()) == b"calculatedColumnFormula" =>
            {
                inside_calculated = false;
            }
            Ok(Event::End(element)) if local_name(element.name().as_ref()) == b"tableColumn" => {
                let header = current_header
                    .take()
                    .ok_or_else(|| invalid(part, "table column closes without opening"))?;
                if !current_formula.is_empty()
                    && calculated
                        .insert(header.clone(), current_formula.clone())
                        .is_some()
                {
                    return Err(invalid(part, "duplicate calculated table column"));
                }
                headers.push(header);
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => return Err(invalid(part, &format!("malformed table XML: {error}"))),
        }
    }
    let source_range = range.ok_or_else(|| invalid(part, "table range is missing"))?;
    check_excel_coordinate(source_range.start, part)?;
    check_excel_coordinate(source_range.end, part)?;
    let range = table_import_range(source_range, header_row_count, totals_row_count, part)?;
    let totals_range = table_totals_range(source_range, totals_row_count, part)?;
    if range
        .width()
        .map_err(|error| invalid(part, &error.to_string()))?
        != u64::try_from(headers.len()).unwrap_or(u64::MAX)
    {
        return Err(invalid(part, "table column count does not match its range"));
    }
    let unique: BTreeSet<_> = headers.iter().map(|header| header.to_lowercase()).collect();
    if unique.len() != headers.len() {
        return Err(invalid(part, "table headers are not unique ignoring case"));
    }
    Ok(ImportedTable {
        display_name: display_name.ok_or_else(|| invalid(part, "table name is missing"))?,
        source_range,
        range,
        header_row_count,
        totals_row_count,
        totals_range,
        headers,
        calculated,
        omitted_features,
    })
}

fn table_totals_range(
    source_range: Range,
    totals_row_count: u32,
    part: &str,
) -> Result<Option<Range>, ConvertError> {
    if totals_row_count == 0 {
        return Ok(None);
    }
    let start_row = source_range
        .end
        .row
        .checked_sub(u64::from(totals_row_count) - 1)
        .ok_or_else(|| invalid(part, "table totals row count underflows its range"))?;
    let start = Coordinate::new(source_range.start.column, start_row)
        .map_err(|error| invalid(part, &error.to_string()))?;
    Ok(Some(Range::new(start, source_range.end)))
}

fn table_totals_excluded_range(
    source_range: Range,
    totals_row_count: u32,
    part: &str,
) -> Result<Option<Range>, ConvertError> {
    let totals_row_count = u64::from(totals_row_count);
    let height = source_range
        .height()
        .map_err(|error| invalid(part, &error.to_string()))?;
    if totals_row_count >= height {
        return Ok(None);
    }
    let end = Coordinate::new(
        source_range.end.column,
        source_range
            .end
            .row
            .checked_sub(totals_row_count)
            .ok_or_else(|| invalid(part, "table totals row count underflows its range"))?,
    )
    .map_err(|error| invalid(part, &error.to_string()))?;
    Ok(Some(Range::new(source_range.start, end)))
}

fn table_import_range(
    source_range: Range,
    header_row_count: u32,
    totals_row_count: u32,
    part: &str,
) -> Result<Range, ConvertError> {
    let header_row_count = u64::from(header_row_count);
    let totals_row_count = u64::from(totals_row_count);
    let height = source_range
        .height()
        .map_err(|error| invalid(part, &error.to_string()))?;
    let reserved_rows = header_row_count
        .checked_add(totals_row_count)
        .ok_or_else(|| invalid(part, "table row configuration overflows"))?;
    if reserved_rows > height {
        return Err(invalid(
            part,
            "table header and totals row counts exceed the table range",
        ));
    }
    // A noncanonical header configuration is degraded to ordinary cells by
    // the caller, so it does not need a fabricated destination table range.
    if header_row_count != 1 {
        return Ok(source_range);
    }
    let end = Coordinate::new(
        source_range.end.column,
        source_range
            .end
            .row
            .checked_sub(totals_row_count)
            .ok_or_else(|| invalid(part, "table totals row count underflows its range"))?,
    )
    .map_err(|error| invalid(part, &error.to_string()))?;
    Ok(Range::new(source_range.start, end))
}

fn scan_table_unsupported(bytes: &[u8], part: &str) -> Result<BTreeSet<String>, ConvertError> {
    let mut reader = Reader::from_reader(bytes);
    let mut unsupported = BTreeSet::new();
    let mut table_range = None;
    let mut expected_filter_range = None;
    loop {
        match reader.read_event() {
            Ok(Event::Start(element) | Event::Empty(element)) => {
                let qualified_name = element.name();
                let name = local_name(qualified_name.as_ref());
                let allowed_attributes: &[&[u8]] = match name {
                    b"table" => &[
                        b"id",
                        b"name",
                        b"displayName",
                        b"ref",
                        b"headerRowCount",
                        b"totalsRowCount",
                        b"totalsRowShown",
                    ],
                    b"autoFilter" => &[b"ref"],
                    b"tableColumns" => &[b"count"],
                    b"tableColumn" => &[b"id", b"name", b"totalsRowFunction", b"totalsRowLabel"],
                    _ => &[],
                };
                match name {
                    b"filterColumn" | b"filters" | b"filter" | b"sortState" | b"sortCondition" => {
                        unsupported.insert("table_filters_and_sorting".to_owned());
                    }
                    b"totalsRowFormula" | b"totalsRowLabel" => {
                        unsupported.insert("table_totals".to_owned());
                    }
                    b"tableStyleInfo" => {
                        unsupported.insert("table_style".to_owned());
                    }
                    b"extLst" | b"ext" => {
                        unsupported.insert("table_extensions".to_owned());
                    }
                    b"table"
                    | b"autoFilter"
                    | b"tableColumns"
                    | b"tableColumn"
                    | b"calculatedColumnFormula" => {}
                    _ => {
                        unsupported.insert("unknown_table_content".to_owned());
                    }
                }
                if name == b"table" {
                    table_range = attribute(&reader, &element, b"ref", part)?
                        .map(|value| {
                            Range::parse(&value).map_err(|error| invalid(part, &error.to_string()))
                        })
                        .transpose()?;
                    let header_row_count =
                        parse_u32_attribute(&reader, &element, b"headerRowCount", part)?
                            .unwrap_or(1);
                    let totals_row_count =
                        parse_u32_attribute(&reader, &element, b"totalsRowCount", part)?
                            .unwrap_or(0);
                    if let Some(value) = attribute(&reader, &element, b"totalsRowShown", part)? {
                        parse_bool(&value, part)?;
                    }
                    expected_filter_range = table_range
                        .map(|range| table_totals_excluded_range(range, totals_row_count, part))
                        .transpose()?
                        .flatten();
                    if totals_row_count > 0 {
                        unsupported.insert("table_totals".to_owned());
                    }
                    if header_row_count != 1 {
                        unsupported.insert("table_header_configuration".to_owned());
                    }
                }
                if name == b"autoFilter" {
                    let filter_range = attribute(&reader, &element, b"ref", part)?
                        .map(|value| {
                            Range::parse(&value).map_err(|error| invalid(part, &error.to_string()))
                        })
                        .transpose()?;
                    if filter_range.is_none()
                        || (filter_range != table_range && filter_range != expected_filter_range)
                    {
                        unsupported.insert("table_filter_range".to_owned());
                    }
                }
                if name == b"tableColumn"
                    && element_has_any_named_attribute(
                        &element,
                        &[b"totalsRowFunction", b"totalsRowLabel"],
                        part,
                    )?
                {
                    unsupported.insert("table_totals".to_owned());
                }
                if element_has_unsupported_attributes(&element, allowed_attributes, part)? {
                    unsupported.insert("unsupported_table_attributes".to_owned());
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => {
                return Err(invalid(
                    part,
                    &format!("malformed table XML during feature inventory: {error}"),
                ));
            }
        }
    }
    Ok(unsupported)
}

fn element_has_any_named_attribute(
    element: &quick_xml::events::BytesStart<'_>,
    names: &[&[u8]],
    part: &str,
) -> Result<bool, ConvertError> {
    for candidate in element.attributes() {
        let candidate = candidate
            .map_err(|error| invalid(part, &format!("malformed XML attribute: {error}")))?;
        let local = local_name(candidate.key.as_ref());
        if names.contains(&local) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Defined names that survived the import, plus the ones that could not be
/// represented. Omitted names are keyed by the identifier a portable formula
/// body would have to spell to reach them, so formula rewriting can find the
/// references that are now unresolved.
#[derive(Debug, Default)]
struct ImportedNames {
    names: Vec<Name>,
    omitted: BTreeSet<NameId>,
}

/// Identifier assignments for XLSX local names. A representable target is
/// emitted under this promoted workbook ID; an unsupported target keeps the ID
/// only long enough for the formula parser and omission pass to find callers.
#[derive(Debug)]
struct LocalNameIdentifiers {
    by_sheet: Vec<BTreeMap<String, NameId>>,
    qualified: BTreeMap<(String, String), NameId>,
}

/// True for the `_xlnm.` built-ins (print areas, print titles, filter
/// databases) that Marksheet never represents as workbook names.
fn is_builtin_defined_name(name: &str) -> bool {
    name.to_ascii_lowercase().starts_with("_xlnm.")
}

/// Chooses the Marksheet identifier for every workbook-scoped XLSX name, keyed
/// by the case-folded spelling a formula body uses to reach it. Local names are
/// assigned only after these IDs are reserved.
///
/// Identifiers are claimed in workbook order, and also for names whose target
/// later turns out to be unsupported, so an omitted name still owns the
/// spelling its callers were translated to. Built-ins are skipped, and so is
/// the second half of a case-insensitive duplicate — `import_names` rejects
/// that package outright, so no identifier is owed to it.
fn assign_name_identifiers(
    names: &[DefinedName],
) -> Result<BTreeMap<String, NameId>, ConvertError> {
    let mut used = BTreeSet::new();
    let mut assigned = BTreeMap::new();
    for source in names {
        if source.local_sheet.is_some() || is_builtin_defined_name(&source.name) {
            continue;
        }
        let folded = source.name.to_lowercase();
        if assigned.contains_key(&folded) {
            continue;
        }
        let mut id = unique_identifier::<NameId>(&source.name, "xlsx_name", &mut used)?;
        if marksheet_model::resembles_cell_address(id.as_str()) {
            // Marksheet reserves address-like identifiers, so the name is
            // renamed rather than allowed through to a workbook that could not
            // be serialized. The rename happens at assignment time because
            // formula bodies are translated against this spelling before the
            // name itself is imported; `import_names` reports the rename when
            // the assigned identifier differs from the source spelling.
            id = unique_identifier::<NameId>(
                &format!("{}_name", source.name),
                "xlsx_name",
                &mut used,
            )?;
        }
        assigned.insert(folded, id);
    }
    Ok(assigned)
}

fn assign_local_name_identifiers(
    names: &[DefinedName],
    sheets: &[WorkbookSheet],
    global_names: &BTreeMap<String, NameId>,
    workbook_part: &str,
) -> Result<LocalNameIdentifiers, ConvertError> {
    let mut used: BTreeSet<_> = global_names
        .values()
        .map(|id| id.as_str().to_owned())
        .collect();
    let mut by_sheet = vec![BTreeMap::new(); sheets.len()];
    let mut qualified = BTreeMap::new();
    for source in names {
        let Some(sheet_index) = source.local_sheet else {
            continue;
        };
        let Some(sheet) = sheets.get(sheet_index) else {
            return Err(invalid(
                workbook_part,
                "definedName localSheetId does not identify a workbook sheet",
            ));
        };
        let folded = source.name.to_lowercase();
        if by_sheet[sheet_index].contains_key(&folded) {
            return Err(invalid(
                workbook_part,
                "duplicate case-insensitive defined name in one sheet scope",
            ));
        }
        let id = unique_identifier::<NameId>(
            &format!("xlsx_local_{}_{}", sheet_index + 1, source.name),
            "xlsx_local_name",
            &mut used,
        )?;
        by_sheet[sheet_index].insert(folded.clone(), id.clone());
        qualified.insert((sheet.label.to_lowercase(), folded), id.clone());
    }
    Ok(LocalNameIdentifiers {
        by_sheet,
        qualified,
    })
}

/// Collects identifier-like formula tokens conservatively. The set is used
/// only to keep a later generated local-ID rename from capturing source that
/// was previously unresolved, so false positives merely choose a longer ID.
fn formula_identifier_spellings(sheets: &[Sheet]) -> BTreeSet<String> {
    let mut spellings = BTreeSet::new();
    for sheet in sheets {
        for item in &sheet.items {
            match item {
                SheetItem::Block(block) => {
                    collect_block_formula_identifiers(block, &mut spellings);
                }
                SheetItem::Table(table) => {
                    collect_block_formula_identifiers(&table.block, &mut spellings);
                }
                SheetItem::Fill(fill) => {
                    collect_formula_identifiers(fill.formula.as_str(), &mut spellings);
                }
                _ => {}
            }
        }
    }
    spellings
}

fn collect_block_formula_identifiers(block: &Block, spellings: &mut BTreeSet<String>) {
    for row in &block.cells {
        for cell in row {
            if let Value::Formula(formula) = &cell.value {
                collect_formula_identifiers(formula.as_str(), spellings);
            }
        }
    }
}

fn collect_formula_identifiers(formula: &str, spellings: &mut BTreeSet<String>) {
    let bytes = formula.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index].is_ascii_alphabetic() || bytes[index] == b'_' {
            let start = index;
            index += 1;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
            {
                index += 1;
            }
            spellings.insert(formula[start..index].to_ascii_lowercase());
        } else {
            index += 1;
        }
    }
}

/// Workbook names are assigned before the streaming worksheet pass, while
/// table IDs are learned from worksheet relationships. If a global defined
/// name's assigned Marksheet ID collides with a retained table ID, retain both
/// by renaming only the destination name after tables are known. The source
/// XLSX namespace remains validated separately in `import_names`.
///
/// The replacement allocator reserves every identifier-like token already in
/// a translated formula. Otherwise, a previously unresolved Excel token could
/// become a reference merely because this delayed repair happened to choose
/// its spelling.
fn disambiguate_global_name_ids(
    global_names: &mut BTreeMap<String, NameId>,
    local_names: &LocalNameIdentifiers,
    table_ids: &BTreeSet<String>,
    sheets: &mut [Sheet],
    workbook_part: &str,
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    if !global_names
        .values()
        .any(|id| table_ids.contains(id.as_str()))
    {
        return Ok(());
    }
    let formula_name_spellings = formula_identifier_spellings(sheets);
    let mut used: BTreeSet<_> = global_names
        .values()
        .map(|name| name.as_str().to_owned())
        .chain(table_ids.iter().cloned())
        .chain(formula_name_spellings)
        .chain(
            local_names
                .by_sheet
                .iter()
                .flat_map(|names| names.values())
                .map(|name| name.as_str().to_owned()),
        )
        .collect();
    let mut renamed = BTreeMap::<NameId, NameId>::new();
    for id in global_names.values_mut() {
        if !table_ids.contains(id.as_str()) {
            continue;
        }
        let replacement =
            unique_identifier::<NameId>(&format!("{}_name", id.as_str()), "xlsx_name", &mut used)?;
        renamed.insert(id.clone(), replacement.clone());
        *id = replacement;
    }
    let rewrites: Vec<_> = renamed
        .into_iter()
        .map(|(from, to)| FormulaRewrite::RenameName { from, to })
        .collect();
    rewrite_sheet_name_ids(sheets, &rewrites, workbook_part, limits)
}

/// Local IDs are assigned before worksheet tables are known because formulas
/// need them during the streaming sheet pass. If a later table happens to
/// claim the same normalized ID, rename only that generated local ID and every
/// typed formula reference to it. A valid package must not fail because of a
/// collision the importer itself invented.
fn disambiguate_local_name_ids(
    local_names: &mut LocalNameIdentifiers,
    global_names: &BTreeMap<String, NameId>,
    table_ids: &BTreeSet<String>,
    sheets: &mut [Sheet],
    workbook_part: &str,
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    let table_spellings = table_ids;
    if !local_names
        .by_sheet
        .iter()
        .flat_map(|names| names.values())
        .any(|id| table_spellings.contains(id.as_str()))
    {
        return Ok(());
    }
    let formula_name_spellings = formula_identifier_spellings(sheets);
    let mut used: BTreeSet<_> = global_names
        .values()
        .map(|name| name.as_str().to_owned())
        .chain(table_spellings.iter().cloned())
        .chain(formula_name_spellings)
        .chain(
            local_names
                .by_sheet
                .iter()
                .flat_map(|names| names.values())
                .map(|name| name.as_str().to_owned()),
        )
        .collect();
    let mut renamed = BTreeMap::<NameId, NameId>::new();
    for names in &mut local_names.by_sheet {
        for id in names.values_mut() {
            if !table_spellings.contains(id.as_str()) {
                continue;
            }
            let replacement = unique_identifier::<NameId>(
                &format!("{}_name", id.as_str()),
                "xlsx_local_name",
                &mut used,
            )?;
            renamed.insert(id.clone(), replacement.clone());
            *id = replacement;
        }
    }
    for id in local_names.qualified.values_mut() {
        if let Some(replacement) = renamed.get(id) {
            *id = replacement.clone();
        }
    }
    let rewrites: Vec<_> = renamed
        .into_iter()
        .map(|(from, to)| FormulaRewrite::RenameName { from, to })
        .collect();
    rewrite_sheet_name_ids(sheets, &rewrites, workbook_part, limits)
}

fn rewrite_sheet_name_ids(
    sheets: &mut [Sheet],
    rewrites: &[FormulaRewrite],
    workbook_part: &str,
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    for sheet in sheets {
        for item in &mut sheet.items {
            match item {
                SheetItem::Block(block) => {
                    rewrite_block_name_ids(block, rewrites, workbook_part, limits)?;
                }
                SheetItem::Table(table) => {
                    rewrite_block_name_ids(&mut table.block, rewrites, workbook_part, limits)?;
                }
                SheetItem::Fill(fill) => {
                    rewrite_imported_formula_ids(
                        &mut fill.formula,
                        rewrites,
                        workbook_part,
                        limits,
                    )?;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn rewrite_block_name_ids(
    block: &mut Block,
    rewrites: &[FormulaRewrite],
    workbook_part: &str,
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    for row in &mut block.cells {
        for cell in row {
            if let Value::Formula(formula) = &mut cell.value {
                rewrite_imported_formula_ids(formula, rewrites, workbook_part, limits)?;
            }
        }
    }
    Ok(())
}

fn rewrite_imported_formula_ids(
    formula: &mut FormulaSource,
    rewrites: &[FormulaRewrite],
    workbook_part: &str,
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    let rewritten = rewrite_formula(formula, rewrites).map_err(|error| {
        ConvertError::new(
            ConvertErrorCode::Internal,
            format!("defined-name ID could not be rewritten safely: {error}"),
        )
        .at(xlsx_location(workbook_part, None))
    })?;
    if rewritten.source.as_str().len() > limits.max_string_bytes {
        return Err(resource(
            workbook_part,
            "defined-name ID disambiguation exceeds the formula string limit",
        ));
    }
    *formula = rewritten.source;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn import_names(
    names: &[DefinedName],
    name_ids: &BTreeMap<String, NameId>,
    local_name_ids: &LocalNameIdentifiers,
    source_sheets: &[WorkbookSheet],
    sheet_ids: &[SheetId],
    raw_table_display_names: &BTreeSet<String>,
    tables: &BTreeMap<String, TableId>,
    table_headers: &BTreeMap<TableId, TableHeaderIndex>,
    skipped_sheets: &BTreeSet<SheetId>,
    workbook_part: &str,
    report: &mut ConversionReport,
) -> Result<ImportedNames, ConvertError> {
    let table_ids: BTreeSet<_> = tables.values().map(|id| id.as_str().to_owned()).collect();
    let mut source_names = BTreeSet::new();
    let mut result = ImportedNames::default();
    for source in names {
        let folded = source.name.to_lowercase();
        let location_reference = source.local_sheet.map_or_else(
            || source.name.clone(),
            |sheet_index| format!("{}!{}", source_sheets[sheet_index].label, source.name),
        );
        if raw_table_display_names.contains(&folded) {
            return Err(invalid(
                workbook_part,
                "defined names and table display names share a case-insensitive namespace",
            ));
        }
        if is_builtin_defined_name(&source.name) {
            let scope = if source.local_sheet.is_some() {
                "sheet-scoped"
            } else {
                "global"
            };
            report.omit(
                ConversionEvent::new(
                    ConversionFeature::Name,
                    format!("{scope} built-in XLSX defined name is not represented in Marksheet"),
                )
                .at(xlsx_location(workbook_part, Some(&location_reference))),
            );
            if let Some(sheet_index) = source.local_sheet {
                result.omitted.insert(
                    local_name_ids.by_sheet[sheet_index]
                        .get(&folded)
                        .cloned()
                        .ok_or_else(|| {
                            ConvertError::new(
                                ConvertErrorCode::Internal,
                                "sheet-scoped defined name was not assigned an identifier",
                            )
                        })?,
                );
            }
            continue;
        }
        if source.local_sheet.is_none() && !source_names.insert(folded.clone()) {
            return Err(invalid(
                workbook_part,
                "duplicate case-insensitive defined name",
            ));
        }
        // The identifier is claimed even when the target turns out to be
        // unsupported, so a later name cannot silently occupy the spelling an
        // existing formula body uses for the omitted one.
        let id = source
            .local_sheet
            .map_or_else(
                || name_ids.get(&folded).cloned(),
                |sheet_index| local_name_ids.by_sheet[sheet_index].get(&folded).cloned(),
            )
            .ok_or_else(|| {
                ConvertError::new(
                    ConvertErrorCode::Internal,
                    format!(
                        "defined name {:?} was not assigned an identifier",
                        source.name
                    ),
                )
            })?;
        // A collision between the identifier namespaces is a property of the
        // package, not of one name's target, so it stays fatal and is checked
        // before the target is resolved: an omitted name still claims its
        // identifier, and every formula body that reached it has already been
        // rewritten to spell that identifier.
        if table_ids.contains(id.as_str()) {
            return Err(invalid(
                workbook_part,
                "defined name and table IDs collide after identifier normalization",
            ));
        }
        let target = match resolve_name_target(
            source,
            source_sheets,
            sheet_ids,
            tables,
            table_headers,
            skipped_sheets,
        ) {
            Ok(target) => target,
            Err(reason) => {
                report.omit(
                    ConversionEvent::new(
                        ConversionFeature::Name,
                        format!("defined name {:?} was not imported: {reason}", source.name),
                    )
                    .at(xlsx_location(workbook_part, Some(&location_reference))),
                );
                // Keyed by the assigned identifier, not the XLSX spelling:
                // that is what a translated formula body now says.
                result.omitted.insert(id);
                continue;
            }
        };
        if let Some(sheet_index) = source.local_sheet {
            report.approximate(
                ConversionEvent::new(
                    ConversionFeature::Name,
                    format!(
                        "sheet-scoped defined name {:?} on sheet {:?} was promoted to workbook-scoped Marksheet ID {id}",
                        source.name, source_sheets[sheet_index].label
                    ),
                )
                .at(xlsx_location(workbook_part, Some(&location_reference))),
            );
        } else if id.as_str() == source.name {
            report.exact_event(
                ConversionEvent::new(ConversionFeature::Name, "defined name target was imported")
                    .at(xlsx_location(workbook_part, Some(&location_reference))),
            );
        } else {
            report.approximate(
                ConversionEvent::new(
                    ConversionFeature::Name,
                    format!(
                        "defined name {:?} was assigned Marksheet ID {id}",
                        source.name
                    ),
                )
                .at(xlsx_location(workbook_part, Some(&location_reference))),
            );
        }
        result.names.push(Name {
            id,
            target,
            origin: None,
        });
    }
    Ok(result)
}

/// Resolves one defined-name target, or explains why Marksheet cannot express
/// it. Unsupported shapes are a property of the individual name, so the caller
/// omits that name and keeps importing the rest of the package.
fn resolve_name_target(
    source: &DefinedName,
    source_sheets: &[WorkbookSheet],
    sheet_ids: &[SheetId],
    tables: &BTreeMap<String, TableId>,
    table_headers: &BTreeMap<TableId, TableHeaderIndex>,
    skipped_sheets: &BTreeSet<SheetId>,
) -> Result<NameTarget, String> {
    // Decode a complete typed table-column target before broad textual
    // heuristics: a literal `#REF!` or `!` is valid header data once the
    // selector codec has classified it, not a deleted-reference/sheet marker.
    if let Some((table, header)) = parse_structured_name(&source.expression) {
        return resolve_table_column_name_target(&table, &header, tables, table_headers);
    }
    // A name left pointing at a deleted sheet or range keeps its `#REF!`
    // target in the file. Excel preserves such names, so a stale one is
    // ordinary workbook state rather than a malformed package.
    if source.expression.contains("#REF!") {
        return Err("it targets a deleted reference (#REF!)".to_owned());
    }
    if let Some((sheet, area)) = split_sheet_reference(&source.expression) {
        let sheet_index = source_sheets
            .iter()
            .position(|candidate| candidate.label.eq_ignore_ascii_case(&sheet))
            .ok_or_else(|| format!("it refers to unknown sheet {sheet:?}"))?;
        // The sheet this name points at may have been omitted as a
        // non-worksheet, in which case the name has nothing left to target.
        if skipped_sheets.contains(&sheet_ids[sheet_index]) {
            return Err(format!("it targets omitted sheet {sheet:?}"));
        }
        // An explicitly qualified global name is still relative to the
        // caller when either A1 axis lacks `$`. A Marksheet name target is
        // fixed, so the scope does not make a relative or mixed A1 target
        // safe to promote: only a fully absolute target preserves Excel's
        // meaning for both local and global names.
        let area = parse_xlsx_fully_absolute_area(&area)
            .ok_or_else(|| "it is not a fully absolute finite A1 target".to_owned())?;
        if !area.within_xlsx_grid() {
            return Err("its target exceeds the XLSX grid".to_owned());
        }
        Ok(area.name_target(sheet_ids[sheet_index].clone()))
    } else if let Some(sheet_index) = source.local_sheet {
        // Excel permits a local name's target to omit its owning sheet. Once
        // promoted, make that implicit scope explicit in the Marksheet target.
        if let Some(area) = parse_xlsx_fully_absolute_area(&source.expression) {
            if skipped_sheets.contains(&sheet_ids[sheet_index]) {
                return Err(format!(
                    "it targets omitted sheet {:?}",
                    source_sheets[sheet_index].label
                ));
            }
            if !area.within_xlsx_grid() {
                return Err("its target exceeds the XLSX grid".to_owned());
            }
            return Ok(area.name_target(sheet_ids[sheet_index].clone()));
        }
        if parse_xlsx_absolute_range(&source.expression).is_some() {
            return Err("its local A1 target is not fully absolute".to_owned());
        }
        Err("it is not a supported cell, range, or table column".to_owned())
    } else {
        Err("it is not a supported cell, range, or table column".to_owned())
    }
}

fn resolve_table_column_name_target(
    table: &str,
    header: &str,
    tables: &BTreeMap<String, TableId>,
    table_headers: &BTreeMap<TableId, TableHeaderIndex>,
) -> Result<NameTarget, String> {
    let table_id = tables
        .get(&table.to_lowercase())
        .ok_or_else(|| format!("it refers to unknown table {table}"))?;
    let canonical_header = table_headers
        .get(table_id)
        .and_then(|headers| canonical_table_header(headers, header))
        .ok_or_else(|| format!("it refers to missing header {header:?} on table {table}"))?;
    Ok(NameTarget::TableColumn {
        table: table_id.clone(),
        header: canonical_header,
    })
}

/// Excel resolves table headers case-insensitively. Retain the declaration's
/// canonical spelling for Marksheet, but refuse a folded lookup if a malformed
/// table inventory would make it ambiguous.
fn canonical_table_header(headers: &TableHeaderIndex, requested: &str) -> Option<String> {
    if let Some(exact) = headers.exact.get(requested) {
        return Some(exact.clone());
    }
    headers.folded.get(&requested.to_lowercase())?.clone()
}

/// A defined-name area together with the kind its A1 spelling declared.
///
/// `$A$1` and `$A$1:$A$1` cover the same coordinate but are not the same kind
/// in Marksheet (SPEC §13.4): only the second is a range, and only a range
/// yields `#VALUE!` in scalar position. Retaining the colon here is what lets
/// a Marksheet range name survive its own export.
#[derive(Clone, Copy)]
struct AbsoluteNameArea {
    range: Range,
    /// The reference was spelled with `:`, so the target is a range even when
    /// both endpoints name one cell.
    range_syntax: bool,
}

impl AbsoluteNameArea {
    fn within_xlsx_grid(self) -> bool {
        coordinate_in_xlsx_grid(self.range.start) && coordinate_in_xlsx_grid(self.range.end)
    }

    fn name_target(self, sheet: SheetId) -> NameTarget {
        if self.range_syntax {
            NameTarget::Range(SheetRange {
                sheet,
                range: self.range,
            })
        } else {
            NameTarget::Cell(SheetCoordinate {
                sheet,
                coordinate: self.range.start,
            })
        }
    }
}

/// A relative or mixed reference in an Excel defined-name target is resolved
/// from the caller's position. Marksheet name targets are fixed, so only a
/// fully absolute finite A1 shape can be promoted without changing meaning.
fn parse_xlsx_fully_absolute_area(reference: &str) -> Option<AbsoluteNameArea> {
    let (start, end, range_syntax) = match reference.split_once(':') {
        Some((start, end)) if !end.contains(':') => (start, end, true),
        Some(_) => return None,
        None => (reference, reference, false),
    };
    Some(AbsoluteNameArea {
        range: Range::new(
            parse_xlsx_fully_absolute_coordinate(start)?,
            parse_xlsx_fully_absolute_coordinate(end)?,
        ),
        range_syntax,
    })
}

fn parse_xlsx_fully_absolute_coordinate(reference: &str) -> Option<Coordinate> {
    let reference = reference.strip_prefix('$')?;
    let column_bytes = reference
        .bytes()
        .take_while(u8::is_ascii_alphabetic)
        .count();
    if column_bytes == 0 {
        return None;
    }
    let (column, row) = reference.split_at(column_bytes);
    let row = row.strip_prefix('$')?;
    if row.is_empty() || !row.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Coordinate::parse(&format!("{column}{row}")).ok()
}

/// What one table calculated column already claimed in the report before
/// defined names resolved.
///
/// Defined-name targets resolve only after every sheet has been read, so a
/// fill that turns out to reach an omitted name has to reopen the exact `@fill`
/// outcome recorded at its source `xl/tables` part, and the per-cell
/// translation outcomes of the body cells the fill absorbed — those cells hold
/// the formula this pass is about to destroy.
#[derive(Clone, Debug)]
struct FillOutcome {
    location: ConversionLocation,
    sheet: SheetId,
    body: Range,
}

impl FillOutcome {
    /// True for every body location the fill takes over, including scalar
    /// coercion and formula-snapshot evidence from its first import pass.
    fn covers(&self, candidate: &ConversionLocation) -> bool {
        match candidate {
            ConversionLocation::Cell { sheet, cell } => {
                *sheet == self.sheet
                    && Coordinate::parse(cell)
                        .is_ok_and(|coordinate| self.body.contains(coordinate))
            }
            ConversionLocation::Range { sheet, range } => {
                *sheet == self.sheet
                    && Range::parse(range).is_ok_and(|range| {
                        self.body.contains(range.start) && self.body.contains(range.end)
                    })
            }
            other => *other == self.location,
        }
    }

    /// True only for the first-pass translation evidence that an omitted-name
    /// rewrite invalidates. A range-level replacement explaining an earlier
    /// array snapshot remains true after the fill is itself changed to
    /// `=#NAME?`, so that evidence must not be retracted with the fill.
    fn covers_translated_outcome(&self, candidate: &ConversionLocation) -> bool {
        match candidate {
            ConversionLocation::Cell { sheet, cell } => {
                *sheet == self.sheet
                    && Coordinate::parse(cell)
                        .is_ok_and(|coordinate| self.body.contains(coordinate))
            }
            other => *other == self.location,
        }
    }
}

type FillOutcomes = BTreeMap<(TableId, String), FillOutcome>;

/// The table context that makes a current-row structured reference resolvable.
///
/// Formula parsing deliberately accepts `[@Header]` without knowing where the
/// formula will live. XLSX import learns that placement only after worksheet
/// tables have been reduced, table IDs have been finalized, and calculated
/// columns have become fills.
#[derive(Clone, Copy)]
struct CurrentRowContext<'a> {
    table: &'a TableId,
    headers: &'a TableHeaderIndex,
}

#[derive(Clone, Copy, Default)]
struct StructuredReferenceNormalization {
    canonicalized: bool,
    replaced: bool,
}

impl StructuredReferenceNormalization {
    const fn changed(self) -> bool {
        self.canonicalized || self.replaced
    }

    fn merge(&mut self, other: Self) {
        self.canonicalized |= other.canonicalized;
        self.replaced |= other.replaced;
    }
}

/// Replaces structured selectors that would fail Marksheet validation after
/// XLSX import.
///
/// The worksheet pass can parse `[@Header]` before it knows whether its table
/// will survive header/totals normalization. At this late point the final
/// `SheetItem` topology is authoritative: a table block's first row is its
/// header, later rows are data, and a table-column fill evaluates in the
/// destination table's data rows. The XLSX importer currently emits only
/// table-column fills; an unexpected coordinate fill is conservatively
/// treated as contextless here rather than defining a new XLSX mapping for it.
#[derive(Default)]
struct CurrentRowNormalization {
    cells: BTreeMap<SheetId, BTreeSet<String>>,
    ranges: BTreeMap<SheetId, BTreeSet<String>>,
    tables: BTreeSet<TableId>,
    tables_on_sheet: BTreeMap<SheetId, BTreeSet<TableId>>,
    sheets: BTreeSet<SheetId>,
    sources: BTreeSet<String>,
    xlsx: BTreeMap<String, BTreeSet<Option<String>>>,
    /// Merged inclusive row intervals for calculated-column bodies, indexed
    /// by destination sheet and column. This keeps the one final retraction
    /// pass logarithmic even when a workbook has many changed formulas.
    fill_body_rows: BTreeMap<SheetId, BTreeMap<u64, BTreeMap<u64, u64>>>,
}

impl CurrentRowNormalization {
    fn record_translation(&mut self, location: ConversionLocation) {
        match location {
            ConversionLocation::Cell { sheet, cell } => {
                self.cells.entry(sheet).or_default().insert(cell);
            }
            ConversionLocation::Range { sheet, range } => {
                self.ranges.entry(sheet).or_default().insert(range);
            }
            ConversionLocation::Table {
                sheet: Some(sheet),
                table,
            } => {
                self.tables_on_sheet.entry(sheet).or_default().insert(table);
            }
            ConversionLocation::Table { sheet: None, table } => {
                self.tables.insert(table);
            }
            ConversionLocation::Sheet { sheet } => {
                self.sheets.insert(sheet);
            }
            ConversionLocation::Source { source } => {
                self.sources.insert(source);
            }
            ConversionLocation::Xlsx { part, reference } => {
                self.xlsx.entry(part).or_default().insert(reference);
            }
        }
    }

    fn record_fill_body(&mut self, outcome: &FillOutcome) {
        let body = outcome.body;
        debug_assert_eq!(body.start.column, body.end.column);
        let intervals = self
            .fill_body_rows
            .entry(outcome.sheet.clone())
            .or_default()
            .entry(body.start.column)
            .or_default();
        let mut start = body.start.row;
        let mut end = body.end.row;
        let mut overlapping = Vec::new();
        if let Some((&existing_start, &existing_end)) = intervals.range(..=start).next_back() {
            if existing_end >= start {
                overlapping.push((existing_start, existing_end));
                start = start.min(existing_start);
                end = end.max(existing_end);
            }
        }
        // The intervals are disjoint after each insertion, so only the
        // predecessor and entries reached by the growing end can overlap.
        for (&existing_start, &existing_end) in
            intervals.range((Excluded(body.start.row), Unbounded))
        {
            if existing_start > end {
                break;
            }
            overlapping.push((existing_start, existing_end));
            end = end.max(existing_end);
        }
        for (start, _) in overlapping {
            intervals.remove(&start);
        }
        intervals.insert(start, end);
    }

    fn covers_fill_body_cell(&self, sheet: &SheetId, cell: &str) -> bool {
        let Ok(coordinate) = Coordinate::parse(cell) else {
            return false;
        };
        self.fill_body_rows
            .get(sheet)
            .and_then(|columns| columns.get(&coordinate.column))
            .and_then(|intervals| intervals.range(..=coordinate.row).next_back())
            .is_some_and(|(_, end)| coordinate.row <= *end)
    }

    fn covers(&self, candidate: &ConversionLocation) -> bool {
        match candidate {
            ConversionLocation::Cell { sheet, cell } => {
                self.cells
                    .get(sheet)
                    .is_some_and(|cells| cells.contains(cell))
                    || self.covers_fill_body_cell(sheet, cell)
            }
            ConversionLocation::Range { sheet, range } => self
                .ranges
                .get(sheet)
                .is_some_and(|ranges| ranges.contains(range)),
            ConversionLocation::Table {
                sheet: Some(sheet),
                table,
            } => self
                .tables_on_sheet
                .get(sheet)
                .is_some_and(|tables| tables.contains(table)),
            ConversionLocation::Table { sheet: None, table } => self.tables.contains(table),
            ConversionLocation::Sheet { sheet } => self.sheets.contains(sheet),
            ConversionLocation::Source { source } => self.sources.contains(source),
            ConversionLocation::Xlsx { part, reference } => self
                .xlsx
                .get(part)
                .is_some_and(|references| references.contains(reference)),
        }
    }

    fn apply(self, report: &mut ConversionReport) {
        // A formula can be changed at up to the configured formula limit.
        // Retract the stale exact claims in one indexed report pass, keeping
        // formula-mode approximations at the same locations intact.
        report.retract_exact(ConversionFeature::Formula, |candidate| {
            self.covers(candidate)
        });

        for (sheet, cells) in self.cells {
            for cell in cells {
                record_current_row_formula_translation(
                    report,
                    ConversionLocation::Cell {
                        sheet: sheet.clone(),
                        cell,
                    },
                );
            }
        }
        for (sheet, ranges) in self.ranges {
            for range in ranges {
                record_current_row_formula_translation(
                    report,
                    ConversionLocation::Range {
                        sheet: sheet.clone(),
                        range,
                    },
                );
            }
        }
        for table in self.tables {
            record_current_row_formula_translation(report, ConversionLocation::table(table));
        }
        for (sheet, tables) in self.tables_on_sheet {
            for table in tables {
                record_current_row_formula_translation(
                    report,
                    ConversionLocation::table_on_sheet(sheet.clone(), table),
                );
            }
        }
        for sheet in self.sheets {
            record_current_row_formula_translation(report, ConversionLocation::Sheet { sheet });
        }
        for source in self.sources {
            record_current_row_formula_translation(report, ConversionLocation::Source { source });
        }
        for (part, references) in self.xlsx {
            for reference in references {
                record_current_row_formula_translation(
                    report,
                    ConversionLocation::Xlsx {
                        part: part.clone(),
                        reference,
                    },
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn normalize_current_row_formula_contexts(
    sheets: &mut [Sheet],
    table_headers: &BTreeMap<TableId, TableHeaderIndex>,
    fill_outcomes: &FillOutcomes,
    workbook_part: &str,
    limits: ConversionLimits,
    report: &mut ConversionReport,
) -> Result<(), ConvertError> {
    let mut normalization = CurrentRowNormalization::default();
    for sheet in sheets {
        let sheet_id = sheet.id.clone();
        for item in &mut sheet.items {
            match item {
                SheetItem::Block(block) => {
                    normalize_current_row_block(
                        block,
                        &sheet_id,
                        None,
                        table_headers,
                        workbook_part,
                        limits,
                        &mut normalization,
                    )?;
                }
                SheetItem::Table(table) => {
                    let table_id = table.id.clone();
                    let headers = table_headers.get(&table_id).ok_or_else(|| {
                        ConvertError::new(
                            ConvertErrorCode::Internal,
                            "retained XLSX table is missing its header inventory",
                        )
                    })?;
                    normalize_current_row_table(
                        table,
                        &sheet_id,
                        CurrentRowContext {
                            table: &table_id,
                            headers,
                        },
                        table_headers,
                        workbook_part,
                        limits,
                        &mut normalization,
                    )?;
                }
                SheetItem::Fill(fill) => {
                    let context = match &fill.target {
                        FillTarget::TableColumn { table, .. } => {
                            let headers = table_headers.get(table).ok_or_else(|| {
                                ConvertError::new(
                                    ConvertErrorCode::Internal,
                                    "retained XLSX fill table is missing its header inventory",
                                )
                            })?;
                            Some(CurrentRowContext { table, headers })
                        }
                        FillTarget::Range(_) => None,
                    };
                    let location = match &fill.target {
                        FillTarget::TableColumn { table, header } => fill_outcomes
                            .get(&(table.clone(), header.clone()))
                            .map_or_else(
                                || {
                                    ConversionLocation::table_on_sheet(
                                        sheet_id.clone(),
                                        table.clone(),
                                    )
                                },
                                |outcome| outcome.location.clone(),
                            ),
                        FillTarget::Range(range) => {
                            ConversionLocation::range(sheet_id.clone(), *range)
                        }
                    };
                    normalize_current_row_formula(
                        &mut fill.formula,
                        context,
                        table_headers,
                        workbook_part,
                        limits,
                    )
                    .map(|result| {
                        if result.replaced {
                            if let FillTarget::TableColumn { table, header } = &fill.target {
                                if let Some(outcome) =
                                    fill_outcomes.get(&(table.clone(), header.clone()))
                                {
                                    normalization.record_fill_body(outcome);
                                }
                            }
                            normalization.record_translation(location);
                        }
                    })?;
                }
                _ => {}
            }
        }
    }
    normalization.apply(report);
    Ok(())
}

fn normalize_current_row_table(
    table: &mut Table,
    sheet: &SheetId,
    context: CurrentRowContext<'_>,
    table_headers: &BTreeMap<TableId, TableHeaderIndex>,
    workbook_part: &str,
    limits: ConversionLimits,
    normalization: &mut CurrentRowNormalization,
) -> Result<(), ConvertError> {
    let anchor = table.block.anchor;
    for (row_offset, row) in table.block.cells.iter_mut().enumerate() {
        // A table header is deliberately not a current-row evaluation context.
        let row_context = (row_offset != 0).then_some(context);
        for (column_offset, cell) in row.iter_mut().enumerate() {
            let Value::Formula(formula) = &mut cell.value else {
                continue;
            };
            let result = normalize_current_row_formula(
                formula,
                row_context,
                table_headers,
                workbook_part,
                limits,
            )?;
            if !result.changed() {
                continue;
            }
            let coordinate = cell_offset(anchor, column_offset, row_offset)?;
            if result.replaced {
                normalization
                    .record_translation(ConversionLocation::cell(sheet.clone(), coordinate));
            }
        }
    }
    Ok(())
}

fn normalize_current_row_block(
    block: &mut Block,
    sheet: &SheetId,
    context: Option<CurrentRowContext<'_>>,
    table_headers: &BTreeMap<TableId, TableHeaderIndex>,
    workbook_part: &str,
    limits: ConversionLimits,
    normalization: &mut CurrentRowNormalization,
) -> Result<(), ConvertError> {
    let anchor = block.anchor;
    for (row_offset, row) in block.cells.iter_mut().enumerate() {
        for (column_offset, cell) in row.iter_mut().enumerate() {
            let Value::Formula(formula) = &mut cell.value else {
                continue;
            };
            let result = normalize_current_row_formula(
                formula,
                context,
                table_headers,
                workbook_part,
                limits,
            )?;
            if !result.changed() {
                continue;
            }
            let coordinate = cell_offset(anchor, column_offset, row_offset)?;
            if result.replaced {
                normalization
                    .record_translation(ConversionLocation::cell(sheet.clone(), coordinate));
            }
        }
    }
    Ok(())
}

/// Rewrites only invalid structured-reference nodes, keeping the enclosing
/// portable expression live so `IFERROR`, short-circuiting, and other formula
/// semantics remain.
fn normalize_current_row_formula(
    formula: &mut FormulaSource,
    context: Option<CurrentRowContext<'_>>,
    table_headers: &BTreeMap<TableId, TableHeaderIndex>,
    workbook_part: &str,
    limits: ConversionLimits,
) -> Result<StructuredReferenceNormalization, ConvertError> {
    let mut parsed = parse_portable_formula(formula.as_str(), limits).map_err(|error| {
        ConvertError::new(
            ConvertErrorCode::Internal,
            format!("imported portable formula could not be reparsed: {error}"),
        )
    })?;
    let result =
        replace_invalid_current_row_references(&mut parsed.expression, context, table_headers);
    if !result.changed() {
        return Ok(result);
    }
    let source = format_formula(&parsed).map_err(|error| {
        ConvertError::new(
            ConvertErrorCode::Internal,
            format!("current-row formula normalization could not be formatted: {error}"),
        )
    })?;
    if source.len() > limits.max_string_bytes {
        return Err(resource(
            workbook_part,
            "current-row formula normalization exceeds the formula string limit",
        ));
    }
    *formula = FormulaSource::new(source).map_err(|error| {
        ConvertError::new(
            ConvertErrorCode::Internal,
            format!("current-row formula normalization is not a model formula: {error}"),
        )
    })?;
    Ok(result)
}

fn replace_invalid_current_row_references(
    expression: &mut Expr,
    context: Option<CurrentRowContext<'_>>,
    table_headers: &BTreeMap<TableId, TableHeaderIndex>,
) -> StructuredReferenceNormalization {
    match &mut expression.kind {
        ExprKind::Literal { .. } => StructuredReferenceNormalization::default(),
        ExprKind::Reference { reference } => match reference {
            marksheet_calc::formula::Reference::Structured(
                marksheet_calc::formula::StructuredReference::Column { table, header },
            ) => {
                let Some(headers) = table_headers.get(table) else {
                    // A table dropped later in the omission pass has a
                    // different established #NAME? replacement policy.
                    return StructuredReferenceNormalization::default();
                };
                let Some(canonical) = canonical_table_header(headers, header) else {
                    expression.kind = ExprKind::Literal {
                        value: Literal::Error(CellError::Reference),
                    };
                    return StructuredReferenceNormalization {
                        canonicalized: false,
                        replaced: true,
                    };
                };
                // An escaped Excel header can be safely parsed as a portable
                // column before case-insensitive lookup. Do not canonicalize
                // it into a spelling that Marksheet reparses as a region or
                // current-row selector (for example `#data` -> `#Data`).
                if render_portable_selector(&ExcelStructuredSelector::Column(canonical.clone()))
                    .is_err()
                {
                    expression.kind = ExprKind::Literal {
                        value: Literal::Error(CellError::Reference),
                    };
                    return StructuredReferenceNormalization {
                        canonicalized: false,
                        replaced: true,
                    };
                }
                if header != &canonical {
                    *header = canonical;
                    return StructuredReferenceNormalization {
                        canonicalized: true,
                        replaced: false,
                    };
                }
                StructuredReferenceNormalization::default()
            }
            marksheet_calc::formula::Reference::Structured(
                marksheet_calc::formula::StructuredReference::CurrentRow { table, header },
            ) => {
                let Some(context) = context.filter(|context| {
                    table
                        .as_ref()
                        .is_none_or(|qualified| qualified == context.table)
                }) else {
                    expression.kind = ExprKind::Literal {
                        value: Literal::Error(CellError::Reference),
                    };
                    return StructuredReferenceNormalization {
                        canonicalized: false,
                        replaced: true,
                    };
                };
                let Some(canonical) = canonical_table_header(context.headers, header) else {
                    expression.kind = ExprKind::Literal {
                        value: Literal::Error(CellError::Reference),
                    };
                    return StructuredReferenceNormalization {
                        canonicalized: false,
                        replaced: true,
                    };
                };
                if header != &canonical {
                    *header = canonical;
                    return StructuredReferenceNormalization {
                        canonicalized: true,
                        replaced: false,
                    };
                }
                StructuredReferenceNormalization::default()
            }
            _ => StructuredReferenceNormalization::default(),
        },
        ExprKind::Unary { operand, .. } => {
            replace_invalid_current_row_references(operand, context, table_headers)
        }
        ExprKind::Binary { left, right, .. } => {
            let mut result = replace_invalid_current_row_references(left, context, table_headers);
            result.merge(replace_invalid_current_row_references(
                right,
                context,
                table_headers,
            ));
            result
        }
        ExprKind::Call { call } => {
            let mut result = StructuredReferenceNormalization::default();
            for argument in &mut call.arguments {
                result.merge(replace_invalid_current_row_references(
                    argument,
                    context,
                    table_headers,
                ));
            }
            result
        }
    }
}

/// Records a context-repair after the batch retraction has retained independent
/// formula-mode evidence (array/shared/data-table storage semantics).
fn record_current_row_formula_translation(
    report: &mut ConversionReport,
    location: ConversionLocation,
) {
    report.approximate(
        ConversionEvent::new(
            ConversionFeature::Formula,
            "structured reference could not retain its Excel table/header semantics and was translated to #REF!",
        )
        .formula(FormulaDisposition::Translated)
        .at(location),
    );
}

#[derive(Clone, Copy)]
enum OmittedFormulaReferences<'a> {
    Names(&'a BTreeSet<NameId>),
    Tables(&'a BTreeSet<TableId>),
}

impl OmittedFormulaReferences<'_> {
    fn reaches(self, source: &str, limits: ConversionLimits) -> bool {
        parse_portable_formula(source, limits).is_ok_and(|formula| match self {
            Self::Names(omitted) => {
                expression_references_omitted_name(&formula.expression, omitted)
            }
            Self::Tables(omitted) => {
                expression_references_omitted_table(&formula.expression, omitted)
            }
        })
    }

    fn event(self) -> ConversionEvent {
        let subject = match self {
            Self::Names(_) => "defined name",
            Self::Tables(_) => "table",
        };
        ConversionEvent::new(
            ConversionFeature::Formula,
            format!(
                "formula referencing an omitted {subject} was replaced with {}",
                CellError::Name.token()
            ),
        )
        .formula(FormulaDisposition::Replaced)
    }
}

/// Rewrites formulas that reach a defined name or table the importer omitted.
///
/// The portable evaluator resolves such a reference to `#NAME?`, and keeping
/// the unresolved spelling would make the workbook impossible to export back
/// to XLSX, so the importer substitutes the same typed error it already uses
/// for other unsupported formula content and reports every substitution.
///
/// Defined-name targets resolve only once every sheet has been read, so each
/// rewritten formula already carries the outcome the first pass recorded for
/// it — "translated to portable-a1@1", or an exact `@fill`. That claim is no
/// longer true of a formula this pass destroys, so it is retracted before the
/// replacement is recorded; otherwise the report would assert both.
fn replace_formulas_referencing_omissions(
    sheets: &mut [Sheet],
    omitted: OmittedFormulaReferences<'_>,
    fill_outcomes: &FillOutcomes,
    limits: ConversionLimits,
    report: &mut ConversionReport,
) -> Result<(), ConvertError> {
    let unresolved = FormulaSource::new(format!("={}", CellError::Name.token()))
        .map_err(|error| ConvertError::new(ConvertErrorCode::Internal, error.to_string()))?;
    for sheet in sheets {
        let sheet_id = sheet.id.clone();
        for item in &mut sheet.items {
            match item {
                SheetItem::Block(block) => {
                    replace_block_formulas(block, &sheet_id, omitted, limits, report)?;
                }
                SheetItem::Table(table) => {
                    replace_block_formulas(&mut table.block, &sheet_id, omitted, limits, report)?;
                }
                SheetItem::Fill(fill) => {
                    if !omitted.reaches(fill.formula.as_str(), limits) {
                        continue;
                    }
                    let location = match &fill.target {
                        FillTarget::Range(range) => {
                            ConversionLocation::range(sheet_id.clone(), *range)
                        }
                        FillTarget::TableColumn { table, header } => {
                            if let Some(recorded) =
                                fill_outcomes.get(&(table.clone(), header.clone()))
                            {
                                report.retract(ConversionFeature::Formula, |candidate| {
                                    recorded.covers_translated_outcome(candidate)
                                });
                                recorded.location.clone()
                            } else {
                                ConversionLocation::table_on_sheet(sheet_id.clone(), table.clone())
                            }
                        }
                    };
                    report.approximate(omitted.event().at(location));
                    fill.formula = unresolved.clone();
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn replace_block_formulas(
    block: &mut Block,
    sheet: &SheetId,
    omitted: OmittedFormulaReferences<'_>,
    limits: ConversionLimits,
    report: &mut ConversionReport,
) -> Result<(), ConvertError> {
    let anchor = block.anchor;
    for (row_offset, row) in block.cells.iter_mut().enumerate() {
        for (column_offset, cell) in row.iter_mut().enumerate() {
            let Value::Formula(formula) = &cell.value else {
                continue;
            };
            if !omitted.reaches(formula.as_str(), limits) {
                continue;
            }
            let coordinate = cell_offset(anchor, column_offset, row_offset)?;
            let location = ConversionLocation::cell(sheet.clone(), coordinate);
            // The first pass reported this body as translated; that outcome
            // does not survive the substitution below.
            report.retract(ConversionFeature::Formula, |candidate| {
                *candidate == location
            });
            report.approximate(omitted.event().at(location));
            cell.value = Value::Error(CellError::Name);
        }
    }
    Ok(())
}

/// Rewrites current-row references whose table context is removed by table
/// degradation or geometry normalization. Replacing only those AST nodes
/// preserves surrounding error handling and lazy branches.
#[derive(Clone, Copy)]
enum CurrentRowRewrite<'a> {
    Error(CellError),
    SameRowCells {
        first_column: u64,
        headers: &'a [String],
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CurrentRowRewriteReason {
    Totals,
    HeaderConfiguration,
    HeaderMismatch,
}

impl CurrentRowRewriteReason {
    const fn detail(self) -> &'static str {
        match self {
            Self::Totals => {
                "totals-row formula lost its table-row context; each affected reference was translated to #VALUE!"
            }
            Self::HeaderConfiguration => {
                "current-row formula was translated to ordinary A1 references because the source table header configuration cannot be represented"
            }
            Self::HeaderMismatch => {
                "current-row formula was translated to ordinary A1 references because the source table was imported as plain cells"
            }
        }
    }
}

/// Current-row rewrites happen while each worksheet table is resolved, before
/// the final workbook report can be completed. Collecting them across every
/// worksheet lets one indexed report pass retract their stale exact claims,
/// instead of rescanning the growing report once per changed formula or table.
#[derive(Default)]
struct CurrentRowFormulaRewrites {
    cells: BTreeMap<SheetId, BTreeMap<Coordinate, CurrentRowRewriteReason>>,
}

impl CurrentRowFormulaRewrites {
    fn record(&mut self, sheet: &SheetId, coordinate: Coordinate, reason: CurrentRowRewriteReason) {
        let previous = self
            .cells
            .entry(sheet.clone())
            .or_default()
            .insert(coordinate, reason);
        debug_assert!(previous.is_none_or(|previous| previous == reason));
    }

    fn covers(&self, candidate: &ConversionLocation) -> bool {
        matches!(candidate, ConversionLocation::Cell { sheet, cell }
            if Coordinate::parse(cell).is_ok_and(|coordinate| self
                .cells
                .get(sheet)
                .is_some_and(|cells| cells.contains_key(&coordinate))))
    }

    fn apply(self, report: &mut ConversionReport) {
        report.retract_exact(ConversionFeature::Formula, |candidate| {
            self.covers(candidate)
        });
        for (sheet, cells) in self.cells {
            for (coordinate, reason) in cells {
                report.approximate(
                    ConversionEvent::new(ConversionFeature::Formula, reason.detail())
                        .formula(FormulaDisposition::Translated)
                        .at(ConversionLocation::cell(sheet.clone(), coordinate)),
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn replace_current_row_formulas_in_range(
    cells: &mut BTreeMap<Coordinate, ImportedCell>,
    range: Range,
    sheet: &SheetId,
    limits: ConversionLimits,
    part: &str,
    context_table: &TableId,
    rewrite: CurrentRowRewrite<'_>,
    reason: CurrentRowRewriteReason,
    rewrites: &mut CurrentRowFormulaRewrites,
) -> Result<(), ConvertError> {
    for column in range.start.column..=range.end.column {
        let start = Coordinate::new(column, range.start.row)
            .map_err(|error| ConvertError::new(ConvertErrorCode::Internal, error.to_string()))?;
        let end = Coordinate::new(column, range.end.row)
            .map_err(|error| ConvertError::new(ConvertErrorCode::Internal, error.to_string()))?;
        for (coordinate, imported) in cells.range_mut(start..=end) {
            let Value::Formula(formula) = &imported.value else {
                continue;
            };
            let Ok(mut parsed) = parse_portable_formula(formula.as_str(), limits) else {
                continue;
            };
            if !replace_current_row_references(
                &mut parsed.expression,
                *coordinate,
                context_table,
                rewrite,
            ) {
                continue;
            }
            let rewritten = format_formula(&parsed).map_err(|error| {
                ConvertError::new(
                    ConvertErrorCode::Internal,
                    format!("current-row formula rewrite could not be formatted: {error}"),
                )
            })?;
            if rewritten.len() > limits.max_string_bytes {
                return Err(resource(
                    part,
                    "current-row formula rewrite exceeds the formula string limit",
                ));
            }
            let rewritten = FormulaSource::new(rewritten).map_err(|error| {
                ConvertError::new(
                    ConvertErrorCode::Internal,
                    format!("current-row formula rewrite is not a model formula: {error}"),
                )
            })?;
            imported.value = Value::Formula(rewritten);
            rewrites.record(sheet, *coordinate, reason);
        }
    }
    Ok(())
}

fn cell_offset(
    anchor: Coordinate,
    columns: usize,
    rows: usize,
) -> Result<Coordinate, ConvertError> {
    let internal = |message: String| ConvertError::new(ConvertErrorCode::Internal, message);
    let columns = u64::try_from(columns).map_err(|error| internal(error.to_string()))?;
    let rows = u64::try_from(rows).map_err(|error| internal(error.to_string()))?;
    anchor
        .offset(columns, rows)
        .map_err(|error| internal(error.to_string()))
}

fn expression_references_omitted_name(expression: &Expr, omitted: &BTreeSet<NameId>) -> bool {
    match &expression.kind {
        ExprKind::Literal { .. } => false,
        ExprKind::Reference { reference } => matches!(
            reference,
            marksheet_calc::formula::Reference::Name { name } if omitted.contains(name)
        ),
        ExprKind::Unary { operand, .. } => expression_references_omitted_name(operand, omitted),
        ExprKind::Binary { left, right, .. } => {
            expression_references_omitted_name(left, omitted)
                || expression_references_omitted_name(right, omitted)
        }
        ExprKind::Call { call } => call
            .arguments
            .iter()
            .any(|argument| expression_references_omitted_name(argument, omitted)),
    }
}

fn replace_current_row_references(
    expression: &mut Expr,
    formula_coordinate: Coordinate,
    context_table: &TableId,
    rewrite: CurrentRowRewrite<'_>,
) -> bool {
    let current_header = match &expression.kind {
        ExprKind::Reference {
            reference:
                marksheet_calc::formula::Reference::Structured(
                    marksheet_calc::formula::StructuredReference::CurrentRow { table, header },
                ),
        } if matches!(rewrite, CurrentRowRewrite::Error(_))
            || table.as_ref().is_none_or(|table| table == context_table) =>
        {
            Some(header.clone())
        }
        _ => None,
    };
    if let Some(header) = current_header {
        expression.kind = match rewrite {
            CurrentRowRewrite::Error(error) => ExprKind::Literal {
                value: Literal::Error(error),
            },
            CurrentRowRewrite::SameRowCells {
                first_column,
                headers,
            } => headers
                .iter()
                .position(|candidate| candidate == &header)
                .and_then(|offset| u64::try_from(offset).ok())
                .and_then(|offset| first_column.checked_add(offset))
                .map_or(
                    ExprKind::Literal {
                        value: Literal::Error(CellError::Name),
                    },
                    |column| ExprKind::Reference {
                        reference: marksheet_calc::formula::Reference::Cell {
                            sheet: None,
                            address: marksheet_calc::formula::A1Reference {
                                coordinate: Coordinate {
                                    column,
                                    row: formula_coordinate.row,
                                },
                                column_absolute: false,
                                row_absolute: false,
                            },
                        },
                    },
                ),
        };
        return true;
    }
    match &mut expression.kind {
        ExprKind::Literal { .. } | ExprKind::Reference { .. } => false,
        ExprKind::Unary { operand, .. } => {
            replace_current_row_references(operand, formula_coordinate, context_table, rewrite)
        }
        ExprKind::Binary { left, right, .. } => {
            let left_replaced =
                replace_current_row_references(left, formula_coordinate, context_table, rewrite);
            replace_current_row_references(right, formula_coordinate, context_table, rewrite)
                || left_replaced
        }
        ExprKind::Call { call } => {
            let mut replaced = false;
            for argument in &mut call.arguments {
                replaced |= replace_current_row_references(
                    argument,
                    formula_coordinate,
                    context_table,
                    rewrite,
                );
            }
            replaced
        }
    }
}

fn expression_references_omitted_table(expression: &Expr, omitted: &BTreeSet<TableId>) -> bool {
    match &expression.kind {
        ExprKind::Literal { .. } => false,
        ExprKind::Reference { reference } => match reference {
            marksheet_calc::formula::Reference::Structured(structured) => match structured {
                marksheet_calc::formula::StructuredReference::Column { table, .. }
                | marksheet_calc::formula::StructuredReference::Region { table, .. } => {
                    omitted.contains(table)
                }
                marksheet_calc::formula::StructuredReference::CurrentRow {
                    table: Some(table),
                    ..
                } => omitted.contains(table),
                marksheet_calc::formula::StructuredReference::CurrentRow {
                    table: None, ..
                } => false,
            },
            _ => false,
        },
        ExprKind::Unary { operand, .. } => expression_references_omitted_table(operand, omitted),
        ExprKind::Binary { left, right, .. } => {
            expression_references_omitted_table(left, omitted)
                || expression_references_omitted_table(right, omitted)
        }
        ExprKind::Call { call } => call
            .arguments
            .iter()
            .any(|argument| expression_references_omitted_table(argument, omitted)),
    }
}

fn reject_case_insensitive_duplicates<'a>(
    values: impl IntoIterator<Item = &'a str>,
    part: &str,
    kind: &str,
) -> Result<(), ConvertError> {
    let mut seen = BTreeSet::new();
    for value in values {
        if !seen.insert(value.to_lowercase()) {
            return Err(invalid(part, &format!("duplicate case-insensitive {kind}")));
        }
    }
    Ok(())
}

fn derive_sheet_ids(
    sheets: &[WorkbookSheet],
    workbook_part: &str,
    report: &mut ConversionReport,
) -> Vec<SheetId> {
    let mut used = BTreeSet::new();
    sheets
        .iter()
        .map(|sheet| {
            let id = unique_identifier::<SheetId>(&sheet.label, "sheet", &mut used)
                .expect("fallback sheet identifier is valid");
            if id.as_str() != sheet.label {
                report.approximate(
                    ConversionEvent::new(
                        ConversionFeature::Sheet,
                        format!("sheet label {:?} was assigned stable ID {id}", sheet.label),
                    )
                    .at(xlsx_location(workbook_part, Some(&sheet.label))),
                );
            }
            id
        })
        .collect()
}

trait TypedId: Sized {
    fn parse_id(value: &str) -> Result<Self, marksheet_model::IdentifierError>;
}
macro_rules! typed_id {
    ($type:ty) => {
        impl TypedId for $type {
            fn parse_id(value: &str) -> Result<Self, marksheet_model::IdentifierError> {
                Self::parse(value)
            }
        }
    };
}
typed_id!(SheetId);
typed_id!(TableId);
typed_id!(NameId);

fn unique_identifier<T: TypedId>(
    source: &str,
    fallback: &str,
    used: &mut BTreeSet<String>,
) -> Result<T, ConvertError> {
    let mut base = String::new();
    for character in source.chars().flat_map(char::to_lowercase) {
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
        fallback.clone_into(&mut base);
    }
    let mut candidate = base.clone();
    for suffix in 2_u64.. {
        if !used.contains(&candidate) {
            let id = T::parse_id(&candidate).map_err(|error| {
                ConvertError::new(ConvertErrorCode::Internal, error.to_string())
            })?;
            used.insert(candidate);
            return Ok(id);
        }
        candidate = format!("{base}_{suffix}");
    }
    unreachable!()
}

fn rectangular_cells(
    cells: &BTreeMap<Coordinate, ImportedCell>,
    range: Range,
    limits: ConversionLimits,
) -> Result<Vec<Vec<Cell>>, ConvertError> {
    let area = range
        .width()
        .and_then(|width| range.height().map(|height| (width, height)))
        .map_err(|error| ConvertError::new(ConvertErrorCode::InvalidPackage, error.to_string()))?;
    if area
        .0
        .checked_mul(area.1)
        .is_none_or(|count| count > limits.max_cells)
    {
        return Err(ConvertError::new(
            ConvertErrorCode::ResourceLimit,
            "table range exceeds the configured cell limit",
        ));
    }
    let mut rows = Vec::new();
    for row in range.start.row..=range.end.row {
        let mut values = Vec::new();
        for column in range.start.column..=range.end.column {
            values.push(Cell::new(
                cells
                    .get(&Coordinate { column, row })
                    .map_or(Value::Blank, |cell| cell.value.clone()),
            ));
        }
        rows.push(values);
    }
    Ok(rows)
}

fn read_row_geometry(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    part: &str,
    output: &mut Vec<RowGeometry>,
    omitted_features: &mut BTreeSet<String>,
) -> Result<(), ConvertError> {
    let Some(height) = attribute(reader, element, b"ht", part)? else {
        return Ok(());
    };
    let row = required_attribute(reader, element, b"r", part)?
        .parse::<u64>()
        .map_err(|_| invalid(part, "row index is invalid"))?;
    if row > 1_048_576 {
        return Err(invalid(part, "row geometry exceeds the XLSX grid"));
    }
    let rows = RowRange::new(row, row).map_err(|error| invalid(part, &error.to_string()))?;
    let height = height
        .parse::<f64>()
        .map_err(|_| invalid(part, "row height is invalid"))?;
    if !height.is_finite() || height < 0.0 {
        return Err(invalid(part, "row height must be finite and non-negative"));
    }
    if height == 0.0 {
        omitted_features.insert("zero_row_height".to_owned());
        return Ok(());
    }
    output.push(RowGeometry {
        rows,
        height,
        origin: None,
    });
    Ok(())
}

fn record_unsupported_dimension_attributes(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    part: &str,
    feature: &str,
    output: &mut BTreeSet<String>,
) -> Result<(), ConvertError> {
    for name in [
        b"hidden".as_slice(),
        b"outlineLevel".as_slice(),
        b"collapsed".as_slice(),
        b"s".as_slice(),
        b"style".as_slice(),
        b"customFormat".as_slice(),
        b"bestFit".as_slice(),
    ] {
        if attribute(reader, element, name, part)?.is_some() {
            output.insert(feature.to_owned());
            break;
        }
    }
    Ok(())
}

/// The cell record an element sits inside. A `<c>` element opens its own
/// record rather than sitting in one, so it never inherits the coordinate of
/// a cell that is still open around it.
fn enclosing_cell(cell: Option<&CellBuilder>, name: &[u8]) -> Option<Coordinate> {
    cell.filter(|_| name != b"c")
        .and_then(|cell| cell.coordinate)
}

/// Locates a worksheet rejection at the cell whose record contains it,
/// falling back to the part alone when the element sits outside any cell.
fn worksheet_cell_location(part: &str, cell: Option<Coordinate>) -> ConversionLocation {
    xlsx_location(part, cell.map(|cell| cell.to_string()).as_deref())
}

/// Normalizes the default OOXML formula mode away, while refusing a mode whose
/// storage semantics the importer does not understand. `t="normal"` is
/// explicitly equivalent to an absent `t`; retaining that spelling as a
/// distinct mode would make an otherwise ordinary formula look flattened.
fn worksheet_formula_kind(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    cell: Option<Coordinate>,
    part: &str,
) -> Result<Option<String>, ConvertError> {
    let kind = attribute(reader, element, b"t", part)?;
    match kind.as_deref() {
        None | Some("normal") => Ok(None),
        Some("shared" | "array" | "dataTable") => Ok(kind),
        Some(other) => Err(ConvertError::new(
            ConvertErrorCode::InvalidPackage,
            format!("unsupported XLSX formula type {other:?}"),
        )
        .at(worksheet_cell_location(part, cell))),
    }
}

/// Validates formula metadata that has either no portable semantic effect
/// (`ca`, array-only `aca`) or is handled by the matching formula-mode path
/// below. `xml:space` is deliberately absent: the attribute is shared with
/// `<t>` text, so it belongs to [`validate_xml_space`], the single rule every
/// element that accepts it uses.
///
/// `bx` intentionally remains outside this inventory. Its assign-value-to-
/// name side effect cannot be modeled as an ordinary Marksheet formula, so it
/// must not become an implicitly accepted formula attribute here.
fn validate_worksheet_formula_metadata(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    formula_kind: Option<&str>,
    cell: Option<Coordinate>,
    part: &str,
) -> Result<(), ConvertError> {
    if let Some(calculate) = attribute(reader, element, b"ca", part)? {
        parse_bool(&calculate, part)
            .map_err(|error| error.at(worksheet_cell_location(part, cell)))?;
    }
    if formula_kind == Some("array")
        && let Some(always_calculate) = attribute(reader, element, b"aca", part)?
    {
        parse_bool(&always_calculate, part)
            .map_err(|error| error.at(worksheet_cell_location(part, cell)))?;
    }
    Ok(())
}

/// XML's standard `space` attribute must retain its namespace. An unqualified
/// `space` only shares the local name, so `space="preserve"` is a foreign
/// attribute rather than an interchangeable spelling of
/// `xml:space="preserve"`. Every allowlist entry for `space` defers here.
fn is_xml_space(key: &[u8]) -> bool {
    key == b"xml:space"
}

/// Returns only the standard XML whitespace attribute. The generic
/// `attribute` helper compares local names because that is appropriate for
/// OOXML's unqualified attributes; accepting an unqualified `space` here
/// would incorrectly bless a foreign attribute.
fn xml_space_attribute(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    part: &str,
) -> Result<Option<String>, ConvertError> {
    for candidate in element.attributes() {
        let candidate =
            candidate.map_err(|error| invalid(part, &format!("invalid XML attribute: {error}")))?;
        if is_xml_space(candidate.key.as_ref()) {
            return candidate
                .decoded_and_normalized_value(quick_xml::XmlVersion::Implicit1_0, reader.decoder())
                .map(|value| Some(value.into_owned()))
                .map_err(|error| invalid(part, &format!("invalid XML attribute value: {error}")));
        }
    }
    Ok(None)
}

/// Enforces the XML 1.0 (2.10) lexical space wherever an element's attribute
/// inventory accepts `xml:space` -- `<f>` formula bodies and `<t>` text runs
/// alike -- so one spelling cannot be strict on a formula and unchecked on the
/// text beside it. Neither declared value changes what the importer stores:
/// formula bodies and text content are taken verbatim either way, so the
/// attribute is validated rather than acted on.
fn validate_xml_space(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    part: &str,
) -> Result<(), ConvertError> {
    if let Some(space) = xml_space_attribute(reader, element, part)?
        && !matches!(space.as_str(), "default" | "preserve")
    {
        return Err(invalid(part, "xml:space must be default or preserve"));
    }
    Ok(())
}

/// Formula attributes have mode-specific meanings. Keep their allowlist
/// separate from the worksheet-wide one so shared and array compression
/// metadata is neither reported as a generic loss nor accepted on an
/// unrelated formula mode.
fn formula_has_unsupported_attributes(
    element: &quick_xml::events::BytesStart<'_>,
    formula_kind: Option<&str>,
    part: &str,
) -> Result<bool, ConvertError> {
    for candidate in element.attributes() {
        let candidate = candidate
            .map_err(|error| invalid(part, &format!("malformed XML attribute: {error}")))?;
        let key = candidate.key.as_ref();
        if key == b"xmlns" || key.starts_with(b"xmlns:") {
            continue;
        }
        let local = local_name(key);
        let supported = match local {
            b"t" | b"ca" => true,
            b"space" => is_xml_space(key),
            b"si" => formula_kind == Some("shared"),
            b"ref" => matches!(formula_kind, Some("shared" | "array" | "dataTable")),
            b"aca" => formula_kind == Some("array"),
            b"dt2D" | b"dtr" | b"r1" | b"r2" | b"del1" | b"del2" => {
                formula_kind == Some("dataTable")
            }
            _ => false,
        };
        if !supported {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Records the fidelity of one worksheet element and validates the metadata
/// the importer claims to understand.
///
/// `cell` is the record the element sits inside, so a rejection names the cell
/// rather than only the part; a `<c>` element itself has no enclosing cell yet.
/// The validated formula mode is returned instead of left to the caller to
/// re-derive: `worksheet_formula_kind` is the sole gate on `<f t=...>`, and a
/// second call there would be a second place for the mode rules to drift.
fn record_unsupported_worksheet_element(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    cell: Option<Coordinate>,
    part: &str,
    output: &mut BTreeSet<String>,
) -> Result<Option<String>, ConvertError> {
    let qualified_name = element.name();
    let name = local_name(qualified_name.as_ref());
    let formula_kind = if name == b"f" {
        worksheet_formula_kind(reader, element, cell, part)?
    } else {
        None
    };
    let allowed_attributes: &[&[u8]] = match name {
        b"dimension" | b"mergeCell" => &[b"ref"],
        b"row" => &[b"r", b"ht", b"customHeight"],
        b"col" => &[b"min", b"max", b"width", b"customWidth"],
        b"c" => &[b"r", b"t", b"s"],
        b"t" => &[b"space"],
        b"rPh" => &[b"sb", b"eb"],
        b"phoneticPr" => &[b"fontId", b"type", b"alignment"],
        // `count` is inventory metadata, like `tableParts@count`; the
        // individual merge references below carry the semantic validation.
        b"tableParts" | b"mergeCells" => &[b"count"],
        b"tablePart" => &[b"id"],
        _ => &[],
    };
    match name {
        b"sheetViews" | b"sheetView" | b"pane" | b"selection" => {
            output.insert("sheet_views".to_owned());
        }
        b"worksheet"
        | b"dimension"
        | b"sheetData"
        | b"row"
        | b"cols"
        | b"col"
        | b"c"
        | b"v"
        | b"f"
        | b"is"
        | b"t"
        | b"tableParts"
        | b"tablePart"
        | b"mergeCells"
        | b"mergeCell"
        | b"conditionalFormatting"
        | b"cfRule"
        | b"drawing"
        | b"dataValidations"
        | b"dataValidation"
        | b"hyperlinks"
        | b"hyperlink"
        | b"sheetProtection"
        | b"protectedRanges"
        | b"protectedRange"
        | b"autoFilter"
        | b"filterColumn"
        | b"filters"
        | b"filter"
        | b"legacyDrawing"
        | b"oleObjects"
        | b"oleObject"
        | b"controls"
        | b"control"
        | b"extLst"
        | b"ext" => {}
        b"r" | b"rPr" => {
            output.insert("inline_rich_text".to_owned());
        }
        b"rPh" | b"phoneticPr" => {
            output.insert("inline_phonetics".to_owned());
        }
        _ => {
            output.insert("unknown_worksheet_content".to_owned());
        }
    }
    if name == b"f" {
        validate_worksheet_formula_metadata(reader, element, formula_kind.as_deref(), cell, part)?;
    }
    // `<f>` and `<t>` are the worksheet's two `xml:space`-bearing elements.
    if matches!(name, b"f" | b"t") {
        validate_xml_space(reader, element, part)
            .map_err(|error| error.at(worksheet_cell_location(part, cell)))?;
    }
    if (name == b"f" && formula_has_unsupported_attributes(element, formula_kind.as_deref(), part)?)
        || (name != b"f" && element_has_unsupported_attributes(element, allowed_attributes, part)?)
    {
        output.insert("unsupported_worksheet_attributes".to_owned());
    }
    if name == b"row"
        && attribute(reader, element, b"customHeight", part)?
            .map(|value| parse_bool(&value, part))
            .transpose()?
            == Some(false)
    {
        output.insert("row_attributes".to_owned());
    }
    if name == b"col"
        && attribute(reader, element, b"customWidth", part)?
            .map(|value| parse_bool(&value, part))
            .transpose()?
            == Some(false)
    {
        output.insert("column_attributes".to_owned());
    }
    Ok(formula_kind)
}

fn element_has_unsupported_attributes(
    element: &quick_xml::events::BytesStart<'_>,
    allowed: &[&[u8]],
    part: &str,
) -> Result<bool, ConvertError> {
    for candidate in element.attributes() {
        let candidate = candidate
            .map_err(|error| invalid(part, &format!("malformed XML attribute: {error}")))?;
        let key = candidate.key.as_ref();
        if key == b"xmlns" || key.starts_with(b"xmlns:") {
            continue;
        }
        let local = local_name(key);
        // An allowlisted `space` entry admits XML's own attribute only; an
        // unqualified `space` is a foreign attribute that happens to share the
        // local name, exactly as it is on a formula.
        if !allowed.contains(&local) || (local == b"space" && !is_xml_space(key)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Extension content removed from a consumed part before semantic parsing.
///
/// The flags map onto the part's existing omitted-feature vocabulary at each
/// call site, so removing this content reports exactly what the semantic
/// parsers reported when they still walked it themselves.
struct PreparedPart<'a> {
    bytes: Cow<'a, [u8]>,
    dropped_extension_list: bool,
    dropped_markup_compatibility: bool,
}

impl PreparedPart<'_> {
    fn record(
        &self,
        extension_feature: &str,
        compatibility_feature: &str,
        output: &mut BTreeSet<String>,
    ) {
        if self.dropped_extension_list {
            output.insert(extension_feature.to_owned());
        }
        if self.dropped_markup_compatibility {
            output.insert(compatibility_feature.to_owned());
        }
    }
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    needle.len() <= haystack.len()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// Applies the two ECMA-376 extensibility mechanisms that let a consumer skip
/// content it does not implement, before any semantic parsing sees the part.
///
/// * `extLst` (ECMA-376 Part 1) holds `ext` elements keyed by a `uri` GUID. A
///   consumer that recognizes none of those URIs — as this one does not — must
///   ignore the whole list.
/// * Markup Compatibility and Extensibility (ECMA-376 Part 3) marks namespaces
///   as ignorable via `mc:Ignorable`, and offers `mc:AlternateContent` with a
///   `mc:Choice`/`mc:Fallback` pair. Because this importer satisfies no
///   `Requires` namespace, every `Choice` is discarded and the `Fallback` body
///   is kept. `mc:ProcessContent` unwraps named ignorable elements while
///   preserving their children, and namespace declarations on any unwrapped
///   wrapper are transplanted so those children remain namespace-well-formed.
///
/// Removing that content is what makes ordinary Excel output importable:
/// essentially every worksheet Excel has written since 2010 carries
/// `x14ac:dyDescent` on its rows under `mc:Ignorable="x14ac"`. It also keeps
/// [`validate_consumed_part_namespaces`]'s guarantee intact rather than
/// weakening it, because extension elements can collide with `SpreadsheetML`
/// local names that the parsers match on — real files place `x15:workbookPr`
/// inside `extLst`, which a local-name parser would otherwise read as the
/// workbook's own `workbookPr`.
/// What to do with an open element and its subtree during [`prepare_consumed_part`].
#[derive(Clone, Copy, Eq, PartialEq)]
enum Frame {
    /// Write the element and process its children.
    Keep,
    /// Write nothing and discard the entire subtree.
    Drop,
    /// Omit this element's own tags but process its children.
    Unwrap,
}

/// Namespace bindings and ignorable namespaces introduced by one element.
struct Scope {
    depth: usize,
    prefixes: Vec<(Vec<u8>, Vec<u8>)>,
    ignorable: Vec<Vec<u8>>,
    process_content: Vec<(Vec<u8>, Vec<u8>)>,
    unwrapped: bool,
}

fn resolve<'s>(scopes: &'s [Scope], prefix: &[u8]) -> Option<&'s [u8]> {
    scopes.iter().rev().find_map(|scope| {
        scope
            .prefixes
            .iter()
            .rev()
            .find(|(candidate, _)| candidate == prefix)
            .map(|(_, namespace)| namespace.as_slice())
    })
}

fn is_ignorable(scopes: &[Scope], namespace: &[u8]) -> bool {
    scopes
        .iter()
        .any(|scope| scope.ignorable.iter().any(|entry| entry == namespace))
}

/// Records the `xmlns` bindings and `mc:Ignorable` namespaces an element
/// introduces. Bindings are read first so `mc:Ignorable` can resolve
/// prefixes declared on that same element, which is where Excel puts them.
fn push_scope(scopes: &mut Vec<Scope>, depth: usize, element: &BytesStart<'_>) {
    let mut prefixes = Vec::new();
    for attribute in element.attributes().flatten() {
        let key = attribute.key.as_ref();
        if key == b"xmlns" {
            prefixes.push((Vec::new(), attribute.value.to_vec()));
        } else if let Some(prefix) = key.strip_prefix(b"xmlns:") {
            prefixes.push((prefix.to_vec(), attribute.value.to_vec()));
        }
    }
    scopes.push(Scope {
        depth,
        prefixes,
        ignorable: Vec::new(),
        process_content: Vec::new(),
        unwrapped: false,
    });

    let mut ignorable = Vec::new();
    let mut process_content = Vec::new();
    for attribute in element.attributes().flatten() {
        let key = attribute.key.as_ref();
        let Some((prefix, local)) = split_qname(key) else {
            continue;
        };
        if resolve(scopes, prefix) != Some(MARKUP_COMPATIBILITY_NS) {
            continue;
        }
        let value = String::from_utf8_lossy(&attribute.value).into_owned();
        if local == b"Ignorable" {
            for candidate in value.split_whitespace() {
                if let Some(namespace) = resolve(scopes, candidate.as_bytes()) {
                    ignorable.push(namespace.to_vec());
                }
            }
        } else if local == b"ProcessContent" {
            for candidate in value.split_whitespace() {
                let candidate = candidate.as_bytes();
                let (candidate_prefix, candidate_local) = split_qname(candidate)
                    .map_or((&b""[..], candidate), |(prefix, local)| (prefix, local));
                if let Some(namespace) = resolve(scopes, candidate_prefix) {
                    process_content.push((namespace.to_vec(), candidate_local.to_vec()));
                }
            }
        }
    }
    if let Some(scope) = scopes.last_mut() {
        scope.ignorable = ignorable;
        scope.process_content = process_content;
    }
}

fn should_process_content(scopes: &[Scope], namespace: &[u8], local: &[u8]) -> bool {
    scopes.iter().any(|scope| {
        scope
            .process_content
            .iter()
            .any(|(candidate_namespace, candidate_local)| {
                candidate_namespace == namespace && candidate_local == local
            })
    })
}

/// Decides an element's fate from its namespace and local name.
fn classify(
    scopes: &[Scope],
    element: &BytesStart<'_>,
    dropped_extension_list: &mut bool,
    dropped_markup_compatibility: &mut bool,
) -> Frame {
    let name = element.name();
    let (prefix, local) = split_qname(name.as_ref())
        .map_or((&b""[..], name.as_ref()), |(prefix, local)| (prefix, local));
    let namespace = resolve(scopes, prefix);

    if local == b"extLst"
        && matches!(
            namespace,
            None | Some(SPREADSHEETML_NS | STRICT_SPREADSHEETML_NS)
        )
    {
        *dropped_extension_list = true;
        return Frame::Drop;
    }
    if namespace == Some(MARKUP_COMPATIBILITY_NS) {
        *dropped_markup_compatibility = true;
        return match local {
            // No extension namespace is implemented, so every Choice is
            // rejected and the Fallback body is the content that applies.
            b"AlternateContent" | b"Fallback" => Frame::Unwrap,
            _ => Frame::Drop,
        };
    }
    if namespace.is_some_and(|namespace| is_ignorable(scopes, namespace)) {
        *dropped_markup_compatibility = true;
        if namespace.is_some_and(|namespace| should_process_content(scopes, namespace, local)) {
            return Frame::Unwrap;
        }
        return Frame::Drop;
    }
    Frame::Keep
}

/// Rebuilds an element without its ignorable and compatibility attributes,
/// or returns `None` when every attribute survives and the original bytes
/// can be reused verbatim.
fn filter_attributes(
    scopes: &[Scope],
    element: &BytesStart<'_>,
    part: &str,
    dropped_markup_compatibility: &mut bool,
) -> Result<Option<BytesStart<'static>>, ConvertError> {
    let mut keep = Vec::new();
    let mut existing = BTreeSet::new();
    let mut removed = false;
    for attribute in element.attributes() {
        let attribute = attribute
            .map_err(|error| invalid(part, &format!("malformed XML attribute: {error}")))?;
        let key = attribute.key.as_ref();
        let discard = if key == b"xmlns" || key.starts_with(b"xmlns:") {
            false
        } else if let Some((prefix, _)) = split_qname(key) {
            match resolve(scopes, prefix) {
                Some(MARKUP_COMPATIBILITY_NS) => true,
                Some(namespace) => is_ignorable(scopes, namespace),
                None => false,
            }
        } else {
            false
        };
        if discard {
            removed = true;
            *dropped_markup_compatibility = true;
        } else {
            existing.insert(key.to_vec());
            keep.push(attribute);
        }
    }
    let mut transplanted = Vec::<(Vec<u8>, Vec<u8>)>::new();
    for scope in scopes.iter().rev().filter(|scope| scope.unwrapped) {
        for (prefix, namespace) in &scope.prefixes {
            let key = if prefix.is_empty() {
                b"xmlns".to_vec()
            } else {
                let mut key = b"xmlns:".to_vec();
                key.extend_from_slice(prefix);
                key
            };
            if existing.insert(key.clone()) {
                transplanted.push((key, namespace.clone()));
            }
        }
    }
    if !removed && transplanted.is_empty() {
        return Ok(None);
    }
    let qualified = element.name();
    let name = std::str::from_utf8(qualified.as_ref())
        .map_err(|_| invalid(part, "XML element name is not valid UTF-8"))?;
    let mut rebuilt = BytesStart::new(name.to_owned());
    for attribute in keep {
        rebuilt.push_attribute(attribute);
    }
    for (key, namespace) in &transplanted {
        rebuilt.push_attribute((key.as_slice(), namespace.as_slice()));
    }
    Ok(rebuilt.into_owned().into())
}

fn prepare_consumed_part<'a>(
    bytes: &'a [u8],
    part: &str,
) -> Result<PreparedPart<'a>, ConvertError> {
    // Untouched parts stay byte-identical and skip the rewrite entirely.
    if !contains_subslice(bytes, b"extLst") && !contains_subslice(bytes, MARKUP_COMPATIBILITY_NS) {
        return Ok(PreparedPart {
            bytes: Cow::Borrowed(bytes),
            dropped_extension_list: false,
            dropped_markup_compatibility: false,
        });
    }

    let mut output = Vec::with_capacity(bytes.len());
    let mut writer = quick_xml::Writer::new(&mut output);
    let mut reader = Reader::from_reader(bytes);
    let mut scopes: Vec<Scope> = Vec::new();
    let mut frames: Vec<Frame> = Vec::new();
    let mut depth = 0usize;
    let mut dropping = 0usize;
    let mut dropped_extension_list = false;
    let mut dropped_markup_compatibility = false;

    let write = |writer: &mut quick_xml::Writer<&mut Vec<u8>>,
                 event: Event<'_>|
     -> Result<(), ConvertError> {
        writer
            .write_event(event)
            .map_err(|error| invalid(part, &format!("cannot rewrite consumed part: {error}")))
    };

    loop {
        let event = reader
            .read_event()
            .map_err(|error| invalid(part, &format!("malformed XML in consumed part: {error}")))?;
        match event {
            Event::Start(element) => {
                depth += 1;
                if dropping > 0 {
                    // Every Drop frame owns one unit of `dropping`, so the
                    // matching End restores the count that opened it.
                    frames.push(Frame::Drop);
                    dropping += 1;
                    continue;
                }
                push_scope(&mut scopes, depth, &element);
                let action = classify(
                    &scopes,
                    &element,
                    &mut dropped_extension_list,
                    &mut dropped_markup_compatibility,
                );
                if let Some(scope) = scopes.last_mut() {
                    scope.unwrapped = action == Frame::Unwrap;
                }
                match action {
                    Frame::Drop => dropping += 1,
                    Frame::Keep => {
                        match filter_attributes(
                            &scopes,
                            &element,
                            part,
                            &mut dropped_markup_compatibility,
                        )? {
                            Some(rebuilt) => write(&mut writer, Event::Start(rebuilt))?,
                            None => write(&mut writer, Event::Start(element))?,
                        }
                    }
                    Frame::Unwrap => {}
                }
                frames.push(action);
            }
            Event::Empty(element) => {
                if dropping > 0 {
                    continue;
                }
                depth += 1;
                push_scope(&mut scopes, depth, &element);
                let action = classify(
                    &scopes,
                    &element,
                    &mut dropped_extension_list,
                    &mut dropped_markup_compatibility,
                );
                if let Some(scope) = scopes.last_mut() {
                    scope.unwrapped = action == Frame::Unwrap;
                }
                if action == Frame::Keep {
                    match filter_attributes(
                        &scopes,
                        &element,
                        part,
                        &mut dropped_markup_compatibility,
                    )? {
                        Some(rebuilt) => write(&mut writer, Event::Empty(rebuilt))?,
                        None => write(&mut writer, Event::Empty(element))?,
                    }
                }
                scopes.retain(|scope| scope.depth < depth);
                depth -= 1;
            }
            Event::End(element) => {
                match frames.pop().unwrap_or(Frame::Keep) {
                    Frame::Drop => dropping = dropping.saturating_sub(1),
                    Frame::Keep => write(&mut writer, Event::End(element))?,
                    Frame::Unwrap => {}
                }
                scopes.retain(|scope| scope.depth < depth);
                depth = depth.saturating_sub(1);
            }
            Event::Eof => break,
            other => {
                if dropping == 0 {
                    write(&mut writer, other)?;
                }
            }
        }
    }

    Ok(PreparedPart {
        bytes: Cow::Owned(output),
        dropped_extension_list,
        dropped_markup_compatibility,
    })
}

/// Splits `prefix:local` into its parts, or returns `None` when unprefixed.
fn split_qname(name: &[u8]) -> Option<(&[u8], &[u8])> {
    let position = name.iter().position(|byte| *byte == b':')?;
    Some((&name[..position], &name[position + 1..]))
}

/// Rejects namespace aliases that the local-name semantic parsers could otherwise
/// mistake for `SpreadsheetML`. Namespace-free XML remains accepted for the small
/// parser-level fixtures used in this module; packaged XLSX parts use the bound
/// transitional or strict `SpreadsheetML` namespace.
fn validate_consumed_part_namespaces(bytes: &[u8], part: &str) -> Result<(), ConvertError> {
    let mut reader = NsReader::from_reader(bytes);
    loop {
        match reader.read_event() {
            Ok(Event::Start(element) | Event::Empty(element)) => {
                let (namespace, element_local) = reader.resolver().resolve_element(element.name());
                if !supported_element_namespace(&namespace) {
                    return Err(ConvertError::new(
                        ConvertErrorCode::UnsupportedPackage,
                        "foreign or unresolved XML namespaces are not accepted in consumed XLSX parts",
                    )
                    .at(xlsx_location(part, None)));
                }
                for candidate in element.attributes() {
                    let candidate = candidate.map_err(|error| {
                        invalid(part, &format!("malformed XML attribute: {error}"))
                    })?;
                    let key = candidate.key.as_ref();
                    if key == b"xmlns" || key.starts_with(b"xmlns:") {
                        continue;
                    }
                    let (namespace, attribute_local) =
                        reader.resolver().resolve_attribute(candidate.key);
                    if !supported_attribute_namespace(
                        &namespace,
                        attribute_local.as_ref(),
                        element_local.as_ref(),
                    ) {
                        return Err(ConvertError::new(
                            ConvertErrorCode::UnsupportedPackage,
                            "foreign or unresolved XML attribute namespaces are not accepted in consumed XLSX parts",
                        )
                        .at(xlsx_location(part, None)));
                    }
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => {
                return Err(invalid(
                    part,
                    &format!("malformed XML during namespace validation: {error}"),
                ));
            }
        }
    }
    Ok(())
}

fn supported_element_namespace(namespace: &ResolveResult<'_>) -> bool {
    match namespace {
        ResolveResult::Unbound => true,
        ResolveResult::Bound(namespace) => {
            matches!(namespace.0, SPREADSHEETML_NS | STRICT_SPREADSHEETML_NS)
        }
        ResolveResult::Unknown(_) => false,
    }
}

fn supported_attribute_namespace(
    namespace: &ResolveResult<'_>,
    attribute: &[u8],
    element: &[u8],
) -> bool {
    match namespace {
        ResolveResult::Unbound => true,
        ResolveResult::Bound(namespace) if namespace.0 == XML_NS => attribute == b"space",
        ResolveResult::Bound(namespace)
            if matches!(
                namespace.0,
                OFFICE_RELATIONSHIPS_NS | STRICT_OFFICE_RELATIONSHIPS_NS
            ) =>
        {
            // Every SpreadsheetML element that legitimately carries a
            // relationship id. Anything not consumed here still surfaces as an
            // unconsumed relationship in the fidelity report.
            attribute == b"id"
                && matches!(
                    element,
                    b"sheet"
                        | b"tablePart"
                        | b"drawing"
                        | b"drawingHF"
                        | b"legacyDrawing"
                        | b"legacyDrawingHF"
                        | b"oleObject"
                        | b"control"
                        | b"hyperlink"
                        | b"pageSetup"
                        | b"picture"
                        | b"externalReference"
                        | b"pivotCache"
                        | b"pivotSelection"
                )
        }
        ResolveResult::Bound(_) | ResolveResult::Unknown(_) => false,
    }
}

fn read_column_geometry(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    part: &str,
    output: &mut Vec<ColumnGeometry>,
    omitted_features: &mut BTreeSet<String>,
) -> Result<(), ConvertError> {
    let Some(width) = attribute(reader, element, b"width", part)? else {
        return Ok(());
    };
    let start = required_attribute(reader, element, b"min", part)?
        .parse::<u64>()
        .map_err(|_| invalid(part, "column minimum is invalid"))?;
    let end = required_attribute(reader, element, b"max", part)?
        .parse::<u64>()
        .map_err(|_| invalid(part, "column maximum is invalid"))?;
    if start > 16_384 || end > 16_384 {
        return Err(invalid(part, "column geometry exceeds the XLSX grid"));
    }
    if start > end {
        return Err(invalid(part, "column minimum exceeds column maximum"));
    }
    let columns =
        ColumnRange::new(start, end).map_err(|error| invalid(part, &error.to_string()))?;
    let width = width
        .parse::<f64>()
        .map_err(|_| invalid(part, "column width is invalid"))?;
    if !width.is_finite() || width < 0.0 {
        return Err(invalid(
            part,
            "column width must be finite and non-negative",
        ));
    }
    if width == 0.0 {
        omitted_features.insert("zero_column_width".to_owned());
        return Ok(());
    }
    output.push(ColumnGeometry {
        columns,
        width,
        origin: None,
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn insert_cell(
    worksheet: &mut WorksheetData,
    coordinate: Coordinate,
    value: Value,
    has_formula: bool,
    style: usize,
    styles: &[StyleProperties],
    part: &str,
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    if style >= styles.len() {
        return Err(invalid(part, "cell style index is out of bounds"));
    }
    let record_count = worksheet
        .cells
        .len()
        .checked_add(worksheet.style_only.len())
        .ok_or_else(|| resource(part, "worksheet cell record count overflow"))?;
    if record_count >= usize::try_from(limits.max_cells).unwrap_or(usize::MAX) {
        return Err(resource(
            part,
            "worksheet cell count exceeds the configured limit",
        ));
    }
    if worksheet.style_only.contains_key(&coordinate)
        || worksheet
            .cells
            .insert(
                coordinate,
                ImportedCell {
                    value,
                    style,
                    has_formula,
                },
            )
            .is_some()
    {
        return Err(invalid(part, "duplicate cell coordinate"));
    }
    Ok(())
}

fn insert_style_only(
    worksheet: &mut WorksheetData,
    coordinate: Coordinate,
    style: usize,
    styles: &[StyleProperties],
    default_format_is_significant: bool,
    part: &str,
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    if style >= styles.len() {
        return Err(invalid(part, "cell style index is out of bounds"));
    }
    if style == 0 && !default_format_is_significant {
        // An empty OOXML record that inherits an insignificant `cellXfs[0]`
        // has no Marksheet semantic effect. A significant default format does.
        return Ok(());
    }
    let record_count = worksheet
        .cells
        .len()
        .checked_add(worksheet.style_only.len())
        .ok_or_else(|| resource(part, "worksheet cell record count overflow"))?;
    if record_count >= usize::try_from(limits.max_cells).unwrap_or(usize::MAX) {
        return Err(resource(
            part,
            "worksheet cell count exceeds the configured limit",
        ));
    }
    if worksheet.cells.contains_key(&coordinate)
        || worksheet.style_only.insert(coordinate, style).is_some()
    {
        return Err(invalid(part, "duplicate cell coordinate"));
    }
    Ok(())
}

/// Merges a worksheet's styled value cells with its style-only records into a
/// single coordinate-ordered stream of `(coordinate, cell format index)`.
/// Coordinate order is column-major (`Coordinate` orders column before row),
/// matching every other `BTreeMap` walk in the importer.
///
/// The two maps are disjoint, but which one a styled blank lands in is a
/// property of the OOXML spelling rather than of the grid: `<c r="A4" s="2"/>`
/// is a style-only record, while `<c r="A4" s="2"><v/></c>` is an authored
/// blank, and exporting a block or table re-materializes its blanks as the
/// latter. Emitting `@apply` one map after the other would therefore reshuffle
/// the directives on every round trip, so they follow the grid instead.
fn styled_cells_in_grid_order(
    worksheet: &WorksheetData,
    default_format_is_significant: bool,
) -> impl Iterator<Item = (Coordinate, usize)> {
    let mut cells = worksheet
        .cells
        .iter()
        .map(|(coordinate, imported)| (*coordinate, imported.style))
        .filter(move |(_, style)| *style > 0 || default_format_is_significant)
        .peekable();
    let mut style_only = worksheet
        .style_only
        .iter()
        .map(|(coordinate, style)| (*coordinate, *style))
        .peekable();
    std::iter::from_fn(move || {
        let next_is_value_cell = match (cells.peek(), style_only.peek()) {
            (Some((left, _)), Some((right, _))) => left <= right,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if next_is_value_cell {
            cells.next()
        } else {
            style_only.next()
        }
    })
}

fn excel_serial(
    value: f64,
    force_datetime: bool,
    date_1904: bool,
    part: &str,
) -> Result<Value, ConvertError> {
    let serial = rounded_excel_serial(value, part)?;
    if !date_1904 && serial.whole == 60 {
        return Err(ConvertError::new(
            ConvertErrorCode::UnsupportedPackage,
            "Excel's fictitious 1900-02-29 cannot be represented",
        ));
    }
    let adjusted = if !date_1904 && serial.whole > 60 {
        serial.whole - 1
    } else {
        serial.whole
    };
    let (epoch_year, epoch_month, epoch_day) = if date_1904 {
        (1904, Month::January, 1)
    } else {
        (1899, Month::December, 31)
    };
    let epoch = Date::from_calendar_date(epoch_year, epoch_month, epoch_day)
        .map_err(|error| invalid(part, &error.to_string()))?;
    let date = epoch
        .checked_add(Duration::days(adjusted))
        .ok_or_else(|| invalid(part, "Excel date serial is out of range"))?;
    if !force_datetime && serial.fraction.abs() < f64::EPSILON {
        return Ok(Value::Date(date));
    }
    let hour = u8::try_from(serial.nanoseconds / 3_600_000_000_000)
        .map_err(|_| invalid(part, "datetime hour overflow"))?;
    let remainder = serial.nanoseconds % 3_600_000_000_000;
    let minute = u8::try_from(remainder / 60_000_000_000)
        .map_err(|_| invalid(part, "datetime minute overflow"))?;
    let remainder = remainder % 60_000_000_000;
    let second = u8::try_from(remainder / 1_000_000_000)
        .map_err(|_| invalid(part, "datetime second overflow"))?;
    let nano = u32::try_from(remainder % 1_000_000_000)
        .map_err(|_| invalid(part, "datetime nanosecond overflow"))?;
    let time = Time::from_hms_nano(hour, minute, second, nano)
        .map_err(|error| invalid(part, &error.to_string()))?;
    Ok(Value::DateTime(
        PrimitiveDateTime::new(date, time).assume_utc(),
    ))
}

const EXCEL_DAY_NANOSECONDS: u64 = 86_400_000_000_000;
const EXCEL_DAY_NANOSECONDS_F64: f64 = 86_400_000_000_000.0;

struct RoundedExcelSerial {
    whole: i64,
    fraction: f64,
    nanoseconds: u64,
}

/// Rounds the time portion to the precision of Marksheet's datetime value.
/// A fractional day that rounds to midnight belongs to the following serial
/// day, never to an invalid 24:00 time.
fn rounded_excel_serial(value: f64, part: &str) -> Result<RoundedExcelSerial, ConvertError> {
    if value < 0.0 {
        return Err(ConvertError::new(
            ConvertErrorCode::UnsupportedPackage,
            "negative Excel date serial is outside the initial profile",
        ));
    }
    let whole_float = value.floor();
    let whole = format!("{whole_float:.0}")
        .parse::<i64>()
        .map_err(|_| invalid(part, "Excel date serial is out of range"))?;
    let fraction = value - value.floor();
    let mut nanoseconds = format!("{:.0}", (fraction * EXCEL_DAY_NANOSECONDS_F64).round())
        .parse::<u64>()
        .map_err(|_| invalid(part, "Excel datetime fraction is out of range"))?;
    let whole = if nanoseconds == EXCEL_DAY_NANOSECONDS {
        nanoseconds = 0;
        whole
            .checked_add(1)
            .ok_or_else(|| invalid(part, "Excel date serial is out of range"))?
    } else {
        whole
    };
    Ok(RoundedExcelSerial {
        whole,
        fraction,
        nanoseconds,
    })
}

fn update_font_component(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    part: &str,
    font: &mut StyleProperties,
) -> Result<(), ConvertError> {
    match local_name(element.name().as_ref()) {
        b"b" => {
            font.bold = Some(
                attribute(reader, element, b"val", part)?
                    .map_or(Ok(true), |value| parse_bool(&value, part))?,
            );
        }
        b"i" => {
            font.italic = Some(
                attribute(reader, element, b"val", part)?
                    .map_or(Ok(true), |value| parse_bool(&value, part))?,
            );
        }
        b"sz" => {
            let size = required_attribute(reader, element, b"val", part)?
                .parse::<f64>()
                .map_err(|_| invalid(part, "font size is invalid"))?;
            if !size.is_finite() || size <= 0.0 {
                return Err(invalid(part, "font size must be finite and positive"));
            }
            font.font_size = Some(size);
        }
        b"color" => {
            if let Some(rgb) = attribute(reader, element, b"rgb", part)? {
                font.text_color = Some(parse_argb(&rgb, part)?);
            }
        }
        _ => {}
    }
    Ok(())
}

fn parse_argb(value: &str, part: &str) -> Result<Color, ConvertError> {
    if value.len() != 8 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid(part, "style RGB color must be AARRGGBB"));
    }
    let css = if &value[..2].to_ascii_uppercase() == "FF" {
        format!("#{}", &value[2..])
    } else {
        format!("#{}{}", &value[2..], &value[..2])
    };
    Color::parse(&css).map_err(|error| invalid(part, &error.to_string()))
}

fn append_text(
    output: &mut String,
    text: &quick_xml::events::BytesText<'_>,
    part: &str,
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    let decoded = text
        .decode()
        .map_err(|error| invalid(part, &format!("invalid text encoding: {error}")))?;
    let decoded = unescape(&decoded)
        .map_err(|error| invalid(part, &format!("invalid XML entity: {error}")))?;
    append_bounded(output, &decoded, part, limits)
}

/// Appends a CDATA section, which has ordinary XML character-data semantics
/// but deliberately bypasses entity unescaping.
fn append_cdata(
    output: &mut String,
    text: &quick_xml::events::BytesCData<'_>,
    part: &str,
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    let decoded = text
        .decode()
        .map_err(|error| invalid(part, &format!("invalid CDATA encoding: {error}")))?;
    append_bounded(output, &decoded, part, limits)
}

/// Appends the character an entity or character reference stands for.
///
/// quick-xml reports every `&...;` in character data as its own event rather
/// than folding it into the surrounding text, so a reader that only handles
/// [`Event::Text`] silently drops the referenced character.
fn append_reference(
    output: &mut String,
    reference: &quick_xml::events::BytesRef<'_>,
    part: &str,
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    let resolved = if let Some(character) = reference
        .resolve_char_ref()
        .map_err(|error| invalid(part, &format!("invalid XML character reference: {error}")))?
    {
        character
    } else {
        let name = reference
            .decode()
            .map_err(|error| invalid(part, &format!("invalid text encoding: {error}")))?;
        // OOXML parts declare no DTD, so only the five predefined general
        // entities can appear.
        match name.as_ref() {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "apos" => '\'',
            "quot" => '"',
            _ => return Err(invalid(part, &format!("unknown XML entity &{name};"))),
        }
    };
    if !is_xml_character(resolved) {
        return Err(invalid(
            part,
            "XML character reference resolves to a character XML forbids",
        ));
    }
    append_bounded(output, resolved.encode_utf8(&mut [0_u8; 4]), part, limits)
}

fn append_bounded(
    output: &mut String,
    value: &str,
    part: &str,
    limits: ConversionLimits,
) -> Result<(), ConvertError> {
    let length = output
        .len()
        .checked_add(value.len())
        .ok_or_else(|| resource(part, "text length overflow"))?;
    if length > limits.max_string_bytes {
        return Err(resource(part, "text exceeds the configured string limit"));
    }
    output.push_str(value);
    Ok(())
}

fn parse_usize_attribute(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    name: &[u8],
    part: &str,
) -> Result<Option<usize>, ConvertError> {
    attribute(reader, element, name, part)?
        .map(|value| {
            value
                .parse::<usize>()
                .map_err(|_| invalid(part, "integer attribute is invalid"))
        })
        .transpose()
}
fn parse_u32_attribute(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    name: &[u8],
    part: &str,
) -> Result<Option<u32>, ConvertError> {
    attribute(reader, element, name, part)?
        .map(|value| {
            value
                .parse::<u32>()
                .map_err(|_| invalid(part, "integer attribute is invalid"))
        })
        .transpose()
}
fn parse_bool(value: &str, part: &str) -> Result<bool, ConvertError> {
    match value {
        "1" | "true" => Ok(true),
        "0" | "false" => Ok(false),
        _ => Err(invalid(part, "Boolean attribute is invalid")),
    }
}

fn split_sheet_reference(expression: &str) -> Option<(String, String)> {
    let (sheet, range) = expression.rsplit_once('!')?;
    let sheet = if sheet.starts_with('\'') && sheet.ends_with('\'') {
        sheet[1..sheet.len() - 1].replace("''", "'")
    } else {
        sheet.to_owned()
    };
    Some((sheet, range.to_owned()))
}

/// Rewrites an Excel formula body into portable-a1@1 source, replacing sheet
/// labels and defined-name references with the identifiers the importer
/// assigned them. Excel spells both case-insensitively while portable-a1@1
/// requires the exact lowercase identifier, so a body that is not rewritten
/// would fail to parse — even when the name it reaches was imported.
#[derive(Debug)]
struct ExcelFormulaTranslation {
    source: String,
    selector_error: Option<StructuredSelectorError>,
}

struct BoundedFormulaTranslation {
    source: String,
    maximum: usize,
}

impl BoundedFormulaTranslation {
    fn new(maximum: usize) -> Result<Self, ()> {
        let mut output = Self {
            source: String::new(),
            maximum,
        };
        output.push('=')?;
        Ok(output)
    }

    fn push_str(&mut self, fragment: &str) -> Result<(), ()> {
        let length = self.source.len().checked_add(fragment.len()).ok_or(())?;
        if length > self.maximum {
            return Err(());
        }
        self.source.push_str(fragment);
        Ok(())
    }

    fn push(&mut self, character: char) -> Result<(), ()> {
        let length = self
            .source
            .len()
            .checked_add(character.len_utf8())
            .ok_or(())?;
        if length > self.maximum {
            return Err(());
        }
        self.source.push(character);
        Ok(())
    }
}

/// Rewrites Excel formula spelling into portable-a1@1 source, retaining a
/// structured-selector error separately from ordinary syntax errors. A
/// selector like `['#Data]` is valid Excel but cannot be rendered into a
/// Marksheet formula without changing its AST kind, so callers must use their
/// existing cached-value or formula-replacement policy rather than parse a
/// misleading spelling.
fn translate_excel_formula(
    formula: &str,
    names: FormulaNames<'_>,
    max_string_bytes: usize,
    calculated_table: Option<&TableId>,
) -> Result<ExcelFormulaTranslation, ()> {
    let sheet_labels = names.sheets;
    let mut output = BoundedFormulaTranslation::new(max_string_bytes)?;
    let bytes = formula.as_bytes();
    let mut index = 0_usize;
    while index < bytes.len() {
        if bytes[index] == b'"' {
            let start = index;
            index += 1;
            while index < bytes.len() {
                if bytes[index] == b'"' {
                    index += 1;
                    if index < bytes.len() && bytes[index] == b'"' {
                        index += 1;
                        continue;
                    }
                    break;
                }
                index += 1;
            }
            output.push_str(&formula[start..index])?;
            continue;
        }
        if bytes[index] == b'\'' {
            let start = index;
            index += 1;
            let mut label = String::new();
            let mut closed = false;
            while index < bytes.len() {
                if bytes[index] == b'\'' {
                    if bytes.get(index + 1) == Some(&b'\'') {
                        label.push('\'');
                        index += 2;
                    } else {
                        index += 1;
                        closed = true;
                        break;
                    }
                } else {
                    let character = formula[index..]
                        .chars()
                        .next()
                        .expect("index is within UTF-8 formula");
                    label.push(character);
                    index += character.len_utf8();
                }
            }
            if closed && bytes.get(index) == Some(&b'!') {
                if let Some(reference) = qualified_local_reference(
                    formula,
                    index + 1,
                    &label,
                    names.qualified_local_names,
                ) {
                    match reference {
                        QualifiedLocalReference::Resolved(local, end) => {
                            output.push_str(local.as_str())?;
                            index = end;
                        }
                        QualifiedLocalReference::Unresolved(end) => {
                            if let Some(sheet) = sheet_labels.get(&label.to_lowercase()) {
                                output.push_str(sheet.as_str())?;
                                output.push('!')?;
                            } else {
                                output.push_str(&formula[start..=index])?;
                            }
                            output.push_str(&formula[index + 1..end])?;
                            index = end;
                        }
                    }
                    continue;
                }
                if let Some(sheet) = sheet_labels.get(&label.to_lowercase()) {
                    output.push_str(sheet.as_str())?;
                    output.push('!')?;
                } else {
                    output.push_str(&formula[start..=index])?;
                }
                index += 1;
                continue;
            }
            output.push_str(&formula[start..index])?;
            continue;
        }
        // Decode the complete Excel selector before we render portable source:
        // Excel apostrophe escapes do not have Marksheet semantics, and an
        // escaped `#Data` must not turn into Marksheet's data-region AST.
        if bytes[index] == b'[' {
            let (end, selector) = match decode_excel_structured_selector(formula, index) {
                Ok(decoded) => decoded,
                Err(error) => {
                    return Ok(ExcelFormulaTranslation {
                        source: output.source,
                        selector_error: Some(error),
                    });
                }
            };
            let portable = match render_portable_selector(&selector) {
                Ok(portable) => portable,
                Err(error) => {
                    return Ok(ExcelFormulaTranslation {
                        source: output.source,
                        selector_error: Some(error),
                    });
                }
            };
            if matches!(selector, ExcelStructuredSelector::Column(_))
                && excel_structured_selector_is_bare(formula, index)
            {
                if let Some(table) = calculated_table {
                    output.push_str(table.as_str())?;
                }
            }
            output.push_str(&portable)?;
            index = end;
            continue;
        }
        // Error literals have word-shaped bodies (`#REF!`, `#NAME?`, ...),
        // but those bodies are never defined-name references.
        if bytes[index] == b'#' {
            let start = index;
            index += 1;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric() || matches!(bytes[index], b'_' | b'/'))
            {
                index += 1;
            }
            if matches!(bytes.get(index), Some(b'!' | b'?')) {
                index += 1;
            }
            output.push_str(&formula[start..index])?;
            continue;
        }
        let starts_name = bytes[index].is_ascii_alphabetic()
            || bytes[index] == b'_'
            || (bytes[index] == b'\\'
                && bytes
                    .get(index + 1)
                    .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_'));
        if starts_name {
            let start = index;
            index = excel_name_token_end(bytes, index).expect("starts_name was checked");
            if bytes.get(index) == Some(&b'!') {
                let label = &formula[start..index];
                if let Some(reference) = qualified_local_reference(
                    formula,
                    index + 1,
                    label,
                    names.qualified_local_names,
                ) {
                    match reference {
                        QualifiedLocalReference::Resolved(local, end) => {
                            output.push_str(local.as_str())?;
                            index = end;
                        }
                        QualifiedLocalReference::Unresolved(end) => {
                            if let Some(sheet) = sheet_labels.get(&label.to_lowercase()) {
                                output.push_str(sheet.as_str())?;
                                output.push('!')?;
                            } else {
                                output.push_str(&formula[start..=index])?;
                            }
                            output.push_str(&formula[index + 1..end])?;
                            index = end;
                        }
                    }
                    continue;
                }
                if let Some(sheet) = sheet_labels.get(&label.to_lowercase()) {
                    output.push_str(sheet.as_str())?;
                    output.push('!')?;
                    index += 1;
                    continue;
                }
            }
            let word = &formula[start..index];
            // A word that opens a call or a structured selector is a function
            // or a table, never a defined-name reference, even when a name
            // happens to share its spelling.
            let folded = word.to_lowercase();
            let following = word_following_delimiter(bytes, index);
            let opens_function = following == Some(b'(');
            let opens_selector = following == Some(b'[');
            let opens_call_or_selector = opens_function || opens_selector;
            let renamed = names
                .local_names
                .get(&folded)
                .or_else(|| names.names.get(&folded))
                .filter(|_| !opens_call_or_selector);
            if let Some(renamed) = renamed {
                output.push_str(renamed.as_str())?;
            } else if !opens_function {
                if let Some(table) = names.bare_table_names.get(&folded) {
                    // In Excel, a table display name by itself refers to its
                    // data body. Normalize an explicit selector to the
                    // assigned table ID too, then make only the bare form
                    // explicit.
                    output.push_str(table.as_str())?;
                    if !opens_selector {
                        output.push_str("[#Data]")?;
                    }
                } else if !opens_selector && names.generated_name_spellings.contains(&folded) {
                    // This token did not resolve to a name in Excel's current
                    // scope. Preserve its #NAME semantics instead of letting
                    // an importer-generated promoted ID capture it later.
                    output.push_str("#NAME?")?;
                } else {
                    output.push_str(word)?;
                }
            } else {
                output.push_str(word)?;
            }
            continue;
        }
        let character = formula[index..]
            .chars()
            .next()
            .expect("index is within UTF-8 formula");
        output.push(character)?;
        index += character.len_utf8();
    }
    Ok(ExcelFormulaTranslation {
        source: output.source,
        selector_error: None,
    })
}

/// In a calculated-column declaration, an unqualified `[Header]` is an Excel
/// table-column selector rather than valid standalone Marksheet syntax. The
/// caller gives it the owning table only long enough to parse and conservatively
/// lower its typed selector; ordinary formulas retain their original scope.
fn excel_structured_selector_is_bare(formula: &str, start: usize) -> bool {
    formula[..start]
        .chars()
        .rev()
        .find(|character| !character.is_whitespace())
        .is_none_or(|character| {
            !(character.is_ascii_alphanumeric() || matches!(character, '_' | '.'))
        })
}

fn excel_name_token_end(bytes: &[u8], start: usize) -> Option<usize> {
    let starts_name = bytes.get(start).is_some_and(|byte| {
        byte.is_ascii_alphabetic()
            || *byte == b'_'
            || (*byte == b'\\'
                && bytes
                    .get(start + 1)
                    .is_some_and(|next| next.is_ascii_alphabetic() || *next == b'_'))
    });
    if !starts_name {
        return None;
    }
    let mut end = start + 1;
    while end < bytes.len()
        && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'.'))
    {
        end += 1;
    }
    Some(end)
}

enum QualifiedLocalReference<'a> {
    Resolved(&'a NameId, usize),
    Unresolved(usize),
}

fn qualified_local_reference<'a>(
    formula: &str,
    start: usize,
    sheet_label: &str,
    local_names: &'a BTreeMap<(String, String), NameId>,
) -> Option<QualifiedLocalReference<'a>> {
    let end = excel_name_token_end(formula.as_bytes(), start)?;
    let word = &formula[start..end];
    if word_opens_call_or_selector(formula.as_bytes(), end) || Coordinate::parse(word).is_ok() {
        return None;
    }
    let key = (sheet_label.to_lowercase(), word.to_lowercase());
    Some(
        local_names
            .get(&key)
            .map_or(QualifiedLocalReference::Unresolved(end), |name| {
                QualifiedLocalReference::Resolved(name, end)
            }),
    )
}

/// True when the token that follows the word ending at `index` makes that word
/// a function call or a structured reference.
fn word_opens_call_or_selector(bytes: &[u8], index: usize) -> bool {
    matches!(word_following_delimiter(bytes, index), Some(b'(' | b'['))
}

fn word_following_delimiter(bytes: &[u8], index: usize) -> Option<u8> {
    bytes[index..]
        .iter()
        .find(|byte| !byte.is_ascii_whitespace())
        .copied()
}

fn parse_structured_name(expression: &str) -> Option<(String, String)> {
    let start = expression.find('[')?;
    let table = expression.get(..start)?;
    if table.is_empty() {
        return None;
    }
    let (end, selector) = decode_excel_structured_selector(expression, start).ok()?;
    if end != expression.len() {
        return None;
    }
    let ExcelStructuredSelector::Column(header) = selector else {
        return None;
    };
    Some((table.to_owned(), header))
}
fn style_id(index: usize) -> Result<StyleId, ConvertError> {
    StyleId::parse(&format!("xlsx_style_{index}"))
        .map_err(|error| ConvertError::new(ConvertErrorCode::Internal, error.to_string()))
}
fn check_excel_coordinate(coordinate: Coordinate, part: &str) -> Result<(), ConvertError> {
    if coordinate.column > 16_384 || coordinate.row > 1_048_576 {
        return Err(invalid(part, "cell coordinate exceeds the XLSX grid"));
    }
    Ok(())
}

/// Parses one OOXML merged-cell reference and applies the same grid bounds as
/// ordinary cell records. Merge semantics are intentionally not represented in
/// Marksheet, but malformed references still make the package invalid.
fn parse_merge_cell_ref(
    reader: &Reader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    part: &str,
) -> Result<Range, ConvertError> {
    let range = Range::parse(&required_attribute(reader, element, b"ref", part)?)
        .map_err(|error| invalid(part, &error.to_string()))?;
    check_excel_coordinate(range.start, part)?;
    check_excel_coordinate(range.end, part)?;
    Ok(range)
}

fn record_unconsumed_package_content(
    package: &Package,
    consumed_parts: &BTreeSet<String>,
    workbook_part: &str,
    worksheet_parts: &BTreeSet<String>,
    limits: ConversionLimits,
    report: &mut ConversionReport,
) -> Result<(), ConvertError> {
    if package.is_macro_enabled() {
        report.omit(
            ConversionEvent::new(
                ConversionFeature::Macro,
                "macro-enabled workbook content type was imported without VBA semantics",
            )
            .at(ConversionLocation::source(workbook_part)),
        );
    }

    for name in package.names() {
        if consumed_parts.contains(name) {
            continue;
        }
        let folded = name.to_ascii_lowercase();
        let (feature, detail) = if folded.contains("vbaproject") {
            (ConversionFeature::Macro, "VBA macros are not imported")
        } else if folded.starts_with("xl/charts/") {
            (
                ConversionFeature::Chart,
                "charts are outside the initial import profile",
            )
        } else if folded.starts_with("xl/pivot") {
            (
                ConversionFeature::PivotTable,
                "pivot tables are outside the initial import profile",
            )
        } else if folded.starts_with("xl/externallinks/") {
            (
                ConversionFeature::ExternalLink,
                "external link data is not imported",
            )
        } else if folded.contains("drawing") {
            (
                ConversionFeature::Other("drawing".to_owned()),
                "drawing content is outside the initial import profile",
            )
        } else if folded.contains("comment") {
            (
                ConversionFeature::Other("comment".to_owned()),
                "comment content is outside the initial import profile",
            )
        } else if folded.contains("theme") {
            (
                ConversionFeature::Other("theme".to_owned()),
                "theme content is not represented in Marksheet",
            )
        } else {
            (
                ConversionFeature::Other("ooxml_part".to_owned()),
                "unconsumed OOXML package part is not represented in Marksheet",
            )
        };
        report.omit(ConversionEvent::new(feature, detail).at(ConversionLocation::source(name)));
    }

    for record in package.relationship_inventory(limits)? {
        let relationship = &record.relationship;
        let source_is_workbook = record.source.eq_ignore_ascii_case(workbook_part);
        let source_is_worksheet = worksheet_parts.contains(&record.source);
        let consumed = match relationship.recognized_kind() {
            Some(RelationshipKind::OfficeDocument) => {
                record.source.is_empty() && relationship.target == workbook_part
            }
            Some(
                RelationshipKind::Worksheet
                | RelationshipKind::Styles
                | RelationshipKind::SharedStrings,
            ) => source_is_workbook && consumed_parts.contains(&relationship.target),
            Some(RelationshipKind::Table) => {
                source_is_worksheet
                    && consumed_parts.contains(&record.source)
                    && consumed_parts.contains(&relationship.target)
            }
            None => false,
        };
        if !consumed {
            report.omit(
                ConversionEvent::new(
                    ConversionFeature::Other("ooxml_relationship".to_owned()),
                    format!(
                        "unconsumed OOXML relationship {} from {:?} to {:?} is not represented",
                        relationship.id, record.source, relationship.target
                    ),
                )
                .at(xlsx_location(&record.rels_part, Some(&relationship.id))),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export_xlsx;
    use crate::xlsx::package::relationships_part;
    use marksheet_calc::{
        CalcEngine, CalcLimits, CalculationRequest, ChangeSet, ReferenceCalcEngine,
        eval::CalcValue, graph::CellKey,
    };
    use marksheet_model::{Block, Cell, Fill, FormulaSource, Sheet, Table};
    use std::io::{Cursor, Read, Write};
    use time::{OffsetDateTime, UtcOffset};
    use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

    fn rewrite_package(
        bytes: &[u8],
        replacements: &[(&str, &str)],
        additions: &[(&str, &str)],
    ) -> Vec<u8> {
        let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut parts = Vec::new();
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).unwrap();
            let mut content = Vec::new();
            entry.read_to_end(&mut content).unwrap();
            let name = entry.name().to_owned();
            if let Some((_, replacement)) = replacements.iter().find(|(part, _)| *part == name) {
                content = replacement.as_bytes().to_vec();
            }
            parts.push((name, content));
        }
        parts.extend(
            additions
                .iter()
                .map(|(name, content)| ((*name).to_owned(), content.as_bytes().to_vec())),
        );
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::DEFAULT.compression_method(CompressionMethod::Stored);
        for (name, content) in parts {
            writer.start_file(name, options).unwrap();
            writer.write_all(&content).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn rename_package_part(bytes: &[u8], source: &str, destination: &str) -> Vec<u8> {
        let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::DEFAULT.compression_method(CompressionMethod::Stored);
        let mut renamed = false;
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).unwrap();
            let mut content = Vec::new();
            entry.read_to_end(&mut content).unwrap();
            let name = if entry.name() == source {
                renamed = true;
                destination
            } else {
                entry.name()
            };
            writer.start_file(name, options).unwrap();
            writer.write_all(&content).unwrap();
        }
        assert!(renamed, "package part to rename was not found");
        writer.finish().unwrap().into_inner()
    }

    fn package_text(bytes: &[u8], name: &str) -> String {
        let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut entry = archive.by_name(name).unwrap();
        let mut content = String::new();
        entry.read_to_string(&mut content).unwrap();
        content
    }

    fn rewrite_relationship_type_base(bytes: &[u8], replacement: &str) -> Vec<u8> {
        const TRANSITIONAL: &str =
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/";

        let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::DEFAULT.compression_method(CompressionMethod::Stored);
        let mut rewritten = 0_usize;
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).unwrap();
            let name = entry.name().to_owned();
            let mut content = Vec::new();
            entry.read_to_end(&mut content).unwrap();
            if name == "_rels/.rels"
                || std::path::Path::new(&name)
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("rels"))
            {
                let text = String::from_utf8(content).unwrap();
                rewritten += text.matches(TRANSITIONAL).count();
                content = text.replace(TRANSITIONAL, replacement).into_bytes();
            }
            writer.start_file(name, options).unwrap();
            writer.write_all(&content).unwrap();
        }
        assert!(rewritten > 0, "package contained no relationship type URIs");
        writer.finish().unwrap().into_inner()
    }

    fn set_cell_style(mut worksheet: String, coordinate: &str, style: usize) -> String {
        let cell_start = worksheet
            .find(&format!("<c r=\"{coordinate}\""))
            .expect("worksheet contains the styled cell");
        let cell_end = worksheet[cell_start..]
            .find('>')
            .map(|offset| cell_start + offset)
            .expect("cell start tag closes");
        if let Some(style_start) = worksheet[cell_start..cell_end]
            .find(" s=\"")
            .map(|offset| cell_start + offset + 4)
        {
            let style_end = worksheet[style_start..cell_end]
                .find('"')
                .map(|offset| style_start + offset)
                .expect("style index closes");
            worksheet.replace_range(style_start..style_end, &style.to_string());
        } else {
            worksheet.insert_str(cell_end, &format!(" s=\"{style}\""));
        }
        worksheet
    }

    fn replace_reserved_fill_and_apply(bytes: &[u8], fill: &str) -> Vec<u8> {
        const RESERVED: &str = "<fill><patternFill patternType=\"gray125\"/></fill>";

        let canonical = package_text(bytes, "xl/styles.xml");
        assert!(
            canonical.contains(RESERVED),
            "reserved gray125 fill was not found"
        );
        let styles = canonical.replacen(RESERVED, fill, 1);
        let with_count = styles.replacen("<cellXfs count=\"1\">", "<cellXfs count=\"2\">", 1);
        assert_ne!(with_count, styles, "cell format count was not found");
        let applied = with_count.replacen(
            "</cellXfs>",
            "<xf numFmtId=\"0\" fontId=\"0\" fillId=\"1\" borderId=\"0\" xfId=\"0\" applyFont=\"1\" applyFill=\"1\" applyNumberFormat=\"1\"/></cellXfs>",
            1,
        );
        assert_ne!(applied, with_count, "cell format table was not found");
        let worksheet = set_cell_style(package_text(bytes, "xl/worksheets/sheet1.xml"), "A1", 1);
        rewrite_package(
            bytes,
            &[
                ("xl/styles.xml", &applied),
                ("xl/worksheets/sheet1.xml", &worksheet),
            ],
            &[],
        )
    }

    #[test]
    fn workbook_part_is_discovered_from_the_root_relationship() {
        let bytes = include_bytes!("../../../../test-corpus/real-world/xlsx/xlnt/2_minimal.xlsx");
        let imported = import_xlsx(bytes, ConversionLimits::default()).unwrap();

        assert_eq!(imported.value.sheets.len(), 1);
        assert_eq!(imported.value.sheets[0].id.as_str(), "x_1");
        assert_eq!(imported.value.sheets[0].label, "1");
        assert!(imported.value.sheets[0].items.is_empty());
        assert!(imported.report.outcomes().iter().all(|outcome| {
            !matches!(
                outcome.feature.as_str(),
                "ooxml_part" | "ooxml_relationship"
            )
        }));
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.locations.iter().any(|location| {
                matches!(
                    location,
                    ConversionLocation::Xlsx { part, .. } if part == "workbook.xml"
                )
            })
        }));
    }

    #[test]
    fn package_sheet_topology_rejects_missing_malformed_or_zero_sheet_ids() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let workbook = package_text(&exported.value, "xl/workbook.xml");
        let cases = [
            ("missing", "sheetId=\"1\" ", "", "sheetId"),
            (
                "malformed",
                "sheetId=\"1\"",
                "sheetId=\"not-a-number\"",
                "not-a-number",
            ),
            ("zero", "sheetId=\"1\"", "sheetId=\"0\"", "0"),
            (
                "overflow",
                "sheetId=\"1\"",
                "sheetId=\"4294967296\"",
                "4294967296",
            ),
        ];

        for (name, source, replacement, reference) in cases {
            let malformed = workbook.replacen(source, replacement, 1);
            assert_ne!(malformed, workbook, "{name} fixture was not applied");
            let package = rewrite_package(&exported.value, &[("xl/workbook.xml", &malformed)], &[]);

            let error = import_xlsx(&package, ConversionLimits::default()).unwrap_err();
            assert_eq!(
                error.code,
                ConvertErrorCode::InvalidPackage,
                "{name}: {error:?}"
            );
            assert!(error.message.contains("sheetId"), "{name}: {error:?}");
            assert_eq!(
                error.location,
                Some(xlsx_location("xl/workbook.xml", Some(reference))),
                "{name}: {error:?}"
            );
        }
    }

    #[test]
    fn package_sheet_topology_rejects_duplicate_sheet_ids_and_relationship_ids() {
        let mut source = basic_workbook();
        source.sheets.push(Sheet {
            id: SheetId::parse("second").unwrap(),
            label: "Second".to_owned(),
            items: vec![],
            origin: None,
        });
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let workbook = package_text(&exported.value, "xl/workbook.xml");
        let cases = [
            ("sheetId", "sheetId=\"2\"", "sheetId=\"01\"", "01"),
            ("relationship", "r:id=\"rId1\"", "r:id=\"rId2\"", "rId2"),
        ];

        for (name, source, replacement, reference) in cases {
            let malformed = workbook.replacen(source, replacement, 1);
            assert_ne!(malformed, workbook, "{name} fixture was not applied");
            let package = rewrite_package(&exported.value, &[("xl/workbook.xml", &malformed)], &[]);

            let error = import_xlsx(&package, ConversionLimits::default()).unwrap_err();
            assert_eq!(
                error.code,
                ConvertErrorCode::InvalidPackage,
                "{name}: {error:?}"
            );
            assert!(error.message.contains("duplicate"), "{name}: {error:?}");
            assert_eq!(
                error.location,
                Some(xlsx_location("xl/workbook.xml", Some(reference))),
                "{name}: {error:?}"
            );
        }
    }

    #[test]
    fn package_sheet_topology_accepts_unique_sheet_metadata_and_relationship_aliases() {
        let mut source = basic_workbook();
        source.sheets.push(Sheet {
            id: SheetId::parse("second").unwrap(),
            label: "Second".to_owned(),
            items: vec![],
            origin: None,
        });
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();

        let workbook = package_text(&exported.value, "xl/workbook.xml");
        let maximum_sheet_id = workbook.replacen("sheetId=\"1\"", "sheetId=\"4294967295\"", 1);
        assert_ne!(
            maximum_sheet_id, workbook,
            "maximum sheetId fixture was not applied"
        );
        let package = rewrite_package(
            &exported.value,
            &[("xl/workbook.xml", &maximum_sheet_id)],
            &[],
        );
        assert_eq!(
            import_xlsx(&package, ConversionLimits::default())
                .unwrap()
                .value
                .sheets
                .len(),
            2
        );

        for relationship_type_base in [
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/",
            "http://purl.oclc.org/ooxml/officeDocument/relationships/",
        ] {
            let package = rewrite_relationship_type_base(&exported.value, relationship_type_base);
            let imported = import_xlsx(&package, ConversionLimits::default()).unwrap();
            assert_eq!(
                imported
                    .value
                    .sheets
                    .iter()
                    .map(|sheet| sheet.label.as_str())
                    .collect::<Vec<_>>(),
                ["Data", "Second"]
            );
        }

        // OPC permits multiple relationship IDs to resolve to one target. The
        // workbook identities remain unambiguous because the `<sheet>` IDs
        // and relationship IDs are distinct.
        let relationships = package_text(&exported.value, "xl/_rels/workbook.xml.rels");
        let aliased = relationships.replacen(
            "Target=\"worksheets/sheet2.xml\"",
            "Target=\"worksheets/sheet1.xml\"",
            1,
        );
        assert_ne!(
            aliased, relationships,
            "relationship alias fixture was not applied"
        );
        let package = rewrite_package(
            &exported.value,
            &[("xl/_rels/workbook.xml.rels", &aliased)],
            &[],
        );
        let imported = import_xlsx(&package, ConversionLimits::default()).unwrap();
        assert_eq!(
            imported
                .value
                .sheets
                .iter()
                .map(|sheet| sheet.label.as_str())
                .collect::<Vec<_>>(),
            ["Data", "Second"]
        );
    }

    #[test]
    fn transitional_and_strict_relationship_types_import_the_same_table_workbook() {
        const TRANSITIONAL: &str =
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/";
        const STRICT: &str = "http://purl.oclc.org/ooxml/officeDocument/relationships/";
        let exported = export_xlsx(
            &calculated_column_named_workbook(),
            ConversionLimits::default(),
        )
        .unwrap();

        for base in [TRANSITIONAL, STRICT] {
            let bytes = rewrite_relationship_type_base(&exported.value, base);
            let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
            assert!(
                imported.value.sheets[0]
                    .items
                    .iter()
                    .any(|item| matches!(item, SheetItem::Table(_))),
                "relationship type base {base} did not import the table"
            );
            assert!(imported.report.outcomes().iter().all(|outcome| {
                outcome.feature != "ooxml_relationship"
                    || outcome.outcome != crate::FeatureOutcome::Omitted
            }));
        }
    }

    #[test]
    fn suffix_spoofed_worksheet_relationship_is_omitted_not_consumed() {
        let mut source = basic_workbook();
        source.sheets.push(Sheet {
            id: SheetId::parse("second").unwrap(),
            label: "Second".to_owned(),
            items: vec![],
            origin: None,
        });
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let canonical = package_text(&exported.value, "xl/_rels/workbook.xml.rels");
        let spoofed = canonical.replacen(
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet",
            "https://invalid.example/worksheet",
            1,
        );
        assert_ne!(spoofed, canonical);
        let bytes = rewrite_package(
            &exported.value,
            &[("xl/_rels/workbook.xml.rels", &spoofed)],
            &[],
        );

        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert_eq!(imported.value.sheets.len(), 1);
        assert_eq!(imported.value.sheets[0].label, "Second");
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "ooxml_relationship"
                && outcome.outcome == crate::FeatureOutcome::Omitted
                && outcome
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("xl/worksheets/sheet1.xml"))
        }));
    }

    #[test]
    fn suffix_spoofed_styles_relationship_is_reported_not_consumed() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let canonical = package_text(&exported.value, "xl/_rels/workbook.xml.rels");
        let spoofed = canonical.replace(
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles",
            "https://invalid.example/styles",
        );
        assert_ne!(spoofed, canonical);
        let bytes = rewrite_package(
            &exported.value,
            &[("xl/_rels/workbook.xml.rels", &spoofed)],
            &[],
        );

        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "ooxml_relationship"
                && outcome.outcome == crate::FeatureOutcome::Omitted
                && outcome
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("xl/styles.xml"))
        }));
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "ooxml_part"
                && outcome.locations.iter().any(|location| {
                    matches!(location, ConversionLocation::Source { source } if source == "xl/styles.xml")
                })
        }));
    }

    #[test]
    fn suffix_spoofed_table_relationship_is_rejected_before_consumption() {
        let exported = export_xlsx(
            &calculated_column_named_workbook(),
            ConversionLimits::default(),
        )
        .unwrap();
        let canonical = package_text(&exported.value, "xl/worksheets/_rels/sheet1.xml.rels");
        let spoofed = canonical.replace(
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/table",
            "https://invalid.example/table",
        );
        assert_ne!(spoofed, canonical);
        let bytes = rewrite_package(
            &exported.value,
            &[("xl/worksheets/_rels/sheet1.xml.rels", &spoofed)],
            &[],
        );

        let error = import_xlsx(&bytes, ConversionLimits::default()).unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::InvalidPackage);
        assert!(
            error
                .message
                .contains("tablePart relationship does not target a table")
        );
    }

    #[test]
    fn case_aliased_workbook_relationship_part_is_consumed() {
        let bytes = include_bytes!("../../../../test-corpus/real-world/xlsx/xlnt/2_minimal.xlsx");
        let renamed =
            rename_package_part(bytes, "_rels/workbook.xml.rels", "_rels/Workbook.xml.rels");
        let imported = import_xlsx(&renamed, ConversionLimits::default()).unwrap();

        assert!(imported.report.outcomes().iter().all(|outcome| {
            !matches!(
                outcome.feature.as_str(),
                "ooxml_part" | "ooxml_relationship"
            )
        }));
    }

    /// A workbook with no sheet labels or defined names to rewrite.
    static NO_SHEET_LABELS: BTreeMap<String, SheetId> = BTreeMap::new();
    static NO_DEFINED_NAMES: BTreeMap<String, NameId> = BTreeMap::new();
    static NO_QUALIFIED_LOCAL_NAMES: BTreeMap<(String, String), NameId> = BTreeMap::new();
    static NO_GENERATED_LOCAL_NAMES: BTreeSet<String> = BTreeSet::new();
    static NO_TABLE_NAMES: BTreeMap<String, TableId> = BTreeMap::new();
    const fn no_formula_names() -> FormulaNames<'static> {
        FormulaNames {
            sheets: &NO_SHEET_LABELS,
            names: &NO_DEFINED_NAMES,
            local_names: &NO_DEFINED_NAMES,
            qualified_local_names: &NO_QUALIFIED_LOCAL_NAMES,
            generated_name_spellings: &NO_GENERATED_LOCAL_NAMES,
            bare_table_names: &NO_TABLE_NAMES,
        }
    }

    fn parse_shared_formula_worksheet(
        xml: &[u8],
        limits: ConversionLimits,
    ) -> (WorksheetData, ConversionReport) {
        let styles = vec![StyleProperties::default()];
        let sheet_id = SheetId::parse("data").unwrap();
        let labels = BTreeMap::from([("data".to_owned(), sheet_id.clone())]);
        let names = BTreeMap::new();
        let context = WorksheetParseContext {
            shared_strings: &[],
            styles: &styles,
            default_format_is_significant: false,
            sheet_id: &sheet_id,
            formula_names: FormulaNames {
                sheets: &labels,
                names: &names,
                local_names: &NO_DEFINED_NAMES,
                qualified_local_names: &NO_QUALIFIED_LOCAL_NAMES,
                generated_name_spellings: &NO_GENERATED_LOCAL_NAMES,
                bare_table_names: &NO_TABLE_NAMES,
            },
            date_1904: false,
            limits,
        };
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let worksheet =
            parse_worksheet(xml, "xl/worksheets/sheet1.xml", &context, &mut report).unwrap();
        (worksheet, report)
    }

    fn worksheet_value<'a>(worksheet: &'a WorksheetData, coordinate: &str) -> &'a Value {
        &worksheet
            .cells
            .get(&Coordinate::parse(coordinate).unwrap())
            .unwrap_or_else(|| panic!("missing {coordinate}"))
            .value
    }

    /// Runs the two halves of defined-name import the way `import_xlsx` does:
    /// identifiers are assigned first, then targets are resolved against them.
    fn import_defined_names(
        names: &[DefinedName],
        source_sheets: &[WorkbookSheet],
        sheet_ids: &[SheetId],
        tables: &BTreeMap<String, TableId>,
        table_headers: &BTreeMap<TableId, TableHeaderIndex>,
        skipped_sheets: &BTreeSet<SheetId>,
        report: &mut ConversionReport,
    ) -> Result<ImportedNames, ConvertError> {
        let name_ids = assign_name_identifiers(names)?;
        let local_name_ids =
            assign_local_name_identifiers(names, source_sheets, &name_ids, "xl/workbook.xml")?;
        let raw_table_display_names: BTreeSet<_> = tables.keys().cloned().collect();
        import_names(
            names,
            &name_ids,
            &local_name_ids,
            source_sheets,
            sheet_ids,
            &raw_table_display_names,
            tables,
            table_headers,
            skipped_sheets,
            "xl/workbook.xml",
            report,
        )
    }

    /// Renames the single worksheet part to `part` and repoints the content
    /// type override and the workbook relationship at the new name, so the
    /// worksheet is reachable only through its relationship role.
    fn disguise_worksheet_part(bytes: &[u8], part: &str, worksheet: &str) -> Vec<u8> {
        let target = part.strip_prefix("xl/").unwrap();
        let disguised_relationships = relationships_part(part);
        let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut parts = Vec::new();
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).unwrap();
            let name = entry.name().to_owned();
            let mut content = Vec::new();
            entry.read_to_end(&mut content).unwrap();
            let (name, content) = match name.as_str() {
                "xl/worksheets/sheet1.xml" => (part.to_owned(), worksheet.as_bytes().to_vec()),
                "xl/worksheets/_rels/sheet1.xml.rels" => (disguised_relationships.clone(), content),
                "[Content_Types].xml" => {
                    let text = String::from_utf8(content)
                        .unwrap()
                        .replace("/xl/worksheets/sheet1.xml", &format!("/{part}"));
                    (name, text.into_bytes())
                }
                "xl/_rels/workbook.xml.rels" => {
                    let text = String::from_utf8(content).unwrap().replace(
                        "Target=\"worksheets/sheet1.xml\"",
                        &format!("Target=\"{target}\""),
                    );
                    (name, text.into_bytes())
                }
                _ => (name, content),
            };
            parts.push((name, content));
        }
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::DEFAULT.compression_method(CompressionMethod::Stored);
        for (name, content) in parts {
            writer.start_file(name, options).unwrap();
            writer.write_all(&content).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn basic_workbook() -> Workbook {
        Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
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
        }
    }

    fn totals_row_source_workbook() -> Workbook {
        let totals_style = StyleId::parse("totals").unwrap();
        Workbook {
            styles: vec![Style {
                id: totals_style.clone(),
                properties: StyleProperties {
                    bold: Some(true),
                    ..StyleProperties::default()
                },
                origin: None,
            }],
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "data".to_owned(),
                items: vec![
                    SheetItem::Table(Table {
                        id: TableId::parse("sales").unwrap(),
                        block: Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![
                                vec![
                                    Cell::new(Value::Text("Item".to_owned())),
                                    Cell::new(Value::Text("Amount".to_owned())),
                                    Cell::new(Value::Text("Tax".to_owned())),
                                    Cell::new(Value::Text("Net".to_owned())),
                                ],
                                vec![
                                    Cell::new(Value::Text("Widget".to_owned())),
                                    Cell::new(Value::Number(12.5)),
                                    Cell::new(Value::Number(0.0)),
                                    Cell::new(Value::Blank),
                                ],
                            ],
                        )
                        .unwrap(),
                        origin: None,
                    }),
                    SheetItem::Fill(Fill {
                        target: FillTarget::TableColumn {
                            table: TableId::parse("sales").unwrap(),
                            header: "Net".to_owned(),
                        },
                        formula: FormulaSource::new("=[@Amount]-[@Tax]").unwrap(),
                        origin: None,
                    }),
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("A3").unwrap(),
                            vec![vec![
                                Cell::new(Value::Text("Totals".to_owned())),
                                Cell::new(Value::Number(3.0)),
                                Cell::new(Value::Number(0.0)),
                                Cell::new(Value::Number(99.0)),
                            ]],
                        )
                        .unwrap(),
                    ),
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("F1").unwrap(),
                            vec![vec![Cell::new(Value::Formula(
                                FormulaSource::new("=SUM(sales[Amount])").unwrap(),
                            ))]],
                        )
                        .unwrap(),
                    ),
                    SheetItem::Apply(Apply {
                        target: ApplyTarget::Range(Range::parse("A3:D3").unwrap()),
                        styles: vec![totals_style],
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        }
    }

    fn totals_row_package() -> Vec<u8> {
        let exported =
            export_xlsx(&totals_row_source_workbook(), ConversionLimits::default()).unwrap();
        let table = package_text(&exported.value, "xl/tables/table1.xml")
            .replacen(
                "<table ",
                "<table totalsRowCount=\"1\" totalsRowShown=\"1\" ",
                1,
            )
            .replacen("ref=\"A1:D2\"", "ref=\"A1:D3\"", 1)
            .replace(
                "<tableColumn id=\"1\" name=\"Item\"/>",
                "<tableColumn id=\"1\" name=\"Item\" totalsRowLabel=\"Totals\"/>",
            )
            .replace(
                "<tableColumn id=\"2\" name=\"Amount\"/>",
                "<tableColumn id=\"2\" name=\"Amount\" totalsRowFunction=\"sum\"/>",
            );
        rewrite_package(&exported.value, &[("xl/tables/table1.xml", &table)], &[])
    }

    fn current_row_table_source_workbook() -> Workbook {
        Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "data".to_owned(),
                items: vec![SheetItem::Table(Table {
                    id: TableId::parse("sales").unwrap(),
                    block: Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![
                            vec![
                                Cell::new(Value::Text("Age".to_owned())),
                                Cell::new(Value::Text("Total".to_owned())),
                            ],
                            vec![
                                Cell::new(Value::Number(10.0)),
                                Cell::new(Value::Formula(FormulaSource::new("=[@Age]").unwrap())),
                            ],
                        ],
                    )
                    .unwrap(),
                    origin: None,
                })],
                origin: None,
            }],
            ..Workbook::default()
        }
    }

    fn current_row_fill_source_workbook() -> Workbook {
        let mut workbook = current_row_table_source_workbook();
        let SheetItem::Table(table) = &mut workbook.sheets[0].items[0] else {
            unreachable!("current-row fixture begins with a table");
        };
        table.block.cells[1][1] = Cell::new(Value::Blank);
        workbook.sheets[0].items.push(SheetItem::Fill(Fill {
            target: FillTarget::TableColumn {
                table: TableId::parse("sales").unwrap(),
                header: "Total".to_owned(),
            },
            formula: FormulaSource::new("=[@Age]*2").unwrap(),
            origin: None,
        }));
        workbook
    }

    #[test]
    fn current_row_normalization_retracts_large_batches_once() {
        const FORMULAS: usize = 4_096;
        let sheet = SheetId::parse("data").unwrap();
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let mut normalization = CurrentRowNormalization::default();
        for row in 1..=u64::try_from(FORMULAS).unwrap() {
            let location =
                ConversionLocation::cell(sheet.clone(), Coordinate::new(1, row).unwrap());
            report.exact_event(
                ConversionEvent::new(ConversionFeature::Formula, "first-pass formula")
                    .at(location.clone()),
            );
            normalization.record_translation(location);
        }

        normalization.apply(&mut report);

        assert_eq!(report.outcomes().len(), FORMULAS);
        assert!(report.outcomes().iter().all(|outcome| {
            outcome.feature == "portable_formulas"
                && outcome.outcome == crate::FeatureOutcome::Approximated
                && outcome.formula == Some(FormulaDisposition::Translated)
                && outcome
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("#REF!"))
        }));
    }

    #[test]
    fn current_row_specialized_rewrites_retract_large_batches_once() {
        const FORMULAS: usize = 4_096;
        let sheet = SheetId::parse("data").unwrap();
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let mut rewrites = CurrentRowFormulaRewrites::default();
        for row in 1..=u64::try_from(FORMULAS).unwrap() {
            let coordinate = Coordinate::new(1, row).unwrap();
            report.exact_event(
                ConversionEvent::new(ConversionFeature::Formula, "first-pass formula")
                    .at(ConversionLocation::cell(sheet.clone(), coordinate)),
            );
            rewrites.record(&sheet, coordinate, CurrentRowRewriteReason::Totals);
        }

        rewrites.apply(&mut report);

        assert_eq!(report.outcomes().len(), FORMULAS);
        assert!(report.outcomes().iter().all(|outcome| {
            outcome.feature == "portable_formulas"
                && outcome.outcome == crate::FeatureOutcome::Approximated
                && outcome.formula == Some(FormulaDisposition::Translated)
                && outcome
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("#VALUE!"))
        }));
    }

    #[test]
    fn current_row_fill_body_index_merges_only_overlapping_intervals() {
        let sheet = SheetId::parse("data").unwrap();
        let location = xlsx_location("xl/tables/table1.xml", Some("Total"));
        let mut normalization = CurrentRowNormalization::default();
        for body in ["A2:A3", "A5:A6", "A3:A5"] {
            normalization.record_fill_body(&FillOutcome {
                location: location.clone(),
                sheet: sheet.clone(),
                body: Range::parse(body).unwrap(),
            });
        }

        for cell in ["A2", "A3", "A4", "A5", "A6"] {
            assert!(normalization.covers_fill_body_cell(&sheet, cell), "{cell}");
        }
        for cell in ["A1", "A7", "B4"] {
            assert!(!normalization.covers_fill_body_cell(&sheet, cell), "{cell}");
        }
    }

    fn non_overlapping_tables_workbook() -> Workbook {
        let table = |id: &str, anchor: &str, left: &str, right: &str| Table {
            id: TableId::parse(id).unwrap(),
            block: Block::new(
                Coordinate::parse(anchor).unwrap(),
                vec![
                    vec![
                        Cell::new(Value::Text(left.to_owned())),
                        Cell::new(Value::Text(right.to_owned())),
                    ],
                    vec![Cell::new(Value::Number(1.0)), Cell::new(Value::Number(2.0))],
                ],
            )
            .unwrap(),
            origin: None,
        };
        Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "data".to_owned(),
                items: vec![
                    SheetItem::Table(table("sales", "A1", "Item", "Amount")),
                    SheetItem::Table(table("costs", "D1", "Kind", "Cost")),
                ],
                origin: None,
            }],
            ..Workbook::default()
        }
    }

    fn tables_on_two_sheets_workbook() -> Workbook {
        let table = |id: &str, header: &str| Table {
            id: TableId::parse(id).unwrap(),
            block: Block::new(
                Coordinate::parse("A1").unwrap(),
                vec![
                    vec![Cell::new(Value::Text(header.to_owned()))],
                    vec![Cell::new(Value::Number(1.0))],
                ],
            )
            .unwrap(),
            origin: None,
        };
        let sheet = |id: &str, label: &str, table: Table| Sheet {
            id: SheetId::parse(id).unwrap(),
            label: label.to_owned(),
            items: vec![SheetItem::Table(table)],
            origin: None,
        };
        Workbook {
            sheets: vec![
                sheet("one", "one", table("sales", "Sales")),
                sheet("two", "two", table("costs", "Costs")),
            ],
            ..Workbook::default()
        }
    }

    fn aligned_workbook() -> Workbook {
        let style_id = StyleId::parse("aligned").unwrap();
        Workbook {
            styles: vec![Style {
                id: style_id.clone(),
                properties: StyleProperties {
                    align: Some(HorizontalAlignment::Center),
                    valign: Some(VerticalAlignment::Middle),
                    ..StyleProperties::default()
                },
                origin: None,
            }],
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "data".to_owned(),
                items: vec![
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![vec![Cell::new(Value::Number(1.0))]],
                        )
                        .unwrap(),
                    ),
                    SheetItem::Apply(Apply {
                        target: ApplyTarget::Range(Range::single(Coordinate::parse("A1").unwrap())),
                        styles: vec![style_id],
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        }
    }

    /// A ZIP record flagged as a directory can still declare a payload. It is
    /// skipped only after being charged against the size and ratio budgets,
    /// otherwise it smuggles an unbounded entry past them.
    #[test]
    fn directory_flagged_entries_are_still_charged_against_zip_budgets() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let mut archive = ZipArchive::new(Cursor::new(exported.value.clone())).unwrap();
        let mut parts = Vec::new();
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).unwrap();
            let mut content = Vec::new();
            entry.read_to_end(&mut content).unwrap();
            parts.push((entry.name().to_owned(), content));
        }
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::DEFAULT.compression_method(CompressionMethod::Deflated);
        for (name, content) in parts {
            writer.start_file(name, options).unwrap();
            writer.write_all(&content).unwrap();
        }
        // A valid part name carrying the payload, marked as a directory.
        let limits = ConversionLimits::default();
        let oversized =
            vec![b'A'; usize::try_from(limits.max_zip_entry_uncompressed_bytes).unwrap() + 1];
        writer
            .start_file("customXml/item9.xml", options.unix_permissions(0o040_755))
            .unwrap();
        writer.write_all(&oversized).unwrap();
        let bytes = writer.finish().unwrap().into_inner();

        let error = import_xlsx(&bytes, limits).unwrap_err();
        assert_eq!(error.error.code, ConvertErrorCode::ResourceLimit);
    }

    /// The `[$...]` section can hold arbitrary literal text, so a three-letter
    /// run is only a currency code when it is genuinely ISO 4217.
    #[test]
    fn a_non_iso_three_letter_currency_section_is_not_a_currency() {
        assert_eq!(currency_code("[$ZZZ]0.00"), None);
        assert_eq!(currency_code("[$CNH]0.00"), None);
        assert_eq!(currency_code("[$-CNH]0.00"), None);
        assert_eq!(currency_code("[$USD]0.00").as_deref(), Some("USD"));
        assert_eq!(currency_code("[$KWD]0.00").as_deref(), Some("KWD"));
        assert_eq!(currency_code("[$-KWD]0.00").as_deref(), Some("KWD"));
        assert_eq!(currency_code("[$XCG]0.00").as_deref(), Some("XCG"));
        assert_eq!(currency_code("[$-XCG]0.00").as_deref(), Some("XCG"));
        assert_eq!(currency_code("[$ZWG]0.00").as_deref(), Some("ZWG"));
        assert_eq!(currency_code("[$-ZWG]0.00").as_deref(), Some("ZWG"));

        let mut style = StyleProperties::default();
        apply_number_format(&mut style, 210, Some(&"[$ZZZ]0.00".to_owned()), &mut false);
        assert_eq!(style.number, Some(NumberFormat::Decimal));
        assert_eq!(style.currency, None);
    }

    #[test]
    fn xlsx_currency_tokens_are_uppercased_then_checked_against_the_shared_snapshot() {
        for (token, expected) in [
            ("usd", Some("USD")),
            ("BGN", Some("BGN")),
            ("xcg", Some("XCG")),
            ("ZWG", Some("ZWG")),
            ("xts", Some("XTS")),
            ("XXX", Some("XXX")),
            ("CNH", None),
            ("ZZZ", None),
            ("US", None),
            ("USDD", None),
        ] {
            assert_eq!(iso_4217_code(token).as_deref(), expected, "{token}");
        }
    }

    /// Narrowing a format's precision is a real loss and must not be reported
    /// as an exact carry-over.
    #[test]
    fn clamping_decimal_precision_is_reported_as_lossy() {
        let mut clamped = false;
        let mut style = StyleProperties::default();
        apply_number_format(
            &mut style,
            211,
            Some(&"0.000000000000000000000".to_owned()),
            &mut clamped,
        );
        assert_eq!(style.decimals, Some(15));
        assert!(clamped, "a 21-decimal format must set the clamp flag");
    }

    /// Draft 0.1 `@style` accepts 0..=15 decimals. Real statistical workbooks
    /// exceed that -- the ONS inflation tables carry a 21-decimal format -- so
    /// the count is clamped rather than carried into an unserializable style.
    #[test]
    fn decimal_places_are_clamped_to_what_a_style_can_express() {
        let mut style = StyleProperties::default();
        apply_number_format(
            &mut style,
            300,
            Some(&"0.000000000000000000000".to_owned()),
            &mut false,
        );
        assert_eq!(style.decimals, Some(15));

        let mut style = StyleProperties::default();
        apply_number_format(&mut style, 301, Some(&"0.00".to_owned()), &mut false);
        assert_eq!(style.decimals, Some(2));
    }

    /// Google Sheets spells a currency as `[$<symbol>-<LCID>]`; the older
    /// `[$-<LCID>]` form carries no symbol at all. SPEC requires an ISO 4217
    /// code whenever `number=currency`, so anything undetermined must fall back
    /// rather than produce a style the serializer would reject.
    #[test]
    fn currency_sections_resolve_to_iso_codes_or_nothing() {
        for (format, expected) in [
            ("[$£-809]#,##0", Some("GBP")),
            ("[$$-409]#,##0.00", Some("USD")),
            ("[$-409]#,##0.00", Some("USD")),
            ("[$-GBP]#,##0.00", Some("GBP")),
            ("[$-usd]#,##0.00", Some("USD")),
            ("[$-KWD]#,##0.00", Some("KWD")),
            ("[$-XCG]#,##0.00", Some("XCG")),
            ("[$-ZWG]#,##0.00", Some("ZWG")),
            ("[$£-GBP]#,##0.00", Some("GBP")),
            ("[$¥-411]#,##0", Some("JPY")),
            ("[$€-40C]#,##0.00", Some("EUR")),
            ("[$USD]#,##0.00", Some("USD")),
            ("[$€]#,##0.00", Some("EUR")),
            ("[$$-1409]#,##0.00", Some("NZD")),
            ("[$€-1809]#,##0.00", Some("EUR")),
            ("[$$-1004]#,##0.00", Some("SGD")),
            ("[$-ZZZ]#,##0.00", None),
            // A bare "$" is used by a dozen currencies and carries no locale
            // here, so no code can be claimed.
            ("[$$]#,##0.00", None),
            ("#,##0.00", None),
        ] {
            assert_eq!(currency_code(format).as_deref(), expected, "{format}");
        }
    }

    /// A currency format whose code cannot be identified must not reach the
    /// model as `Currency`, because that style cannot be serialized.
    #[test]
    fn unidentifiable_currency_format_degrades_to_decimal() {
        let mut style = StyleProperties::default();
        apply_number_format(
            &mut style,
            200,
            Some(&"[$$]#,##0.00".to_owned()),
            &mut false,
        );
        assert_eq!(style.number, Some(NumberFormat::Decimal));
        assert_eq!(style.currency, None);

        let mut style = StyleProperties::default();
        apply_number_format(
            &mut style,
            201,
            Some(&"[$£-809]#,##0.00".to_owned()),
            &mut false,
        );
        assert_eq!(style.number, Some(NumberFormat::Currency));
        assert_eq!(style.currency.as_deref(), Some("GBP"));
    }

    #[test]
    fn currency_formats_keep_their_explicit_decimal_precision() {
        for (format, decimals) in [
            ("[$£-809]#,##0", 0),
            ("[$£-809]#,##0.00", 2),
            ("[$£-809]\"v1.0 \"#,##0", 0),
        ] {
            let mut style = StyleProperties::default();
            apply_number_format(&mut style, 201, Some(&format.to_owned()), &mut false);

            assert_eq!(style.number, Some(NumberFormat::Currency), "{format}");
            assert_eq!(style.currency.as_deref(), Some("GBP"), "{format}");
            assert_eq!(style.decimals, Some(decimals), "{format}");
        }

        let authored_without_precision = StyleProperties {
            number: Some(NumberFormat::Currency),
            currency: Some("GBP".to_owned()),
            ..StyleProperties::default()
        };
        assert_eq!(
            crate::xlsx::export::custom_number_format_code(&authored_without_precision).as_deref(),
            Some("[$-GBP]#,##0.00")
        );
    }

    #[test]
    fn locale_only_date_format_is_not_mistaken_for_currency() {
        let mut style = StyleProperties::default();
        apply_number_format(
            &mut style,
            202,
            Some(&"[$-409]mmmm d, yyyy".to_owned()),
            &mut false,
        );
        assert_eq!(style.number, Some(NumberFormat::Date));
        assert_eq!(style.currency, None);
    }

    #[test]
    fn exporter_iso_currency_codes_survive_xlsx_round_trip() {
        let currency_properties = [
            ("kuwaiti_dinar", "KWD"),
            ("caribbean_dollar", "XCG"),
            ("zimbabwe_gold", "ZWG"),
        ]
        .into_iter()
        .map(|(id, currency)| {
            (
                StyleId::parse(id).unwrap(),
                StyleProperties {
                    number: Some(NumberFormat::Currency),
                    decimals: Some(2),
                    currency: Some(currency.to_owned()),
                    ..StyleProperties::default()
                },
            )
        })
        .collect::<Vec<_>>();
        let source = Workbook {
            styles: currency_properties
                .iter()
                .map(|(id, properties)| Style {
                    id: id.clone(),
                    properties: properties.clone(),
                    origin: None,
                })
                .collect(),
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![vec![
                                Cell::new(Value::Number(12.34)),
                                Cell::new(Value::Number(56.78)),
                                Cell::new(Value::Number(90.12)),
                            ]],
                        )
                        .unwrap(),
                    ),
                    SheetItem::Apply(Apply {
                        target: ApplyTarget::Range(Range::parse("A1").unwrap()),
                        styles: vec![currency_properties[0].0.clone()],
                        origin: None,
                    }),
                    SheetItem::Apply(Apply {
                        target: ApplyTarget::Range(Range::parse("B1").unwrap()),
                        styles: vec![currency_properties[1].0.clone()],
                        origin: None,
                    }),
                    SheetItem::Apply(Apply {
                        target: ApplyTarget::Range(Range::parse("C1").unwrap()),
                        styles: vec![currency_properties[2].0.clone()],
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };

        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let styles_xml = package_text(&exported.value, "xl/styles.xml");
        for currency in ["KWD", "XCG", "ZWG"] {
            assert!(
                styles_xml.contains(&format!("formatCode=\"[$-{currency}]#,##0.00\"")),
                "missing {currency} format in {styles_xml}"
            );
        }
        let imported = import_xlsx(&exported.value, ConversionLimits::default()).unwrap();

        for (_, properties) in currency_properties {
            assert!(
                imported
                    .value
                    .styles
                    .iter()
                    .any(|style| style.properties == properties),
                "missing imported {properties:?}"
            );
        }
    }

    /// Marksheet decodes a CRLF inside a quoted field to one LF, so a CR that
    /// reached the model could never round-trip.
    #[test]
    fn in_cell_line_breaks_normalize_to_line_feed() {
        assert_eq!(normalize_cell_text("a\r\nb"), "a\nb");
        assert_eq!(normalize_cell_text("a\rb"), "a\nb");
        assert_eq!(normalize_cell_text("a\nb"), "a\nb");
        assert!(matches!(normalize_cell_text("plain"), Cow::Borrowed(_)));
    }

    /// Every worksheet Excel has written since 2010 carries `x14ac:dyDescent`
    /// on its rows under `mc:Ignorable="x14ac"`. Honouring that declaration is
    /// what keeps ordinary Office output importable.
    #[test]
    fn ignorable_markup_compatibility_attributes_do_not_reject_the_part() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let sheet = package_text(&exported.value, "xl/worksheets/sheet1.xml");
        let patched = sheet
            .replacen(
                "<worksheet ",
                "<worksheet xmlns:mc=\"http://schemas.openxmlformats.org/markup-compatibility/2006\" \
                 mc:Ignorable=\"x14ac\" \
                 xmlns:x14ac=\"http://schemas.microsoft.com/office/spreadsheetml/2009/9/ac\" ",
                1,
            )
            .replace("<row ", "<row x14ac:dyDescent=\"0.25\" ");
        assert_ne!(patched, sheet);
        let bytes = rewrite_package(
            &exported.value,
            &[("xl/worksheets/sheet1.xml", &patched)],
            &[],
        );
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert_eq!(imported.value.sheets.len(), 1);
    }

    #[test]
    fn a_workbook_with_only_non_worksheet_sheets_is_rejected() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let relationships = package_text(&exported.value, "xl/_rels/workbook.xml.rels")
            .replace("/worksheet\"", "/chartsheet\"");
        let bytes = rewrite_package(
            &exported.value,
            &[("xl/_rels/workbook.xml.rels", &relationships)],
            &[],
        );

        let error = import_xlsx(&bytes, ConversionLimits::default()).unwrap_err();
        assert_eq!(error.error.code, ConvertErrorCode::UnsupportedPackage);
        assert!(error.error.message.contains("no worksheet"));
    }

    /// `mc:Choice` requires an extension namespace this importer does not
    /// implement, so the `mc:Fallback` body is the content that applies.
    #[test]
    fn alternate_content_keeps_the_fallback_and_drops_the_choice() {
        let prepared = prepare_consumed_part(
            br#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006"><mc:AlternateContent><mc:Choice Requires="x15"><chosen/></mc:Choice><mc:Fallback><kept/></mc:Fallback></mc:AlternateContent></workbook>"#,
            "xl/workbook.xml",
        )
        .unwrap();
        let text = String::from_utf8(prepared.bytes.into_owned()).unwrap();
        assert!(text.contains("<kept/>"), "{text}");
        assert!(!text.contains("<chosen/>"), "{text}");
        assert!(prepared.dropped_markup_compatibility);
    }

    #[test]
    fn alternate_content_preserves_bindings_declared_on_unwrapped_wrappers() {
        let prepared = prepare_consumed_part(
            br#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006"><mc:AlternateContent><mc:Fallback xmlns:s="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><s:kept/></mc:Fallback></mc:AlternateContent></workbook>"#,
            "xl/workbook.xml",
        )
        .unwrap();
        let text = String::from_utf8(prepared.bytes.into_owned()).unwrap();
        assert!(text.contains("<s:kept xmlns:s="), "{text}");
        validate_consumed_part_namespaces(text.as_bytes(), "xl/workbook.xml").unwrap();
    }

    #[test]
    fn process_content_unwraps_ignorable_elements_and_keeps_their_children() {
        let prepared = prepare_consumed_part(
            br#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" xmlns:x="urn:example" mc:Ignorable="x" mc:ProcessContent="x:wrapper"><x:wrapper><sheetData/></x:wrapper><x:dropped><cols/></x:dropped></worksheet>"#,
            "xl/worksheets/sheet1.xml",
        )
        .unwrap();
        let text = String::from_utf8(prepared.bytes.into_owned()).unwrap();
        assert!(text.contains("<sheetData"), "{text}");
        assert!(!text.contains("x:wrapper"), "{text}");
        assert!(!text.contains("<cols"), "{text}");
        validate_consumed_part_namespaces(text.as_bytes(), "xl/worksheets/sheet1.xml").unwrap();
    }

    /// Real files place `x15:workbookPr` inside `extLst`. A local-name parser
    /// would otherwise read it as the workbook's own `workbookPr` and take its
    /// date system from an extension element.
    #[test]
    fn extension_list_subtree_cannot_reach_the_local_name_parsers() {
        let prepared = prepare_consumed_part(
            br#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><workbookPr date1904="false"/><extLst><ext uri="{GUID}" xmlns:x15="http://schemas.microsoft.com/office/spreadsheetml/2010/11/main"><x15:workbookPr date1904="true"/></ext></extLst></workbook>"#,
            "xl/workbook.xml",
        )
        .unwrap();
        let text = String::from_utf8(prepared.bytes.into_owned()).unwrap();
        assert!(!text.contains("x15:workbookPr"), "{text}");
        assert!(!text.contains("date1904=\"true\""), "{text}");
        assert!(text.contains("date1904=\"false\""), "{text}");
        assert!(prepared.dropped_extension_list);
    }

    /// A part with no extension content is reused verbatim rather than rewritten.
    #[test]
    fn parts_without_extension_content_are_not_rewritten() {
        let source = br#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData/></worksheet>"#;
        let prepared = prepare_consumed_part(source, "xl/worksheets/sheet1.xml").unwrap();
        assert!(matches!(prepared.bytes, Cow::Borrowed(_)));
        assert!(!prepared.dropped_extension_list);
        assert!(!prepared.dropped_markup_compatibility);
    }

    /// Explicit directory records are ordinary ZIP entries that Java's writer,
    /// and therefore Apache POI, emits alongside the real parts.
    #[test]
    fn explicit_zip_directory_entries_are_skipped() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let mut archive = ZipArchive::new(Cursor::new(exported.value.clone())).unwrap();
        let mut parts = Vec::new();
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).unwrap();
            let mut content = Vec::new();
            entry.read_to_end(&mut content).unwrap();
            parts.push((entry.name().to_owned(), content));
        }
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::DEFAULT.compression_method(CompressionMethod::Stored);
        writer.add_directory("xl/", options).unwrap();
        writer.add_directory("xl/worksheets/", options).unwrap();
        for (name, content) in parts {
            writer.start_file(name, options).unwrap();
            writer.write_all(&content).unwrap();
        }
        let bytes = writer.finish().unwrap().into_inner();
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert_eq!(imported.value.sheets.len(), 1);
    }

    /// A name left pointing at a deleted range keeps its `#REF!` target in the
    /// file, which is ordinary workbook state rather than a broken package.
    #[test]
    fn defined_name_targeting_a_deleted_reference_is_dropped_not_fatal() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let workbook = package_text(&exported.value, "xl/workbook.xml").replace(
            "</sheets>",
            "</sheets><definedNames><definedName name=\"stale\">#REF!$A$1</definedName></definedNames>",
        );
        let bytes = rewrite_package(&exported.value, &[("xl/workbook.xml", &workbook)], &[]);
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert!(imported.value.names.is_empty());
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("deleted reference"))
        }));
    }

    #[test]
    fn style_identifiers_are_stable_across_an_export_import_round_trip() {
        // The ordinary Excel shape: a default font at cellXfs[0] and one real
        // style. Identifiers must number the styles the import declares, not
        // echo raw cellXfs ordinals, because the exporter emits an explicit
        // default format first and ordinal-derived names would shift by one on
        // every pass, so the same workbook would never round-trip byte-stably.
        let style_id_ = StyleId::parse("emphasis").unwrap();
        let source = Workbook {
            styles: vec![Style {
                id: style_id_.clone(),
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
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![vec![Cell::new(Value::Number(1.0))]],
                        )
                        .unwrap(),
                    ),
                    SheetItem::Apply(Apply {
                        target: ApplyTarget::Range(Range::parse("A1").unwrap()),
                        styles: vec![style_id_],
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };
        let first = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let a = import_xlsx(&first.value, ConversionLimits::default()).unwrap();
        let second = export_xlsx(&a.value, ConversionLimits::default()).unwrap();
        let b = import_xlsx(&second.value, ConversionLimits::default()).unwrap();
        assert_eq!(
            a.value
                .styles
                .iter()
                .map(|s| s.id.clone())
                .collect::<Vec<_>>(),
            b.value
                .styles
                .iter()
                .map(|s| s.id.clone())
                .collect::<Vec<_>>(),
        );
        assert_eq!(a.value.sheets, b.value.sheets);
    }

    #[test]
    fn imported_style_ids_deduplicate_and_use_the_export_order() {
        let bold = StyleProperties {
            bold: Some(true),
            ..StyleProperties::default()
        };
        let italic = StyleProperties {
            italic: Some(true),
            ..StyleProperties::default()
        };
        // The raw cellXfs sequence deliberately puts the style first used at
        // a cell last and repeats it. OOXML permits both arrangements; they
        // must not leak into Marksheet's public style identifiers.
        let mut interner =
            ImportedStyleInterner::new(vec![italic.clone(), bold.clone(), bold.clone()]);
        assert_eq!(
            interner.intern(2, "xl/styles.xml").unwrap(),
            Some(style_id(2).unwrap())
        );
        assert_eq!(
            interner.intern(0, "xl/styles.xml").unwrap(),
            Some(style_id(0).unwrap())
        );
        assert_eq!(
            interner.intern(1, "xl/styles.xml").unwrap(),
            Some(style_id(1).unwrap())
        );

        let (styles, identifiers) = interner.finish("xl/styles.xml").unwrap();
        let mut expected = vec![bold, italic];
        expected.sort_by_cached_key(|style| super::super::export::style_sort_key(style).unwrap());
        assert_eq!(
            styles
                .iter()
                .map(|style| style.properties.clone())
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(styles.len(), 2);
        assert_eq!(
            identifiers[&style_id(1).unwrap()],
            identifiers[&style_id(2).unwrap()]
        );
        assert_ne!(
            identifiers[&style_id(0).unwrap()],
            identifiers[&style_id(1).unwrap()]
        );
    }

    #[test]
    fn duplicate_out_of_order_cell_xfs_round_trip_with_canonical_style_ids() {
        let bold = StyleId::parse("bold").unwrap();
        let italic = StyleId::parse("italic").unwrap();
        let source = Workbook {
            styles: vec![
                Style {
                    id: bold.clone(),
                    properties: StyleProperties {
                        bold: Some(true),
                        ..StyleProperties::default()
                    },
                    origin: None,
                },
                Style {
                    id: italic.clone(),
                    properties: StyleProperties {
                        italic: Some(true),
                        ..StyleProperties::default()
                    },
                    origin: None,
                },
            ],
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![vec![
                                Cell::new(Value::Number(1.0)),
                                Cell::new(Value::Number(2.0)),
                            ]],
                        )
                        .unwrap(),
                    ),
                    SheetItem::Apply(Apply {
                        target: ApplyTarget::Range(Range::parse("A1").unwrap()),
                        styles: vec![italic],
                        origin: None,
                    }),
                    SheetItem::Apply(Apply {
                        target: ApplyTarget::Range(Range::parse("B1").unwrap()),
                        styles: vec![bold],
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let styles = package_text(&exported.value, "xl/styles.xml");
        let xfs_start = styles.find("<cellXfs ").unwrap();
        let xfs_end = styles[xfs_start..]
            .find("</cellXfs>")
            .map(|offset| xfs_start + offset + "</cellXfs>".len())
            .unwrap();
        let xfs = &styles[xfs_start..xfs_end];
        let mut records = Vec::new();
        let mut remaining = xfs;
        while let Some(start) = remaining.find("<xf") {
            let end = remaining[start..]
                .find("/>")
                .map(|offset| start + offset + 2)
                .expect("the exported test cell formats are self-closing");
            records.push(remaining[start..end].to_owned());
            remaining = &remaining[end..];
        }
        assert_eq!(records.len(), 3);
        // The raw sequence is default + A + B + duplicate A, while the first
        // cell uses B and the next uses duplicate A. This is valid OOXML but
        // must not determine the public Marksheet IDs.
        let replacement = format!(
            "<cellXfs count=\"4\">{}{}</cellXfs>",
            records[0],
            [
                records[1].as_str(),
                records[2].as_str(),
                records[1].as_str()
            ]
            .concat()
        );
        let styles = format!(
            "{}{}{}",
            &styles[..xfs_start],
            replacement,
            &styles[xfs_end..]
        );
        let worksheet = set_cell_style(
            set_cell_style(
                package_text(&exported.value, "xl/worksheets/sheet1.xml"),
                "A1",
                2,
            ),
            "B1",
            3,
        );
        let bytes = rewrite_package(
            &exported.value,
            &[
                ("xl/styles.xml", &styles),
                ("xl/worksheets/sheet1.xml", &worksheet),
            ],
            &[],
        );

        let first = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert_eq!(first.value.styles.len(), 2);
        assert_eq!(
            first
                .value
                .styles
                .iter()
                .map(|style| style.id.clone())
                .collect::<Vec<_>>(),
            vec![style_id(0).unwrap(), style_id(1).unwrap()]
        );
        let reexported = export_xlsx(&first.value, ConversionLimits::default()).unwrap();
        let second = import_xlsx(&reexported.value, ConversionLimits::default()).unwrap();
        assert_eq!(
            marksheet_syntax::serialize_workbook(&first.value).unwrap(),
            marksheet_syntax::serialize_workbook(&second.value).unwrap()
        );
    }

    #[test]
    fn a_plain_default_font_is_reported_once_not_applied_per_cell() {
        // Every mainstream writer emits cellXfs[0] restating the default font
        // (Calibri 11). That is the document's base appearance, not per-record
        // styling: it must not become an explicit style on every cell, and the
        // unrepresented default font is reported once at the part.
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let styles = package_text(&exported.value, "xl/styles.xml").replacen(
            "<font>",
            "<font><sz val=\"11\"/>",
            1,
        );
        let bytes = rewrite_package(&exported.value, &[("xl/styles.xml", &styles)], &[]);
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert!(
            imported.value.sheets[0]
                .items
                .iter()
                .all(|item| !matches!(item, SheetItem::Apply(_))),
            "{:?}",
            imported.value.sheets[0].items
        );
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "core_styles"
                && outcome.outcome == crate::FeatureOutcome::Approximated
                && outcome.locations.contains(&ConversionLocation::Xlsx {
                    part: "xl/styles.xml".to_owned(),
                    reference: Some("fonts[0]".to_owned()),
                })
        }));
    }

    #[test]
    fn exported_workbook_imports_with_scalar_semantics() {
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        Coordinate::parse("B2").unwrap(),
                        vec![vec![
                            Cell::new(Value::Text(String::new())),
                            Cell::new(Value::Blank),
                            Cell::new(Value::Boolean(true)),
                        ]],
                    )
                    .unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        };
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let imported = import_xlsx(&exported.value, ConversionLimits::default()).unwrap();
        let values: Vec<_> = imported.value.sheets[0]
            .items
            .iter()
            .filter_map(|item| match item {
                SheetItem::Block(block) => Some(block.cells[0][0].value.clone()),
                _ => None,
            })
            .collect();
        assert!(values.contains(&Value::Text(String::new())));
        assert!(values.contains(&Value::Blank));
        assert!(values.contains(&Value::Boolean(true)));
    }

    #[test]
    fn formulas_follow_derived_ids_for_quoted_sheet_labels() {
        let source = Workbook {
            sheets: vec![
                Sheet {
                    id: SheetId::parse("input_data").unwrap(),
                    label: "Input Sheet's Data".to_owned(),
                    items: vec![SheetItem::Block(
                        Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![vec![Cell::new(Value::Number(7.0))]],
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
                                FormulaSource::new("=input_data!A1").unwrap(),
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
        let imported = import_xlsx(&exported.value, ConversionLimits::default()).unwrap();
        assert_eq!(
            imported.value.sheets[0].id,
            SheetId::parse("input_sheet_s_data").unwrap()
        );
        let formula = imported.value.sheets[1]
            .items
            .iter()
            .find_map(|item| match item {
                SheetItem::Block(block) => match &block.cells[0][0].value {
                    Value::Formula(formula) => Some(formula.as_str()),
                    _ => None,
                },
                _ => None,
            })
            .unwrap();
        assert_eq!(formula, "=input_sheet_s_data!A1");
    }

    #[test]
    fn table_calculated_column_round_trips_as_fill() {
        let table_id = TableId::parse("sales").unwrap();
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Table(Table {
                        id: table_id.clone(),
                        block: Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![
                                vec![
                                    Cell::new(Value::Text("Amount".to_owned())),
                                    Cell::new(Value::Text("Total".to_owned())),
                                ],
                                vec![Cell::new(Value::Number(2.0)), Cell::new(Value::Blank)],
                                vec![Cell::new(Value::Number(3.0)), Cell::new(Value::Blank)],
                            ],
                        )
                        .unwrap(),
                        origin: None,
                    }),
                    SheetItem::Fill(Fill {
                        target: FillTarget::TableColumn {
                            table: table_id,
                            header: "Total".to_owned(),
                        },
                        formula: FormulaSource::new("=[@Amount]*2").unwrap(),
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };

        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        assert!(exported.report.is_lossless());
        let imported = import_xlsx(&exported.value, ConversionLimits::default()).unwrap();
        let items = &imported.value.sheets[0].items;
        let table = items
            .iter()
            .find_map(|item| match item {
                SheetItem::Table(table) => Some(table),
                _ => None,
            })
            .unwrap();
        assert_eq!(table.block.cells[1][1].value, Value::Blank);
        assert_eq!(table.block.cells[2][1].value, Value::Blank);
        let fill = items
            .iter()
            .find_map(|item| match item {
                SheetItem::Fill(fill) => Some(fill),
                _ => None,
            })
            .unwrap();
        assert_eq!(fill.formula.as_str(), "=[@Amount]*2");
        assert!(matches!(
            &fill.target,
            FillTarget::TableColumn { table, header }
                if table.as_str() == "sales" && header == "Total"
        ));
    }

    #[test]
    fn escaped_structured_headers_survive_formula_fill_name_and_calculation_round_trip() {
        let table_id = TableId::parse("sales").unwrap();
        let source = Workbook {
            names: vec![Name {
                id: NameId::parse("items").unwrap(),
                target: NameTarget::TableColumn {
                    table: table_id.clone(),
                    header: "#Items".to_owned(),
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
                                vec![
                                    Cell::new(Value::Text("#Items".to_owned())),
                                    Cell::new(Value::Text("Total".to_owned())),
                                ],
                                vec![Cell::new(Value::Number(5.0)), Cell::new(Value::Blank)],
                            ],
                        )
                        .unwrap(),
                        origin: None,
                    }),
                    SheetItem::Fill(Fill {
                        target: FillTarget::TableColumn {
                            table: table_id,
                            header: "Total".to_owned(),
                        },
                        formula: FormulaSource::new("=[@#Items]").unwrap(),
                        origin: None,
                    }),
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("C1").unwrap(),
                            vec![vec![Cell::new(Value::Formula(
                                FormulaSource::new("=SUM(sales[#Items])").unwrap(),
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
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml");
        let table = package_text(&exported.value, "xl/tables/table1.xml");
        let workbook = package_text(&exported.value, "xl/workbook.xml");
        assert!(
            worksheet.contains("<f>SUM(sales['#Items])</f>"),
            "{worksheet}"
        );
        assert!(
            table.contains("<calculatedColumnFormula>[@'#Items]</calculatedColumnFormula>"),
            "{table}"
        );
        assert!(
            workbook.contains("<definedName name=\"items\">sales['#Items]</definedName>"),
            "{workbook}"
        );

        let imported = import_xlsx(&exported.value, ConversionLimits::default()).unwrap();
        assert!(
            !imported.report.outcomes().iter().any(|outcome| {
                outcome.feature == "portable_formulas"
                    && outcome.outcome != crate::FeatureOutcome::Exact
            }),
            "{:?}",
            imported.report.outcomes()
        );
        assert_eq!(
            imported_cell_value(&imported.value, "data", "C1"),
            &Value::Formula(FormulaSource::new("=SUM(sales[#Items])").unwrap())
        );
        assert!(imported.value.names.iter().any(|name| {
            matches!(
                &name.target,
                NameTarget::TableColumn { table, header }
                    if table.as_str() == "sales" && header == "#Items"
            )
        }));
        assert!(imported.value.sheets[0].items.iter().any(|item| {
            matches!(
                item,
                SheetItem::Fill(Fill {
                    target: FillTarget::TableColumn { table, header },
                    formula,
                    ..
                }) if table.as_str() == "sales" && header == "Total" && formula.as_str() == "=[@#Items]"
            )
        }));
        let marksheet = marksheet_syntax::serialize_workbook(&imported.value).unwrap();
        assert!(
            !marksheet_syntax::parse(&marksheet).has_errors(),
            "{}",
            String::from_utf8_lossy(&marksheet)
        );
        let engine = ReferenceCalcEngine;
        let mut calculation = engine
            .prepare(&imported.value, CalcLimits::default())
            .calculation
            .expect("escaped selector workbook prepares cleanly");
        let calculated = engine.calculate(
            &mut calculation,
            &CalculationRequest::new(SheetId::parse("data").unwrap(), Range::parse("C1").unwrap()),
        );
        assert_eq!(calculated.cells[0].value, CalcValue::Number(5.0));

        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        assert!(
            package_text(&reexported.value, "xl/worksheets/sheet1.xml")
                .contains("<f>SUM(sales['#Items])</f>")
        );
        assert!(
            package_text(&reexported.value, "xl/tables/table1.xml")
                .contains("<calculatedColumnFormula>[@'#Items]</calculatedColumnFormula>")
        );
        assert!(
            package_text(&reexported.value, "xl/workbook.xml")
                .contains("<definedName name=\"items\">sales['#Items]</definedName>")
        );
    }

    #[test]
    fn nested_structured_name_targets_preserve_literal_ref_and_bang_headers() {
        let table_id = TableId::parse("sales").unwrap();
        let source = Workbook {
            names: vec![
                Name {
                    id: NameId::parse("literal_ref").unwrap(),
                    target: NameTarget::TableColumn {
                        table: table_id.clone(),
                        header: "#REF!".to_owned(),
                    },
                    origin: None,
                },
                Name {
                    id: NameId::parse("bang").unwrap(),
                    target: NameTarget::TableColumn {
                        table: table_id.clone(),
                        header: "Hello!".to_owned(),
                    },
                    origin: None,
                },
            ],
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Table(Table {
                    id: table_id,
                    block: Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![
                            vec![
                                Cell::new(Value::Text("#REF!".to_owned())),
                                Cell::new(Value::Text("Hello!".to_owned())),
                            ],
                            vec![Cell::new(Value::Number(1.0)), Cell::new(Value::Number(2.0))],
                        ],
                    )
                    .unwrap(),
                    origin: None,
                })],
                origin: None,
            }],
            ..Workbook::default()
        };

        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let workbook = package_text(&exported.value, "xl/workbook.xml");
        assert!(workbook.contains("sales['#REF!]"), "{workbook}");
        assert!(workbook.contains("sales[Hello!]"), "{workbook}");
        let imported = import_xlsx(&exported.value, ConversionLimits::default()).unwrap();
        for (id, header) in [("literal_ref", "#REF!"), ("bang", "Hello!")] {
            assert!(imported.value.names.iter().any(|name| {
                matches!(
                    &name.target,
                    NameTarget::TableColumn { table, header: target_header }
                        if name.id.as_str() == id && table.as_str() == "sales" && target_header == header
                )
            }), "{id}: {:?}", imported.value.names);
        }
    }

    #[test]
    fn nested_excel_selectors_round_trip_formula_fill_and_name_targets() {
        let table_id = TableId::parse("sales").unwrap();
        let source = Workbook {
            names: vec![Name {
                id: NameId::parse("commission").unwrap(),
                target: NameTarget::TableColumn {
                    table: table_id.clone(),
                    header: "% Commission".to_owned(),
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
                                vec![
                                    Cell::new(Value::Text("% Commission".to_owned())),
                                    Cell::new(Value::Text("Total".to_owned())),
                                ],
                                vec![Cell::new(Value::Number(5.0)), Cell::new(Value::Blank)],
                            ],
                        )
                        .unwrap(),
                        origin: None,
                    }),
                    SheetItem::Fill(Fill {
                        target: FillTarget::TableColumn {
                            table: table_id,
                            header: "Total".to_owned(),
                        },
                        formula: FormulaSource::new("=[@% Commission]").unwrap(),
                        origin: None,
                    }),
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("C1").unwrap(),
                            vec![vec![Cell::new(Value::Formula(
                                FormulaSource::new("=SUM(sales[% Commission])").unwrap(),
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
        assert!(
            package_text(&exported.value, "xl/worksheets/sheet1.xml")
                .contains("<f>SUM(sales[% Commission])</f>")
        );
        assert!(
            package_text(&exported.value, "xl/tables/table1.xml")
                .contains("<calculatedColumnFormula>[@[% Commission]]</calculatedColumnFormula>")
        );
        assert!(package_text(&exported.value, "xl/workbook.xml").contains("sales[% Commission]"));

        let imported = import_xlsx(&exported.value, ConversionLimits::default()).unwrap();
        assert_eq!(
            imported_cell_value(&imported.value, "data", "C1"),
            &Value::Formula(FormulaSource::new("=SUM(sales[% Commission])").unwrap())
        );
        assert!(imported.value.names.iter().any(|name| {
            matches!(
                &name.target,
                NameTarget::TableColumn { table, header }
                    if name.id.as_str() == "commission" && table.as_str() == "sales" && header == "% Commission"
            )
        }));
        assert!(imported.value.sheets[0].items.iter().any(|item| {
            matches!(item, SheetItem::Fill(Fill { formula, .. }) if formula.as_str() == "=[@% Commission]")
        }));
    }

    #[test]
    fn ambiguous_escaped_structured_header_uses_cached_formula_recovery() {
        let table_id = TableId::parse("sales").unwrap();
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Table(Table {
                        id: table_id,
                        block: Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![
                                vec![Cell::new(Value::Text("#Items".to_owned()))],
                                vec![Cell::new(Value::Number(5.0))],
                            ],
                        )
                        .unwrap(),
                        origin: None,
                    }),
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("C1").unwrap(),
                            vec![vec![Cell::new(Value::Formula(
                                FormulaSource::new("=SUM(sales[#Items])").unwrap(),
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
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml").replace(
            "<f>SUM(sales['#Items])</f>",
            "<f>SUM(sales['#Data])</f><v>123</v>",
        );
        let package = rewrite_package(
            &exported.value,
            &[("xl/worksheets/sheet1.xml", &worksheet)],
            &[],
        );

        let imported = import_xlsx(&package, ConversionLimits::default()).unwrap();
        assert_eq!(
            imported_cell_value(&imported.value, "data", "C1"),
            &Value::Number(123.0)
        );
        let location = ConversionLocation::cell(
            SheetId::parse("data").unwrap(),
            Coordinate::parse("C1").unwrap(),
        );
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "portable_formulas"
                && outcome.formula == Some(FormulaDisposition::Replaced)
                && outcome.locations == [location.clone()]
                && outcome.detail.as_deref().is_some_and(|detail| {
                    detail.contains("unrepresentable Excel structured-reference selector")
                })
        }));
    }

    #[test]
    fn post_translation_formula_growth_is_a_resource_limit_not_a_cached_fallback() {
        let sheet = SheetId::parse("data").unwrap();
        let coordinate = Coordinate::parse("A1").unwrap();
        let names = BTreeMap::from([(
            "thing".to_owned(),
            NameId::parse("a_much_longer_name").unwrap(),
        )]);
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let error = cell_value(
            None,
            "99",
            true,
            "Thing+sales['#Data]",
            true,
            None,
            "",
            &StyleProperties::default(),
            &[],
            &sheet,
            FormulaNames {
                sheets: &NO_SHEET_LABELS,
                names: &names,
                local_names: &NO_DEFINED_NAMES,
                qualified_local_names: &NO_QUALIFIED_LOCAL_NAMES,
                generated_name_spellings: &NO_GENERATED_LOCAL_NAMES,
                bare_table_names: &NO_TABLE_NAMES,
            },
            false,
            coordinate,
            "xl/worksheets/sheet1.xml",
            ConversionLimits {
                max_string_bytes: 5,
                ..ConversionLimits::default()
            },
            &mut report,
        )
        .unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::ResourceLimit);
        assert!(error.message.contains("translated formula"), "{error:?}");
        assert!(report.outcomes().is_empty());
    }

    #[test]
    fn calculated_column_plain_structured_selectors_are_lowered_not_promoted_to_fills() {
        let table_id = TableId::parse("sales").unwrap();
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Table(Table {
                        id: table_id.clone(),
                        block: Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![
                                vec![
                                    Cell::new(Value::Text("Amount".to_owned())),
                                    Cell::new(Value::Text("Total".to_owned())),
                                ],
                                vec![Cell::new(Value::Number(2.0)), Cell::new(Value::Blank)],
                                vec![Cell::new(Value::Number(3.0)), Cell::new(Value::Blank)],
                            ],
                        )
                        .unwrap(),
                        origin: None,
                    }),
                    SheetItem::Fill(Fill {
                        target: FillTarget::TableColumn {
                            table: table_id,
                            header: "Total".to_owned(),
                        },
                        formula: FormulaSource::new("=[@Amount]*2").unwrap(),
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let table = package_text(&exported.value, "xl/tables/table1.xml")
            .replace("[@Amount]*2", "IFERROR(sales[Amount],7)");
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml")
            .replace("[@Amount]*2", "IFERROR(sales[Amount],7)");
        let package = rewrite_package(
            &exported.value,
            &[
                ("xl/tables/table1.xml", &table),
                ("xl/worksheets/sheet1.xml", &worksheet),
            ],
            &[],
        );

        let imported = import_xlsx(&package, ConversionLimits::default()).unwrap();
        assert!(
            !imported.value.sheets[0]
                .items
                .iter()
                .any(|item| matches!(item, SheetItem::Fill(_))),
            "ambiguous Excel column selectors must not become Marksheet fills"
        );
        let table = imported.value.sheets[0]
            .items
            .iter()
            .find_map(|item| match item {
                SheetItem::Table(table) => Some(table),
                _ => None,
            })
            .expect("retained table");
        for (row, coordinate) in [(1, "B2"), (2, "B3")] {
            assert_eq!(
                table.block.cells[row][1].value,
                Value::Formula(FormulaSource::new("=IFERROR(#REF!,7)").unwrap()),
                "{coordinate} must not retain range semantics"
            );
            let location = ConversionLocation::cell(
                SheetId::parse("data").unwrap(),
                Coordinate::parse(coordinate).unwrap(),
            );
            let outcomes = formula_outcomes_at(&imported.report, &location);
            assert_eq!(outcomes.len(), 1, "{coordinate}: {outcomes:?}");
            assert!(
                outcomes[0]
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("implicit intersection"))
            );
        }
        let table_location = xlsx_location("xl/tables/table1.xml", Some("Total"));
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "portable_formulas"
                && outcome.formula == Some(FormulaDisposition::Replaced)
                && outcome.locations.contains(&table_location)
                && outcome
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("implicit-intersection"))
        }));
    }

    #[test]
    fn calculated_column_bare_selectors_are_lowered_node_by_node() {
        let table_id = TableId::parse("sales").unwrap();
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Table(Table {
                        id: table_id.clone(),
                        block: Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![
                                vec![
                                    Cell::new(Value::Text("Amount".to_owned())),
                                    Cell::new(Value::Text("Total".to_owned())),
                                ],
                                vec![Cell::new(Value::Number(2.0)), Cell::new(Value::Blank)],
                                vec![Cell::new(Value::Number(3.0)), Cell::new(Value::Blank)],
                            ],
                        )
                        .unwrap(),
                        origin: None,
                    }),
                    SheetItem::Fill(Fill {
                        target: FillTarget::TableColumn {
                            table: table_id,
                            header: "Total".to_owned(),
                        },
                        formula: FormulaSource::new("=[@Amount]*2").unwrap(),
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let table = package_text(&exported.value, "xl/tables/table1.xml")
            .replace("[@Amount]*2", "IFERROR(sales[Amount]+A2,7)");
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml")
            .replacen("<f>[@Amount]*2</f>", "<f>IFERROR([Amount]+A2,7)</f>", 1)
            .replacen("<f>[@Amount]*2</f>", "<f t=\"shared\" si=\"1\"/>", 1);
        let package = rewrite_package(
            &exported.value,
            &[
                ("xl/tables/table1.xml", &table),
                ("xl/worksheets/sheet1.xml", &worksheet),
            ],
            &[],
        );

        let imported = import_xlsx(&package, ConversionLimits::default()).unwrap();
        assert!(
            !imported.value.sheets[0]
                .items
                .iter()
                .any(|item| matches!(item, SheetItem::Fill(_)))
        );
        let table = imported.value.sheets[0]
            .items
            .iter()
            .find_map(|item| match item {
                SheetItem::Table(table) => Some(table),
                _ => None,
            })
            .expect("retained table");
        for (row, expected) in [(1, "=IFERROR(#REF!+A2,7)"), (2, "=IFERROR(#REF!+A3,7)")] {
            assert_eq!(
                table.block.cells[row][1].value,
                Value::Formula(FormulaSource::new(expected).unwrap()),
                "bare selector must retain IFERROR and its row-relative A1 reference"
            );
        }
    }

    #[test]
    fn wide_implicit_intersection_columns_reconcile_report_evidence_once_per_body_cell() {
        let table_id = TableId::parse("sales").unwrap();
        let mut cells = vec![vec![
            Cell::new(Value::Text("Amount".to_owned())),
            Cell::new(Value::Text("Total2".to_owned())),
            Cell::new(Value::Text("Total3".to_owned())),
        ]];
        for amount in 1..=64 {
            cells.push(vec![
                Cell::new(Value::Number(f64::from(amount))),
                Cell::new(Value::Blank),
                Cell::new(Value::Blank),
            ]);
        }
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Table(Table {
                        id: table_id.clone(),
                        block: Block::new(Coordinate::parse("A1").unwrap(), cells).unwrap(),
                        origin: None,
                    }),
                    SheetItem::Fill(Fill {
                        target: FillTarget::TableColumn {
                            table: table_id.clone(),
                            header: "Total2".to_owned(),
                        },
                        formula: FormulaSource::new("=[@Amount]*2").unwrap(),
                        origin: None,
                    }),
                    SheetItem::Fill(Fill {
                        target: FillTarget::TableColumn {
                            table: table_id,
                            header: "Total3".to_owned(),
                        },
                        formula: FormulaSource::new("=[@Amount]*3").unwrap(),
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let table = package_text(&exported.value, "xl/tables/table1.xml")
            .replace("[@Amount]*2", "sales[Amount]*2")
            .replace("[@Amount]*3", "sales[Amount]*3");
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml")
            .replace("[@Amount]*2", "sales[Amount]*2")
            .replace("[@Amount]*3", "sales[Amount]*3");
        let package = rewrite_package(
            &exported.value,
            &[
                ("xl/tables/table1.xml", &table),
                ("xl/worksheets/sheet1.xml", &worksheet),
            ],
            &[],
        );

        let imported = import_xlsx(&package, ConversionLimits::default()).unwrap();
        assert!(
            !imported.value.sheets[0]
                .items
                .iter()
                .any(|item| matches!(item, SheetItem::Fill(_)))
        );
        for row in 2..=65 {
            for column in ['B', 'C'] {
                let location = ConversionLocation::cell(
                    SheetId::parse("data").unwrap(),
                    Coordinate::parse(&format!("{column}{row}")).unwrap(),
                );
                let outcomes = formula_outcomes_at(&imported.report, &location);
                assert_eq!(outcomes.len(), 1, "{location:?}: {outcomes:?}");
                assert!(
                    outcomes[0]
                        .detail
                        .as_deref()
                        .is_some_and(|detail| detail.contains("implicit intersection"))
                );
            }
        }
    }

    #[test]
    fn many_unsafe_tables_reconcile_report_evidence_once_per_sheet() {
        const TABLE_COUNT: usize = 24;
        let mut items = Vec::new();
        for index in 0..TABLE_COUNT {
            let table = TableId::parse(&format!("sales{index}")).unwrap();
            let anchor = Coordinate::new(1 + u64::try_from(index).unwrap() * 4, 1).unwrap();
            items.push(SheetItem::Table(Table {
                id: table.clone(),
                block: Block::new(
                    anchor,
                    vec![
                        vec![
                            Cell::new(Value::Text("Amount".to_owned())),
                            Cell::new(Value::Text("Total".to_owned())),
                        ],
                        vec![Cell::new(Value::Number(1.0)), Cell::new(Value::Blank)],
                    ],
                )
                .unwrap(),
                origin: None,
            }));
            items.push(SheetItem::Fill(Fill {
                target: FillTarget::TableColumn {
                    table,
                    header: "Total".to_owned(),
                },
                formula: FormulaSource::new("=[@Amount]*2").unwrap(),
                origin: None,
            }));
        }
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items,
                origin: None,
            }],
            ..Workbook::default()
        };
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let mut table_replacements = Vec::new();
        for index in 0..TABLE_COUNT {
            let part = format!("xl/tables/table{}.xml", index + 1);
            let replacement = package_text(&exported.value, &part)
                .replace("[@Amount]*2", &format!("sales{index}[Amount]*2"));
            table_replacements.push((part, replacement));
        }
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml")
            .replace("[@Amount]*2", "[Amount]*2");
        let mut replacements: Vec<_> = table_replacements
            .iter()
            .map(|(part, replacement)| (part.as_str(), replacement.as_str()))
            .collect();
        replacements.push(("xl/worksheets/sheet1.xml", &worksheet));
        let package = rewrite_package(&exported.value, &replacements, &[]);

        let imported = import_xlsx(&package, ConversionLimits::default()).unwrap();
        assert!(
            !imported.value.sheets[0]
                .items
                .iter()
                .any(|item| matches!(item, SheetItem::Fill(_)))
        );
        for index in 0..TABLE_COUNT {
            let column = 2 + u64::try_from(index).unwrap() * 4;
            let location = ConversionLocation::cell(
                SheetId::parse("data").unwrap(),
                Coordinate::new(column, 2).unwrap(),
            );
            let outcomes = formula_outcomes_at(&imported.report, &location);
            assert_eq!(outcomes.len(), 1, "{location:?}: {outcomes:?}");
            assert!(
                outcomes[0]
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("implicit intersection"))
            );
        }
    }

    #[test]
    fn unsafe_calculated_columns_reconcile_report_evidence_once_per_workbook() {
        const SHEET_COUNT: usize = 8;
        let sheets = (0..SHEET_COUNT)
            .map(|index| {
                let table = TableId::parse(&format!("sales{index}")).unwrap();
                Sheet {
                    id: SheetId::parse(&format!("data_{index}")).unwrap(),
                    label: format!("Data {index}"),
                    items: vec![
                        SheetItem::Table(Table {
                            id: table.clone(),
                            block: Block::new(
                                Coordinate::parse("A1").unwrap(),
                                vec![
                                    vec![
                                        Cell::new(Value::Text("Amount".to_owned())),
                                        Cell::new(Value::Text("Total".to_owned())),
                                    ],
                                    vec![Cell::new(Value::Number(1.0)), Cell::new(Value::Blank)],
                                ],
                            )
                            .unwrap(),
                            origin: None,
                        }),
                        SheetItem::Fill(Fill {
                            target: FillTarget::TableColumn {
                                table,
                                header: "Total".to_owned(),
                            },
                            formula: FormulaSource::new("=[@Amount]*2").unwrap(),
                            origin: None,
                        }),
                    ],
                    origin: None,
                }
            })
            .collect();
        let exported = export_xlsx(
            &Workbook {
                sheets,
                ..Workbook::default()
            },
            ConversionLimits::default(),
        )
        .unwrap();
        let mut owned_replacements = Vec::new();
        for index in 0..SHEET_COUNT {
            let table_part = format!("xl/tables/table{}.xml", index + 1);
            owned_replacements.push((
                table_part,
                package_text(
                    &exported.value,
                    &format!("xl/tables/table{}.xml", index + 1),
                )
                .replace("[@Amount]*2", &format!("sales{index}[Amount]*2")),
            ));
            let worksheet_part = format!("xl/worksheets/sheet{}.xml", index + 1);
            owned_replacements.push((
                worksheet_part.clone(),
                package_text(&exported.value, &worksheet_part).replace("[@Amount]*2", "[Amount]*2"),
            ));
        }
        let replacements: Vec<_> = owned_replacements
            .iter()
            .map(|(part, replacement)| (part.as_str(), replacement.as_str()))
            .collect();
        let package = rewrite_package(&exported.value, &replacements, &[]);

        let imported = import_xlsx(&package, ConversionLimits::default()).unwrap();
        for index in 0..SHEET_COUNT {
            let location = ConversionLocation::cell(
                SheetId::parse(&format!("data_{index}")).unwrap(),
                Coordinate::parse("B2").unwrap(),
            );
            let outcomes = formula_outcomes_at(&imported.report, &location);
            assert_eq!(outcomes.len(), 1, "{location:?}: {outcomes:?}");
            assert!(
                outcomes[0]
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("implicit intersection"))
            );
        }
    }

    #[test]
    fn totals_rows_remain_ordinary_cells_and_never_expand_table_data() {
        let package = totals_row_package();
        let imported = import_xlsx(&package, ConversionLimits::default()).unwrap();
        let items = &imported.value.sheets[0].items;
        let table = items
            .iter()
            .find_map(|item| match item {
                SheetItem::Table(table) => Some(table),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            table.block.footprint().unwrap().range().unwrap(),
            Range::parse("A1:D2").unwrap()
        );
        assert_eq!(table.block.cells.len(), 2);
        assert_eq!(table.block.cells[1][1].value, Value::Number(12.5));
        assert!(items.iter().any(|item| matches!(
            item,
            SheetItem::Fill(Fill {
                target: FillTarget::TableColumn { table, header },
                ..
            }) if table.as_str() == "sales" && header == "Net"
        )));
        assert_eq!(
            imported_cell_value(&imported.value, "data", "D3"),
            &Value::Number(99.0),
            "the totals-row value must not be blanked by the calculated-column fill"
        );
        let totals_coordinate = Coordinate::parse("D3").unwrap();
        assert!(items.iter().any(|item| matches!(
            item,
            SheetItem::Apply(Apply {
                target: ApplyTarget::Range(range),
                ..
            }) if range.contains(totals_coordinate)
        )));
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "table_totals" && outcome.outcome == crate::FeatureOutcome::Omitted
        }));
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "tables"
                && outcome.outcome == crate::FeatureOutcome::Exact
                && outcome
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("totals row(s) remained ordinary cells"))
        }));
        assert!(imported.report.outcomes().iter().all(|outcome| {
            !matches!(
                outcome.feature.as_str(),
                "table_filter_range" | "unsupported_table_attributes"
            )
        }));

        let engine = ReferenceCalcEngine;
        let prepared = engine.prepare(&imported.value, CalcLimits::default());
        assert!(
            prepared.diagnostics.is_empty(),
            "{:?}",
            prepared.diagnostics
        );
        let result = engine.calculate(
            &mut prepared.calculation.unwrap(),
            &CalculationRequest::new(SheetId::parse("data").unwrap(), Range::parse("F1").unwrap()),
        );
        assert_eq!(result.cells[0].value, CalcValue::Number(12.5));

        let marksheet = marksheet_syntax::serialize_workbook(&imported.value).unwrap();
        assert!(!marksheet_syntax::parse(&marksheet).has_errors());
        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        assert!(
            reexported.report.is_lossless(),
            "{:?}",
            reexported.report.outcomes()
        );
        let reimported = import_xlsx(&reexported.value, ConversionLimits::default()).unwrap();
        assert!(
            reimported.report.is_lossless(),
            "{:?}",
            reimported.report.outcomes()
        );
        assert_eq!(
            imported_cell_value(&reimported.value, "data", "D3"),
            &Value::Number(99.0)
        );
        let prepared = engine.prepare(&reimported.value, CalcLimits::default());
        assert!(
            prepared.diagnostics.is_empty(),
            "{:?}",
            prepared.diagnostics
        );
        let result = engine.calculate(
            &mut prepared.calculation.unwrap(),
            &CalculationRequest::new(SheetId::parse("data").unwrap(), Range::parse("F1").unwrap()),
        );
        assert_eq!(result.cells[0].value, CalcValue::Number(12.5));
    }

    #[test]
    fn inert_totals_row_shown_false_is_report_neutral() {
        let exported =
            export_xlsx(&totals_row_source_workbook(), ConversionLimits::default()).unwrap();
        let table = package_text(&exported.value, "xl/tables/table1.xml").replacen(
            "<table ",
            "<table totalsRowShown=\"0\" ",
            1,
        );
        let package = rewrite_package(&exported.value, &[("xl/tables/table1.xml", &table)], &[]);
        let imported = import_xlsx(&package, ConversionLimits::default()).unwrap();
        assert!(
            imported.report.is_lossless(),
            "{:?}",
            imported.report.outcomes()
        );
        assert!(imported.report.outcomes().iter().all(|outcome| {
            !matches!(
                outcome.feature.as_str(),
                "table_totals" | "unsupported_table_attributes"
            )
        }));
    }

    #[test]
    fn totals_count_controls_geometry_even_when_totals_row_shown_is_false() {
        let package = totals_row_package();
        let table = package_text(&package, "xl/tables/table1.xml")
            .replace("totalsRowShown=\"1\"", "totalsRowShown=\"false\"");
        let package = rewrite_package(&package, &[("xl/tables/table1.xml", &table)], &[]);
        let imported = import_xlsx(&package, ConversionLimits::default()).unwrap();
        let table = imported.value.sheets[0]
            .items
            .iter()
            .find_map(|item| match item {
                SheetItem::Table(table) => Some(table),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            table.block.footprint().unwrap().range().unwrap(),
            Range::parse("A1:D2").unwrap()
        );
        assert_eq!(
            imported_cell_value(&imported.value, "data", "D3"),
            &Value::Number(99.0)
        );
        assert!(
            imported
                .report
                .outcomes()
                .iter()
                .any(|outcome| outcome.feature == "table_totals")
        );
    }

    #[test]
    fn package_table_topology_accepts_nonoverlapping_and_totals_tables() {
        let exported = export_xlsx(
            &non_overlapping_tables_workbook(),
            ConversionLimits::default(),
        )
        .unwrap();
        let imported = import_xlsx(&exported.value, ConversionLimits::default()).unwrap();
        assert!(
            imported.report.is_lossless(),
            "{:?}",
            imported.report.outcomes()
        );
        assert_eq!(
            imported.value.sheets[0]
                .items
                .iter()
                .filter(|item| matches!(item, SheetItem::Table(_)))
                .count(),
            2
        );

        let totals = import_xlsx(&totals_row_package(), ConversionLimits::default()).unwrap();
        assert!(
            totals.value.sheets[0]
                .items
                .iter()
                .any(|item| matches!(item, SheetItem::Table(_)))
        );
    }

    #[test]
    fn package_table_topology_rejects_overlapping_table_refs_before_materialization() {
        let exported = export_xlsx(
            &non_overlapping_tables_workbook(),
            ConversionLimits::default(),
        )
        .unwrap();
        let second_table = package_text(&exported.value, "xl/tables/table2.xml");
        let overlapping = second_table.replacen("ref=\"A1:B2\"", "ref=\"C1:D2\"", 1);
        assert_ne!(
            overlapping, second_table,
            "table overlap fixture was not applied"
        );
        let package = rewrite_package(
            &exported.value,
            &[("xl/tables/table2.xml", &overlapping)],
            &[],
        );

        let error = import_xlsx(&package, ConversionLimits::default()).unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::InvalidPackage);
        assert!(error.message.contains("overlaps table"), "{error:?}");
        assert_eq!(
            error.location,
            Some(xlsx_location("xl/tables/table1.xml", Some("costs")))
        );
    }

    #[test]
    fn package_table_topology_rejects_an_overlap_only_in_a_totals_row() {
        let exported = export_xlsx(
            &non_overlapping_tables_workbook(),
            ConversionLimits::default(),
        )
        .unwrap();
        let first_table = package_text(&exported.value, "xl/tables/table1.xml");
        let totals = first_table
            .replacen(
                "<table ",
                "<table totalsRowCount=\"1\" totalsRowShown=\"1\" ",
                1,
            )
            .replacen("ref=\"D1:E2\"", "ref=\"D1:E3\"", 1);
        assert_ne!(
            totals, first_table,
            "totals overlap fixture was not applied"
        );
        let second_table = package_text(&exported.value, "xl/tables/table2.xml");
        let totals_only_overlap = second_table.replacen("ref=\"A1:B2\"", "ref=\"E3:F4\"", 1);
        assert_ne!(
            totals_only_overlap, second_table,
            "totals-only overlap fixture was not applied"
        );
        let package = rewrite_package(
            &exported.value,
            &[
                ("xl/tables/table1.xml", &totals),
                ("xl/tables/table2.xml", &totals_only_overlap),
            ],
            &[],
        );

        let error = import_xlsx(&package, ConversionLimits::default()).unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::InvalidPackage);
        assert!(error.message.contains("overlaps table"), "{error:?}");
        assert_eq!(
            error.location,
            Some(xlsx_location("xl/tables/table2.xml", Some("sales")))
        );
    }

    #[test]
    fn package_table_topology_rejects_duplicate_tablepart_relationship_ids() {
        let exported = export_xlsx(
            &non_overlapping_tables_workbook(),
            ConversionLimits::default(),
        )
        .unwrap();
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml");
        let duplicate = worksheet.replacen(
            "</tableParts>",
            "<tablePart r:id=\"rId1\"/></tableParts>",
            1,
        );
        assert_ne!(
            duplicate, worksheet,
            "duplicate tablePart fixture was not applied"
        );
        let package = rewrite_package(
            &exported.value,
            &[("xl/worksheets/sheet1.xml", &duplicate)],
            &[],
        );

        let error = import_xlsx(&package, ConversionLimits::default()).unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::InvalidPackage);
        assert!(
            error
                .message
                .contains("duplicate tablePart relationship identifier"),
            "{error:?}"
        );
        assert_eq!(
            error.location,
            Some(xlsx_location("xl/worksheets/sheet1.xml", Some("rId1")))
        );
    }

    #[test]
    fn package_table_topology_rejects_duplicate_resolved_table_targets() {
        let exported = export_xlsx(
            &non_overlapping_tables_workbook(),
            ConversionLimits::default(),
        )
        .unwrap();
        let relationships = package_text(&exported.value, "xl/worksheets/_rels/sheet1.xml.rels");
        let duplicate_target = relationships.replacen(
            "Target=\"../tables/table2.xml\"",
            "Target=\"../tables/table1.xml\"",
            1,
        );
        assert_ne!(
            duplicate_target, relationships,
            "duplicate table target fixture was not applied"
        );
        let package = rewrite_package(
            &exported.value,
            &[("xl/worksheets/_rels/sheet1.xml.rels", &duplicate_target)],
            &[],
        );

        let error = import_xlsx(&package, ConversionLimits::default()).unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::InvalidPackage);
        assert!(
            error.message.contains("already used by relationship"),
            "{error:?}"
        );
        assert_eq!(
            error.location,
            Some(xlsx_location(
                "xl/worksheets/_rels/sheet1.xml.rels",
                Some("rId2")
            ))
        );
    }

    #[test]
    fn package_table_topology_rejects_table_target_shared_by_two_worksheets() {
        let exported = export_xlsx(
            &tables_on_two_sheets_workbook(),
            ConversionLimits::default(),
        )
        .unwrap();
        let second_relationships =
            package_text(&exported.value, "xl/worksheets/_rels/sheet2.xml.rels");
        let duplicate_target = second_relationships.replacen(
            "Target=\"../tables/table2.xml\"",
            "Target=\"../tables/table1.xml\"",
            1,
        );
        assert_ne!(
            duplicate_target, second_relationships,
            "cross-sheet duplicate target fixture was not applied"
        );
        let package = rewrite_package(
            &exported.value,
            &[("xl/worksheets/_rels/sheet2.xml.rels", &duplicate_target)],
            &[],
        );

        let error = import_xlsx(&package, ConversionLimits::default()).unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::InvalidPackage);
        assert!(
            error.message.contains("already used by relationship"),
            "{error:?}"
        );
        assert_eq!(
            error.location,
            Some(xlsx_location(
                "xl/worksheets/_rels/sheet2.xml.rels",
                Some("rId1")
            ))
        );
    }

    #[test]
    fn totals_current_row_formulas_become_value_errors_outside_the_reduced_table() {
        fn replace_cell_formula(
            worksheet: &mut String,
            coordinate: &str,
            attributes: &str,
            formula_attributes: &str,
            formula: &str,
            cached: &str,
        ) {
            let marker = format!("<c r=\"{coordinate}\"");
            let cell_start = worksheet.find(&marker).expect("totals-row cell exists");
            let opening_end = worksheet[cell_start..]
                .find('>')
                .map(|offset| cell_start + offset)
                .expect("totals-row cell start tag closes");
            let cell_end = worksheet[opening_end..]
                .find("</c>")
                .map(|offset| opening_end + offset + "</c>".len())
                .expect("totals-row cell closes");
            let replacement = format!(
                "{}{attributes}><f{formula_attributes}>{formula}</f><v>{cached}</v></c>",
                &worksheet[cell_start..opening_end]
            );
            worksheet.replace_range(cell_start..cell_end, &replacement);
        }

        let package = totals_row_package();
        let mut worksheet = package_text(&package, "xl/worksheets/sheet1.xml");
        replace_cell_formula(&mut worksheet, "D3", " t=\"e\"", "", "[@Amount]", "#VALUE!");
        replace_cell_formula(&mut worksheet, "C3", "", "", "IFERROR([@Amount],0)", "0");
        replace_cell_formula(
            &mut worksheet,
            "B3",
            " t=\"e\"",
            " t=\"array\" ref=\"B3\"",
            "other[@Amount]",
            "#VALUE!",
        );
        let package = rewrite_package(&package, &[("xl/worksheets/sheet1.xml", &worksheet)], &[]);

        let imported = import_xlsx(&package, ConversionLimits::default()).unwrap();
        assert_eq!(
            imported_cell_value(&imported.value, "data", "D3"),
            &Value::Formula(FormulaSource::new("=#VALUE!").unwrap())
        );
        assert_eq!(
            imported_cell_value(&imported.value, "data", "C3"),
            &Value::Formula(FormulaSource::new("=IFERROR(#VALUE!,0)").unwrap())
        );
        assert_eq!(
            imported_cell_value(&imported.value, "data", "B3"),
            &Value::Formula(FormulaSource::new("=#VALUE!").unwrap()),
            "every excluded-totals current-row selector loses its context, including a wrong table qualifier"
        );
        let location = ConversionLocation::cell(
            SheetId::parse("data").unwrap(),
            Coordinate::parse("D3").unwrap(),
        );
        let outcomes: Vec<_> = imported
            .report
            .outcomes()
            .iter()
            .filter(|outcome| {
                outcome.feature == "portable_formulas" && outcome.locations.contains(&location)
            })
            .collect();
        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
        assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Translated));
        assert!(
            outcomes[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("translated to #VALUE!"))
        );
        let array_location = ConversionLocation::cell(
            SheetId::parse("data").unwrap(),
            Coordinate::parse("B3").unwrap(),
        );
        let array_outcomes: Vec<_> = imported
            .report
            .outcomes()
            .iter()
            .filter(|outcome| {
                outcome.feature == "portable_formulas"
                    && outcome.locations.contains(&array_location)
            })
            .collect();
        assert_eq!(array_outcomes.len(), 2, "{array_outcomes:?}");
        assert!(array_outcomes.iter().all(|outcome| {
            outcome.outcome == crate::FeatureOutcome::Approximated
                && outcome.formula == Some(FormulaDisposition::Translated)
        }));
        assert!(array_outcomes.iter().any(|outcome| {
            outcome
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("array") && detail.contains("flattened"))
        }));
        assert!(array_outcomes.iter().any(|outcome| {
            outcome
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("translated to #VALUE!"))
        }));

        let engine = ReferenceCalcEngine;
        let prepared = engine.prepare(&imported.value, CalcLimits::default());
        assert!(
            prepared.diagnostics.is_empty(),
            "{:?}",
            prepared.diagnostics
        );
        let mut calculation = prepared.calculation.unwrap();
        let result = engine.calculate(
            &mut calculation,
            &CalculationRequest::new(SheetId::parse("data").unwrap(), Range::parse("D3").unwrap()),
        );
        assert_eq!(result.cells[0].value, CalcValue::Error(CellError::Value));
        let result = engine.calculate(
            &mut calculation,
            &CalculationRequest::new(SheetId::parse("data").unwrap(), Range::parse("C3").unwrap()),
        );
        assert_eq!(result.cells[0].value, CalcValue::Number(0.0));

        let marksheet = marksheet_syntax::serialize_workbook(&imported.value).unwrap();
        assert!(!marksheet_syntax::parse(&marksheet).has_errors());
        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        assert!(reexported.report.is_lossless());
        let reimported = import_xlsx(&reexported.value, ConversionLimits::default()).unwrap();
        assert!(reimported.report.is_lossless());
        assert_eq!(
            imported_cell_value(&reimported.value, "data", "D3"),
            &Value::Formula(FormulaSource::new("=#VALUE!").unwrap())
        );
        let prepared = engine.prepare(&reimported.value, CalcLimits::default());
        assert!(prepared.diagnostics.is_empty());
        let result = engine.calculate(
            &mut prepared.calculation.unwrap(),
            &CalculationRequest::new(SheetId::parse("data").unwrap(), Range::parse("C3").unwrap()),
        );
        assert_eq!(result.cells[0].value, CalcValue::Number(0.0));
    }

    #[test]
    fn current_row_formulas_without_retained_context_become_live_reference_errors() {
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "data".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![vec![
                            Cell::new(Value::Number(1.0)),
                            Cell::new(Value::Formula(
                                FormulaSource::new("=IFERROR([@Age],0)").unwrap(),
                            )),
                            Cell::new(Value::Formula(FormulaSource::new("=[@Age]").unwrap())),
                        ]],
                    )
                    .unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        };
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml")
            .replacen(
                "<f>IFERROR([@Age],0)</f>",
                "<f>IFERROR([@Age],0)</f><v>41</v>",
                1,
            )
            .replacen(
                "<f>[@Age]</f>",
                "<f t=\"array\" ref=\"C1\">[@Age]</f><v>99</v>",
                1,
            );
        assert!(worksheet.contains("IFERROR([@Age],0)"));
        assert!(worksheet.contains("t=\"array\" ref=\"C1\""));
        let package = rewrite_package(
            &exported.value,
            &[("xl/worksheets/sheet1.xml", &worksheet)],
            &[],
        );

        let imported = import_xlsx(&package, ConversionLimits::default()).unwrap();
        assert_eq!(
            imported_cell_value(&imported.value, "data", "B1"),
            &Value::Formula(FormulaSource::new("=IFERROR(#REF!,0)").unwrap()),
            "a portable body remains live and must ignore the XLSX cache"
        );
        assert_eq!(
            imported_cell_value(&imported.value, "data", "C1"),
            &Value::Formula(FormulaSource::new("=#REF!").unwrap())
        );
        let b1 = ConversionLocation::cell(
            SheetId::parse("data").unwrap(),
            Coordinate::parse("B1").unwrap(),
        );
        let b1_outcomes = formula_outcomes_at(&imported.report, &b1);
        assert_eq!(b1_outcomes.len(), 1, "{b1_outcomes:?}");
        assert_eq!(b1_outcomes[0].outcome, crate::FeatureOutcome::Approximated);
        assert_eq!(b1_outcomes[0].formula, Some(FormulaDisposition::Translated));
        assert!(
            b1_outcomes[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("#REF!"))
        );
        let c1 = ConversionLocation::cell(
            SheetId::parse("data").unwrap(),
            Coordinate::parse("C1").unwrap(),
        );
        let c1_outcomes = formula_outcomes_at(&imported.report, &c1);
        assert_eq!(c1_outcomes.len(), 2, "{c1_outcomes:?}");
        assert!(c1_outcomes.iter().all(|outcome| {
            outcome.outcome == crate::FeatureOutcome::Approximated
                && outcome.formula == Some(FormulaDisposition::Translated)
        }));
        assert!(c1_outcomes.iter().any(|outcome| {
            outcome
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("array") && detail.contains("flattened"))
        }));
        assert!(c1_outcomes.iter().any(|outcome| {
            outcome
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("#REF!"))
        }));

        let engine = ReferenceCalcEngine;
        let prepared = engine.prepare(&imported.value, CalcLimits::default());
        assert!(
            prepared.diagnostics.is_empty(),
            "{:?}",
            prepared.diagnostics
        );
        let mut calculation = prepared.calculation.unwrap();
        let b1 = engine.calculate(
            &mut calculation,
            &CalculationRequest::new(SheetId::parse("data").unwrap(), Range::parse("B1").unwrap()),
        );
        assert_eq!(b1.cells[0].value, CalcValue::Number(0.0));
        let c1 = engine.calculate(
            &mut calculation,
            &CalculationRequest::new(SheetId::parse("data").unwrap(), Range::parse("C1").unwrap()),
        );
        assert_eq!(c1.cells[0].value, CalcValue::Error(CellError::Reference));

        let marksheet = marksheet_syntax::serialize_workbook(&imported.value).unwrap();
        assert!(!marksheet_syntax::parse(&marksheet).has_errors());
        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        assert!(reexported.report.is_lossless());
        let reexported_sheet = package_text(&reexported.value, "xl/worksheets/sheet1.xml");
        assert!(!reexported_sheet.contains("[@"));
        let reimported = import_xlsx(&reexported.value, ConversionLimits::default()).unwrap();
        assert!(
            reimported.report.is_lossless(),
            "{:?}",
            reimported.report.outcomes()
        );
        assert_eq!(
            imported_cell_value(&reimported.value, "data", "B1"),
            &Value::Formula(FormulaSource::new("=IFERROR(#REF!,0)").unwrap())
        );
    }

    #[test]
    fn current_row_formulas_require_matching_retained_table_contexts() {
        let exported = export_xlsx(
            &current_row_table_source_workbook(),
            ConversionLimits::default(),
        )
        .unwrap();
        let source_sheet = package_text(&exported.value, "xl/worksheets/sheet1.xml");
        assert!(source_sheet.contains("<f>[@Age]</f>"));

        for (formula, expected, lossless) in [
            ("[@Age]", "=[@Age]", true),
            ("sales[@Age]", "=sales[@Age]", true),
            ("other[@Age]", "=#REF!", false),
            ("sales[@Missing]", "=#REF!", false),
            ("sales[@age]", "=sales[@Age]", true),
        ] {
            let worksheet = if formula == "[@Age]" {
                source_sheet.clone()
            } else {
                let worksheet =
                    source_sheet.replacen("<f>[@Age]</f>", &format!("<f>{formula}</f>"), 1);
                assert_ne!(worksheet, source_sheet, "{formula} fixture was not applied");
                worksheet
            };
            let package = rewrite_package(
                &exported.value,
                &[("xl/worksheets/sheet1.xml", &worksheet)],
                &[],
            );
            let imported = import_xlsx(&package, ConversionLimits::default()).unwrap();
            let table = imported.value.sheets[0]
                .items
                .iter()
                .find_map(|item| match item {
                    SheetItem::Table(table) => Some(table),
                    _ => None,
                })
                .unwrap();
            assert_eq!(
                table.block.cells[1][1].value,
                Value::Formula(FormulaSource::new(expected).unwrap()),
                "{formula}"
            );
            assert_eq!(imported.report.is_lossless(), lossless, "{formula}");
            let location = ConversionLocation::cell(
                SheetId::parse("data").unwrap(),
                Coordinate::parse("B2").unwrap(),
            );
            let outcomes = formula_outcomes_at(&imported.report, &location);
            if lossless {
                assert_eq!(outcomes.len(), 1, "{formula}: {outcomes:?}");
                assert_eq!(outcomes[0].outcome, crate::FeatureOutcome::Exact);
            } else {
                assert_eq!(outcomes.len(), 1, "{formula}: {outcomes:?}");
                assert_eq!(outcomes[0].outcome, crate::FeatureOutcome::Approximated);
                assert!(
                    outcomes[0]
                        .detail
                        .as_deref()
                        .is_some_and(|detail| detail.contains("#REF!"))
                );
                let engine = ReferenceCalcEngine;
                let prepared = engine.prepare(&imported.value, CalcLimits::default());
                assert!(prepared.diagnostics.is_empty(), "{formula}: {prepared:?}");
            }
        }
    }

    #[test]
    fn structured_headers_canonicalize_unicode_case_for_formulas_and_names() {
        let table = TableId::parse("sales").unwrap();
        let headers = BTreeMap::from([(
            table.clone(),
            TableHeaderIndex::from_iter(["Ämount".to_owned()]),
        )]);
        let mut formula =
            parse_portable_formula("=sales[äMOUNT]", ConversionLimits::default()).unwrap();
        let normalization =
            replace_invalid_current_row_references(&mut formula.expression, None, &headers);
        assert!(normalization.canonicalized);
        assert!(!normalization.replaced);
        assert_eq!(format_formula(&formula).unwrap(), "=sales[Ämount]");

        let target = resolve_name_target(
            &DefinedName {
                name: "selected".to_owned(),
                expression: "sales[äMOUNT]".to_owned(),
                local_sheet: None,
            },
            &[],
            &[],
            &BTreeMap::from([("sales".to_owned(), table.clone())]),
            &headers,
            &BTreeSet::new(),
        )
        .unwrap();
        assert!(matches!(
            target,
            NameTarget::TableColumn { table: target_table, header }
                if target_table == table && header == "Ämount"
        ));
    }

    #[test]
    fn reserved_header_canonicalization_lowers_formula_without_retyping_its_selector() {
        let table = TableId::parse("sales").unwrap();
        let headers = BTreeMap::from([(
            table.clone(),
            TableHeaderIndex::from_iter(["#Data".to_owned()]),
        )]);
        let mut formula =
            parse_portable_formula("=IFERROR(sales[#data],7)", ConversionLimits::default())
                .unwrap();
        let normalization =
            replace_invalid_current_row_references(&mut formula.expression, None, &headers);
        assert!(!normalization.canonicalized);
        assert!(normalization.replaced);
        let source = format_formula(&formula).unwrap();
        assert_eq!(source, "=IFERROR(#REF!,7)");
        let reparsed = parse_portable_formula(&source, ConversionLimits::default()).unwrap();
        assert_eq!(format_formula(&reparsed).unwrap(), source);

        let target = resolve_name_target(
            &DefinedName {
                name: "selected".to_owned(),
                expression: "sales['#data]".to_owned(),
                local_sheet: None,
            },
            &[],
            &[],
            &BTreeMap::from([("sales".to_owned(), table.clone())]),
            &headers,
            &BTreeSet::new(),
        )
        .unwrap();
        assert!(matches!(
            target,
            NameTarget::TableColumn { table: target_table, header }
                if target_table == table && header == "#Data"
        ));
    }

    #[test]
    fn reserved_header_canonicalization_reports_selector_kind_loss_truthfully() {
        let table = TableId::parse("sales").unwrap();
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Table(Table {
                        id: table,
                        block: Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![
                                vec![Cell::new(Value::Text("#Data".to_owned()))],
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
                                FormulaSource::new("=IFERROR(sales[#data],7)").unwrap(),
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
        assert!(
            package_text(&exported.value, "xl/worksheets/sheet1.xml")
                .contains("<f>IFERROR(sales['#data],7)</f>")
        );
        let imported = import_xlsx(&exported.value, ConversionLimits::default()).unwrap();
        let location = ConversionLocation::cell(
            SheetId::parse("data").unwrap(),
            Coordinate::parse("C1").unwrap(),
        );
        assert_eq!(
            imported_cell_value(&imported.value, "data", "C1"),
            &Value::Formula(FormulaSource::new("=IFERROR(#REF!,7)").unwrap())
        );
        let outcomes = formula_outcomes_at(&imported.report, &location);
        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
        assert!(outcomes[0].detail.as_deref().is_some_and(|detail| {
            detail.contains("could not retain its Excel table/header semantics")
        }));
        assert!(outcomes[0].detail.as_deref().is_none_or(|detail| {
            !detail.contains("without a retained matching table/header context")
        }));
    }

    #[test]
    fn calculated_column_current_row_context_is_normalized_at_its_table_location() {
        let exported = export_xlsx(
            &current_row_fill_source_workbook(),
            ConversionLimits::default(),
        )
        .unwrap();
        let table = package_text(&exported.value, "xl/tables/table1.xml");
        assert!(table.contains("[@Age]*2"));
        let invalid_table = table.replacen("[@Age]*2", "other[@Age]*2", 1);
        assert_ne!(
            invalid_table, table,
            "calculated-column fixture was not applied"
        );
        let package = rewrite_package(
            &exported.value,
            &[("xl/tables/table1.xml", &invalid_table)],
            &[],
        );

        let imported = import_xlsx(&package, ConversionLimits::default()).unwrap();
        let fill = imported.value.sheets[0]
            .items
            .iter()
            .find_map(|item| match item {
                SheetItem::Fill(fill) => Some(fill),
                _ => None,
            })
            .unwrap();
        assert_eq!(fill.formula, FormulaSource::new("=#REF!*2").unwrap());
        let location = xlsx_location("xl/tables/table1.xml", Some("Total"));
        let outcomes = formula_outcomes_at(&imported.report, &location);
        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
        assert_eq!(outcomes[0].outcome, crate::FeatureOutcome::Approximated);
        assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Translated));
        assert!(
            outcomes[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("#REF!"))
        );
        let body_location = ConversionLocation::cell(
            SheetId::parse("data").unwrap(),
            Coordinate::parse("B2").unwrap(),
        );
        assert!(
            formula_outcomes_at(&imported.report, &body_location).is_empty(),
            "the normalized calculated-column fill supersedes the worksheet body's stale exact formula evidence"
        );

        let engine = ReferenceCalcEngine;
        let prepared = engine.prepare(&imported.value, CalcLimits::default());
        assert!(
            prepared.diagnostics.is_empty(),
            "{:?}",
            prepared.diagnostics
        );
        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        assert!(reexported.report.is_lossless());
        assert!(!package_text(&reexported.value, "xl/tables/table1.xml").contains("[@"));
        let reimported = import_xlsx(&reexported.value, ConversionLimits::default()).unwrap();
        assert!(
            reimported.report.is_lossless(),
            "{:?}",
            reimported.report.outcomes()
        );

        // The fill now owns B2, but an array-mode loss reported while reading
        // that original worksheet record remains true and must not be erased
        // with its superseded exact formula claim.
        let array_worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml").replacen(
            "<f>[@Age]*2</f>",
            "<f t=\"array\" ref=\"B2\">[@Age]*2</f><v>20</v>",
            1,
        );
        assert!(array_worksheet.contains("t=\"array\" ref=\"B2\""));
        let array_package = rewrite_package(
            &exported.value,
            &[
                ("xl/tables/table1.xml", &invalid_table),
                ("xl/worksheets/sheet1.xml", &array_worksheet),
            ],
            &[],
        );
        let array_import = import_xlsx(&array_package, ConversionLimits::default()).unwrap();
        let body_outcomes = formula_outcomes_at(&array_import.report, &body_location);
        assert_eq!(body_outcomes.len(), 1, "{body_outcomes:?}");
        assert_eq!(
            body_outcomes[0].outcome,
            crate::FeatureOutcome::Approximated
        );
        assert!(
            body_outcomes[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("array") && detail.contains("flattened"))
        );
    }

    #[test]
    fn totals_table_accepts_full_or_data_only_empty_autofilter_ranges() {
        let reduced = totals_row_package();
        let table = package_text(&reduced, "xl/tables/table1.xml")
            .replace("<autoFilter ref=\"A1:D2\"", "<autoFilter ref=\"A1:D3\"");
        let full = rewrite_package(&reduced, &[("xl/tables/table1.xml", &table)], &[]);
        for package in [&reduced, &full] {
            let imported = import_xlsx(package, ConversionLimits::default()).unwrap();
            assert!(
                imported
                    .report
                    .outcomes()
                    .iter()
                    .all(|outcome| outcome.feature != "table_filter_range")
            );
        }

        let headerless = parse_table(
            br#"<table displayName="sales" ref="A1:A3" headerRowCount="0" totalsRowCount="1"><autoFilter ref="A1:A2"/><tableColumns count="1"><tableColumn id="1" name="Amount"/></tableColumns></table>"#,
            "xl/tables/table1.xml",
            ConversionLimits::default(),
        )
        .unwrap();
        assert!(
            headerless
                .omitted_features
                .contains("table_header_configuration")
        );
        assert!(headerless.omitted_features.contains("table_totals"));
        assert!(!headerless.omitted_features.contains("table_filter_range"));
    }

    #[test]
    fn totals_cells_are_not_charged_twice_as_dense_table_materialization() {
        let package = totals_row_package();
        let exact_limit = ConversionLimits {
            // Thirteen worksheet cells plus the reduced 4x2 table. The four
            // totals cells are already charged as worksheet records and must
            // not also be charged as table materialization.
            max_cells: 21,
            ..ConversionLimits::default()
        };
        import_xlsx(&package, exact_limit).unwrap();

        let one_short = ConversionLimits {
            max_cells: 20,
            ..ConversionLimits::default()
        };
        assert_eq!(
            import_xlsx(&package, one_short).unwrap_err().code,
            ConvertErrorCode::ResourceLimit
        );
    }

    #[test]
    fn impossible_table_row_counts_and_malformed_attributes_are_rejected() {
        fn table_xml(attributes: &str, range: &str) -> Vec<u8> {
            format!(
                "<table displayName=\"sales\" ref=\"{range}\" {attributes}><tableColumns count=\"1\"><tableColumn id=\"1\" name=\"Amount\"/></tableColumns></table>"
            )
            .into_bytes()
        }

        for xml in [
            table_xml("headerRowCount=\"wat\"", "A1:A2"),
            table_xml("totalsRowCount=\"-1\"", "A1:A2"),
            table_xml("totalsRowCount=\"4294967296\"", "A1:A2"),
            table_xml("headerRowCount=\"1\" totalsRowCount=\"2\"", "A1:A2"),
        ] {
            assert!(
                parse_table(&xml, "xl/tables/table1.xml", ConversionLimits::default()).is_err(),
                "malformed table unexpectedly imported: {}",
                String::from_utf8_lossy(&xml)
            );
        }

        let multiple_totals = table_xml(
            "headerRowCount=\"1\" totalsRowCount=\"2\" totalsRowShown=\"1\"",
            "A1:A3",
        );
        let table = parse_table(
            &multiple_totals,
            "xl/tables/table1.xml",
            ConversionLimits::default(),
        )
        .unwrap();
        assert_eq!(table.range, Range::parse("A1:A1").unwrap());
        assert_eq!(table.totals_row_count, 2);
    }

    #[test]
    fn a_headerless_xlsx_table_degrades_to_plain_cells() {
        let exported =
            export_xlsx(&totals_row_source_workbook(), ConversionLimits::default()).unwrap();
        let table = package_text(&exported.value, "xl/tables/table1.xml")
            .replace("headerRowCount=\"1\"", "headerRowCount=\"0\"");
        let package = rewrite_package(&exported.value, &[("xl/tables/table1.xml", &table)], &[]);
        let imported = import_xlsx(&package, ConversionLimits::default()).unwrap();
        assert!(
            imported.value.sheets[0]
                .items
                .iter()
                .all(|item| !matches!(item, SheetItem::Table(_)))
        );
        assert_eq!(
            imported_cell_value(&imported.value, "data", "A1"),
            &Value::Text("Item".to_owned())
        );
        assert_eq!(
            imported_cell_value(&imported.value, "data", "D2"),
            &Value::Formula(FormulaSource::new("=B2-C2").unwrap())
        );
        let formula_location = ConversionLocation::cell(
            SheetId::parse("data").unwrap(),
            Coordinate::parse("D2").unwrap(),
        );
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "portable_formulas"
                && outcome.formula == Some(FormulaDisposition::Translated)
                && outcome.locations.contains(&formula_location)
                && outcome
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("header configuration"))
        }));
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "tables" && outcome.outcome == crate::FeatureOutcome::Omitted
        }));
        assert!(
            imported
                .report
                .outcomes()
                .iter()
                .any(|outcome| outcome.feature == "table_header_configuration")
        );

        let engine = ReferenceCalcEngine;
        let prepared = engine.prepare(&imported.value, CalcLimits::default());
        assert!(
            prepared.diagnostics.is_empty(),
            "{:?}",
            prepared.diagnostics
        );
        let result = engine.calculate(
            &mut prepared.calculation.unwrap(),
            &CalculationRequest::new(SheetId::parse("data").unwrap(), Range::parse("D2").unwrap()),
        );
        assert_eq!(result.cells[0].value, CalcValue::Number(12.5));
        let marksheet = marksheet_syntax::serialize_workbook(&imported.value).unwrap();
        assert!(!marksheet_syntax::parse(&marksheet).has_errors());
        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        assert!(reexported.report.is_lossless());
        let reimported = import_xlsx(&reexported.value, ConversionLimits::default()).unwrap();
        assert!(reimported.report.is_lossless());
        assert_eq!(
            imported_cell_value(&reimported.value, "data", "D2"),
            &Value::Formula(FormulaSource::new("=B2-C2").unwrap())
        );
    }

    #[test]
    fn styled_absence_stays_distinct_from_authored_blank() {
        use marksheet_calc::{PreparedWorkbook, prepare::PrepareLimits};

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
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("B1").unwrap(),
                            vec![vec![Cell::new(Value::Blank)]],
                        )
                        .unwrap(),
                    ),
                    SheetItem::Apply(Apply {
                        target: ApplyTarget::Range(Range::parse("A1:B1").unwrap()),
                        styles: vec![style_id],
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };

        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        assert!(exported.report.is_lossless());
        let imported = import_xlsx(&exported.value, ConversionLimits::default()).unwrap();
        let prepared = PreparedWorkbook::build(&imported.value, PrepareLimits::default()).unwrap();
        let sheet = prepared.sheet(&SheetId::parse("data").unwrap()).unwrap();
        assert!(
            sheet
                .authored_cell(Coordinate::parse("A1").unwrap())
                .is_none()
        );
        assert_eq!(
            sheet
                .authored_cell(Coordinate::parse("B1").unwrap())
                .unwrap()
                .cell
                .value,
            Value::Blank
        );
    }

    /// A producer may spell a styled empty table cell as a style-only
    /// `<c r="A2" s="1"/>`, while this exporter re-materializes the same cell
    /// as the table's authored blank `<c r="A2" s="1"><v/></c>`. Both describe
    /// one grid, so the `@apply` directives must be emitted in coordinate
    /// order either way; ordering them by which OOXML spelling they arrived in
    /// reshuffles the document on every round trip.
    #[test]
    fn style_only_and_blank_table_cells_share_one_apply_order() {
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
                label: "data".to_owned(),
                items: vec![
                    SheetItem::Table(Table {
                        id: TableId::parse("sales").unwrap(),
                        block: Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![
                                vec![
                                    Cell::new(Value::Text("Item".to_owned())),
                                    Cell::new(Value::Text("Amount".to_owned())),
                                ],
                                vec![Cell::new(Value::Blank), Cell::new(Value::Number(1.0))],
                            ],
                        )
                        .unwrap(),
                        origin: None,
                    }),
                    SheetItem::Apply(Apply {
                        target: ApplyTarget::Range(Range::parse("A2:B2").unwrap()),
                        styles: vec![style_id],
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };

        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml");
        let start = worksheet
            .find("<c r=\"A2\"")
            .expect("exported worksheet holds the blank table cell");
        let open_end = worksheet[start..]
            .find('>')
            .map(|offset| start + offset)
            .expect("cell start tag closes");
        let end = worksheet[start..]
            .find("</c>")
            .map(|offset| start + offset + "</c>".len())
            .expect("cell element closes");
        assert!(
            worksheet[start..end].contains("<v/>"),
            "blank table cell is exported as an authored blank: {worksheet}"
        );
        let mut style_only = worksheet.clone();
        style_only.replace_range(start..end, &format!("{}/>", &worksheet[start..open_end]));
        let package = rewrite_package(
            &exported.value,
            &[("xl/worksheets/sheet1.xml", &style_only)],
            &[],
        );

        let imported = import_xlsx(&package, ConversionLimits::default()).unwrap();
        let applied = imported.value.sheets[0]
            .items
            .iter()
            .filter_map(|item| match item {
                SheetItem::Apply(Apply {
                    target: ApplyTarget::Range(range),
                    ..
                }) => Some(range.start.to_string()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(applied, ["A2", "B2"]);

        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        let reimported = import_xlsx(&reexported.value, ConversionLimits::default()).unwrap();
        let serialize = |workbook: &Workbook| {
            String::from_utf8(marksheet_syntax::serialize_workbook(workbook).unwrap()).unwrap()
        };
        assert_eq!(serialize(&imported.value), serialize(&reimported.value));
    }

    #[test]
    fn unsupported_formulas_without_an_explicit_cache_are_replaced() {
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let value = cell_value(
            None,
            "0",
            false,
            "XLOOKUP(A1,B1:B2,C1:C2)",
            true,
            None,
            "",
            &StyleProperties::default(),
            &[],
            &SheetId::parse("data").unwrap(),
            no_formula_names(),
            false,
            Coordinate::parse("A1").unwrap(),
            "xl/worksheets/sheet1.xml",
            ConversionLimits::default(),
            &mut report,
        )
        .unwrap();
        assert_eq!(value, Value::Error(CellError::Name));
        assert!(!report.finish().is_lossless());

        let parsed = parse_portable_formula("=SUM(A1,XFE1)", ConversionLimits::default()).unwrap();
        assert!(!formula_references_in_xlsx_grid(&parsed.expression));
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        assert!(
            cell_value(
                None,
                "0",
                false,
                "SUM(A1,XFE1)",
                true,
                None,
                "",
                &StyleProperties::default(),
                &[],
                &SheetId::parse("data").unwrap(),
                no_formula_names(),
                false,
                Coordinate::parse("A1").unwrap(),
                "xl/worksheets/sheet1.xml",
                ConversionLimits::default(),
                &mut report,
            )
            .is_err()
        );
    }

    #[test]
    fn wrong_arity_if_is_replaced_with_value_error() {
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let value = cell_value(
            None,
            "0",
            false,
            "IF(TRUE,1)",
            true,
            None,
            "",
            &StyleProperties::default(),
            &[],
            &SheetId::parse("data").unwrap(),
            no_formula_names(),
            false,
            Coordinate::parse("A1").unwrap(),
            "xl/worksheets/sheet1.xml",
            ConversionLimits::default(),
            &mut report,
        )
        .unwrap();
        assert_eq!(value, Value::Error(CellError::Value));
        let report = report.finish();
        assert!(!report.is_lossless());
        assert!(report.outcomes().iter().any(|outcome| {
            outcome.feature == "portable_formulas"
                && outcome.outcome == crate::FeatureOutcome::Approximated
        }));
    }

    #[test]
    fn modern_xlsx_error_tokens_become_reported_value_errors() {
        let sheet = SheetId::parse("data").unwrap();
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        for (index, token) in UNREPRESENTABLE_XLSX_ERROR_TOKENS.iter().enumerate() {
            let coordinate = Coordinate::parse(&format!("A{}", index + 1)).unwrap();
            assert_eq!(
                cell_value(
                    Some("e"),
                    token,
                    true,
                    "",
                    false,
                    None,
                    "",
                    &StyleProperties::default(),
                    &[],
                    &sheet,
                    no_formula_names(),
                    false,
                    coordinate,
                    "xl/worksheets/sheet1.xml",
                    ConversionLimits::default(),
                    &mut report,
                )
                .unwrap(),
                Value::Error(CellError::Value),
                "{token}"
            );
        }
        let report = report.finish();
        assert_eq!(
            report
                .outcomes()
                .iter()
                .filter(|outcome| outcome.feature == "scalar_cells")
                .count(),
            UNREPRESENTABLE_XLSX_ERROR_TOKENS.len(),
            "{:?}",
            report.outcomes()
        );
        for (index, token) in UNREPRESENTABLE_XLSX_ERROR_TOKENS.iter().enumerate() {
            let location = ConversionLocation::cell(
                sheet.clone(),
                Coordinate::parse(&format!("A{}", index + 1)).unwrap(),
            );
            let outcomes: Vec<_> = report
                .outcomes()
                .iter()
                .filter(|outcome| {
                    outcome.feature == "scalar_cells" && outcome.locations == [location.clone()]
                })
                .collect();
            assert_eq!(outcomes.len(), 1, "{token}: {outcomes:?}");
            assert_eq!(
                outcomes[0].detail.as_deref(),
                Some(
                    format!(
                        "XLSX error token {token} has no Marksheet core equivalent and was represented as #VALUE!"
                    )
                    .as_str()
                )
            );
        }
        assert!(!report.is_lossless());

        let mut core_report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        for (token, error) in [
            ("#DIV/0!", CellError::DivisionByZero),
            ("#N/A", CellError::NotAvailable),
            ("#NAME?", CellError::Name),
            ("#NUM!", CellError::Number),
            ("#REF!", CellError::Reference),
            ("#VALUE!", CellError::Value),
            ("#CIRC!", CellError::Circular),
        ] {
            assert_eq!(
                cell_value(
                    Some("e"),
                    token,
                    true,
                    "",
                    false,
                    None,
                    "",
                    &StyleProperties::default(),
                    &[],
                    &sheet,
                    no_formula_names(),
                    false,
                    Coordinate::parse("B1").unwrap(),
                    "xl/worksheets/sheet1.xml",
                    ConversionLimits::default(),
                    &mut core_report,
                )
                .unwrap(),
                Value::Error(error),
                "{token}"
            );
        }
        assert!(core_report.finish().is_lossless());
    }

    #[test]
    fn unrecognized_xlsx_error_tokens_remain_rejected() {
        let sheet = SheetId::parse("data").unwrap();
        for token in ["", "#spill!", "#SPILL", "#SPILL!!", " #SPILL!", "#VENDOR!"] {
            let mut report =
                ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
            let error = cell_value(
                Some("e"),
                token,
                true,
                "",
                false,
                None,
                "",
                &StyleProperties::default(),
                &[],
                &sheet,
                no_formula_names(),
                false,
                Coordinate::parse("A1").unwrap(),
                "xl/worksheets/sheet1.xml",
                ConversionLimits::default(),
                &mut report,
            )
            .unwrap_err();
            assert_eq!(
                error.code,
                ConvertErrorCode::UnsupportedPackage,
                "{token:?}"
            );
            assert!(report.finish().is_lossless(), "{token:?}");
        }
    }

    #[test]
    fn modern_xlsx_error_cell_reexports_as_value_error() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let worksheet = r#"<worksheet><sheetData><row r="1"><c r="A1" t="e"><v>#SPILL!</v></c></row></sheetData></worksheet>"#;
        let bytes = rewrite_package(
            &exported.value,
            &[("xl/worksheets/sheet1.xml", worksheet)],
            &[],
        );
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        let block = imported.value.sheets[0]
            .items
            .iter()
            .find_map(|item| match item {
                SheetItem::Block(block) if block.anchor == Coordinate::parse("A1").unwrap() => {
                    Some(block)
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(block.cells[0][0].value, Value::Error(CellError::Value));
        let location = ConversionLocation::cell(
            SheetId::parse("data").unwrap(),
            Coordinate::parse("A1").unwrap(),
        );
        let outcomes: Vec<_> = imported
            .report
            .outcomes()
            .iter()
            .filter(|outcome| {
                outcome.feature == "scalar_cells" && outcome.locations == [location.clone()]
            })
            .collect();
        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
        assert_eq!(
            outcomes[0].detail.as_deref(),
            Some(
                "XLSX error token #SPILL! has no Marksheet core equivalent and was represented as #VALUE!"
            )
        );

        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        let reexported_sheet = package_text(&reexported.value, "xl/worksheets/sheet1.xml");
        assert!(reexported_sheet.contains("<c r=\"A1\" t=\"e\"><v>#VALUE!</v></c>"));
        assert!(!reexported_sheet.contains("#SPILL!"));
    }

    #[test]
    fn unsupported_formula_error_cache_is_recovered_but_portable_formula_ignores_it() {
        let styles = vec![StyleProperties::default()];
        let sheet_id = SheetId::parse("data").unwrap();
        let context = WorksheetParseContext {
            shared_strings: &[],
            styles: &styles,
            default_format_is_significant: false,
            sheet_id: &sheet_id,
            formula_names: no_formula_names(),
            date_1904: false,
            limits: ConversionLimits::default(),
        };
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let worksheet = parse_worksheet(
            br#"<worksheet><sheetData><row r="1"><c r="A1" t="e"><f>XLOOKUP(1,1,1)</f><v>#SPILL!</v></c><c r="B1" t="e"><f>SUM(1,2)</f><v>#SPILL!</v></c></row></sheetData></worksheet>"#,
            "xl/worksheets/sheet1.xml",
            &context,
            &mut report,
        )
        .unwrap();
        assert_eq!(
            worksheet_value(&worksheet, "A1"),
            &Value::Error(CellError::Value)
        );
        assert_eq!(
            worksheet_value(&worksheet, "B1"),
            &Value::Formula(FormulaSource::new("=SUM(1,2)").unwrap())
        );
        let report = report.finish();
        let cached_location =
            ConversionLocation::cell(sheet_id.clone(), Coordinate::parse("A1").unwrap());
        assert_eq!(formula_outcomes_at(&report, &cached_location).len(), 1);
        assert_eq!(
            report
                .outcomes()
                .iter()
                .filter(|outcome| {
                    outcome.feature == "scalar_cells"
                        && outcome.locations == [cached_location.clone()]
                })
                .count(),
            1,
            "{:?}",
            report.outcomes()
        );
        let live_location = ConversionLocation::cell(sheet_id, Coordinate::parse("B1").unwrap());
        assert!(report.outcomes().iter().any(|outcome| {
            outcome.feature == "portable_formulas"
                && outcome.formula == Some(FormulaDisposition::Translated)
                && outcome.locations == [live_location.clone()]
        }));
        assert!(!report.outcomes().iter().any(|outcome| {
            outcome.feature == "scalar_cells" && outcome.locations == [live_location.clone()]
        }));
    }

    #[test]
    fn rejected_formulas_materialize_explicit_typed_cached_scalar_snapshots() {
        let styles = vec![
            StyleProperties::default(),
            StyleProperties {
                number: Some(NumberFormat::Date),
                ..StyleProperties::default()
            },
        ];
        let sheet_id = SheetId::parse("data").unwrap();
        let context = WorksheetParseContext {
            shared_strings: &[],
            styles: &styles,
            default_format_is_significant: false,
            sheet_id: &sheet_id,
            formula_names: no_formula_names(),
            date_1904: false,
            limits: ConversionLimits::default(),
        };
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let worksheet = parse_worksheet(
            br#"<worksheet><sheetData><row r="1"><c r="A1" t="str"><f>XLOOKUP(1,1,1)</f><v>cached text</v></c><c r="B1" t="b"><f>XLOOKUP(1,1,1)</f><v>1</v></c><c r="C1" t="e"><f>XLOOKUP(1,1,1)</f><v>#N/A</v></c><c r="D1" s="1"><f>XLOOKUP(1,1,1)</f><v>2</v></c><c r="E1"><f>XLOOKUP(1,1,1)</f><v></v></c><c r="F1"><f t="normal">SUM(</f><v>73</v></c><c r="G1"><f>XLOOKUP(1,1,1)</f></c><c r="H1"><f>IF(TRUE,1)</f></c></row></sheetData></worksheet>"#,
            "xl/worksheets/sheet1.xml",
            &context,
            &mut report,
        )
        .unwrap();

        assert_eq!(
            worksheet_value(&worksheet, "A1"),
            &Value::Text("cached text".to_owned())
        );
        assert_eq!(worksheet_value(&worksheet, "B1"), &Value::Boolean(true));
        assert_eq!(
            worksheet_value(&worksheet, "C1"),
            &Value::Error(CellError::NotAvailable)
        );
        assert_eq!(
            worksheet_value(&worksheet, "D1"),
            &excel_serial(2.0, false, false, "xl/worksheets/sheet1.xml").unwrap()
        );
        // `<v></v>` is distinct from an absent `<v>` and is an explicit blank
        // snapshot, while cells G1 and H1 retain their no-cache errors.
        assert_eq!(worksheet_value(&worksheet, "E1"), &Value::Blank);
        assert_eq!(worksheet_value(&worksheet, "F1"), &Value::Number(73.0));
        assert_eq!(
            worksheet_value(&worksheet, "G1"),
            &Value::Error(CellError::Name)
        );
        assert_eq!(
            worksheet_value(&worksheet, "H1"),
            &Value::Error(CellError::Value)
        );

        let report = report.finish();
        for coordinate in ["A1", "B1", "C1", "D1", "E1", "F1"] {
            let location =
                ConversionLocation::cell(sheet_id.clone(), Coordinate::parse(coordinate).unwrap());
            let outcomes = formula_outcomes_at(&report, &location);
            assert_eq!(outcomes.len(), 1, "{coordinate}: {outcomes:?}");
            assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Replaced));
            assert!(
                outcomes[0]
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("explicit cached scalar snapshot")),
                "{coordinate}: {outcomes:?}"
            );
        }
        let no_cache_locations = ["G1", "H1"];
        for coordinate in no_cache_locations {
            let location =
                ConversionLocation::cell(sheet_id.clone(), Coordinate::parse(coordinate).unwrap());
            let outcomes = formula_outcomes_at(&report, &location);
            assert_eq!(outcomes.len(), 1, "{coordinate}: {outcomes:?}");
            assert!(
                !outcomes[0]
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("cached scalar snapshot")),
                "{coordinate}: {outcomes:?}"
            );
        }
        // Scalar coercion still reports its date reinterpretation exactly once;
        // snapshot handling must not call the scalar path twice.
        let date_location = ConversionLocation::cell(sheet_id, Coordinate::parse("D1").unwrap());
        assert_eq!(
            report
                .outcomes()
                .iter()
                .filter(|outcome| {
                    outcome.feature == "scalar_cells"
                        && outcome.locations == [date_location.clone()]
                })
                .count(),
            1,
            "{:?}",
            report.outcomes()
        );
    }

    #[test]
    fn strict_xlsx_formula_metadata_preserves_normal_shared_and_array_reporting() {
        const STRICT_SPREADSHEETML: &str = "http://purl.oclc.org/ooxml/spreadsheetml/main";

        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let worksheet = format!(
            "<worksheet xmlns=\"{STRICT_SPREADSHEETML}\"><sheetData><row r=\"1\"><c r=\"A1\"><f t=\"normal\" ca=\"1\" xml:space=\"preserve\">SUM(1,2)</f><v>3</v></c><c r=\"B1\"><f t=\"shared\" si=\"7\" ref=\"B1:C1\" ca=\"0\" xml:space=\"default\">A1</f><v>3</v></c><c r=\"C1\"><f t=\"shared\" si=\"7\" ca=\"true\" xml:space=\"preserve\"/><v>3</v></c><c r=\"D1\"><f t=\"array\" ref=\"D1\" ca=\"false\" aca=\"true\" xml:space=\"default\">SUM(1,2)</f><v>3</v></c></row></sheetData></worksheet>"
        );
        let bytes = rewrite_package(
            &exported.value,
            &[("xl/worksheets/sheet1.xml", &worksheet)],
            &[],
        );

        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert_eq!(
            imported_cell_value(&imported.value, "data", "A1"),
            &Value::Formula(FormulaSource::new("=SUM(1,2)").unwrap())
        );
        assert_eq!(
            imported_cell_value(&imported.value, "data", "B1"),
            &Value::Formula(FormulaSource::new("=A1").unwrap())
        );
        assert_eq!(
            imported_cell_value(&imported.value, "data", "C1"),
            &Value::Formula(FormulaSource::new("=B1").unwrap())
        );
        assert_eq!(
            imported_cell_value(&imported.value, "data", "D1"),
            &Value::Formula(FormulaSource::new("=SUM(1,2)").unwrap())
        );

        let normal_location = ConversionLocation::cell(
            SheetId::parse("data").unwrap(),
            Coordinate::parse("A1").unwrap(),
        );
        let normal = formula_outcomes_at(&imported.report, &normal_location);
        assert_eq!(normal.len(), 1, "{normal:?}");
        assert_eq!(normal[0].outcome, crate::FeatureOutcome::Exact);
        assert_eq!(normal[0].formula, Some(FormulaDisposition::Translated));
        assert!(
            !normal[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("mode was flattened")),
            "{normal:?}"
        );
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "portable_formulas"
                && outcome.outcome == crate::FeatureOutcome::Approximated
                && outcome
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("mode was flattened"))
                && outcome.locations.iter().any(|location| {
                    *location
                        == ConversionLocation::cell(
                            SheetId::parse("data").unwrap(),
                            Coordinate::parse("D1").unwrap(),
                        )
                })
        }));
        assert!(
            !imported
                .report
                .outcomes()
                .iter()
                .any(|outcome| { outcome.feature == "unsupported_worksheet_attributes" })
        );
    }

    #[test]
    fn malformed_formula_type_and_metadata_are_rejected_from_packages() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let cases = [
            (
                "unknown type",
                "<f t=\"dynamicArray\">SUM(1,2)</f><v>3</v>",
                "formula type",
            ),
            (
                "empty type",
                "<f t=\"\">SUM(1,2)</f><v>3</v>",
                "formula type",
            ),
            (
                "invalid calculate attribute",
                "<f t=\"normal\" ca=\"sometimes\">SUM(1,2)</f><v>3</v>",
                "Boolean attribute",
            ),
            (
                "invalid array always-calculate attribute",
                "<f t=\"array\" ref=\"A1\" aca=\"sometimes\">SUM(1,2)</f><v>3</v>",
                "Boolean attribute",
            ),
            (
                "invalid XML whitespace attribute",
                "<f t=\"array\" ref=\"A1\" xml:space=\"trim\">SUM(1,2)</f><v>3</v>",
                "xml:space",
            ),
        ];

        for (name, formula, expected) in cases {
            let worksheet = format!(
                "<worksheet><sheetData><row r=\"1\"><c r=\"A1\">{formula}</c></row></sheetData></worksheet>"
            );
            let bytes = rewrite_package(
                &exported.value,
                &[("xl/worksheets/sheet1.xml", &worksheet)],
                &[],
            );
            let error = import_xlsx(&bytes, ConversionLimits::default()).unwrap_err();
            assert_eq!(
                error.code,
                ConvertErrorCode::InvalidPackage,
                "{name}: {error:?}"
            );
            assert!(error.message.contains(expected), "{name}: {error:?}");
        }
    }

    /// Shared-string package scaffolding: the exported workbook rewritten so
    /// its single cell reads shared string 0 from an added `sharedStrings`
    /// part.
    fn shared_string_package(exported: &[u8], shared_strings: &str) -> Vec<u8> {
        let worksheet = package_text(exported, "xl/worksheets/sheet1.xml").replace(
            "<c r=\"A1\"><v>1</v></c>",
            "<c r=\"A1\" t=\"s\"><v>0</v></c>",
        );
        assert!(worksheet.contains("t=\"s\""), "{worksheet}");
        let relationships = package_text(exported, "xl/_rels/workbook.xml.rels").replace(
            "</Relationships>",
            "<Relationship Id=\"rSharedStrings\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings\" Target=\"sharedStrings.xml\"/></Relationships>",
        );
        let content_types = package_text(exported, "[Content_Types].xml").replace(
            "</Types>",
            "<Override PartName=\"/xl/sharedStrings.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml\"/></Types>",
        );
        rewrite_package(
            exported,
            &[
                ("xl/worksheets/sheet1.xml", &worksheet),
                ("xl/_rels/workbook.xml.rels", &relationships),
                ("[Content_Types].xml", &content_types),
            ],
            &[("xl/sharedStrings.xml", shared_strings)],
        )
    }

    #[test]
    fn inline_text_xml_space_follows_the_formula_whitespace_policy() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let import_inline = |attributes: &str| {
            let worksheet = format!(
                "<worksheet><sheetData><row r=\"1\"><c r=\"A1\" t=\"inlineStr\"><is><t{attributes}> padded </t></is></c></row></sheetData></worksheet>"
            );
            let bytes = rewrite_package(
                &exported.value,
                &[("xl/worksheets/sheet1.xml", &worksheet)],
                &[],
            );
            import_xlsx(&bytes, ConversionLimits::default())
        };

        // Both lexical values keep the text verbatim and claim no loss.
        for attributes in ["", " xml:space=\"preserve\"", " xml:space=\"default\""] {
            let imported = import_inline(attributes)
                .unwrap_or_else(|failure| panic!("{attributes}: {failure:?}"));
            assert_eq!(
                imported_cell_value(&imported.value, "data", "A1"),
                &Value::Text(" padded ".to_owned()),
                "{attributes}"
            );
            assert!(
                !imported
                    .report
                    .outcomes()
                    .iter()
                    .any(|outcome| { outcome.feature == "unsupported_worksheet_attributes" }),
                "{attributes}: {:?}",
                imported.report.outcomes()
            );
        }

        // A value outside XML's own lexical space is malformed here exactly as
        // it is on `<f>`, and names the cell the text belongs to.
        let failure = import_inline(" xml:space=\"trim\"").unwrap_err();
        assert_eq!(failure.error.code, ConvertErrorCode::InvalidPackage);
        assert!(failure.error.message.contains("xml:space"), "{failure:?}");
        assert_eq!(
            failure.error.location,
            Some(xlsx_location("xl/worksheets/sheet1.xml", Some("A1")))
        );

        // An unqualified `space` is a foreign attribute rather than XML's, so
        // it is a reported loss instead of accepted metadata.
        let imported = import_inline(" space=\"preserve\"").unwrap();
        assert_eq!(
            imported_cell_value(&imported.value, "data", "A1"),
            &Value::Text(" padded ".to_owned())
        );
        assert!(
            imported.report.outcomes().iter().any(|outcome| {
                outcome.feature == "unsupported_worksheet_attributes"
                    && outcome.outcome == crate::FeatureOutcome::Omitted
            }),
            "{:?}",
            imported.report.outcomes()
        );
    }

    #[test]
    fn shared_string_text_xml_space_follows_the_formula_whitespace_policy() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let import_shared = |attributes: &str| {
            let shared_strings = format!(
                "<sst count=\"1\" uniqueCount=\"1\"><si><t{attributes}> padded </t></si></sst>"
            );
            let bytes = shared_string_package(&exported.value, &shared_strings);
            import_xlsx(&bytes, ConversionLimits::default())
        };

        for attributes in ["", " xml:space=\"preserve\"", " xml:space=\"default\""] {
            let imported = import_shared(attributes)
                .unwrap_or_else(|failure| panic!("{attributes}: {failure:?}"));
            assert_eq!(
                imported_cell_value(&imported.value, "data", "A1"),
                &Value::Text(" padded ".to_owned()),
                "{attributes}"
            );
            assert!(
                !imported.report.outcomes().iter().any(|outcome| {
                    outcome.feature == "xlsx_shared_string_unsupported_attributes"
                }),
                "{attributes}: {:?}",
                imported.report.outcomes()
            );
        }

        let failure = import_shared(" xml:space=\"trim\"").unwrap_err();
        assert_eq!(failure.error.code, ConvertErrorCode::InvalidPackage);
        assert!(failure.error.message.contains("xml:space"), "{failure:?}");

        let imported = import_shared(" space=\"preserve\"").unwrap();
        assert_eq!(
            imported_cell_value(&imported.value, "data", "A1"),
            &Value::Text(" padded ".to_owned())
        );
        assert!(
            imported.report.outcomes().iter().any(|outcome| {
                outcome.feature == "xlsx_shared_string_unsupported_attributes"
                    && outcome.outcome == crate::FeatureOutcome::Omitted
            }),
            "{:?}",
            imported.report.outcomes()
        );
    }

    #[test]
    fn formula_metadata_rejections_name_the_offending_cell() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        for formula in [
            "<f t=\"dynamicArray\">SUM(1,2)</f>",
            "<f t=\"dynamicArray\"/>",
            "<f t=\"normal\" ca=\"sometimes\">SUM(1,2)</f>",
            "<f t=\"array\" ref=\"B2\" aca=\"sometimes\"/>",
            "<f xml:space=\"trim\">SUM(1,2)</f>",
        ] {
            let worksheet = format!(
                "<worksheet><sheetData><row r=\"2\"><c r=\"B2\">{formula}<v>3</v></c></row></sheetData></worksheet>"
            );
            let bytes = rewrite_package(
                &exported.value,
                &[("xl/worksheets/sheet1.xml", &worksheet)],
                &[],
            );
            let failure = import_xlsx(&bytes, ConversionLimits::default()).unwrap_err();
            assert_eq!(
                failure.error.code,
                ConvertErrorCode::InvalidPackage,
                "{formula}: {failure:?}"
            );
            assert_eq!(
                failure.error.location,
                Some(xlsx_location("xl/worksheets/sheet1.xml", Some("B2"))),
                "{formula}"
            );
        }
    }

    #[test]
    fn self_closing_shared_strings_and_defined_names_reject_nesting() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();

        // A nested `<si>` is schema-invalid in either spelling.
        for shared_strings in [
            "<sst count=\"1\" uniqueCount=\"1\"><si><si/></si></sst>",
            "<sst count=\"1\" uniqueCount=\"1\"><si><si></si></si></sst>",
        ] {
            let bytes = shared_string_package(&exported.value, shared_strings);
            let failure = import_xlsx(&bytes, ConversionLimits::default()).unwrap_err();
            assert_eq!(
                failure.error.code,
                ConvertErrorCode::InvalidPackage,
                "{shared_strings}: {failure:?}"
            );
        }

        let workbook = package_text(&exported.value, "xl/workbook.xml");
        assert!(workbook.contains("<calcPr"), "{workbook}");
        for spelling in [
            "<definedName name=\"Outer\"><definedName name=\"Inner\"/></definedName>",
            "<definedName name=\"Outer\"><definedName name=\"Inner\"></definedName></definedName>",
        ] {
            let patched = workbook.replace(
                "<calcPr",
                &format!("<definedNames>{spelling}</definedNames><calcPr"),
            );
            let bytes = rewrite_package(&exported.value, &[("xl/workbook.xml", &patched)], &[]);
            let failure = import_xlsx(&bytes, ConversionLimits::default()).unwrap_err();
            assert_eq!(
                failure.error.code,
                ConvertErrorCode::InvalidPackage,
                "{spelling}: {failure:?}"
            );
        }
    }

    #[test]
    fn assign_value_formula_metadata_remains_unrecognized() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let worksheet = "<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><f bx=\"1\">SUM(1,2)</f><v>3</v></c></row></sheetData></worksheet>";
        let bytes = rewrite_package(
            &exported.value,
            &[("xl/worksheets/sheet1.xml", worksheet)],
            &[],
        );

        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert_eq!(
            imported_cell_value(&imported.value, "data", "A1"),
            &Value::Formula(FormulaSource::new("=SUM(1,2)").unwrap())
        );
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "unsupported_worksheet_attributes"
                && outcome.outcome == crate::FeatureOutcome::Omitted
        }));
    }

    #[test]
    fn formula_records_without_direct_caches_never_materialize_scalar_snapshots() {
        let (worksheet, report) = parse_shared_formula_worksheet(
            br#"<worksheet><sheetData><row r="1"><c r="A1"><f>XLOOKUP(1,1,1)</f></c><c r="B1" t="str"><f>XLOOKUP(1,1,1)</f></c><c r="C1" t="b"><f>XLOOKUP(1,1,1)</f></c><c r="D1" t="e"><f>XLOOKUP(1,1,1)</f></c><c r="E1"><f/></c><c r="F1" t="str"><f/></c><c r="G1" t="b"><f/></c><c r="H1" t="e"><f/></c><c r="I1"><f/><v/></c><c r="J1" t="str"><f/><v/></c></row></sheetData></worksheet>"#,
            ConversionLimits::default(),
        );

        for coordinate in ["A1", "B1", "C1", "D1", "E1", "F1", "G1", "H1"] {
            assert_eq!(
                worksheet_value(&worksheet, coordinate),
                &Value::Error(CellError::Name),
                "{coordinate}"
            );
        }
        // Present empty direct caches remain snapshots: untyped numeric cells
        // are Blank while formula-cached strings retain their empty text.
        assert_eq!(worksheet_value(&worksheet, "I1"), &Value::Blank);
        assert_eq!(
            worksheet_value(&worksheet, "J1"),
            &Value::Text(String::new())
        );

        let report = report.finish();
        for coordinate in ["A1", "B1", "C1", "D1", "E1", "F1", "G1", "H1"] {
            let location = ConversionLocation::cell(
                SheetId::parse("data").unwrap(),
                Coordinate::parse(coordinate).unwrap(),
            );
            let outcomes = formula_outcomes_at(&report, &location);
            assert_eq!(outcomes.len(), 1, "{coordinate}: {outcomes:?}");
            assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Replaced));
            assert!(
                !outcomes[0]
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("cached scalar")),
                "{coordinate}: {outcomes:?}"
            );
        }
        for coordinate in ["I1", "J1"] {
            let location = ConversionLocation::cell(
                SheetId::parse("data").unwrap(),
                Coordinate::parse(coordinate).unwrap(),
            );
            let outcomes = formula_outcomes_at(&report, &location);
            assert_eq!(outcomes.len(), 1, "{coordinate}: {outcomes:?}");
            assert!(
                outcomes[0]
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("explicit cached scalar snapshot"))
            );
        }
    }

    #[test]
    fn absent_formula_caches_reexport_as_normal_name_errors() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let worksheet = r#"<worksheet><sheetData><row r="1"><c r="A1"><f>XLOOKUP(1,1,1)</f></c><c r="B1" t="str"><f>XLOOKUP(1,1,1)</f></c><c r="C1" t="b"><f/></c><c r="D1" t="e"><f/></c></row></sheetData></worksheet>"#;
        let bytes = rewrite_package(
            &exported.value,
            &[("xl/worksheets/sheet1.xml", worksheet)],
            &[],
        );

        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        for coordinate in ["A1", "B1", "C1", "D1"] {
            assert_eq!(
                imported_cell_value(&imported.value, "data", coordinate),
                &Value::Error(CellError::Name),
                "{coordinate}"
            );
            let location = ConversionLocation::cell(
                SheetId::parse("data").unwrap(),
                Coordinate::parse(coordinate).unwrap(),
            );
            let outcomes = formula_outcomes_at(&imported.report, &location);
            assert_eq!(outcomes.len(), 1, "{coordinate}: {outcomes:?}");
            assert!(
                !outcomes[0]
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("cached scalar")),
                "{coordinate}: {outcomes:?}"
            );
        }

        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        let worksheet = package_text(&reexported.value, "xl/worksheets/sheet1.xml");
        for coordinate in ["A1", "B1", "C1", "D1"] {
            assert!(
                worksheet.contains(&format!(r#"<c r="{coordinate}" t="e"><v>#NAME?</v></c>"#)),
                "{coordinate}: {worksheet}"
            );
        }
        assert!(!worksheet.contains("<f"), "{worksheet}");
    }

    #[test]
    fn rejected_formula_snapshot_keeps_portable_dependents_calculable() {
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![vec![
                            Cell::new(Value::Formula(FormulaSource::new("=1").unwrap())),
                            Cell::new(Value::Formula(FormulaSource::new("=A1+1").unwrap())),
                        ]],
                    )
                    .unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        };
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml");
        let changed = worksheet.replace(
            "<c r=\"A1\"><f>1</f></c>",
            "<c r=\"A1\"><f>XLOOKUP(1,1,1)</f><v>41</v></c>",
        );
        assert_ne!(changed, worksheet);
        let bytes = rewrite_package(
            &exported.value,
            &[("xl/worksheets/sheet1.xml", &changed)],
            &[],
        );
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        let imported_cells: BTreeMap<_, _> = imported.value.sheets[0]
            .items
            .iter()
            .filter_map(|item| match item {
                SheetItem::Block(block) => Some(block),
                _ => None,
            })
            .flat_map(|block| {
                block
                    .cells
                    .iter()
                    .enumerate()
                    .flat_map(move |(row_offset, row)| {
                        row.iter().enumerate().map(move |(column_offset, cell)| {
                            (
                                block
                                    .anchor
                                    .offset(column_offset as u64, row_offset as u64)
                                    .unwrap(),
                                cell.value.clone(),
                            )
                        })
                    })
            })
            .collect();
        assert_eq!(
            imported_cells[&Coordinate::parse("A1").unwrap()],
            Value::Number(41.0)
        );
        assert_eq!(
            imported_cells[&Coordinate::parse("B1").unwrap()],
            Value::Formula(FormulaSource::new("=A1+1").unwrap())
        );
        let master = ConversionLocation::cell(
            SheetId::parse("data").unwrap(),
            Coordinate::parse("A1").unwrap(),
        );
        let outcomes = formula_outcomes_at(&imported.report, &master);
        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
        assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Replaced));
        assert!(
            outcomes[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("explicit cached scalar snapshot"))
        );

        let engine = ReferenceCalcEngine;
        let prepared = engine.prepare(&imported.value, CalcLimits::default());
        assert!(
            prepared.diagnostics.is_empty(),
            "{:?}",
            prepared.diagnostics
        );
        let mut calculation = prepared.calculation.unwrap();
        let result = engine.calculate(
            &mut calculation,
            &CalculationRequest::new(SheetId::parse("data").unwrap(), Range::parse("B1").unwrap()),
        );
        assert_eq!(result.cells[0].value, CalcValue::Number(42.0));
    }

    #[test]
    fn nested_value_element_is_rejected_before_it_can_authorize_a_formula_snapshot() {
        let styles = vec![StyleProperties::default()];
        let sheet_id = SheetId::parse("data").unwrap();
        let context = WorksheetParseContext {
            shared_strings: &[],
            styles: &styles,
            default_format_is_significant: false,
            sheet_id: &sheet_id,
            formula_names: no_formula_names(),
            date_1904: false,
            limits: ConversionLimits::default(),
        };
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let error = parse_worksheet(
            b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><f>XLOOKUP(1,1,1)</f><unknown><v>41</v></unknown></c></row></sheetData></worksheet>",
            "xl/worksheets/sheet1.xml",
            &context,
            &mut report,
        )
        .unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::InvalidPackage);
        assert!(error.message.contains("invalid parent"), "{error:?}");
    }

    #[test]
    fn worksheet_hierarchy_requires_direct_semantic_parents() {
        let valid = b"<worksheet><cols><col min=\"1\" max=\"1\" width=\"12\"/></cols><sheetData><row r=\"1\"><c r=\"A1\"><v>1</v></c><c r=\"B1\" t=\"inlineStr\"><is><r><t>rich</t></r><rPh sb=\"0\" eb=\"4\"><t>phonetic</t></rPh></is></c></row></sheetData><tableParts><tablePart id=\"rId1\"/></tableParts><mergeCells><mergeCell ref=\"C1:D1\"/></mergeCells><futureFeature/></worksheet>";
        validate_worksheet_hierarchy(valid, "xl/worksheets/sheet1.xml").unwrap();

        for (name, xml) in [
            ("missing root", "<sheetData/>"),
            ("wrong root", "<root><sheetData/></root>"),
            (
                "multiple roots",
                "<worksheet><sheetData/></worksheet><worksheet><sheetData/></worksheet>",
            ),
            (
                "leading character data",
                "<![CDATA[leading]]><worksheet><sheetData/></worksheet>",
            ),
            (
                "trailing character data",
                "<worksheet><sheetData/></worksheet><![CDATA[trailing]]>",
            ),
            (
                "leading whitespace CDATA",
                "<![CDATA[  ]]><worksheet><sheetData/></worksheet>",
            ),
            (
                "trailing whitespace CDATA",
                "<worksheet><sheetData/></worksheet><![CDATA[  ]]>",
            ),
            (
                "leading character reference",
                "&#32;<worksheet><sheetData/></worksheet>",
            ),
            (
                "trailing character reference",
                "<worksheet><sheetData/></worksheet>&#32;",
            ),
            (
                "missing sheetData",
                "<worksheet><futureFeature/></worksheet>",
            ),
            (
                "duplicate sheetData",
                "<worksheet><sheetData/><sheetData/></worksheet>",
            ),
            (
                "nested sheetData",
                "<worksheet><unknown><sheetData/></unknown></worksheet>",
            ),
            (
                "row outside sheetData",
                "<worksheet><sheetData/><row r=\"1\"/></worksheet>",
            ),
            (
                "cell outside row",
                "<worksheet><sheetData><c r=\"A1\"/></sheetData></worksheet>",
            ),
            (
                "cell under unknown wrapper",
                "<worksheet><sheetData><row r=\"1\"><unknown><c r=\"A1\"/></unknown></row></sheetData></worksheet>",
            ),
            (
                "value under unknown wrapper",
                "<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><unknown><v>1</v></unknown></c></row></sheetData></worksheet>",
            ),
            (
                "formula under unknown wrapper",
                "<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><unknown><f>1</f></unknown></c></row></sheetData></worksheet>",
            ),
            (
                "column under unknown wrapper",
                "<worksheet><cols><unknown><col min=\"1\" max=\"1\"/></unknown></cols><sheetData/></worksheet>",
            ),
            (
                "table part under unknown wrapper",
                "<worksheet><sheetData/><tableParts><unknown><tablePart id=\"rId1\"/></unknown></tableParts></worksheet>",
            ),
            (
                "merge cell under unknown wrapper",
                "<worksheet><sheetData/><mergeCells><unknown><mergeCell ref=\"A1:B1\"/></unknown></mergeCells></worksheet>",
            ),
        ] {
            let error = validate_worksheet_hierarchy(xml.as_bytes(), "xl/worksheets/sheet1.xml")
                .unwrap_err();
            assert_eq!(
                error.code,
                ConvertErrorCode::InvalidPackage,
                "{name}: {error:?}"
            );
        }
    }

    #[test]
    fn worksheet_hierarchy_is_enforced_for_packaged_xlsx_parts() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let worksheet = |body: &str| {
            format!(
                "<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">{body}</worksheet>"
            )
        };

        for (name, body, expected) in [
            ("missing sheetData", "<futureFeature/>", "sheetData"),
            (
                "duplicate sheetData",
                "<sheetData/><sheetData/>",
                "sheetData",
            ),
            (
                "nested sheetData",
                "<unknown><sheetData/></unknown>",
                "invalid parent",
            ),
            (
                "row outside sheetData",
                "<sheetData/><row r=\"1\"/>",
                "invalid parent",
            ),
            (
                "cell outside row",
                "<sheetData><c r=\"A1\"/></sheetData>",
                "invalid parent",
            ),
            (
                "cell beneath unknown wrapper",
                "<sheetData><row r=\"1\"><unknown><c r=\"A1\"/></unknown></row></sheetData>",
                "invalid parent",
            ),
        ] {
            let sheet = worksheet(body);
            let bytes = rewrite_package(
                &exported.value,
                &[("xl/worksheets/sheet1.xml", &sheet)],
                &[],
            );
            let error = import_xlsx(&bytes, ConversionLimits::default()).unwrap_err();
            assert_eq!(
                error.code,
                ConvertErrorCode::InvalidPackage,
                "{name}: {error:?}"
            );
            assert!(error.message.contains(expected), "{name}: {error:?}");
        }

        for empty_sheet_data in ["<sheetData/>", "<sheetData></sheetData>"] {
            let empty = worksheet(empty_sheet_data);
            let imported = import_xlsx(
                &rewrite_package(
                    &exported.value,
                    &[("xl/worksheets/sheet1.xml", &empty)],
                    &[],
                ),
                ConversionLimits::default(),
            )
            .unwrap();
            assert_eq!(imported.value.sheets.len(), 1, "{empty_sheet_data}");
        }

        let unknown_sibling = worksheet("<sheetData/><futureFeature/>");
        let imported = import_xlsx(
            &rewrite_package(
                &exported.value,
                &[("xl/worksheets/sheet1.xml", &unknown_sibling)],
                &[],
            ),
            ConversionLimits::default(),
        )
        .unwrap();
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "unknown_worksheet_content"
                && outcome.outcome == crate::FeatureOutcome::Omitted
        }));

        let markup_compatibility = concat!(
            "<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" ",
            "xmlns:mc=\"http://schemas.openxmlformats.org/markup-compatibility/2006\" ",
            "xmlns:x=\"urn:example\" mc:Ignorable=\"x\" ",
            "mc:ProcessContent=\"x:wrapper\"><x:wrapper><sheetData/></x:wrapper></worksheet>"
        );
        let imported = import_xlsx(
            &rewrite_package(
                &exported.value,
                &[("xl/worksheets/sheet1.xml", markup_compatibility)],
                &[],
            ),
            ConversionLimits::default(),
        )
        .unwrap();
        assert_eq!(imported.value.sheets.len(), 1);
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "unknown_worksheet_content"
                && outcome.outcome == crate::FeatureOutcome::Omitted
        }));
    }

    #[test]
    fn worksheet_cdata_preserves_scalar_formula_and_inline_text() {
        let (worksheet, _) = parse_shared_formula_worksheet(
            b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><v><![CDATA[41]]></v></c><c r=\"B1\"><f><![CDATA[1+1]]></f></c><c r=\"C1\" t=\"inlineStr\"><is><t><![CDATA[inline text]]></t></is></c></row></sheetData></worksheet>",
            ConversionLimits::default(),
        );
        assert_eq!(worksheet_value(&worksheet, "A1"), &Value::Number(41.0));
        assert_eq!(
            worksheet_value(&worksheet, "B1"),
            &Value::Formula(FormulaSource::new("=1+1").unwrap())
        );
        assert_eq!(
            worksheet_value(&worksheet, "C1"),
            &Value::Text("inline text".to_owned())
        );
    }

    #[test]
    fn inline_phonetic_runs_are_omitted_without_changing_visible_text() {
        let xml = b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\" t=\"inlineStr\"><is><t>visible</t><r><t> rich</t></r><rPh sb=\"0\" eb=\"7\"><t> phonetic</t></rPh><phoneticPr fontId=\"1\"/></is></c></row></sheetData></worksheet>";
        let (worksheet, _) = parse_shared_formula_worksheet(xml, ConversionLimits::default());
        assert_eq!(
            worksheet_value(&worksheet, "A1"),
            &Value::Text("visible rich".to_owned())
        );
        assert!(worksheet.omitted_features.contains("inline_rich_text"));
        assert!(worksheet.omitted_features.contains("inline_phonetics"));
        assert!(
            !worksheet
                .omitted_features
                .contains("unknown_worksheet_content")
        );

        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let worksheet_xml = format!(
            "<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">{}</worksheet>",
            std::str::from_utf8(xml)
                .unwrap()
                .strip_prefix("<worksheet>")
                .unwrap()
                .strip_suffix("</worksheet>")
                .unwrap()
        );
        let imported = import_xlsx(
            &rewrite_package(
                &exported.value,
                &[("xl/worksheets/sheet1.xml", &worksheet_xml)],
                &[],
            ),
            ConversionLimits::default(),
        )
        .unwrap();
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "inline_phonetics"
                && outcome.outcome == crate::FeatureOutcome::Omitted
        }));
    }

    #[test]
    fn corpus_phonetic_annotations_do_not_become_shared_string_text() {
        let imported = import_xlsx(
            include_bytes!("../../../../test-corpus/real-world/xlsx/xlnt/15_phonetics.xlsx"),
            ConversionLimits::default(),
        )
        .unwrap();
        let a1 = imported.value.sheets[0]
            .items
            .iter()
            .filter_map(|item| match item {
                SheetItem::Block(block) => Some(block),
                _ => None,
            })
            .flat_map(|block| {
                block
                    .cells
                    .iter()
                    .enumerate()
                    .flat_map(move |(row, cells)| {
                        cells.iter().enumerate().filter_map(move |(column, cell)| {
                            let coordinate = block.anchor.offset(column as u64, row as u64).ok()?;
                            (coordinate == Coordinate::parse("A1").unwrap()).then_some(&cell.value)
                        })
                    })
            })
            .next()
            .expect("the phonetics corpus must retain A1");
        assert_eq!(a1, &Value::Text("秀".to_owned()));
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "xlsx_shared_string_phonetics"
                && outcome.outcome == crate::FeatureOutcome::Omitted
        }));
    }

    #[test]
    fn multi_cell_array_masters_freeze_direct_caches_at_group_ranges() {
        let styles = vec![StyleProperties::default()];
        let sheet_id = SheetId::parse("data").unwrap();
        let context = WorksheetParseContext {
            shared_strings: &[],
            styles: &styles,
            default_format_is_significant: false,
            sheet_id: &sheet_id,
            formula_names: no_formula_names(),
            date_1904: false,
            limits: ConversionLimits::default(),
        };
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let worksheet = parse_worksheet(
            b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><f t=\"array\" ref=\"$A$1:$A$3\">SUM(1,2)</f><v>3</v></c><c r=\"B1\"><f t=\"array\" ref=\"B1:B2\">XLOOKUP(1,1,1)</f><v>41</v></c></row><row r=\"2\"><c r=\"A2\"><v>4</v></c><c r=\"B2\"><v>42</v></c></row><row r=\"3\"><c r=\"A3\"><v>5</v></c></row></sheetData></worksheet>",
            "xl/worksheets/sheet1.xml",
            &context,
            &mut report,
        )
        .unwrap();

        assert_eq!(worksheet_value(&worksheet, "A1"), &Value::Number(3.0));
        assert_eq!(worksheet_value(&worksheet, "A2"), &Value::Number(4.0));
        assert_eq!(worksheet_value(&worksheet, "A3"), &Value::Number(5.0));
        assert_eq!(worksheet_value(&worksheet, "B1"), &Value::Number(41.0));
        assert_eq!(worksheet_value(&worksheet, "B2"), &Value::Number(42.0));

        let report = report.finish();
        for range in ["A1:A3", "B1:B2"] {
            let location =
                ConversionLocation::range(sheet_id.clone(), Range::parse(range).unwrap());
            let outcomes: Vec<_> = report
                .outcomes()
                .iter()
                .filter(|outcome| {
                    outcome.feature == "portable_formulas"
                        && outcome.locations == [location.clone()]
                })
                .collect();
            assert_eq!(outcomes.len(), 1, "{range}: {outcomes:?}");
            assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Replaced));
            assert!(
                outcomes[0]
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("explicit cached scalar snapshot"))
            );
        }
        assert!(
            formula_outcomes_at(
                &report,
                &ConversionLocation::cell(sheet_id, Coordinate::parse("A1").unwrap())
            )
            .is_empty()
        );
    }

    #[test]
    fn strict_single_cell_array_masters_keep_compatible_formulas_and_snapshot_direct_caches() {
        let styles = vec![StyleProperties::default()];
        let sheet_id = SheetId::parse("data").unwrap();
        let context = WorksheetParseContext {
            shared_strings: &[],
            styles: &styles,
            default_format_is_significant: false,
            sheet_id: &sheet_id,
            formula_names: no_formula_names(),
            date_1904: false,
            limits: ConversionLimits::default(),
        };
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let worksheet = parse_worksheet(
            b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><f t=\"array\" ref=\"A1\">SUM(1,2)</f><v>3</v></c><c r=\"B1\"><f t=\"array\" ref=\"B1\">XLOOKUP(1,1,1)</f><v>41</v></c><c r=\"C1\"><f t=\"array\" ref=\"C1\">XLOOKUP(1,1,1)</f><v></v></c><c r=\"D1\"><f t=\"array\" ref=\"D1\">XLOOKUP(1,1,1)</f></c></row></sheetData></worksheet>",
            "xl/worksheets/sheet1.xml",
            &context,
            &mut report,
        )
        .unwrap();

        assert!(matches!(
            worksheet_value(&worksheet, "A1"),
            Value::Formula(_)
        ));
        assert_eq!(worksheet_value(&worksheet, "B1"), &Value::Number(41.0));
        assert_eq!(worksheet_value(&worksheet, "C1"), &Value::Blank);
        assert_eq!(
            worksheet_value(&worksheet, "D1"),
            &Value::Error(CellError::Name)
        );

        let report = report.finish();
        for coordinate in ["B1", "C1"] {
            let location =
                ConversionLocation::cell(sheet_id.clone(), Coordinate::parse(coordinate).unwrap());
            let outcomes = formula_outcomes_at(&report, &location);
            assert_eq!(outcomes.len(), 1, "{coordinate}: {outcomes:?}");
            assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Replaced));
            assert!(
                outcomes[0]
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("explicit cached scalar snapshot"))
            );
        }
        let no_cache = formula_outcomes_at(
            &report,
            &ConversionLocation::cell(sheet_id, Coordinate::parse("D1").unwrap()),
        );
        assert_eq!(no_cache.len(), 1, "{no_cache:?}");
        assert!(
            !no_cache[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("cached scalar snapshot"))
        );
    }

    #[test]
    fn escaped_structured_selectors_are_translated_for_shared_and_array_masters() {
        let (shared, _) = parse_shared_formula_worksheet(
            b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><f t=\"shared\" si=\"7\" ref=\"A1:A2\">sales['#Items]</f><v>0</v></c></row><row r=\"2\"><c r=\"A2\"><f t=\"shared\" si=\"7\"/><v>0</v></c></row></sheetData></worksheet>",
            ConversionLimits::default(),
        );
        for coordinate in ["A1", "A2"] {
            assert_eq!(
                worksheet_value(&shared, coordinate),
                &Value::Formula(FormulaSource::new("=sales[#Items]").unwrap()),
                "shared master path: {coordinate}"
            );
        }

        let (array, _) = parse_shared_formula_worksheet(
            b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><f t=\"array\" ref=\"A1\">sales['#Items]</f><v>0</v></c></row></sheetData></worksheet>",
            ConversionLimits::default(),
        );
        assert_eq!(
            worksheet_value(&array, "A1"),
            &Value::Formula(FormulaSource::new("=sales[#Items]").unwrap()),
            "single-cell array master path"
        );
    }

    #[test]
    fn array_group_snapshots_require_a_strict_master_ref_and_direct_cache() {
        let styles = vec![StyleProperties::default()];
        let sheet_id = SheetId::parse("data").unwrap();
        let context = WorksheetParseContext {
            shared_strings: &[],
            styles: &styles,
            default_format_is_significant: false,
            sheet_id: &sheet_id,
            formula_names: no_formula_names(),
            date_1904: false,
            limits: ConversionLimits::default(),
        };
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let worksheet = parse_worksheet(
            b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><f t=\"array\" ref=\"A1:A2\">SUM(1,2)</f><v></v></c><c r=\"B1\"><f t=\"array\" ref=\"B1:B2\">SUM(1,2)</f></c><c r=\"C1\"><f t=\"array\" ref=\"C1::C2\">SUM(1,2)</f><v>8</v></c><c r=\"F1\"><f t=\"array\" ref=\"F1:F2\">SUM(1,2)</f></c><c r=\"G1\"><f t=\"array\" ref=\"XFE1:XFE2\">SUM(1,2)</f><v>11</v></c><c r=\"H1\"><v>12</v></c></row><row r=\"2\"><c r=\"A2\"><v>2</v></c><c r=\"B2\"><v>2</v></c><c r=\"E2\"><f t=\"array\" ref=\"E1:E3\">SUM(1,2)</f><v>9</v></c><c r=\"F2\"><v>2</v></c></row></sheetData></worksheet>",
            "xl/worksheets/sheet1.xml",
            &context,
            &mut report,
        )
        .unwrap();

        assert_eq!(worksheet_value(&worksheet, "A1"), &Value::Blank);
        for coordinate in ["B1", "C1", "E2", "F1", "G1"] {
            assert!(matches!(
                worksheet_value(&worksheet, coordinate),
                Value::Formula(_)
            ));
        }
        assert_eq!(worksheet_value(&worksheet, "H1"), &Value::Number(12.0));

        let report = report.finish();
        let frozen = ConversionLocation::range(sheet_id.clone(), Range::parse("A1:A2").unwrap());
        assert_eq!(
            report
                .outcomes()
                .iter()
                .filter(|outcome| {
                    outcome.feature == "portable_formulas" && outcome.locations == [frozen.clone()]
                })
                .count(),
            1
        );
        for coordinate in ["B1", "C1", "E2", "F1", "G1"] {
            let location =
                ConversionLocation::cell(sheet_id.clone(), Coordinate::parse(coordinate).unwrap());
            let outcomes = formula_outcomes_at(&report, &location);
            assert_eq!(outcomes.len(), 1, "{coordinate}: {outcomes:?}");
            assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Translated));
        }
        assert!(
            formula_outcomes_at(
                &report,
                &ConversionLocation::range(sheet_id, Range::parse("H1:H2").unwrap())
            )
            .is_empty()
        );
    }

    #[test]
    fn real_xlnt_array_master_keeps_its_cached_value() {
        use marksheet_calc::{PreparedWorkbook, prepare::PrepareLimits};

        let imported = import_xlsx(
            include_bytes!("../../../../test-corpus/real-world/xlsx/xlnt/18_formulae.xlsx"),
            ConversionLimits::default(),
        )
        .unwrap();
        let sheet_id = imported.value.sheets[0].id.clone();
        let prepared = PreparedWorkbook::build(&imported.value, PrepareLimits::default()).unwrap();
        let g1 = &prepared
            .sheet(&sheet_id)
            .unwrap()
            .authored_cell(Coordinate::parse("G1").unwrap())
            .unwrap()
            .cell
            .value;
        assert_eq!(g1, &Value::Number(std::f64::consts::PI));

        let location = ConversionLocation::range(sheet_id, Range::parse("G1:G3").unwrap());
        let outcomes: Vec<_> = imported
            .report
            .outcomes()
            .iter()
            .filter(|outcome| {
                outcome.feature == "portable_formulas" && outcome.locations == [location.clone()]
            })
            .collect();
        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
        assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Replaced));
    }

    #[test]
    fn iso_date_cells_preserve_date_only_and_offset_datetime_values() {
        let sheet = SheetId::parse("data").unwrap();
        let coordinate = Coordinate::parse("A1").unwrap();
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let date = cell_value(
            Some("d"),
            "2026-08-17",
            true,
            "",
            false,
            None,
            "",
            &StyleProperties::default(),
            &[],
            &sheet,
            no_formula_names(),
            false,
            coordinate,
            "xl/worksheets/sheet1.xml",
            ConversionLimits::default(),
            &mut report,
        )
        .unwrap();
        assert_eq!(
            date,
            Value::Date(Date::from_calendar_date(2026, Month::August, 17).unwrap())
        );

        let timestamp = "2026-08-17T12:34:56+05:30";
        let datetime = cell_value(
            Some("d"),
            timestamp,
            true,
            "",
            false,
            None,
            "",
            &StyleProperties::default(),
            &[],
            &sheet,
            no_formula_names(),
            false,
            coordinate,
            "xl/worksheets/sheet1.xml",
            ConversionLimits::default(),
            &mut report,
        )
        .unwrap();
        let expected =
            time::OffsetDateTime::parse(timestamp, &time::format_description::well_known::Rfc3339)
                .unwrap();
        assert_eq!(datetime, Value::DateTime(expected));

        assert_eq!(
            excel_serial(1.0, false, true, "xl/worksheets/sheet1.xml").unwrap(),
            Value::Date(Date::from_calendar_date(1904, Month::January, 2).unwrap())
        );
        assert!(
            parse_workbook(
                b"<workbook><workbookPr date1904=\"1\"/></workbook>",
                "xl/workbook.xml",
                ConversionLimits::default(),
            )
            .unwrap()
            .date_1904
        );
    }

    #[test]
    fn data_table_formula_records_are_frozen_scalar_snapshots() {
        let styles = vec![
            StyleProperties::default(),
            StyleProperties {
                number: Some(NumberFormat::Date),
                ..StyleProperties::default()
            },
        ];
        let sheet_id = SheetId::parse("data").unwrap();
        let context = WorksheetParseContext {
            shared_strings: &[],
            styles: &styles,
            default_format_is_significant: false,
            sheet_id: &sheet_id,
            formula_names: no_formula_names(),
            date_1904: false,
            limits: ConversionLimits::default(),
        };
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let worksheet = parse_worksheet(
            b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><v>1</v></c><c r=\"B1\"><f t=\"dataTable\" ref=\"B1:C2\" dt2D=\"1\" r1=\"A1\" r2=\"A1\" ca=\"1\"/><v>41</v></c><c r=\"C1\"><v>42</v></c><c r=\"D1\"><f t=\"dataTable\" ref=\"D1:E1\" dtr=\"1\" r1=\"A1\" del1=\"0\"/><v></v></c><c r=\"F1\"><f t=\"dataTable\" ref=\"F1:F2\" dtr=\"0\" r1=\"A1\">SUM(A1:A1)</f><v>9</v></c><c r=\"G1\"><f t=\"dataTable\" ref=\"G1:G2\" dtr=\"0\" r1=\"A1\">XLOOKUP(A1,A1,A1)</f><v>10</v></c><c r=\"H1\" s=\"1\"><f t=\"dataTable\" ref=\"H1:H2\" dtr=\"0\" r1=\"A1\"/><v>60</v></c></row><row r=\"2\"><c r=\"B2\"><v>43</v></c><c r=\"C2\"><v>44</v></c><c r=\"F2\"><v>11</v></c><c r=\"G2\"><v>12</v></c></row></sheetData></worksheet>",
            "xl/worksheets/sheet1.xml",
            &context,
            &mut report,
        )
        .unwrap();

        assert_eq!(worksheet_value(&worksheet, "B1"), &Value::Number(41.0));
        assert_eq!(worksheet_value(&worksheet, "C2"), &Value::Number(44.0));
        assert_eq!(worksheet_value(&worksheet, "D1"), &Value::Blank);
        assert_eq!(worksheet_value(&worksheet, "F1"), &Value::Number(9.0));
        assert_eq!(worksheet_value(&worksheet, "G1"), &Value::Number(10.0));
        assert_eq!(worksheet_value(&worksheet, "H1"), &Value::Number(60.0));
        assert!(
            worksheet
                .cells
                .values()
                .all(|cell| !matches!(cell.value, Value::Formula(_)))
        );
        assert!(
            !worksheet
                .omitted_features
                .contains("unsupported_worksheet_attributes")
        );

        let report = report.finish();
        for range in ["B1:C2", "D1:E1", "F1:F2", "G1:G2", "H1:H2"] {
            let location = ConversionLocation::range(
                sheet_id.clone(),
                Range::parse(range).expect("test data-table range is valid"),
            );
            let outcomes = formula_outcomes_at(&report, &location);
            assert_eq!(outcomes.len(), 1, "{range}: {outcomes:?}");
            assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Replaced));
            assert!(
                outcomes[0]
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("data-table"))
            );
        }
        let serial_location = ConversionLocation::cell(sheet_id, Coordinate::parse("H1").unwrap());
        assert!(report.outcomes().iter().any(|outcome| {
            outcome.feature == "scalar_cells"
                && outcome.locations == [serial_location.clone()]
                && outcome.detail.as_deref()
                    == Some(
                        "1900 date-system serial for Excel's fictitious 1900-02-29 was preserved numerically",
                    )
        }));
    }

    #[test]
    fn data_table_formula_requires_a_direct_cache_and_a_strict_master_ref() {
        let styles = vec![StyleProperties::default()];
        let sheet_id = SheetId::parse("data").unwrap();
        let context = WorksheetParseContext {
            shared_strings: &[],
            styles: &styles,
            default_format_is_significant: false,
            sheet_id: &sheet_id,
            formula_names: no_formula_names(),
            date_1904: false,
            limits: ConversionLimits::default(),
        };
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let worksheet = parse_worksheet(
            b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><f t=\"dataTable\" ref=\"A1:B2\" dtr=\"0\" r1=\"C1\"/></c><c r=\"C1\"><f t=\"dataTable\" ref=\"A1:B2\" dtr=\"0\" r1=\"A1\">SUM(A1:A1)</f><v>7</v></c><c r=\"D1\"><f t=\"dataTable\" ref=\"D$$1\" dtr=\"0\" r1=\"A1\"/><v>8</v></c><c r=\"E1\"><f t=\"dataTable\" ref=\"E1:E2\" dtr=\"0\" r1=\"A1\"/></c></row></sheetData></worksheet>",
            "xl/worksheets/sheet1.xml",
            &context,
            &mut report,
        )
        .unwrap();

        assert_eq!(
            worksheet_value(&worksheet, "A1"),
            &Value::Error(CellError::Name)
        );
        assert_eq!(worksheet_value(&worksheet, "C1"), &Value::Number(7.0));
        assert_eq!(worksheet_value(&worksheet, "D1"), &Value::Number(8.0));
        assert_eq!(
            worksheet_value(&worksheet, "E1"),
            &Value::Error(CellError::Name)
        );

        let report = report.finish();
        for location in [
            ConversionLocation::range(sheet_id.clone(), Range::parse("A1:B2").unwrap()),
            ConversionLocation::cell(sheet_id.clone(), Coordinate::parse("C1").unwrap()),
            ConversionLocation::cell(sheet_id.clone(), Coordinate::parse("D1").unwrap()),
            ConversionLocation::range(sheet_id, Range::parse("E1:E2").unwrap()),
        ] {
            let outcomes = formula_outcomes_at(&report, &location);
            assert_eq!(outcomes.len(), 1, "{location:?}: {outcomes:?}");
            assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Replaced));
            assert!(
                !outcomes[0]
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("cached scalar"))
            );
        }
    }

    #[test]
    fn data_table_cache_reexports_as_an_ordinary_scalar() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml");
        let changed = worksheet.replace(
            "<c r=\"A1\"><v>1</v></c>",
            "<c r=\"A1\"><f t=\"dataTable\" ref=\"A1:B2\" dtr=\"0\" r1=\"A1\">SUM(A1:A1)</f><v>1</v></c>",
        );
        assert_ne!(changed, worksheet);
        let bytes = rewrite_package(
            &exported.value,
            &[("xl/worksheets/sheet1.xml", &changed)],
            &[],
        );
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert!(imported.value.sheets[0].items.iter().any(|item| matches!(
            item,
            SheetItem::Block(block)
                if block.anchor == Coordinate::parse("A1").unwrap()
                    && block.cells[0][0].value == Value::Number(1.0)
        )));
        let data_table = ConversionLocation::range(
            SheetId::parse("data").unwrap(),
            Range::parse("A1:B2").unwrap(),
        );
        assert_eq!(formula_outcomes_at(&imported.report, &data_table).len(), 1);

        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        let worksheet = package_text(&reexported.value, "xl/worksheets/sheet1.xml");
        assert!(worksheet.contains("<c r=\"A1\"><v>1</v></c>"));
        assert!(!worksheet.contains("dataTable"));
    }

    #[test]
    fn shared_formula_followers_use_cached_values_with_lossy_evidence() {
        let styles = vec![StyleProperties::default()];
        let sheet_id = SheetId::parse("data").unwrap();
        let labels = BTreeMap::new();
        let defined_names = BTreeMap::new();
        let context = WorksheetParseContext {
            shared_strings: &[],
            styles: &styles,
            default_format_is_significant: false,
            sheet_id: &sheet_id,
            formula_names: FormulaNames {
                sheets: &labels,
                names: &defined_names,
                local_names: &NO_DEFINED_NAMES,
                qualified_local_names: &NO_QUALIFIED_LOCAL_NAMES,
                generated_name_spellings: &NO_GENERATED_LOCAL_NAMES,
                bare_table_names: &NO_TABLE_NAMES,
            },
            date_1904: false,
            limits: ConversionLimits::default(),
        };
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let worksheet = parse_worksheet(
            b"<worksheet><sheetData><row r=\"1\" hidden=\"1\"><c r=\"A1\"><f t=\"shared\" si=\"0\"/><v>3</v></c></row></sheetData><dataValidations count=\"1\"><dataValidation sqref=\"A1\"/></dataValidations></worksheet>",
            "xl/worksheets/sheet1.xml",
            &context,
            &mut report,
        )
        .unwrap();
        assert_eq!(
            worksheet
                .cells
                .get(&Coordinate::parse("A1").unwrap())
                .unwrap()
                .value,
            Value::Number(3.0)
        );
        assert!(worksheet.omitted_features.contains("row_attributes"));
        assert!(worksheet.omitted_features.contains("data_validation"));
        assert!(!report.finish().is_lossless());
    }

    #[test]
    fn unresolved_shared_followers_without_direct_caches_become_name_errors() {
        let (worksheet, report) = parse_shared_formula_worksheet(
            br#"<worksheet><sheetData><row r="1"><c r="A1"><f t="shared" si="1"/></c><c r="B1" t="str"><f t="shared" si="1"/></c><c r="C1" t="b"><f t="shared" si="1"/></c><c r="D1" t="e"><f t="shared" si="1"/></c><c r="E1"><f t="shared" si="2"/><v/></c><c r="F1" t="str"><f t="shared" si="2"/><v/></c></row></sheetData></worksheet>"#,
            ConversionLimits::default(),
        );

        for coordinate in ["A1", "B1", "C1", "D1"] {
            assert_eq!(
                worksheet_value(&worksheet, coordinate),
                &Value::Error(CellError::Name),
                "{coordinate}"
            );
        }
        assert_eq!(worksheet_value(&worksheet, "E1"), &Value::Blank);
        assert_eq!(
            worksheet_value(&worksheet, "F1"),
            &Value::Text(String::new())
        );

        let report = report.finish();
        for coordinate in ["A1", "B1", "C1", "D1"] {
            let location = ConversionLocation::cell(
                SheetId::parse("data").unwrap(),
                Coordinate::parse(coordinate).unwrap(),
            );
            let outcomes = formula_outcomes_at(&report, &location);
            assert_eq!(outcomes.len(), 1, "{coordinate}: {outcomes:?}");
            assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Replaced));
            assert!(
                !outcomes[0]
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("cached scalar")),
                "{coordinate}: {outcomes:?}"
            );
        }
        for coordinate in ["E1", "F1"] {
            let location = ConversionLocation::cell(
                SheetId::parse("data").unwrap(),
                Coordinate::parse(coordinate).unwrap(),
            );
            let outcomes = formula_outcomes_at(&report, &location);
            assert_eq!(outcomes.len(), 1, "{coordinate}: {outcomes:?}");
            assert!(
                outcomes[0]
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("explicit cached scalar snapshot"))
            );
        }
    }

    #[test]
    fn shared_formula_followers_expand_mixed_axes_ranges_and_same_sheet_qualifiers() {
        // The follower deliberately comes first in XML. OOXML's `si` group,
        // not traversal order, identifies its master.
        let (worksheet, report) = parse_shared_formula_worksheet(
            b"<worksheet><sheetData><row r=\"3\"><c r=\"C3\"><f t=\"shared\" si=\"7\"/><v>0</v></c></row><row r=\"2\"><c r=\"B2\"><f t=\"shared\" si=\"7\" ref=\"B2:C3\">$A2+B$1+$C$3+data!D2:E$4</f><v>0</v></c></row></sheetData></worksheet>",
            ConversionLimits::default(),
        );

        assert_eq!(
            worksheet_value(&worksheet, "B2"),
            &Value::Formula(FormulaSource::new("=$A2+B$1+$C$3+data!D2:E$4").unwrap())
        );
        assert_eq!(
            worksheet_value(&worksheet, "C3"),
            &Value::Formula(FormulaSource::new("=$A3+C$1+$C$3+data!E3:F$4").unwrap())
        );
        let report = report.finish();
        let follower = ConversionLocation::cell(
            SheetId::parse("data").unwrap(),
            Coordinate::parse("C3").unwrap(),
        );
        assert!(report.outcomes().iter().any(|outcome| {
            outcome.feature == "portable_formulas"
                && outcome.outcome == crate::FeatureOutcome::Exact
                && outcome.formula == Some(FormulaDisposition::Translated)
                && outcome.locations == [follower.clone()]
        }));
    }

    #[test]
    fn unsupported_shared_masters_recover_direct_caches_without_becoming_group_sources() {
        let (worksheet, report) = parse_shared_formula_worksheet(
            b"<worksheet><sheetData><row r=\"2\"><c r=\"B2\"><f t=\"shared\" si=\"7\" ref=\"B2:B3\">XLOOKUP(A1,A1,A1)</f><v>3</v></c><c r=\"C2\"><f t=\"shared\" si=\"8\" ref=\"C2:C3\">XLOOKUP(A1,A1,A1)</f><v></v></c><c r=\"D2\"><f t=\"shared\" si=\"9\" ref=\"D2:D3\">XLOOKUP(A1,A1,A1)</f></c><c r=\"E2\"><f t=\"shared\">XLOOKUP(A1,A1,A1)</f><v>12</v></c></row><row r=\"3\"><c r=\"B3\"><f t=\"shared\" si=\"7\"/><v>9</v></c><c r=\"C3\"><f t=\"shared\" si=\"8\"/><v>10</v></c><c r=\"D3\"><f t=\"shared\" si=\"9\"/><v>11</v></c></row></sheetData></worksheet>",
            ConversionLimits::default(),
        );

        assert_eq!(worksheet_value(&worksheet, "B2"), &Value::Number(3.0));
        assert_eq!(worksheet_value(&worksheet, "B3"), &Value::Number(9.0));
        // An explicitly present empty cache is still a cache and becomes the
        // usual untyped numeric Blank. An absent cache retains #NAME?.
        assert_eq!(worksheet_value(&worksheet, "C2"), &Value::Blank);
        assert_eq!(worksheet_value(&worksheet, "C3"), &Value::Number(10.0));
        assert_eq!(
            worksheet_value(&worksheet, "D2"),
            &Value::Error(CellError::Name)
        );
        assert_eq!(worksheet_value(&worksheet, "D3"), &Value::Number(11.0));
        // A `t="shared"` record without a group index is not a trusted
        // shared master, so its direct cache cannot authorize this recovery.
        assert_eq!(
            worksheet_value(&worksheet, "E2"),
            &Value::Error(CellError::Name)
        );
        let report = report.finish();
        for coordinate in ["B2", "C2"] {
            let master = ConversionLocation::cell(
                SheetId::parse("data").unwrap(),
                Coordinate::parse(coordinate).unwrap(),
            );
            let outcomes = formula_outcomes_at(&report, &master);
            assert_eq!(outcomes.len(), 1, "{coordinate}: {outcomes:?}");
            assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Replaced));
            assert!(
                outcomes[0]
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("explicit cached scalar snapshot"))
            );
        }
        for coordinate in ["D2", "E2"] {
            let rejected = formula_outcomes_at(
                &report,
                &ConversionLocation::cell(
                    SheetId::parse("data").unwrap(),
                    Coordinate::parse(coordinate).unwrap(),
                ),
            );
            assert_eq!(rejected.len(), 1, "{coordinate}: {rejected:?}");
            assert!(
                !rejected[0]
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("cached scalar snapshot")),
                "{coordinate}: {rejected:?}"
            );
        }
        for coordinate in ["B3", "C3", "D3"] {
            let follower = ConversionLocation::cell(
                SheetId::parse("data").unwrap(),
                Coordinate::parse(coordinate).unwrap(),
            );
            assert!(report.outcomes().iter().any(|outcome| {
                outcome.feature == "portable_formulas"
                    && outcome.outcome == crate::FeatureOutcome::Approximated
                    && outcome.formula == Some(FormulaDisposition::Replaced)
                    && outcome.locations == [follower.clone()]
                    && outcome.detail.as_deref().is_some_and(|detail| {
                        detail.contains("no supported unique master")
                            && detail.contains("explicit cached scalar snapshot")
                    })
            }));
        }
    }

    #[test]
    fn shared_formula_rewrite_or_budget_failure_keeps_the_cached_follower_value() {
        let (underflow, underflow_report) = parse_shared_formula_worksheet(
            b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><f t=\"shared\" si=\"2\"/><v>8</v></c></row><row r=\"2\"><c r=\"B2\"><f t=\"shared\" si=\"2\" ref=\"A1:B2\">A1</f><v>1</v></c></row></sheetData></worksheet>",
            ConversionLimits::default(),
        );
        assert_eq!(worksheet_value(&underflow, "A1"), &Value::Number(8.0));
        assert!(underflow_report.finish().outcomes().iter().any(|outcome| {
            outcome.formula == Some(FormulaDisposition::Replaced)
                && outcome
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("cannot be safely expanded"))
        }));

        let (oversized, oversized_report) = parse_shared_formula_worksheet(
            b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><f t=\"shared\" si=\"3\" ref=\"A1:XFD1\">A1</f><v>1</v></c><c r=\"XFD1\"><f t=\"shared\" si=\"3\"/><v>9</v></c></row></sheetData></worksheet>",
            ConversionLimits {
                max_string_bytes: 3,
                ..ConversionLimits::default()
            },
        );
        assert_eq!(worksheet_value(&oversized, "XFD1"), &Value::Number(9.0));
        assert!(oversized_report.finish().outcomes().iter().any(|outcome| {
            outcome.formula == Some(FormulaDisposition::Replaced)
                && outcome.detail.as_deref().is_some_and(|detail| {
                    detail.contains("expansion exceeds the configured string limit")
                })
        }));
    }

    #[test]
    fn shared_formula_follower_outside_the_master_footprint_uses_its_cache() {
        let (worksheet, report) = parse_shared_formula_worksheet(
            b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><f t=\"shared\" si=\"7\" ref=\"A1:A2\">B1</f><v>1</v></c></row><row r=\"99\"><c r=\"Z99\"><f t=\"shared\" si=\"7\"/><v>7</v></c></row></sheetData></worksheet>",
            ConversionLimits::default(),
        );
        assert_eq!(worksheet_value(&worksheet, "Z99"), &Value::Number(7.0));
        assert!(report.finish().outcomes().iter().any(|outcome| {
            outcome.formula == Some(FormulaDisposition::Replaced)
                && outcome.detail.as_deref().is_some_and(|detail| {
                    detail.contains("outside the master footprint")
                        && detail.contains("explicit cached scalar snapshot")
                })
        }));
    }

    #[test]
    fn missing_or_duplicate_shared_master_footprint_never_selects_a_formula_source() {
        for xml in [
            b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><f t=\"shared\" si=\"7\">B1</f><v>1</v></c><c r=\"A2\"><f t=\"shared\" si=\"7\"/><v>7</v></c></row></sheetData></worksheet>".as_slice(),
            b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><f t=\"shared\" si=\"7\" ref=\"A1:A3\">B1</f><v>1</v></c><c r=\"A2\"><f t=\"shared\" si=\"7\" ref=\"A1:A3\">B2</f><v>2</v></c><c r=\"A3\"><f t=\"shared\" si=\"7\"/><v>7</v></c></row></sheetData></worksheet>".as_slice(),
            b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><f t=\"shared\" si=\"7\" ref=\"A$$1\">B1</f><v>1</v></c><c r=\"A2\"><f t=\"shared\" si=\"7\"/><v>7</v></c></row></sheetData></worksheet>".as_slice(),
            b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><f t=\"shared\" si=\"7\" ref=\"A1:A2\">B1</f><v>1</v></c><c r=\"A2\"><f t=\"shared\" si=\"not-a-number\"/><v>7</v></c></row></sheetData></worksheet>".as_slice(),
        ] {
            let (worksheet, report) =
                parse_shared_formula_worksheet(xml, ConversionLimits::default());
            let follower = if worksheet.cells.contains_key(&Coordinate::parse("A3").unwrap()) {
                "A3"
            } else {
                "A2"
            };
            assert_eq!(worksheet_value(&worksheet, follower), &Value::Number(7.0));
            assert!(report.finish().outcomes().iter().any(|outcome| {
                outcome.formula == Some(FormulaDisposition::Replaced)
                    && outcome.detail.as_deref().is_some_and(|detail| {
                        detail.contains("explicit cached scalar snapshot")
                    })
            }));
        }
    }

    #[test]
    fn deferred_shared_formula_cells_obey_the_worksheet_cell_limit() {
        let styles = vec![StyleProperties::default()];
        let sheet_id = SheetId::parse("data").unwrap();
        let context = WorksheetParseContext {
            shared_strings: &[],
            styles: &styles,
            default_format_is_significant: false,
            sheet_id: &sheet_id,
            formula_names: no_formula_names(),
            date_1904: false,
            limits: ConversionLimits {
                max_cells: 1,
                ..ConversionLimits::default()
            },
        };
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let error = parse_worksheet(
            b"<worksheet><sheetData><row r=\"1\"><c r=\"A1\"><f t=\"shared\" si=\"7\"/><v>1</v></c><c r=\"B1\"><f t=\"shared\" si=\"7\"/><v>2</v></c></row></sheetData></worksheet>",
            "xl/worksheets/sheet1.xml",
            &context,
            &mut report,
        )
        .unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::ResourceLimit);
    }

    #[test]
    fn real_inventory_shared_follower_remains_live_after_input_change() {
        let imported = import_xlsx(
            include_bytes!("../../../../test-corpus/real-world/xlsx/gsheets/inventory_simple.xlsx"),
            ConversionLimits::default(),
        )
        .unwrap();
        let sheet = imported.value.sheets.first().unwrap().id.clone();
        let engine = ReferenceCalcEngine;
        let prepared = engine.prepare(&imported.value, CalcLimits::default());
        assert!(
            prepared.diagnostics.is_empty(),
            "{:?}",
            prepared.diagnostics
        );
        let mut calculation = prepared.calculation.unwrap();
        let h3 = CellKey::new(sheet.clone(), Coordinate::parse("H3").unwrap());
        let initial = engine.calculate(
            &mut calculation,
            &CalculationRequest::new(sheet.clone(), Range::parse("H3").unwrap()),
        );
        assert_eq!(initial.cells[0].value, CalcValue::Number(30.0));

        let dirty = engine
            .apply_changes(
                &mut calculation,
                ChangeSet::new().with(
                    CellKey::new(sheet.clone(), Coordinate::parse("C3").unwrap()),
                    CalcValue::Number(12.0),
                ),
            )
            .unwrap();
        assert!(dirty.cells.contains(&h3));
        let updated = engine.calculate(
            &mut calculation,
            &CalculationRequest::new(sheet, Range::parse("H3").unwrap()),
        );
        assert_eq!(updated.cells[0].value, CalcValue::Number(32.0));
    }

    #[test]
    fn unsupported_calculated_column_does_not_create_fill() {
        let table_id = TableId::parse("sales").unwrap();
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Table(Table {
                        id: table_id.clone(),
                        block: Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![
                                vec![
                                    Cell::new(Value::Text("Amount".to_owned())),
                                    Cell::new(Value::Text("Total".to_owned())),
                                ],
                                vec![Cell::new(Value::Number(2.0)), Cell::new(Value::Blank)],
                            ],
                        )
                        .unwrap(),
                        origin: None,
                    }),
                    SheetItem::Fill(Fill {
                        target: FillTarget::TableColumn {
                            table: table_id,
                            header: "Total".to_owned(),
                        },
                        formula: FormulaSource::new("=[@Amount]*2").unwrap(),
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let table_xml = package_text(&exported.value, "xl/tables/table1.xml");
        let changed_table = table_xml.replace(
            "[@Amount]*2",
            "XLOOKUP([@Amount],sales[Amount],sales[Total])",
        );
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml");
        let changed_worksheet =
            worksheet.replace("<f>[@Amount]*2</f>", "<f>XLOOKUP(1,1,1)</f><v>4</v>");
        assert_ne!(changed_table, table_xml);
        assert_ne!(changed_worksheet, worksheet);
        let bytes = rewrite_package(
            &exported.value,
            &[
                ("xl/tables/table1.xml", &changed_table),
                ("xl/worksheets/sheet1.xml", &changed_worksheet),
            ],
            &[],
        );
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert!(!imported.report.is_lossless());
        assert!(
            !imported.value.sheets[0]
                .items
                .iter()
                .any(|item| matches!(item, SheetItem::Fill(_)))
        );
        let table = imported.value.sheets[0]
            .items
            .iter()
            .find_map(|item| match item {
                SheetItem::Table(table) => Some(table),
                _ => None,
            })
            .unwrap();
        assert_eq!(table.block.cells[1][1].value, Value::Number(4.0));
        let body_location = ConversionLocation::cell(
            SheetId::parse("data").unwrap(),
            Coordinate::parse("B2").unwrap(),
        );
        let outcomes = formula_outcomes_at(&imported.report, &body_location);
        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
        assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Replaced));
        assert!(
            outcomes[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("explicit cached scalar snapshot"))
        );
    }

    #[test]
    fn calculated_column_fill_keeps_data_table_loss_and_retracts_all_scalar_evidence() {
        let table_id = TableId::parse("sales").unwrap();
        let date_style = StyleId::parse("excel_date").unwrap();
        let source = Workbook {
            styles: vec![Style {
                id: date_style.clone(),
                properties: StyleProperties {
                    number: Some(NumberFormat::Date),
                    ..StyleProperties::default()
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
                                vec![
                                    Cell::new(Value::Text("Amount".to_owned())),
                                    Cell::new(Value::Text("Total".to_owned())),
                                ],
                                vec![Cell::new(Value::Number(2.0)), Cell::new(Value::Blank)],
                                vec![Cell::new(Value::Number(3.0)), Cell::new(Value::Blank)],
                                vec![Cell::new(Value::Number(4.0)), Cell::new(Value::Blank)],
                                vec![Cell::new(Value::Number(5.0)), Cell::new(Value::Blank)],
                            ],
                        )
                        .unwrap(),
                        origin: None,
                    }),
                    SheetItem::Fill(Fill {
                        target: FillTarget::TableColumn {
                            table: table_id,
                            header: "Total".to_owned(),
                        },
                        formula: FormulaSource::new("=[@Amount]*2").unwrap(),
                        origin: None,
                    }),
                    SheetItem::Apply(Apply {
                        target: ApplyTarget::Range(Range::single(Coordinate::parse("B5").unwrap())),
                        styles: vec![date_style],
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml");
        assert!(worksheet.contains("<c r=\"B5\" s=\"1\"><f>[@Amount]*2</f>"));
        assert!(package_text(&exported.value, "xl/styles.xml").contains("<xf numFmtId=\"14\""));
        let changed_worksheet = worksheet
            .replacen("<f>[@Amount]*2</f>", "<f>XLOOKUP(1,1,1)</f><v>4</v>", 1)
            .replacen(
                "<f>[@Amount]*2</f>",
                "<f t=\"array\" ref=\"B3:B4\">[@Amount]*2</f><v>6</v>",
                1,
            )
            .replacen("<f>[@Amount]*2</f>", "<v>8</v>", 1)
            .replacen(
                "<c r=\"B5\" s=\"1\"><f>[@Amount]*2</f></c>",
                "<c r=\"B5\" s=\"1\" t=\"e\"><f t=\"dataTable\" ref=\"B5\" dtr=\"0\" r1=\"A2\"/><v>#SPILL!</v></c>",
                1,
            );
        assert_ne!(changed_worksheet, worksheet);
        assert!(changed_worksheet.contains(
            "<c r=\"B5\" s=\"1\" t=\"e\"><f t=\"dataTable\" ref=\"B5\" dtr=\"0\" r1=\"A2\"/><v>#SPILL!</v></c>"
        ));
        let bytes = rewrite_package(
            &exported.value,
            &[("xl/worksheets/sheet1.xml", &changed_worksheet)],
            &[],
        );
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

        let table = imported.value.sheets[0]
            .items
            .iter()
            .find_map(|item| match item {
                SheetItem::Table(table) => Some(table),
                _ => None,
            })
            .unwrap();
        assert_eq!(table.block.cells[1][1].value, Value::Blank);
        assert_eq!(table.block.cells[2][1].value, Value::Blank);
        assert_eq!(table.block.cells[3][1].value, Value::Blank);
        assert_eq!(table.block.cells[4][1].value, Value::Blank);
        assert!(
            imported.value.sheets[0]
                .items
                .iter()
                .any(|item| matches!(item, SheetItem::Fill(_)))
        );

        let body_location = ConversionLocation::cell(
            SheetId::parse("data").unwrap(),
            Coordinate::parse("B2").unwrap(),
        );
        let outcomes = formula_outcomes_at(&imported.report, &body_location);
        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
        assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Replaced));
        assert!(
            outcomes[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("superseded"))
        );
        assert!(
            !outcomes[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("cached scalar snapshot"))
        );
        let plain_scalar_location = ConversionLocation::cell(
            SheetId::parse("data").unwrap(),
            Coordinate::parse("B5").unwrap(),
        );
        assert!(!imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "scalar_cells"
                && (outcome.locations == [body_location.clone()]
                    || outcome.locations == [plain_scalar_location.clone()])
        }));

        let data_table_location =
            ConversionLocation::range(SheetId::parse("data").unwrap(), Range::parse("B5").unwrap());
        let outcomes = formula_outcomes_at(&imported.report, &data_table_location);
        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
        assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Replaced));
        assert!(
            outcomes[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("data-table"))
        );

        let array_location = ConversionLocation::range(
            SheetId::parse("data").unwrap(),
            Range::parse("B3:B4").unwrap(),
        );
        let outcomes: Vec<_> = imported
            .report
            .outcomes()
            .iter()
            .filter(|outcome| {
                outcome.feature == "portable_formulas"
                    && outcome.locations == [array_location.clone()]
            })
            .collect();
        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
        assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Replaced));
        assert!(
            outcomes[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("array") && detail.contains("superseded")),
            "{outcomes:?}"
        );
        assert!(
            !outcomes[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("cached scalar snapshot"))
        );
    }

    #[test]
    fn calculated_table_wrong_arity_does_not_create_fill() {
        let table_id = TableId::parse("sales").unwrap();
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Table(Table {
                        id: table_id.clone(),
                        block: Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![
                                vec![Cell::new(Value::Text("Total".to_owned()))],
                                vec![Cell::new(Value::Blank)],
                            ],
                        )
                        .unwrap(),
                        origin: None,
                    }),
                    SheetItem::Fill(Fill {
                        target: FillTarget::TableColumn {
                            table: table_id,
                            header: "Total".to_owned(),
                        },
                        formula: FormulaSource::new("=1+1").unwrap(),
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let table = package_text(&exported.value, "xl/tables/table1.xml");
        let changed = table.replace("1+1", "IF(TRUE,1)");
        assert_ne!(changed, table);
        let bytes = rewrite_package(&exported.value, &[("xl/tables/table1.xml", &changed)], &[]);
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert!(!imported.report.is_lossless());
        assert!(
            !imported.value.sheets[0]
                .items
                .iter()
                .any(|item| matches!(item, SheetItem::Fill(_)))
        );
    }

    #[test]
    fn unparsable_calculated_column_formula_drops_only_the_fill() {
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Table(Table {
                    id: TableId::parse("sales").unwrap(),
                    block: Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![
                            vec![Cell::new(Value::Text("Amount".to_owned()))],
                            vec![Cell::new(Value::Number(2.0))],
                        ],
                    )
                    .unwrap(),
                    origin: None,
                })],
                origin: None,
            }],
            ..Workbook::default()
        };
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let table_xml = package_text(&exported.value, "xl/tables/table1.xml");
        let changed = table_xml.replace(
            "<tableColumn id=\"1\" name=\"Amount\"/>",
            "<tableColumn id=\"1\" name=\"Amount\"><calculatedColumnFormula>SUM(</calculatedColumnFormula></tableColumn>",
        );
        assert_ne!(changed, table_xml);
        let bytes = rewrite_package(&exported.value, &[("xl/tables/table1.xml", &changed)], &[]);
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

        // The column keeps the values Excel cached; only the @fill is lost.
        let table = imported.value.sheets[0]
            .items
            .iter()
            .find_map(|item| match item {
                SheetItem::Table(table) => Some(table),
                _ => None,
            })
            .expect("the table still imports");
        assert_eq!(table.block.cells[1][0].value, Value::Number(2.0));
        assert!(
            !imported.value.sheets[0]
                .items
                .iter()
                .any(|item| matches!(item, SheetItem::Fill(_)))
        );
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "portable_formulas"
                && outcome.formula == Some(FormulaDisposition::Replaced)
                && outcome
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("outside portable-a1@1 syntax"))
        }));
        assert!(!imported.report.is_lossless());
    }

    #[test]
    fn xml_hardening_follows_the_part_role_not_the_part_name() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let limits = ConversionLimits::default();
        let part = "xl/worksheets/sheet1.dat";

        let mut doctype = String::from("<!DOCTYPE worksheet [<!ENTITY payload \"value\">]>");
        doctype.push_str(&"<nest>".repeat(5_000));
        doctype.push_str(&"</nest>".repeat(5_000));
        let bytes = disguise_worksheet_part(&exported.value, part, &doctype);
        assert_eq!(
            import_xlsx(&bytes, limits).unwrap_err().error.code,
            ConvertErrorCode::UnsupportedPackage
        );

        let mut deep = "<nest>".repeat(5_000);
        deep.push_str(&"</nest>".repeat(5_000));
        let bytes = disguise_worksheet_part(&exported.value, part, &deep);
        assert_eq!(
            import_xlsx(&bytes, limits).unwrap_err().error.code,
            ConvertErrorCode::ResourceLimit
        );

        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml");
        let bytes = disguise_worksheet_part(&exported.value, part, &worksheet);
        assert_eq!(import_xlsx(&bytes, limits).unwrap().value.sheets.len(), 1);
    }

    #[test]
    fn consumed_table_relationships_follow_case_insensitive_worksheet_paths() {
        let exported = export_xlsx(
            &calculated_column_named_workbook(),
            ConversionLimits::default(),
        )
        .unwrap();
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml");
        let bytes =
            disguise_worksheet_part(&exported.value, "xl/Worksheets/Sheet1.xml", &worksheet);
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

        assert!(
            !imported.report.outcomes().iter().any(|outcome| {
                outcome.feature == "ooxml_relationship"
                    && outcome.outcome == crate::FeatureOutcome::Omitted
            }),
            "{:?}",
            imported.report.outcomes()
        );
    }

    #[test]
    fn unconsumed_parts_relationships_and_macro_mime_are_lossy() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let content_types = package_text(&exported.value, "[Content_Types].xml").replace(
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
            "application/vnd.ms-excel.sheet.macroEnabled.main+xml",
        );
        let relationships = package_text(&exported.value, "xl/_rels/workbook.xml.rels").replace(
            "</Relationships>",
            "<Relationship Id=\"rMetadata\" Type=\"http://example.test/relationships/metadata\" Target=\"metadata.xml\"/></Relationships>",
        );
        let bytes = rewrite_package(
            &exported.value,
            &[
                ("[Content_Types].xml", &content_types),
                ("xl/_rels/workbook.xml.rels", &relationships),
            ],
            &[
                ("xl/metadata.xml", "<metadata/>"),
                ("xl/VBAPROJECT.BIN", "macro"),
            ],
        );
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert!(!imported.report.is_lossless());
        let features: BTreeSet<_> = imported
            .report
            .outcomes()
            .iter()
            .map(|outcome| outcome.feature.as_str())
            .collect();
        assert!(features.contains("macro"));
        assert!(features.contains("ooxml_part"));
        assert!(features.contains("ooxml_relationship"));
    }

    #[test]
    fn unsupported_content_inside_consumed_styles_is_lossy() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let styles = package_text(&exported.value, "xl/styles.xml");
        let styles = styles.replacen("<font>", "<font><name val=\"Calibri\"/><u/>", 1);
        let styles = styles.replacen(
            "<left/>",
            "<left style=\"thin\"><color theme=\"1\" tint=\"0.25\"/></left>",
            1,
        );
        let styles = styles.replace(
            "</styleSheet>",
            "<tableStyles count=\"0\" defaultTableStyle=\"TableStyleMedium2\"/></styleSheet>",
        );
        let bytes = rewrite_package(&exported.value, &[("xl/styles.xml", &styles)], &[]);
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert!(!imported.report.is_lossless());
        let features: BTreeSet<_> = imported
            .report
            .outcomes()
            .iter()
            .map(|outcome| outcome.feature.as_str())
            .collect();
        assert!(features.contains("xlsx_style_font_metadata"));
        assert!(features.contains("xlsx_style_borders"));
        assert!(features.contains("xlsx_style_theme_or_indexed_color"));
        assert!(features.contains("xlsx_style_table_defaults"));
    }

    #[test]
    fn applied_gray125_fills_are_omitted_with_cell_format_loss_evidence() {
        let mut source = basic_workbook();
        source.sheets[0].label = "data".to_owned();
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        assert!(
            import_xlsx(&exported.value, ConversionLimits::default())
                .unwrap()
                .report
                .is_lossless(),
            "the exporter's unused reserved gray125 fill must remain report-neutral"
        );

        for (case, fill) in [
            (
                "without foreground",
                "<fill><patternFill patternType=\"gray125\"/></fill>",
            ),
            (
                "with foreground",
                "<fill><patternFill patternType=\"gray125\"><fgColor rgb=\"FFFF0000\"/></patternFill></fill>",
            ),
        ] {
            let bytes = replace_reserved_fill_and_apply(&exported.value, fill);
            let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

            assert_eq!(imported.report.fidelity(), crate::Fidelity::Lossy, "{case}");
            let losses: Vec<_> = imported
                .report
                .outcomes()
                .iter()
                .filter(|outcome| outcome.outcome != crate::FeatureOutcome::Exact)
                .collect();
            assert_eq!(losses.len(), 1, "{case}: {losses:?}");
            assert_eq!(losses[0].feature, "xlsx_style_pattern_fill", "{case}");
            assert_eq!(losses[0].outcome, crate::FeatureOutcome::Omitted, "{case}");
            assert_eq!(
                losses[0].locations,
                [ConversionLocation::Xlsx {
                    part: "xl/styles.xml".to_owned(),
                    reference: Some("cellXfs[1]".to_owned()),
                }],
                "{case}"
            );
            assert!(
                losses[0]
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("fillId 1")
                        && detail.contains("gray125")),
                "{case}: {:?}",
                losses[0]
            );
            assert!(
                imported
                    .value
                    .styles
                    .iter()
                    .all(|style| style.properties.fill.is_none()),
                "{case}: gray125 foreground must not become a flat solid fill"
            );
            assert!(
                imported.value.sheets[0]
                    .items
                    .iter()
                    .all(|item| !matches!(item, SheetItem::Apply(_))),
                "{case}: a gray125-only cell format should not create a default apply"
            );

            let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
            assert!(reexported.report.is_lossless(), "{case}");
            let reexported_styles = package_text(&reexported.value, "xl/styles.xml");
            let cell_formats = reexported_styles
                .split_once("<cellXfs")
                .expect("re-export contains cell formats")
                .1;
            assert!(!cell_formats.contains("fillId=\"1\""), "{case}");
            assert!(
                import_xlsx(&reexported.value, ConversionLimits::default())
                    .unwrap()
                    .report
                    .is_lossless(),
                "{case}: the downgraded re-export must be self-consistent"
            );
        }
    }

    #[test]
    fn only_solid_pattern_foregrounds_lower_to_flat_fills() {
        let mut source = basic_workbook();
        source.sheets[0].label = "data".to_owned();
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();

        let solid = replace_reserved_fill_and_apply(
            &exported.value,
            "<fill><patternFill patternType=\"solid\"><fgColor rgb=\"FFFF0000\"/><bgColor indexed=\"64\"/></patternFill></fill>",
        );
        let imported = import_xlsx(&solid, ConversionLimits::default()).unwrap();
        assert!(
            imported.report.is_lossless(),
            "supported solid fill was not exact: {:?}",
            imported.report.outcomes()
        );
        assert_eq!(imported.value.styles.len(), 1);
        assert_eq!(
            imported.value.styles[0]
                .properties
                .fill
                .as_ref()
                .map(Color::as_str),
            Some("#FF0000")
        );
        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        assert!(reexported.report.is_lossless());
        assert!(
            import_xlsx(&reexported.value, ConversionLimits::default())
                .unwrap()
                .report
                .is_lossless()
        );

        for (case, fill) in [
            (
                "none",
                "<fill><patternFill patternType=\"none\"><fgColor rgb=\"FFFF0000\"/></patternFill></fill>",
            ),
            (
                "omitted",
                "<fill><patternFill><fgColor rgb=\"FFFF0000\"/></patternFill></fill>",
            ),
        ] {
            let bytes = replace_reserved_fill_and_apply(&exported.value, fill);
            let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
            assert!(
                imported.report.is_lossless(),
                "{case}: an inert foreground should be report-neutral: {:?}",
                imported.report.outcomes()
            );
            assert!(
                imported
                    .value
                    .styles
                    .iter()
                    .all(|style| style.properties.fill.is_none()),
                "{case}: foreground color must not imply a solid fill"
            );
        }

        let patterned = replace_reserved_fill_and_apply(
            &exported.value,
            "<fill><patternFill patternType=\"darkGrid\"><fgColor rgb=\"FFFF0000\"/></patternFill></fill>",
        );
        let imported = import_xlsx(&patterned, ConversionLimits::default()).unwrap();
        assert!(
            imported.report.outcomes().iter().any(|outcome| {
                outcome.feature == "xlsx_style_pattern_fill"
                    && outcome.outcome == crate::FeatureOutcome::Omitted
            }),
            "unsupported non-gray pattern needs loss evidence: {:?}",
            imported.report.outcomes()
        );
        assert!(
            imported
                .value
                .styles
                .iter()
                .all(|style| style.properties.fill.is_none()),
            "unsupported pattern foreground must not become a flat solid fill"
        );
    }

    #[test]
    fn unsupported_alignment_values_are_dropped_with_exact_loss_evidence() {
        let exported = export_xlsx(&aligned_workbook(), ConversionLimits::default()).unwrap();
        let canonical = package_text(&exported.value, "xl/styles.xml");
        assert!(canonical.contains("horizontal=\"center\" vertical=\"center\""));

        for (attribute, value, expected_align, expected_valign) in [
            ("horizontal", "fill", None, Some(VerticalAlignment::Middle)),
            (
                "horizontal",
                "justify",
                None,
                Some(VerticalAlignment::Middle),
            ),
            (
                "horizontal",
                "centerContinuous",
                None,
                Some(VerticalAlignment::Middle),
            ),
            (
                "horizontal",
                "distributed",
                None,
                Some(VerticalAlignment::Middle),
            ),
            (
                "vertical",
                "justify",
                Some(HorizontalAlignment::Center),
                None,
            ),
            (
                "vertical",
                "distributed",
                Some(HorizontalAlignment::Center),
                None,
            ),
        ] {
            let styles = canonical.replacen(
                &format!("{attribute}=\"center\""),
                &format!("{attribute}=\"{value}\""),
                1,
            );
            assert_ne!(styles, canonical, "missing {attribute} fixture attribute");
            let bytes = rewrite_package(&exported.value, &[("xl/styles.xml", &styles)], &[]);
            let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

            assert_eq!(imported.value.styles.len(), 1, "{attribute}={value}");
            let properties = &imported.value.styles[0].properties;
            assert_eq!(properties.align, expected_align, "{attribute}={value}");
            assert_eq!(properties.valign, expected_valign, "{attribute}={value}");
            assert_eq!(imported.report.fidelity(), crate::Fidelity::Lossy);
            let losses: Vec<_> = imported
                .report
                .outcomes()
                .iter()
                .filter(|outcome| outcome.outcome != crate::FeatureOutcome::Exact)
                .collect();
            assert_eq!(losses.len(), 1, "{attribute}={value}: {losses:?}");
            assert_eq!(losses[0].feature, "xlsx_style_advanced_alignment");
            assert_eq!(losses[0].outcome, crate::FeatureOutcome::Omitted);
            assert_eq!(
                losses[0].locations,
                [ConversionLocation::Xlsx {
                    part: "xl/styles.xml".to_owned(),
                    reference: None,
                }]
            );
        }
    }

    #[test]
    fn supported_alignment_values_remain_exact_controls() {
        let exported = export_xlsx(&aligned_workbook(), ConversionLimits::default()).unwrap();
        let canonical = package_text(&exported.value, "xl/styles.xml");

        for (value, expected) in [
            ("left", HorizontalAlignment::Left),
            ("center", HorizontalAlignment::Center),
            ("right", HorizontalAlignment::Right),
            ("general", HorizontalAlignment::General),
        ] {
            let styles = canonical.replacen(
                "horizontal=\"center\"",
                &format!("horizontal=\"{value}\""),
                1,
            );
            let bytes = rewrite_package(&exported.value, &[("xl/styles.xml", &styles)], &[]);
            let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

            assert!(
                imported.report.is_lossless(),
                "horizontal={value}: {:?}",
                imported.report.outcomes()
            );
            assert_eq!(imported.value.styles.len(), 1, "horizontal={value}");
            assert_eq!(imported.value.styles[0].properties.align, Some(expected));
            assert_eq!(
                imported.value.styles[0].properties.valign,
                Some(VerticalAlignment::Middle)
            );
        }

        for (value, expected) in [
            ("top", VerticalAlignment::Top),
            ("center", VerticalAlignment::Middle),
            ("bottom", VerticalAlignment::Bottom),
        ] {
            let styles =
                canonical.replacen("vertical=\"center\"", &format!("vertical=\"{value}\""), 1);
            let bytes = rewrite_package(&exported.value, &[("xl/styles.xml", &styles)], &[]);
            let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

            assert!(
                imported.report.is_lossless(),
                "vertical={value}: {:?}",
                imported.report.outcomes()
            );
            assert_eq!(imported.value.styles.len(), 1, "vertical={value}");
            assert_eq!(
                imported.value.styles[0].properties.align,
                Some(HorizontalAlignment::Center)
            );
            assert_eq!(imported.value.styles[0].properties.valign, Some(expected));
        }
    }

    #[test]
    fn rich_shared_strings_are_flattened_with_lossy_evidence() {
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![vec![Cell::new(Value::Text("rich".to_owned()))]],
                    )
                    .unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        };
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml");
        let worksheet = worksheet.replace(
            "<c r=\"A1\" t=\"inlineStr\"><is><t>rich</t></is></c>",
            "<c r=\"A1\" t=\"s\"><v>0</v></c>",
        );
        let relationships = package_text(&exported.value, "xl/_rels/workbook.xml.rels").replace(
            "</Relationships>",
            "<Relationship Id=\"rSharedStrings\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings\" Target=\"sharedStrings.xml\"/></Relationships>",
        );
        let content_types = package_text(&exported.value, "[Content_Types].xml").replace(
            "</Types>",
            "<Override PartName=\"/xl/sharedStrings.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml\"/></Types>",
        );
        let bytes = rewrite_package(
            &exported.value,
            &[
                ("xl/worksheets/sheet1.xml", &worksheet),
                ("xl/_rels/workbook.xml.rels", &relationships),
                ("[Content_Types].xml", &content_types),
            ],
            &[(
                "xl/sharedStrings.xml",
                "<sst><si><r><rPr><b/></rPr><t>rich</t></r></si></sst>",
            )],
        );
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert!(!imported.report.is_lossless());
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "xlsx_shared_string_rich_text"
                && outcome.outcome == crate::FeatureOutcome::Omitted
        }));
        assert!(
            imported.value.sheets[0]
                .items
                .iter()
                .any(|item| match item {
                    SheetItem::Block(block) =>
                        block.cells[0][0].value == Value::Text("rich".to_owned()),
                    _ => false,
                })
        );
    }

    #[test]
    fn self_closing_shared_string_keeps_later_indexes_aligned() {
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![
                            vec![Cell::new(Value::Text("placeholder".to_owned()))],
                            vec![Cell::new(Value::Text("Beta".to_owned()))],
                        ],
                    )
                    .unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        };
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml")
            .replace(
                "<c r=\"A1\" t=\"inlineStr\"><is><t>placeholder</t></is></c>",
                "<c r=\"A1\" t=\"s\"><v>0</v></c>",
            )
            .replace(
                "<c r=\"A2\" t=\"inlineStr\"><is><t>Beta</t></is></c>",
                "<c r=\"A2\" t=\"s\"><v>1</v></c>",
            );
        assert!(!worksheet.contains("inlineStr"), "{worksheet}");
        let relationships = package_text(&exported.value, "xl/_rels/workbook.xml.rels").replace(
            "</Relationships>",
            "<Relationship Id=\"rSharedStrings\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings\" Target=\"sharedStrings.xml\"/></Relationships>",
        );
        let content_types = package_text(&exported.value, "[Content_Types].xml").replace(
            "</Types>",
            "<Override PartName=\"/xl/sharedStrings.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml\"/></Types>",
        );
        // The empty entry composes with a following rich-text `<si>`: the run
        // is still flattened and still reported, at the index the empty entry
        // left it on.
        for (shared_strings, rich) in [
            (
                "<sst count=\"2\" uniqueCount=\"2\"><si/><si><t>Beta</t></si></sst>",
                false,
            ),
            (
                "<sst count=\"2\" uniqueCount=\"2\"><si/><si><r><rPr><b/></rPr><t>Beta</t></r></si></sst>",
                true,
            ),
        ] {
            let bytes = rewrite_package(
                &exported.value,
                &[
                    ("xl/worksheets/sheet1.xml", &worksheet),
                    ("xl/_rels/workbook.xml.rels", &relationships),
                    ("[Content_Types].xml", &content_types),
                ],
                &[("xl/sharedStrings.xml", shared_strings)],
            );
            let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

            // The self-closing spelling must be indistinguishable from the
            // expanded empty-body form, values and report alike.
            let expanded_bytes = rewrite_package(
                &exported.value,
                &[
                    ("xl/worksheets/sheet1.xml", &worksheet),
                    ("xl/_rels/workbook.xml.rels", &relationships),
                    ("[Content_Types].xml", &content_types),
                ],
                &[(
                    "xl/sharedStrings.xml",
                    &shared_strings.replace("<si/>", "<si></si>"),
                )],
            );
            let expanded = import_xlsx(&expanded_bytes, ConversionLimits::default()).unwrap();
            assert_eq!(imported.value, expanded.value, "{shared_strings}");
            assert_eq!(
                imported.report.outcomes(),
                expanded.report.outcomes(),
                "{shared_strings}"
            );

            let values: Vec<_> = imported.value.sheets[0]
                .items
                .iter()
                .filter_map(|item| match item {
                    SheetItem::Block(block) => Some(&block.cells),
                    _ => None,
                })
                .flat_map(|rows| rows.iter())
                .flat_map(|row| row.iter())
                .map(|cell| cell.value.clone())
                .collect();
            assert_eq!(
                values,
                vec![Value::Text(String::new()), Value::Text("Beta".to_owned())],
                "{shared_strings}: {:?}",
                imported.report.outcomes()
            );
            assert_eq!(
                imported.report.outcomes().iter().any(|outcome| {
                    outcome.feature == "xlsx_shared_string_rich_text"
                        && outcome.outcome == crate::FeatureOutcome::Omitted
                }),
                rich,
                "{shared_strings}: {:?}",
                imported.report.outcomes()
            );
        }

        // An empty entry occupies a slot against the shared-string budget the
        // same way a populated one does.
        assert_eq!(
            parse_shared_strings(
                b"<sst><si/></sst>",
                "xl/sharedStrings.xml",
                ConversionLimits {
                    max_shared_strings: 0,
                    ..ConversionLimits::default()
                },
            )
            .unwrap_err()
            .code,
            ConvertErrorCode::ResourceLimit
        );
        assert_eq!(
            parse_shared_strings(
                b"<sst><si/></sst>",
                "xl/sharedStrings.xml",
                ConversionLimits::default(),
            )
            .unwrap()
            .0,
            vec![String::new()]
        );
    }

    #[test]
    fn consumed_workbook_worksheet_and_table_features_are_lossy() {
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Table(Table {
                    id: TableId::parse("sales").unwrap(),
                    block: Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![
                            vec![Cell::new(Value::Text("Amount".to_owned()))],
                            vec![Cell::new(Value::Number(2.0))],
                        ],
                    )
                    .unwrap(),
                    origin: None,
                })],
                origin: None,
            }],
            ..Workbook::default()
        };
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let workbook = package_text(&exported.value, "xl/workbook.xml")
            .replace(
                "<sheets>",
                "<workbookPr date1904=\"0\" filterPrivacy=\"1\"/><workbookViews><workbookView activeTab=\"0\"/></workbookViews><sheets>",
            )
            .replace("r:id=\"rId1\"", "state=\"hidden\" r:id=\"rId1\"");
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml").replace(
            "<sheetData>",
            "<sheetViews><sheetView workbookViewId=\"0\"><pane xSplit=\"1\"/></sheetView></sheetViews><futureFeature/><sheetData>",
        );
        let table = package_text(&exported.value, "xl/tables/table1.xml")
            .replacen(
                "<table ",
                "<table totalsRowCount=\"1\" totalsRowShown=\"1\" ",
                1,
            )
            .replace(
                "<tableColumns",
                "<autoFilter ref=\"A1:A2\"><filterColumn colId=\"0\"><filters><filter val=\"2\"/></filters></filterColumn></autoFilter><tableColumns",
            )
            .replace(
                "</table>",
                "<tableStyleInfo name=\"TableStyleMedium2\" showRowStripes=\"1\"/></table>",
            );
        let bytes = rewrite_package(
            &exported.value,
            &[
                ("xl/workbook.xml", &workbook),
                ("xl/worksheets/sheet1.xml", &worksheet),
                ("xl/tables/table1.xml", &table),
            ],
            &[],
        );
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert!(!imported.report.is_lossless());
        let features: BTreeSet<_> = imported
            .report
            .outcomes()
            .iter()
            .map(|outcome| outcome.feature.as_str())
            .collect();
        for expected in [
            "workbook_views",
            "sheet_visibility",
            "unsupported_workbook_attributes",
            "sheet_views",
            "unknown_worksheet_content",
            "table_filters_and_sorting",
            "table_totals",
            "table_style",
        ] {
            assert!(features.contains(expected), "missing feature {expected}");
        }
    }

    #[test]
    fn exporter_canonical_geometry_table_and_calc_properties_import_exactly() {
        let source = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                // A canonical lowercase label maps back to the same sheet id, so this
                // fixture isolates XML feature inventory from identifier translation.
                label: "data".to_owned(),
                items: vec![
                    SheetItem::Table(Table {
                        id: TableId::parse("sales").unwrap(),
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
                    SheetItem::RowGeometry(RowGeometry {
                        rows: RowRange::new(1, 1).unwrap(),
                        height: 20.0,
                        origin: None,
                    }),
                    SheetItem::ColumnGeometry(ColumnGeometry {
                        columns: ColumnRange::new(1, 1).unwrap(),
                        width: 12.0,
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };

        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        assert!(exported.report.is_lossless());
        let imported = import_xlsx(&exported.value, ConversionLimits::default()).unwrap();
        assert!(
            imported.report.is_lossless(),
            "canonical exporter XML produced import outcomes: {:?}",
            imported.report.outcomes()
        );
    }

    #[test]
    fn imported_column_geometry_is_canonicalized_with_last_declaration_wins() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml").replacen(
            "<sheetData>",
            concat!(
                "<cols>",
                "<col min=\"1\" max=\"3\" width=\"10\" customWidth=\"1\"/>",
                "<col min=\"3\" max=\"5\" width=\"20\" customWidth=\"1\"/>",
                "<col min=\"6\" max=\"7\" width=\"20\" customWidth=\"1\"/>",
                "</cols><sheetData>"
            ),
            1,
        );
        let bytes = rewrite_package(
            &exported.value,
            &[("xl/worksheets/sheet1.xml", &worksheet)],
            &[],
        );

        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert!(
            imported.report.outcomes().iter().any(|outcome| {
                outcome.feature == "row_column_geometry"
                    && outcome.outcome == crate::FeatureOutcome::Exact
            }),
            "column geometry should retain its exact conversion report: {:?}",
            imported.report.outcomes()
        );
        let columns: Vec<_> = imported.value.sheets[0]
            .items
            .iter()
            .filter_map(|item| match item {
                SheetItem::ColumnGeometry(geometry) => {
                    Some((geometry.columns.start, geometry.columns.end, geometry.width))
                }
                _ => None,
            })
            .collect();
        assert_eq!(columns, vec![(1, 2, 10.0), (3, 7, 20.0)]);
    }

    #[test]
    fn hidden_zero_dimensions_are_omitted_while_cells_survive_reexport() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml")
            .replacen(
                "<sheetData>",
                "<cols><col min=\"1\" max=\"1\" width=\"0\" hidden=\"1\"/></cols><sheetData>",
                1,
            )
            .replacen("<row r=\"1\">", "<row r=\"1\" ht=\"0\" hidden=\"1\">", 1);
        assert!(worksheet.contains("width=\"0\""), "{worksheet}");
        assert!(worksheet.contains("ht=\"0\""), "{worksheet}");
        let bytes = rewrite_package(
            &exported.value,
            &[("xl/worksheets/sheet1.xml", &worksheet)],
            &[],
        );

        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert!(!imported.report.is_lossless());
        for feature in [
            "zero_row_height",
            "zero_column_width",
            "row_attributes",
            "column_attributes",
        ] {
            assert!(
                imported.report.outcomes().iter().any(|outcome| {
                    outcome.feature == feature && outcome.outcome == crate::FeatureOutcome::Omitted
                }),
                "missing {feature}: {:?}",
                imported.report.outcomes()
            );
        }
        assert!(!imported.value.sheets[0].items.iter().any(|item| matches!(
            item,
            SheetItem::RowGeometry(_) | SheetItem::ColumnGeometry(_)
        )));
        assert!(imported.value.sheets[0].items.iter().any(|item| matches!(
            item,
            SheetItem::Block(block)
                if block.anchor == Coordinate::parse("A1").unwrap()
                    && block.cells[0][0].value == Value::Number(1.0)
        )));

        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        assert!(reexported.report.is_lossless());
        let reexported_sheet = package_text(&reexported.value, "xl/worksheets/sheet1.xml");
        assert!(!reexported_sheet.contains(" hidden="), "{reexported_sheet}");
        assert!(
            !reexported_sheet.contains(" width=\"0\""),
            "{reexported_sheet}"
        );
        assert!(
            !reexported_sheet.contains(" ht=\"0\""),
            "{reexported_sheet}"
        );
        assert!(reexported_sheet.contains("<c r=\"A1\"><v>1</v></c>"));
        let reimported = import_xlsx(&reexported.value, ConversionLimits::default()).unwrap();
        assert!(!reimported.report.outcomes().iter().any(|outcome| {
            matches!(
                outcome.feature.as_str(),
                "zero_row_height" | "zero_column_width"
            )
        }));
        assert!(reimported.value.sheets[0].items.iter().any(|item| matches!(
            item,
            SheetItem::Block(block)
                if block.anchor == Coordinate::parse("A1").unwrap()
                    && block.cells[0][0].value == Value::Number(1.0)
        )));
    }

    #[test]
    fn bare_zero_dimensions_coexist_with_retained_positive_geometry() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml")
            .replacen(
                "<sheetData>",
                concat!(
                    "<cols>",
                    "<col min=\"1\" max=\"1\" width=\"-0\"/>",
                    "<col min=\"2\" max=\"2\" width=\"12\"/>",
                    "</cols><sheetData>"
                ),
                1,
            )
            .replacen("<row r=\"1\">", "<row r=\"1\" ht=\"-0\">", 1)
            .replacen("</sheetData>", "<row r=\"2\" ht=\"20\"/></sheetData>", 1);
        let bytes = rewrite_package(
            &exported.value,
            &[("xl/worksheets/sheet1.xml", &worksheet)],
            &[],
        );

        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert!(!imported.report.is_lossless());
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "zero_row_height"
                && outcome.outcome == crate::FeatureOutcome::Omitted
        }));
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "zero_column_width"
                && outcome.outcome == crate::FeatureOutcome::Omitted
        }));
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "row_column_geometry"
                && outcome.outcome == crate::FeatureOutcome::Exact
        }));
        let geometries: Vec<_> = imported.value.sheets[0]
            .items
            .iter()
            .filter_map(|item| match item {
                SheetItem::ColumnGeometry(geometry) => Some((
                    "column",
                    geometry.columns.start,
                    geometry.columns.end,
                    geometry.width,
                )),
                SheetItem::RowGeometry(geometry) => Some((
                    "row",
                    geometry.rows.start,
                    geometry.rows.end,
                    geometry.height,
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            geometries,
            vec![("column", 2, 2, 12.0), ("row", 2, 2, 20.0)]
        );
    }

    #[test]
    fn negative_and_non_finite_dimensions_remain_invalid_packages() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let canonical = package_text(&exported.value, "xl/worksheets/sheet1.xml");
        for (kind, value) in [
            ("row", "-1"),
            ("row", "NaN"),
            ("column", "-1"),
            ("column", "NaN"),
        ] {
            let worksheet = if kind == "row" {
                canonical.replacen("<row r=\"1\">", &format!("<row r=\"1\" ht=\"{value}\">"), 1)
            } else {
                canonical.replacen(
                    "<sheetData>",
                    &format!(
                        "<cols><col min=\"1\" max=\"1\" width=\"{value}\"/></cols><sheetData>"
                    ),
                    1,
                )
            };
            let bytes = rewrite_package(
                &exported.value,
                &[("xl/worksheets/sheet1.xml", &worksheet)],
                &[],
            );
            let error = import_xlsx(&bytes, ConversionLimits::default()).unwrap_err();
            assert_eq!(
                error.code,
                ConvertErrorCode::InvalidPackage,
                "{kind} {value}"
            );
        }
    }

    #[test]
    fn zero_dimensions_do_not_bypass_grid_validation() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let canonical = package_text(&exported.value, "xl/worksheets/sheet1.xml");
        for replacement in [
            "<cols><col min=\"0\" max=\"1\" width=\"0\"/></cols><sheetData>",
            "<cols><col min=\"2\" max=\"1\" width=\"0\"/></cols><sheetData>",
            "<cols><col min=\"1\" max=\"16385\" width=\"0\"/></cols><sheetData>",
        ] {
            let worksheet = canonical.replacen("<sheetData>", replacement, 1);
            let bytes = rewrite_package(
                &exported.value,
                &[("xl/worksheets/sheet1.xml", &worksheet)],
                &[],
            );
            let error = import_xlsx(&bytes, ConversionLimits::default()).unwrap_err();
            assert_eq!(
                error.code,
                ConvertErrorCode::InvalidPackage,
                "{replacement}"
            );
        }

        let worksheet = canonical.replacen("<row r=\"1\">", "<row r=\"0\" ht=\"0\">", 1);
        let bytes = rewrite_package(
            &exported.value,
            &[("xl/worksheets/sheet1.xml", &worksheet)],
            &[],
        );
        let error = import_xlsx(&bytes, ConversionLimits::default()).unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::InvalidPackage);
    }

    #[test]
    fn merge_cell_refs_are_bounded_and_reported_without_generic_attribute_loss() {
        let mut source = basic_workbook();
        source.sheets[0].label = "data".to_owned();
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let canonical = package_text(&exported.value, "xl/worksheets/sheet1.xml");
        let valid = canonical.replacen(
            "</worksheet>",
            "<mergeCells count=\"1\"><mergeCell ref=\"A1:B1\"/></mergeCells></worksheet>",
            1,
        );
        assert_ne!(valid, canonical, "merge-cell fixture was not applied");
        let imported = import_xlsx(
            &rewrite_package(
                &exported.value,
                &[("xl/worksheets/sheet1.xml", &valid)],
                &[],
            ),
            ConversionLimits::default(),
        )
        .unwrap();
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "merged_cells" && outcome.outcome == crate::FeatureOutcome::Omitted
        }));
        assert!(
            !imported
                .report
                .outcomes()
                .iter()
                .any(|outcome| outcome.feature == "unsupported_worksheet_attributes")
        );

        let no_count = canonical.replacen(
            "</worksheet>",
            "<mergeCells><mergeCell ref=\"A1:B1\"/></mergeCells></worksheet>",
            1,
        );
        let imported = import_xlsx(
            &rewrite_package(
                &exported.value,
                &[("xl/worksheets/sheet1.xml", &no_count)],
                &[],
            ),
            ConversionLimits::default(),
        )
        .unwrap();
        assert!(
            !imported
                .report
                .outcomes()
                .iter()
                .any(|outcome| outcome.feature == "unsupported_worksheet_attributes")
        );

        let expanded = canonical.replacen(
            "</worksheet>",
            concat!(
                "<mergeCells count=\"2\">",
                "<mergeCell ref=\"A1:B1\"></mergeCell>",
                "<mergeCell ref=\"C1:D1\"/>",
                "</mergeCells></worksheet>"
            ),
            1,
        );
        let imported = import_xlsx(
            &rewrite_package(
                &exported.value,
                &[("xl/worksheets/sheet1.xml", &expanded)],
                &[],
            ),
            ConversionLimits::default(),
        )
        .unwrap();
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "merged_cells" && outcome.outcome == crate::FeatureOutcome::Omitted
        }));
        assert!(
            !imported
                .report
                .outcomes()
                .iter()
                .any(|outcome| outcome.feature == "unsupported_worksheet_attributes")
        );
        assert_eq!(
            imported
                .report
                .outcomes()
                .iter()
                .filter(|outcome| outcome.outcome != crate::FeatureOutcome::Exact)
                .map(|outcome| outcome.feature.as_str())
                .collect::<Vec<_>>(),
            vec!["merged_cells"]
        );

        for (name, reference) in [
            ("missing", None),
            ("zero row", Some("A0")),
            ("malformed", Some("A1:B1:C1")),
            ("outside column grid", Some("XFE1")),
            ("outside row grid", Some("A1048577")),
        ] {
            let merge_cell = reference.map_or_else(
                || "<mergeCell/>".to_owned(),
                |reference| format!("<mergeCell ref=\"{reference}\"/>"),
            );
            let worksheet = canonical.replacen(
                "</worksheet>",
                &format!("<mergeCells>{merge_cell}</mergeCells></worksheet>"),
                1,
            );
            assert_ne!(worksheet, canonical, "{name} fixture was not applied");
            let package = rewrite_package(
                &exported.value,
                &[("xl/worksheets/sheet1.xml", &worksheet)],
                &[],
            );
            let error = import_xlsx(&package, ConversionLimits::default()).unwrap_err();
            assert_eq!(
                error.code,
                ConvertErrorCode::InvalidPackage,
                "{name}: {error:?}"
            );
        }

        for (name, merge_cells) in [
            ("empty element", "<mergeCells/>".to_owned()),
            ("empty container", "<mergeCells></mergeCells>".to_owned()),
            (
                "malformed count",
                "<mergeCells count=\"nope\"><mergeCell ref=\"A1:B1\"/></mergeCells>"
                    .to_owned(),
            ),
            (
                "overflow count",
                "<mergeCells count=\"4294967296\"><mergeCell ref=\"A1:B1\"/></mergeCells>"
                    .to_owned(),
            ),
            (
                "zero count",
                "<mergeCells count=\"0\"><mergeCell ref=\"A1:B1\"/></mergeCells>"
                    .to_owned(),
            ),
            (
                "count too small",
                "<mergeCells count=\"1\"><mergeCell ref=\"A1:B1\"/><mergeCell ref=\"C1:D1\"/></mergeCells>"
                    .to_owned(),
            ),
            (
                "count too large",
                "<mergeCells count=\"2\"><mergeCell ref=\"A1:B1\"/></mergeCells>".to_owned(),
            ),
        ] {
            let worksheet = canonical.replacen(
                "</worksheet>",
                &format!("{merge_cells}</worksheet>"),
                1,
            );
            assert_ne!(worksheet, canonical, "{name} fixture was not applied");
            let package = rewrite_package(
                &exported.value,
                &[("xl/worksheets/sheet1.xml", &worksheet)],
                &[],
            );
            let error = import_xlsx(&package, ConversionLimits::default()).unwrap_err();
            assert_eq!(
                error.code,
                ConvertErrorCode::InvalidPackage,
                "{name}: {error:?}"
            );
        }
    }

    #[test]
    fn worksheet_default_zero_dimensions_are_reported_without_being_expanded() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml").replacen(
            "<sheetData>",
            concat!(
                "<sheetFormatPr defaultRowHeight=\"0\" defaultColWidth=\"0\" ",
                "zeroHeight=\"1\"/><sheetData>"
            ),
            1,
        );
        let bytes = rewrite_package(
            &exported.value,
            &[("xl/worksheets/sheet1.xml", &worksheet)],
            &[],
        );

        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        assert!(!imported.report.is_lossless());
        for feature in [
            "unknown_worksheet_content",
            "unsupported_worksheet_attributes",
        ] {
            assert!(
                imported
                    .report
                    .outcomes()
                    .iter()
                    .any(|outcome| outcome.feature == feature),
                "missing {feature}: {:?}",
                imported.report.outcomes()
            );
        }
        assert!(!imported.report.outcomes().iter().any(|outcome| {
            matches!(
                outcome.feature.as_str(),
                "zero_row_height" | "zero_column_width"
            )
        }));
        assert!(!imported.value.sheets[0].items.iter().any(|item| matches!(
            item,
            SheetItem::RowGeometry(_) | SheetItem::ColumnGeometry(_)
        )));
    }

    #[test]
    fn noncanonical_consumed_values_are_reported_and_namespace_spoofs_are_rejected() {
        let workbook = parse_workbook(
            b"<workbook><calcPr calcId=\"7\" fullCalcOnLoad=\"0\" forceFullCalc=\"1\"/></workbook>",
            "xl/workbook.xml",
            ConversionLimits::default(),
        )
        .unwrap();
        assert!(
            workbook
                .omitted_features
                .contains("workbook_calculation_properties")
        );

        let styles = vec![StyleProperties::default()];
        let sheet_id = SheetId::parse("data").unwrap();
        let labels = BTreeMap::new();
        let defined_names = BTreeMap::new();
        let context = WorksheetParseContext {
            shared_strings: &[],
            styles: &styles,
            default_format_is_significant: false,
            sheet_id: &sheet_id,
            formula_names: FormulaNames {
                sheets: &labels,
                names: &defined_names,
                local_names: &NO_DEFINED_NAMES,
                qualified_local_names: &NO_QUALIFIED_LOCAL_NAMES,
                generated_name_spellings: &NO_GENERATED_LOCAL_NAMES,
                bare_table_names: &NO_TABLE_NAMES,
            },
            date_1904: false,
            limits: ConversionLimits::default(),
        };
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let worksheet = parse_worksheet(
            b"<worksheet><cols><col min=\"1\" max=\"1\" width=\"12\" customWidth=\"0\"/></cols><sheetData><row r=\"1\" ht=\"20\" customHeight=\"0\"/></sheetData></worksheet>",
            "xl/worksheets/sheet1.xml",
            &context,
            &mut report,
        )
        .unwrap();
        assert!(worksheet.omitted_features.contains("row_attributes"));
        assert!(worksheet.omitted_features.contains("column_attributes"));

        let table = parse_table(
            b"<table displayName=\"sales\" ref=\"A1:A2\" headerRowCount=\"0\"><autoFilter ref=\"A1:A1\"/><tableColumns count=\"1\"><tableColumn id=\"1\" name=\"Amount\"/></tableColumns></table>",
            "xl/tables/table1.xml",
            ConversionLimits::default(),
        )
        .unwrap();
        assert!(
            table
                .omitted_features
                .contains("table_header_configuration")
        );
        assert!(table.omitted_features.contains("table_filter_range"));

        let foreign_element = "<workbook xmlns:e=\"urn:evil\"><e:sheet name=\"Data\" sheetId=\"1\" id=\"rId1\"/></workbook>";
        assert!(
            parse_workbook(
                foreign_element.as_bytes(),
                "xl/workbook.xml",
                ConversionLimits::default()
            )
            .is_err()
        );
        let foreign_attribute =
            b"<workbook xmlns:e=\"urn:evil\"><sheet name=\"Data\" sheetId=\"1\" e:id=\"rId1\"/></workbook>";
        assert!(
            parse_workbook(
                foreign_attribute,
                "xl/workbook.xml",
                ConversionLimits::default()
            )
            .is_err()
        );
        let reserved_attribute_spoof = format!(
            "<workbook xmlns:xml=\"{}\"><sheet xml:name=\"Data\" sheetId=\"1\" id=\"rId1\"/></workbook>",
            std::str::from_utf8(XML_NS).unwrap()
        );
        assert!(
            parse_workbook(
                reserved_attribute_spoof.as_bytes(),
                "xl/workbook.xml",
                ConversionLimits::default()
            )
            .is_err()
        );
        let relationship_attribute_spoof = format!(
            "<table xmlns:r=\"{}\" displayName=\"sales\" ref=\"A1:A2\" r:ref=\"B1:B2\"><tableColumns count=\"1\"><tableColumn id=\"1\" name=\"Amount\"/></tableColumns></table>",
            std::str::from_utf8(OFFICE_RELATIONSHIPS_NS).unwrap()
        );
        assert!(
            parse_table(
                relationship_attribute_spoof.as_bytes(),
                "xl/tables/table1.xml",
                ConversionLimits::default()
            )
            .is_err()
        );

        let prefixed_main = format!(
            "<s:workbook xmlns:s=\"{}\"><s:calcPr calcId=\"0\" fullCalcOnLoad=\"1\" forceFullCalc=\"1\"/></s:workbook>",
            std::str::from_utf8(SPREADSHEETML_NS).unwrap()
        );
        assert!(
            parse_workbook(
                prefixed_main.as_bytes(),
                "xl/workbook.xml",
                ConversionLimits::default()
            )
            .unwrap()
            .omitted_features
            .is_empty()
        );
    }

    #[test]
    fn style_semantics_are_inventoried_without_flagging_empty_optional_tables() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let canonical = package_text(&exported.value, "xl/styles.xml");
        let benign = canonical.replace(
            "</styleSheet>",
            "<dxfs count=\"0\"/><tableStyles count=\"0\"/></styleSheet>",
        );
        let benign_features = parse_styles(
            benign.as_bytes(),
            "xl/styles.xml",
            ConversionLimits::default(),
        )
        .unwrap()
        .unsupported;
        assert!(benign_features.is_empty(), "{benign_features:?}");

        let adversarial = canonical
            .replacen("borderId=\"0\"/></cellStyleXfs>", "borderId=\"0\" applyFont=\"1\"/></cellStyleXfs>", 1)
            .replacen("applyFill=\"1\"", "applyFill=\"0\"", 1)
            .replacen("name=\"Normal\"", "name=\"Custom\"", 1)
            .replace(
                "</styleSheet>",
                "<dxfs count=\"1\"><dxf/></dxfs><tableStyles count=\"1\" defaultTableStyle=\"TableStyleMedium2\"/></styleSheet>",
            );
        let adversarial_features = parse_styles(
            adversarial.as_bytes(),
            "xl/styles.xml",
            ConversionLimits::default(),
        )
        .unwrap()
        .unsupported;
        for expected in [
            "xlsx_style_base_formats",
            "xlsx_style_apply_flags",
            "xlsx_style_named_styles",
            "xlsx_style_differential_formats",
            "xlsx_style_table_defaults",
        ] {
            assert!(
                adversarial_features.contains(expected),
                "missing {expected}: {adversarial_features:?}"
            );
        }
    }

    #[test]
    fn style_counts_and_references_are_strictly_validated() {
        let limits = ConversionLimits::default();
        let count_mismatch = "<styleSheet><fonts count=\"2\"><font/></fonts><fills count=\"1\"><fill/></fills><cellStyleXfs count=\"1\"><xf/></cellStyleXfs><cellXfs count=\"1\"><xf fontId=\"0\" fillId=\"0\" xfId=\"0\"/></cellXfs></styleSheet>";
        assert!(parse_styles(count_mismatch.as_bytes(), "xl/styles.xml", limits).is_err());

        let bad_font = "<styleSheet><fonts count=\"1\"><font/></fonts><fills count=\"1\"><fill/></fills><cellStyleXfs count=\"1\"><xf/></cellStyleXfs><cellXfs count=\"1\"><xf fontId=\"1\" fillId=\"0\" xfId=\"0\"/></cellXfs></styleSheet>";
        assert!(parse_styles(bad_font.as_bytes(), "xl/styles.xml", limits).is_err());

        let bad_number = "<styleSheet><fonts count=\"1\"><font/></fonts><fills count=\"1\"><fill/></fills><cellStyleXfs count=\"1\"><xf/></cellStyleXfs><cellXfs count=\"1\"><xf fontId=\"0\" fillId=\"0\" numFmtId=\"164\" xfId=\"0\"/></cellXfs></styleSheet>";
        assert!(parse_styles(bad_number.as_bytes(), "xl/styles.xml", limits).is_err());

        let bad_base = "<styleSheet><fonts count=\"1\"><font/></fonts><fills count=\"1\"><fill/></fills><cellStyleXfs count=\"1\"><xf/></cellStyleXfs><cellXfs count=\"1\"><xf fontId=\"0\" fillId=\"0\" xfId=\"1\"/></cellXfs></styleSheet>";
        assert!(parse_styles(bad_base.as_bytes(), "xl/styles.xml", limits).is_err());
    }

    #[test]
    fn font_size_component_requires_positive_finite_values() {
        for value in ["0", "-1", "NaN", "inf", "-inf", "Infinity"] {
            let xml = format!("<sz val=\"{value}\"/>");
            let mut reader = Reader::from_reader(xml.as_bytes());
            let Event::Empty(element) = reader.read_event().unwrap() else {
                panic!("font size fixture is not an empty element");
            };
            let mut font = StyleProperties::default();
            let error =
                update_font_component(&reader, &element, "xl/styles.xml", &mut font).unwrap_err();
            assert_eq!(error.code, ConvertErrorCode::InvalidPackage, "{value}");
            assert_eq!(error.message, "font size must be finite and positive");
        }

        let xml = "<sz val=\"11.5\"/>";
        let mut reader = Reader::from_reader(xml.as_bytes());
        let Event::Empty(element) = reader.read_event().unwrap() else {
            panic!("font size fixture is not an empty element");
        };
        let mut font = StyleProperties::default();
        update_font_component(&reader, &element, "xl/styles.xml", &mut font).unwrap();
        assert_eq!(font.font_size, Some(11.5));
    }

    #[test]
    fn style_parser_rejects_non_positive_or_non_finite_font_sizes() {
        for value in ["0", "-1", "NaN", "inf", "-inf", "Infinity"] {
            let styles = format!(
                "<styleSheet><fonts count=\"1\"><font><sz val=\"{value}\"/></font></fonts><fills count=\"1\"><fill/></fills><cellStyleXfs count=\"1\"><xf/></cellStyleXfs><cellXfs count=\"1\"><xf fontId=\"0\" fillId=\"0\" xfId=\"0\"/></cellXfs></styleSheet>"
            );
            let error = parse_styles(
                styles.as_bytes(),
                "xl/styles.xml",
                ConversionLimits::default(),
            )
            .unwrap_err();
            assert_eq!(error.code, ConvertErrorCode::InvalidPackage, "{value}");
        }
    }

    #[test]
    fn xlsx_import_rejects_invalid_font_sizes() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let canonical = package_text(&exported.value, "xl/styles.xml");
        for value in ["0", "-1", "NaN", "inf", "-inf", "Infinity"] {
            let styles = canonical.replacen(
                "<font></font>",
                &format!("<font><sz val=\"{value}\"/></font>"),
                1,
            );
            assert_ne!(styles, canonical, "font fixture was not applied: {value}");
            let bytes = rewrite_package(&exported.value, &[("xl/styles.xml", &styles)], &[]);
            let error = import_xlsx(&bytes, ConversionLimits::default()).unwrap_err();
            assert_eq!(error.code, ConvertErrorCode::InvalidPackage, "{value}");
        }
    }

    #[test]
    fn duplicate_labels_namespaces_and_global_table_limit_are_rejected() {
        assert!(reject_case_insensitive_duplicates(["Data", "data"], "part", "sheet").is_err());

        let table_id = TableId::parse("sales").unwrap();
        let mut tables = BTreeMap::new();
        tables.insert("sales".to_owned(), table_id);
        let name = DefinedName {
            name: "SALES".to_owned(),
            expression: "Data!A1".to_owned(),
            local_sheet: None,
        };
        assert!(
            import_defined_names(
                &[name],
                &[WorkbookSheet {
                    label: "Data".to_owned(),
                    relationship: "rId1".to_owned(),
                }],
                &[SheetId::parse("data").unwrap()],
                &tables,
                &BTreeMap::new(),
                &BTreeSet::new(),
                &mut ConversionReport::new(
                    FormatDescriptor::xlsx(),
                    FormatDescriptor::marksheet_ir()
                ),
            )
            .is_err()
        );

        let mut builtin_report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let builtins = import_defined_names(
            &[DefinedName {
                name: "_xlnm.Print_Area".to_owned(),
                expression: "Data!A1".to_owned(),
                local_sheet: None,
            }],
            &[WorkbookSheet {
                label: "Data".to_owned(),
                relationship: "rId1".to_owned(),
            }],
            &[SheetId::parse("data").unwrap()],
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeSet::new(),
            &mut builtin_report,
        )
        .unwrap();
        assert!(builtins.names.is_empty());
        assert!(builtins.omitted.is_empty());
        assert!(!builtin_report.finish().is_lossless());

        let sales_id = TableId::parse("sales").unwrap();
        let mut table_names = BTreeMap::new();
        table_names.insert("sales".to_owned(), sales_id.clone());
        let mut headers = BTreeMap::new();
        headers.insert(sales_id, TableHeaderIndex::from_iter(["Amount".to_owned()]));
        // A name pointing at a column its table does not have is ordinary
        // leftover workbook state -- real published workbooks carry names for
        // deleted columns, array constants and sort bookkeeping -- so it is
        // dropped with the reason reported rather than failing the import.
        let mut missing_column_report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let missing_column = import_defined_names(
            &[DefinedName {
                name: "missing_column".to_owned(),
                expression: "sales[Missing]".to_owned(),
                local_sheet: None,
            }],
            &[],
            &[],
            &table_names,
            &headers,
            &BTreeSet::new(),
            &mut missing_column_report,
        )
        .unwrap();
        assert!(missing_column.names.is_empty());
        assert_eq!(missing_column.omitted.len(), 1);
        assert!(!missing_column_report.finish().is_lossless());

        // A target beyond the XLSX grid is a property of that one name, so it
        // is omitted per-name rather than failing the whole import.
        let outside_name = DefinedName {
            name: "outside".to_owned(),
            expression: "Data!XFE1".to_owned(),
            local_sheet: None,
        };
        let mut outside_report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let outside = import_defined_names(
            &[outside_name],
            &[WorkbookSheet {
                label: "Data".to_owned(),
                relationship: "rId1".to_owned(),
            }],
            &[SheetId::parse("data").unwrap()],
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeSet::new(),
            &mut outside_report,
        )
        .unwrap();
        assert!(outside.names.is_empty());
        assert_eq!(outside.omitted.len(), 1);
        assert!(!outside_report.finish().is_lossless());

        let table_sheet = |id: &str, table: &str| Sheet {
            id: SheetId::parse(id).unwrap(),
            label: id.to_owned(),
            items: vec![SheetItem::Table(Table {
                id: TableId::parse(table).unwrap(),
                block: Block::new(
                    Coordinate::parse("A1").unwrap(),
                    vec![vec![Cell::new(Value::Text("Header".to_owned()))]],
                )
                .unwrap(),
                origin: None,
            })],
            origin: None,
        };
        let workbook = Workbook {
            sheets: vec![
                table_sheet("one", "one_table"),
                table_sheet("two", "two_table"),
            ],
            ..Workbook::default()
        };
        let exported = export_xlsx(&workbook, ConversionLimits::default()).unwrap();
        let limits = ConversionLimits {
            max_tables: 1,
            ..ConversionLimits::default()
        };
        assert_eq!(
            import_xlsx(&exported.value, limits).unwrap_err().code,
            ConvertErrorCode::ResourceLimit
        );

        let limits = ConversionLimits {
            max_cells: 3,
            ..ConversionLimits::default()
        };
        assert_eq!(
            import_xlsx(&exported.value, limits).unwrap_err().code,
            ConvertErrorCode::ResourceLimit
        );
    }

    #[test]
    fn local_name_scope_validation_is_case_insensitive_and_scope_specific() {
        let sheets = vec![
            WorkbookSheet {
                label: "Data".to_owned(),
                relationship: "rId1".to_owned(),
            },
            WorkbookSheet {
                label: "Other".to_owned(),
                relationship: "rId2".to_owned(),
            },
        ];
        let allowed = vec![
            DefinedName {
                name: "rate".to_owned(),
                expression: "Data!A1".to_owned(),
                local_sheet: None,
            },
            DefinedName {
                name: "RATE".to_owned(),
                expression: "Data!A1".to_owned(),
                local_sheet: Some(0),
            },
            DefinedName {
                name: "Rate".to_owned(),
                expression: "Other!A1".to_owned(),
                local_sheet: Some(1),
            },
        ];
        let globals = assign_name_identifiers(&allowed).unwrap();
        let locals =
            assign_local_name_identifiers(&allowed, &sheets, &globals, "xl/workbook.xml").unwrap();
        let ids: BTreeSet<_> = std::iter::once(globals["rate"].as_str())
            .chain(
                locals
                    .by_sheet
                    .iter()
                    .flat_map(|scope| scope.values().map(NameId::as_str)),
            )
            .collect();
        assert_eq!(
            ids.len(),
            3,
            "global and both local scopes need distinct IDs"
        );

        let mut duplicate = allowed;
        duplicate.push(DefinedName {
            name: "rAtE".to_owned(),
            expression: "Data!B1".to_owned(),
            local_sheet: Some(0),
        });
        let globals = assign_name_identifiers(&duplicate).unwrap();
        let error = assign_local_name_identifiers(&duplicate, &sheets, &globals, "xl/workbook.xml")
            .unwrap_err();
        assert!(error.message.contains("one sheet scope"), "{error:?}");
    }

    #[test]
    fn malformed_and_out_of_range_local_sheet_ids_are_rejected() {
        let malformed = br#"<workbook><sheets><sheet name="Data" sheetId="1" id="rId1"/></sheets><definedNames><definedName name="rate" localSheetId="x">Data!A1</definedName></definedNames></workbook>"#;
        let error =
            parse_workbook(malformed, "xl/workbook.xml", ConversionLimits::default()).unwrap_err();
        assert!(
            error.message.contains("localSheetId is invalid"),
            "{error:?}"
        );

        let names = [DefinedName {
            name: "rate".to_owned(),
            expression: "Data!A1".to_owned(),
            local_sheet: Some(1),
        }];
        let sheets = [WorkbookSheet {
            label: "Data".to_owned(),
            relationship: "rId1".to_owned(),
        }];
        let error =
            assign_local_name_identifiers(&names, &sheets, &BTreeMap::new(), "xl/workbook.xml")
                .unwrap_err();
        assert!(
            error.message.contains("does not identify a workbook sheet"),
            "{error:?}"
        );
    }

    #[test]
    fn local_source_names_still_share_the_table_display_namespace() {
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let error = import_defined_names(
            &[DefinedName {
                name: "Sales".to_owned(),
                expression: "Data!A1".to_owned(),
                local_sheet: Some(0),
            }],
            &[WorkbookSheet {
                label: "Data".to_owned(),
                relationship: "rId1".to_owned(),
            }],
            &[SheetId::parse("data").unwrap()],
            &BTreeMap::from([("sales".to_owned(), TableId::parse("sales").unwrap())]),
            &BTreeMap::new(),
            &BTreeSet::new(),
            &mut report,
        )
        .unwrap_err();
        assert!(error.message.contains("display names share"), "{error:?}");
    }

    #[test]
    fn generated_local_id_is_rewritten_around_a_later_table_collision() {
        let source_names = [DefinedName {
            name: "rate".to_owned(),
            expression: "Data!$A$1".to_owned(),
            local_sheet: Some(0),
        }];
        let source_sheets = [WorkbookSheet {
            label: "Data".to_owned(),
            relationship: "rId1".to_owned(),
        }];
        let globals = BTreeMap::new();
        let mut locals = assign_local_name_identifiers(
            &source_names,
            &source_sheets,
            &globals,
            "xl/workbook.xml",
        )
        .unwrap();
        let temporary = locals.by_sheet[0]["rate"].clone();
        let table = TableId::parse(temporary.as_str()).unwrap();
        let mut sheets = vec![Sheet {
            id: SheetId::parse("data").unwrap(),
            label: "Data".to_owned(),
            items: vec![SheetItem::Block(
                Block::new(
                    Coordinate::parse("A1").unwrap(),
                    vec![vec![
                        Cell::new(Value::Formula(
                            FormulaSource::new(format!("={temporary}*2")).unwrap(),
                        )),
                        Cell::new(Value::Formula(
                            FormulaSource::new(format!("={temporary}_name+1")).unwrap(),
                        )),
                    ]],
                )
                .unwrap(),
            )],
            origin: None,
        }];

        disambiguate_local_name_ids(
            &mut locals,
            &globals,
            &BTreeSet::from([table.as_str().to_owned()]),
            &mut sheets,
            "xl/workbook.xml",
            ConversionLimits::default(),
        )
        .unwrap();

        let final_id = &locals.by_sheet[0]["rate"];
        assert_ne!(final_id, &temporary);
        assert_ne!(final_id.as_str(), format!("{temporary}_name"));
        let SheetItem::Block(block) = &sheets[0].items[0] else {
            panic!("missing block")
        };
        assert_eq!(
            block.cells[0][0].value,
            Value::Formula(FormulaSource::new(format!("={final_id}*2")).unwrap())
        );
        assert_eq!(
            block.cells[0][1].value,
            Value::Formula(FormulaSource::new(format!("={temporary}_name+1")).unwrap()),
            "a later generated ID must not capture an unresolved formula token"
        );
    }

    #[test]
    fn generated_global_id_is_rewritten_around_a_later_table_collision() {
        let temporary = NameId::parse("my_sales").unwrap();
        let table = TableId::parse("my_sales").unwrap();
        let mut globals = BTreeMap::from([("my.sales".to_owned(), temporary.clone())]);
        let locals = LocalNameIdentifiers {
            by_sheet: Vec::new(),
            qualified: BTreeMap::new(),
        };
        let mut sheets = vec![Sheet {
            id: SheetId::parse("data").unwrap(),
            label: "Data".to_owned(),
            items: vec![
                SheetItem::Block(
                    Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![vec![
                            Cell::new(Value::Formula(
                                FormulaSource::new(format!("={temporary}+1")).unwrap(),
                            )),
                            Cell::new(Value::Formula(
                                FormulaSource::new(format!("={temporary}_name+2")).unwrap(),
                            )),
                        ]],
                    )
                    .unwrap(),
                ),
                SheetItem::Table(Table {
                    id: table.clone(),
                    block: Block::new(
                        Coordinate::parse("A3").unwrap(),
                        vec![vec![Cell::new(Value::Formula(
                            FormulaSource::new(format!("={temporary}+3")).unwrap(),
                        ))]],
                    )
                    .unwrap(),
                    origin: None,
                }),
                SheetItem::Fill(Fill {
                    target: FillTarget::Range(Range::parse("A5:A6").unwrap()),
                    formula: FormulaSource::new(format!("={temporary}+4")).unwrap(),
                    origin: None,
                }),
            ],
            origin: None,
        }];

        disambiguate_global_name_ids(
            &mut globals,
            &locals,
            &BTreeSet::from([table.as_str().to_owned()]),
            &mut sheets,
            "xl/workbook.xml",
            ConversionLimits::default(),
        )
        .unwrap();

        let final_id = &globals["my.sales"];
        assert_ne!(final_id, &temporary);
        assert_ne!(final_id.as_str(), format!("{temporary}_name"));
        let SheetItem::Block(block) = &sheets[0].items[0] else {
            panic!("missing block")
        };
        assert_eq!(
            block.cells[0][0].value,
            Value::Formula(FormulaSource::new(format!("={final_id}+1")).unwrap())
        );
        assert_eq!(
            block.cells[0][1].value,
            Value::Formula(FormulaSource::new(format!("={temporary}_name+2")).unwrap()),
            "a delayed generated ID must not capture an unresolved formula token"
        );
        let SheetItem::Table(table) = &sheets[0].items[1] else {
            panic!("missing table")
        };
        assert_eq!(
            table.block.cells[0][0].value,
            Value::Formula(FormulaSource::new(format!("={final_id}+3")).unwrap())
        );
        let SheetItem::Fill(fill) = &sheets[0].items[2] else {
            panic!("missing fill")
        };
        assert_eq!(
            fill.formula,
            FormulaSource::new(format!("={final_id}+4")).unwrap()
        );
    }

    #[test]
    fn normalized_global_id_never_captures_an_unresolved_xlsx_name() {
        let names = BTreeMap::from([("my.sales".to_owned(), NameId::parse("my_sales").unwrap())]);
        let generated = BTreeSet::from(["my_sales".to_owned()]);
        assert_eq!(
            translate_excel_formula(
                "my_sales+1",
                FormulaNames {
                    sheets: &NO_SHEET_LABELS,
                    names: &names,
                    local_names: &NO_DEFINED_NAMES,
                    qualified_local_names: &NO_QUALIFIED_LOCAL_NAMES,
                    generated_name_spellings: &generated,
                    bare_table_names: &NO_TABLE_NAMES,
                },
                usize::MAX,
                None,
            )
            .unwrap()
            .source,
            "=#NAME?+1",
            "the valid XLSX name My.Sales does not make my_sales resolve"
        );
    }

    #[test]
    fn bare_table_name_precedes_the_generated_global_name_guard() {
        let names = BTreeMap::from([("my.sales".to_owned(), NameId::parse("my_sales").unwrap())]);
        let generated = BTreeSet::from(["my_sales".to_owned()]);
        let tables = BTreeMap::from([
            ("my_sales".to_owned(), TableId::parse("my_sales").unwrap()),
            ("my.sales".to_owned(), TableId::parse("my_sales").unwrap()),
        ]);
        assert_eq!(
            translate_excel_formula(
                "SUM(my_sales)",
                FormulaNames {
                    sheets: &NO_SHEET_LABELS,
                    names: &names,
                    local_names: &NO_DEFINED_NAMES,
                    qualified_local_names: &NO_QUALIFIED_LOCAL_NAMES,
                    generated_name_spellings: &generated,
                    bare_table_names: &tables,
                },
                usize::MAX,
                None,
            )
            .unwrap()
            .source,
            "=SUM(my_sales[#Data])"
        );
        assert_eq!(
            translate_excel_formula(
                "SUM(My.Sales[Amount])",
                FormulaNames {
                    sheets: &NO_SHEET_LABELS,
                    names: &names,
                    local_names: &NO_DEFINED_NAMES,
                    qualified_local_names: &NO_QUALIFIED_LOCAL_NAMES,
                    generated_name_spellings: &generated,
                    bare_table_names: &tables,
                },
                usize::MAX,
                None,
            )
            .unwrap()
            .source,
            "=SUM(my_sales[Amount])"
        );
    }

    #[test]
    fn table_relationship_preflight_obeys_the_remaining_table_budget() {
        let error = worksheet_table_relationships(
            b"<worksheet><tableParts><tablePart id=\"rId1\"/><tablePart id=\"rId2\"/></tableParts></worksheet>",
            "xl/worksheets/sheet1.xml",
            1,
        )
        .unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::ResourceLimit);
        assert!(error.message.contains("table count"));

        let duplicate_at_limit = worksheet_table_relationships(
            b"<worksheet><tableParts><tablePart id=\"rId1\"/><tablePart id=\"rId1\"/></tableParts></worksheet>",
            "xl/worksheets/sheet1.xml",
            1,
        )
        .unwrap_err();
        assert_eq!(duplicate_at_limit.code, ConvertErrorCode::ResourceLimit);
    }

    #[test]
    fn import_resource_and_grid_limits_cover_all_semantic_tables() {
        let limits = ConversionLimits {
            max_shared_strings: 0,
            ..ConversionLimits::default()
        };
        assert_eq!(
            parse_shared_strings(
                b"<sst><si><t>one</t></si></sst>",
                "xl/sharedStrings.xml",
                limits,
            )
            .unwrap_err()
            .code,
            ConvertErrorCode::ResourceLimit
        );

        let num_formats = "<styleSheet><numFmts count=\"2\"><numFmt numFmtId=\"164\" formatCode=\"0\"/><numFmt numFmtId=\"165\" formatCode=\"0.0\"/></numFmts><fonts count=\"1\"><font/></fonts><fills count=\"1\"><fill/></fills><cellStyleXfs count=\"1\"><xf/></cellStyleXfs><cellXfs count=\"1\"><xf fontId=\"0\" fillId=\"0\" xfId=\"0\"/></cellXfs></styleSheet>";
        let limits = ConversionLimits {
            max_styles: 1,
            ..ConversionLimits::default()
        };
        assert_eq!(
            parse_styles(num_formats.as_bytes(), "xl/styles.xml", limits)
                .unwrap_err()
                .code,
            ConvertErrorCode::ResourceLimit
        );

        let outside_table = "<table displayName=\"outside\" ref=\"XFE1:XFE1\"><tableColumns count=\"1\"><tableColumn id=\"1\" name=\"Header\"/></tableColumns></table>";
        assert!(
            parse_table(
                outside_table.as_bytes(),
                "xl/tables/table1.xml",
                ConversionLimits::default(),
            )
            .is_err()
        );

        let styles = vec![StyleProperties::default()];
        let sheet_id = SheetId::parse("data").unwrap();
        let labels = BTreeMap::new();
        let defined_names = BTreeMap::new();
        let context = WorksheetParseContext {
            shared_strings: &[],
            styles: &styles,
            default_format_is_significant: false,
            sheet_id: &sheet_id,
            formula_names: FormulaNames {
                sheets: &labels,
                names: &defined_names,
                local_names: &NO_DEFINED_NAMES,
                qualified_local_names: &NO_QUALIFIED_LOCAL_NAMES,
                generated_name_spellings: &NO_GENERATED_LOCAL_NAMES,
                bare_table_names: &NO_TABLE_NAMES,
            },
            date_1904: false,
            limits: ConversionLimits::default(),
        };
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        assert!(
            parse_worksheet(
                b"<worksheet><sheetData><row r=\"1048577\" ht=\"12\"/></sheetData></worksheet>",
                "xl/worksheets/sheet1.xml",
                &context,
                &mut report,
            )
            .is_err()
        );
        assert!(
            parse_worksheet(
                b"<worksheet><cols><col min=\"1\" max=\"16385\" width=\"12\"/></cols></worksheet>",
                "xl/worksheets/sheet1.xml",
                &context,
                &mut report,
            )
            .is_err()
        );

        let formula_workbook = Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![vec![Cell::new(Value::Formula(
                            FormulaSource::new("=1+1").unwrap(),
                        ))]],
                    )
                    .unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        };
        let exported = export_xlsx(&formula_workbook, ConversionLimits::default()).unwrap();
        let limits = ConversionLimits {
            max_formulas: 0,
            ..ConversionLimits::default()
        };
        assert_eq!(
            import_xlsx(&exported.value, limits).unwrap_err().code,
            ConvertErrorCode::ResourceLimit
        );
    }

    fn named_range_workbook(formula: &str) -> Workbook {
        Workbook {
            names: vec![Name {
                id: NameId::parse("total").unwrap(),
                target: NameTarget::Range(SheetRange {
                    sheet: SheetId::parse("data").unwrap(),
                    range: Range::parse("A1:A2").unwrap(),
                }),
                origin: None,
            }],
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        Coordinate::parse("A1").unwrap(),
                        vec![
                            vec![Cell::new(Value::Number(1.0))],
                            vec![Cell::new(Value::Number(2.0))],
                            vec![Cell::new(Value::Formula(
                                FormulaSource::new(formula).unwrap(),
                            ))],
                        ],
                    )
                    .unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        }
    }

    fn global_name_table_collision_package() -> Vec<u8> {
        // Marksheet itself correctly forbids a table and name with the same
        // ID, so start with a distinct source name and alter only the OOXML
        // definedName spelling to the valid Excel name that normalizes onto
        // the table's destination ID.
        let source = Workbook {
            names: vec![Name {
                id: NameId::parse("my_sales_name").unwrap(),
                target: NameTarget::Cell(SheetCoordinate {
                    sheet: SheetId::parse("data").unwrap(),
                    coordinate: Coordinate::parse("A2").unwrap(),
                }),
                origin: None,
            }],
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "data".to_owned(),
                items: vec![
                    SheetItem::Table(Table {
                        id: TableId::parse("my_sales").unwrap(),
                        block: Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![
                                vec![
                                    Cell::new(Value::Text("Amount".to_owned())),
                                    Cell::new(Value::Text("Computed".to_owned())),
                                ],
                                vec![Cell::new(Value::Number(10.0)), Cell::new(Value::Blank)],
                            ],
                        )
                        .unwrap(),
                        origin: None,
                    }),
                    SheetItem::Fill(Fill {
                        target: FillTarget::TableColumn {
                            table: TableId::parse("my_sales").unwrap(),
                            header: "Computed".to_owned(),
                        },
                        formula: FormulaSource::new("=my_sales_name*2").unwrap(),
                        origin: None,
                    }),
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("D1").unwrap(),
                            vec![vec![Cell::new(Value::Formula(
                                FormulaSource::new("=my_sales_name+1").unwrap(),
                            ))]],
                        )
                        .unwrap(),
                    ),
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("D2").unwrap(),
                            vec![vec![Cell::new(Value::Formula(
                                FormulaSource::new("=SUM(my_sales[Amount])").unwrap(),
                            ))]],
                        )
                        .unwrap(),
                    ),
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("H1").unwrap(),
                            vec![vec![Cell::new(Value::Formula(
                                FormulaSource::new("=SUM(my_sales[#Data])").unwrap(),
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
        let workbook = package_text(&exported.value, "xl/workbook.xml")
            .replace("name=\"my_sales_name\"", "name=\"My.Sales\"");
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml")
            .replace("<f>my_sales_name+1</f>", "<f>My.Sales+1</f><v>999</v>")
            .replace(
                "<f>SUM(my_sales[#Data])</f>",
                "<f>SUM(my_sales)</f><v>5</v>",
            );
        let table = package_text(&exported.value, "xl/tables/table1.xml")
            .replace("my_sales_name*2", "My.Sales*2");
        rewrite_package(
            &exported.value,
            &[
                ("xl/workbook.xml", &workbook),
                ("xl/worksheets/sheet1.xml", &worksheet),
                ("xl/tables/table1.xml", &table),
            ],
            &[],
        )
    }

    fn local_name_package(target: &str) -> Vec<u8> {
        let source = Workbook {
            names: vec![Name {
                id: NameId::parse("local_note").unwrap(),
                target: NameTarget::Cell(SheetCoordinate {
                    sheet: SheetId::parse("other").unwrap(),
                    coordinate: Coordinate::parse("A1").unwrap(),
                }),
                origin: None,
            }],
            sheets: vec![
                Sheet {
                    id: SheetId::parse("data").unwrap(),
                    label: "Data".to_owned(),
                    items: vec![SheetItem::Block(
                        Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![vec![
                                Cell::new(Value::Number(10.0)),
                                Cell::new(Value::Formula(
                                    FormulaSource::new("=local_note*2").unwrap(),
                                )),
                            ]],
                        )
                        .unwrap(),
                    )],
                    origin: None,
                },
                Sheet {
                    id: SheetId::parse("other").unwrap(),
                    label: "Other".to_owned(),
                    items: vec![SheetItem::Block(
                        Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![vec![
                                Cell::new(Value::Number(100.0)),
                                Cell::new(Value::Formula(
                                    FormulaSource::new("=local_note*4").unwrap(),
                                )),
                                Cell::new(Value::Formula(
                                    FormulaSource::new("=local_note*5").unwrap(),
                                )),
                                Cell::new(Value::Formula(
                                    FormulaSource::new("=local_note*6").unwrap(),
                                )),
                            ]],
                        )
                        .unwrap(),
                    )],
                    origin: None,
                },
            ],
            ..Workbook::default()
        };
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let workbook = package_text(&exported.value, "xl/workbook.xml").replace(
            "</definedNames>",
            &format!(
                "<definedName name=\"Local_Note\" localSheetId=\"0\">{target}</definedName></definedNames>"
            ),
        );
        let data = package_text(&exported.value, "xl/worksheets/sheet1.xml")
            .replace("<f>local_note*2</f>", "<f>LOCAL_NOTE*2</f>");
        let other = package_text(&exported.value, "xl/worksheets/sheet2.xml")
            .replace("<f>local_note*4</f>", "<f>Local_Note*4</f>")
            .replace("<f>local_note*5</f>", "<f>Data!Local_Note*5</f>")
            .replace("<f>local_note*6</f>", "<f>'Data'!Local_Note*6</f>");
        rewrite_package(
            &exported.value,
            &[
                ("xl/workbook.xml", &workbook),
                ("xl/worksheets/sheet1.xml", &data),
                ("xl/worksheets/sheet2.xml", &other),
            ],
            &[],
        )
    }

    fn imported_cell_value<'a>(workbook: &'a Workbook, sheet: &str, cell: &str) -> &'a Value {
        let coordinate = Coordinate::parse(cell).unwrap();
        workbook
            .sheets
            .iter()
            .find(|candidate| candidate.id.as_str() == sheet)
            .and_then(|sheet| {
                sheet.items.iter().find_map(|item| match item {
                    SheetItem::Block(block) if block.anchor == coordinate => {
                        Some(&block.cells[0][0].value)
                    }
                    _ => None,
                })
            })
            .unwrap_or_else(|| panic!("missing {sheet}!{cell}"))
    }

    #[test]
    fn normalized_global_name_and_table_ids_are_disambiguated_and_round_trip() {
        let imported = import_xlsx(
            &global_name_table_collision_package(),
            ConversionLimits::default(),
        )
        .unwrap();

        assert!(imported.value.sheets[0].items.iter().any(
            |item| matches!(item, SheetItem::Table(table) if table.id.as_str() == "my_sales")
        ));
        assert_eq!(imported.value.names.len(), 1);
        let name = &imported.value.names[0];
        assert_eq!(name.id.as_str(), "my_sales_name");
        assert_eq!(
            imported_cell_value(&imported.value, "data", "D1"),
            &Value::Formula(FormulaSource::new(format!("={}+1", name.id)).unwrap())
        );
        assert_eq!(
            imported_cell_value(&imported.value, "data", "D2"),
            &Value::Formula(FormulaSource::new("=SUM(my_sales[Amount])").unwrap()),
            "a structured table reference must not be renamed as a name"
        );
        assert_eq!(
            imported_cell_value(&imported.value, "data", "H1"),
            &Value::Formula(FormulaSource::new("=SUM(my_sales[#Data])").unwrap()),
            "a bare table name must remain a table-data reference rather than a generated name"
        );
        assert_eq!(
            imported.value.sheets[0]
                .items
                .iter()
                .find_map(|item| match item {
                    SheetItem::Fill(fill) => Some(&fill.formula),
                    _ => None,
                }),
            Some(&FormulaSource::new(format!("={}*2", name.id)).unwrap()),
            "a calculated-column fill must receive the same typed name rewrite"
        );
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "named_ranges"
                && outcome.outcome == crate::FeatureOutcome::Approximated
                && outcome.detail.as_deref().is_some_and(|detail| {
                    detail.contains("My.Sales") && detail.contains("my_sales_name")
                })
        }));
        assert!(!imported.report.is_lossless());
        assert!(imported.report.outcomes().iter().all(|outcome| {
            !matches!(
                outcome.outcome,
                crate::FeatureOutcome::Omitted | crate::FeatureOutcome::Unsupported
            )
        }));
        assert!(imported.report.outcomes().iter().all(|outcome| {
            outcome.feature != "named_ranges"
                || !outcome
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.ends_with("assigned Marksheet ID my_sales"))
        }));

        let engine = ReferenceCalcEngine;
        let prepared = engine.prepare(&imported.value, CalcLimits::default());
        assert!(
            prepared.diagnostics.is_empty(),
            "{:?}",
            prepared.diagnostics
        );
        let mut calculation = prepared.calculation.unwrap();
        for (cell, expected) in [("B2", 20.0), ("D1", 11.0), ("D2", 10.0), ("H1", 30.0)] {
            let result = engine.calculate(
                &mut calculation,
                &CalculationRequest::new(
                    SheetId::parse("data").unwrap(),
                    Range::parse(cell).unwrap(),
                ),
            );
            assert_eq!(result.cells[0].value, CalcValue::Number(expected), "{cell}");
        }

        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        assert!(
            reexported.report.is_lossless(),
            "{:?}",
            reexported.report.outcomes()
        );
        let reimported = import_xlsx(&reexported.value, ConversionLimits::default()).unwrap();
        assert!(
            reimported.report.is_lossless(),
            "{:?}",
            reimported.report.outcomes()
        );
        assert_eq!(reimported.value.names[0].id.as_str(), "my_sales_name");
        assert!(reimported.value.sheets[0].items.iter().any(
            |item| matches!(item, SheetItem::Table(table) if table.id.as_str() == "my_sales")
        ));
        assert_eq!(
            imported_cell_value(&reimported.value, "data", "D1"),
            &Value::Formula(FormulaSource::new("=my_sales_name+1").unwrap())
        );
        assert_eq!(
            imported_cell_value(&reimported.value, "data", "H1"),
            &Value::Formula(FormulaSource::new("=SUM(my_sales[#Data])").unwrap())
        );
        assert_eq!(
            reimported.value.sheets[0]
                .items
                .iter()
                .find_map(|item| match item {
                    SheetItem::Fill(fill) => Some(&fill.formula),
                    _ => None,
                }),
            Some(&FormulaSource::new("=my_sales_name*2").unwrap())
        );
        let prepared = engine.prepare(&reimported.value, CalcLimits::default());
        assert!(
            prepared.diagnostics.is_empty(),
            "{:?}",
            prepared.diagnostics
        );
        let mut calculation = prepared.calculation.unwrap();
        for (cell, expected) in [("B2", 20.0), ("D1", 11.0), ("D2", 10.0), ("H1", 30.0)] {
            let result = engine.calculate(
                &mut calculation,
                &CalculationRequest::new(
                    SheetId::parse("data").unwrap(),
                    Range::parse(cell).unwrap(),
                ),
            );
            assert_eq!(result.cells[0].value, CalcValue::Number(expected), "{cell}");
        }
    }

    #[test]
    fn representable_local_names_are_promoted_with_scope_aware_formula_rewrites() {
        let imported = import_xlsx(
            &local_name_package("'Data'!$A$1"),
            ConversionLimits::default(),
        )
        .unwrap();

        let local = imported
            .value
            .names
            .iter()
            .find(|name| name.id.as_str() != "local_note")
            .expect("local name was promoted");
        assert_eq!(
            local.target,
            NameTarget::Cell(SheetCoordinate {
                sheet: SheetId::parse("data").unwrap(),
                coordinate: Coordinate::parse("A1").unwrap(),
            })
        );
        let local_id = local.id.as_str();
        assert_eq!(
            imported_cell_value(&imported.value, "data", "B1"),
            &Value::Formula(FormulaSource::new(format!("={local_id}*2")).unwrap())
        );
        assert_eq!(
            imported_cell_value(&imported.value, "other", "B1"),
            &Value::Formula(FormulaSource::new("=local_note*4").unwrap()),
            "the same-spelled global must remain active outside the local scope"
        );
        assert_eq!(
            imported_cell_value(&imported.value, "other", "C1"),
            &Value::Formula(FormulaSource::new(format!("={local_id}*5")).unwrap()),
            "a qualified cross-sheet local reference must reach the promoted name"
        );
        assert_eq!(
            imported_cell_value(&imported.value, "other", "D1"),
            &Value::Formula(FormulaSource::new(format!("={local_id}*6")).unwrap()),
            "a quoted cross-sheet local reference must reach the promoted name"
        );
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "named_ranges"
                && outcome.outcome == crate::FeatureOutcome::Approximated
                && outcome.detail.as_deref().is_some_and(|detail| {
                    detail.contains("sheet-scoped") && detail.contains("workbook-scoped")
                })
        }));

        let engine = ReferenceCalcEngine;
        let prepared = engine.prepare(&imported.value, CalcLimits::default());
        assert!(
            prepared.diagnostics.is_empty(),
            "{:?}",
            prepared.diagnostics
        );
        let mut calculation = prepared.calculation.unwrap();
        for (sheet, cell, expected) in [
            ("data", "B1", 20.0),
            ("other", "B1", 400.0),
            ("other", "C1", 50.0),
            ("other", "D1", 60.0),
        ] {
            let result = engine.calculate(
                &mut calculation,
                &CalculationRequest::new(
                    SheetId::parse(sheet).unwrap(),
                    Range::parse(cell).unwrap(),
                ),
            );
            assert_eq!(result.cells[0].value, CalcValue::Number(expected));
        }
        let marksheet = marksheet_syntax::serialize_workbook(&imported.value).unwrap();
        assert!(!marksheet_syntax::parse(&marksheet).has_errors());
        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        let reimported = import_xlsx(&reexported.value, ConversionLimits::default()).unwrap();
        assert_eq!(reimported.value.names.len(), 2);
        let prepared = engine.prepare(&reimported.value, CalcLimits::default());
        assert!(
            prepared.diagnostics.is_empty(),
            "{:?}",
            prepared.diagnostics
        );
    }

    #[test]
    fn relative_or_mixed_local_name_targets_are_omitted() {
        for target in [
            "'Data'!A1",
            "'Data'!$A1",
            "'Data'!A$1",
            "A1",
            "$A1",
            "A$1",
            "'Data'!$A$1:B$2",
        ] {
            let imported = import_xlsx(&local_name_package(target), ConversionLimits::default())
                .unwrap_or_else(|error| panic!("{target}: {error}"));

            assert_eq!(imported.value.names.len(), 1, "{target}");
            assert_eq!(imported.value.names[0].id.as_str(), "local_note");
            assert_eq!(
                imported_cell_value(&imported.value, "data", "B1"),
                &Value::Error(CellError::Name),
                "{target}"
            );
            assert!(
                omitted_name_details(&imported.report).iter().any(|detail| {
                    detail.contains("Local_Note") && detail.contains("fully absolute")
                }),
                "{target}: {:?}",
                imported.report.outcomes()
            );
        }
    }

    /// `$A$1` and `$A$1:$A$1` name the same coordinate but not the same kind
    /// (SPEC §13.4). Both the sheet-qualified path and the promotion of an
    /// unqualified sheet-scoped target have to keep the kind the spelling
    /// declares instead of collapsing a one-cell range onto a cell.
    #[test]
    fn single_cell_name_targets_keep_the_kind_their_spelling_declares() {
        let sheet = SheetId::parse("data").unwrap();
        let cell = NameTarget::Cell(SheetCoordinate {
            sheet: sheet.clone(),
            coordinate: Coordinate::parse("A1").unwrap(),
        });
        let range = NameTarget::Range(SheetRange {
            sheet,
            range: Range::parse("A1:A1").unwrap(),
        });
        for (target, expected) in [
            ("'Data'!$A$1", &cell),
            ("'Data'!$A$1:$A$1", &range),
            ("$A$1", &cell),
            ("$A$1:$A$1", &range),
        ] {
            let imported = import_xlsx(&local_name_package(target), ConversionLimits::default())
                .unwrap_or_else(|error| panic!("{target}: {error}"));
            let promoted = imported
                .value
                .names
                .iter()
                .find(|name| name.id.as_str() != "local_note")
                .unwrap_or_else(|| panic!("{target}: local name was not promoted"));
            assert_eq!(&promoted.target, expected, "{target}");
        }
    }

    #[test]
    fn omitted_relative_global_name_does_not_shadow_a_promoted_local_name() {
        let package = local_name_package("'Data'!$A$1");
        let workbook =
            package_text(&package, "xl/workbook.xml").replace("'Other'!$A$1", "'Other'!A1");
        assert!(workbook.contains("'Other'!A1"), "{workbook}");
        let bytes = rewrite_package(&package, &[("xl/workbook.xml", &workbook)], &[]);
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

        // The global `local_note` is omitted, while the Data-scoped spelling
        // remains a distinct promoted name. Calls in Data and explicit Data
        // qualifiers elsewhere must keep reaching that local name.
        assert_eq!(imported.value.names.len(), 1);
        assert_ne!(imported.value.names[0].id.as_str(), "local_note");
        assert_eq!(omitted_name_details(&imported.report).len(), 1);
        let engine = ReferenceCalcEngine;
        let prepared = engine.prepare(&imported.value, CalcLimits::default());
        assert!(
            prepared.diagnostics.is_empty(),
            "{:?}",
            prepared.diagnostics
        );
        let mut calculation = prepared.calculation.unwrap();
        for (sheet, cell, expected) in [
            ("data", "B1", CalcValue::Number(20.0)),
            ("other", "B1", CalcValue::Error(CellError::Name)),
            ("other", "C1", CalcValue::Number(50.0)),
            ("other", "D1", CalcValue::Number(60.0)),
        ] {
            let result = engine.calculate(
                &mut calculation,
                &CalculationRequest::new(
                    SheetId::parse(sheet).unwrap(),
                    Range::parse(cell).unwrap(),
                ),
            );
            assert_eq!(result.cells[0].value, expected, "{sheet}!{cell}");
        }

        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        let reimported = import_xlsx(&reexported.value, ConversionLimits::default()).unwrap();
        assert_eq!(reimported.value.names.len(), 1);
        let prepared = engine.prepare(&reimported.value, CalcLimits::default());
        assert!(
            prepared.diagnostics.is_empty(),
            "{:?}",
            prepared.diagnostics
        );
    }

    #[test]
    fn generated_local_id_never_captures_an_unresolved_name_on_another_sheet() {
        let package = local_name_package("'Data'!$A$1");
        let other = package_text(&package, "xl/worksheets/sheet2.xml").replace(
            "</row>",
            "<c r=\"E1\"><f>xlsx_local_1_local_note+1</f></c></row>",
        );
        let bytes = rewrite_package(&package, &[("xl/worksheets/sheet2.xml", &other)], &[]);
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

        assert!(
            imported
                .value
                .names
                .iter()
                .any(|name| name.id.as_str() == "xlsx_local_1_local_note")
        );
        assert_eq!(
            imported_cell_value(&imported.value, "other", "E1"),
            &Value::Formula(FormulaSource::new("=#NAME?+1").unwrap()),
            "the previously unresolved token must retain #NAME semantics"
        );
        let engine = ReferenceCalcEngine;
        let prepared = engine.prepare(&imported.value, CalcLimits::default());
        assert!(
            prepared.diagnostics.is_empty(),
            "{:?}",
            prepared.diagnostics
        );
        let result = engine.calculate(
            &mut prepared.calculation.unwrap(),
            &CalculationRequest::new(
                SheetId::parse("other").unwrap(),
                Range::parse("E1").unwrap(),
            ),
        );
        assert_eq!(result.cells[0].value, CalcValue::Error(CellError::Name));
    }

    #[test]
    fn qualified_name_without_a_local_in_that_sheet_never_binds_the_callers_local() {
        let package = local_name_package("'Data'!$A$1");
        let data = package_text(&package, "xl/worksheets/sheet1.xml")
            .replace("</row>", "<c r=\"C1\"><f>Other!Local_Note*7</f></c></row>");
        let bytes = rewrite_package(&package, &[("xl/worksheets/sheet1.xml", &data)], &[]);
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

        assert_eq!(
            imported_cell_value(&imported.value, "data", "C1"),
            &Value::Error(CellError::Name),
            "Other!Local_Note must not fall back to Data's local name"
        );
        let outcomes = formula_outcomes_at(
            &imported.report,
            &ConversionLocation::cell(
                SheetId::parse("data").unwrap(),
                Coordinate::parse("C1").unwrap(),
            ),
        );
        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
        assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Replaced));
        assert!(
            outcomes[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("outside portable-a1@1 syntax"))
        );
    }

    #[test]
    fn unrepresentable_local_names_replace_only_references_that_resolve_to_that_scope() {
        let imported = import_xlsx(
            &local_name_package("'Data'!$A:$A"),
            ConversionLimits::default(),
        )
        .unwrap();

        assert_eq!(imported.value.names.len(), 1);
        assert_eq!(imported.value.names[0].id.as_str(), "local_note");
        assert_eq!(
            imported_cell_value(&imported.value, "data", "B1"),
            &Value::Error(CellError::Name)
        );
        assert_eq!(
            imported_cell_value(&imported.value, "other", "B1"),
            &Value::Formula(FormulaSource::new("=local_note*4").unwrap())
        );
        assert_eq!(
            imported_cell_value(&imported.value, "other", "C1"),
            &Value::Error(CellError::Name)
        );
        assert_eq!(
            imported_cell_value(&imported.value, "other", "D1"),
            &Value::Error(CellError::Name)
        );
        let replacements: Vec<_> = imported
            .report
            .outcomes()
            .iter()
            .filter(|outcome| {
                outcome.feature == "portable_formulas"
                    && outcome.formula == Some(FormulaDisposition::Replaced)
            })
            .collect();
        assert_eq!(replacements.len(), 3, "{replacements:?}");
        assert!(replacements.iter().all(|outcome| {
            outcome
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("omitted defined name"))
        }));
        assert!(omitted_name_details(&imported.report).iter().any(|detail| {
            detail.contains("Local_Note") && detail.contains("finite A1 target")
        }));
        export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
    }

    fn formula_outcomes_at<'report>(
        report: &'report ConversionReport,
        location: &ConversionLocation,
    ) -> Vec<&'report ConversionEvent> {
        report
            .outcomes()
            .iter()
            .filter(|outcome| {
                outcome.feature == "portable_formulas" && outcome.locations == [location.clone()]
            })
            .collect()
    }

    fn omitted_name_details(report: &ConversionReport) -> Vec<&str> {
        report
            .outcomes()
            .iter()
            .filter(|outcome| {
                outcome.feature == "named_ranges"
                    && outcome.outcome == crate::FeatureOutcome::Omitted
            })
            .filter_map(|outcome| outcome.detail.as_deref())
            .collect()
    }

    fn import_with_name_target(target: &str) -> ConversionResult<Workbook> {
        let exported = export_xlsx(
            &named_range_workbook("=SUM(total)"),
            ConversionLimits::default(),
        )
        .unwrap();
        let workbook =
            package_text(&exported.value, "xl/workbook.xml").replace("'Data'!$A$1:$A$2", target);
        let bytes = rewrite_package(&exported.value, &[("xl/workbook.xml", &workbook)], &[]);
        import_xlsx(&bytes, ConversionLimits::default())
    }

    #[test]
    fn self_closing_defined_name_matches_its_expanded_empty_form() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let workbook = package_text(&exported.value, "xl/workbook.xml");
        assert!(workbook.contains("<calcPr"), "{workbook}");
        let import_spelling = |spelling: &str| {
            let patched = workbook.replace(
                "<calcPr",
                &format!("<definedNames>{spelling}</definedNames><calcPr"),
            );
            let bytes = rewrite_package(&exported.value, &[("xl/workbook.xml", &patched)], &[]);
            import_xlsx(&bytes, ConversionLimits::default()).unwrap()
        };
        for attributes in ["name=\"Foo\"", "name=\"Foo\" localSheetId=\"0\""] {
            let expanded = import_spelling(&format!("<definedName {attributes}></definedName>"));
            let self_closing = import_spelling(&format!("<definedName {attributes}/>"));

            let details = omitted_name_details(&expanded.report);
            assert_eq!(details.len(), 1, "{:?}", expanded.report.outcomes());
            assert!(
                details[0].contains("\"Foo\"")
                    && details[0].contains("not a supported cell, range, or table column"),
                "{details:?}"
            );
            assert_eq!(self_closing.value, expanded.value, "{attributes}");
            assert_eq!(
                self_closing.report.outcomes(),
                expanded.report.outcomes(),
                "{attributes}"
            );
        }
    }

    #[test]
    fn unsupported_defined_name_targets_are_omitted_per_name() {
        let sheets = [WorkbookSheet {
            label: "Data".to_owned(),
            relationship: "rId1".to_owned(),
        }];
        let sheet_ids = [SheetId::parse("data").unwrap()];
        let sales_id = TableId::parse("sales").unwrap();
        let tables = BTreeMap::from([("sales".to_owned(), sales_id.clone())]);
        let headers =
            BTreeMap::from([(sales_id, TableHeaderIndex::from_iter(["Amount".to_owned()]))]);
        let unsupported = [
            ("qualified_relative", "Data!A1"),
            ("qualified_column_relative", "Data!$A1"),
            ("qualified_row_relative", "Data!A$1"),
            ("qualified_mixed_range", "Data!$A$1:B$2"),
            ("whole_column", "Data!$A:$A"),
            ("multi_area", "Data!$A$1,Data!$C$3"),
            ("unknown_sheet", "Missing!$A$1"),
            ("outside_grid", "Data!XFE1"),
            ("unknown_table", "orders[Amount]"),
            ("missing_header", "sales[Missing]"),
            ("no_reference", "42"),
        ];
        let mut names: Vec<_> = unsupported
            .iter()
            .map(|(name, expression)| DefinedName {
                name: (*name).to_owned(),
                expression: (*expression).to_owned(),
                local_sheet: None,
            })
            .collect();
        names.push(DefinedName {
            name: "supported".to_owned(),
            expression: "Data!$B$2".to_owned(),
            local_sheet: None,
        });
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let imported = import_defined_names(
            &names,
            &sheets,
            &sheet_ids,
            &tables,
            &headers,
            &BTreeSet::new(),
            &mut report,
        )
        .unwrap();

        assert_eq!(imported.names.len(), 1);
        assert_eq!(imported.names[0].id.as_str(), "supported");
        assert_eq!(
            imported.names[0].target,
            NameTarget::Cell(SheetCoordinate {
                sheet: SheetId::parse("data").unwrap(),
                coordinate: Coordinate::parse("B2").unwrap(),
            })
        );
        let expected: BTreeSet<_> = unsupported
            .iter()
            .map(|(name, _)| NameId::parse(name).unwrap())
            .collect();
        assert_eq!(imported.omitted, expected);
        let report = report.finish();
        assert_eq!(omitted_name_details(&report).len(), unsupported.len());
    }

    #[test]
    fn whole_column_defined_name_is_omitted_without_failing_the_import() {
        let imported = import_with_name_target("'Data'!$A:$A").unwrap();

        assert!(imported.value.names.is_empty());
        let details = omitted_name_details(&imported.report);
        assert_eq!(details.len(), 1);
        assert!(
            details[0].contains("\"total\"") && details[0].contains("finite A1 target"),
            "unexpected omission detail {:?}",
            details[0]
        );
        let values: Vec<_> = imported.value.sheets[0]
            .items
            .iter()
            .filter_map(|item| match item {
                SheetItem::Block(block) => Some(block.cells[0][0].value.clone()),
                _ => None,
            })
            .collect();
        assert!(values.contains(&Value::Number(1.0)));
        assert!(values.contains(&Value::Number(2.0)));
    }

    #[test]
    fn formulas_reaching_an_omitted_name_are_replaced_and_reported() {
        let imported = import_with_name_target("'Data'!$A:$A").unwrap();

        let values: Vec<_> = imported.value.sheets[0]
            .items
            .iter()
            .filter_map(|item| match item {
                SheetItem::Block(block) => Some(block.cells[0][0].value.clone()),
                _ => None,
            })
            .collect();
        assert!(
            values.contains(&Value::Error(CellError::Name)),
            "formula reaching the omitted name kept an unresolved reference: {values:?}"
        );
        // The substitution is the only formula outcome the cell may carry. The
        // first parse pass ran before defined names resolved and recorded an
        // exact translation for this body; leaving that behind would make the
        // report claim a lossless translation and a destroyed formula for the
        // same cell, and `finish` sorts the false `Exact` claim first.
        let outcomes = formula_outcomes_at(
            &imported.report,
            &ConversionLocation::cell(
                SheetId::parse("data").unwrap(),
                Coordinate::parse("A3").unwrap(),
            ),
        );
        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
        assert_eq!(outcomes[0].outcome, crate::FeatureOutcome::Approximated);
        assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Replaced));
        assert!(
            outcomes[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("omitted defined name")),
            "{outcomes:?}"
        );
        // The substitution keeps the artifact exportable; an unresolved name
        // reference would not survive the XLSX writer.
        export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
    }

    #[test]
    fn relative_or_mixed_global_name_targets_are_omitted_and_references_replaced() {
        // Even with a sheet qualifier, Excel resolves any A1 axis without a
        // `$` from the calling cell. None of these may become a fixed
        // Marksheet name target.
        for target in ["'Data'!A1", "'Data'!$A1", "'Data'!A$1", "'Data'!A1:$A$2"] {
            let imported =
                import_with_name_target(target).unwrap_or_else(|error| panic!("{target}: {error}"));

            assert!(imported.value.names.is_empty(), "{target}");
            let values: Vec<_> = imported.value.sheets[0]
                .items
                .iter()
                .filter_map(|item| match item {
                    SheetItem::Block(block) => Some(&block.cells),
                    _ => None,
                })
                .flat_map(|rows| rows.iter())
                .flat_map(|row| row.iter())
                .map(|cell| cell.value.clone())
                .collect();
            assert!(
                values.contains(&Value::Error(CellError::Name)),
                "{target}: {values:?}"
            );
            let outcomes = formula_outcomes_at(
                &imported.report,
                &ConversionLocation::cell(
                    SheetId::parse("data").unwrap(),
                    Coordinate::parse("A3").unwrap(),
                ),
            );
            assert_eq!(outcomes.len(), 1, "{target}: {outcomes:?}");
            assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Replaced));
            assert!(
                outcomes[0]
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("omitted defined name"))
            );
            assert!(
                omitted_name_details(&imported.report).iter().any(|detail| {
                    detail.contains("fully absolute") && detail.contains("total")
                })
            );
            export_xlsx(&imported.value, ConversionLimits::default())
                .unwrap_or_else(|error| panic!("{target}: {error}"));
        }
    }

    /// A translated formula the importer later destroys must not leave its
    /// superseded outcome in the report, so no location may end up carrying an
    /// `Exact` and an `Approximated` claim about the same formula.
    #[test]
    fn a_replaced_formula_retracts_the_translation_it_superseded() {
        for imported in [
            import_with_name_target("'Data'!$A:$A").unwrap(),
            calculated_column_import_with_omitted_name(),
        ] {
            let stale: Vec<_> = imported
                .report
                .outcomes()
                .iter()
                .filter(|outcome| {
                    outcome.feature == "portable_formulas"
                        && outcome.formula == Some(FormulaDisposition::Translated)
                })
                .collect();
            assert!(
                stale.is_empty(),
                "superseded translation survived: {stale:?}"
            );
        }
    }

    #[test]
    fn sheet_labels_keep_xml_whitespace_across_the_round_trip() {
        for (label, reference) in [
            ("Line\nTwo", "Line&#10;Two"),
            ("Tab\tTwo", "Tab&#9;Two"),
            ("Cr\rTwo", "Cr&#13;Two"),
        ] {
            let mut source = basic_workbook();
            source.sheets[0].label = label.to_owned();
            let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
            // A literal tab, line feed, or carriage return in an attribute
            // value becomes a space under XML 1.0 attribute-value
            // normalization, so only a character reference survives a parse.
            assert!(
                package_text(&exported.value, "xl/workbook.xml")
                    .contains(&format!("<sheet name=\"{reference}\"")),
                "sheet label {label:?} must be written as {reference}"
            );
            let imported = import_xlsx(&exported.value, ConversionLimits::default()).unwrap();
            assert_eq!(imported.value.sheets[0].label, label);
        }
    }

    #[test]
    fn formulas_reaching_an_omitted_table_are_replaced_and_reported() {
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
                                vec![Cell::new(Value::Text("Amount".to_owned()))],
                                vec![Cell::new(Value::Number(1.0))],
                            ],
                        )
                        .unwrap(),
                        origin: None,
                    }),
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("D1").unwrap(),
                            vec![vec![Cell::new(Value::Formula(
                                FormulaSource::new("=SUM(sales[#Data])").unwrap(),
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
        let table = package_text(&exported.value, "xl/tables/table1.xml")
            .replace("name=\"Amount\"", "name=\"Different\"");
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml")
            .replace("<f>SUM(sales[#Data])</f>", "<f>SUM(sales)</f>");
        let bytes = rewrite_package(
            &exported.value,
            &[
                ("xl/tables/table1.xml", &table),
                ("xl/worksheets/sheet1.xml", &worksheet),
            ],
            &[],
        );
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

        assert!(
            !imported.value.sheets[0]
                .items
                .iter()
                .any(|item| matches!(item, SheetItem::Table(_)))
        );
        let formula_value = imported.value.sheets[0]
            .items
            .iter()
            .find_map(|item| match item {
                SheetItem::Block(block) if block.anchor == Coordinate::parse("D1").unwrap() => {
                    Some(block.cells[0][0].value.clone())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(formula_value, Value::Error(CellError::Name));
        let formula_outcomes: Vec<_> = imported
            .report
            .outcomes()
            .iter()
            .filter(|outcome| {
                outcome.feature == "portable_formulas"
                    && outcome.locations
                        == vec![ConversionLocation::cell(
                            SheetId::parse("data").unwrap(),
                            Coordinate::parse("D1").unwrap(),
                        )]
            })
            .collect();
        assert_eq!(formula_outcomes.len(), 1, "{formula_outcomes:?}");
        assert_eq!(
            formula_outcomes[0].formula,
            Some(FormulaDisposition::Replaced)
        );
        assert!(
            formula_outcomes[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("omitted table"))
        );
        let text = marksheet_syntax::serialize_workbook(&imported.value).unwrap();
        assert!(!marksheet_syntax::parse(&text).has_errors());
    }

    #[test]
    fn multi_area_defined_name_degrades_while_supported_names_import_exactly() {
        let exported = export_xlsx(
            &named_range_workbook("=SUM(A1:A2)"),
            ConversionLimits::default(),
        )
        .unwrap();
        let workbook = package_text(&exported.value, "xl/workbook.xml").replace(
            "<definedName name=\"total\">'Data'!$A$1:$A$2</definedName>",
            "<definedName name=\"spread\">'Data'!$A$1,'Data'!$C$3</definedName><definedName name=\"total\">'Data'!$A$1:$A$2</definedName>",
        );
        let bytes = rewrite_package(&exported.value, &[("xl/workbook.xml", &workbook)], &[]);
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

        assert_eq!(imported.value.names.len(), 1);
        assert_eq!(imported.value.names[0].id.as_str(), "total");
        assert_eq!(
            imported.value.names[0].target,
            NameTarget::Range(SheetRange {
                sheet: SheetId::parse("data").unwrap(),
                range: Range::parse("A1:A2").unwrap(),
            })
        );
        let details = omitted_name_details(&imported.report);
        assert_eq!(details.len(), 1);
        assert!(
            details[0].contains("\"spread\""),
            "unexpected omission detail {:?}",
            details[0]
        );
    }

    /// A table whose `Share` column is computed from the `total` named range —
    /// the shape Excel writes as a calculated column referencing a defined name.
    fn calculated_column_named_workbook() -> Workbook {
        Workbook {
            names: vec![Name {
                id: NameId::parse("total").unwrap(),
                target: NameTarget::Range(SheetRange {
                    sheet: SheetId::parse("data").unwrap(),
                    range: Range::parse("A2:A3").unwrap(),
                }),
                origin: None,
            }],
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Table(Table {
                        id: TableId::parse("sales").unwrap(),
                        block: Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![
                                vec![
                                    Cell::new(Value::Text("Amount".to_owned())),
                                    Cell::new(Value::Text("Share".to_owned())),
                                ],
                                vec![Cell::new(Value::Number(1.0)), Cell::new(Value::Blank)],
                                vec![Cell::new(Value::Number(2.0)), Cell::new(Value::Blank)],
                            ],
                        )
                        .unwrap(),
                        origin: None,
                    }),
                    SheetItem::Fill(Fill {
                        target: FillTarget::TableColumn {
                            table: TableId::parse("sales").unwrap(),
                            header: "Share".to_owned(),
                        },
                        formula: FormulaSource::new("=SUM(total)").unwrap(),
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        }
    }

    /// Asserts the calculated column survived import as a reported `#NAME?`
    /// fill instead of taking the whole package down with it.
    fn assert_calculated_column_degraded(imported: &Conversion<Workbook>) {
        let fills: Vec<_> = imported.value.sheets[0]
            .items
            .iter()
            .filter_map(|item| match item {
                SheetItem::Fill(fill) => Some(fill.formula.as_str().to_owned()),
                _ => None,
            })
            .collect();
        assert_eq!(fills, vec!["=#NAME?".to_owned()]);
        assert!(imported.value.names.is_empty());
        assert_eq!(omitted_name_details(&imported.report).len(), 1);
        // The replacement is the column's only formula outcome: the exact
        // `@fill` the first pass recorded at `xl/tables`, and the per-cell
        // translations of the body cells the fill absorbed, no longer describe
        // anything this workbook contains.
        let outcomes: Vec<_> = imported
            .report
            .outcomes()
            .iter()
            .filter(|outcome| outcome.feature == "portable_formulas")
            .collect();
        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
        assert_eq!(outcomes[0].outcome, crate::FeatureOutcome::Approximated);
        assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Replaced));
        assert!(
            outcomes[0]
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("omitted defined name")),
            "{outcomes:?}"
        );
        export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        let text = marksheet_syntax::serialize_workbook(&imported.value).unwrap();
        assert!(!marksheet_syntax::parse(&text).has_errors());
    }

    /// Imports [`calculated_column_named_workbook`] with its `total` name
    /// widened to a whole column, the shape the importer cannot express.
    fn calculated_column_import_with_omitted_name() -> Conversion<Workbook> {
        let exported = export_xlsx(
            &calculated_column_named_workbook(),
            ConversionLimits::default(),
        )
        .unwrap();
        let workbook = package_text(&exported.value, "xl/workbook.xml")
            .replace("'Data'!$A$2:$A$3", "'Data'!$A:$A");
        let bytes = rewrite_package(&exported.value, &[("xl/workbook.xml", &workbook)], &[]);
        import_xlsx(&bytes, ConversionLimits::default()).unwrap()
    }

    #[test]
    fn calculated_column_reaching_an_omitted_name_is_replaced() {
        assert_calculated_column_degraded(&calculated_column_import_with_omitted_name());
    }

    fn calculated_column_import_with_local_name(target: &str) -> Conversion<Workbook> {
        let exported = export_xlsx(
            &calculated_column_named_workbook(),
            ConversionLimits::default(),
        )
        .unwrap();
        let workbook = package_text(&exported.value, "xl/workbook.xml")
            .replace("name=\"total\"", "name=\"Total\" localSheetId=\"0\"")
            .replace("'Data'!$A$2:$A$3", target);
        let bytes = rewrite_package(&exported.value, &[("xl/workbook.xml", &workbook)], &[]);
        import_xlsx(&bytes, ConversionLimits::default()).unwrap()
    }

    #[test]
    fn calculated_column_fill_uses_a_promoted_local_name_with_unqualified_target() {
        let imported = calculated_column_import_with_local_name("$A$2:$A$3");
        assert_eq!(imported.value.names.len(), 1);
        let promoted = &imported.value.names[0];
        assert_eq!(
            promoted.target,
            NameTarget::Range(SheetRange {
                sheet: SheetId::parse("data").unwrap(),
                range: Range::parse("A2:A3").unwrap(),
            })
        );
        let fills: Vec<_> = imported.value.sheets[0]
            .items
            .iter()
            .filter_map(|item| match item {
                SheetItem::Fill(fill) => Some(fill.formula.as_str().to_owned()),
                _ => None,
            })
            .collect();
        assert_eq!(fills, [format!("=SUM({})", promoted.id)]);
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "named_ranges"
                && outcome.outcome == crate::FeatureOutcome::Approximated
                && outcome
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("promoted to workbook-scoped"))
        }));
        export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
    }

    #[test]
    fn calculated_column_fill_reaching_an_unrepresentable_local_name_is_replaced() {
        assert_calculated_column_degraded(&calculated_column_import_with_local_name("$A:$A"));
    }

    #[test]
    fn omitted_calculated_column_name_keeps_array_snapshot_supersession_evidence() {
        let exported = export_xlsx(
            &calculated_column_named_workbook(),
            ConversionLimits::default(),
        )
        .unwrap();
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml");
        let changed_worksheet = worksheet
            .replacen(
                "<f>SUM(total)</f>",
                "<f t=\"array\" ref=\"B2:B3\">SUM(total)</f><v>1</v>",
                1,
            )
            .replacen("<f>SUM(total)</f>", "<v>2</v>", 1);
        let workbook = package_text(&exported.value, "xl/workbook.xml")
            .replace("'Data'!$A$2:$A$3", "'Data'!$A:$A");
        assert_ne!(changed_worksheet, worksheet);
        let bytes = rewrite_package(
            &exported.value,
            &[
                ("xl/worksheets/sheet1.xml", &changed_worksheet),
                ("xl/workbook.xml", &workbook),
            ],
            &[],
        );
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

        let fills: Vec<_> = imported.value.sheets[0]
            .items
            .iter()
            .filter_map(|item| match item {
                SheetItem::Fill(fill) => Some(fill.formula.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(fills, ["=#NAME?"]);
        assert_eq!(omitted_name_details(&imported.report).len(), 1);

        let array_location = ConversionLocation::range(
            SheetId::parse("data").unwrap(),
            Range::parse("B2:B3").unwrap(),
        );
        let outcomes: Vec<_> = imported
            .report
            .outcomes()
            .iter()
            .filter(|outcome| {
                outcome.feature == "portable_formulas"
                    && outcome.locations == [array_location.clone()]
            })
            .collect();
        assert_eq!(outcomes.len(), 1, "{outcomes:?}");
        assert_eq!(outcomes[0].formula, Some(FormulaDisposition::Replaced));
        assert!(outcomes[0].detail.as_deref().is_some_and(|detail| {
            detail.contains("array") && detail.contains("snapshot was superseded")
        }));
    }

    #[test]
    fn omitted_name_replacements_keep_each_calculated_column_location() {
        let sheet_id = SheetId::parse("data").unwrap();
        let table_id = TableId::parse("sales").unwrap();
        let left_location = xlsx_location("xl/tables/table1.xml", Some("Left"));
        let right_location = xlsx_location("xl/tables/table1.xml", Some("Right"));
        let mut sheets = vec![Sheet {
            id: sheet_id.clone(),
            label: "Data".to_owned(),
            items: vec![
                SheetItem::Fill(Fill {
                    target: FillTarget::TableColumn {
                        table: table_id.clone(),
                        header: "Left".to_owned(),
                    },
                    formula: FormulaSource::new("=SUM(total)").unwrap(),
                    origin: None,
                }),
                SheetItem::Fill(Fill {
                    target: FillTarget::TableColumn {
                        table: table_id.clone(),
                        header: "Right".to_owned(),
                    },
                    formula: FormulaSource::new("=SUM(total)").unwrap(),
                    origin: None,
                }),
            ],
            origin: None,
        }];
        let fill_outcomes = BTreeMap::from([
            (
                (table_id.clone(), "Left".to_owned()),
                FillOutcome {
                    location: left_location.clone(),
                    sheet: sheet_id.clone(),
                    body: Range::parse("A2:A3").unwrap(),
                },
            ),
            (
                (table_id, "Right".to_owned()),
                FillOutcome {
                    location: right_location.clone(),
                    sheet: sheet_id,
                    body: Range::parse("B2:B3").unwrap(),
                },
            ),
        ]);
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        for location in [left_location.clone(), right_location.clone()] {
            report.exact_event(
                ConversionEvent::new(ConversionFeature::Formula, "calculated column")
                    .formula(FormulaDisposition::Translated)
                    .at(location),
            );
        }

        let omitted = BTreeSet::from([NameId::parse("total").unwrap()]);
        replace_formulas_referencing_omissions(
            &mut sheets,
            OmittedFormulaReferences::Names(&omitted),
            &fill_outcomes,
            ConversionLimits::default(),
            &mut report,
        )
        .unwrap();

        let replacements: Vec<_> = report
            .outcomes()
            .iter()
            .filter(|outcome| outcome.formula == Some(FormulaDisposition::Replaced))
            .map(|outcome| outcome.locations.clone())
            .collect();
        assert_eq!(replacements.len(), 2, "{replacements:?}");
        assert!(
            replacements.contains(&vec![left_location]),
            "{replacements:?}"
        );
        assert!(
            replacements.contains(&vec![right_location]),
            "{replacements:?}"
        );
    }

    /// Excel authors defined names in whatever case they like, and writes that
    /// spelling into every formula that reaches them. The importer has to
    /// rewrite those references to the identifier it assigned the name, or a
    /// calculated column referencing an omitted name fails to parse and takes
    /// the whole package down instead of degrading to `#NAME?`.
    #[test]
    fn calculated_column_reaching_an_omitted_mixed_case_name_is_replaced() {
        let exported = export_xlsx(
            &calculated_column_named_workbook(),
            ConversionLimits::default(),
        )
        .unwrap();
        let workbook = package_text(&exported.value, "xl/workbook.xml")
            .replace("name=\"total\"", "name=\"Total\"")
            .replace("'Data'!$A$2:$A$3", "'Data'!$A:$A");
        let table = package_text(&exported.value, "xl/tables/table1.xml")
            .replace("SUM(total)", "SUM(Total)");
        assert!(workbook.contains("name=\"Total\""), "{workbook}");
        assert!(table.contains("SUM(Total)"), "{table}");
        let bytes = rewrite_package(
            &exported.value,
            &[
                ("xl/workbook.xml", &workbook),
                ("xl/tables/table1.xml", &table),
            ],
            &[],
        );

        assert_calculated_column_degraded(
            &import_xlsx(&bytes, ConversionLimits::default()).unwrap(),
        );
    }

    /// A cell formula reaching an Excel-cased omitted name has to be replaced
    /// through the omitted-name path, which names the cause, rather than by the
    /// generic fallback for bodies that simply fail to parse.
    #[test]
    fn cell_formula_reaching_an_omitted_mixed_case_name_is_reported_as_such() {
        let exported = export_xlsx(
            &named_range_workbook("=SUM(total)"),
            ConversionLimits::default(),
        )
        .unwrap();
        let workbook = package_text(&exported.value, "xl/workbook.xml")
            .replace("name=\"total\"", "name=\"Total\"")
            .replace("'Data'!$A$1:$A$2", "'Data'!$A:$A");
        let sheet = package_text(&exported.value, "xl/worksheets/sheet1.xml")
            .replace("SUM(total)", "SUM(Total)");
        assert!(sheet.contains("SUM(Total)"), "{sheet}");
        let bytes = rewrite_package(
            &exported.value,
            &[
                ("xl/workbook.xml", &workbook),
                ("xl/worksheets/sheet1.xml", &sheet),
            ],
            &[],
        );
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

        let values: Vec<_> = imported.value.sheets[0]
            .items
            .iter()
            .filter_map(|item| match item {
                SheetItem::Block(block) => Some(block.cells[0][0].value.clone()),
                _ => None,
            })
            .collect();
        assert!(
            values.contains(&Value::Error(CellError::Name)),
            "{values:?}"
        );
        let details: Vec<_> = imported
            .report
            .outcomes()
            .iter()
            .filter(|outcome| outcome.feature == "portable_formulas")
            .filter_map(|outcome| outcome.detail.as_deref())
            .collect();
        assert!(
            details
                .iter()
                .any(|detail| detail.contains("omitted defined name")),
            "{details:?}"
        );
        assert!(
            !details
                .iter()
                .any(|detail| detail.contains("outside portable-a1@1 syntax")),
            "{details:?}"
        );
    }

    /// A true XLSX source-namespace collision remains fatal. This is distinct
    /// from two valid source spellings merely normalizing to one destination
    /// Marksheet identifier.
    #[test]
    fn a_source_name_colliding_with_a_table_display_name_is_fatal() {
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let error = import_defined_names(
            &[DefinedName {
                name: "MY_SALES".to_owned(),
                expression: "Data!$A:$A".to_owned(),
                local_sheet: None,
            }],
            &[WorkbookSheet {
                label: "Data".to_owned(),
                relationship: "rId1".to_owned(),
            }],
            &[SheetId::parse("data").unwrap()],
            &BTreeMap::from([("my_sales".to_owned(), TableId::parse("my_sales").unwrap())]),
            &BTreeMap::new(),
            &BTreeSet::new(),
            &mut report,
        )
        .unwrap_err();

        assert_eq!(error.code, ConvertErrorCode::InvalidPackage);
        assert!(error.message.contains("share a case-insensitive namespace"));
    }

    #[test]
    fn raw_table_namespace_is_preserved_when_the_table_is_omitted() {
        let package = global_name_table_collision_package();
        let workbook = package_text(&package, "xl/workbook.xml")
            .replace("name=\"My.Sales\"", "name=\"MY_SALES\"");
        let table = package_text(&package, "xl/tables/table1.xml")
            .replace("name=\"Amount\"", "name=\"Different\"");
        let bytes = rewrite_package(
            &package,
            &[
                ("xl/workbook.xml", &workbook),
                ("xl/tables/table1.xml", &table),
            ],
            &[],
        );

        let error = import_xlsx(&bytes, ConversionLimits::default()).unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::InvalidPackage);
        assert!(
            error.message.contains("share a case-insensitive namespace"),
            "{}",
            error.message
        );
    }

    /// The omitted set is keyed by the identifier a translated formula body
    /// spells, which for an Excel-cased name is not the XLSX spelling.
    #[test]
    fn omitted_names_are_keyed_by_their_assigned_identifier() {
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let imported = import_defined_names(
            &[DefinedName {
                name: "Total".to_owned(),
                expression: "Data!$A:$A".to_owned(),
                local_sheet: None,
            }],
            &[WorkbookSheet {
                label: "Data".to_owned(),
                relationship: "rId1".to_owned(),
            }],
            &[SheetId::parse("data").unwrap()],
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeSet::new(),
            &mut report,
        )
        .unwrap();

        assert!(imported.names.is_empty());
        assert_eq!(
            imported.omitted,
            BTreeSet::from([NameId::parse("total").unwrap()])
        );
        assert_eq!(omitted_name_details(&report.finish()).len(), 1);
    }

    /// A supported name spelled in Excel's casing still has to be reachable:
    /// its references are rewritten rather than degraded to `#NAME?`.
    #[test]
    fn mixed_case_name_references_are_rewritten_to_the_assigned_identifier() {
        let exported = export_xlsx(
            &named_range_workbook("=SUM(total)"),
            ConversionLimits::default(),
        )
        .unwrap();
        let workbook = package_text(&exported.value, "xl/workbook.xml")
            .replace("name=\"total\"", "name=\"Total\"");
        let sheet = package_text(&exported.value, "xl/worksheets/sheet1.xml")
            .replace("SUM(total)", "SUM(Total)");
        assert!(sheet.contains("SUM(Total)"), "{sheet}");
        let bytes = rewrite_package(
            &exported.value,
            &[
                ("xl/workbook.xml", &workbook),
                ("xl/worksheets/sheet1.xml", &sheet),
            ],
            &[],
        );
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

        assert_eq!(imported.value.names.len(), 1);
        assert_eq!(imported.value.names[0].id.as_str(), "total");
        let formulas: Vec<_> = imported.value.sheets[0]
            .items
            .iter()
            .filter_map(|item| match item {
                SheetItem::Block(block) => match &block.cells[0][0].value {
                    Value::Formula(formula) => Some(formula.as_str().to_owned()),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(formulas, vec!["=SUM(total)".to_owned()]);
    }

    #[test]
    fn function_and_table_spellings_are_not_mistaken_for_defined_names() {
        let names = BTreeMap::from([
            ("sum".to_owned(), NameId::parse("sum_range").unwrap()),
            ("sales".to_owned(), NameId::parse("sales_name").unwrap()),
            ("total".to_owned(), NameId::parse("grand_total").unwrap()),
        ]);
        let sheets = BTreeMap::new();
        let translated = translate_excel_formula(
            "SUM (Total)+Sales[Amount]+\"Total\"",
            FormulaNames {
                sheets: &sheets,
                names: &names,
                local_names: &NO_DEFINED_NAMES,
                qualified_local_names: &NO_QUALIFIED_LOCAL_NAMES,
                generated_name_spellings: &NO_GENERATED_LOCAL_NAMES,
                bare_table_names: &NO_TABLE_NAMES,
            },
            usize::MAX,
            None,
        )
        .unwrap();

        assert_eq!(
            translated.source,
            "=SUM (grand_total)+Sales[Amount]+\"Total\"".to_owned()
        );
    }

    #[test]
    fn non_default_cell_xfs_zero_is_materialized_and_reported() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let styles = package_text(&exported.value, "xl/styles.xml")
            .replacen("<font>", "<font><b/>", 1)
            .replacen(
                "<cellXfs count=\"1\"><xf numFmtId=\"0\"",
                "<cellXfs count=\"1\"><xf numFmtId=\"14\"",
                1,
            );
        let bytes = rewrite_package(&exported.value, &[("xl/styles.xml", &styles)], &[]);
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

        // The workbook default format is emitted instead of being dropped, and
        // it carries the very properties the importer used to read A1's value.
        let default_style = imported
            .value
            .styles
            .iter()
            .find(|style| style.id == style_id(0).unwrap())
            .expect("cellXfs[0] is emitted as a Marksheet style");
        assert_eq!(default_style.properties.bold, Some(true));
        assert_eq!(default_style.properties.number, Some(NumberFormat::Date));
        assert!(imported.value.sheets[0].items.iter().any(|item| matches!(
            item,
            SheetItem::Apply(apply)
                if apply.target == ApplyTarget::Range(Range::parse("A1").unwrap())
                    && apply.styles == vec![style_id(0).unwrap()]
        )));
        assert!(imported.value.sheets[0].items.iter().any(|item| matches!(
            item,
            SheetItem::Block(block) if matches!(block.cells[0][0].value, Value::Date(_))
        )));

        assert_eq!(imported.report.fidelity(), crate::Fidelity::Lossy);
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "core_styles"
                && outcome.outcome == crate::FeatureOutcome::Approximated
                && outcome.locations.contains(&ConversionLocation::Xlsx {
                    part: "xl/styles.xml".to_owned(),
                    reference: Some("cellXfs[0]".to_owned()),
                })
        }));
    }

    #[test]
    fn exported_zero_decimal_number_format_re_imports_exactly() {
        let style_id = StyleId::parse("count").unwrap();
        let properties = StyleProperties {
            number: Some(NumberFormat::Decimal),
            decimals: Some(0),
            ..StyleProperties::default()
        };
        let source = Workbook {
            styles: vec![Style {
                id: style_id.clone(),
                properties: properties.clone(),
                origin: None,
            }],
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![vec![Cell::new(Value::Number(1.0))]],
                        )
                        .unwrap(),
                    ),
                    SheetItem::Apply(Apply {
                        target: ApplyTarget::Range(Range::parse("A1").unwrap()),
                        styles: vec![style_id],
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };

        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        assert!(
            package_text(&exported.value, "xl/styles.xml")
                .contains("<numFmt numFmtId=\"165\" formatCode=\"0\"/>")
        );
        let imported = import_xlsx(&exported.value, ConversionLimits::default()).unwrap();
        assert_eq!(
            imported
                .value
                .styles
                .iter()
                .map(|style| style.properties.clone())
                .collect::<Vec<_>>(),
            vec![properties]
        );
        assert!(
            !imported.report.outcomes().iter().any(|outcome| {
                outcome.feature == "core_styles" && outcome.outcome != crate::FeatureOutcome::Exact
            }),
            "{:?}",
            imported.report.outcomes()
        );
    }

    #[test]
    fn defined_name_rewrite_preserves_structured_selector_headers() {
        let names = BTreeMap::from([("total".to_owned(), NameId::parse("named_total").unwrap())]);

        assert_eq!(
            translate_excel_formula(
                "SUM(sales[Total])+Total",
                FormulaNames {
                    sheets: &BTreeMap::new(),
                    names: &names,
                    local_names: &NO_DEFINED_NAMES,
                    qualified_local_names: &NO_QUALIFIED_LOCAL_NAMES,
                    generated_name_spellings: &NO_GENERATED_LOCAL_NAMES,
                    bare_table_names: &NO_TABLE_NAMES,
                },
                usize::MAX,
                None,
            )
            .unwrap()
            .source,
            "=SUM(sales[Total])+named_total"
        );
    }

    #[test]
    fn number_formats_without_a_marksheet_equivalent_are_reported() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let styles = package_text(&exported.value, "xl/styles.xml")
            .replacen(
                "<fonts count=\"1\">",
                "<numFmts count=\"1\"><numFmt numFmtId=\"164\" formatCode=\"@\"/></numFmts><fonts count=\"2\">",
                1,
            )
            .replacen("<font></font>", "<font></font><font></font>", 1)
            .replacen(
                "<cellXfs count=\"1\"><xf numFmtId=\"0\"",
                "<cellXfs count=\"2\"><xf numFmtId=\"3\"",
                1,
            )
            .replacen(
                "</cellXfs>",
                "<xf numFmtId=\"164\" fontId=\"1\" fillId=\"0\" borderId=\"0\" xfId=\"0\"/></cellXfs>",
                1,
            );
        let bytes = rewrite_package(&exported.value, &[("xl/styles.xml", &styles)], &[]);
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

        assert_eq!(imported.report.fidelity(), crate::Fidelity::Lossy);
        let details: Vec<_> = imported
            .report
            .outcomes()
            .iter()
            .filter(|outcome| {
                outcome.feature == "core_styles"
                    && outcome.outcome == crate::FeatureOutcome::Approximated
            })
            .filter_map(|outcome| outcome.detail.clone())
            .collect();
        assert!(
            details
                .iter()
                .any(|detail| detail.contains("built-in XLSX number format 3")),
            "{details:?}"
        );
        assert!(
            details
                .iter()
                .any(|detail| detail.contains("XLSX number format 164 (\"@\")")),
            "{details:?}"
        );
    }

    #[test]
    fn overprecise_number_format_does_not_create_an_invalid_style() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let styles = package_text(&exported.value, "xl/styles.xml")
            .replacen(
                "<fonts count=\"1\">",
                "<numFmts count=\"1\"><numFmt numFmtId=\"164\" formatCode=\"0.0000000000000000\"/></numFmts><fonts count=\"1\">",
                1,
            )
            .replacen(
                "<cellXfs count=\"1\"><xf numFmtId=\"0\"",
                "<cellXfs count=\"1\"><xf numFmtId=\"164\"",
                1,
            );
        let bytes = rewrite_package(&exported.value, &[("xl/styles.xml", &styles)], &[]);
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

        assert_eq!(imported.value.styles[0].properties.decimals, Some(15));
        let text = marksheet_syntax::serialize_workbook(&imported.value).unwrap();
        assert!(!marksheet_syntax::parse(&text).has_errors());
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "core_styles"
                && outcome.outcome == crate::FeatureOutcome::Approximated
                && outcome.locations.contains(&ConversionLocation::Xlsx {
                    part: "xl/styles.xml".to_owned(),
                    reference: Some("cellXfs[0]".to_owned()),
                })
        }));
    }

    #[test]
    fn custom_datetime_fraction_does_not_become_decimal_precision() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let styles = package_text(&exported.value, "xl/styles.xml")
            .replacen(
                "<fonts count=\"1\">",
                r#"<numFmts count="1"><numFmt numFmtId="164" formatCode="dd\-mmm\-yyyy\ hh:mm:ss.000"/></numFmts><fonts count="1">"#,
                1,
            )
            .replacen(
                "<cellXfs count=\"1\"><xf numFmtId=\"0\"",
                "<cellXfs count=\"1\"><xf numFmtId=\"164\"",
                1,
            );
        let bytes = rewrite_package(&exported.value, &[("xl/styles.xml", &styles)], &[]);
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

        let properties = &imported.value.styles[0].properties;
        assert_eq!(properties.number, Some(NumberFormat::DateTime));
        assert_eq!(properties.decimals, None);
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "core_styles"
                && outcome.outcome == crate::FeatureOutcome::Approximated
                && outcome.locations.contains(&ConversionLocation::Xlsx {
                    part: "xl/styles.xml".to_owned(),
                    reference: Some("cellXfs[0]".to_owned()),
                })
        }));

        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        let reimported = import_xlsx(&reexported.value, ConversionLimits::default()).unwrap();
        assert_eq!(
            reimported.value.styles[0].properties.decimals, None,
            "the exporter's DateTime projection must not create decimal precision"
        );
    }

    #[test]
    fn symbol_currency_format_does_not_create_an_invalid_style() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let styles = package_text(&exported.value, "xl/styles.xml")
            .replacen(
                "<fonts count=\"1\">",
                "<numFmts count=\"1\"><numFmt numFmtId=\"164\" formatCode=\"[$$-409]#,##0.00\"/></numFmts><fonts count=\"1\">",
                1,
            )
            .replacen(
                "<cellXfs count=\"1\"><xf numFmtId=\"0\"",
                "<cellXfs count=\"1\"><xf numFmtId=\"164\"",
                1,
            );
        let bytes = rewrite_package(&exported.value, &[("xl/styles.xml", &styles)], &[]);
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

        let properties = &imported.value.styles[0].properties;
        assert_eq!(properties.number, Some(NumberFormat::Currency));
        assert_eq!(properties.decimals, Some(2));
        assert_eq!(properties.currency.as_deref(), Some("USD"));
        let text = marksheet_syntax::serialize_workbook(&imported.value).unwrap();
        assert!(!marksheet_syntax::parse(&text).has_errors());
        assert!(imported.report.outcomes().iter().any(|outcome| {
            outcome.feature == "core_styles"
                && outcome.outcome == crate::FeatureOutcome::Approximated
                && outcome.locations.contains(&ConversionLocation::Xlsx {
                    part: "xl/styles.xml".to_owned(),
                    reference: Some("cellXfs[0]".to_owned()),
                })
        }));
    }

    #[test]
    fn imported_currency_precision_survives_xlsx_round_trip() {
        for (format, decimals) in [("[$£-809]#,##0", 0), ("[$£-809]#,##0.00", 2)] {
            let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
            let styles = package_text(&exported.value, "xl/styles.xml")
                .replacen(
                    "<fonts count=\"1\">",
                    &format!(
                        "<numFmts count=\"1\"><numFmt numFmtId=\"164\" formatCode=\"{format}\"/></numFmts><fonts count=\"1\">"
                    ),
                    1,
                )
                .replacen(
                    "<cellXfs count=\"1\"><xf numFmtId=\"0\"",
                    "<cellXfs count=\"1\"><xf numFmtId=\"164\"",
                    1,
                );
            let bytes = rewrite_package(&exported.value, &[("xl/styles.xml", &styles)], &[]);
            let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

            let properties = &imported.value.styles[0].properties;
            assert_eq!(properties.number, Some(NumberFormat::Currency), "{format}");
            assert_eq!(properties.currency.as_deref(), Some("GBP"), "{format}");
            assert_eq!(properties.decimals, Some(decimals), "{format}");

            let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
            let reimported = import_xlsx(&reexported.value, ConversionLimits::default()).unwrap();
            assert_eq!(
                reimported.value.styles[0].properties.decimals,
                Some(decimals),
                "{format}"
            );
        }
    }

    #[test]
    fn numeric_cells_under_a_date_format_report_the_coercion() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let styles = package_text(&exported.value, "xl/styles.xml")
            .replacen("<fonts count=\"1\">", "<fonts count=\"2\">", 1)
            .replacen("<font></font>", "<font></font><font></font>", 1)
            .replacen("<cellXfs count=\"1\">", "<cellXfs count=\"2\">", 1)
            .replacen(
                "</cellXfs>",
                "<xf numFmtId=\"14\" fontId=\"1\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyNumberFormat=\"1\"/></cellXfs>",
                1,
            );
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml")
            .replace("<c r=\"A1\"", "<c r=\"A1\" s=\"1\"")
            .replace("<v>1</v>", "<v>5</v>");
        let bytes = rewrite_package(
            &exported.value,
            &[
                ("xl/styles.xml", &styles),
                ("xl/worksheets/sheet1.xml", &worksheet),
            ],
            &[],
        );
        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();

        assert!(imported.value.sheets[0].items.iter().any(|item| matches!(
            item,
            SheetItem::Block(block)
                if block.cells[0][0].value
                    == Value::Date(Date::from_calendar_date(1900, Month::January, 5).unwrap())
        )));
        assert_eq!(imported.report.fidelity(), crate::Fidelity::Lossy);
        assert!(
            imported.report.outcomes().iter().any(|outcome| {
                outcome.feature == "scalar_cells"
                    && outcome.outcome == crate::FeatureOutcome::Approximated
                    && outcome.locations
                        == vec![ConversionLocation::cell(
                            SheetId::parse("data").unwrap(),
                            Coordinate::parse("A1").unwrap(),
                        )]
            }),
            "{:?}",
            imported.report.outcomes()
        );
    }

    #[test]
    fn fractional_day_rounding_carries_to_the_next_midnight() {
        let part = "xl/worksheets/sheet1.xml";
        let carrying_serial = 1.999_999_999_999_999_8;
        let midnight = |year, month, day| {
            Value::DateTime(
                PrimitiveDateTime::new(
                    Date::from_calendar_date(year, month, day).unwrap(),
                    Time::MIDNIGHT,
                )
                .assume_utc(),
            )
        };

        // The largest binary64 below 2 has a fractional day that rounds to
        // exactly 86,400,000,000,000 nanoseconds. It must carry to the next
        // serial day rather than attempt to create a 24:00 time.
        assert_eq!(
            excel_serial(carrying_serial, false, false, part).unwrap(),
            midnight(1900, Month::January, 2)
        );
        assert_eq!(
            excel_serial(carrying_serial, true, true, part).unwrap(),
            midnight(1904, Month::January, 3)
        );
        assert_eq!(
            excel_serial(2.0, false, false, part).unwrap(),
            Value::Date(Date::from_calendar_date(1900, Month::January, 2).unwrap())
        );
        assert_eq!(
            excel_serial(2.0, true, false, part).unwrap(),
            midnight(1900, Month::January, 2)
        );

        let rounded = rounded_excel_serial(carrying_serial, part).unwrap();
        assert_eq!(rounded.whole, 2);
        assert_eq!(rounded.nanoseconds, 0);

        // At Excel serial 60, an adjacent binary64 is still 0.6139 ns before
        // midnight. It must remain on 1900-02-28, not cross into Excel's
        // fictitious 1900-02-29 (or be shifted to March 1).
        let before_fictitious = f64::from_bits(60.0_f64.to_bits() - 1);
        assert_eq!(
            excel_serial(before_fictitious, false, false, part).unwrap(),
            Value::DateTime(
                PrimitiveDateTime::new(
                    Date::from_calendar_date(1900, Month::February, 28).unwrap(),
                    Time::from_hms_nano(23, 59, 59, 999_999_999).unwrap(),
                )
                .assume_utc(),
            )
        );
    }

    #[test]
    fn xlsx_fractional_day_carry_reexports_as_midnight_datetime() {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let styles = package_text(&exported.value, "xl/styles.xml")
            .replacen("<fonts count=\"1\">", "<fonts count=\"2\">", 1)
            .replacen("<font></font>", "<font></font><font></font>", 1)
            .replacen("<cellXfs count=\"1\">", "<cellXfs count=\"2\">", 1)
            .replacen(
                "</cellXfs>",
                "<xf numFmtId=\"22\" fontId=\"1\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyNumberFormat=\"1\"/></cellXfs>",
                1,
            );
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml")
            .replace("<c r=\"A1\"", "<c r=\"A1\" s=\"1\"")
            .replace("<v>1</v>", "<v>1.9999999999999998</v>");
        let bytes = rewrite_package(
            &exported.value,
            &[
                ("xl/styles.xml", &styles),
                ("xl/worksheets/sheet1.xml", &worksheet),
            ],
            &[],
        );

        let imported = import_xlsx(&bytes, ConversionLimits::default()).unwrap();
        let expected = Value::DateTime(
            PrimitiveDateTime::new(
                Date::from_calendar_date(1900, Month::January, 2).unwrap(),
                Time::MIDNIGHT,
            )
            .assume_utc(),
        );
        assert!(imported.value.sheets[0].items.iter().any(|item| matches!(
            item,
            SheetItem::Block(block) if block.cells[0][0].value == expected
        )));

        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        let reexported_sheet = package_text(&reexported.value, "xl/worksheets/sheet1.xml");
        assert!(
            reexported_sheet.contains("t=\"d\"><v>1900-01-02T00:00:00</v>"),
            "{reexported_sheet}"
        );
        let reimported = import_xlsx(&reexported.value, ConversionLimits::default()).unwrap();
        assert!(reimported.value.sheets[0].items.iter().any(|item| matches!(
            item,
            SheetItem::Block(block) if block.cells[0][0].value == expected
        )));
    }

    fn typed_cell_package(kind: &str, raw: &str) -> Vec<u8> {
        let exported = export_xlsx(&basic_workbook(), ConversionLimits::default()).unwrap();
        let worksheet = package_text(&exported.value, "xl/worksheets/sheet1.xml")
            .replace("<c r=\"A1\"", &format!("<c r=\"A1\" t=\"{kind}\""))
            .replace("<v>1</v>", &format!("<v>{raw}</v>"));
        rewrite_package(
            &exported.value,
            &[("xl/worksheets/sheet1.xml", &worksheet)],
            &[],
        )
    }

    fn first_imported_cell(workbook: &Workbook) -> Value {
        workbook.sheets[0]
            .items
            .iter()
            .find_map(|item| match item {
                SheetItem::Block(block) => Some(block.cells[0][0].value.clone()),
                _ => None,
            })
            .expect("imported workbook must expose its first block cell")
    }

    fn scalar_cell_approximations(report: &ConversionReport) -> Vec<&str> {
        report
            .outcomes()
            .iter()
            .filter(|outcome| {
                outcome.feature == "scalar_cells"
                    && outcome.outcome == crate::FeatureOutcome::Approximated
            })
            .map(|outcome| outcome.detail.as_deref().unwrap_or_default())
            .collect()
    }

    const ASSUMED_UTC_DETAIL: &str =
        "ISO datetime cell without a UTC offset was imported at an assumed UTC offset";

    #[test]
    fn offsetless_iso_datetime_cells_are_imported_at_an_assumed_utc_offset() {
        // ISO 29500 Strict producers write `xsd:dateTime` without an offset.
        for (raw, expected) in [
            ("2013-05-24T18:00:00", Time::from_hms(18, 0, 0).unwrap()),
            (
                "2013-05-24T18:00:00.125",
                Time::from_hms_milli(18, 0, 0, 125).unwrap(),
            ),
            (
                "2013-05-24T18:00:00.123456789",
                Time::from_hms_nano(18, 0, 0, 123_456_789).unwrap(),
            ),
        ] {
            let imported = import_xlsx(&typed_cell_package("d", raw), ConversionLimits::default())
                .unwrap_or_else(|failure| panic!("{raw} must import: {failure:?}"));
            assert_eq!(
                first_imported_cell(&imported.value),
                Value::DateTime(
                    PrimitiveDateTime::new(
                        Date::from_calendar_date(2013, Month::May, 24).unwrap(),
                        expected,
                    )
                    .assume_utc(),
                ),
                "{raw}"
            );
            // Marksheet DateTime semantics make the stored offset part of the
            // value, so inventing `Z` is an approximation, not an exact
            // transfer.
            assert_eq!(
                scalar_cell_approximations(&imported.report),
                vec![ASSUMED_UTC_DETAIL],
                "{raw}"
            );
            assert!(
                imported.report.outcomes().iter().any(|outcome| {
                    outcome.detail.as_deref() == Some(ASSUMED_UTC_DETAIL)
                        && outcome.locations
                            == vec![ConversionLocation::cell(
                                SheetId::parse("data").unwrap(),
                                Coordinate::parse("A1").unwrap(),
                            )]
                }),
                "{:?}",
                imported.report.outcomes()
            );
        }
    }

    #[test]
    fn offsetful_iso_datetime_cells_stay_exact() {
        for (raw, offset) in [
            ("2013-05-24T18:00:00Z", UtcOffset::UTC),
            (
                "2013-05-24T18:00:00-04:00",
                UtcOffset::from_hms(-4, 0, 0).unwrap(),
            ),
            (
                "2013-05-24T18:00:00+05:30",
                UtcOffset::from_hms(5, 30, 0).unwrap(),
            ),
        ] {
            let imported = import_xlsx(&typed_cell_package("d", raw), ConversionLimits::default())
                .unwrap_or_else(|failure| panic!("{raw} must import: {failure:?}"));
            assert_eq!(
                first_imported_cell(&imported.value),
                Value::DateTime(OffsetDateTime::new_in_offset(
                    Date::from_calendar_date(2013, Month::May, 24).unwrap(),
                    Time::from_hms(18, 0, 0).unwrap(),
                    offset,
                )),
                "{raw}"
            );
            assert!(
                scalar_cell_approximations(&imported.report).is_empty(),
                "{raw}: {:?}",
                imported.report.outcomes()
            );
        }
    }

    #[test]
    fn iso_datetime_cells_carry_the_end_of_day_spelling() {
        // `xsd:dateTime` defines `24:00:00` as the midnight starting the next
        // day; Marksheet has no hour 24, so the value carries instead.
        let imported = import_xlsx(
            &typed_cell_package("d", "2013-05-24T24:00:00-04:00"),
            ConversionLimits::default(),
        )
        .expect("end-of-day spelling is schema-valid xsd:dateTime");
        assert_eq!(
            first_imported_cell(&imported.value),
            Value::DateTime(OffsetDateTime::new_in_offset(
                Date::from_calendar_date(2013, Month::May, 25).unwrap(),
                Time::MIDNIGHT,
                UtcOffset::from_hms(-4, 0, 0).unwrap(),
            ))
        );
        assert!(
            scalar_cell_approximations(&imported.report).is_empty(),
            "{:?}",
            imported.report.outcomes()
        );

        let offsetless = import_xlsx(
            &typed_cell_package("d", "2013-12-31T24:00:00"),
            ConversionLimits::default(),
        )
        .expect("offsetless end-of-day spelling carries across the year");
        assert_eq!(
            first_imported_cell(&offsetless.value),
            Value::DateTime(
                PrimitiveDateTime::new(
                    Date::from_calendar_date(2014, Month::January, 1).unwrap(),
                    Time::MIDNIGHT,
                )
                .assume_utc(),
            )
        );
        assert_eq!(
            scalar_cell_approximations(&offsetless.report),
            vec![ASSUMED_UTC_DETAIL]
        );

        // An all-zero fraction is still the end-of-day spelling.
        let zero_fraction = import_xlsx(
            &typed_cell_package("d", "2013-05-24T24:00:00.000Z"),
            ConversionLimits::default(),
        )
        .expect("an all-zero fraction is part of the end-of-day spelling");
        assert_eq!(
            first_imported_cell(&zero_fraction.value),
            Value::DateTime(
                PrimitiveDateTime::new(
                    Date::from_calendar_date(2013, Month::May, 25).unwrap(),
                    Time::MIDNIGHT,
                )
                .assume_utc(),
            )
        );

        // A bare decimal point is not an all-zero fraction, and a nonzero one
        // is not the end-of-day spelling at all.
        for raw in ["2013-05-24T24:00:00.", "2013-05-24T24:00:00.001Z"] {
            assert_cell_rejection("d", raw, ConvertErrorCode::InvalidPackage);
        }

        // The carry itself can leave the supported calendar, which is a range
        // failure rather than a spelling failure.
        let overflow = import_xlsx(
            &typed_cell_package("d", "9999-12-31T24:00:00Z"),
            ConversionLimits::default(),
        )
        .expect_err("the carry leaves the supported calendar");
        assert_eq!(overflow.error.code, ConvertErrorCode::InvalidPackage);
        assert_eq!(
            overflow.error.message,
            "ISO datetime cell is outside the supported calendar"
        );
    }

    #[test]
    fn iso_datetime_cells_reject_spellings_the_scalar_model_rejects() {
        for raw in [
            // Offsetless, but not a real civil datetime.
            "2013-05-24T25:00:00",
            "2013-05-24T18:60:00",
            "2013-02-29T18:00:00",
            "2013-05-24T18:00:00.",
            // Boundaries the scalar profile fixed for authored source.
            "2013-05-31T23:59:60Z",
            "2013-05-31T23:59:60",
            "2013-05-24T18:00:00.1234567890Z",
            "2013-05-24T18:00:00.1234567890",
            "2013-05-24T18:00:00+24:00",
            "2013-05-24T18:00:00+00:60",
            // Spellings outside the `xsd:dateTime` lexical space that the
            // host RFC 3339 parser used to accept.
            "2013-05-24t18:00:00z",
            "2013-05-24 18:00:00Z",
            "2013-05-24X18:00:00Z",
            "2013-05-24T18:00:00 ",
            " 2013-05-24T18:00:00",
            "-0001-05-24T18:00:00Z",
            "2013-05-24T24:00:01",
            "2013-05-24T24:30:00Z",
            "",
            "   ",
        ] {
            assert_cell_rejection("d", raw, ConvertErrorCode::InvalidPackage);
        }
    }

    #[test]
    fn offsetless_iso_datetime_cells_stay_offsetless_through_a_round_trip() {
        // Import guesses the offset; export knows it. Because §18.17.4 gives
        // `t="d"` content no offset semantics, the exporter writes a UTC-offset
        // value back in the same offsetless spelling a Strict producer used, so
        // the file a round trip returns is the file it was handed.
        let imported = import_xlsx(
            &typed_cell_package("d", "2013-05-24T18:00:00"),
            ConversionLimits::default(),
        )
        .expect("offsetless xsd:dateTime is ordinary ISO 29500 Strict content");
        let expected = Value::DateTime(
            PrimitiveDateTime::new(
                Date::from_calendar_date(2013, Month::May, 24).unwrap(),
                Time::from_hms(18, 0, 0).unwrap(),
            )
            .assume_utc(),
        );
        assert_eq!(first_imported_cell(&imported.value), expected);

        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        let sheet = package_text(&reexported.value, "xl/worksheets/sheet1.xml");
        assert!(
            sheet.contains("t=\"d\"><v>2013-05-24T18:00:00</v>"),
            "{sheet}"
        );
        assert!(reexported.report.is_lossless(), "{:?}", reexported.report);

        // The completion rule makes the offsetless spelling a lossless codec
        // for a UTC-offset value: the same scalar comes back, still reported
        // once as an assumed offset because the file states none.
        let reimported = import_xlsx(&reexported.value, ConversionLimits::default())
            .expect("the re-exported offsetless spelling is still Strict content");
        assert_eq!(first_imported_cell(&reimported.value), expected);
        assert_eq!(
            scalar_cell_approximations(&reimported.report),
            vec![ASSUMED_UTC_DETAIL]
        );
    }

    fn assert_cell_rejection(kind: &str, raw: &str, code: ConvertErrorCode) {
        let failure = import_xlsx(&typed_cell_package(kind, raw), ConversionLimits::default())
            .expect_err(raw);
        assert_eq!(failure.error.code, code, "{raw}");
        // A per-cell rejection names the cell, like the sibling error-token
        // arm, instead of only the worksheet part.
        assert_eq!(
            failure.error.location,
            Some(xlsx_location("xl/worksheets/sheet1.xml", Some("A1"))),
            "{raw}"
        );
    }

    #[test]
    fn date_only_iso_cells_use_the_authored_date_profile() {
        for (raw, year, month, day) in [
            ("2013-05-24", 2013, Month::May, 24),
            ("0000-02-29", 0, Month::February, 29),
            ("9999-12-31", 9999, Month::December, 31),
        ] {
            let imported = import_xlsx(&typed_cell_package("d", raw), ConversionLimits::default())
                .unwrap_or_else(|failure| panic!("{raw} must import: {failure:?}"));
            assert_eq!(
                first_imported_cell(&imported.value),
                Value::Date(Date::from_calendar_date(year, month, day).unwrap()),
                "{raw}"
            );
            assert!(
                scalar_cell_approximations(&imported.report).is_empty(),
                "{raw}: {:?}",
                imported.report.outcomes()
            );
        }

        // A hand-rolled field split used to admit these: `+013-05-24` imported
        // as year 13, and unpadded or sign-prefixed fields silently normalized.
        // The authored profile rejects every one of them.
        for raw in [
            "+013-05-24",
            "2013-5-024",
            "2013-05-+4",
            "2013-02-29",
            "2013-13-01",
            "20130-5-24",
            "2013/05/24",
        ] {
            assert!(
                !matches!(Value::parse_strict(raw), Ok(Value::Date(_))),
                "{raw} must not be an authored date"
            );
            assert_cell_rejection("d", raw, ConvertErrorCode::InvalidPackage);
        }
    }

    #[test]
    fn iso_time_content_is_unsupported_rather_than_malformed() {
        // ISO 29500-1 §18.17.4 also permits a time here, and openpyxl with
        // iso_dates=True writes one for a `datetime.time` value. Marksheet has
        // no time scalar, so the value is unsupported: the package itself is
        // conformant and must not be reported as malformed.
        for raw in [
            "18:00:00",
            "18:00:00.5",
            "18:00:00.500000",
            "18:00",
            "18:00:00Z",
            "18:00:00+05:30",
            "2013-05-24T18:00",
            "2013-05-24T18:00Z",
        ] {
            assert_cell_rejection("d", raw, ConvertErrorCode::UnsupportedPackage);
        }

        // Control: a garbled value is still a malformed package.
        for raw in [
            "not-a-time",
            "25:00:00",
            "18:00:60",
            "18:00:00.",
            "18:0:00",
            "18:00:00+99:99",
            "18:00:00-00:99",
            "2013-05-24T18:00+99:99",
        ] {
            assert_cell_rejection("d", raw, ConvertErrorCode::InvalidPackage);
        }
    }

    #[test]
    fn iso_datetime_offset_split_defers_validity_to_the_scalar_parser() {
        // The split only separates an offset-shaped tail; it deliberately
        // over-recognizes and leaves validity to `Value::parse_strict`, so a
        // refactor must not start trusting the split's verdict.
        assert_eq!(
            split_iso_datetime_offset("2013-05-24T18:00:00Z"),
            ("2013-05-24T18:00:00", Some("Z"))
        );
        assert_eq!(
            split_iso_datetime_offset("2013-05-24T18:00:00-04:00"),
            ("2013-05-24T18:00:00", Some("-04:00"))
        );
        // Offset-shaped but out of range: split, then rejected downstream.
        assert_eq!(
            split_iso_datetime_offset("2013-05-24T18:00:00+99:99"),
            ("2013-05-24T18:00:00", Some("+99:99"))
        );
        assert!(!matches!(
            Value::parse_strict("2013-05-24T18:00:00+99:99"),
            Ok(Value::DateTime(_))
        ));
        // Not offset shaped: the tail stays civil and fails downstream.
        assert_eq!(
            split_iso_datetime_offset("2013-05-24T18:00:00-0400"),
            ("2013-05-24T18:00:00-0400", None)
        );
        assert_eq!(
            split_iso_datetime_offset("2013-05-24T18:00:00"),
            ("2013-05-24T18:00:00", None)
        );
        // Too short to carry an offset, and a multi-byte tail must not panic.
        assert_eq!(split_iso_datetime_offset(""), ("", None));
        assert_eq!(split_iso_datetime_offset("18:00"), ("18:00", None));
        assert_eq!(
            split_iso_datetime_offset("2013-05-24T18:00:00±0é4:00"),
            ("2013-05-24T18:00:00±0é4:00", None)
        );
    }

    #[test]
    fn boolean_cells_accept_the_xsd_boolean_lexical_space() {
        for (raw, expected) in [("0", false), ("1", true), ("true", true), ("false", false)] {
            let imported = import_xlsx(&typed_cell_package("b", raw), ConversionLimits::default())
                .unwrap_or_else(|failure| panic!("{raw} must import: {failure:?}"));
            assert_eq!(
                first_imported_cell(&imported.value),
                Value::Boolean(expected),
                "{raw}"
            );
            // Schema-valid, unambiguous content: an exact transfer, so the
            // cell contributes no outcome of its own. The workbook-level exact
            // scalar event is unconditional, so it would prove nothing here.
            assert!(
                scalar_cell_approximations(&imported.report).is_empty(),
                "{raw}: {:?}",
                imported.report.outcomes()
            );
            assert!(
                !imported.report.outcomes().iter().any(|outcome| {
                    outcome.locations
                        == vec![ConversionLocation::cell(
                            SheetId::parse("data").unwrap(),
                            Coordinate::parse("A1").unwrap(),
                        )]
                }),
                "{raw}: {:?}",
                imported.report.outcomes()
            );
        }
    }

    #[test]
    fn boolean_cells_reject_spellings_outside_xsd_boolean() {
        // `xsd:boolean` is lower case only, and the attribute reader has
        // always taken that stance.
        for raw in [
            "TRUE", "False", "True", "FALSE", "", " ", " 1", "1 ", "2", "-1", "yes", "on",
        ] {
            assert!(
                parse_bool(raw, "xl/worksheets/sheet1.xml").is_err(),
                "{raw}"
            );
            assert_cell_rejection("b", raw, ConvertErrorCode::InvalidPackage);
        }
    }

    #[test]
    fn unsupported_formula_date_cache_carries_to_the_next_midnight() {
        let style = StyleProperties {
            number: Some(NumberFormat::DateTime),
            ..StyleProperties::default()
        };
        let sheet = SheetId::parse("data").unwrap();
        let coordinate = Coordinate::parse("A1").unwrap();
        let location = ConversionLocation::cell(sheet.clone(), coordinate);
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());

        assert_eq!(
            cell_value(
                None,
                "1.9999999999999998",
                true,
                "XLOOKUP(1,A1:A1,A1:A1)",
                true,
                None,
                "",
                &style,
                &[],
                &sheet,
                no_formula_names(),
                false,
                coordinate,
                "xl/worksheets/sheet1.xml",
                ConversionLimits::default(),
                &mut report,
            )
            .unwrap(),
            Value::DateTime(
                PrimitiveDateTime::new(
                    Date::from_calendar_date(1900, Month::January, 2).unwrap(),
                    Time::MIDNIGHT,
                )
                .assume_utc(),
            )
        );

        let report = report.finish();
        assert!(report.outcomes().iter().any(|outcome| {
            outcome.feature == "portable_formulas"
                && outcome.formula == Some(FormulaDisposition::Replaced)
                && outcome.locations == [location.clone()]
        }));
        let scalar: Vec<_> = report
            .outcomes()
            .iter()
            .filter(|outcome| {
                outcome.feature == "scalar_cells"
                    && outcome.outcome == crate::FeatureOutcome::Approximated
                    && outcome.locations == [location.clone()]
            })
            .collect();
        assert_eq!(scalar.len(), 1, "{scalar:?}");
        assert_eq!(
            scalar[0].detail.as_deref(),
            Some("numeric cell was reinterpreted as an absolute date by its date number format")
        );
    }

    #[test]
    fn fictitious_1900_date_serials_are_preserved_as_numbers() {
        let date = StyleProperties {
            number: Some(NumberFormat::Date),
            ..StyleProperties::default()
        };
        let datetime = StyleProperties {
            number: Some(NumberFormat::DateTime),
            ..StyleProperties::default()
        };
        let sheet = SheetId::parse("data").unwrap();
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());
        let mut coerce = |raw, style: &StyleProperties, date_1904, coordinate| {
            cell_value(
                None,
                raw,
                true,
                "",
                false,
                None,
                "",
                style,
                &[],
                &sheet,
                no_formula_names(),
                date_1904,
                coordinate,
                "xl/worksheets/sheet1.xml",
                ConversionLimits::default(),
                &mut report,
            )
        };

        assert_eq!(
            coerce("59", &date, false, Coordinate::parse("A1").unwrap()).unwrap(),
            Value::Date(Date::from_calendar_date(1900, Month::February, 28).unwrap())
        );
        assert_eq!(
            coerce("60", &date, false, Coordinate::parse("B1").unwrap()).unwrap(),
            Value::Number(60.0)
        );
        assert_eq!(
            coerce("60.5", &datetime, false, Coordinate::parse("C1").unwrap()).unwrap(),
            Value::Number(60.5)
        );
        assert_eq!(
            coerce("61", &date, false, Coordinate::parse("D1").unwrap()).unwrap(),
            Value::Date(Date::from_calendar_date(1900, Month::March, 1).unwrap())
        );
        assert_eq!(
            coerce("60", &date, true, Coordinate::parse("E1").unwrap()).unwrap(),
            Value::Date(Date::from_calendar_date(1904, Month::March, 1).unwrap())
        );
        assert!(coerce("-1", &date, false, Coordinate::parse("F1").unwrap()).is_err());
        assert!(coerce("NaN", &date, false, Coordinate::parse("G1").unwrap()).is_err());

        let report = report.finish();
        let special_locations = [
            ConversionLocation::cell(sheet.clone(), Coordinate::parse("B1").unwrap()),
            ConversionLocation::cell(sheet, Coordinate::parse("C1").unwrap()),
        ];
        let special: Vec<_> = report
            .outcomes()
            .iter()
            .filter(|outcome| {
                outcome.feature == "scalar_cells"
                    && outcome.outcome == crate::FeatureOutcome::Approximated
                    && special_locations
                        .iter()
                        .any(|location| outcome.locations == [location.clone()])
            })
            .collect();
        assert_eq!(special.len(), 2, "{special:?}");
        assert!(special.iter().all(|outcome| {
            outcome.detail.as_deref()
                == Some(
                    "1900 date-system serial for Excel's fictitious 1900-02-29 was preserved numerically",
                )
        }));
    }

    #[test]
    fn fictitious_1900_date_serial_reexports_as_styled_numbers() {
        let date_style = StyleId::parse("excel_date").unwrap();
        let datetime_style = StyleId::parse("excel_datetime").unwrap();
        let source = Workbook {
            styles: vec![
                Style {
                    id: date_style.clone(),
                    properties: StyleProperties {
                        number: Some(NumberFormat::Date),
                        ..StyleProperties::default()
                    },
                    origin: None,
                },
                Style {
                    id: datetime_style.clone(),
                    properties: StyleProperties {
                        number: Some(NumberFormat::DateTime),
                        ..StyleProperties::default()
                    },
                    origin: None,
                },
            ],
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![
                    SheetItem::Block(
                        Block::new(
                            Coordinate::parse("A1").unwrap(),
                            vec![vec![
                                Cell::new(Value::Number(60.0)),
                                Cell::new(Value::Number(60.5)),
                            ]],
                        )
                        .unwrap(),
                    ),
                    SheetItem::Apply(Apply {
                        target: ApplyTarget::Range(Range::single(Coordinate::parse("A1").unwrap())),
                        styles: vec![date_style],
                        origin: None,
                    }),
                    SheetItem::Apply(Apply {
                        target: ApplyTarget::Range(Range::single(Coordinate::parse("B1").unwrap())),
                        styles: vec![datetime_style],
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        };

        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let exported_sheet = package_text(&exported.value, "xl/worksheets/sheet1.xml");
        assert!(exported_sheet.contains("<c r=\"A1\" s=\"1\"><v>60</v></c>"));
        assert!(exported_sheet.contains("<c r=\"B1\" s=\"2\"><v>60.5</v></c>"));
        let exported_styles = package_text(&exported.value, "xl/styles.xml");
        assert!(exported_styles.contains("<xf numFmtId=\"14\""));
        assert!(exported_styles.contains("<xf numFmtId=\"22\""));
        let imported = import_xlsx(&exported.value, ConversionLimits::default()).unwrap();
        assert_eq!(
            imported.value.sheets[0]
                .items
                .iter()
                .find_map(|item| match item {
                    SheetItem::Block(block) if block.anchor == Coordinate::parse("A1").unwrap() => {
                        Some(&block.cells[0][0].value)
                    }
                    _ => None,
                }),
            Some(&Value::Number(60.0))
        );
        assert_eq!(
            imported.value.sheets[0]
                .items
                .iter()
                .find_map(|item| match item {
                    SheetItem::Block(block) if block.anchor == Coordinate::parse("B1").unwrap() => {
                        Some(&block.cells[0][0].value)
                    }
                    _ => None,
                }),
            Some(&Value::Number(60.5))
        );
        let imported_date_style = imported
            .value
            .styles
            .iter()
            .find(|style| style.properties.number == Some(NumberFormat::Date))
            .unwrap()
            .id
            .clone();
        let imported_datetime_style = imported
            .value
            .styles
            .iter()
            .find(|style| style.properties.number == Some(NumberFormat::DateTime))
            .unwrap()
            .id
            .clone();
        assert!(imported.value.sheets[0].items.iter().any(|item| matches!(
            item,
            SheetItem::Apply(Apply {
                target: ApplyTarget::Range(range),
                styles,
                ..
            }) if *range == Range::single(Coordinate::parse("A1").unwrap())
                && styles == std::slice::from_ref(&imported_date_style)
        )));
        assert!(imported.value.sheets[0].items.iter().any(|item| matches!(
            item,
            SheetItem::Apply(Apply {
                target: ApplyTarget::Range(range),
                styles,
                ..
            }) if *range == Range::single(Coordinate::parse("B1").unwrap())
                && styles == std::slice::from_ref(&imported_datetime_style)
        )));
        assert_eq!(
            imported
                .value
                .styles
                .iter()
                .filter(|style| {
                    matches!(
                        style.properties.number,
                        Some(NumberFormat::Date | NumberFormat::DateTime)
                    )
                })
                .count(),
            2
        );
        let locations = [
            ConversionLocation::cell(
                SheetId::parse("data").unwrap(),
                Coordinate::parse("A1").unwrap(),
            ),
            ConversionLocation::cell(
                SheetId::parse("data").unwrap(),
                Coordinate::parse("B1").unwrap(),
            ),
        ];
        let outcomes: Vec<_> = imported
            .report
            .outcomes()
            .iter()
            .filter(|outcome| {
                outcome.feature == "scalar_cells"
                    && locations
                        .iter()
                        .any(|location| outcome.locations == [location.clone()])
            })
            .collect();
        assert_eq!(outcomes.len(), 2, "{outcomes:?}");
        assert!(outcomes.iter().all(|outcome| outcome.detail.as_deref() == Some(
            "1900 date-system serial for Excel's fictitious 1900-02-29 was preserved numerically",
        )));

        let reexported = export_xlsx(&imported.value, ConversionLimits::default()).unwrap();
        let reexported_sheet = package_text(&reexported.value, "xl/worksheets/sheet1.xml");
        assert!(reexported_sheet.contains("<c r=\"A1\" s=\"1\"><v>60</v></c>"));
        assert!(reexported_sheet.contains("<c r=\"B1\" s=\"2\"><v>60.5</v></c>"));
        let reexported_styles = package_text(&reexported.value, "xl/styles.xml");
        assert!(reexported_styles.contains("<xf numFmtId=\"14\""));
        assert!(reexported_styles.contains("<xf numFmtId=\"22\""));
        let reimported = import_xlsx(&reexported.value, ConversionLimits::default()).unwrap();
        assert_eq!(
            reimported.value.sheets[0]
                .items
                .iter()
                .find_map(|item| match item {
                    SheetItem::Block(block) if block.anchor == Coordinate::parse("A1").unwrap() => {
                        Some(&block.cells[0][0].value)
                    }
                    _ => None,
                }),
            Some(&Value::Number(60.0))
        );
        assert_eq!(
            reimported.value.sheets[0]
                .items
                .iter()
                .find_map(|item| match item {
                    SheetItem::Block(block) if block.anchor == Coordinate::parse("B1").unwrap() => {
                        Some(&block.cells[0][0].value)
                    }
                    _ => None,
                }),
            Some(&Value::Number(60.5))
        );
    }

    #[test]
    fn fictitious_1900_date_serial_formula_snapshot_is_preserved_numerically() {
        let style = StyleProperties {
            number: Some(NumberFormat::Date),
            ..StyleProperties::default()
        };
        let sheet = SheetId::parse("data").unwrap();
        let coordinate = Coordinate::parse("A1").unwrap();
        let location = ConversionLocation::cell(sheet.clone(), coordinate);
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());

        assert_eq!(
            cell_value(
                None,
                "60",
                true,
                "XLOOKUP(1,A1:A1,A1:A1)",
                true,
                None,
                "",
                &style,
                &[],
                &sheet,
                no_formula_names(),
                false,
                coordinate,
                "xl/worksheets/sheet1.xml",
                ConversionLimits::default(),
                &mut report,
            )
            .unwrap(),
            Value::Number(60.0)
        );

        let report = report.finish();
        let scalar: Vec<_> = report
            .outcomes()
            .iter()
            .filter(|outcome| {
                outcome.feature == "scalar_cells" && outcome.locations == [location.clone()]
            })
            .collect();
        assert_eq!(scalar.len(), 1, "{scalar:?}");
        assert_eq!(
            scalar[0].detail.as_deref(),
            Some(
                "1900 date-system serial for Excel's fictitious 1900-02-29 was preserved numerically",
            )
        );
        assert!(report.outcomes().iter().any(|outcome| {
            outcome.feature == "portable_formulas"
                && outcome.formula == Some(FormulaDisposition::Replaced)
                && outcome.locations == [location.clone()]
        }));
    }

    #[test]
    fn supported_formula_ignores_a_fictitious_1900_date_cache() {
        let style = StyleProperties {
            number: Some(NumberFormat::Date),
            ..StyleProperties::default()
        };
        let sheet = SheetId::parse("data").unwrap();
        let coordinate = Coordinate::parse("A1").unwrap();
        let location = ConversionLocation::cell(sheet.clone(), coordinate);
        let mut report =
            ConversionReport::new(FormatDescriptor::xlsx(), FormatDescriptor::marksheet_ir());

        assert_eq!(
            cell_value(
                None,
                "60",
                true,
                "SUM(1,2)",
                true,
                None,
                "",
                &style,
                &[],
                &sheet,
                no_formula_names(),
                false,
                coordinate,
                "xl/worksheets/sheet1.xml",
                ConversionLimits::default(),
                &mut report,
            )
            .unwrap(),
            Value::Formula(FormulaSource::new("=SUM(1,2)").unwrap())
        );

        let report = report.finish();
        assert!(report.outcomes().iter().any(|outcome| {
            outcome.feature == "portable_formulas"
                && outcome.formula == Some(FormulaDisposition::Translated)
                && outcome.locations == [location.clone()]
        }));
        assert!(!report.outcomes().iter().any(|outcome| {
            outcome.feature == "scalar_cells" && outcome.locations == [location.clone()]
        }));
    }

    #[test]
    fn defined_name_rewrite_recognizes_a_leading_backslash() {
        let names = BTreeMap::from([(
            "\\total".to_owned(),
            NameId::parse("escaped_total").unwrap(),
        )]);

        assert_eq!(
            translate_excel_formula(
                "SUM(\\Total)",
                FormulaNames {
                    sheets: &BTreeMap::new(),
                    names: &names,
                    local_names: &NO_DEFINED_NAMES,
                    qualified_local_names: &NO_QUALIFIED_LOCAL_NAMES,
                    generated_name_spellings: &NO_GENERATED_LOCAL_NAMES,
                    bare_table_names: &NO_TABLE_NAMES,
                },
                usize::MAX,
                None,
            )
            .unwrap()
            .source,
            "=SUM(escaped_total)"
        );
    }

    #[test]
    fn defined_name_rewrite_preserves_error_literals() {
        let names = BTreeMap::from([("ref".to_owned(), NameId::parse("named_ref").unwrap())]);

        assert_eq!(
            translate_excel_formula(
                "#REF!+REF",
                FormulaNames {
                    sheets: &BTreeMap::new(),
                    names: &names,
                    local_names: &NO_DEFINED_NAMES,
                    qualified_local_names: &NO_QUALIFIED_LOCAL_NAMES,
                    generated_name_spellings: &NO_GENERATED_LOCAL_NAMES,
                    bare_table_names: &NO_TABLE_NAMES,
                },
                usize::MAX,
                None,
            )
            .unwrap()
            .source,
            "=#REF!+named_ref"
        );
    }

    #[test]
    fn quoted_csv_table_headers_keep_xml_whitespace_across_the_round_trip() {
        for (header, reference) in [
            ("Head\nOne", "Head&#10;One"),
            ("Head\tOne", "Head&#9;One"),
            ("Head\rOne", "Head&#13;One"),
        ] {
            // Marksheet source has no spelling for a bare CR in a CSV field
            // (SPEC section 6.3 maps quoted CRLF to LF and the parser rejects
            // a lone CR), so the CR case builds its workbook directly the way
            // an importer would hold one in memory.
            let workbook = if header.contains('\r') {
                Workbook {
                    sheets: vec![Sheet {
                        id: SheetId::parse("data").unwrap(),
                        label: "Data".to_owned(),
                        items: vec![SheetItem::Table(Table {
                            id: TableId::parse("costs").unwrap(),
                            block: Block::new(
                                Coordinate::parse("A1").unwrap(),
                                vec![
                                    vec![
                                        Cell::new(Value::Text(header.to_owned())),
                                        Cell::new(Value::Text("Other".to_owned())),
                                    ],
                                    vec![
                                        Cell::new(Value::Number(1.0)),
                                        Cell::new(Value::Number(2.0)),
                                    ],
                                ],
                            )
                            .unwrap(),
                            origin: None,
                        })],
                        origin: None,
                    }],
                    ..Workbook::default()
                }
            } else {
                let source = format!(
                    "#!marksheet 0.1\n@sheet data \"Data\"\n@table costs A1 csv\n\"{header}\",Other\n1,2\n@end\n"
                );
                let parsed = marksheet_syntax::parse(source.as_bytes());
                assert!(!parsed.has_errors(), "{:?}", parsed.diagnostics);
                parsed.workbook.expect("source lowers to a workbook")
            };

            let exported = export_xlsx(&workbook, ConversionLimits::default()).unwrap();
            assert!(
                package_text(&exported.value, "xl/tables/table1.xml")
                    .contains(&format!("name=\"{reference}\"")),
                "table column {header:?} must be written as {reference}"
            );
            let imported = import_xlsx(&exported.value, ConversionLimits::default())
                .expect("the exported package must be importable");
            let headers = imported.value.sheets[0]
                .items
                .iter()
                .find_map(|item| match item {
                    SheetItem::Table(table) => Some(table.block.cells[0].clone()),
                    _ => None,
                })
                .expect("imported table");
            // A CR line break has no lossless Marksheet spelling, so it is
            // normalized to LF on import — consistently in the worksheet cell
            // and the table column name — and the coercion is reported rather
            // than silently absorbed.
            let expected = normalize_cell_text(header).into_owned();
            assert_eq!(headers[0].value, Value::Text(expected));
            if header.contains('\r') {
                assert_eq!(imported.report.fidelity(), crate::Fidelity::Lossy);
                assert!(
                    imported.report.outcomes().iter().any(|outcome| {
                        outcome.feature == "xlsx_text_line_endings"
                            && outcome.outcome == crate::FeatureOutcome::Omitted
                    }),
                    "{:?}",
                    imported.report.outcomes()
                );
            }
        }
    }

    #[test]
    fn escaped_text_references_are_decoded_rather_than_dropped() {
        let mut source = basic_workbook();
        source.sheets[0].items = vec![SheetItem::Block(
            Block::new(
                Coordinate::parse("A1").unwrap(),
                vec![vec![Cell::new(Value::Text("a&b<c>d\re".to_owned()))]],
            )
            .unwrap(),
        )];
        let exported = export_xlsx(&source, ConversionLimits::default()).unwrap();
        let imported = import_xlsx(&exported.value, ConversionLimits::default()).unwrap();
        let value = imported.value.sheets[0]
            .items
            .iter()
            .find_map(|item| match item {
                SheetItem::Block(block) => Some(block.cells[0][0].value.clone()),
                _ => None,
            })
            .expect("imported block");
        // The character references are decoded, not dropped or turned into
        // spaces; the CR they encode is then normalized to LF, because a bare
        // CR has no lossless Marksheet spelling, and the coercion is reported
        // at the cell.
        assert_eq!(value, Value::Text("a&b<c>d\ne".to_owned()));
        assert_eq!(imported.report.fidelity(), crate::Fidelity::Lossy);
        assert!(
            imported.report.outcomes().iter().any(|outcome| {
                outcome.feature == "scalar_cells"
                    && outcome.outcome == crate::FeatureOutcome::Approximated
                    && outcome.locations
                        == vec![ConversionLocation::cell(
                            SheetId::parse("data").unwrap(),
                            Coordinate::parse("A1").unwrap(),
                        )]
            }),
            "{:?}",
            imported.report.outcomes()
        );
    }
}
