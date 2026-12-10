//! Semantic lowering and validation from the lossless CST.

use std::collections::{BTreeMap, HashMap, HashSet};

use marksheet_calc::{formula::ParseLimits, prepare::PORTABLE_A1_V1};
use marksheet_model::{
    Apply, ApplyTarget, Block, Cell, Color, ColumnGeometry, ColumnRange, Coordinate, Extension,
    ExtensionDeclaration, ExtensionId, Fill, FillTarget, FormulaSource, HorizontalAlignment, Name,
    NameId, NameTarget, NumberFormat, Origin, Range, RowGeometry, RowRange, Sheet, SheetCoordinate,
    SheetId, SheetItem, SheetRange, Style, StyleId, StyleProperties, Table, TableId, TableRegion,
    Value, VerticalAlignment, Workbook, is_iso_4217_currency_code,
};

use crate::cst::{
    AlignedGrid, BareCsv, CsvBlock, CsvField, CsvKind, CsvRecord, Directive, ExtensionBlock,
    MarkdownTable, Node, Span,
};
use crate::diagnostic::{error, formula_error, warning};
use crate::tokens::{split_target_and_rest, split_tokens};
use crate::{
    BARE_CSV_BLOCK_ANCHOR, BARE_CSV_SHEET_ID, BARE_CSV_SHEET_LABEL, DiagnosticCollector,
    SyntaxLimits,
};

#[derive(Clone, Debug, Default)]
pub struct ParseOptions {
    /// Capabilities implemented by the host, spelled as `identifier@major`.
    pub supported_extensions: Vec<String>,
}

pub(crate) fn lower(
    source: &[u8],
    nodes: &[Node],
    options: &ParseOptions,
    limits: &SyntaxLimits,
    diagnostics: &mut DiagnosticCollector,
) -> Option<Workbook> {
    let Ok(text) = std::str::from_utf8(source) else {
        return None;
    };
    if let Some(csv) = nodes.iter().find_map(|node| match node {
        Node::BareCsv(csv) => Some(csv),
        _ => None,
    }) {
        return lower_bare_csv(source, text, csv, options, limits, diagnostics);
    }
    if let Some(grid) = nodes.iter().find_map(|node| match node {
        Node::AlignedGrid(grid) => Some(grid),
        _ => None,
    }) {
        return lower_aligned_grid(source, text, grid, options, limits, diagnostics);
    }
    if let Some(table) = nodes.iter().find_map(|node| match node {
        Node::MarkdownTable(table) => Some(table),
        _ => None,
    }) {
        return lower_markdown_table(source, text, table, options, limits, diagnostics);
    }
    let mut lowerer = Lowerer {
        source: text,
        options,
        limits,
        workbook: Workbook::default(),
        current_sheet: None,
        diagnostics,
        book_span: None,
        saw_sheet_boundary: false,
        sheet_ids: HashMap::new(),
        style_ids: HashMap::new(),
        value_ids: HashMap::new(),
        table_headers: HashMap::new(),
        reservations: FootprintReservations::default(),
        pending_names: Vec::new(),
    };
    lowerer.workbook.origin = Some(origin(Span::new(0, source.len())));
    lowerer.validate_header(nodes);
    if lowerer.diagnostics.resource_limit_exceeded() {
        return None;
    }
    for node in nodes {
        lowerer.lower_node(node);
        if lowerer.diagnostics.resource_limit_exceeded() {
            return None;
        }
    }
    lowerer.finish_sheet();
    lowerer.validate_apply_targets();
    if lowerer.diagnostics.resource_limit_exceeded() {
        return None;
    }
    lowerer.resolve_names();
    if lowerer.diagnostics.resource_limit_exceeded() {
        return None;
    }
    let saw_sheet_directive = nodes.iter().any(|node| match node {
        Node::Directive(directive) => lowerer.slice(directive.name) == "sheet",
        _ => false,
    });
    if lowerer.workbook.sheets.is_empty() && !saw_sheet_directive {
        // Naming the selected form (SPEC section 5) rather than assuming the
        // author meant to write `@sheet` keeps this accurate for a bare CSV
        // document whose unquoted first field starts with `#!marksheet` and
        // was sniffed as extended syntax by `detect_source_form` (5.1).
        lowerer.diagnostics.push(error(
            "MS1101",
            "a document selected as extended Marksheet syntax requires at least one @sheet",
            Span::new(source.len(), source.len()),
        ));
    }
    Some(lowerer.workbook)
}

fn lower_bare_csv(
    source: &[u8],
    text: &str,
    csv: &BareCsv,
    options: &ParseOptions,
    limits: &SyntaxLimits,
    diagnostics: &mut DiagnosticCollector,
) -> Option<Workbook> {
    let mut lowerer = Lowerer {
        source: text,
        options,
        limits,
        workbook: Workbook::default(),
        current_sheet: None,
        diagnostics,
        book_span: None,
        saw_sheet_boundary: true,
        sheet_ids: HashMap::new(),
        style_ids: HashMap::new(),
        value_ids: HashMap::new(),
        table_headers: HashMap::new(),
        reservations: FootprintReservations::default(),
        pending_names: Vec::new(),
    };
    lowerer.workbook.origin = Some(origin(Span::new(0, source.len())));
    let sheet =
        SheetId::parse(BARE_CSV_SHEET_ID).expect("the implicit bare-CSV sheet identifier is valid");
    lowerer.sheet_ids.insert(sheet.to_string(), csv.span);
    lowerer.current_sheet = Some(Sheet {
        id: sheet,
        label: BARE_CSV_SHEET_LABEL.to_owned(),
        items: Vec::new(),
        // There is no authored @sheet directive in bare CSV.
        origin: None,
    });
    lowerer.lower_bare_csv(csv);
    if lowerer.diagnostics.resource_limit_exceeded() {
        return None;
    }
    lowerer.finish_sheet();
    Some(lowerer.workbook)
}

fn lower_aligned_grid(
    source: &[u8],
    text: &str,
    grid: &AlignedGrid,
    options: &ParseOptions,
    limits: &SyntaxLimits,
    diagnostics: &mut DiagnosticCollector,
) -> Option<Workbook> {
    let mut lowerer = Lowerer {
        source: text,
        options,
        limits,
        workbook: Workbook::default(),
        current_sheet: None,
        diagnostics,
        book_span: None,
        saw_sheet_boundary: true,
        sheet_ids: HashMap::new(),
        style_ids: HashMap::new(),
        value_ids: HashMap::new(),
        table_headers: HashMap::new(),
        reservations: FootprintReservations::default(),
        pending_names: Vec::new(),
    };
    lowerer.workbook.origin = Some(origin(Span::new(0, source.len())));
    let sheet = SheetId::parse(BARE_CSV_SHEET_ID)
        .expect("the implicit aligned-grid sheet identifier is valid");
    lowerer.sheet_ids.insert(sheet.to_string(), grid.span);
    lowerer.current_sheet = Some(Sheet {
        id: sheet,
        label: BARE_CSV_SHEET_LABEL.to_owned(),
        items: Vec::new(),
        // There is no authored @sheet directive in aligned-grid source.
        origin: None,
    });
    lowerer.lower_aligned_grid(grid);
    if lowerer.diagnostics.resource_limit_exceeded() {
        return None;
    }
    lowerer.finish_sheet();
    Some(lowerer.workbook)
}

fn lower_markdown_table(
    source: &[u8],
    text: &str,
    table: &MarkdownTable,
    options: &ParseOptions,
    limits: &SyntaxLimits,
    diagnostics: &mut DiagnosticCollector,
) -> Option<Workbook> {
    let mut lowerer = Lowerer {
        source: text,
        options,
        limits,
        workbook: Workbook::default(),
        current_sheet: None,
        diagnostics,
        book_span: None,
        saw_sheet_boundary: true,
        sheet_ids: HashMap::new(),
        style_ids: HashMap::new(),
        value_ids: HashMap::new(),
        table_headers: HashMap::new(),
        reservations: FootprintReservations::default(),
        pending_names: Vec::new(),
    };
    lowerer.workbook.origin = Some(origin(Span::new(0, source.len())));
    let sheet = SheetId::parse(BARE_CSV_SHEET_ID)
        .expect("the implicit Markdown-table sheet identifier is valid");
    lowerer.sheet_ids.insert(sheet.to_string(), table.span);
    lowerer.current_sheet = Some(Sheet {
        id: sheet,
        label: BARE_CSV_SHEET_LABEL.to_owned(),
        items: Vec::new(),
        origin: None,
    });
    lowerer.lower_markdown_table(table);
    if lowerer.diagnostics.resource_limit_exceeded() {
        return None;
    }
    lowerer.finish_sheet();
    Some(lowerer.workbook)
}

