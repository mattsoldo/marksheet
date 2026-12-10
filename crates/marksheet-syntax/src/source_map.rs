//! Deterministic, syntax-owned source locations for lossless editing.
//!
//! The map is intentionally derived from the CST rather than the lowered
//! workbook.  That keeps useful locations available when semantic validation
//! fails. Sheet, table, and cell keyed lookups only return declarations from
//! semantically admitted sheet scopes, so a missing location is meaningful:
//! callers must not manufacture a replacement span for a malformed or
//! recovered construct.

use std::collections::{BTreeMap, BTreeSet};

use marksheet_model::{BlockEncoding, ByteSpan, Coordinate, NameId, SheetId, StyleId, TableId};

use crate::cst::{
    AlignedGrid, BareCsv, Cst, CsvBlock, CsvKind, Directive, ExtensionBlock, Line, MarkdownTable,
    Node, Span,
};
use crate::tokens::split_tokens;
use crate::{BARE_CSV_BLOCK_ANCHOR, BARE_CSV_SHEET_ID};

/// A directive's exact outer-language source spelling.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DirectiveLocation {
    /// The complete physical line, including its newline when present.
    pub line: ByteSpan,
    /// The directive name without its leading `@`.
    pub name: ByteSpan,
    /// The arguments after the directive name and separator spaces.
    pub arguments: ByteSpan,
}

/// Exact source spans for the grid cell that authored a workbook cell.
///
/// This covers CSV fields in explicit and bare CSV source, plus the semantic
/// header and body cells of markerless aligned-grid and Markdown-table source.
/// Markdown's delimiter row is table metadata and therefore has no cell
/// location.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CellLocation {
    /// Field spelling, including CSV quotes when present, or the trimmed token
    /// of an aligned-grid or Markdown-table cell.
    pub field: ByteSpan,
    /// Semantic token spelling. This is equal to [`Self::field`] for CSV and
    /// excludes nonsemantic edge padding for aligned-grid and Markdown cells.
    pub token: ByteSpan,
    /// Complete authored cell segment. This equals [`Self::field`] for CSV
    /// and includes edge padding for aligned-grid and Markdown cells.
    pub segment: ByteSpan,
    /// Nonsemantic ASCII space/tab padding before [`Self::token`].
    pub leading_padding: ByteSpan,
    /// Nonsemantic ASCII space/tab padding after [`Self::token`].
    pub trailing_padding: ByteSpan,
    /// Record spelling, excluding its record-ending newline.
    pub record: ByteSpan,
    /// The enclosing `@block` or `@table` construct, or the complete implicit
    /// bare-CSV, aligned-grid, or Markdown-table payload.
    pub container: ByteSpan,
    /// The delimiter encoding that owns this field.
    pub encoding: BlockEncoding,
}

/// A source location for one `@block` or `@table`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CsvBlockLocation {
    /// Whether this construct is an unnamed block or a named table.
    pub kind: CsvKind,
    /// The block's field delimiter encoding.
    pub encoding: BlockEncoding,
    /// The directive line.
    pub directive: DirectiveLocation,
    /// Table identifier token for `@table`; absent for `@block` or malformed
    /// argument lists.
    pub table_id: Option<ByteSpan>,
    /// Anchor token, when the directive has enough lexically valid arguments.
    pub anchor: Option<ByteSpan>,
    /// Exact CSV body, excluding the `@end` line.
    pub body: ByteSpan,
    /// The complete `@end` line when it was found.
    pub terminator: Option<ByteSpan>,
    /// A safe append point for a new CSV record.  It is absent if recovery did
    /// not find an `@end` terminator.
    pub insertion: Option<ByteSpan>,
    /// The complete CSV construct.
    pub span: ByteSpan,
}

/// Exact source location for a bare CSV payload.
///
/// This deliberately has no directive or sheet fields: bare CSV did not
/// author either construct.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BareCsvLocation {
    /// The complete bare CSV payload.
    pub payload: ByteSpan,
}

/// Exact source location for a markerless aligned-grid payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AlignedGridLocation {
    /// The complete aligned-grid payload.
    pub payload: ByteSpan,
}

/// Exact source location for a markerless Markdown-table payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MarkdownTableLocation {
    /// The complete Markdown-table payload.
    pub payload: ByteSpan,
    /// The nonsemantic header delimiter row.
    pub delimiter: Option<ByteSpan>,
}

/// Source spans for an `@sheet` declaration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SheetLocation {
    /// The directive line.
    pub directive: DirectiveLocation,
    /// Stable sheet identifier token, if present.
    pub id: Option<ByteSpan>,
    /// JSON label token, if present.
    pub label: Option<ByteSpan>,
    /// A safe point at which another sheet-scoped item may be inserted.
    pub insertion: Option<ByteSpan>,
}

