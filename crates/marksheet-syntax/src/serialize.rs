//! Canonical source serialization for source-less semantic workbooks.

use marksheet_calc::{
    formula::{ParseLimits, format_formula, parse as parse_formula},
    prepare::PORTABLE_A1_V1,
};
use marksheet_model::{
    ApplyTarget, Block, ByteSpan, Cell, ColumnGeometry, Coordinate, Diagnostic, Extension,
    ExtensionId, FillTarget, FormulaSource, HorizontalAlignment, LabeledSpan, NameTarget,
    NumberFormat, Range, RowGeometry, Severity, Sheet, SheetItem, StyleProperties, TableRegion,
    Value, VerticalAlignment, Workbook, canonical_number,
};
use time::format_description::well_known::Rfc3339;

use crate::{ParseOptions, parse_with_options};

/// Serializes a semantic workbook to deterministic Draft 0.1 Marksheet source.
///
/// Unlike [`crate::canonicalize`], this entry point does not need a CST and is
/// therefore suitable for imported or programmatically constructed workbooks.
/// The complete semantic model is checked by reparsing the emitted source. A
/// malformed or unrepresentable manually constructed IR is rejected rather
/// than being silently normalized into a different workbook.
///
/// # Errors
///
/// Returns stable Marksheet diagnostics when the workbook contains invalid
/// coordinates, non-finite values, malformed formulas, invalid extension
/// payload boundaries, unresolved references, overlapping blocks, or another
/// semantic state that Draft 0.1 source cannot represent.
pub fn serialize_workbook(workbook: &Workbook) -> Result<Vec<u8>, Vec<Diagnostic>> {
    let mut serializer = Serializer {
        canonicalize_formulas: workbook.settings.formula_profile == PORTABLE_A1_V1,
        ..Serializer::default()
    };
    serializer.write_workbook(workbook);
    if !serializer.diagnostics.is_empty() {
        return Err(serializer.diagnostics);
    }

    while serializer.output.ends_with("\n\n") {
        serializer.output.pop();
    }
    if !serializer.output.ends_with('\n') {
        serializer.output.push('\n');
    }
    let output = serializer.output.into_bytes();

    // Treat every capability present in this IR as host-supported while
    // checking source representability. Runtime capability policy belongs to
    // the host; it must not make serialization of a required declaration fail.
    let mut supported_extensions = workbook
        .extensions
        .iter()
        .map(|declaration| extension_id_text(&declaration.capability))
        .chain(
            workbook
                .extension_instances
                .iter()
                .map(|extension| extension_id_text(&extension.capability)),
        )
        .chain(workbook.sheets.iter().flat_map(|sheet| {
            sheet.items.iter().filter_map(|item| match item {
                SheetItem::Extension(extension) => Some(extension_id_text(&extension.capability)),
                _ => None,
            })
        }))
        .collect::<Vec<_>>();
    supported_extensions.sort();
    supported_extensions.dedup();
    let document = parse_with_options(
        &output,
        &ParseOptions {
            supported_extensions,
        },
    );
    let errors = document
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == Severity::Error)
        .cloned()
        .collect::<Vec<_>>();
    if !errors.is_empty() {
        return Err(errors);
    }
    let Some(mut reparsed) = document.workbook else {
        return Err(vec![serialization_error(
            "MS2201",
            "serialized workbook did not produce a semantic model",
        )]);
    };

    let mut expected = workbook.clone();
    canonicalize_ir(&mut expected)?;
    strip_origins(&mut expected);
    strip_origins(&mut reparsed);
    if !exact_workbooks_equal(&expected, &reparsed) {
        return Err(vec![serialization_error(
            "MS2201",
            "workbook cannot be represented as Draft 0.1 source without changing its semantics",
        )]);
    }
    #[cfg(debug_assertions)]
    assert_output_preserves_semantics(&expected, &reparsed, &output);

    Ok(output)
}

/// Compares two workbooks on everything `Workbook`'s derived `PartialEq`
/// compares, plus the five fields where that derivation is not exact.
///
/// `f64`'s `PartialEq` folds `-0.0` into `0.0`, which SPEC section 11.1 gives a
/// distinct canonical spelling, and `time::OffsetDateTime` compares instants
/// alone, so output that dropped a stored UTC offset compares equal to the
/// workbook it lost it from (SPEC section 13.3, and the rule
/// `marksheet-edit/src/value_equality.rs` documents — that crate depends on this
/// one, so the dependency cannot be taken in the other direction). Both are
/// silent losses of authored meaning, and both must be refused in every build
/// profile rather than only where debug assertions are compiled in.
///
/// The model holds an `f64` in `Value::Number`, `StyleProperties::font_size`,
/// `ColumnGeometry::width`, and `RowGeometry::height`, and an `OffsetDateTime`
/// in `Value::DateTime`. Nothing else the derivation reaches is inexact, so
/// keeping the derived equality as the base is both the smaller change and the
/// self-maintaining one: a field added to the model is compared the moment it
/// is added, and only a new `f64` or `OffsetDateTime` needs a line here.
///
/// The derived equality runs first, so every walk below pairs corresponding
/// elements of two structurally identical workbooks and may compare only the
/// inexact field.
fn exact_workbooks_equal(expected: &Workbook, reparsed: &Workbook) -> bool {
    expected == reparsed
        && expected
            .styles
            .iter()
            .zip(&reparsed.styles)
            .all(|(expected, reparsed)| {
                exact_font_sizes_equal(expected.properties.font_size, reparsed.properties.font_size)
            })
        && expected
            .sheets
            .iter()
            .zip(&reparsed.sheets)
            .all(|(expected, reparsed)| exact_sheets_equal(expected, reparsed))
}

fn exact_font_sizes_equal(expected: Option<f64>, reparsed: Option<f64>) -> bool {
    expected.map(f64::to_bits) == reparsed.map(f64::to_bits)
}