#[derive(Clone, Copy, Debug)]
struct ReservationStripe {
    end: u64,
    reservation: usize,
}

type ReservationLines = BTreeMap<u64, BTreeMap<u64, ReservationStripe>>;

/// A deterministic online index for the non-overlapping footprints on the
/// current sheet.
///
/// Each rectangle is striped along its shorter axis. A wide rectangle stores
/// one column interval per row; a tall rectangle stores one row interval per
/// column. The work and retained stripes are therefore bounded by the dense
/// CSV cells the scanner has already accepted, without depending on the
/// magnitude of either coordinate.
#[derive(Debug, Default)]
struct FootprintReservations {
    spans: Vec<Span>,
    horizontal: ReservationLines,
    vertical: ReservationLines,
}

impl FootprintReservations {
    fn len(&self) -> usize {
        self.spans.len()
    }

    fn first_overlap(&self, range: Range) -> Option<Span> {
        let horizontal = first_overlapping_reservation(
            &self.horizontal,
            range.start.row,
            range.end.row,
            range.start.column,
            range.end.column,
        );
        if horizontal == Some(0) {
            return self.spans.first().copied();
        }
        let vertical = first_overlapping_reservation(
            &self.vertical,
            range.start.column,
            range.end.column,
            range.start.row,
            range.end.row,
        );
        horizontal
            .into_iter()
            .chain(vertical)
            .min()
            .and_then(|reservation| self.spans.get(reservation).copied())
    }

    fn insert(&mut self, range: Range, span: Span) {
        let reservation = self.spans.len();
        self.spans.push(span);
        let row_extent = range.end.row - range.start.row;
        let column_extent = range.end.column - range.start.column;
        if row_extent <= column_extent {
            for row in range.start.row..=range.end.row {
                let previous = self.horizontal.entry(row).or_default().insert(
                    range.start.column,
                    ReservationStripe {
                        end: range.end.column,
                        reservation,
                    },
                );
                debug_assert!(previous.is_none(), "accepted footprints cannot overlap");
            }
        } else {
            for column in range.start.column..=range.end.column {
                let previous = self.vertical.entry(column).or_default().insert(
                    range.start.row,
                    ReservationStripe {
                        end: range.end.row,
                        reservation,
                    },
                );
                debug_assert!(previous.is_none(), "accepted footprints cannot overlap");
            }
        }
    }
}

fn first_overlapping_reservation(
    lines: &ReservationLines,
    line_start: u64,
    line_end: u64,
    interval_start: u64,
    interval_end: u64,
) -> Option<usize> {
    let mut first = None;
    for (_, intervals) in lines.range(line_start..=line_end) {
        for (_, stripe) in intervals.range(..=interval_end).rev() {
            if stripe.end < interval_start {
                break;
            }
            first = Some(first.map_or(stripe.reservation, |current: usize| {
                current.min(stripe.reservation)
            }));
            if first == Some(0) {
                return first;
            }
        }
    }
    first
}

struct Lowerer<'source, 'diagnostics> {
    source: &'source str,
    options: &'source ParseOptions,
    limits: &'source SyntaxLimits,
    workbook: Workbook,
    current_sheet: Option<Sheet>,
    diagnostics: &'diagnostics mut DiagnosticCollector,
    book_span: Option<Span>,
    /// Tracks the syntactic start of a sheet section independently from
    /// whether that declaration lowered successfully.  A rejected `@sheet`
    /// still ends the preceding section, so later source cannot leak into the
    /// prior sheet or be reinterpreted as workbook-scoped declarations.
    saw_sheet_boundary: bool,
    sheet_ids: HashMap<String, Span>,
    style_ids: HashMap<String, Span>,
    /// Shared namespace for names and tables.
    value_ids: HashMap<String, Span>,
    table_headers: HashMap<String, Vec<String>>,
    reservations: FootprintReservations,
    pending_names: Vec<(NameId, String, Span)>,
}

impl Lowerer<'_, '_> {
    fn validate_header(&mut self, nodes: &[Node]) {
        let Some(Node::Header(header)) = nodes.first() else {
            self.diagnostics.push(error(
                "MS1001",
                "document must begin with a version header",
                Span::new(0, 0),
            ));
            return;
        };
        if self.slice(header.content) != "#!marksheet 0.1" {
            self.diagnostics.push(error(
                "MS1001",
                "supported version header is exactly #!marksheet 0.1",
                header.content,
            ));
        }
    }

    fn lower_node(&mut self, node: &Node) {
        match node {
            Node::Directive(directive) => self.lower_directive(directive),
            Node::CsvBlock(block) => self.lower_csv_block(block),
            // Bare CSV is dispatched before the rich-document lowerer is
            // constructed, so it cannot appear in this path.
            Node::Extension(extension) => self.lower_extension(extension),
            Node::BareCsv(_)
            | Node::AlignedGrid(_)
            | Node::MarkdownTable(_)
            | Node::Header(_)
            | Node::Comment(_)
            | Node::Blank(_)
            | Node::Recovery(_) => {}
        }
    }

    fn lower_directive(&mut self, directive: &Directive) {
        let name = self.slice(directive.name).to_owned();
        if self.current_sheet.is_none()
            && self.saw_sheet_boundary
            && matches!(name.as_str(), "fill" | "apply" | "column" | "row")
        {
            self.invalid(
                directive.line.content,
                "directive is only valid inside a sheet",
            );
            return;
        }
        match name.as_str() {
            "book" => self.lower_book(directive),
            "style" => self.lower_style(directive),
            "name" => self.lower_name(directive),
            "use" => self.lower_extension_declaration(directive, false),
            "require" => self.lower_extension_declaration(directive, true),
            "sheet" => self.lower_sheet(directive),
            "fill" => self.lower_fill(directive),
            "apply" => self.lower_apply(directive),
            "column" => self.lower_column(directive),
            "row" => self.lower_row(directive),
            "end" => self.invalid(directive.line.content, "unexpected @end"),
            _ => self.invalid(directive.name, "unknown directive"),
        }
    }

    fn lower_book(&mut self, directive: &Directive) {
        if self.saw_sheet_boundary {
            self.invalid(directive.line.content, "@book must precede every @sheet");
            return;
        }
        if let Some(first) = self.book_span {
            self.duplicate(directive.line.content, first, "duplicate @book directive");
            return;
        }
        self.book_span = Some(directive.line.content);
        // Keep the directive line (including its original line ending) so an
        // editor can replace an explicit declaration without inventing one
        // for workbooks that only use default settings.
        self.workbook.book_origin = Some(origin(directive.line.span));
        let Some(properties) = self.properties(directive.arguments) else {
            return;
        };
        let mut seen = HashSet::new();
        for property in properties {
            if !seen.insert(property.key.clone()) {
                self.invalid(property.span, "duplicate @book property");
                continue;
            }
            let Some(value) = property.string_value() else {
                self.invalid(property.span, "@book properties require JSON string values");
                continue;
            };
            match property.key.as_str() {
                "locale" => self.workbook.settings.locale = value,
                "timezone" => self.workbook.settings.timezone = value,
                "formula-profile" => self.workbook.settings.formula_profile = value,
                _ => self.invalid(property.span, "unknown @book property"),
            }
        }
    }

    fn lower_sheet(&mut self, directive: &Directive) {
        // A recognized sheet directive is a hard section boundary even when
        // its semantic declaration is invalid.  The CST remains responsible
        // for preserving and locating the malformed declaration; lowering
        // must only ensure that following content cannot attach to the prior
        // recovered sheet.
        self.finish_sheet();
        self.saw_sheet_boundary = true;
        let Some(tokens) = self.exact_tokens(directive.arguments, 2) else {
            return;
        };
        if tokens[0].quoted {
            self.diagnostics.push(error(
                "MS1201",
                "sheet identifier must not be a JSON string",
                tokens[0].span,
            ));
            return;
        }
        let Ok(id) = SheetId::parse(&tokens[0].text) else {
            self.diagnostics
                .push(error("MS1201", "invalid sheet identifier", tokens[0].span));
            return;
        };
        if !tokens[1].quoted {
            self.invalid(tokens[1].span, "sheet label must be a JSON string");
            return;
        }
        if let Some(first) = self.sheet_ids.get(id.as_str()).copied() {
            self.duplicate(tokens[0].span, first, "duplicate sheet identifier");
            return;
        }
        self.sheet_ids.insert(id.to_string(), tokens[0].span);
        self.current_sheet = Some(Sheet {
            id,
            label: tokens[1].text.clone(),
            items: Vec::new(),
            origin: Some(origin(directive.line.span)),
        });
    }

    fn finish_sheet(&mut self) {
        if let Some(sheet) = self.current_sheet.take() {
            self.workbook.sheets.push(sheet);
        }
        self.reservations = FootprintReservations::default();
    }