/// Source spans for an `@name` declaration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NameLocation {
    /// The directive line.
    pub directive: DirectiveLocation,
    /// Name identifier token, if the required separator was found.
    pub id: Option<ByteSpan>,
    /// Named target source, excluding the required ` = ` separator.
    pub target: Option<ByteSpan>,
}

/// Source spans for an `@style` declaration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StyleLocation {
    /// The directive line.
    pub directive: DirectiveLocation,
    /// Style identifier token, if present.
    pub id: Option<ByteSpan>,
}

/// Source spans for an `@fill` declaration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FillLocation {
    /// The directive line.
    pub directive: DirectiveLocation,
    /// Target source, excluding the separator before the formula.
    pub target: Option<ByteSpan>,
    /// Formula source, including its leading `=`.
    pub formula: Option<ByteSpan>,
}

/// Source spans for an `@apply` declaration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApplyLocation {
    /// The directive line.
    pub directive: DirectiveLocation,
    /// Target source, excluding the following separator.
    pub target: Option<ByteSpan>,
    /// Individual style identifier tokens, in authored order.
    pub styles: Vec<ByteSpan>,
}

/// Exact source locations for an opaque `@extension` instance.
///
/// The payload is only located, never decoded or interpreted by this map.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExtensionLocation {
    /// The opening `@extension` directive line.
    pub directive: DirectiveLocation,
    /// Opaque payload bytes between the opening directive and `@end` (or EOF
    /// during recovery).
    pub payload: ByteSpan,
    /// The complete `@end` line when the scanner found one.
    pub terminator: Option<ByteSpan>,
    /// The complete extension construct.
    pub span: ByteSpan,
}

/// The concrete kind of non-semantic source trivia.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TriviaKind {
    /// A line whose content starts with `#`.
    Comment,
    /// An empty physical line.
    Blank,
}

/// Exact source location for a comment or blank physical line.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TriviaLocation {
    /// Whether this location is a comment or blank line.
    pub kind: TriviaKind,
    /// The complete physical line, including its original line ending.
    pub line: ByteSpan,
    /// The line content, excluding its original line ending.
    pub content: ByteSpan,
    /// The original CRLF, LF, bare CR, or empty EOF newline span.
    pub newline: ByteSpan,
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct CellKey {
    sheet: SheetId,
    coordinate: Coordinate,
}

/// Source locations derived directly from a parsed CST.
///
/// Recovered or invalid documents may have only a partial map. In particular,
/// sheet, table, and cell keyed lookups exclude a rejected `@sheet` declaration
/// and its section, while the ordered location collections still expose every
/// syntactically recognized occurrence for diagnostics and repair tooling. For
/// markerless tables, [`Self::aligned_grid`] and
/// [`Self::markdown_table`] identify the implicit payload while
/// [`Self::cell`] exposes authored header and body cells.
#[derive(Clone, Debug, Default)]
pub struct SourceMap {
    directives: Vec<DirectiveLocation>,
    csv_blocks: Vec<CsvBlockLocation>,
    bare_csv: Option<BareCsvLocation>,
    aligned_grid: Option<AlignedGridLocation>,
    markdown_table: Option<MarkdownTableLocation>,
    sheets: Vec<SheetLocation>,
    names: Vec<NameLocation>,
    styles: Vec<StyleLocation>,
    fills: Vec<FillLocation>,
    applies: Vec<ApplyLocation>,
    extensions: Vec<ExtensionLocation>,
    trivia: Vec<TriviaLocation>,
    cells: BTreeMap<CellKey, CellLocation>,
    sheets_by_id: BTreeMap<SheetId, SheetLocation>,
    names_by_id: BTreeMap<NameId, NameLocation>,
    styles_by_id: BTreeMap<StyleId, StyleLocation>,
    tables_by_id: BTreeMap<TableId, CsvBlockLocation>,
    top_level_insertion: Option<ByteSpan>,
}

impl SourceMap {
    /// Builds a map from the lossless CST.  This never requires a successfully
    /// lowered workbook and accepts source containing unrelated invalid UTF-8.
    #[must_use]
    pub fn from_cst(source: &[u8], cst: &Cst) -> Self {
        let mut builder = Builder::new(source, cst);
        builder.build();
        builder.map
    }

    /// Every recognized directive in source order, including CSV and extension
    /// directives.
    #[must_use]
    pub fn directives(&self) -> &[DirectiveLocation] {
        &self.directives
    }