fn exact_sheets_equal(expected: &Sheet, reparsed: &Sheet) -> bool {
    expected
        .items
        .iter()
        .zip(&reparsed.items)
        .all(|pair| match pair {
            (SheetItem::Block(expected), SheetItem::Block(reparsed)) => {
                exact_blocks_equal(expected, reparsed)
            }
            (SheetItem::Table(expected), SheetItem::Table(reparsed)) => {
                exact_blocks_equal(&expected.block, &reparsed.block)
            }
            (SheetItem::ColumnGeometry(expected), SheetItem::ColumnGeometry(reparsed)) => {
                expected.width.to_bits() == reparsed.width.to_bits()
            }
            (SheetItem::RowGeometry(expected), SheetItem::RowGeometry(reparsed)) => {
                expected.height.to_bits() == reparsed.height.to_bits()
            }
            // `Fill`, `Apply`, and `Extension` carry no `f64` and no
            // `OffsetDateTime`, so the derived equality already compared them
            // exactly, as it did the item kinds themselves.
            _ => true,
        })
}

fn exact_blocks_equal(expected: &Block, reparsed: &Block) -> bool {
    expected
        .cells
        .iter()
        .flatten()
        .zip(reparsed.cells.iter().flatten())
        .all(|(expected, reparsed)| exact_values_equal(&expected.value, &reparsed.value))
}

fn exact_values_equal(expected: &Value, reparsed: &Value) -> bool {
    match (expected, reparsed) {
        (Value::Number(expected), Value::Number(reparsed)) => {
            expected.to_bits() == reparsed.to_bits()
        }
        (Value::DateTime(expected), Value::DateTime(reparsed)) => {
            expected.offset() == reparsed.offset()
        }
        // Every other variant is exact under the derived equality, which
        // already compared this pair.
        _ => true,
    }
}

/// Re-checks the admitted round trip on the semantic axis
/// [`crate::semantics::workbook_semantics`] defines.
///
/// [`exact_workbooks_equal`] is the production gate; unrepresentable hand-built
/// IR actually fails earlier still, through `write_workbook`'s own diagnostics
/// or the reparse-error branch. Running this assertion last simply means it
/// only ever sees output that has already passed every representability check,
/// so a panic here can only mean a semantic gap those checks admit.
///
/// The gap it was written for — the two `Value` variants the derived
/// `PartialEq` folds — is now refused in every profile by
/// [`exact_workbooks_equal`], which is strictly stricter than
/// [`crate::semantics::workbook_semantics`] on every entry that axis renders.
/// This assertion stays as the drift check between the two: it fires if the
/// shared axis grows a field the production gate does not yet compare.
///
/// The `debug_assertions` rationale is `format::canonicalize`'s.
/// `serialize_workbook` is a production path — the CLI reaches it through
/// `serialize_imported_workbook` on every XLSX import — so a third pass over
/// the workbook is cost paid by real conversions, and a difference the equality
/// above admitted is a defect in this module rather than a document diagnostic.
#[cfg(debug_assertions)]
fn assert_output_preserves_semantics(expected: &Workbook, reparsed: &Workbook, output: &[u8]) {
    // `expected` rather than the caller's workbook: origins are stripped on
    // both sides, so neither carries the authored-`@book` bit that
    // `workbook_semantics` reads, and serialization always writes `@book`.
    let printed = String::from_utf8_lossy(output);
    crate::semantics::assert_semantics_preserved(
        "serializing a semantic workbook",
        &crate::semantics::SemanticSide {
            label: "workbook",
            source: None,
            workbook: expected,
        },
        &crate::semantics::SemanticSide {
            label: "serialized output",
            source: Some(printed.as_ref()),
            workbook: reparsed,
        },
    );
}

#[derive(Default)]
struct Serializer {
    output: String,
    diagnostics: Vec<Diagnostic>,
    canonicalize_formulas: bool,
}

impl Serializer {
    fn write_workbook(&mut self, workbook: &Workbook) {
        self.output.push_str("#!marksheet 0.1\n");
        self.output.push_str("@book locale=");
        self.output
            .push_str(&json_string(&workbook.settings.locale));
        self.output.push_str(" timezone=");
        self.output
            .push_str(&json_string(&workbook.settings.timezone));
        self.output.push_str(" formula-profile=");
        self.output
            .push_str(&json_string(&workbook.settings.formula_profile));
        self.output.push('\n');

        for style in &workbook.styles {
            self.output.push_str("@style ");
            self.output.push_str(style.id.as_str());
            self.write_style_properties(&style.properties);
            self.output.push('\n');
        }
        for name in &workbook.names {
            self.output.push_str("@name ");
            self.output.push_str(name.id.as_str());
            self.output.push_str(" = ");
            let target = self.name_target(&name.target);
            self.output.push_str(&target);
            self.output.push('\n');
        }
        for declaration in &workbook.extensions {
            self.output.push_str(if declaration.required {
                "@require "
            } else {
                "@use "
            });
            let capability = self.extension_id(&declaration.capability);
            self.output.push_str(&capability);
            self.output.push('\n');
        }
        for extension in &workbook.extension_instances {
            self.write_extension(extension);
        }

        for sheet in &workbook.sheets {
            self.ensure_section_break();
            self.output.push_str("@sheet ");
            self.output.push_str(sheet.id.as_str());
            self.output.push(' ');
            self.output.push_str(&json_string(&sheet.label));
            self.output.push('\n');
            for item in &sheet.items {
                self.write_sheet_item(item);
            }
        }
    }

    fn ensure_section_break(&mut self) {
        while self.output.ends_with("\n\n") {
            self.output.pop();
        }
        if !self.output.is_empty() {
            if !self.output.ends_with('\n') {
                self.output.push('\n');
            }
            self.output.push('\n');
        }
    }

    fn write_style_properties(&mut self, properties: &StyleProperties) {
        if let Some(value) = properties.bold {
            self.property("bold", if value { "true" } else { "false" });
        }
        if let Some(value) = properties.italic {
            self.property("italic", if value { "true" } else { "false" });
        }
        if let Some(value) = properties.wrap {
            self.property("wrap", if value { "true" } else { "false" });
        }
        if let Some(value) = &properties.text_color {
            self.property("text-color", &json_string(value.as_str()));
        }
        if let Some(value) = &properties.fill {
            self.property("fill", &json_string(value.as_str()));
        }
        if let Some(value) = properties.font_size {
            let number = self.number(value, "style font size");
            self.property("font-size", &number);
        }
        if let Some(value) = properties.align {
            self.property(
                "align",
                match value {
                    HorizontalAlignment::Left => "left",
                    HorizontalAlignment::Center => "center",
                    HorizontalAlignment::Right => "right",
                    HorizontalAlignment::General => "general",
                },
            );
        }
        if let Some(value) = properties.valign {
            self.property(
                "valign",
                match value {
                    VerticalAlignment::Top => "top",
                    VerticalAlignment::Middle => "middle",
                    VerticalAlignment::Bottom => "bottom",
                },
            );
        }
        if let Some(value) = properties.number {
            self.property(
                "number",
                match value {
                    NumberFormat::General => "general",
                    NumberFormat::Integer => "integer",
                    NumberFormat::Decimal => "decimal",
                    NumberFormat::Percent => "percent",
                    NumberFormat::Currency => "currency",
                    NumberFormat::Date => "date",
                    NumberFormat::DateTime => "datetime",
                },
            );
        }
        if let Some(value) = properties.decimals {
            self.property("decimals", &value.to_string());
        }
        if let Some(value) = &properties.currency {
            self.property("currency", &json_string(value));
        }
    }