    // Keeping the validation steps linear yields stable source-order
    // diagnostics and prevents partial semantic items from escaping.
    #[allow(clippy::too_many_lines)]
    fn lower_csv_block(&mut self, csv: &CsvBlock) {
        if self.current_sheet.is_none() && self.saw_sheet_boundary {
            self.invalid(
                csv.directive.line.content,
                "blocks and tables are sheet-scoped",
            );
            return;
        }
        let expected = if csv.kind == CsvKind::Block { 2 } else { 3 };
        let Some(tokens) = self.exact_tokens(csv.directive.arguments, expected) else {
            self.validate_csv_formulas(&csv.records, None);
            return;
        };
        // The grammar spells the encoding as a bare literal, so a JSON string
        // that decodes to an encoding name must not be accepted here.
        let encoding = &tokens[expected - 1];
        if encoding.quoted {
            let span = encoding.span;
            self.invalid(span, "block encoding must not be a JSON string");
            self.validate_csv_formulas(&csv.records, None);
            return;
        }
        let Some(block_encoding) = marksheet_model::BlockEncoding::parse(&encoding.text) else {
            self.invalid(
                csv.directive.arguments,
                "block encoding must be csv or pipe",
            );
            self.validate_csv_formulas(&csv.records, None);
            return;
        };
        let anchor_index = usize::from(csv.kind == CsvKind::Table);
        if tokens[anchor_index].quoted {
            self.diagnostics.push(error(
                "MS1202",
                "block anchor must not be a JSON string",
                tokens[anchor_index].span,
            ));
            self.validate_csv_formulas(&csv.records, None);
            return;
        }
        let Ok(anchor) = Coordinate::parse(&tokens[anchor_index].text) else {
            self.diagnostics.push(error(
                "MS1202",
                "invalid block anchor",
                tokens[anchor_index].span,
            ));
            self.validate_csv_formulas(&csv.records, None);
            return;
        };
        self.validate_csv_formulas(&csv.records, Some(anchor));
        if csv.records.is_empty() {
            self.invalid(csv.body, "CSV block requires at least one record");
            return;
        }
        let width = csv.records[0].fields.len();
        if width == 0
            || csv
                .records
                .iter()
                .any(|record| record.fields.len() != width)
        {
            self.diagnostics.push(error(
                "MS1204",
                "grid records must be rectangular",
                csv.body,
            ));
            return;
        }
        let mut cells = Vec::with_capacity(csv.records.len());
        for record in &csv.records {
            let mut row = Vec::with_capacity(record.fields.len());
            for field in &record.fields {
                let value = match Value::parse_strict(&field.decoded) {
                    Ok(value) => value,
                    Err(parse_error) => {
                        self.diagnostics
                            .push(error("MS2201", parse_error.to_string(), field.span));
                        Value::from_csv_field(&field.decoded)
                    }
                };
                row.push(Cell {
                    value,
                    origin: Some(origin(field.span)),
                });
            }
            cells.push(row);
        }
        let Ok(mut block) = Block::new_with_encoding(anchor, cells, block_encoding) else {
            self.diagnostics
                .push(error("MS1204", "invalid rectangular block", csv.body));
            return;
        };
        block.origin = Some(origin(csv.span));
        let Ok(footprint) = block
            .footprint()
            .and_then(marksheet_model::Footprint::range)
        else {
            self.diagnostics.push(error(
                "MS1202",
                "block footprint exceeds coordinate limits",
                csv.directive.line.content,
            ));
            return;
        };
        if !self.reserve(footprint, csv.directive.line.content) {
            return;
        }

        if csv.kind == CsvKind::Table {
            if tokens[0].quoted {
                self.diagnostics.push(error(
                    "MS1201",
                    "table identifier must not be a JSON string",
                    tokens[0].span,
                ));
                return;
            }
            let Ok(table_id) = TableId::parse(&tokens[0].text) else {
                self.diagnostics
                    .push(error("MS1201", "invalid table identifier", tokens[0].span));
                return;
            };
            if let Some(first) = self.value_ids.get(table_id.as_str()).copied() {
                self.duplicate(
                    tokens[0].span,
                    first,
                    "table conflicts with an existing table or name",
                );
                return;
            }
            self.value_ids.insert(table_id.to_string(), tokens[0].span);
            let mut headers = Vec::new();
            let mut header_spans = HashMap::new();
            for (field, cell) in csv.records[0].fields.iter().zip(&block.cells[0]) {
                let Value::Text(header) = &cell.value else {
                    self.diagnostics.push(error(
                        "MS2201",
                        "table headers must be text values",
                        field.span,
                    ));
                    continue;
                };
                if header.is_empty() {
                    self.diagnostics.push(error(
                        "MS2201",
                        "table headers must be nonblank text",
                        field.span,
                    ));
                }
                if let Some(first) = header_spans.insert(header.clone(), field.span) {
                    self.duplicate_with_code(
                        "MS2201",
                        field.span,
                        first,
                        "table headers must be unique",
                    );
                }
                headers.push(header.clone());
            }
            self.table_headers.insert(table_id.to_string(), headers);
            let table = Table {
                id: table_id,
                block,
                origin: Some(origin(csv.span)),
            };
            self.push_sheet_item(SheetItem::Table(table), csv.directive.line.content);
        } else {
            self.push_sheet_item(SheetItem::Block(block), csv.directive.line.content);
        }
    }

    fn lower_bare_csv(&mut self, csv: &BareCsv) {
        self.lower_implicit_grid_records(&csv.records, csv.body, csv.span, "bare CSV");
    }

    fn lower_aligned_grid(&mut self, grid: &AlignedGrid) {
        // Keep the lowering path shared with bare CSV. The aligned CST owns
        // layout spans, while this short-lived view supplies the same decoded
        // scalar/formula inputs that explicit CSV blocks use.
        let records = grid
            .records
            .iter()
            .map(|record| CsvRecord {
                span: record.span,
                fields: record
                    .fields
                    .iter()
                    .map(|field| CsvField {
                        span: field.token,
                        decoded: field.decoded.clone(),
                        quoted: field.quoted,
                    })
                    .collect(),
                newline: record.newline,
            })
            .collect::<Vec<_>>();
        self.lower_implicit_grid_records(&records, grid.body, grid.span, "aligned grid");
    }

    fn lower_markdown_table(&mut self, table: &MarkdownTable) {
        let Some(header) = &table.header else {
            return;
        };
        let records = std::iter::once(header)
            .chain(&table.records)
            .map(|record| CsvRecord {
                span: record.span,
                fields: record
                    .fields
                    .iter()
                    .map(|field| CsvField {
                        span: field.token,
                        decoded: field.decoded.clone(),
                        quoted: false,
                    })
                    .collect(),
                newline: record.newline,
            })
            .collect::<Vec<_>>();
        self.lower_implicit_grid_records(&records, table.body, table.span, "Markdown table");
    }

    fn lower_implicit_grid_records(
        &mut self,
        records: &[CsvRecord],
        body: Span,
        span: Span,
        source_name: &str,
    ) {
        // An empty byte stream has no record. Treating it as a blank cell
        // would make it indistinguishable from an authored empty record.
        if records.is_empty() {
            self.invalid(body, format!("{source_name} requires at least one record"));
            return;
        }
        let anchor = Coordinate::parse(BARE_CSV_BLOCK_ANCHOR)
            .expect("the implicit-grid block anchor is valid");
        self.validate_csv_formulas(records, Some(anchor));
        let width = records[0].fields.len();
        if width == 0 || records.iter().any(|record| record.fields.len() != width) {
            self.diagnostics
                .push(error("MS1204", "grid records must be rectangular", body));
            return;
        }
        let Some(block) = self.block_from_csv_records(records, anchor, body, span) else {
            return;
        };
        self.push_sheet_item(SheetItem::Block(block), body);
    }

    fn block_from_csv_records(
        &mut self,
        records: &[CsvRecord],
        anchor: Coordinate,
        body: Span,
        span: Span,
    ) -> Option<Block> {
        let mut cells = Vec::with_capacity(records.len());
        for record in records {
            let mut row = Vec::with_capacity(record.fields.len());
            for field in &record.fields {
                let value = match Value::parse_strict(&field.decoded) {
                    Ok(value) => value,
                    Err(parse_error) => {
                        self.diagnostics
                            .push(error("MS2201", parse_error.to_string(), field.span));
                        Value::from_csv_field(&field.decoded)
                    }
                };
                row.push(Cell {
                    value,
                    origin: Some(origin(field.span)),
                });
            }
            cells.push(row);
        }
        let Ok(mut block) = Block::new(anchor, cells) else {
            self.diagnostics
                .push(error("MS1204", "invalid rectangular block", body));
            return None;
        };
        block.origin = Some(origin(span));
        let Ok(footprint) = block
            .footprint()
            .and_then(marksheet_model::Footprint::range)
        else {
            self.diagnostics.push(error(
                "MS1202",
                "block footprint exceeds coordinate limits",
                body,
            ));
            return None;
        };
        if !self.reserve(footprint, body) {
            return None;
        }
        Some(block)
    }