    /// Every recognized CSV block or table in source order.
    #[must_use]
    pub fn csv_blocks(&self) -> &[CsvBlockLocation] {
        &self.csv_blocks
    }

    /// The exact bare CSV payload, when the CST selected the bare profile.
    #[must_use]
    pub const fn bare_csv(&self) -> Option<BareCsvLocation> {
        self.bare_csv
    }

    /// The exact aligned-grid payload, when the CST selected that profile.
    #[must_use]
    pub const fn aligned_grid(&self) -> Option<AlignedGridLocation> {
        self.aligned_grid
    }

    /// The exact Markdown-table payload, when that profile was selected.
    #[must_use]
    pub const fn markdown_table(&self) -> Option<MarkdownTableLocation> {
        self.markdown_table
    }

    /// Every recognized sheet declaration in source order.
    #[must_use]
    pub fn sheets(&self) -> &[SheetLocation] {
        &self.sheets
    }

    /// Every recognized named-range declaration in source order.
    #[must_use]
    pub fn names(&self) -> &[NameLocation] {
        &self.names
    }

    /// Every recognized style declaration in source order.
    #[must_use]
    pub fn styles(&self) -> &[StyleLocation] {
        &self.styles
    }

    /// Every recognized fill declaration in source order.
    #[must_use]
    pub fn fills(&self) -> &[FillLocation] {
        &self.fills
    }

    /// Every recognized style application in source order.
    #[must_use]
    pub fn applies(&self) -> &[ApplyLocation] {
        &self.applies
    }

    /// Every opaque extension instance in source order.
    #[must_use]
    pub fn extensions(&self) -> &[ExtensionLocation] {
        &self.extensions
    }

    /// Every comment and blank physical line in source order.
    #[must_use]
    pub fn trivia(&self) -> &[TriviaLocation] {
        &self.trivia
    }

    /// Looks up an unambiguous authored grid cell.
    #[must_use]
    pub fn cell(&self, sheet: &SheetId, coordinate: Coordinate) -> Option<CellLocation> {
        self.cells
            .get(&CellKey {
                sheet: sheet.clone(),
                coordinate,
            })
            .copied()
    }

    /// Looks up a semantically admitted sheet declaration by stable identifier.
    #[must_use]
    pub fn sheet(&self, id: &SheetId) -> Option<SheetLocation> {
        self.sheets_by_id.get(id).copied()
    }

    /// Looks up an unambiguous named-range declaration by identifier.
    #[must_use]
    pub fn name(&self, id: &NameId) -> Option<NameLocation> {
        self.names_by_id.get(id).copied()
    }

    /// Looks up an unambiguous style declaration by identifier.
    #[must_use]
    pub fn style(&self, id: &StyleId) -> Option<StyleLocation> {
        self.styles_by_id.get(id).copied()
    }

    /// Looks up an unambiguous table declaration in an admitted sheet scope by
    /// identifier.
    #[must_use]
    pub fn table(&self, id: &TableId) -> Option<&CsvBlockLocation> {
        self.tables_by_id.get(id)
    }

    /// Returns a safe top-level insertion point, if the current CST proves one.
    #[must_use]
    pub fn top_level_insertion(&self) -> Option<ByteSpan> {
        self.top_level_insertion
    }

    /// Returns a safe sheet-scoped insertion point for a semantically admitted
    /// sheet.
    #[must_use]
    pub fn sheet_insertion(&self, id: &SheetId) -> Option<ByteSpan> {
        self.sheet(id).and_then(|location| location.insertion)
    }
}

struct Builder<'a> {
    source: &'a [u8],
    cst: &'a Cst,
    map: SourceMap,
    current_sheet: Option<SheetId>,
    /// Declarations that established a keyed sheet scope.
    sheet_indexes: Vec<(SheetId, usize)>,
    ambiguous_cells: BTreeSet<CellKey>,
    ambiguous_names: BTreeSet<NameId>,
    ambiguous_styles: BTreeSet<StyleId>,
    ambiguous_tables: BTreeSet<TableId>,
}

impl<'a> Builder<'a> {
    fn new(source: &'a [u8], cst: &'a Cst) -> Self {
        Self {
            source,
            cst,
            map: SourceMap::default(),
            current_sheet: None,
            sheet_indexes: Vec::new(),
            ambiguous_cells: BTreeSet::new(),
            ambiguous_names: BTreeSet::new(),
            ambiguous_styles: BTreeSet::new(),
            ambiguous_tables: BTreeSet::new(),
        }
    }