    fn property(&mut self, key: &str, value: &str) {
        self.output.push(' ');
        self.output.push_str(key);
        self.output.push('=');
        self.output.push_str(value);
    }

    fn write_sheet_item(&mut self, item: &SheetItem) {
        match item {
            SheetItem::Block(block) => self.write_block("block", None, block),
            SheetItem::Table(table) => {
                self.write_block("table", Some(table.id.as_str()), &table.block);
            }
            SheetItem::Fill(fill) => {
                self.output.push_str("@fill ");
                let target = self.fill_target(&fill.target);
                self.output.push_str(&target);
                self.output.push(' ');
                let formula = self.formula(&fill.formula, "fill formula");
                self.output.push_str(&formula);
                self.output.push('\n');
            }
            SheetItem::Apply(apply) => {
                self.output.push_str("@apply ");
                let target = self.apply_target(&apply.target);
                self.output.push_str(&target);
                for style in &apply.styles {
                    self.output.push(' ');
                    self.output.push_str(style.as_str());
                }
                self.output.push('\n');
            }
            SheetItem::ColumnGeometry(geometry) => self.write_column_geometry(geometry),
            SheetItem::RowGeometry(geometry) => self.write_row_geometry(geometry),
            SheetItem::Extension(extension) => self.write_extension(extension),
        }
    }

    fn write_block(&mut self, kind: &str, table: Option<&str>, block: &Block) {
        self.output.push('@');
        self.output.push_str(kind);
        self.output.push(' ');
        if let Some(table) = table {
            self.output.push_str(table);
            self.output.push(' ');
        }
        let anchor = self.coordinate(block.anchor, "block anchor");
        self.output.push_str(&anchor);
        self.output.push(' ');
        self.output.push_str(block.encoding.name());
        self.output.push('\n');

        let Some(width) = block.cells.first().map(Vec::len) else {
            self.diagnostics.push(serialization_error(
                "MS1204",
                "block requires at least one row and field",
            ));
            self.output.push_str("\n@end\n");
            return;
        };
        if width == 0 || block.cells.iter().any(|row| row.len() != width) {
            self.diagnostics.push(serialization_error(
                "MS1204",
                "block rows must have equal positive field counts",
            ));
        }
        let delimiter = block.encoding.delimiter();
        for row in &block.cells {
            for (index, cell) in row.iter().enumerate() {
                if index != 0 {
                    self.output.push(char::from(delimiter));
                }
                let scalar = self.value(cell);
                let force = row.len() == 1 && scalar == "@end";
                self.output
                    .push_str(&delimited_quote(&scalar, force, delimiter));
            }
            self.output.push('\n');
        }
        self.output.push_str("@end\n");
    }

    fn value(&mut self, cell: &Cell) -> String {
        match &cell.value {
            Value::Blank => String::new(),
            Value::Text(text) => {
                if text.contains('\r') {
                    self.diagnostics.push(serialization_error(
                        "MS2201",
                        "cell text cannot contain a carriage return in canonical source",
                    ));
                }
                let safe_unforced = matches!(
                    Value::parse_strict(text),
                    Ok(Value::Text(ref parsed)) if parsed == text
                ) && !text.starts_with('\'');
                if safe_unforced {
                    text.clone()
                } else {
                    format!("'{text}")
                }
            }
            Value::Number(number) => self.number(*number, "cell number"),
            Value::Boolean(boolean) => boolean.to_string(),
            Value::Date(date) => {
                let year = date.year();
                if !(0..=9999).contains(&year) {
                    self.diagnostics.push(serialization_error(
                        "MS2201",
                        "cell date must have a four-digit non-negative year",
                    ));
                }
                format!(
                    "{year:04}-{month:02}-{day:02}",
                    month = u8::from(date.month()),
                    day = date.day()
                )
            }
            Value::DateTime(datetime) => datetime.format(&Rfc3339).unwrap_or_else(|error| {
                self.diagnostics.push(serialization_error(
                    "MS2201",
                    format!("cell datetime is not representable as RFC 3339: {error}"),
                ));
                "1970-01-01T00:00:00Z".to_owned()
            }),
            Value::Formula(formula) => self.formula(formula, "cell formula"),
            Value::Error(error) => error.to_string(),
        }
    }

    fn number(&mut self, value: f64, description: &str) -> String {
        canonical_number(value).unwrap_or_else(|error| {
            self.diagnostics.push(serialization_error(
                "MS2201",
                format!("{description} is invalid: {error}"),
            ));
            "0".to_owned()
        })
    }

    fn formula(&mut self, formula: &FormulaSource, description: &str) -> String {
        canonical_formula(formula, self.canonicalize_formulas).unwrap_or_else(|message| {
            self.diagnostics.push(serialization_error(
                "MS2202",
                format!("{description} is invalid: {message}"),
            ));
            "=0".to_owned()
        })
    }

    fn name_target(&mut self, target: &NameTarget) -> String {
        match target {
            NameTarget::Cell(target) => {
                let coordinate = self.coordinate(target.coordinate, "named cell coordinate");
                format!("{}!{coordinate}", target.sheet)
            }
            NameTarget::Range(target) => {
                let range = self.range(target.range, "named range");
                // Named cells and named ranges are intentionally distinct in
                // the semantic model even when a range has one cell.
                let range = if target.range.start == target.range.end {
                    format!("{range}:{range}")
                } else {
                    range
                };
                format!("{}!{range}", target.sheet)
            }
            NameTarget::TableColumn { table, header } => {
                self.structured_target(table.as_str(), header, "named table column")
            }
        }
    }

