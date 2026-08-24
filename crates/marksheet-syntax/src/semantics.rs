//! The workbook-level meaning that a canonical rewrite must preserve.
//!
//! SPEC section 18 makes canonical serialization a spelling operation. It
//! normalizes line endings, directive whitespace, identifier and scalar
//! spelling, and — under `portable-a1@1` — formula bodies, while preserving
//! authored order, authored `@book` properties, and every construct whose
//! placement carries meaning. What it must never do is change what the
//! document means.
//!
//! `Workbook`'s derived `PartialEq` cannot express that boundary. It compares
//! `Origin` byte spans that a rewrite legitimately moves, and it compares
//! formula bodies that section 18 deliberately respells, so it reports a
//! difference for every faithful reformat. [`workbook_semantics`] renders the
//! axis in between as an ordered fingerprint: each field a canonical rewrite
//! must preserve, compared exactly, with the two rewrites section 18 licenses
//! normalized identically on both sides — formula respelling under the
//! portable profile (item 11) and isolated-CRLF normalization inside an opaque
//! extension payload (item 12). Two fingerprints therefore differ precisely
//! when canonicalization changed the workbook.
//!
//! One definition serves every caller so the gates cannot drift apart:
//! `format::canonicalize`'s debug admission assertion, the matching assertion
//! in `serialize::serialize_workbook`, and `tests/conformance.rs`, which
//! compiles this file directly by path rather than widening the crate's public
//! API. [`assert_semantics_preserved`] is the one way all three report a
//! difference, so a failure reads the same wherever it comes from.

use marksheet_calc::{
    formula::{ParseLimits, format_formula, parse as parse_formula},
    prepare::PORTABLE_A1_V1,
};
use marksheet_model::{Block, Extension, Sheet, SheetItem, Value, Workbook};

/// Renders every workbook property a canonical rewrite must preserve as an
/// ordered fingerprint.
///
/// Order is part of the axis: SPEC section 18 item 9 forbids reordering
/// directives, properties, sheets, blocks, table rows, and style
/// applications, so the fingerprint is a sequence rather than a set. The
/// lowered `Workbook` keeps top-level styles, names, and extensions in
/// separate collections, so cross-kind interleaving at the top level does
/// not survive lowering and is outside what this axis can enforce.
pub(crate) fn workbook_semantics(workbook: &Workbook) -> Vec<String> {
    // Both sides of a comparison read their own profile. A rewrite that
    // changed the profile is reported by the settings line below rather than
    // by silently switching the formula axis underneath it.
    let canonicalize_formulas = workbook.settings.formula_profile == PORTABLE_A1_V1;
    let settings = &workbook.settings;
    let mut lines = vec![format!(
        "book locale={:?} timezone={:?} formula-profile={:?} authored={}",
        settings.locale,
        settings.timezone,
        settings.formula_profile,
        // SPEC section 18 item 10 keeps an authored `@book` directive even
        // when every property holds its Draft 0.1 default, which is a
        // difference no settings value can show.
        workbook.book_origin.is_some(),
    )];
    for style in &workbook.styles {
        lines.push(format!(
            "style id={id} properties={properties:?} font-size-bits={font_size:?}",
            id = style.id,
            properties = style.properties,
            font_size = style.properties.font_size.map(f64::to_bits),
        ));
    }
    for name in &workbook.names {
        // `NameTarget` is compared through `Debug` rather than `Display`:
        // `Display for Range` collapses `sheet!A1:A1` to `sheet!A1`, which is
        // exactly the kind change (SPEC section 13.4) this axis must catch.
        lines.push(format!(
            "name id={id} target={target:?}",
            id = name.id,
            target = name.target,
        ));
    }
    for declaration in &workbook.extensions {
        lines.push(format!(
            "use capability={capability:?} required={required}",
            capability = declaration.capability,
            required = declaration.required,
        ));
    }
    for extension in &workbook.extension_instances {
        lines.push(extension_line("book-extension", extension));
    }
    for sheet in &workbook.sheets {
        push_sheet(&mut lines, sheet, canonicalize_formulas);
    }
    lines
}