    fn build(&mut self) {
        for (index, node) in self.cst.nodes.iter().enumerate() {
            match node {
                Node::Directive(directive) => self.visit_directive(index, directive),
                Node::CsvBlock(block) => self.visit_csv_block(block),
                Node::BareCsv(csv) => self.visit_bare_csv(csv),
                Node::AlignedGrid(grid) => self.visit_aligned_grid(grid),
                Node::MarkdownTable(table) => self.visit_markdown_table(table),
                Node::Extension(extension) => self.visit_extension(extension),
                Node::Comment(line) => self.visit_trivia(TriviaKind::Comment, *line),
                Node::Blank(line) => self.visit_trivia(TriviaKind::Blank, *line),
                Node::Header(_) | Node::Recovery(_) => {}
            }
        }
        self.finish_insertions();
    }

    fn visit_directive(&mut self, index: usize, directive: &Directive) {
        let location = directive_location(directive);
        self.map.directives.push(location);
        match self.text(directive.name) {
            Some("sheet") => self.visit_sheet(index, directive, location),
            Some("name") => self.visit_name(directive, location),
            Some("style") => self.visit_style(directive, location),
            Some("fill") => self.visit_fill(directive, location),
            Some("apply") => self.visit_apply(directive, location),
            _ => {}
        }
    }

    fn visit_sheet(
        &mut self,
        index: usize,
        directive: &Directive,
        directive_location: DirectiveLocation,
    ) {
        let tokens = token_spans(self.source, directive.arguments);
        let location = SheetLocation {
            directive: directive_location,
            id: tokens.first().copied(),
            label: tokens.get(1).copied(),
            insertion: None,
        };
        self.map.sheets.push(location);
        let sheet_index = self.map.sheets.len() - 1;

        // A recognized declaration ends the previous syntactic section even
        // when it cannot establish a semantic sheet scope.
        self.current_sheet = None;

        let Some(id) = self.admitted_sheet_id(directive.arguments) else {
            return;
        };
        if self.map.sheets_by_id.contains_key(&id) {
            return;
        }

        self.map.sheets_by_id.insert(id.clone(), location);
        self.current_sheet = Some(id.clone());
        self.sheet_indexes.push((id, sheet_index));
        // `index` records the syntactic boundary, not the semantic validity of
        // the declaration.  The next recognized @sheet is always a safe point
        // to insert a sheet-scoped directive before it.
        debug_assert_eq!(
            self.cst.nodes[index].span().start,
            directive.line.span.start
        );
    }

    fn visit_name(&mut self, directive: &Directive, directive_location: DirectiveLocation) {
        let (id, target) = self.name_parts(directive.arguments);
        let location = NameLocation {
            directive: directive_location,
            id,
            target,
        };
        self.map.names.push(location);
        let Some(id) = id
            .and_then(|span| self.text_byte_span(span))
            .and_then(|value| NameId::parse(value).ok())
        else {
            return;
        };
        insert_unambiguous(
            &mut self.map.names_by_id,
            &mut self.ambiguous_names,
            id,
            location,
        );
    }

    fn visit_style(&mut self, directive: &Directive, directive_location: DirectiveLocation) {
        let location = StyleLocation {
            directive: directive_location,
            id: token_spans(self.source, directive.arguments)
                .first()
                .copied(),
        };
        self.map.styles.push(location);
        let Some(id) = location
            .id
            .and_then(|span| self.text_byte_span(span))
            .and_then(|value| StyleId::parse(value).ok())
        else {
            return;
        };
        insert_unambiguous(
            &mut self.map.styles_by_id,
            &mut self.ambiguous_styles,
            id,
            location,
        );
    }

    fn visit_fill(&mut self, directive: &Directive, directive_location: DirectiveLocation) {
        let (target, formula) = self.target_and_rest(directive.arguments);
        self.map.fills.push(FillLocation {
            directive: directive_location,
            target,
            formula,
        });
    }

    fn visit_apply(&mut self, directive: &Directive, directive_location: DirectiveLocation) {
        let (target, rest) = self.target_and_rest(directive.arguments);
        let styles = rest.map_or_else(Vec::new, |span| {
            span_from_byte_span(span).map_or_else(Vec::new, |span| token_spans(self.source, span))
        });
        self.map.applies.push(ApplyLocation {
            directive: directive_location,
            target,
            styles,
        });
    }