    fn fill_target(&mut self, target: &FillTarget) -> String {
        match target {
            FillTarget::Range(range) => self.range(*range, "fill range"),
            FillTarget::TableColumn { table, header } => {
                self.structured_target(table.as_str(), header, "fill table column")
            }
        }
    }

    fn apply_target(&mut self, target: &ApplyTarget) -> String {
        match target {
            ApplyTarget::Range(range) => self.range(*range, "style application range"),
            ApplyTarget::Table { table, region } => {
                let header = match region {
                    TableRegion::Headers => "#Headers",
                    TableRegion::Data => "#Data",
                    TableRegion::Column { header } => header,
                };
                self.structured_target(table.as_str(), header, "style application target")
            }
        }
    }

    fn structured_target(&mut self, id: &str, header: &str, description: &str) -> String {
        if header.is_empty() || header.contains(['\n', '\r']) {
            self.diagnostics.push(serialization_error(
                "MS2102",
                format!("{description} has an empty or multiline header"),
            ));
        }
        format!("{id}[{}]", header.replace(']', "]]"))
    }

    fn coordinate(&mut self, coordinate: Coordinate, description: &str) -> String {
        if coordinate.column == 0 || coordinate.row == 0 {
            self.diagnostics.push(serialization_error(
                "MS1202",
                format!("{description} must use positive one-based axes"),
            ));
            return "A1".to_owned();
        }
        coordinate.to_string()
    }

    fn range(&mut self, range: Range, description: &str) -> String {
        let start = self.coordinate(range.start, description);
        let end = self.coordinate(range.end, description);
        if range.start.column > range.end.column || range.start.row > range.end.row {
            self.diagnostics.push(serialization_error(
                "MS1202",
                format!("{description} must be normalized from top-left to bottom-right"),
            ));
        }
        if range.start == range.end {
            start
        } else {
            format!("{start}:{end}")
        }
    }

    fn write_column_geometry(&mut self, geometry: &ColumnGeometry) {
        let columns = geometry.columns;
        if columns.start == 0 || columns.end == 0 || columns.start > columns.end {
            self.diagnostics.push(serialization_error(
                "MS1202",
                "column geometry range must be normalized and one-based",
            ));
        }
        let start = Coordinate {
            column: columns.start.max(1),
            row: 1,
        }
        .column_name();
        let end = Coordinate {
            column: columns.end.max(1),
            row: 1,
        }
        .column_name();
        self.output.push_str("@column ");
        self.output.push_str(&start);
        if start != end {
            self.output.push(':');
            self.output.push_str(&end);
        }
        self.output.push_str(" width=");
        let width = self.number(geometry.width, "column width");
        self.output.push_str(&width);
        self.output.push('\n');
    }

    fn write_row_geometry(&mut self, geometry: &RowGeometry) {
        let rows = geometry.rows;
        if rows.start == 0 || rows.end == 0 || rows.start > rows.end {
            self.diagnostics.push(serialization_error(
                "MS1202",
                "row geometry range must be normalized and one-based",
            ));
        }
        self.output.push_str("@row ");
        self.output.push_str(&rows.start.max(1).to_string());
        if rows.start != rows.end {
            self.output.push(':');
            self.output.push_str(&rows.end.max(1).to_string());
        }
        self.output.push_str(" height=");
        let height = self.number(geometry.height, "row height");
        self.output.push_str(&height);
        self.output.push('\n');
    }

    fn extension_id(&mut self, capability: &ExtensionId) -> String {
        if capability.major == 0 {
            self.diagnostics.push(serialization_error(
                "MS1201",
                "extension major version must be positive",
            ));
        }
        extension_id_text(capability)
    }

    fn write_extension(&mut self, extension: &Extension) {
        self.output.push_str("@extension ");
        let capability = self.extension_id(&extension.capability);
        self.output.push_str(&capability);
        self.output.push(' ');
        self.output.push_str(&json_string(&extension.name));
        self.output.push('\n');
        match canonical_extension_payload(&extension.payload) {
            Ok(payload) => self.output.push_str(&payload),
            Err(message) => self
                .diagnostics
                .push(serialization_error("MS1101", message)),
        }
        self.output.push_str("@end\n");
    }
}

fn canonical_formula(
    formula: &FormulaSource,
    canonicalize_formulas: bool,
) -> Result<String, String> {
    if !canonicalize_formulas {
        FormulaSource::new(formula.as_str()).map_err(|error| error.to_string())?;
        return Ok(formula.as_str().to_owned());
    }
    let parsed = parse_formula(formula.as_str(), &ParseLimits::default())
        .map_err(|error| error.to_string())?;
    format_formula(&parsed).map_err(|error| error.to_string())
}

/// Applies SPEC section 18 item 12 to an in-memory payload and rejects the two
/// payload shapes Draft 0.1 source cannot carry.
///
/// Item 12 normalizes only an isolated CRLF — one whose carriage return is not
/// itself immediately preceded by a carriage return — so `\r\r\n` survives
/// whole, matching `format::normalize_line_endings` over the same bytes.
fn canonical_extension_payload(payload: &str) -> Result<String, String> {
    if !payload.is_empty() && !payload.ends_with('\n') {
        return Err("non-empty extension payload must end at a physical line boundary".to_owned());
    }
    let mut normalized = String::with_capacity(payload.len());
    let mut characters = payload.chars().peekable();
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
    if normalized.split_terminator('\n').any(|line| line == "@end") {
        return Err("extension payload contains an unescaped @end terminator line".to_owned());
    }
    Ok(normalized)
}