    fn validate_csv_formulas(&mut self, records: &[CsvRecord], anchor: Option<Coordinate>) {
        if self.workbook.settings.formula_profile != PORTABLE_A1_V1 {
            return;
        }
        let sheet = self.current_sheet.as_ref().map(|sheet| sheet.id.clone());
        for (row_index, record) in records.iter().enumerate() {
            for (column_index, field) in record.fields.iter().enumerate() {
                let Ok(formula) = FormulaSource::new(&field.decoded) else {
                    continue;
                };
                let Err(parse_error) =
                    marksheet_calc::formula::parse(formula.as_str(), &ParseLimits::default())
                else {
                    continue;
                };
                let cell = sheet.as_ref().and_then(|_| {
                    anchor.and_then(|anchor| {
                        anchor
                            .offset(
                                u64::try_from(column_index).unwrap_or(u64::MAX),
                                u64::try_from(row_index).unwrap_or(u64::MAX),
                            )
                            .ok()
                    })
                });
                self.diagnostics.push(formula_error(
                    &parse_error,
                    field.span,
                    sheet.as_ref(),
                    cell,
                ));
            }
        }
    }

    fn reserve(&mut self, footprint: Range, span: Span) -> bool {
        let Some(_) = self.current_sheet.as_ref() else {
            self.invalid(span, "blocks and tables are sheet-scoped");
            return false;
        };
        if let Some(first) = self.reservations.first_overlap(footprint) {
            self.duplicate_with_code("MS1302", span, first, "block footprints overlap");
            return false;
        }
        if self
            .limits
            .max_reservations_per_sheet
            .is_some_and(|maximum| self.reservations.len() >= maximum)
        {
            let maximum = self
                .limits
                .max_reservations_per_sheet
                .expect("checked above");
            self.diagnostics.resource_limit(
                "MS1101",
                format!("sheet exceeds the limit of {maximum} accepted block/table reservations"),
                span,
            );
            return false;
        }
        self.reservations.insert(footprint, span);
        true
    }

    fn push_sheet_item(&mut self, item: SheetItem, span: Span) {
        if let Some(sheet) = self.current_sheet.as_mut() {
            sheet.items.push(item);
        } else {
            self.invalid(span, "directive is only valid inside a sheet");
        }
    }

    fn lower_style(&mut self, directive: &Directive) {
        if self.saw_sheet_boundary {
            self.invalid(directive.line.content, "@style must precede every @sheet");
            return;
        }
        let Some((id_token, property_span)) = self.first_token_and_rest(directive.arguments) else {
            return;
        };
        if id_token.quoted {
            self.diagnostics.push(error(
                "MS1201",
                "style identifier must not be a JSON string",
                id_token.span,
            ));
            return;
        }
        let Ok(id) = StyleId::parse(&id_token.text) else {
            self.diagnostics
                .push(error("MS1201", "invalid style identifier", id_token.span));
            return;
        };
        if let Some(first) = self.style_ids.get(id.as_str()).copied() {
            self.duplicate(id_token.span, first, "duplicate style identifier");
            return;
        }
        self.style_ids.insert(id.to_string(), id_token.span);
        let Some(properties) = self.properties(property_span) else {
            return;
        };
        let mut style = StyleProperties::default();
        let mut seen = HashSet::new();
        for property in properties {
            if !seen.insert(property.key.clone()) {
                self.invalid(property.span, "duplicate style property");
                continue;
            }
            let valid = match property.key.as_str() {
                "bold" => assign_bool(&property, &mut style.bold),
                "italic" => assign_bool(&property, &mut style.italic),
                "wrap" => assign_bool(&property, &mut style.wrap),
                "text-color" => assign_color(&property, &mut style.text_color),
                "fill" => assign_color(&property, &mut style.fill),
                "font-size" => assign_positive_number(&property, &mut style.font_size),
                "align" => assign_align(&property, &mut style.align),
                "valign" => assign_valign(&property, &mut style.valign),
                "number" => assign_number_format(&property, &mut style.number),
                "decimals" => assign_decimals(&property, &mut style.decimals),
                "currency" => assign_currency(&property, &mut style.currency),
                _ => false,
            };
            if !valid {
                self.diagnostics
                    .push(error("MS2201", "invalid style property", property.span));
            }
        }
        if style.number == Some(NumberFormat::Currency) && style.currency.is_none() {
            self.diagnostics.push(error(
                "MS2201",
                "currency number styles require a valid ISO 4217 currency code, such as currency=\"USD\"",
                directive.line.content,
            ));
        }
        self.workbook.styles.push(Style {
            id,
            properties: style,
            origin: Some(origin(directive.line.span)),
        });
    }

    fn lower_name(&mut self, directive: &Directive) {
        if self.saw_sheet_boundary {
            self.invalid(directive.line.content, "@name must precede every @sheet");
            return;
        }
        let raw = self.slice(directive.arguments).to_owned();
        let Some((id_raw, target_raw)) = raw.split_once(" = ") else {
            self.invalid(directive.arguments, "expected @name identifier = target");
            return;
        };
        let id_start = directive.arguments.start;
        let id_span = Span::new(id_start, id_start + id_raw.len());
        let Ok(id) = NameId::parse(id_raw) else {
            self.diagnostics
                .push(error("MS1201", "invalid name identifier", id_span));
            return;
        };
        if marksheet_model::resembles_cell_address(id_raw) {
            self.diagnostics.push(error(
                "MS1201",
                "a name cannot resemble a cell address",
                id_span,
            ));
            return;
        }
        if matches!(id_raw, "true" | "false") {
            self.diagnostics.push(error(
                "MS1201",
                "a name cannot use a boolean literal as its identifier",
                id_span,
            ));
            return;
        }
        if let Some(first) = self.value_ids.get(id.as_str()).copied() {
            self.duplicate(
                id_span,
                first,
                "name conflicts with an existing table or name",
            );
            return;
        }
        self.value_ids.insert(id.to_string(), id_span);
        let target = target_raw.trim_matches(' ').to_owned();
        if target.is_empty() {
            self.invalid(directive.arguments, "name target cannot be empty");
            return;
        }
        if has_outer_target_whitespace(&target) {
            self.invalid(
                directive.arguments,
                "name target contains non-space outer whitespace",
            );
            return;
        }
        self.pending_names.push((id, target, directive.line.span));
    }

    fn resolve_names(&mut self) {
        for (id, target, span) in std::mem::take(&mut self.pending_names) {
            let resolved = if let Some((sheet_raw, target_raw)) = target.split_once('!') {
                match SheetId::parse(sheet_raw) {
                    Ok(sheet) if self.sheet_ids.contains_key(sheet.as_str()) => {
                        // Preserve the authored reference shape. `A1` is a scalar
                        // named cell, while `A1:A1` remains a range despite
                        // covering the same coordinate.
                        if let Ok(coordinate) = Coordinate::parse(target_raw) {
                            Some(NameTarget::Cell(SheetCoordinate { sheet, coordinate }))
                        } else if let Ok(range) = Range::parse(target_raw) {
                            Some(NameTarget::Range(SheetRange { sheet, range }))
                        } else {
                            None
                        }
                    }
                    _ => None,
                }
            } else if let Some((table_raw, header)) = parse_bracket_target(&target) {
                match TableId::parse(table_raw) {
                    Ok(table)
                        if self
                            .table_headers
                            .get(table.as_str())
                            .is_some_and(|headers| {
                                headers.iter().any(|candidate| candidate == &header)
                            }) =>
                    {
                        Some(NameTarget::TableColumn { table, header })
                    }
                    _ => None,
                }
            } else {
                None
            };
            if let Some(target) = resolved {
                self.workbook.names.push(Name {
                    id,
                    target,
                    origin: Some(origin(span)),
                });
            } else {
                self.diagnostics
                    .push(error("MS2101", "unresolved named-range target", span));
            }
        }
    }