    fn visit_csv_block(&mut self, block: &CsvBlock) {
        let directive = directive_location(&block.directive);
        self.map.directives.push(directive);
        let tokens = token_spans(self.source, block.directive.arguments);
        let (table_id, anchor) = match block.kind {
            CsvKind::Block => (None, tokens.first().copied()),
            CsvKind::Table => (tokens.first().copied(), tokens.get(1).copied()),
        };
        let location = CsvBlockLocation {
            kind: block.kind,
            encoding: block.encoding,
            directive,
            table_id,
            anchor,
            body: byte_span(block.body),
            terminator: block.terminator.map(|line| byte_span(line.span)),
            insertion: block
                .terminator
                .map(|line| ByteSpan::empty(line.span.start as u64)),
            span: byte_span(block.span),
        };
        self.map.csv_blocks.push(location.clone());

        let Some(sheet) = self.current_sheet.clone() else {
            return;
        };

        if let Some(table) = table_id
            .and_then(|span| self.text_byte_span(span))
            .and_then(|value| TableId::parse(value).ok())
        {
            insert_unambiguous(
                &mut self.map.tables_by_id,
                &mut self.ambiguous_tables,
                table,
                location,
            );
        }

        let Some(anchor) = anchor
            .and_then(|span| self.text_byte_span(span))
            .and_then(|value| Coordinate::parse(value).ok())
        else {
            return;
        };

        for (row_offset, record) in block.records.iter().enumerate() {
            let Some(row_offset) = u64::try_from(row_offset).ok() else {
                break;
            };
            for (column_offset, field) in record.fields.iter().enumerate() {
                let Some(column_offset) = u64::try_from(column_offset).ok() else {
                    break;
                };
                let Ok(coordinate) = anchor.offset(column_offset, row_offset) else {
                    continue;
                };
                insert_unambiguous(
                    &mut self.map.cells,
                    &mut self.ambiguous_cells,
                    CellKey {
                        sheet: sheet.clone(),
                        coordinate,
                    },
                    CellLocation {
                        field: byte_span(field.span),
                        token: byte_span(field.span),
                        segment: byte_span(field.span),
                        leading_padding: ByteSpan::empty(field.span.start as u64),
                        trailing_padding: ByteSpan::empty(field.span.end as u64),
                        record: byte_span(record.span),
                        container: byte_span(block.span),
                        encoding: block.encoding,
                    },
                );
            }
        }
    }

    fn visit_bare_csv(&mut self, csv: &BareCsv) {
        // A bare document has no authored sheet or directive spans.  It does
        // still own exact CSV fields, so cell edits can remain source-local.
        let sheet = SheetId::parse(BARE_CSV_SHEET_ID)
            .expect("the implicit bare-CSV sheet identifier is valid");
        let anchor = Coordinate::parse(BARE_CSV_BLOCK_ANCHOR)
            .expect("the implicit bare-CSV block anchor is valid");
        self.map.bare_csv = Some(BareCsvLocation {
            payload: byte_span(csv.body),
        });
        for (row_offset, record) in csv.records.iter().enumerate() {
            let Some(row_offset) = u64::try_from(row_offset).ok() else {
                break;
            };
            for (column_offset, field) in record.fields.iter().enumerate() {
                let Some(column_offset) = u64::try_from(column_offset).ok() else {
                    break;
                };
                let Ok(coordinate) = anchor.offset(column_offset, row_offset) else {
                    continue;
                };
                insert_unambiguous(
                    &mut self.map.cells,
                    &mut self.ambiguous_cells,
                    CellKey {
                        sheet: sheet.clone(),
                        coordinate,
                    },
                    CellLocation {
                        field: byte_span(field.span),
                        token: byte_span(field.span),
                        segment: byte_span(field.span),
                        leading_padding: ByteSpan::empty(field.span.start as u64),
                        trailing_padding: ByteSpan::empty(field.span.end as u64),
                        record: byte_span(record.span),
                        container: byte_span(csv.span),
                        encoding: BlockEncoding::Csv,
                    },
                );
            }
        }
    }

    fn visit_aligned_grid(&mut self, grid: &AlignedGrid) {
        // The aligned form carries the same implicit sheet and A1 anchor as
        // bare CSV, but each cell additionally retains its padded segment.
        let sheet = SheetId::parse(BARE_CSV_SHEET_ID)
            .expect("the implicit aligned-grid sheet identifier is valid");
        let anchor = Coordinate::parse(BARE_CSV_BLOCK_ANCHOR)
            .expect("the implicit aligned-grid block anchor is valid");
        self.map.aligned_grid = Some(AlignedGridLocation {
            payload: byte_span(grid.body),
        });
        for (row_offset, record) in grid.records.iter().enumerate() {
            let Some(row_offset) = u64::try_from(row_offset).ok() else {
                break;
            };
            for (column_offset, field) in record.fields.iter().enumerate() {
                let Some(column_offset) = u64::try_from(column_offset).ok() else {
                    break;
                };
                let Ok(coordinate) = anchor.offset(column_offset, row_offset) else {
                    continue;
                };
                insert_unambiguous(
                    &mut self.map.cells,
                    &mut self.ambiguous_cells,
                    CellKey {
                        sheet: sheet.clone(),
                        coordinate,
                    },
                    CellLocation {
                        field: byte_span(field.token),
                        token: byte_span(field.token),
                        segment: byte_span(field.segment),
                        leading_padding: byte_span(field.leading_padding),
                        trailing_padding: byte_span(field.trailing_padding),
                        record: byte_span(record.span),
                        container: byte_span(grid.span),
                        encoding: BlockEncoding::Csv,
                    },
                );
            }
        }
    }