fn canonicalize_ir(workbook: &mut Workbook) -> Result<(), Vec<Diagnostic>> {
    let mut diagnostics = Vec::new();
    let canonicalize_formulas = workbook.settings.formula_profile == PORTABLE_A1_V1;
    for extension in &mut workbook.extension_instances {
        match canonical_extension_payload(&extension.payload) {
            Ok(payload) => extension.payload = payload,
            Err(message) => diagnostics.push(serialization_error("MS1101", message)),
        }
    }
    for sheet in &mut workbook.sheets {
        for item in &mut sheet.items {
            match item {
                SheetItem::Block(block) => {
                    canonicalize_block_formulas(block, canonicalize_formulas, &mut diagnostics);
                }
                SheetItem::Table(table) => {
                    canonicalize_block_formulas(
                        &mut table.block,
                        canonicalize_formulas,
                        &mut diagnostics,
                    );
                }
                SheetItem::Fill(fill) => {
                    match canonical_formula(&fill.formula, canonicalize_formulas) {
                        Ok(formula) => {
                            fill.formula = FormulaSource::new(formula)
                                .expect("canonical formula retains its leading marker");
                        }
                        Err(message) => diagnostics.push(serialization_error("MS2202", message)),
                    }
                }
                SheetItem::Extension(extension) => {
                    match canonical_extension_payload(&extension.payload) {
                        Ok(payload) => extension.payload = payload,
                        Err(message) => diagnostics.push(serialization_error("MS1101", message)),
                    }
                }
                SheetItem::Apply(_) | SheetItem::ColumnGeometry(_) | SheetItem::RowGeometry(_) => {}
            }
        }
    }
    if diagnostics.is_empty() {
        Ok(())
    } else {
        Err(diagnostics)
    }
}

fn canonicalize_block_formulas(
    block: &mut Block,
    canonicalize_formulas: bool,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for cell in block.cells.iter_mut().flatten() {
        let Value::Formula(formula) = &cell.value else {
            continue;
        };
        match canonical_formula(formula, canonicalize_formulas) {
            Ok(source) => {
                cell.value = Value::Formula(
                    FormulaSource::new(source)
                        .expect("canonical formula retains its leading marker"),
                );
            }
            Err(message) => diagnostics.push(serialization_error("MS2202", message)),
        }
    }
}

fn strip_origins(workbook: &mut Workbook) {
    workbook.origin = None;
    workbook.book_origin = None;
    for style in &mut workbook.styles {
        style.origin = None;
    }
    for name in &mut workbook.names {
        name.origin = None;
    }
    for declaration in &mut workbook.extensions {
        declaration.origin = None;
    }
    for extension in &mut workbook.extension_instances {
        extension.origin = None;
        extension.payload_origin = None;
    }
    for sheet in &mut workbook.sheets {
        sheet.origin = None;
        for item in &mut sheet.items {
            match item {
                SheetItem::Block(block) => strip_block_origins(block),
                SheetItem::Table(table) => {
                    table.origin = None;
                    strip_block_origins(&mut table.block);
                }
                SheetItem::Fill(fill) => fill.origin = None,
                SheetItem::Apply(apply) => apply.origin = None,
                SheetItem::ColumnGeometry(geometry) => geometry.origin = None,
                SheetItem::RowGeometry(geometry) => geometry.origin = None,
                SheetItem::Extension(extension) => {
                    extension.origin = None;
                    extension.payload_origin = None;
                }
            }
        }
    }
}

fn strip_block_origins(block: &mut Block) {
    block.origin = None;
    for cell in block.cells.iter_mut().flatten() {
        cell.origin = None;
    }
}

fn extension_id_text(capability: &ExtensionId) -> String {
    format!("{}@{}", capability.id, capability.major)
}

fn json_string(value: &str) -> String {
    // Serializing a borrowed UTF-8 string to JSON has no fallible data model
    // cases; retain a non-panicking boundary for source-less imported text.
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned())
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

fn serialization_error(code: &'static str, message: impl Into<String>) -> Diagnostic {
    Diagnostic {
        code: marksheet_model::DiagnosticCode::new(code)
            .expect("serializer diagnostics use registered Marksheet codes"),
        severity: Severity::Error,
        message: message.into(),
        primary: LabeledSpan {
            span: ByteSpan::empty(0),
            label: None,
        },
        related: Vec::new(),
        context: None,
        suggestion: None,
    }
}

#[cfg(test)]
mod tests {
    use marksheet_model::{
        Apply, Block, Cell, Color, ColumnGeometry, ColumnRange, Coordinate, Extension,
        ExtensionDeclaration, ExtensionId, Fill, FormulaSource, Name, NameId, Range, RowGeometry,
        RowRange, Sheet, SheetCoordinate, SheetId, SheetItem, SheetRange, Style, StyleId,
        StyleProperties, Table, TableId, TableRegion, Value, Workbook, WorkbookSettings,
    };
    use time::{Date, Month, OffsetDateTime};

    use super::*;
    use crate::parse;

    fn cell(value: Value) -> Cell {
        Cell::new(value)
    }

    fn coordinate(column: u64, row: u64) -> Coordinate {
        Coordinate::new(column, row).expect("valid test coordinate")
    }

    fn workbook_with_extension_payload(payload: &str) -> Workbook {
        let extension_id = ExtensionId::parse("opaque@1").unwrap();
        Workbook {
            extensions: vec![ExtensionDeclaration {
                capability: extension_id.clone(),
                required: false,
                origin: None,
            }],
            extension_instances: vec![Extension {
                capability: extension_id,
                name: "mixed-newlines".to_owned(),
                payload: payload.to_owned(),
                origin: None,
                payload_origin: None,
            }],
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(
                        coordinate(1, 1),
                        vec![vec![cell(Value::Text("value".to_owned()))]],
                    )
                    .unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        }
    }

    fn workbook_with_cell(value: Value) -> Workbook {
        Workbook {
            sheets: vec![Sheet {
                id: SheetId::parse("data").unwrap(),
                label: "Data".to_owned(),
                items: vec![SheetItem::Block(
                    Block::new(coordinate(1, 1), vec![vec![cell(value)]]).unwrap(),
                )],
                origin: None,
            }],
            ..Workbook::default()
        }
    }

    fn workbook_with_font_size(font_size: f64) -> Workbook {
        let mut workbook = workbook_with_cell(Value::Blank);
        workbook.styles = vec![Style {
            id: StyleId::parse("note").unwrap(),
            properties: StyleProperties {
                font_size: Some(font_size),
                ..StyleProperties::default()
            },
            origin: None,
        }];
        workbook
    }

    fn workbook_with_sheet_item(item: SheetItem) -> Workbook {
        let mut workbook = workbook_with_cell(Value::Blank);
        workbook.sheets[0].items.push(item);
        workbook
    }