    fn lower_extension_declaration(&mut self, directive: &Directive, required: bool) {
        if self.saw_sheet_boundary {
            self.invalid(
                directive.line.content,
                "extension declarations must precede sheets",
            );
            return;
        }
        let Some(tokens) = self.exact_tokens(directive.arguments, 1) else {
            return;
        };
        if tokens[0].quoted {
            self.diagnostics.push(error(
                "MS1201",
                "extension capability must not be a JSON string",
                tokens[0].span,
            ));
            return;
        }
        let Ok(capability) = ExtensionId::parse(&tokens[0].text) else {
            self.diagnostics.push(error(
                "MS1201",
                "invalid extension capability",
                tokens[0].span,
            ));
            return;
        };
        if let Some(existing) = self
            .workbook
            .extensions
            .iter()
            .find(|existing| existing.capability.id == capability.id)
        {
            let first = span_from_origin(existing.origin, tokens[0].span);
            self.duplicate(
                tokens[0].span,
                first,
                "duplicate or conflicting extension declaration",
            );
            return;
        }
        let supported = self
            .options
            .supported_extensions
            .iter()
            .any(|candidate| candidate == &tokens[0].text);
        if !supported {
            let diagnostic = if required {
                error(
                    "MS3101",
                    "required extension is not available",
                    tokens[0].span,
                )
            } else {
                warning(
                    "MS3102",
                    "optional extension is not available",
                    tokens[0].span,
                )
            };
            self.diagnostics.push(diagnostic);
        }
        self.workbook.extensions.push(ExtensionDeclaration {
            capability,
            required,
            origin: Some(origin(directive.line.span)),
        });
    }

    fn lower_extension(&mut self, extension: &ExtensionBlock) {
        let Some(tokens) = self.exact_tokens(extension.directive.arguments, 2) else {
            return;
        };
        if tokens[0].quoted {
            self.diagnostics.push(error(
                "MS1201",
                "extension capability must not be a JSON string",
                tokens[0].span,
            ));
            return;
        }
        let Ok(capability) = ExtensionId::parse(&tokens[0].text) else {
            self.diagnostics.push(error(
                "MS1201",
                "invalid extension capability",
                tokens[0].span,
            ));
            return;
        };
        if !tokens[1].quoted {
            self.invalid(
                tokens[1].span,
                "extension instance name must be a JSON string",
            );
            return;
        }
        if self.current_sheet.is_none() && self.saw_sheet_boundary {
            self.invalid(
                extension.directive.line.content,
                "extension instances after @sheet require a valid sheet declaration",
            );
            return;
        }
        let payload = self.slice(extension.payload).to_owned();
        let instance = Extension {
            capability,
            name: tokens[1].text.clone(),
            payload,
            origin: Some(origin(extension.span)),
            payload_origin: Some(origin(extension.payload)),
        };
        if let Some(sheet) = self.current_sheet.as_ref() {
            if let Some(existing) = sheet.items.iter().find_map(|item| match item {
                SheetItem::Extension(existing)
                    if existing.capability == instance.capability
                        && existing.name == instance.name =>
                {
                    Some(existing)
                }
                _ => None,
            }) {
                let first = span_from_origin(existing.origin, extension.directive.line.content);
                self.duplicate(
                    extension.directive.line.content,
                    first,
                    "duplicate extension instance in sheet scope",
                );
                return;
            }
            self.push_sheet_item(
                SheetItem::Extension(instance),
                extension.directive.line.content,
            );
        } else {
            if let Some(existing) = self.workbook.extension_instances.iter().find(|existing| {
                existing.capability == instance.capability && existing.name == instance.name
            }) {
                let first = span_from_origin(existing.origin, extension.directive.line.content);
                self.duplicate(
                    extension.directive.line.content,
                    first,
                    "duplicate extension instance in workbook scope",
                );
                return;
            }
            self.workbook.extension_instances.push(instance);
        }
    }

    fn lower_fill(&mut self, directive: &Directive) {
        let raw = self.slice(directive.arguments);
        let Some((target_raw, formula_raw)) = split_target_and_rest(raw) else {
            self.invalid(directive.arguments, "expected @fill target =formula");
            return;
        };
        let Ok(formula) = FormulaSource::new(formula_raw) else {
            self.invalid(directive.arguments, "fill formula must begin with =");
            return;
        };
        let target = parse_fill_target(target_raw);
        if self.workbook.settings.formula_profile == PORTABLE_A1_V1 {
            if let Err(parse_error) =
                marksheet_calc::formula::parse(formula.as_str(), &ParseLimits::default())
            {
                let sheet = self.current_sheet.as_ref().map(|sheet| sheet.id.clone());
                let cell = sheet.as_ref().and_then(|_| {
                    target
                        .as_ref()
                        .and_then(|target| self.fill_target_anchor(target))
                });
                let formula_start = directive.arguments.end - formula_raw.len();
                self.diagnostics.push(formula_error(
                    &parse_error,
                    Span::new(formula_start, directive.arguments.end),
                    sheet.as_ref(),
                    cell,
                ));
            }
        }
        let Some(target) = target else {
            self.diagnostics.push(error(
                "MS2102",
                "invalid or unresolved fill target",
                directive.arguments,
            ));
            return;
        };
        if !self.fill_target_is_blank(&target) {
            let resolved = self.fill_target_resolves(&target);
            self.diagnostics.push(error(
                if resolved { "MS2201" } else { "MS2102" },
                if resolved {
                    "fill target cells must be blank in source"
                } else {
                    "fill target must resolve to a preceding block or table"
                },
                directive.arguments,
            ));
        }
        self.push_sheet_item(
            SheetItem::Fill(Fill {
                target,
                formula,
                origin: Some(origin(directive.line.span)),
            }),
            directive.line.content,
        );
    }

    fn fill_target_anchor(&self, target: &FillTarget) -> Option<Coordinate> {
        if !self.fill_target_resolves(target) {
            return None;
        }
        match target {
            FillTarget::Range(range) => Some(range.start),
            FillTarget::TableColumn { table, header } => {
                let sheet = self.current_sheet.as_ref()?;
                let table = sheet.items.iter().find_map(|item| match item {
                    SheetItem::Table(candidate) if &candidate.id == table => Some(candidate),
                    _ => None,
                })?;
                if table.block.cells.len() <= 1 {
                    return None;
                }
                let column = table.block.cells.first()?.iter().position(
                    |cell| matches!(&cell.value, Value::Text(candidate) if candidate == header),
                )?;
                table
                    .block
                    .anchor
                    .offset(u64::try_from(column).ok()?, 1)
                    .ok()
            }
        }
    }

    fn fill_target_is_blank(&self, target: &FillTarget) -> bool {
        let Some(sheet) = self.current_sheet.as_ref() else {
            return false;
        };
        match target {
            FillTarget::Range(range) => range_cells(sheet, *range).is_some_and(|cells| {
                !cells.is_empty() && cells.iter().all(|cell| matches!(cell.value, Value::Blank))
            }),
            FillTarget::TableColumn { table, header } => sheet.items.iter().any(|item| {
                let SheetItem::Table(candidate) = item else {
                    return false;
                };
                if &candidate.id != table {
                    return false;
                }
                if candidate.block.cells.len() <= 1 {
                    return false;
                }
                let Some(index) = candidate.block.cells.first().and_then(|row| {
                    row.iter()
                        .position(|cell| matches!(&cell.value, Value::Text(text) if text == header))
                }) else {
                    return false;
                };
                candidate.block.cells[1..]
                    .iter()
                    .all(|row| matches!(row[index].value, Value::Blank))
            }),
        }
    }

    fn fill_target_resolves(&self, target: &FillTarget) -> bool {
        let Some(sheet) = self.current_sheet.as_ref() else {
            return false;
        };
        match target {
            FillTarget::Range(range) => range_cells(sheet, *range).is_some(),
            FillTarget::TableColumn { table, header } => sheet.items.iter().any(|item| {
                matches!(item, SheetItem::Table(candidate) if &candidate.id == table
                    && candidate.block.cells.len() > 1
                    && candidate.block.cells.first().is_some_and(|row| row.iter().any(|cell| matches!(&cell.value, Value::Text(text) if text == header))))
            }),
        }
    }

    fn lower_apply(&mut self, directive: &Directive) {
        let raw = self.slice(directive.arguments);
        let Some((target_raw, styles_raw)) = split_target_and_rest(raw) else {
            self.invalid(
                directive.arguments,
                "@apply requires a target and at least one style",
            );
            return;
        };
        let target_end = directive.arguments.start + target_raw.len();
        let style_start = directive.arguments.end - styles_raw.len();
        let Ok(tokens) = lex_tokens(self.source, Span::new(style_start, directive.arguments.end))
        else {
            self.invalid(directive.arguments, "malformed @apply arguments");
            return;
        };
        let Some(target) = parse_apply_target(target_raw) else {
            self.diagnostics.push(error(
                "MS2102",
                "invalid apply target",
                Span::new(directive.arguments.start, target_end),
            ));
            return;
        };
        let mut styles = Vec::new();
        for token in &tokens {
            if token.quoted {
                self.diagnostics.push(error(
                    "MS1201",
                    "style identifier must not be a JSON string",
                    token.span,
                ));
                continue;
            }
            let Ok(style) = StyleId::parse(&token.text) else {
                self.diagnostics
                    .push(error("MS1201", "invalid style identifier", token.span));
                continue;
            };
            if !self.style_ids.contains_key(style.as_str()) {
                self.diagnostics
                    .push(error("MS2102", "unresolved style identifier", token.span));
            }
            styles.push(style);
        }
        self.push_sheet_item(
            SheetItem::Apply(Apply {
                target,
                styles,
                origin: Some(origin(directive.line.span)),
            }),
            directive.line.content,
        );
    }