    fn visit_markdown_table(&mut self, table: &MarkdownTable) {
        let sheet = SheetId::parse(BARE_CSV_SHEET_ID)
            .expect("the implicit Markdown-table sheet identifier is valid");
        let anchor = Coordinate::parse(BARE_CSV_BLOCK_ANCHOR)
            .expect("the implicit Markdown-table block anchor is valid");
        self.map.markdown_table = Some(MarkdownTableLocation {
            payload: byte_span(table.body),
            delimiter: table
                .delimiter
                .as_ref()
                .map(|delimiter| byte_span(delimiter.span)),
        });
        let Some(header) = &table.header else {
            return;
        };
        for (row_offset, record) in std::iter::once(header).chain(&table.records).enumerate() {
            let Some(row_offset) = u64::try_from(row_offset).ok() else {
                break;
            };
            for (column_offset, field) in record.fields.iter().enumerate() {
                let Some(column_offset) = u64::try_from(column_offset).ok() else {
                    break;
                };
                let Ok(coordinate) = anchor.offset(column_offset, row_offset) else {
                    continue;
                };
                insert_unambiguous(
                    &mut self.map.cells,
                    &mut self.ambiguous_cells,
                    CellKey {
                        sheet: sheet.clone(),
                        coordinate,
                    },
                    CellLocation {
                        field: byte_span(field.token),
                        token: byte_span(field.token),
                        segment: byte_span(field.segment),
                        leading_padding: byte_span(field.leading_padding),
                        trailing_padding: byte_span(field.trailing_padding),
                        record: byte_span(record.span),
                        container: byte_span(table.span),
                        encoding: BlockEncoding::Csv,
                    },
                );
            }
        }
    }

    fn visit_extension(&mut self, extension: &ExtensionBlock) {
        let directive = directive_location(&extension.directive);
        self.map.directives.push(directive);
        self.map.extensions.push(ExtensionLocation {
            directive,
            payload: byte_span(extension.payload),
            terminator: extension.terminator.map(|line| byte_span(line.span)),
            span: byte_span(extension.span),
        });
    }

    fn visit_trivia(&mut self, kind: TriviaKind, line: Line) {
        self.map.trivia.push(TriviaLocation {
            kind,
            line: byte_span(line.span),
            content: byte_span(line.content),
            newline: byte_span(line.newline),
        });
    }

    fn finish_insertions(&mut self) {
        let safe_eof = self.safe_eof();
        let header_is_valid = self.cst.nodes.first().is_some_and(|node| match node {
            Node::Header(line) => self.text(line.content) == Some("#!marksheet 0.1"),
            _ => false,
        });
        if header_is_valid {
            self.map.top_level_insertion = self
                .map
                .sheets
                .first()
                .map(|location| ByteSpan::empty(location.directive.line.start))
                .or_else(|| safe_eof.then(|| ByteSpan::empty(self.source.len() as u64)));
        }

        for position in 0..self.sheet_indexes.len() {
            let (_, sheet_index) = self.sheet_indexes[position];
            let insertion = self
                .map
                .sheets
                .get(sheet_index + 1)
                .map(|location| ByteSpan::empty(location.directive.line.start))
                .or_else(|| safe_eof.then(|| ByteSpan::empty(self.source.len() as u64)));
            if let Some(location) = self.map.sheets.get_mut(sheet_index) {
                location.insertion = insertion;
            }
            let id = self.sheet_indexes[position].0.clone();
            if let Some(location) = self.map.sheets.get(sheet_index).copied() {
                self.map.sheets_by_id.insert(id, location);
            }
        }
    }

