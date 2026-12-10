//! Lossless concrete syntax for the Marksheet outer language.

use std::ops::Range;

use marksheet_model::BlockEncoding;

/// A half-open byte span into the original document.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    #[must_use]
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.start == self.end
    }

    #[must_use]
    pub const fn len(self) -> usize {
        self.end - self.start
    }

    #[must_use]
    pub const fn range(self) -> Range<usize> {
        self.start..self.end
    }
}

/// One physical source line, including its exact line-ending spelling.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Line {
    pub span: Span,
    pub content: Span,
    pub newline: Span,
}

/// A directive line split only at the outer-language level.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Directive {
    pub line: Line,
    /// Span of the name without the leading `@`.
    pub name: Span,
    /// Everything after the name and before the physical newline.
    pub arguments: Span,
}

/// Whether a CSV-bearing directive is a block or a table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CsvKind {
    Block,
    Table,
}

/// An exact CSV field and its decoded content.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CsvField {
    /// Exact field spelling, including surrounding quotes when present.
    pub span: Span,
    pub decoded: String,
    pub quoted: bool,
}

/// One decoded CSV record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CsvRecord {
    /// Covers fields and delimiters, but not the record-ending newline.
    pub span: Span,
    pub fields: Vec<CsvField>,
    /// Exact CRLF, LF, bare CR, or empty span at EOF/recovery.
    pub newline: Span,
}

/// A complete `@block` or `@table`, including recovery when `@end` is absent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CsvBlock {
    pub kind: CsvKind,
    /// The encoding selected by the directive's bare final argument.
    pub encoding: BlockEncoding,
    pub directive: Directive,
    /// All bytes after the directive newline and before the terminator.
    pub body: Span,
    pub records: Vec<CsvRecord>,
    pub terminator: Option<Line>,
    pub span: Span,
}

/// A complete bare CSV document.
///
/// Bare CSV deliberately has no synthetic header, sheet directive, or block
/// directive.  Semantic lowering supplies its one implicit sheet and A1 block
/// while the CST continues to represent only the bytes that were authored.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BareCsv {
    /// The complete CSV payload.
    pub body: Span,
    pub records: Vec<CsvRecord>,
    pub span: Span,
}

/// A complete markerless aligned-grid document.
///
/// The aligned form has its own CST rather than borrowing CSV nodes: its
/// padding is source-significant for lossless editing even though it has no
/// workbook meaning.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AlignedGrid {
    /// The complete aligned-grid payload.
    pub body: Span,
    pub records: Vec<AlignedRecord>,
    pub span: Span,
}

/// One physical aligned-grid row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AlignedRecord {
    /// Covers every cell segment and structural delimiter, but not its
    /// record-ending newline.
    pub span: Span,
    pub fields: Vec<AlignedField>,
    /// Exact CRLF, LF, bare CR, or empty span at EOF.
    pub newline: Span,
}

/// One aligned-grid cell, retaining both semantic token and authored layout.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AlignedField {
    /// Entire source segment between structural delimiters.
    pub segment: Span,
    /// The segment after nonsemantic ASCII space/tab edge padding is removed.
    pub token: Span,
    /// ASCII horizontal padding before [`Self::token`].
    pub leading_padding: Span,
    /// ASCII horizontal padding after [`Self::token`].
    pub trailing_padding: Span,
    /// Decoded JSON text for a valid quoted token, or literal token spelling.
    pub decoded: String,
    /// Whether `token` was exactly one valid JSON string.
    pub quoted: bool,
}

/// A complete markerless Markdown-table document.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MarkdownTable {
    /// The complete Markdown-table payload.
    pub body: Span,
    /// The semantic first row.
    pub header: Option<MarkdownRecord>,
    /// The nonsemantic alignment delimiter row.
    pub delimiter: Option<MarkdownDelimiterRecord>,
    /// Semantic body rows after the delimiter.
    pub records: Vec<MarkdownRecord>,
    pub span: Span,
}

/// One semantic Markdown-table row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MarkdownRecord {
    /// Covers borders, fields, and delimiters, but not the row newline.
    pub span: Span,
    pub fields: Vec<MarkdownField>,
    /// Exact CRLF, LF, bare CR, or empty span at EOF.
    pub newline: Span,
}

/// One Markdown-table cell with its decoded structural escapes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MarkdownField {
    /// Entire source segment between structural delimiters or borders.
    pub segment: Span,
    /// The segment after nonsemantic ASCII space/tab padding is removed.
    pub token: Span,
    pub leading_padding: Span,
    pub trailing_padding: Span,
    /// Token text after decoding `\|` and `\\`.
    pub decoded: String,
}

/// The authored alignment direction of one Markdown delimiter cell.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MarkdownAlignment {
    None,
    Left,
    Right,
    Center,
}

/// The nonsemantic second row of a Markdown table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MarkdownDelimiterRecord {
    pub span: Span,
    pub fields: Vec<MarkdownDelimiterField>,
    pub newline: Span,
}

/// One alignment token and its exact source layout.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MarkdownDelimiterField {
    pub segment: Span,
    pub token: Span,
    pub leading_padding: Span,
    pub trailing_padding: Span,
    pub alignment: MarkdownAlignment,
}

/// A complete opaque extension instance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtensionBlock {
    pub directive: Directive,
    /// Payload bytes exactly as authored, including a trailing newline when one
    /// precedes `@end`.
    pub payload: Span,
    pub terminator: Option<Line>,
    pub span: Span,
}

/// Every node owns a disjoint, ordered portion of the source.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Node {
    Header(Line),
    Comment(Line),
    Blank(Line),
    Directive(Directive),
    CsvBlock(CsvBlock),
    BareCsv(BareCsv),
    AlignedGrid(AlignedGrid),
    MarkdownTable(MarkdownTable),
    Extension(ExtensionBlock),
    /// Bytes that could not be classified as a valid outer construct.
    Recovery(Line),
}

impl Node {
    #[must_use]
    pub fn span(&self) -> Span {
        match self {
            Self::Header(line) | Self::Comment(line) | Self::Blank(line) | Self::Recovery(line) => {
                line.span
            }
            Self::Directive(directive) => directive.line.span,
            Self::CsvBlock(block) => block.span,
            Self::BareCsv(csv) => csv.span,
            Self::AlignedGrid(grid) => grid.span,
            Self::MarkdownTable(table) => table.span,
            Self::Extension(extension) => extension.span,
        }
    }
}

/// The lossless outer syntax tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Cst {
    pub nodes: Vec<Node>,
    pub span: Span,
}

impl Cst {
    /// Reports whether this CST consists of a single bare CSV payload.
    #[must_use]
    pub fn is_bare_csv(&self) -> bool {
        matches!(self.nodes.as_slice(), [Node::BareCsv(_)])
    }

    /// Reports whether this CST consists of a single aligned-grid payload.
    #[must_use]
    pub fn is_aligned_grid(&self) -> bool {
        matches!(self.nodes.as_slice(), [Node::AlignedGrid(_)])
    }

    /// Reports whether this CST consists of one Markdown table.
    #[must_use]
    pub fn is_markdown_table(&self) -> bool {
        matches!(self.nodes.as_slice(), [Node::MarkdownTable(_)])
    }
}