    fn validate_apply_targets(&mut self) {
        let mut tables = HashMap::new();
        for sheet in &self.workbook.sheets {
            for item in &sheet.items {
                let SheetItem::Table(table) = item else {
                    continue;
                };
                let headers = table
                    .block
                    .cells
                    .first()
                    .into_iter()
                    .flatten()
                    .filter_map(|cell| match &cell.value {
                        Value::Text(header) => Some(header.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                tables.insert(table.id.to_string(), (sheet.id.clone(), headers));
            }
        }

        for sheet in &self.workbook.sheets {
            for item in &sheet.items {
                let SheetItem::Apply(apply) = item else {
                    continue;
                };
                let ApplyTarget::Table { table, region } = &apply.target else {
                    continue;
                };
                let resolved = tables.get(table.as_str()).is_some_and(|(owner, headers)| {
                    owner == &sheet.id
                        && match region {
                            TableRegion::Headers | TableRegion::Data => true,
                            TableRegion::Column { header } => headers.contains(header),
                        }
                });
                if !resolved {
                    self.diagnostics.push(error(
                        "MS2102",
                        "table application target must resolve in the current sheet",
                        span_from_origin(apply.origin, Span::new(0, 0)),
                    ));
                }
            }
        }
    }

    fn lower_column(&mut self, directive: &Directive) {
        let Some(tokens) = self.exact_tokens(directive.arguments, 2) else {
            return;
        };
        if tokens[0].quoted {
            self.diagnostics.push(error(
                "MS1202",
                "column range must not be a JSON string",
                tokens[0].span,
            ));
            return;
        }
        let Some(columns) = parse_column_range(&tokens[0].text) else {
            self.diagnostics
                .push(error("MS1202", "invalid column range", tokens[0].span));
            return;
        };
        if tokens[1].quoted {
            self.diagnostics.push(error(
                "MS2201",
                "column width must not be a JSON string",
                tokens[1].span,
            ));
            return;
        }
        let Some(width) = tokens[1]
            .text
            .strip_prefix("width=")
            .and_then(parse_json_number)
            .filter(|number| *number > 0.0)
        else {
            self.diagnostics.push(error(
                "MS2201",
                "column width must be a positive finite number",
                tokens[1].span,
            ));
            return;
        };
        self.push_sheet_item(
            SheetItem::ColumnGeometry(ColumnGeometry {
                columns,
                width,
                origin: Some(origin(directive.line.span)),
            }),
            directive.line.content,
        );
    }

    fn lower_row(&mut self, directive: &Directive) {
        let Some(tokens) = self.exact_tokens(directive.arguments, 2) else {
            return;
        };
        if tokens[0].quoted {
            self.diagnostics.push(error(
                "MS1202",
                "row range must not be a JSON string",
                tokens[0].span,
            ));
            return;
        }
        let Some(rows) = parse_row_range(&tokens[0].text) else {
            self.diagnostics
                .push(error("MS1202", "invalid row range", tokens[0].span));
            return;
        };
        if tokens[1].quoted {
            self.diagnostics.push(error(
                "MS2201",
                "row height must not be a JSON string",
                tokens[1].span,
            ));
            return;
        }
        let Some(height) = tokens[1]
            .text
            .strip_prefix("height=")
            .and_then(parse_json_number)
            .filter(|number| *number > 0.0)
        else {
            self.diagnostics.push(error(
                "MS2201",
                "row height must be a positive finite number",
                tokens[1].span,
            ));
            return;
        };
        self.push_sheet_item(
            SheetItem::RowGeometry(RowGeometry {
                rows,
                height,
                origin: Some(origin(directive.line.span)),
            }),
            directive.line.content,
        );
    }

    fn exact_tokens(&mut self, span: Span, count: usize) -> Option<Vec<Token>> {
        match lex_tokens(self.source, span) {
            Ok(tokens) if tokens.len() == count => Some(tokens),
            Ok(_) => {
                self.invalid(span, format!("expected exactly {count} argument(s)"));
                None
            }
            Err(message) => {
                self.invalid(span, message);
                None
            }
        }
    }

    fn first_token_and_rest(&mut self, span: Span) -> Option<(Token, Span)> {
        let Ok(tokens) = lex_tokens(self.source, span) else {
            self.invalid(span, "malformed directive arguments");
            return None;
        };
        let Some(first) = tokens.first().cloned() else {
            self.invalid(span, "missing directive argument");
            return None;
        };
        let mut rest_start = first.span.end;
        while rest_start < span.end && self.source.as_bytes()[rest_start] == b' ' {
            rest_start += 1;
        }
        Some((first, Span::new(rest_start, span.end)))
    }

    fn properties(&mut self, span: Span) -> Option<Vec<Property>> {
        let tokens = match lex_tokens(self.source, span) {
            Ok(tokens) => tokens,
            Err(message) => {
                self.invalid(span, message);
                return None;
            }
        };
        let mut properties = Vec::new();
        for token in tokens {
            let Some((key, raw_value)) = token.raw.split_once('=') else {
                self.invalid(token.span, "expected key=value property");
                return None;
            };
            if key.is_empty() || raw_value.is_empty() {
                self.invalid(token.span, "property key and value cannot be empty");
                return None;
            }
            let value = if raw_value.starts_with('"') {
                parse_json_string(raw_value).ok().map(PropertyValue::String)
            } else if raw_value == "true" {
                Some(PropertyValue::Boolean(true))
            } else if raw_value == "false" {
                Some(PropertyValue::Boolean(false))
            } else if let Some(number) = parse_json_number(raw_value) {
                Some(PropertyValue::Number(number))
            } else if is_identifier(raw_value) {
                Some(PropertyValue::Bare(raw_value.to_owned()))
            } else {
                None
            };
            let Some(value) = value else {
                self.invalid(token.span, "invalid property value");
                return None;
            };
            properties.push(Property {
                key: key.to_owned(),
                value,
                span: token.span,
            });
        }
        Some(properties)
    }

    fn invalid(&mut self, span: Span, message: impl Into<String>) {
        self.diagnostics.push(error("MS1101", message, span));
    }

    fn duplicate(&mut self, span: Span, first: Span, message: impl Into<String>) {
        self.duplicate_with_code("MS1301", span, first, message);
    }

    fn duplicate_with_code(
        &mut self,
        code: &'static str,
        span: Span,
        first: Span,
        message: impl Into<String>,
    ) {
        let mut diagnostic = error(code, message, span);
        diagnostic.related.push(marksheet_model::RelatedDiagnostic {
            message: "first declared here".to_owned(),
            span: marksheet_model::LabeledSpan {
                span: origin(first).span,
                label: None,
            },
        });
        self.diagnostics.push(diagnostic);
    }

    fn slice(&self, span: Span) -> &str {
        &self.source[span.range()]
    }
}

#[derive(Clone, Debug)]
struct Token {
    text: String,
    raw: String,
    span: Span,
    quoted: bool,
}

fn lex_tokens(source: &str, span: Span) -> Result<Vec<Token>, &'static str> {
    let mut tokens = Vec::new();
    for raw in split_tokens(&source[span.range()])? {
        let quoted = raw.text.starts_with('"');
        let text = if quoted {
            parse_json_string(raw.text).map_err(|_| "invalid JSON string")?
        } else {
            raw.text.to_owned()
        };
        tokens.push(Token {
            text,
            raw: raw.text.to_owned(),
            span: Span::new(span.start + raw.start, span.start + raw.end()),
            quoted,
        });
    }
    Ok(tokens)
}

fn parse_json_string(value: &str) -> Result<String, serde_json::Error> {
    if value.as_bytes().last().is_some_and(u8::is_ascii_whitespace) {
        return serde_json::from_str("\"unterminated");
    }
    serde_json::from_str(value)
}

#[derive(Clone, Debug)]
struct Property {
    key: String,
    value: PropertyValue,
    span: Span,
}
#[derive(Clone, Debug)]
enum PropertyValue {
    String(String),
    Boolean(bool),
    Number(f64),
    Bare(String),
}
impl Property {
    fn string_value(&self) -> Option<String> {
        match &self.value {
            PropertyValue::String(value) => Some(value.clone()),
            _ => None,
        }
    }
}

fn is_identifier(value: &str) -> bool {
    value.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && value.as_bytes()[1..]
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_')
}

fn parse_json_number(value: &str) -> Option<f64> {
    if value.bytes().any(|byte| byte.is_ascii_whitespace()) {
        return None;
    }
    serde_json::from_str::<serde_json::Number>(value)
        .ok()?
        .as_f64()
        .filter(|number| number.is_finite())
}

/// Returns whether a target contains whitespace in the outer grammar rather
/// than inside a structured-reference header. Outer separators are literal
/// U+0020; tabs and other whitespace remain data only inside the brackets.
fn has_outer_target_whitespace(value: &str) -> bool {
    let mut in_brackets = false;
    let mut characters = value.char_indices().peekable();
    while let Some((index, character)) = characters.next() {
        if in_brackets {
            if character == ']' {
                if value[index + character.len_utf8()..].starts_with(']') {
                    characters.next();
                } else {
                    in_brackets = false;
                }
            }
            continue;
        }
        if character == '[' {
            in_brackets = true;
        } else if character.is_whitespace() {
            return true;
        }
    }
    false
}

fn parse_bracket_target(value: &str) -> Option<(&str, String)> {
    let (id, tail) = value.split_once('[')?;
    let encoded_header = tail.strip_suffix(']')?;
    if id.is_empty() || encoded_header.is_empty() {
        return None;
    }

    let mut characters = encoded_header.chars().peekable();
    let mut header = String::with_capacity(encoded_header.len());
    while let Some(character) = characters.next() {
        if character != ']' {
            header.push(character);
            continue;
        }
        characters.next_if_eq(&']')?;
        header.push(']');
    }
    Some((id, header))
}

fn parse_fill_target(value: &str) -> Option<FillTarget> {
    if let Ok(range) = Range::parse(value) {
        return Some(FillTarget::Range(range));
    }
    let (table, header) = parse_bracket_target(value)?;
    Some(FillTarget::TableColumn {
        table: TableId::parse(table).ok()?,
        header,
    })
}

fn parse_apply_target(value: &str) -> Option<ApplyTarget> {
    if let Ok(range) = Range::parse(value) {
        return Some(ApplyTarget::Range(range));
    }
    let (table, region) = parse_bracket_target(value)?;
    let table = TableId::parse(table).ok()?;
    let region = match region.as_str() {
        "#Headers" => TableRegion::Headers,
        "#Data" => TableRegion::Data,
        header => TableRegion::Column {
            header: header.to_owned(),
        },
    };
    Some(ApplyTarget::Table { table, region })
}

fn range_cells(sheet: &Sheet, target: Range) -> Option<Vec<&Cell>> {
    for item in &sheet.items {
        let block = match item {
            SheetItem::Block(block) => block,
            SheetItem::Table(table) => &table.block,
            _ => continue,
        };
        let footprint = block.footprint().ok()?.range().ok()?;
        if !footprint.contains(target.start) || !footprint.contains(target.end) {
            continue;
        }
        let mut result = Vec::new();
        for row in target.start.row..=target.end.row {
            for column in target.start.column..=target.end.column {
                let row_index = usize::try_from(row - block.anchor.row).ok()?;
                let column_index = usize::try_from(column - block.anchor.column).ok()?;
                result.push(&block.cells[row_index][column_index]);
            }
        }
        return Some(result);
    }
    None
}

fn parse_column_number(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return None;
    }
    Coordinate::parse(&format!("{value}1"))
        .ok()
        .map(|coordinate| coordinate.column)
}
fn parse_column_range(value: &str) -> Option<ColumnRange> {
    let (first, second) = value.split_once(':').unwrap_or((value, value));
    ColumnRange::new(parse_column_number(first)?, parse_column_number(second)?).ok()
}
fn parse_row_range(value: &str) -> Option<RowRange> {
    let (first, second) = value.split_once(':').unwrap_or((value, value));
    RowRange::new(parse_row_number(first)?, parse_row_number(second)?).ok()
}
fn parse_row_number(value: &str) -> Option<u64> {
    if value.is_empty()
        || !value.bytes().all(|byte| byte.is_ascii_digit())
        || (value.len() > 1 && value.starts_with('0'))
    {
        return None;
    }
    value.parse().ok()
}

fn assign_bool(property: &Property, target: &mut Option<bool>) -> bool {
    if let PropertyValue::Boolean(value) = property.value {
        *target = Some(value);
        true
    } else {
        false
    }
}
fn assign_color(property: &Property, target: &mut Option<Color>) -> bool {
    let PropertyValue::String(value) = &property.value else {
        return false;
    };
    match Color::parse(value) {
        Ok(value) => {
            *target = Some(value);
            true
        }
        Err(_) => false,
    }
}
fn assign_positive_number(property: &Property, target: &mut Option<f64>) -> bool {
    let PropertyValue::Number(value) = property.value else {
        return false;
    };
    if value.is_finite() && value > 0.0 {
        *target = Some(value);
        true
    } else {
        false
    }
}
fn assign_align(property: &Property, target: &mut Option<HorizontalAlignment>) -> bool {
    let PropertyValue::Bare(value) = &property.value else {
        return false;
    };
    let parsed = match value.as_str() {
        "left" => HorizontalAlignment::Left,
        "center" => HorizontalAlignment::Center,
        "right" => HorizontalAlignment::Right,
        "general" => HorizontalAlignment::General,
        _ => return false,
    };
    *target = Some(parsed);
    true
}
fn assign_valign(property: &Property, target: &mut Option<VerticalAlignment>) -> bool {
    let PropertyValue::Bare(value) = &property.value else {
        return false;
    };
    let parsed = match value.as_str() {
        "top" => VerticalAlignment::Top,
        "middle" => VerticalAlignment::Middle,
        "bottom" => VerticalAlignment::Bottom,
        _ => return false,
    };
    *target = Some(parsed);
    true
}
fn assign_number_format(property: &Property, target: &mut Option<NumberFormat>) -> bool {
    let PropertyValue::Bare(value) = &property.value else {
        return false;
    };
    let parsed = match value.as_str() {
        "general" => NumberFormat::General,
        "integer" => NumberFormat::Integer,
        "decimal" => NumberFormat::Decimal,
        "percent" => NumberFormat::Percent,
        "currency" => NumberFormat::Currency,
        "date" => NumberFormat::Date,
        "datetime" => NumberFormat::DateTime,
        _ => return false,
    };
    *target = Some(parsed);
    true
}
fn assign_decimals(property: &Property, target: &mut Option<u8>) -> bool {
    let PropertyValue::Number(value) = property.value else {
        return false;
    };
    value.fract() == 0.0
        && (0.0..=15.0).contains(&value)
        && format!("{value:.0}").parse::<u8>().is_ok_and(|parsed| {
            *target = Some(parsed);
            true
        })
}
fn assign_currency(property: &Property, target: &mut Option<String>) -> bool {
    let PropertyValue::String(value) = &property.value else {
        return false;
    };
    if is_iso_4217_currency_code(value) {
        *target = Some(value.clone());
        true
    } else {
        false
    }
}

fn origin(span: Span) -> Origin {
    Origin {
        span: marksheet_model::ByteSpan {
            start: span.start as u64,
            end: span.end as u64,
        },
    }
}

fn span_from_origin(value: Option<Origin>, fallback: Span) -> Span {
    value
        .and_then(|origin| {
            Some(Span::new(
                usize::try_from(origin.span.start).ok()?,
                usize::try_from(origin.span.end).ok()?,
            ))
        })
        .unwrap_or(fallback)
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    fn range(column_start: u64, row_start: u64, column_end: u64, row_end: u64) -> Range {
        Range {
            start: Coordinate::new(column_start, row_start).unwrap(),
            end: Coordinate::new(column_end, row_end).unwrap(),
        }
    }

    fn next_random(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *state
    }

    #[test]
    fn header_like_comments_after_the_first_line_are_not_version_headers() {
        let document = crate::parse(
            b"#!marksheet 0.1\n#!marksheet note\n#!marksheet 0.1\n@sheet main \"Main\"\n",
        );

        assert!(!document.has_errors(), "{:?}", document.diagnostics);
        assert_eq!(document.workbook.unwrap().sheets[0].id.as_str(), "main");
    }

    #[test]
    fn footprint_index_matches_source_order_linear_oracle() {
        let mut index = FootprintReservations::default();
        let mut oracle = Vec::new();
        let mut state = 0x6d61_726b_7368_6565;

        for attempt in 0..10_000 {
            let column = next_random(&mut state) % 512 + 1;
            let row = next_random(&mut state) % 512 + 1;
            let width = next_random(&mut state) % 12 + 1;
            let height = next_random(&mut state) % 12 + 1;
            let candidate = range(column, row, column + width - 1, row + height - 1);
            let expected = oracle
                .iter()
                .find_map(|(existing, span)| candidate.overlaps(*existing).then_some(*span));

            assert_eq!(index.first_overlap(candidate), expected);
            if expected.is_none() {
                let span = Span::new(attempt * 2, attempt * 2 + 1);
                oracle.push((candidate, span));
                index.insert(candidate, span);
            }
        }
    }

    #[test]
    fn footprint_index_preserves_source_order_across_orientations() {
        let mut index = FootprintReservations::default();
        let first = Span::new(10, 20);
        let second = Span::new(30, 40);
        index.insert(range(100, 1, 100, 100), first);
        index.insert(range(1, 50, 50, 50), second);

        assert_eq!(index.first_overlap(range(1, 50, 100, 50)), Some(first));
        assert_eq!(index.first_overlap(range(51, 50, 99, 50)), None);
    }

    #[test]
    fn footprint_index_handles_inclusive_edges_and_u64_boundaries() {
        let mut index = FootprintReservations::default();
        let first = Span::new(1, 2);
        index.insert(range(1, 1, 10, 10), first);
        assert_eq!(index.first_overlap(range(10, 10, 20, 20)), Some(first));
        assert_eq!(index.first_overlap(range(11, 1, 20, 10)), None);
        assert_eq!(index.first_overlap(range(1, 11, 10, 20)), None);

        let mut distant = FootprintReservations::default();
        let final_span = Span::new(3, 4);
        distant.insert(
            range(u64::MAX - 10, u64::MAX, u64::MAX, u64::MAX),
            final_span,
        );
        assert_eq!(
            distant.first_overlap(range(u64::MAX, u64::MAX, u64::MAX, u64::MAX)),
            Some(final_span)
        );
        assert_eq!(
            distant.first_overlap(range(u64::MAX - 11, u64::MAX, u64::MAX - 11, u64::MAX,)),
            None
        );
    }

    #[test]
    fn wide_rejected_query_returns_earliest_of_many_reservations() {
        let mut index = FootprintReservations::default();
        for position in 0..100_000_usize {
            let column = u64::try_from(position).unwrap() * 2 + 1;
            index.insert(
                range(column, 1, column, 1),
                Span::new(position, position + 1),
            );
        }

        assert_eq!(index.len(), 100_000);
        assert_eq!(
            index.first_overlap(range(1, 1, 199_999, 1)),
            Some(Span::new(0, 1))
        );
    }

    #[test]
    fn lowering_reports_the_earliest_source_order_overlap() {
        let source = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@block A1 csv\nfirst\n@end\n@block C1 csv\nsecond\n@end\n@block A1 csv\na,b,c\n@end\n";
        let document = crate::parse(source);

        let overlap = document
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code.as_str() == "MS1302")
            .unwrap();
        assert_eq!(overlap.related.len(), 1);
        let first = source
            .windows(b"@block A1 csv".len())
            .position(|window| window == b"@block A1 csv")
            .unwrap();
        let current = source
            .windows(b"@block A1 csv".len())
            .rposition(|window| window == b"@block A1 csv")
            .unwrap();
        assert_eq!(
            usize::try_from(overlap.primary.span.start).unwrap(),
            current
        );
        assert_eq!(
            usize::try_from(overlap.related[0].span.span.start).unwrap(),
            first
        );
        assert_eq!(overlap.related[0].message, "first declared here");
    }