fn push_sheet(lines: &mut Vec<String>, sheet: &Sheet, canonicalize_formulas: bool) {
    lines.push(format!(
        "sheet id={id} label={label:?}",
        id = sheet.id,
        label = sheet.label,
    ));
    for item in &sheet.items {
        match item {
            SheetItem::Block(block) => {
                lines.push(format!("  block anchor={}", block.anchor));
                push_cells(lines, block, canonicalize_formulas);
            }
            SheetItem::Table(table) => {
                lines.push(format!(
                    "  table id={id} anchor={anchor}",
                    id = table.id,
                    anchor = table.block.anchor,
                ));
                push_cells(lines, &table.block, canonicalize_formulas);
            }
            SheetItem::Fill(fill) => lines.push(format!(
                "  fill target={target:?} formula={formula:?}",
                target = fill.target,
                formula = canonical_formula(fill.formula.as_str(), canonicalize_formulas),
            )),
            SheetItem::Apply(apply) => lines.push(format!(
                "  apply target={target:?} styles={styles:?}",
                target = apply.target,
                styles = apply.styles,
            )),
            SheetItem::ColumnGeometry(geometry) => lines.push(format!(
                "  column columns={columns:?} width-bits={width:#018x}",
                columns = geometry.columns,
                width = geometry.width.to_bits(),
            )),
            SheetItem::RowGeometry(geometry) => lines.push(format!(
                "  row rows={rows:?} height-bits={height:#018x}",
                rows = geometry.rows,
                height = geometry.height.to_bits(),
            )),
            SheetItem::Extension(extension) => {
                lines.push(extension_line("  sheet-extension", extension));
            }
        }
    }
}

fn push_cells(lines: &mut Vec<String>, block: &Block, canonicalize_formulas: bool) {
    for (row, cells) in block.cells.iter().enumerate() {
        for (column, cell) in cells.iter().enumerate() {
            lines.push(format!(
                "    cell r{row}c{column} {}",
                value_image(&cell.value, canonicalize_formulas)
            ));
        }
    }
}

fn extension_line(label: &str, extension: &Extension) -> String {
    format!(
        "{label} capability={capability:?} name={name:?} payload={payload:?}",
        capability = extension.capability,
        name = extension.name,
        payload = canonical_payload(&extension.payload),
    )
}

/// Renders one authored scalar by exact typed value, with the single rewrite
/// SPEC section 18 permits — formula respelling — already applied.
///
/// `Value`'s derived `PartialEq` is not exact for two variants, and this
/// predicate replicates the rule documented in
/// `marksheet-edit/src/value_equality.rs` (SPEC section 13.3) rather than
/// depending on it: `marksheet-edit` depends on this crate, so the dependency
/// cannot be taken in this direction. A `Number` is compared by its binary64
/// representation, keeping `-0` distinct from `0` (section 11.1), and a
/// `DateTime` carries its stored UTC offset, so one instant spelled under two
/// offsets stays two values.
fn value_image(value: &Value, canonicalize_formulas: bool) -> String {
    match value {
        Value::Number(number) => format!("number {bits:#018x}", bits = number.to_bits()),
        Value::DateTime(datetime) => format!(
            "datetime {datetime:?} offset={offset:?}",
            offset = datetime.offset(),
        ),
        Value::Formula(formula) => format!(
            "formula {body:?}",
            body = canonical_formula(formula.as_str(), canonicalize_formulas),
        ),
        other => format!("{other:?}"),
    }
}

/// Reduces a formula to the spelling SPEC section 18 requires canonical output
/// to carry, so a faithful respelling compares equal and any other rewrite
/// does not.
///
/// This mirrors `format::canonical_formula`, which this file cannot call
/// because the conformance harness compiles it outside the crate. A malformed
/// body keeps its source spelling for the same reason the formatter keeps it:
/// a formula this crate cannot parse must be compared as authored rather than
/// as a plausible reinterpretation.
fn canonical_formula(source: &str, canonicalize_formulas: bool) -> String {
    if !canonicalize_formulas {
        return source.to_owned();
    }
    let Ok(formula) = parse_formula(source, &ParseLimits::default()) else {
        return source.to_owned();
    };
    format_formula(&formula).unwrap_or_else(|_| source.to_owned())
}