    /// The round-trip gate `serialize_workbook` applies in every build profile
    /// must refuse a reparse that folded `-0` into `0` or dropped a stored UTC
    /// offset.
    ///
    /// Before this predicate existed the gate was the derived `Workbook`
    /// equality, which cannot see either loss, and the only check that could
    /// was a `debug_assertions` assertion — so a release build shipped the
    /// silent loss. A correct serializer round-trips both, so the defect cannot
    /// be provoked through `serialize_workbook` from valid input; the evidence
    /// is taken where the defect lands instead, on the comparison itself, which
    /// makes the test profile-independent rather than `cfg`-gated to a build it
    /// would otherwise never run in.
    ///
    /// Every pair below is a pair the derived equality reports as equal, which
    /// is asserted first: without that the second assertion would prove nothing
    /// about the gap being closed.
    #[test]
    fn the_production_round_trip_gate_refuses_what_derived_equality_folds() {
        let utc = OffsetDateTime::parse("2026-08-16T14:30:00Z", &Rfc3339).unwrap();
        let same_instant_in_london =
            OffsetDateTime::parse("2026-08-16T15:30:00+01:00", &Rfc3339).unwrap();
        let cases = [
            (
                "minus zero folded into zero",
                workbook_with_cell(Value::Number(-0.0)),
                workbook_with_cell(Value::Number(0.0)),
            ),
            (
                "stored UTC offset dropped",
                workbook_with_cell(Value::DateTime(same_instant_in_london)),
                workbook_with_cell(Value::DateTime(utc)),
            ),
            (
                "minus zero folded in a style font size",
                workbook_with_font_size(-0.0),
                workbook_with_font_size(0.0),
            ),
            (
                "minus zero folded in a column width",
                workbook_with_sheet_item(SheetItem::ColumnGeometry(ColumnGeometry {
                    columns: ColumnRange::new(1, 1).unwrap(),
                    width: -0.0,
                    origin: None,
                })),
                workbook_with_sheet_item(SheetItem::ColumnGeometry(ColumnGeometry {
                    columns: ColumnRange::new(1, 1).unwrap(),
                    width: 0.0,
                    origin: None,
                })),
            ),
            (
                "minus zero folded in a row height",
                workbook_with_sheet_item(SheetItem::RowGeometry(RowGeometry {
                    rows: RowRange::new(1, 1).unwrap(),
                    height: -0.0,
                    origin: None,
                })),
                workbook_with_sheet_item(SheetItem::RowGeometry(RowGeometry {
                    rows: RowRange::new(1, 1).unwrap(),
                    height: 0.0,
                    origin: None,
                })),
            ),
        ];

        for (label, expected, reparsed) in cases {
            assert_eq!(
                expected, reparsed,
                "{label}: the derived equality is what admitted this, so it must still fold it"
            );
            assert!(
                !exact_workbooks_equal(&expected, &reparsed),
                "{label}: the production gate must refuse a round trip that lost this"
            );
            assert!(
                exact_workbooks_equal(&expected, &expected),
                "{label}: an unchanged workbook must still compare equal"
            );
        }
    }

    /// The stricter gate must not turn a faithful round trip into `MS2201`: a
    /// minus zero and a non-UTC offset both survive Draft 0.1 source, so both
    /// still serialize.
    #[test]
    fn the_production_round_trip_gate_admits_a_faithful_minus_zero_and_offset() {
        let workbook = workbook_with_cell(Value::Number(-0.0));
        let output = serialize_workbook(&workbook).expect("minus zero is representable");
        assert!(String::from_utf8_lossy(&output).contains("-0"));

        let london = OffsetDateTime::parse("2026-08-16T15:30:00+01:00", &Rfc3339).unwrap();
        let workbook = workbook_with_cell(Value::DateTime(london));
        let output = serialize_workbook(&workbook).expect("a stored offset is representable");
        assert!(String::from_utf8_lossy(&output).contains("+01:00"));
    }

    fn workbook_with_formula_profile(formula_profile: &str) -> Workbook {
        Workbook {
            settings: WorkbookSettings {
                formula_profile: formula_profile.to_owned(),
                ..WorkbookSettings::default()
            },
            sheets: vec![Sheet {
                id: SheetId::parse("main").unwrap(),
                label: "Main".to_owned(),
                items: vec![
                    SheetItem::Block(
                        Block::new(
                            coordinate(1, 1),
                            vec![
                                vec![
                                    cell(Value::Text("Input".to_owned())),
                                    cell(Value::Text("Formula".to_owned())),
                                    cell(Value::Text("Output".to_owned())),
                                ],
                                vec![
                                    cell(Value::Number(1.0)),
                                    cell(Value::Formula(
                                        FormulaSource::new("=sum ( a2 )").unwrap(),
                                    )),
                                    cell(Value::Blank),
                                ],
                            ],
                        )
                        .unwrap(),
                    ),
                    SheetItem::Fill(Fill {
                        target: FillTarget::Range(Range::single(coordinate(3, 2))),
                        formula: FormulaSource::new("=sum ( a2 )").unwrap(),
                        origin: None,
                    }),
                ],
                origin: None,
            }],
            ..Workbook::default()
        }
    }

    #[test]
    fn valid_conformance_fixtures_round_trip_from_semantic_ir() {
        for source in [
            include_bytes!("../../../tests/conformance/valid/all_core.ms").as_slice(),
            include_bytes!("../../../tests/conformance/valid/csv_edge_cases.ms").as_slice(),
            include_bytes!("../../../tests/conformance/valid/extension_payload_crlf.ms").as_slice(),
            include_bytes!("../../../tests/conformance/valid/sparse_blocks.ms").as_slice(),
        ] {
            let options = ParseOptions {
                supported_extensions: vec!["archive@1".to_owned()],
            };
            let document = parse_with_options(source, &options);
            assert!(!document.has_errors(), "{:?}", document.diagnostics);
            let workbook = document.workbook.expect("fixture has semantic IR");

            let once = serialize_workbook(&workbook).expect("semantic IR serializes");
            let reparsed = parse_with_options(&once, &options);
            let twice = serialize_workbook(
                &reparsed
                    .workbook
                    .clone()
                    .expect("serialized source reparses"),
            )
            .expect("reparsed IR serializes");

            assert_eq!(once, twice);
            assert_eq!(crate::canonicalize(&reparsed).unwrap(), once);
            assert!(once.ends_with(b"\n"));
            assert!(!once.ends_with(b"\n\n"));
            assert!(!once.windows(2).any(|window| window == b"\r\n"));
        }
    }