    #[test]
    fn duplicate_styles_keep_the_first_declaration_span() {
        let source = b"#!marksheet 0.1\n@style accent bold=true\n@style accent italic=true\n@style accent wrap=true\n@sheet s \"Sheet\"\n";
        let document = crate::parse(source);
        let duplicates = document
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.message == "duplicate style identifier")
            .collect::<Vec<_>>();
        assert_eq!(duplicates.len(), 2, "{:?}", document.diagnostics);
        let first = source
            .windows(b"@style accent".len())
            .position(|window| window == b"@style accent")
            .unwrap()
            + b"@style ".len();
        for duplicate in duplicates {
            assert_eq!(duplicate.related.len(), 1);
            assert_eq!(
                usize::try_from(duplicate.related[0].span.span.start).unwrap(),
                first
            );
            assert_eq!(duplicate.related[0].message, "first declared here");
        }
    }

    #[test]
    fn duplicate_table_name_namespace_entries_keep_the_first_span() {
        let source = b"#!marksheet 0.1\n@name shared = s!A1\n@name shared = s!A2\n@sheet s \"Sheet\"\n@table shared A1 csv\nHeader\n@end\n";
        let document = crate::parse(source);
        let duplicates = document
            .diagnostics
            .iter()
            .filter(|diagnostic| {
                diagnostic.message == "name conflicts with an existing table or name"
                    || diagnostic.message == "table conflicts with an existing table or name"
            })
            .collect::<Vec<_>>();
        assert_eq!(duplicates.len(), 2, "{:?}", document.diagnostics);
        let first = source
            .windows(b"@name shared".len())
            .position(|window| window == b"@name shared")
            .unwrap()
            + b"@name ".len();
        for duplicate in duplicates {
            assert_eq!(duplicate.related.len(), 1);
            assert_eq!(
                usize::try_from(duplicate.related[0].span.span.start).unwrap(),
                first
            );
            assert_eq!(duplicate.related[0].message, "first declared here");
        }
    }

    #[test]
    fn duplicate_books_keep_the_first_declaration_span() {
        let source = b"#!marksheet 0.1\n@book locale=\"en-US\"\n@book timezone=\"UTC\"\n@book formula-profile=\"portable-a1@1\"\n@sheet s \"Sheet\"\n";
        let document = crate::parse(source);
        let duplicates = document
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.message == "duplicate @book directive")
            .collect::<Vec<_>>();
        assert_eq!(duplicates.len(), 2, "{:?}", document.diagnostics);
        let first = source
            .windows(b"@book".len())
            .position(|window| window == b"@book")
            .unwrap();
        for duplicate in duplicates {
            assert_eq!(duplicate.related.len(), 1);
            assert_eq!(
                usize::try_from(duplicate.related[0].span.span.start).unwrap(),
                first
            );
            assert_eq!(duplicate.related[0].message, "first declared here");
        }
    }

    #[test]
    fn rejected_table_still_reserves_before_identifier_validation() {
        let source = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@table \"bad\" A1 csv\nHeader\n@end\n@block A1 csv\noverlap\n@end\n";
        let document = crate::parse(source);

        assert_eq!(
            document
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code.as_str())
                .collect::<Vec<_>>(),
            ["MS1201", "MS1302"]
        );
        let table_start = source
            .windows(b"@table".len())
            .position(|window| window == b"@table")
            .unwrap();
        assert_eq!(
            usize::try_from(document.diagnostics[1].related[0].span.span.start).unwrap(),
            table_start
        );
    }

    #[test]
    fn table_reservation_includes_header_and_body_cells() {
        let source = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@table values B2 csv\nFirst,Second\n1,2\n@end\n@block C3 csv\noverlap\n@end\n";
        let document = crate::parse(source);

        assert_eq!(
            document
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code.as_str())
                .collect::<Vec<_>>(),
            ["MS1302"]
        );
        let table_start = source
            .windows(b"@table".len())
            .position(|window| window == b"@table")
            .unwrap();
        assert_eq!(
            usize::try_from(document.diagnostics[0].related[0].span.span.start).unwrap(),
            table_start
        );
    }

    #[test]
    fn reservation_index_resets_at_sheet_boundaries() {
        let source = b"#!marksheet 0.1\n@sheet first \"First\"\n@block A1 csv\none\n@end\n@sheet second \"Second\"\n@block A1 csv\ntwo\n@end\n";
        let document = crate::parse(source);

        assert!(!document.has_errors(), "{:?}", document.diagnostics);
        assert_eq!(document.workbook.unwrap().sheets.len(), 2);
    }

    #[test]
    #[ignore = "corpus-scale reservation regression"]
    fn parses_one_hundred_thousand_reservations_with_explicit_limit() {
        let mut source = String::from("#!marksheet 0.1\n@sheet s \"Large\"\n");
        for column in 1..=100_000 {
            let coordinate = Coordinate::new(column, 1).unwrap();
            writeln!(source, "@block {coordinate} csv\nx\n@end").unwrap();
        }
        let document = crate::parse_with_options_and_limits(
            source.as_bytes(),
            &ParseOptions::default(),
            &SyntaxLimits {
                max_reservations_per_sheet: Some(100_000),
                ..SyntaxLimits::unbounded()
            },
        );

        assert!(!document.has_errors(), "{:?}", document.diagnostics);
        assert_eq!(document.workbook.unwrap().sheets[0].items.len(), 100_000);
    }
}