/// Applies the one payload rewrite SPEC section 18 item 12 licenses.
///
/// Only an isolated CRLF is a line ending here — one whose carriage return is
/// not itself immediately preceded by a carriage return. A lone carriage return
/// is unknown payload data that section 17 requires to survive byte-for-byte,
/// so it stays in the fingerprint on both sides, and so does the CRLF that
/// follows one: item 12 leaves `\r\r\n` intact because normalizing it is not
/// idempotent. This mirrors `format::normalize_line_endings`, which this file
/// cannot call for the same reason `canonical_formula` cannot call the
/// formatter's.
fn canonical_payload(payload: &str) -> String {
    let mut normalized = String::with_capacity(payload.len());
    let mut characters = payload.chars().peekable();
    // The previous *input* character: consuming a CRLF pair leaves the LF as
    // the predecessor of whatever follows it.
    let mut previous = None;
    while let Some(character) = characters.next() {
        if character == '\r' && previous != Some('\r') && characters.next_if_eq(&'\n').is_some() {
            normalized.push('\n');
            previous = Some('\n');
        } else {
            normalized.push(character);
            previous = Some(character);
        }
    }
    normalized
}

/// One side of an [`assert_semantics_preserved`] comparison.
pub(crate) struct SemanticSide<'a> {
    /// The name a failure message gives this side.
    pub(crate) label: &'a str,
    /// The source this side lowered from, when the caller has one. A workbook
    /// handed to `serialize_workbook` was built in memory and has none.
    pub(crate) source: Option<&'a str>,
    /// The lowered workbook whose fingerprint is compared.
    pub(crate) workbook: &'a Workbook,
}

/// The number of characters of each side's source a failure message prints.
///
/// The differing entry names the defect; the sources are there only to
/// identify the document it came from. Printing both fingerprints and both
/// documents in full — what `assert_eq!` does — turns a panic on a large
/// workbook into megabytes of output, which is how a real failure gets
/// scrolled past rather than read.
const SOURCE_EXCERPT_CHARS: usize = 320;

/// Asserts that a rewrite preserved [`workbook_semantics`], reporting the first
/// entry the two sides disagree on rather than both fingerprints in full.
///
/// # Panics
///
/// Panics when the two sides lower to different workbooks on that axis.
pub(crate) fn assert_semantics_preserved(
    context: &str,
    before: &SemanticSide<'_>,
    after: &SemanticSide<'_>,
) {
    let before_lines = workbook_semantics(before.workbook);
    let after_lines = workbook_semantics(after.workbook);
    let Some(index) = first_difference(&before_lines, &after_lines) else {
        return;
    };
    panic!(
        "{context} changed the workbook it lowers to.\n\
         first difference at entry {index}; {before_label} has {before_count} \
         entries, {after_label} has {after_count}\n\
         {before_label} entry: {before_entry}\n\
         {after_label} entry: {after_entry}\n\
         {before_label}: {before_source}\n\
         {after_label}: {after_source}",
        before_label = before.label,
        after_label = after.label,
        before_count = before_lines.len(),
        after_count = after_lines.len(),
        before_entry = entry_image(&before_lines, index),
        after_entry = entry_image(&after_lines, index),
        before_source = source_excerpt(before.source),
        after_source = source_excerpt(after.source),
    );
}

/// The index of the first entry two fingerprints disagree on, counting an
/// entry only one side has as a disagreement at that index.
fn first_difference(before: &[String], after: &[String]) -> Option<usize> {
    let shared = before.len().min(after.len());
    (0..shared)
        .find(|&index| before[index] != after[index])
        .or_else(|| (before.len() != after.len()).then_some(shared))
}

fn entry_image(lines: &[String], index: usize) -> String {
    lines.get(index).map_or_else(
        || "<no entry at this index>".to_owned(),
        |line| format!("{line:?}"),
    )
}

/// Renders a bounded, quoted excerpt of one side's source.
fn source_excerpt(source: Option<&str>) -> String {
    let Some(source) = source else {
        return "<no source text>".to_owned();
    };
    let head = source
        .char_indices()
        .nth(SOURCE_EXCERPT_CHARS)
        .map_or(source, |(end, _)| &source[..end]);
    if head.len() == source.len() {
        format!("{head:?}")
    } else {
        format!("{head:?} ... ({} bytes total)", source.len())
    }
}

#[cfg(test)]
mod tests {
    /// Pins the isolated-CRLF exemption for this copy of SPEC section 18
    /// item 12 independently of the formatter's: a carriage-return run stays
    /// whole while an isolated CRLF normalizes, and the result is a fixed
    /// point.
    #[test]
    fn canonical_payload_keeps_a_carriage_return_run_whole() {
        let once = super::canonical_payload("run\r\r\ntail\r\n");
        assert_eq!(once, "run\r\r\ntail\n");
        assert_eq!(super::canonical_payload(&once), once);
    }
}