    /// Applies the same admission gate as `Lowerer::lower_sheet` without
    /// emitting diagnostics. Locations remain available even when this fails.
    fn admitted_sheet_id(&self, arguments: Span) -> Option<SheetId> {
        let tokens = split_tokens(self.text(arguments)?).ok()?;
        let [id, label] = tokens.as_slice() else {
            return None;
        };
        if id.text.starts_with('"') {
            return None;
        }
        let id = SheetId::parse(id.text).ok()?;
        // `Lowerer::parse_json_string` deliberately rejects trailing ASCII
        // whitespace inside a token.  A literal space is a token separator,
        // but a tab remains part of the token and must not make a rejected
        // declaration establish a keyed scope here.
        if label
            .text
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_whitespace)
        {
            return None;
        }
        serde_json::from_str::<String>(label.text).ok()?;
        Some(id)
    }

    fn safe_eof(&self) -> bool {
        if !self
            .source
            .last()
            .is_some_and(|byte| matches!(byte, b'\n' | b'\r'))
            || self.cst.span != Span::new(0, self.source.len())
        {
            return false;
        }

        let mut covered_end = 0;
        for node in &self.cst.nodes {
            let span = node.span();
            if span.start != covered_end
                || matches!(node, Node::CsvBlock(block) if block.terminator.is_none())
                || matches!(node, Node::Extension(extension) if extension.terminator.is_none())
            {
                return false;
            }
            covered_end = span.end;
        }
        covered_end == self.source.len()
    }

    fn text(&self, span: Span) -> Option<&str> {
        std::str::from_utf8(self.source.get(span.range())?).ok()
    }

    fn text_byte_span(&self, span: ByteSpan) -> Option<&str> {
        self.text(span_from_byte_span(span)?)
    }

    fn name_parts(&self, arguments: Span) -> (Option<ByteSpan>, Option<ByteSpan>) {
        let Some(value) = self.text(arguments) else {
            return (None, None);
        };
        let Some(separator) = value.find(" = ") else {
            return (None, None);
        };
        let id = (!value[..separator].is_empty()).then(|| ByteSpan {
            start: arguments.start as u64,
            end: (arguments.start + separator) as u64,
        });
        let target_start = arguments.start + separator + 3;
        let target = (target_start < arguments.end).then_some(ByteSpan {
            start: target_start as u64,
            end: arguments.end as u64,
        });
        (id, target)
    }

    fn target_and_rest(&self, arguments: Span) -> (Option<ByteSpan>, Option<ByteSpan>) {
        let Some(bytes) = self.source.get(arguments.range()) else {
            return (None, None);
        };
        let mut offset = 0;
        let mut in_brackets = false;
        while offset < bytes.len() {
            match bytes[offset] {
                b'[' => in_brackets = true,
                b']' if in_brackets && bytes.get(offset + 1) == Some(&b']') => offset += 1,
                b']' => in_brackets = false,
                b' ' if !in_brackets => {
                    let target = (offset > 0).then(|| ByteSpan {
                        start: arguments.start as u64,
                        end: (arguments.start + offset) as u64,
                    });
                    let mut rest_start = arguments.start + offset;
                    while rest_start < arguments.end && self.source[rest_start] == b' ' {
                        rest_start += 1;
                    }
                    let rest = (rest_start < arguments.end).then_some(ByteSpan {
                        start: rest_start as u64,
                        end: arguments.end as u64,
                    });
                    return (target, rest);
                }
                _ => {}
            }
            offset += 1;
        }
        (None, None)
    }
}

fn directive_location(directive: &Directive) -> DirectiveLocation {
    DirectiveLocation {
        line: byte_span(directive.line.span),
        name: byte_span(directive.name),
        arguments: byte_span(directive.arguments),
    }
}

fn byte_span(span: Span) -> ByteSpan {
    ByteSpan {
        start: span.start as u64,
        end: span.end as u64,
    }
}

fn span_from_byte_span(span: ByteSpan) -> Option<Span> {
    Some(Span::new(
        usize::try_from(span.start).ok()?,
        usize::try_from(span.end).ok()?,
    ))
}