    #[test]
    fn semantic_extension_payload_normalizes_only_crlf() {
        let workbook = workbook_with_extension_payload("crlf\r\nlone\rbyte\n");

        let source = serialize_workbook(&workbook).expect("semantic workbook serializes");

        assert!(
            source
                .windows(b"crlf\nlone\rbyte\n@end\n".len())
                .any(|window| window == b"crlf\nlone\rbyte\n@end\n")
        );
        assert!(!source.windows(2).any(|window| window == b"\r\n"));
    }

    #[test]
    fn semantic_extension_payload_rejects_trailing_lone_cr() {
        let workbook = workbook_with_extension_payload("not-a-boundary\r");

        let diagnostics = serialize_workbook(&workbook).unwrap_err();

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code.as_str(), "MS1101");
        assert_eq!(
            diagnostics[0].message,
            "non-empty extension payload must end at a physical line boundary"
        );
    }

    #[test]
    fn custom_formula_profiles_preserve_cell_and_fill_formula_bodies() {
        let workbook = workbook_with_formula_profile("vendor@1");

        let once = serialize_workbook(&workbook).expect("custom-profile workbook serializes");
        let text = String::from_utf8(once.clone()).expect("serialized output is UTF-8");

        assert!(text.contains("1,=sum ( a2 ),\n"), "{text}");
        assert!(text.contains("@fill C2 =sum ( a2 )\n"), "{text}");
        assert!(!text.contains("=SUM(A2)"), "{text}");

        let reparsed = parse(&once);
        assert!(
            !reparsed.has_errors(),
            "custom-profile source must reparse: {:?}",
            reparsed.diagnostics
        );
        let twice = serialize_workbook(
            &reparsed
                .workbook
                .expect("custom-profile source has semantic IR"),
        )
        .expect("reparsed custom-profile workbook serializes");
        assert_eq!(once, twice);
    }

    #[test]
    fn portable_formula_profiles_still_canonicalize_formula_bodies() {
        let workbook = workbook_with_formula_profile("portable-a1@1");

        let source = serialize_workbook(&workbook).expect("portable workbook serializes");
        let text = String::from_utf8(source).expect("serialized output is UTF-8");

        assert!(text.contains("1,=SUM(A2),\n"), "{text}");
        assert!(text.contains("@fill C2 =SUM(A2)\n"), "{text}");
    }

    #[test]
    fn malformed_custom_profile_formula_ir_returns_diagnostics_without_panicking() {
        let mut workbook = workbook_with_formula_profile("vendor@1");
        let SheetItem::Block(block) = &mut workbook.sheets[0].items[0] else {
            panic!("formula-profile helper starts with a block");
        };
        let malformed = serde_json::from_str::<FormulaSource>("\"not-a-formula\"")
            .expect("transparent formula source deserializes");
        block.cells[1][1].value = Value::Formula(malformed);

        let diagnostics = serialize_workbook(&workbook).unwrap_err();

        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code.as_str(), "MS2202");
        assert!(diagnostics[0].message.contains("must begin with '='"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn imported_workbook_serializes_every_semantic_section() {
        let table_id = TableId::parse("sales").unwrap();
        let style_id = StyleId::parse("money").unwrap();
        let extension_id = ExtensionId::parse("archive@1").unwrap();
        let sheet_id = SheetId::parse("inputs").unwrap();
        let table = Table {
            id: table_id.clone(),
            block: Block::new(
                coordinate(1, 1),
                vec![
                    vec![
                        cell(Value::Text("Item".to_owned())),
                        cell(Value::Text("Amount".to_owned())),
                        cell(Value::Text("Result] net".to_owned())),
                    ],
                    vec![
                        cell(Value::Text("Widget".to_owned())),
                        cell(Value::Number(12.5)),
                        cell(Value::Blank),
                    ],
                ],
            )
            .unwrap(),
            origin: None,
        };
        let values = Block::new(
            coordinate(6, 1),
            vec![
                vec![
                    cell(Value::Blank),
                    cell(Value::Text(String::new())),
                    cell(Value::Boolean(true)),
                    cell(Value::Date(
                        Date::from_calendar_date(2026, Month::August, 16).unwrap(),
                    )),
                    cell(Value::DateTime(
                        OffsetDateTime::parse("2026-08-16T14:30:00Z", &Rfc3339).unwrap(),
                    )),
                    cell(Value::Error(marksheet_model::CellError::NotAvailable)),
                    cell(Value::Formula(
                        FormulaSource::new("= sum ( a1 , 1 )").unwrap(),
                    )),
                ],
                vec![
                    cell(Value::Blank),
                    cell(Value::Text("true".to_owned())),
                    cell(Value::Text("2026-99-99".to_owned())),
                    cell(Value::Text("comma, quote \" and\nline".to_owned())),
                    cell(Value::Number(-0.0)),
                    cell(Value::Boolean(false)),
                    cell(Value::Text("plain".to_owned())),
                ],
            ],
        )
        .unwrap();
        let one_field = Block::new(
            coordinate(1, 1),
            vec![vec![cell(Value::Text("@end".to_owned()))]],
        )
        .unwrap();
        let workbook = Workbook {
            settings: WorkbookSettings {
                locale: "en-GB".to_owned(),
                timezone: "Europe/London".to_owned(),
                formula_profile: "portable-a1@1".to_owned(),
            },
            styles: vec![Style {
                id: style_id.clone(),
                properties: StyleProperties {
                    bold: Some(true),
                    italic: Some(false),
                    wrap: Some(true),
                    text_color: Some(Color::parse("#112233").unwrap()),
                    fill: Some(Color::parse("#AABBCCDD").unwrap()),
                    font_size: Some(10.5),
                    align: Some(HorizontalAlignment::Right),
                    valign: Some(VerticalAlignment::Middle),
                    number: Some(NumberFormat::Currency),
                    decimals: Some(2),
                    currency: Some("GBP".to_owned()),
                },
                origin: None,
            }],
            names: vec![
                Name {
                    id: NameId::parse("first_item").unwrap(),
                    target: NameTarget::Cell(SheetCoordinate {
                        sheet: sheet_id.clone(),
                        coordinate: coordinate(1, 2),
                    }),
                    origin: None,
                },
                Name {
                    id: NameId::parse("input_range").unwrap(),
                    target: NameTarget::Range(SheetRange {
                        sheet: sheet_id.clone(),
                        range: Range::new(coordinate(1, 1), coordinate(2, 2)),
                    }),
                    origin: None,
                },
                Name {
                    id: NameId::parse("single_range").unwrap(),
                    target: NameTarget::Range(SheetRange {
                        sheet: sheet_id.clone(),
                        range: Range::single(coordinate(2, 2)),
                    }),
                    origin: None,
                },
                Name {
                    id: NameId::parse("amounts").unwrap(),
                    target: NameTarget::TableColumn {
                        table: table_id.clone(),
                        header: "Amount".to_owned(),
                    },
                    origin: None,
                },
            ],
            extensions: vec![ExtensionDeclaration {
                capability: extension_id.clone(),
                required: false,
                origin: None,
            }],
            extension_instances: vec![Extension {
                capability: extension_id.clone(),
                name: "workbook".to_owned(),
                payload: "owner=finance\r\nstable=true\r\n".to_owned(),
                origin: None,
                payload_origin: None,
            }],
            sheets: vec![
                Sheet {
                    id: sheet_id,
                    label: "Imported inputs".to_owned(),
                    items: vec![
                        SheetItem::Table(table),
                        SheetItem::Fill(Fill {
                            target: FillTarget::TableColumn {
                                table: table_id.clone(),
                                header: "Result] net".to_owned(),
                            },
                            formula: FormulaSource::new("=[@Amount] * 2").unwrap(),
                            origin: None,
                        }),
                        SheetItem::Apply(Apply {
                            target: ApplyTarget::Table {
                                table: table_id.clone(),
                                region: TableRegion::Headers,
                            },
                            styles: vec![style_id.clone()],
                            origin: None,
                        }),
                        SheetItem::Apply(Apply {
                            target: ApplyTarget::Table {
                                table: table_id.clone(),
                                region: TableRegion::Data,
                            },
                            styles: vec![style_id.clone()],
                            origin: None,
                        }),
                        SheetItem::Apply(Apply {
                            target: ApplyTarget::Table {
                                table: table_id,
                                region: TableRegion::Column {
                                    header: "Amount".to_owned(),
                                },
                            },
                            styles: vec![style_id.clone()],
                            origin: None,
                        }),
                        SheetItem::Block(values),
                        SheetItem::Fill(Fill {
                            target: FillTarget::Range(Range::single(coordinate(6, 2))),
                            formula: FormulaSource::new("=1").unwrap(),
                            origin: None,
                        }),
                        SheetItem::Apply(Apply {
                            target: ApplyTarget::Range(Range::new(
                                coordinate(6, 1),
                                coordinate(12, 1),
                            )),
                            styles: vec![style_id],
                            origin: None,
                        }),
                        SheetItem::ColumnGeometry(ColumnGeometry {
                            columns: ColumnRange::new(1, 4).unwrap(),
                            width: 12.5,
                            origin: None,
                        }),
                        SheetItem::RowGeometry(RowGeometry {
                            rows: RowRange::new(1, 2).unwrap(),
                            height: 18.0,
                            origin: None,
                        }),
                        SheetItem::Extension(Extension {
                            capability: extension_id,
                            name: "sheet".to_owned(),
                            payload: "source=xlsx\r\n".to_owned(),
                            origin: None,
                            payload_origin: None,
                        }),
                    ],
                    origin: None,
                },
                Sheet {
                    id: SheetId::parse("summary").unwrap(),
                    label: "Summary".to_owned(),
                    items: vec![SheetItem::Block(one_field)],
                    origin: None,
                },
            ],
            book_origin: None,
            origin: None,
        };

        let source = serialize_workbook(&workbook).expect("imported workbook serializes");
        let text = String::from_utf8(source.clone()).unwrap();
        assert!(text.contains("@book locale=\"en-GB\" timezone=\"Europe/London\""));
        assert!(text.contains("@fill sales[Result]] net] =[@Amount]*2\n"));
        assert!(text.contains("@name input_range = inputs!A1:B2\n"));
        assert!(text.contains("@name single_range = inputs!B2:B2\n"));
        assert!(text.contains("\"@end\"\n@end\n"));
        assert!(text.contains("owner=finance\nstable=true\n@end\n"));
        assert!(text.contains("=SUM(A1,1)"));
        assert!(!text.contains('\r'));
        assert!(
            !parse_with_options(
                &source,
                &ParseOptions {
                    supported_extensions: vec!["archive@1".to_owned()],
                }
            )
            .has_errors()
        );
    }

    #[test]
    fn malformed_manual_ir_returns_diagnostics_instead_of_panicking() {
        let mut workbook = Workbook::default();
        assert_eq!(
            serialize_workbook(&workbook).unwrap_err()[0].code.as_str(),
            "MS1101"
        );

        workbook.sheets.push(Sheet {
            id: SheetId::parse("data").unwrap(),
            label: "Data".to_owned(),
            items: vec![SheetItem::Block(
                Block::new(coordinate(1, 1), vec![vec![cell(Value::Number(f64::NAN))]]).unwrap(),
            )],
            origin: None,
        });
        assert_eq!(
            serialize_workbook(&workbook).unwrap_err()[0].code.as_str(),
            "MS2201"
        );

        workbook.sheets[0].items = vec![SheetItem::Apply(Apply {
            target: ApplyTarget::Range(Range {
                start: coordinate(2, 2),
                end: coordinate(1, 1),
            }),
            styles: Vec::new(),
            origin: None,
        })];
        assert_eq!(
            serialize_workbook(&workbook).unwrap_err()[0].code.as_str(),
            "MS1202"
        );

        workbook.sheets[0].items = vec![SheetItem::Extension(Extension {
            capability: ExtensionId::parse("opaque@1").unwrap(),
            name: "bad".to_owned(),
            payload: "not newline terminated".to_owned(),
            origin: None,
            payload_origin: None,
        })];
        assert_eq!(
            serialize_workbook(&workbook).unwrap_err()[0].code.as_str(),
            "MS1101"
        );
    }
}