/// Lexes outer directive tokens enough to preserve exact token spans.  It
/// deliberately mirrors the scanner/lowerer boundary rules without assigning
/// meaning to malformed token content.
fn token_spans(source: &[u8], span: Span) -> Vec<ByteSpan> {
    let Some(bytes) = source.get(span.range()) else {
        return Vec::new();
    };
    let mut cursor = 0;
    let mut tokens = Vec::new();
    while cursor < bytes.len() {
        while cursor < bytes.len() && bytes[cursor] == b' ' {
            cursor += 1;
        }
        if cursor == bytes.len() {
            break;
        }
        let start = cursor;
        let mut in_string = false;
        let mut escaped = false;
        let mut brackets = 0_u32;
        while cursor < bytes.len() {
            match bytes[cursor] {
                b'"' if !escaped => in_string = !in_string,
                b'\\' if in_string => escaped = !escaped,
                b'[' if !in_string => brackets = brackets.saturating_add(1),
                b']' if !in_string && brackets > 0 => brackets -= 1,
                b' ' if !in_string && brackets == 0 => break,
                _ => escaped = false,
            }
            cursor += 1;
        }
        // Unterminated JSON text has no trustworthy token boundary.  Keep the
        // directive location but intentionally omit the partial argument map.
        if in_string {
            return Vec::new();
        }
        tokens.push(ByteSpan {
            start: (span.start + start) as u64,
            end: (span.start + cursor) as u64,
        });
    }
    tokens
}

fn insert_unambiguous<K, V>(map: &mut BTreeMap<K, V>, ambiguous: &mut BTreeSet<K>, key: K, value: V)
where
    K: Clone + Ord,
{
    if ambiguous.contains(&key) {
        return;
    }
    if map.insert(key.clone(), value).is_some() {
        map.remove(&key);
        ambiguous.insert(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse;

    fn span_bytes(source: &[u8], span: ByteSpan) -> &[u8] {
        &source[usize::try_from(span.start).unwrap()..usize::try_from(span.end).unwrap()]
    }

    #[test]
    fn rejected_sheet_table_does_not_ambiguate_later_admitted_table() {
        let source = b"#!marksheet 0.1\n@sheet rejected Rejected\n@table costs A1 csv\nRejected\n@end\n@sheet valid \"Valid\"\n@table costs B2 csv\nAccepted\n@end\n";
        let document = parse(source);
        let table_id = TableId::parse("costs").unwrap();

        assert!(document.has_non_formula_errors());
        assert_eq!(document.source_map.csv_blocks().len(), 2);
        let location = document
            .source_map
            .table(&table_id)
            .expect("the admitted table must retain an unambiguous location");
        assert_eq!(span_bytes(source, location.anchor.unwrap()), b"B2");

        let workbook = document.workbook.as_ref().expect("recovered workbook");
        let [marksheet_model::SheetItem::Table(table)] = workbook.sheets[0].items.as_slice() else {
            panic!("the admitted sheet must contain the semantic table");
        };
        assert_eq!(table.id, table_id);
    }

    #[test]
    fn admitted_duplicate_tables_remain_ambiguous() {
        let source = b"#!marksheet 0.1\n@sheet first \"First\"\n@table costs A1 csv\nFirst\n@end\n@sheet second \"Second\"\n@table costs A1 csv\nSecond\n@end\n";
        let document = parse(source);

        assert_eq!(document.source_map.csv_blocks().len(), 2);
        assert!(
            document
                .source_map
                .table(&TableId::parse("costs").unwrap())
                .is_none(),
            "two declarations in admitted sheet scopes remain ambiguous"
        );
    }

    #[test]
    fn malformed_table_header_in_admitted_scope_keeps_existing_ambiguity() {
        let source = b"#!marksheet 0.1\n@sheet first \"First\"\n@table costs A1\nHeader\n@end\n@sheet second \"Second\"\n@table costs B2 csv\nHeader\n@end\n";
        let document = parse(source);

        assert_eq!(document.source_map.csv_blocks().len(), 2);
        let location = &document.source_map.csv_blocks()[0];
        assert_eq!(location.kind, CsvKind::Table);
        assert_eq!(span_bytes(source, location.body), b"Header\n");
        assert_eq!(span_bytes(source, location.terminator.unwrap()), b"@end\n");
        assert!(
            document
                .source_map
                .table(&TableId::parse("costs").unwrap())
                .is_none(),
            "the recovered header and later admitted declaration remain ambiguous"
        );
    }

    #[test]
    fn admitted_table_keeps_its_keyed_location_and_cells() {
        let source =
            b"#!marksheet 0.1\n@sheet valid \"Valid\"\n@table costs C3 csv\nHeader\nValue\n@end\n";
        let document = parse(source);
        let table_id = TableId::parse("costs").unwrap();
        let sheet_id = SheetId::parse("valid").unwrap();

        assert!(!document.has_errors(), "{:?}", document.diagnostics);
        let location = document.source_map.table(&table_id).unwrap();
        assert_eq!(span_bytes(source, location.table_id.unwrap()), b"costs");
        assert_eq!(span_bytes(source, location.anchor.unwrap()), b"C3");
        assert!(
            document
                .source_map
                .cell(&sheet_id, Coordinate::parse("C4").unwrap())
                .is_some()
        );
    }
}
