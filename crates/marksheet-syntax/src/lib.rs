//! Lossless parsing and canonical serialization for Marksheet source.
//!
//! Parsing accepts bytes, rather than `&str`, because invalid UTF-8 and a BOM
//! must be diagnosed without discarding the original source needed by a
//! lossless editor.

mod diagnostic;
mod format;
mod lower;
mod scanner;
// Only `canonicalize`'s debug admission assertion reads the semantic axis, so
// a release build of the library does not carry it. `tests/conformance.rs`
// compiles the same file directly by path, which keeps the formatter's gate
// and the fixture corpus's gate on one definition without exporting it.
#[cfg(debug_assertions)]
mod semantics;
mod serialize;
mod source_map;
mod tokens;

pub mod cst;

use marksheet_model::{Diagnostic, Severity, Workbook};

pub use cst::{
    AlignedField, AlignedGrid, AlignedRecord, BareCsv, Cst, MarkdownAlignment,
    MarkdownDelimiterField, MarkdownDelimiterRecord, MarkdownField, MarkdownRecord, MarkdownTable,
};
pub use format::canonicalize;
pub use lower::ParseOptions;
pub use serialize::serialize_workbook;
pub use source_map::{
    AlignedGridLocation, ApplyLocation, BareCsvLocation, CellLocation, CsvBlockLocation,
    DirectiveLocation, ExtensionLocation, FillLocation, MarkdownTableLocation, NameLocation,
    SheetLocation, SourceMap, StyleLocation, TriviaKind, TriviaLocation,
};

/// Stable ID of the single implicit sheet in a bare CSV document.
pub const BARE_CSV_SHEET_ID: &str = "sheet1";
/// Display label of the single implicit sheet in a bare CSV document.
pub const BARE_CSV_SHEET_LABEL: &str = "Sheet 1";
/// Anchor of the single implicit block in a bare CSV document.
pub const BARE_CSV_BLOCK_ANCHOR: &str = "A1";

/// The source profile selected by content sniffing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceForm {
    /// A version-marker-prefixed Marksheet document using the rich grammar.
    Extended,
    /// A markerless, whitespace-qualified aligned grid with implicit workbook
    /// semantics.
    AlignedGrid,
    /// A portable Markdown table with an implicit workbook and nonsemantic
    /// header-delimiter row.
    MarkdownTable,
    /// A plain RFC 4180-style CSV payload with implicit Marksheet semantics.
    BareCsv,
}

/// Why a bare CSV document cannot be promoted to rich Marksheet source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromoteBareCsvError {
    /// The parsed input was selected as a source form other than bare CSV.
    NotBareCsv,
    /// The bare CSV source has diagnostics, so wrapping it would give a
    /// malformed document a misleading new representation.
    InvalidDocument,
}

impl std::fmt::Display for PromoteBareCsvError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotBareCsv => formatter.write_str("document is not bare CSV"),
            Self::InvalidDocument => formatter.write_str("bare CSV document is invalid"),
        }
    }
}

impl std::error::Error for PromoteBareCsvError {}

/// Why an aligned-grid document cannot be promoted to rich Marksheet source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromoteAlignedGridError {
    /// The parsed input was not selected as aligned-grid source.
    NotAlignedGrid,
    /// The aligned-grid source has diagnostics, so transcoding it would give a
    /// malformed document a misleading new representation.
    InvalidDocument,
    /// A decoded carriage return cannot be represented in Marksheet CSV,
    /// where every bare CR is forbidden even inside a quoted field.
    CarriageReturnInCell,
}

impl std::fmt::Display for PromoteAlignedGridError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAlignedGrid => formatter.write_str("document is not an aligned grid"),
            Self::InvalidDocument => formatter.write_str("aligned-grid document is invalid"),
            Self::CarriageReturnInCell => {
                formatter.write_str("aligned-grid cell contains an unrepresentable carriage return")
            }
        }
    }
}

impl std::error::Error for PromoteAlignedGridError {}

/// Why a Markdown-table document cannot be promoted to rich Marksheet source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromoteMarkdownTableError {
    /// The parsed input was not selected as a Markdown table.
    NotMarkdownTable,
    /// The selected table has diagnostics or no retained semantic rows.
    InvalidDocument,
}

impl std::fmt::Display for PromoteMarkdownTableError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotMarkdownTable => formatter.write_str("document is not a Markdown table"),
            Self::InvalidDocument => formatter.write_str("Markdown-table document is invalid"),
        }
    }
}

impl std::error::Error for PromoteMarkdownTableError {}

/// Configurable resource limits for the outer syntax parser.
///
/// Each `Some` value is an enforced inclusive maximum. `None` disables that
/// individual limit. The default is suitable for opening untrusted documents;
/// callers that already enforce equivalent limits may use [`Self::unbounded`].
/// Formula parsing has separate limits in `marksheet_calc`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SyntaxLimits {
    /// Maximum source bytes accepted before scanning begins.
    pub max_input_bytes: Option<usize>,
    /// Maximum physical lines accepted before syntax classification begins.
    pub max_physical_lines: Option<usize>,
    /// Maximum raw bytes in one grid field. For CSV this includes CSV quotes
    /// and embedded newlines; for aligned-grid source it includes the complete
    /// padded segment; for Markdown tables it includes each complete padded
    /// header, delimiter-row, or body-cell segment. It excludes the following
    /// structural delimiter or record newline.
    pub max_csv_field_bytes: Option<usize>,
    /// Maximum grid fields admitted across the complete document, including
    /// nonsemantic Markdown delimiter-row segments.
    pub max_csv_cells: Option<usize>,
    /// Maximum retained diagnostics. A finite value reserves its final slot
    /// for a visible resource-limit marker; zero is treated as one so the
    /// marker cannot itself be hidden.
    pub max_diagnostics: Option<usize>,
    /// Maximum non-overlapping block and table footprints accepted on one
    /// sheet. Together with [`Self::max_csv_cells`], this bounds the retained
    /// footprint index and its overlap-validation work.
    pub max_reservations_per_sheet: Option<usize>,
}

impl SyntaxLimits {
    /// Disables every outer-parser resource limit.
    #[must_use]
    pub const fn unbounded() -> Self {
        Self {
            max_input_bytes: None,
            max_physical_lines: None,
            max_csv_field_bytes: None,
            max_csv_cells: None,
            max_diagnostics: None,
            max_reservations_per_sheet: None,
        }
    }
}

impl Default for SyntaxLimits {
    fn default() -> Self {
        Self {
            max_input_bytes: Some(64 * 1024 * 1024),
            max_physical_lines: Some(1_000_000),
            max_csv_field_bytes: Some(1024 * 1024),
            max_csv_cells: Some(2_000_000),
            max_diagnostics: Some(1_000),
            max_reservations_per_sheet: Some(100_000),
        }
    }
}

struct DiagnosticCollector {
    diagnostics: Vec<Diagnostic>,
    max_diagnostics: Option<usize>,
    resource_limit_exceeded: bool,
    terminal: bool,
    #[cfg(test)]
    attempts_after_terminal: usize,
}

impl DiagnosticCollector {
    fn new(max_diagnostics: Option<usize>) -> Self {
        Self {
            diagnostics: Vec::new(),
            max_diagnostics,
            resource_limit_exceeded: false,
            terminal: false,
            #[cfg(test)]
            attempts_after_terminal: 0,
        }
    }

    fn push(&mut self, diagnostic: Diagnostic) {
        if self.terminal {
            #[cfg(test)]
            {
                self.attempts_after_terminal += 1;
            }
            return;
        }
        let Some(configured) = self.max_diagnostics else {
            self.diagnostics.push(diagnostic);
            return;
        };
        let retained = configured.max(1);
        if self.diagnostics.len() < retained.saturating_sub(1) {
            self.diagnostics.push(diagnostic);
            return;
        }
        let primary = diagnostic.primary.span;
        self.resource_limit(
            "MS1101",
            "syntax diagnostic limit exceeded",
            cst::Span::new(
                usize::try_from(primary.start).unwrap_or(usize::MAX),
                usize::try_from(primary.end).unwrap_or(usize::MAX),
            ),
        );
    }

    fn resource_limit(&mut self, code: &'static str, message: impl Into<String>, span: cst::Span) {
        self.resource_limit_exceeded = true;
        if self.terminal {
            #[cfg(test)]
            {
                self.attempts_after_terminal += 1;
            }
            return;
        }
        let diagnostic = diagnostic::error(code, message, span);
        if let Some(configured) = self.max_diagnostics {
            let retained = configured.max(1);
            self.diagnostics.truncate(retained.saturating_sub(1));
        }
        self.diagnostics.push(diagnostic);
        self.terminal = true;
    }

    fn resource_limit_exceeded(&self) -> bool {
        self.resource_limit_exceeded
    }

    fn is_terminal(&self) -> bool {
        self.terminal
    }

    #[cfg(test)]
    fn attempts_after_terminal(&self) -> usize {
        self.attempts_after_terminal
    }

    fn into_diagnostics(self) -> Vec<Diagnostic> {
        self.diagnostics
    }
}

/// The complete result of one recoverable parse.
#[derive(Clone, Debug)]
pub struct ParsedDocument {
    source: Vec<u8>,
    resource_limit_exceeded: bool,
    source_form: SourceForm,
    pub cst: Cst,
    /// Syntax-owned locations usable even when semantic lowering recovered.
    pub source_map: SourceMap,
    pub workbook: Option<Workbook>,
    pub diagnostics: Vec<Diagnostic>,
}

impl ParsedDocument {
    /// Returns the exact input, including invalid UTF-8, BOMs, and original
    /// line-ending spelling.
    #[must_use]
    pub fn source_bytes(&self) -> &[u8] {
        &self.source
    }

    /// Reports whether this parse exceeded one of the explicitly configured
    /// [`SyntaxLimits`].
    ///
    /// This is intentionally independent from diagnostic codes: malformed
    /// source can also produce `MS1101` or `MS1102` without reaching a host
    /// resource limit.
    #[must_use]
    pub const fn resource_limit_exceeded(&self) -> bool {
        self.resource_limit_exceeded
    }

    /// Returns the source profile selected before parsing or lowering.
    ///
    /// This remains available for resource-limited parses, whose CST may not
    /// retain decoded records.
    #[must_use]
    pub const fn source_form(&self) -> SourceForm {
        self.source_form
    }

    /// Reports whether content sniffing selected the bare CSV profile.
    ///
    /// This remains true for a resource-limited bare input, even when limits
    /// prevent the CST from retaining decoded records.
    #[must_use]
    pub const fn is_bare_csv(&self) -> bool {
        matches!(self.source_form, SourceForm::BareCsv)
    }

    /// Reports whether content sniffing selected the markerless aligned-grid
    /// profile.
    #[must_use]
    pub const fn is_aligned_grid(&self) -> bool {
        matches!(self.source_form, SourceForm::AlignedGrid)
    }

    /// Reports whether content sniffing selected the Markdown-table profile.
    #[must_use]
    pub const fn is_markdown_table(&self) -> bool {
        matches!(self.source_form, SourceForm::MarkdownTable)
    }

    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|diagnostic| diagnostic.severity == Severity::Error)
    }

    /// Reports malformed `portable-a1@1` formulas found during semantic
    /// lowering. These errors retain a recovered workbook so downstream
    /// consumers can preserve structure while refusing calculation or edits.
    #[must_use]
    pub fn has_formula_errors(&self) -> bool {
        self.diagnostics.iter().any(|diagnostic| {
            diagnostic.severity == Severity::Error
                && diagnostic.code.as_str() == marksheet_calc::formula::FORMULA_SYNTAX_DIAGNOSTIC
        })
    }

    /// Reports errors other than malformed `portable-a1@1` formulas.
    ///
    /// This is the structural admission boundary for consumers that can keep
    /// using a recovered workbook while formula validation completes.
    #[must_use]
    pub fn has_non_formula_errors(&self) -> bool {
        self.diagnostics.iter().any(|diagnostic| {
            diagnostic.severity == Severity::Error
                && diagnostic.code.as_str() != marksheet_calc::formula::FORMULA_SYNTAX_DIAGNOSTIC
        })
    }
}

/// Scans source losslessly. Semantic lowering is added after the syntax tree is
/// complete; malformed input still returns a usable CST and exact source.
#[must_use]
pub fn parse(source: &[u8]) -> ParsedDocument {
    parse_with_options(source, &ParseOptions::default())
}

/// Parses with host capability information used for extension diagnostics.
#[must_use]
pub fn parse_with_options(source: &[u8], options: &ParseOptions) -> ParsedDocument {
    parse_with_options_and_limits(source, options, &SyntaxLimits::unbounded())
}

/// Parses with host capability information and explicit outer-syntax resource
/// limits.
///
/// Exceeding any limit emits `MS1101` (outer syntax) or `MS1102` (CSV), keeps
/// the exact source and full-document CST span, may retain only a recovered
/// CST/source-map prefix, and returns no semantic workbook. No limited parse
/// exposes a silently truncated workbook. The input, line, field, and cell
/// limits work together to bound structural scanning; the diagnostic limit by
/// itself bounds retained diagnostics rather than all parser allocation.
#[must_use]
pub fn parse_with_options_and_limits(
    source: &[u8],
    options: &ParseOptions,
    limits: &SyntaxLimits,
) -> ParsedDocument {
    let mut diagnostics = DiagnosticCollector::new(limits.max_diagnostics);
    let scanned = scanner::scan(source, limits, &mut diagnostics);
    let source_map = SourceMap::from_cst(source, &scanned.cst);
    let workbook = if diagnostics.resource_limit_exceeded() {
        None
    } else {
        lower::lower(
            source,
            &scanned.cst.nodes,
            options,
            limits,
            &mut diagnostics,
        )
    };
    let workbook = if diagnostics.resource_limit_exceeded() {
        None
    } else {
        workbook
    };
    let resource_limit_exceeded = diagnostics.resource_limit_exceeded();
    ParsedDocument {
        source: source.to_vec(),
        resource_limit_exceeded,
        source_form: scanned.source_form,
        cst: scanned.cst,
        source_map,
        workbook,
        diagnostics: diagnostics.into_diagnostics(),
    }
}

/// Returns the exact source bytes without performing an implicit rewrite.
#[must_use]
pub fn lossless_bytes(document: &ParsedDocument) -> &[u8] {
    document.source_bytes()
}

/// Wraps valid bare CSV in the rich Marksheet profile without canonicalizing
/// its CSV payload.
///
/// The resulting document has the standard implicit sheet and block identity.
/// Every payload byte is retained except an unquoted one-field `@end` record,
/// which must be quoted because it would otherwise become the rich block's
/// terminator. A final record newline is added only when the bare payload did
/// not already end with one.
///
/// # Errors
///
/// Returns [`PromoteBareCsvError::NotBareCsv`] when the document selected a
/// source form other than bare CSV and [`PromoteBareCsvError::InvalidDocument`]
/// when the bare source has diagnostics.
pub fn promote_bare_csv(document: &ParsedDocument) -> Result<Vec<u8>, PromoteBareCsvError> {
    if !document.is_bare_csv() {
        return Err(PromoteBareCsvError::NotBareCsv);
    }
    if document.has_errors() {
        return Err(PromoteBareCsvError::InvalidDocument);
    }
    let [cst::Node::BareCsv(csv)] = document.cst.nodes.as_slice() else {
        // Resource-limited parses preserve the profile predicate but do not
        // retain decoded CSV records, and are rejected by `has_errors` above.
        return Err(PromoteBareCsvError::InvalidDocument);
    };

    let source = document.source_bytes();
    let payload = promotion_payload(source, csv);
    let mut output = Vec::with_capacity(payload.len() + 80);
    output.extend_from_slice(b"#!marksheet 0.1\n@sheet ");
    output.extend_from_slice(BARE_CSV_SHEET_ID.as_bytes());
    output.extend_from_slice(b" \"");
    output.extend_from_slice(BARE_CSV_SHEET_LABEL.as_bytes());
    output.extend_from_slice(b"\"\n@block ");
    output.extend_from_slice(BARE_CSV_BLOCK_ANCHOR.as_bytes());
    output.extend_from_slice(b" csv\n");
    output.extend_from_slice(&payload);
    if payload.last() != Some(&b'\n') {
        output.push(b'\n');
    }
    output.extend_from_slice(b"@end\n");
    Ok(output)
}

fn promotion_payload(source: &[u8], csv: &BareCsv) -> Vec<u8> {
    let mut payload = Vec::with_capacity(source.len());
    let mut cursor = 0;
    for record in &csv.records {
        let Some(field) = (record.fields.len() == 1)
            .then(|| record.fields.first())
            .flatten()
            .filter(|field| !field.quoted && field.decoded == "@end")
        else {
            continue;
        };
        payload.extend_from_slice(&source[cursor..field.span.start]);
        payload.extend_from_slice(b"\"@end\"");
        cursor = field.span.end;
    }
    payload.extend_from_slice(&source[cursor..]);
    payload
}

/// Promotes valid aligned-grid source to the rich Marksheet profile.
///
/// The decoded cell spellings are transcoded to RFC 4180 CSV in the standard
/// implicit A1 block. Nonsemantic alignment padding and JSON transport syntax
/// are intentionally not preserved; workbook semantics and scalar/formula
/// source spellings are.
///
/// # Errors
///
/// Returns an error for another source form, an invalid document, or a decoded
/// carriage return that has no legal Marksheet CSV representation.
pub fn promote_aligned_grid(document: &ParsedDocument) -> Result<Vec<u8>, PromoteAlignedGridError> {
    let grid = promotable_aligned_grid(document)?;
    let output_len = aligned_grid_promotion_len(document)?;
    let mut output = Vec::with_capacity(output_len);
    output.extend_from_slice(b"#!marksheet 0.1\n@sheet sheet1 \"Sheet 1\"\n@block A1 csv\n");
    for record in &grid.records {
        for (index, field) in record.fields.iter().enumerate() {
            if index != 0 {
                output.push(b',');
            }
            let protect_end = record.fields.len() == 1 && field.decoded == "@end";
            push_promotion_csv_field(&mut output, &field.decoded, protect_end);
        }
        output.push(b'\n');
    }
    output.extend_from_slice(b"@end\n");
    debug_assert_eq!(output.len(), output_len);
    Ok(output)
}

/// Returns the exact byte length of [`promote_aligned_grid`] without building
/// the promoted payload. Callers can enforce an output limit before allocating
/// the transcoded document.
///
/// # Errors
///
/// Returns the same source-form, validity, and representability errors as
/// [`promote_aligned_grid`].
pub fn aligned_grid_promotion_len(
    document: &ParsedDocument,
) -> Result<usize, PromoteAlignedGridError> {
    const PREFIX_LEN: usize = b"#!marksheet 0.1\n@sheet sheet1 \"Sheet 1\"\n@block A1 csv\n".len();
    const SUFFIX_LEN: usize = b"@end\n".len();

    let grid = promotable_aligned_grid(document)?;
    let mut length = PREFIX_LEN
        .checked_add(SUFFIX_LEN)
        .ok_or(PromoteAlignedGridError::InvalidDocument)?;
    for record in &grid.records {
        length = length
            .checked_add(record.fields.len().saturating_sub(1))
            .and_then(|value| value.checked_add(1))
            .ok_or(PromoteAlignedGridError::InvalidDocument)?;
        for field in &record.fields {
            if field.decoded.contains('\r') {
                return Err(PromoteAlignedGridError::CarriageReturnInCell);
            }
            let protect_end = record.fields.len() == 1 && field.decoded == "@end";
            length = length
                .checked_add(promotion_csv_field_len(&field.decoded, protect_end))
                .ok_or(PromoteAlignedGridError::InvalidDocument)?;
        }
    }
    Ok(length)
}

fn promotable_aligned_grid(
    document: &ParsedDocument,
) -> Result<&cst::AlignedGrid, PromoteAlignedGridError> {
    if !document.is_aligned_grid() {
        return Err(PromoteAlignedGridError::NotAlignedGrid);
    }
    if document.has_errors() {
        return Err(PromoteAlignedGridError::InvalidDocument);
    }
    let [cst::Node::AlignedGrid(grid)] = document.cst.nodes.as_slice() else {
        return Err(PromoteAlignedGridError::InvalidDocument);
    };
    Ok(grid)
}

fn promotion_csv_field_len(value: &str, force: bool) -> usize {
    let quote = force
        || value
            .bytes()
            .any(|byte| matches!(byte, b',' | b'"' | b'\n' | b'\r'));
    value.len()
        + usize::from(quote) * 2
        + usize::from(quote) * value.bytes().filter(|byte| *byte == b'"').count()
}

/// Promotes a valid Markdown-table source to the rich Marksheet profile.
///
/// The header and body rows are transcoded to the standard implicit A1 CSV
/// block. The Markdown delimiter row and source-only alignment metadata are
/// intentionally omitted.
///
/// # Errors
///
/// Returns an error for another source form or an invalid table.
pub fn promote_markdown_table(
    document: &ParsedDocument,
) -> Result<Vec<u8>, PromoteMarkdownTableError> {
    let table = promotable_markdown_table(document)?;
    let output_len = markdown_table_promotion_len(document)?;
    let header = table
        .header
        .as_ref()
        .ok_or(PromoteMarkdownTableError::InvalidDocument)?;
    let mut output = Vec::with_capacity(output_len);
    output.extend_from_slice(b"#!marksheet 0.1\n@sheet sheet1 \"Sheet 1\"\n@block A1 csv\n");
    for record in std::iter::once(header).chain(&table.records) {
        for (index, field) in record.fields.iter().enumerate() {
            if index != 0 {
                output.push(b',');
            }
            let protect_end = record.fields.len() == 1 && field.decoded == "@end";
            push_promotion_csv_field(&mut output, &field.decoded, protect_end);
        }
        output.push(b'\n');
    }
    output.extend_from_slice(b"@end\n");
    debug_assert_eq!(output.len(), output_len);
    Ok(output)
}

/// Returns the exact promoted Markdown-table byte length without allocating
/// the transcoded payload.
///
/// # Errors
///
/// Returns the same source-form and validity errors as
/// [`promote_markdown_table`].
pub fn markdown_table_promotion_len(
    document: &ParsedDocument,
) -> Result<usize, PromoteMarkdownTableError> {
    const PREFIX_LEN: usize = b"#!marksheet 0.1\n@sheet sheet1 \"Sheet 1\"\n@block A1 csv\n".len();
    const SUFFIX_LEN: usize = b"@end\n".len();

    let table = promotable_markdown_table(document)?;
    let header = table
        .header
        .as_ref()
        .ok_or(PromoteMarkdownTableError::InvalidDocument)?;
    let mut length = PREFIX_LEN
        .checked_add(SUFFIX_LEN)
        .ok_or(PromoteMarkdownTableError::InvalidDocument)?;
    for record in std::iter::once(header).chain(&table.records) {
        length = length
            .checked_add(record.fields.len().saturating_sub(1))
            .and_then(|value| value.checked_add(1))
            .ok_or(PromoteMarkdownTableError::InvalidDocument)?;
        for field in &record.fields {
            let protect_end = record.fields.len() == 1 && field.decoded == "@end";
            length = length
                .checked_add(promotion_csv_field_len(&field.decoded, protect_end))
                .ok_or(PromoteMarkdownTableError::InvalidDocument)?;
        }
    }
    Ok(length)
}

fn promotable_markdown_table(
    document: &ParsedDocument,
) -> Result<&cst::MarkdownTable, PromoteMarkdownTableError> {
    if !document.is_markdown_table() {
        return Err(PromoteMarkdownTableError::NotMarkdownTable);
    }
    if document.has_errors() {
        return Err(PromoteMarkdownTableError::InvalidDocument);
    }
    let [cst::Node::MarkdownTable(table)] = document.cst.nodes.as_slice() else {
        return Err(PromoteMarkdownTableError::InvalidDocument);
    };
    if table.header.is_none() || table.delimiter.is_none() {
        return Err(PromoteMarkdownTableError::InvalidDocument);
    }
    Ok(table)
}

fn push_promotion_csv_field(output: &mut Vec<u8>, value: &str, force: bool) {
    let quote = force
        || value
            .bytes()
            .any(|byte| matches!(byte, b',' | b'"' | b'\n' | b'\r'));
    if !quote {
        output.extend_from_slice(value.as_bytes());
        return;
    }
    output.push(b'"');
    for byte in value.bytes() {
        output.push(byte);
        if byte == b'"' {
            output.push(byte);
        }
    }
    output.push(b'"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use marksheet_model::{
        ByteSpan, Coordinate, NameId, NameTarget, SheetId, SheetItem, StyleId, Value,
    };

    #[test]
    fn complete_example_lowers_and_is_already_canonical() {
        let source = include_bytes!("../../../examples/budget.ms");
        let document = parse(source);
        assert!(
            !document.has_errors(),
            "{:?}",
            document
                .diagnostics
                .iter()
                .map(|diagnostic| (diagnostic.code.as_str(), &diagnostic.message))
                .collect::<Vec<_>>()
        );
        let workbook = document.workbook.as_ref().expect("valid workbook");
        assert_eq!(workbook.sheets.len(), 2);
        assert_eq!(workbook.styles.len(), 3);
        assert_eq!(workbook.names.len(), 2);
        assert_eq!(canonicalize(&document).unwrap(), source);
    }

    #[test]
    fn workbook_records_only_an_explicit_book_directive_origin() {
        let explicit = b"#!marksheet 0.1\n@book locale=\"en-GB\"\n@sheet s \"Sheet\"\n";
        let explicit_document = parse(explicit);
        assert!(
            !explicit_document.has_errors(),
            "{:?}",
            explicit_document.diagnostics
        );
        let explicit_origin = explicit_document
            .workbook
            .as_ref()
            .expect("valid workbook")
            .book_origin
            .expect("explicit @book origin");
        assert_eq!(
            span_bytes(explicit, explicit_origin.span),
            b"@book locale=\"en-GB\"\n"
        );

        let implicit = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n";
        let implicit_document = parse(implicit);
        assert!(
            !implicit_document.has_errors(),
            "{:?}",
            implicit_document.diagnostics
        );
        assert_eq!(
            implicit_document
                .workbook
                .as_ref()
                .expect("valid workbook")
                .book_origin,
            None
        );
    }

    #[test]
    fn rejected_sheet_boundaries_do_not_leak_prior_semantic_scope() {
        let source = b"#!marksheet 0.1\n@use recovery@1\n@sheet first \"First\"\n@block A1 csv\nfirst\n@end\n@sheet broken Broken\n@block B1 csv\nignored\n@end\n@extension recovery@1 \"broken\"\npayload\n@end\n@block B1\n@sheet ghost \"Ghost\"\n2023-99-99\n@end\n@extension recovery@1\n@sheet phantom \"Phantom\"\n@end\n@fill B1 =1\n@apply B1 ignored\n@column B width=4\n@row 2 height=4\n@book locale=\"en-US\"\n@style ignored bold=true\n@name ignored = first!A1\n@use ignored@1\n@require required@1\n@sheet first \"Duplicate\"\n@block C1 csv\nignored\n@end\n@extension recovery@1 \"duplicate\"\npayload\n@end\n@sheet first \"Duplicate Again\"\n@sheet final \"Final\"\n@block D1 csv\nfinal\n@end\n@extension recovery@1 \"final\"\npayload\n@end\n";
        let document = parse(source);
        assert!(document.has_non_formula_errors());

        let workbook = document.workbook.as_ref().expect("recovered workbook");
        assert_eq!(
            workbook
                .sheets
                .iter()
                .map(|sheet| sheet.id.as_str())
                .collect::<Vec<_>>(),
            ["first", "final"],
        );
        assert!(matches!(
            workbook.sheets[0].items.as_slice(),
            [SheetItem::Block(_)]
        ));
        assert!(matches!(
            workbook.sheets[1].items.as_slice(),
            [SheetItem::Block(_), SheetItem::Extension(_)]
        ));
        assert!(workbook.styles.is_empty());
        assert!(workbook.names.is_empty());
        assert_eq!(workbook.extensions.len(), 1);
        assert!(workbook.extension_instances.is_empty());
        assert_eq!(document.source_map.sheets().len(), 5);
        assert_eq!(document.source_map.csv_blocks().len(), 5);
        assert_eq!(document.source_map.extensions().len(), 4);

        let duplicates = document
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code.as_str() == "MS1301")
            .collect::<Vec<_>>();
        assert_eq!(duplicates.len(), 2, "{duplicates:?}");
        for duplicate in duplicates {
            assert_eq!(duplicate.related.len(), 1);
            assert_eq!(
                span_bytes(source, duplicate.related[0].span.span),
                b"first",
                "every rejected duplicate must relate to the accepted declaration",
            );
        }
    }

    #[test]
    fn canonicalization_is_idempotent_and_normalizes_crlf() {
        let source = b"#!marksheet 0.1\r\n@sheet s \"Sheet\"\r\n\r\n@block a1 csv\r\n\"a,b\",true\r\n@end\r\n";
        let document = parse(source);
        assert!(!document.has_errors());
        let once = canonicalize(&document).unwrap();
        assert!(!once.contains(&b'\r'));
        let twice = canonicalize(&parse(&once)).unwrap();
        assert_eq!(once, twice);
    }

    #[test]
    fn lossless_access_is_byte_identical_even_for_invalid_input() {
        let source = b"\xef\xbb\xbf#!marksheet 0.1\r\n\xff";
        let document = parse(source);
        assert_eq!(document.source_bytes(), source);
        assert!(document.has_errors());
    }

    #[test]
    fn lone_carriage_return_line_endings_are_rejected_without_losing_bytes() {
        let source = b"#!marksheet 0.1\r@sheet s \"Sheet\"\r";
        let document = parse(source);
        let codes: Vec<_> = document
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code.as_str())
            .collect();
        assert_eq!(codes, ["MS1004", "MS1004"]);
        assert_eq!(document.source_bytes(), source);
        assert!(
            canonicalize(&document).is_err(),
            "CR-only line endings must not be rewritten implicitly"
        );
    }

    #[test]
    fn a_bare_carriage_return_inside_a_quoted_csv_field_is_rejected() {
        let source =
            b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@block A1 csv\n\"first\rsecond\"\n@end\n";
        let document = parse(source);
        let codes: Vec<_> = document
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code.as_str())
            .collect();
        assert_eq!(codes, ["MS1102"]);
        assert_eq!(document.source_bytes(), source);
        assert!(canonicalize(&document).is_err());
    }

    /// SPEC section 17 requires an unknown payload byte to survive intact and
    /// SPEC section 18 item 12 normalizes only CRLF inside a payload, so a lone
    /// carriage return there is opaque data rather than a line-ending error.
    #[test]
    fn a_lone_carriage_return_inside_an_extension_payload_is_opaque_data() {
        let source = b"#!marksheet 0.1\n@use vendor@1\n\n@sheet s \"Sheet\"\n@extension vendor@1 \"x\"\nline1\rline2\r\nline3\n@end\n";
        let options = ParseOptions {
            supported_extensions: vec!["vendor@1".to_owned()],
        };
        let document = parse_with_options(source, &options);
        assert!(
            document.diagnostics.is_empty(),
            "{:?}",
            document
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(document.source_bytes(), source);
        let canonical = canonicalize(&document).expect("an opaque payload byte is not an error");
        assert_eq!(
            canonical,
            b"#!marksheet 0.1\n@use vendor@1\n\n@sheet s \"Sheet\"\n@extension vendor@1 \"x\"\nline1\rline2\nline3\n@end\n"
                .to_vec(),
            "canonical output must normalize payload CRLF to LF and keep the lone CR"
        );
        assert_eq!(
            canonicalize(&parse_with_options(&canonical, &options))
                .expect("canonical output must canonicalize again"),
            canonical,
            "a preserved payload carriage return must keep canonicalization idempotent"
        );
    }

    #[test]
    fn empty_bare_csv_is_invalid_so_it_does_not_mean_an_authored_blank_cell() {
        let codes: Vec<_> = parse(b"")
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code.as_str().to_owned())
            .collect();
        assert_eq!(codes, ["MS1101"]);
    }

    #[test]
    fn bare_csv_lowers_to_one_implicit_sheet_and_unnamed_a1_block() {
        let source = b"Name,Amount\r\nRent,1500\r\n";
        let document = parse(source);
        assert!(document.is_bare_csv());
        assert_eq!(document.source_form(), SourceForm::BareCsv);
        assert!(document.cst.is_bare_csv());
        assert!(!document.has_errors(), "{:?}", document.diagnostics);
        assert_eq!(
            document.source_bytes(),
            source,
            "lossless bytes must not change"
        );

        let workbook = document.workbook.as_ref().expect("valid bare workbook");
        assert_eq!(workbook.sheets.len(), 1);
        let sheet = &workbook.sheets[0];
        assert_eq!(sheet.id.as_str(), BARE_CSV_SHEET_ID);
        assert_eq!(sheet.label, BARE_CSV_SHEET_LABEL);
        assert_eq!(sheet.origin, None, "there is no authored @sheet span");
        let [SheetItem::Block(block)] = sheet.items.as_slice() else {
            panic!("bare CSV must be an unnamed block, never an inferred table");
        };
        assert_eq!(
            block.anchor,
            Coordinate::parse(BARE_CSV_BLOCK_ANCHOR).unwrap()
        );
        assert!(matches!(block.cells[0][0].value, Value::Text(ref value) if value == "Name"));
        assert!(matches!(
            block.cells[1][1].value,
            Value::Number(value) if value.to_bits() == 1500.0_f64.to_bits()
        ));

        let canonical = canonicalize(&document).expect("valid bare CSV formats as bare CSV");
        assert_eq!(canonical, b"Name,Amount\nRent,1500\n");
        let reparsed = parse(&canonical);
        assert!(reparsed.is_bare_csv());
        assert_eq!(canonicalize(&reparsed).unwrap(), canonical);
    }

    #[test]
    fn bare_csv_handles_lf_multiline_fields_and_formulas() {
        let source = b"Name,Formula\n\"multi\nline\",\"=SUM(A1,1)\"\n";
        let document = parse(source);
        assert!(document.is_bare_csv());
        assert!(!document.has_errors(), "{:?}", document.diagnostics);

        let workbook = document.workbook.as_ref().expect("valid bare workbook");
        let SheetItem::Block(block) = &workbook.sheets[0].items[0] else {
            panic!("bare CSV must lower as a block");
        };
        assert!(
            matches!(block.cells[1][0].value, Value::Text(ref value) if value == "multi\nline")
        );
        assert!(
            matches!(block.cells[1][1].value, Value::Formula(ref formula) if formula.as_str() == "=SUM(A1,1)")
        );
    }

    #[test]
    fn marker_content_selects_rich_grammar_but_other_directive_like_csv_is_bare() {
        let rich = parse(b"#!marksheet not-a-version\n");
        assert!(!rich.is_bare_csv());
        assert!(rich.has_errors(), "the marker must not fall through to CSV");

        let directive_like = parse(b"@sheet main Main\n");
        assert!(directive_like.is_bare_csv());
        assert!(
            !directive_like.has_errors(),
            "{:?}",
            directive_like.diagnostics
        );
        let SheetItem::Block(block) = &directive_like.workbook.as_ref().unwrap().sheets[0].items[0]
        else {
            panic!("directive-like CSV data must not become a directive");
        };
        assert!(
            matches!(block.cells[0][0].value, Value::Text(ref value) if value == "@sheet main Main")
        );

        let bom_rich = parse(b"\xef\xbb\xbf#!marksheet 0.1\n@sheet s \"S\"\n");
        assert!(!bom_rich.is_bare_csv());
        assert!(
            bom_rich
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code.as_str() == "MS1002"),
            "a BOM before a marker remains diagnosed as attempted rich source"
        );
    }

    #[test]
    fn bare_csv_source_map_locates_cells_without_inventing_directive_spans() {
        let source = b"first,second\nthird,fourth\n";
        let document = parse(source);
        let map = &document.source_map;
        let sheet = SheetId::parse(BARE_CSV_SHEET_ID).unwrap();
        let b2 = map.cell(&sheet, Coordinate::parse("B2").unwrap()).unwrap();
        assert_eq!(span_bytes(source, b2.field), b"fourth");
        assert_eq!(span_bytes(source, b2.record), b"third,fourth");
        assert_eq!(
            b2.container,
            ByteSpan::try_new(0, source.len() as u64).unwrap()
        );
        assert!(map.sheet(&sheet).is_none());
        assert!(map.sheets().is_empty());
        assert!(map.directives().is_empty());
        assert!(map.csv_blocks().is_empty());
        assert_eq!(map.bare_csv().unwrap().payload, b2.container);
        assert_eq!(map.top_level_insertion(), None);
    }

    #[test]
    fn bare_csv_promotion_wraps_without_implicit_canonicalization() {
        let source = b"@end\r\nvalue";
        let document = parse(source);
        assert_eq!(canonicalize(&document).unwrap(), b"@end\nvalue\n");
        let promoted = promote_bare_csv(&document).expect("valid bare CSV promotes");
        assert_eq!(
            promoted,
            b"#!marksheet 0.1\n@sheet sheet1 \"Sheet 1\"\n@block A1 csv\n\"@end\"\r\nvalue\n@end\n"
        );
        let promoted_document = parse(&promoted);
        assert!(!promoted_document.is_bare_csv());
        assert!(
            !promoted_document.has_errors(),
            "{:?}",
            promoted_document.diagnostics
        );

        let rich = parse(b"#!marksheet 0.1\n@sheet s \"S\"\n");
        assert_eq!(
            promote_bare_csv(&rich),
            Err(PromoteBareCsvError::NotBareCsv)
        );
        assert_eq!(
            promote_bare_csv(&parse(b"")),
            Err(PromoteBareCsvError::InvalidDocument)
        );
    }

    #[test]
    fn table_column_fill_requires_at_least_one_data_row() {
        let source = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@table empty A1 csv\nValue\n@end\n@fill empty[Value] =1\n";
        let document = parse(source);
        let codes: Vec<_> = document
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code.as_str())
            .collect();
        assert_eq!(codes, ["MS2102"]);
    }

    #[test]
    fn structured_header_closing_brackets_must_be_escaped() {
        let valid = b"#!marksheet 0.1\n@name selected = costs[A]]B]\n@sheet s \"Sheet\"\n@table costs A1 csv\nA]B\nvalue\n@end\n";
        let valid_document = parse(valid);
        assert!(
            !valid_document.has_errors(),
            "{:?}",
            valid_document.diagnostics
        );
        assert_eq!(
            valid_document
                .workbook
                .as_ref()
                .expect("valid workbook")
                .names
                .len(),
            1
        );

        let invalid = b"#!marksheet 0.1\n@name selected = costs[A]B]\n@sheet s \"Sheet\"\n@table costs A1 csv\nA]B\nvalue\n@end\n";
        let invalid_document = parse(invalid);
        let codes: Vec<_> = invalid_document
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code.as_str())
            .collect();
        assert_eq!(codes, ["MS2101"]);
    }

    #[test]
    fn outer_separators_are_spaces_but_formula_and_structured_headers_keep_tabs() {
        let source = b"#!marksheet 0.1\n@style bold bold=true\n@name selected = costs[Unit\tCost]\n@sheet s \"Sheet\"\n@table costs A1 csv\nUnit\tCost,Other\n,\n@end\n@fill costs[Unit\tCost] =\t1\n@apply costs[Unit\tCost] bold\n";
        let document = parse(source);
        assert!(!document.has_errors(), "{:?}", document.diagnostics);
        let workbook = document.workbook.as_ref().expect("valid workbook");
        assert_eq!(workbook.names.len(), 1);
        assert_eq!(workbook.sheets[0].items.len(), 3);
    }

    #[test]
    fn trailing_tab_after_a_name_target_is_structural_not_unresolved() {
        let source = b"#!marksheet 0.1\n@name selected = s!A1\t\n@sheet s \"Sheet\"\n";
        let document = parse(source);
        let codes: Vec<_> = document
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code.as_str())
            .collect();
        assert_eq!(codes, ["MS1101"]);
    }

    #[test]
    fn trailing_tabs_are_rejected_after_json_strings_and_numbers() {
        for source in [
            b"#!marksheet 0.1\n@book locale=\"en-US\"\t\n@sheet s \"Sheet\"\n".as_slice(),
            b"#!marksheet 0.1\n@style body font-size=12\t\n@sheet s \"Sheet\"\n".as_slice(),
        ] {
            let document = parse(source);
            assert!(document.has_errors(), "accepted trailing tab: {source:?}");
        }
    }

    #[test]
    fn malformed_csv_headers_recover_through_end_without_semantic_leak() {
        let cases = [
            (
                b"#!marksheet 0.1\n@sheet s \"S\"\n@block A1\tcsv\n@sheet leaked Leaked\n@end\n".as_slice(),
                ["MS1101"].as_slice(),
            ),
            (
                b"#!marksheet 0.1\n@sheet s \"S\"\n@block\tA1 csv\n@sheet leaked Leaked\n@end\n".as_slice(),
                ["MS1202"].as_slice(),
            ),
            (
                b"#!marksheet 0.1\n@sheet s \"S\"\n@table costs C1\tcsv\nCost\n@end\n".as_slice(),
                ["MS1101"].as_slice(),
            ),
            (
                b"#!marksheet 0.1\n@sheet s \"S\"\n@table\tcosts C1 csv\nCost\n@end\n".as_slice(),
                ["MS1201"].as_slice(),
            ),
            (
                b"#!marksheet 0.1\n@sheet s \"S\"\n@block A1 csv\t\nbody\n@end\n".as_slice(),
                ["MS1101"].as_slice(),
            ),
            (
                b"#!marksheet 0.1\n@sheet s \"S\"\n@table costs C1 csv\t\nCost\n@end\n".as_slice(),
                ["MS1101"].as_slice(),
            ),
            (
                b"#!marksheet 0.1\n@sheet s \"S\"\n@block A1 csv\t\n\"unterminated\n@sheet leaked Leaked\n@end\n".as_slice(),
                ["MS1102", "MS1101"].as_slice(),
            ),
            (
                b"#!marksheet 0.1\n@sheet s \"S\"\n@table costs C1 csv\t\n\"unterminated\n@sheet leaked Leaked\n@end\n".as_slice(),
                ["MS1102", "MS1101"].as_slice(),
            ),
        ];
        for (source, expected_codes) in cases {
            let document = parse(source);
            let codes: Vec<_> = document
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code.as_str())
                .collect();
            assert_eq!(codes, expected_codes, "source: {source:?}");
            let workbook = document.workbook.as_ref().expect("recovered workbook");
            assert_eq!(workbook.sheets.len(), 1, "source: {source:?}");
            assert_eq!(workbook.sheets[0].id.as_str(), "s");
            assert!(workbook.sheets[0].items.is_empty());
        }
    }

    #[test]
    fn malformed_csv_headers_use_exact_end_recovery_with_precise_diagnostics() {
        let cases = [
            (
                b"@block\tA1 csv\n@sheet ghost Ghost\n@end\n".as_slice(),
                "MS1202",
                false,
            ),
            (
                b"@table\tcosts A1 csv\n@sheet ghost Ghost\n@end\n".as_slice(),
                "MS1201",
                false,
            ),
            (
                b"@block A1 csv\t\n@sheet ghost Ghost\n@end\n".as_slice(),
                "MS1101",
                false,
            ),
            (
                b"@table costs A1 csv\t\n@sheet ghost Ghost\n@end\n".as_slice(),
                "MS1101",
                false,
            ),
            (
                b"@block A1 csv\t\n\"unterminated\n@sheet ghost Ghost\n@end\n".as_slice(),
                "MS1101",
                true,
            ),
            (
                b"@table costs A1 csv\t\n\"unterminated\n@sheet ghost Ghost\n@end\n".as_slice(),
                "MS1101",
                true,
            ),
        ];

        for (header, header_code, has_malformed_csv) in cases {
            assert_exact_csv_recovery(header, header_code, has_malformed_csv);
        }
    }

    fn assert_exact_csv_recovery(header: &[u8], header_code: &str, has_malformed_csv: bool) {
        let mut source = b"#!marksheet 0.1\n@sheet s \"S\"\n".to_vec();
        let header_start = source.len();
        source.extend_from_slice(header);
        let document = parse(&source);
        let cst::Node::CsvBlock(csv) = &document.cst.nodes[2] else {
            panic!("recognized header must own one CSV recovery block: {source:?}");
        };
        let terminator = csv.terminator.expect("recovery must retain @end");
        assert_eq!(&source[terminator.content.range()], b"@end");
        assert_eq!(csv.body.end, terminator.span.start);
        assert!(
            source[csv.body.range()]
                .windows(b"@sheet ghost".len())
                .any(|window| window == b"@sheet ghost"),
            "directive-looking body text must remain inside CSV recovery"
        );
        assert_eq!(
            document.cst.nodes.len(),
            3,
            "no body line may leak as a node"
        );

        let workbook = document.workbook.as_ref().expect("recovered workbook");
        assert_eq!(
            workbook.sheets.len(),
            1,
            "body must not create a ghost sheet"
        );
        assert_eq!(workbook.sheets[0].id.as_str(), "s");
        assert!(workbook.sheets[0].items.is_empty());
        assert_header_diagnostic_span(&document, &source, header, header_start, header_code);

        let csv_diagnostics = document
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code.as_str() == "MS1102")
            .collect::<Vec<_>>();
        assert_eq!(csv_diagnostics.len(), usize::from(has_malformed_csv));
        if let [diagnostic] = csv_diagnostics.as_slice() {
            assert_eq!(
                (
                    usize::try_from(diagnostic.primary.span.start).unwrap(),
                    usize::try_from(diagnostic.primary.span.end).unwrap(),
                ),
                (csv.body.start, csv.body.end),
                "malformed CSV must retain its normalized body span"
            );
        }
    }

    fn assert_header_diagnostic_span(
        document: &ParsedDocument,
        source: &[u8],
        header: &[u8],
        header_start: usize,
        header_code: &str,
    ) {
        let header_end = header_start + header.iter().position(|byte| *byte == b'\n').unwrap();
        let expected_span = if header_code == "MS1101" {
            (
                header_start + header[1..].iter().position(|byte| *byte == b' ').unwrap() + 2,
                header_end,
            )
        } else {
            let argument_start =
                header_start + header[1..].iter().position(|byte| *byte == b'\t').unwrap() + 1;
            let token_end = argument_start
                + source[argument_start..header_end]
                    .iter()
                    .position(|byte| *byte == b' ')
                    .unwrap();
            (argument_start, token_end)
        };
        let diagnostic = document
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code.as_str() == header_code)
            .expect("header diagnostic");
        assert_eq!(
            (
                usize::try_from(diagnostic.primary.span.start).unwrap(),
                usize::try_from(diagnostic.primary.span.end).unwrap(),
            ),
            expected_span,
            "header diagnostic span for {header:?}"
        );
    }

    #[test]
    fn whitespace_invalid_names_and_styles_reserve_identifiers() {
        let name = parse(b"#!marksheet 0.1\n@name n = s!A1\t\n@name n = s!A1\n@sheet s \"S\"\n");
        assert_eq!(
            name.diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code.as_str())
                .collect::<Vec<_>>(),
            ["MS1101", "MS1301"]
        );
        assert!(name.workbook.as_ref().unwrap().names.is_empty());

        let style =
            parse(b"#!marksheet 0.1\n@style x bold=\ttrue\n@style x bold=true\n@sheet s \"S\"\n");
        assert_eq!(
            style
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code.as_str())
                .collect::<Vec<_>>(),
            ["MS1101", "MS1301"]
        );
        assert!(style.workbook.as_ref().unwrap().styles.is_empty());
    }

    #[test]
    fn malformed_book_tab_keeps_its_origin_and_default_settings() {
        let source = b"#!marksheet 0.1\n@book\tlocale=\"x\"\n@sheet s \"S\"\n";
        let document = parse(source);
        assert_eq!(
            document
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code.as_str())
                .collect::<Vec<_>>(),
            ["MS1101"]
        );
        let workbook = document.workbook.as_ref().expect("recovered workbook");
        let origin = workbook.book_origin.expect("book origin is retained");
        assert_eq!(span_bytes(source, origin.span), b"@book\tlocale=\"x\"\n");
        assert_eq!(workbook.settings.locale, "en-US");
    }

    #[test]
    fn malformed_book_tab_recovers_later_space_separated_properties() {
        let source = b"#!marksheet 0.1\n@book\tlocale=\"x\" timezone=\"Mars\"\n@sheet s \"S\"\n";
        let document = parse(source);
        assert_eq!(
            document
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code.as_str())
                .collect::<Vec<_>>(),
            ["MS1101"]
        );
        let workbook = document.workbook.as_ref().expect("recovered workbook");
        assert_eq!(workbook.settings.locale, "en-US");
        assert_eq!(workbook.settings.timezone, "Mars");
    }

    #[test]
    fn malformed_book_property_value_rejects_the_whole_property_list() {
        for source in [
            b"#!marksheet 0.1\n@book timezone=\"Mars\" \tlocale=\"unterminated\n@sheet s \"S\"\n"
                .as_slice(),
            b"#!marksheet 0.1\n@book timezone=\"Mars\" \tlocale=\"\\q\"\n@sheet s \"S\"\n"
                .as_slice(),
            b"#!marksheet 0.1\n@book timezone=\"Mars\" \tlocale=\"\\ud800\"\n@sheet s \"S\"\n"
                .as_slice(),
            b"#!marksheet 0.1\n@book timezone=\"Mars\" \tlocale=\"\\udc00\"\n@sheet s \"S\"\n"
                .as_slice(),
        ] {
            let document = parse(source);
            assert_eq!(
                document
                    .diagnostics
                    .iter()
                    .map(|diagnostic| diagnostic.code.as_str())
                    .collect::<Vec<_>>(),
                ["MS1101"]
            );
            let workbook = document.workbook.as_ref().expect("recovered workbook");
            assert_eq!(workbook.settings.locale, "en-US");
            assert_eq!(workbook.settings.timezone, "UTC");
        }
    }

    #[test]
    fn malformed_book_property_recovery_accepts_valid_surrogate_pairs() {
        let source = b"#!marksheet 0.1\n@book timezone=\"Mars\" \tlocale=\"\\ud800\\udc00\"\n@sheet s \"S\"\n";
        let document = parse(source);
        assert_eq!(
            document
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code.as_str())
                .collect::<Vec<_>>(),
            ["MS1101"]
        );
        let workbook = document.workbook.as_ref().expect("recovered workbook");
        assert_eq!(workbook.settings.locale, "en-US");
        assert_eq!(workbook.settings.timezone, "Mars");
    }

    #[test]
    fn canonical_fill_normalizes_spacing_around_an_escaped_structured_header() {
        let source = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@table t A1 csv\nA] B\n\n@end\n@fill t[A]] B]   = sum ( B2 )\n";
        let document = parse(source);
        assert!(!document.has_errors(), "{:?}", document.diagnostics);
        let canonical = canonicalize(&document).expect("valid fill must canonicalize");
        let rendered = String::from_utf8(canonical.clone()).expect("canonical output is UTF-8");
        assert!(
            rendered.contains("@fill t[A]] B] =SUM(B2)\n"),
            "directive spacing must be normalized around the escaped header, and the \
             formula after it canonicalized: {rendered}"
        );
        let reparsed = parse(&canonical);
        assert!(!reparsed.has_errors(), "{:?}", reparsed.diagnostics);
        assert_eq!(
            canonicalize(&reparsed).expect("canonical output must canonicalize again"),
            canonical
        );
    }

    #[test]
    fn canonical_directives_keep_spaces_inside_an_escaped_structured_header() {
        let source = b"#!marksheet 0.1\n@style bold bold=true\n@sheet s \"Sheet\"\n@table t A1 csv\nA]  B\n\n@end\n@fill t[A]]  B] =1\n@apply t[A]]  B] bold\n";
        let document = parse(source);
        assert!(!document.has_errors(), "{:?}", document.diagnostics);
        let canonical = canonicalize(&document).expect("valid directives must canonicalize");
        let rendered = String::from_utf8(canonical.clone()).expect("canonical output is UTF-8");
        assert!(
            rendered.contains("@fill t[A]]  B] =1\n")
                && rendered.contains("@apply t[A]]  B] bold\n"),
            "a header space must survive canonicalization: {rendered}"
        );
        let reparsed = parse(&canonical);
        assert!(!reparsed.has_errors(), "{:?}", reparsed.diagnostics);
        assert_eq!(
            canonicalize(&reparsed).expect("canonical output must canonicalize again"),
            canonical
        );
    }

    #[test]
    fn fill_formula_text_stays_opaque_when_the_target_is_split() {
        // Splitting a `@fill` target must not scan the formula that follows it:
        // a formula the formula parser rejects is that parser's business, and
        // must never surface as a tokenizer-level rejection of the directive.
        let source =
            b"#!marksheet 0.1\n\n@sheet s \"S\"\n\n@block A1 csv\n,\n@end\n\n@fill B1 =\"unterminated\n";
        let document = parse(source);
        assert_eq!(document.diagnostics.len(), 1, "{:?}", document.diagnostics);
        assert_eq!(document.diagnostics[0].code.as_str(), "MS2202");
        assert!(document.has_formula_errors());
        assert!(!document.has_non_formula_errors());
        assert_eq!(document.source_bytes(), source);
        assert!(
            canonicalize(&document).is_err(),
            "an unparsable formula must never be rewritten"
        );
    }

    #[test]
    fn canonical_quoted_arguments_are_not_split_on_an_embedded_equals() {
        let source = b"#!marksheet 0.1\n@sheet s \"a=\\u0041\"\n";
        let document = parse(source);
        assert!(!document.has_errors(), "{:?}", document.diagnostics);
        assert_eq!(
            canonicalize(&document).expect("valid sheet label must canonicalize"),
            b"#!marksheet 0.1\n\n@sheet s \"a=A\"\n"
        );
    }

    #[test]
    fn table_apply_resolves_forward_only_within_its_sheet() {
        let forward = b"#!marksheet 0.1\n@style header bold=true\n@sheet s \"Sheet\"\n@apply future[Value] header\n@table future A1 csv\nValue\nitem\n@end\n";
        let forward_document = parse(forward);
        assert!(
            !forward_document.has_errors(),
            "{:?}",
            forward_document.diagnostics
        );

        let cross_sheet = b"#!marksheet 0.1\n@style header bold=true\n@sheet first \"First\"\n@table owned A1 csv\nValue\nitem\n@end\n@sheet second \"Second\"\n@apply owned[Value] header\n";
        let cross_sheet_document = parse(cross_sheet);
        let codes: Vec<_> = cross_sheet_document
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code.as_str())
            .collect();
        assert_eq!(codes, ["MS2102"]);
    }

    #[test]
    fn canonical_geometry_normalizes_column_case_and_range_direction() {
        let source =
            b"#!marksheet 0.1\n\n@sheet s \"Sheet\"\n@column a:d width=12\n@row 3:1 height=18\n";
        let once = canonicalize(&parse(source)).expect("valid geometry");
        assert!(String::from_utf8_lossy(&once).contains("@column A:D width=12\n"));
        assert!(String::from_utf8_lossy(&once).contains("@row 1:3 height=18\n"));
        assert_eq!(canonicalize(&parse(&once)).unwrap(), once);
    }

    #[test]
    fn row_geometry_rejects_leading_zeroes() {
        let document = parse(b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@row 01:2 height=10\n");
        assert_eq!(document.diagnostics[0].code.as_str(), "MS1202");
    }

    #[test]
    fn directive_numbers_require_json_number_grammar() {
        for invalid in [".5", "1.", "+1", "01"] {
            let source =
                format!("#!marksheet 0.1\n@style bad font-size={invalid}\n@sheet s \"Sheet\"\n");
            assert!(
                parse(source.as_bytes()).has_errors(),
                "accepted invalid numeric spelling {invalid}"
            );
        }

        for directive in [
            "@column A width=.5",
            "@row 1 height=1.",
            "@row 1 height=+1",
            "@column A width=01",
        ] {
            let source = format!("#!marksheet 0.1\n@sheet s \"Sheet\"\n{directive}\n");
            let document = parse(source.as_bytes());
            assert_eq!(
                document.diagnostics[0].code.as_str(),
                "MS2201",
                "accepted invalid directive {directive}"
            );
        }
    }

    #[test]
    fn currency_styles_require_codes_from_the_frozen_iso_4217_snapshot() {
        let valid = parse(
            b"#!marksheet 0.1\n@style usd number=currency currency=\"USD\"\n@style bgn number=currency currency=\"BGN\"\n@style xcg number=currency currency=\"XCG\"\n@style zwg number=currency currency=\"ZWG\"\n@style xts number=currency currency=\"XTS\"\n@style no_currency number=currency currency=\"XXX\"\n@sheet s \"Sheet\"\n",
        );
        assert!(!valid.has_errors(), "{:#?}", valid.diagnostics);

        for code in ["CNH", "ZZZ", "usd", "US", "USDD"] {
            let source = format!(
                "#!marksheet 0.1\n@style bad number=currency currency=\"{code}\"\n@sheet s \"Sheet\"\n"
            );
            let document = parse(source.as_bytes());
            let codes = document
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code.as_str())
                .collect::<Vec<_>>();
            assert_eq!(codes, ["MS2201", "MS2201"], "accepted {code}");
            assert!(
                document
                    .workbook
                    .as_ref()
                    .is_some_and(|workbook| { workbook.styles[0].properties.currency.is_none() })
            );
        }
    }

    #[test]
    fn boolean_literals_are_reserved_name_identifiers() {
        for reserved in ["true", "false"] {
            let source = format!(
                "#!marksheet 0.1\n@name {reserved} = sheet!A1\n@sheet sheet \"Sheet\"\n@block A1 csv\nvalue\n@end\n"
            );
            let document = parse(source.as_bytes());
            let codes: Vec<_> = document
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code.as_str())
                .collect();
            assert_eq!(codes, ["MS1201"], "accepted reserved name {reserved}");
            assert!(
                document
                    .workbook
                    .as_ref()
                    .is_some_and(|workbook| workbook.names.is_empty()),
                "reserved name escaped into the workbook model"
            );
        }
    }

    #[test]
    fn named_cells_remain_distinct_from_single_cell_ranges() {
        let source = b"#!marksheet 0.1\n@name scalar = summary!B2\n@name range = summary!B2:B2\n@sheet summary \"Summary\"\n@block A1 csv\nvalue\n@end\n";
        let document = parse(source);
        assert!(!document.has_errors(), "{:?}", document.diagnostics);

        let workbook = document.workbook.expect("valid workbook");
        assert_eq!(workbook.names.len(), 2);
        assert!(matches!(
            &workbook.names[0].target,
            NameTarget::Cell(cell)
                if cell.sheet == SheetId::parse("summary").unwrap()
                    && cell.coordinate == Coordinate::parse("B2").unwrap()
        ));
        assert!(matches!(
            &workbook.names[1].target,
            NameTarget::Range(range)
                if range.sheet == SheetId::parse("summary").unwrap()
                    && range.range.start == Coordinate::parse("B2").unwrap()
                    && range.range.end == Coordinate::parse("B2").unwrap()
        ));
    }

    #[test]
    fn outer_scalar_numbers_use_canonical_exponents_and_signed_zero() {
        let source = b"#!marksheet 0.1\n\n@sheet s \"Sheet\"\n@block A1 csv\n1e+20,0.0000001,-0.0,6e4,1.5E5,2e3,0.32,1e21,15e-8\n@end\n";
        let once = canonicalize(&parse(source)).expect("valid numeric scalars");
        assert!(
            String::from_utf8_lossy(&once)
                .contains("100000000000000000000,1e-7,-0,60000,150000,2000,0.32,1e21,1.5e-7\n")
        );
        assert_eq!(canonicalize(&parse(&once)).unwrap(), once);
    }

    #[test]
    fn pipe_blocks_are_valid_and_canonicalize_with_pipe_quoting() {
        let source =
            b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@block a1 pipe\nfirst|\"north|west\"\n@end\n";
        let document = parse(source);
        assert!(!document.has_errors(), "{:?}", document.diagnostics);
        let canonical = canonicalize(&document).expect("pipe document canonicalizes");
        assert_eq!(
            canonical,
            b"#!marksheet 0.1\n\n@sheet s \"Sheet\"\n@block A1 pipe\nfirst|\"north|west\"\n@end\n"
        );
        assert_eq!(canonicalize(&parse(&canonical)).unwrap(), canonical);
    }

    #[test]
    fn source_map_tracks_exact_authored_spans_including_multiline_csv() {
        let source = b"#!marksheet 0.1\n@style money number=currency currency=\"USD\"\n@name later = sheet!B2\n@sheet sheet \"Quarterly report\"\n@block B2 csv\n\"two, fields\",\"multi\nline\"\n@end\n@table costs G1 csv\nCost,Other\n,\n@end\n@fill costs[Cost] =[@Cost]*2\n@apply costs[Cost] money\n";
        let document = parse(source);
        let map = &document.source_map;
        let sheet = SheetId::parse("sheet").unwrap();

        let b2 = map.cell(&sheet, Coordinate::parse("B2").unwrap()).unwrap();
        assert_eq!(span_bytes(source, b2.field), b"\"two, fields\"");
        let c2 = map.cell(&sheet, Coordinate::parse("C2").unwrap()).unwrap();
        assert_eq!(span_bytes(source, c2.field), b"\"multi\nline\"");
        assert_eq!(
            span_bytes(source, c2.record),
            b"\"two, fields\",\"multi\nline\""
        );

        let sheet_location = map.sheet(&sheet).unwrap();
        assert_eq!(span_bytes(source, sheet_location.id.unwrap()), b"sheet");
        assert_eq!(
            span_bytes(source, sheet_location.label.unwrap()),
            b"\"Quarterly report\""
        );
        assert_eq!(
            map.top_level_insertion(),
            Some(ByteSpan::empty(offset(source, b"@sheet sheet")))
        );
        assert_eq!(
            map.sheet_insertion(&sheet),
            Some(ByteSpan::empty(source.len() as u64))
        );

        let named = map.name(&NameId::parse("later").unwrap()).unwrap();
        assert_eq!(span_bytes(source, named.id.unwrap()), b"later");
        assert_eq!(span_bytes(source, named.target.unwrap()), b"sheet!B2");
        let style = map.style(&StyleId::parse("money").unwrap()).unwrap();
        assert_eq!(span_bytes(source, style.id.unwrap()), b"money");

        let table = map
            .table(&marksheet_model::TableId::parse("costs").unwrap())
            .unwrap();
        assert_eq!(span_bytes(source, table.anchor.unwrap()), b"G1");
        assert_eq!(span_bytes(source, table.terminator.unwrap()), b"@end\n");
        assert_eq!(
            table.insertion,
            Some(ByteSpan::empty(offset(source, b"@end\n@fill costs")))
        );

        assert_eq!(map.fills().len(), 1);
        assert_eq!(
            span_bytes(source, map.fills()[0].target.unwrap()),
            b"costs[Cost]"
        );
        assert_eq!(
            span_bytes(source, map.fills()[0].formula.unwrap()),
            b"=[@Cost]*2"
        );
        assert_eq!(map.applies()[0].styles.len(), 1);
        assert_eq!(
            span_bytes(source, map.applies()[0].target.unwrap()),
            b"costs[Cost]"
        );
        assert_eq!(span_bytes(source, map.applies()[0].styles[0]), b"money");
    }

    #[test]
    fn source_map_keeps_only_lowerer_admitted_sheet_scopes() {
        let source = b"#!marksheet 0.1\n@sheet same \"First\"\n@block A1 csv\nvalue\n@end\n@sheet bare Bare\n@block B1 csv\nignored\n@end\n@sheet extra \"Extra\" trailing\n@block C1 csv\nignored\n@end\n@sheet tab \"Tab\"\t\n@block D1 csv\nignored\n@end\n@sheet same \"Second\"\n@block E1 csv\nignored\n@end\n@sheet \"quoted\" \"Quoted\"\n@block F1 csv\nignored\n@end\n@sheet Bad \"Invalid\"\n@block G1 csv\nignored\n@end\n@sheet malformed \"Malformed\n@block H1 csv\nignored\n@end\n@sheet final \"Final\"\n@block I1 csv\nfinal\n@end\n";
        let document = parse(source);
        assert!(document.has_non_formula_errors());
        let map = &document.source_map;
        let sheet = SheetId::parse("same").unwrap();
        let bare_sheet = SheetId::parse("bare").unwrap();
        let extra_sheet = SheetId::parse("extra").unwrap();
        let tab_sheet = SheetId::parse("tab").unwrap();
        let quoted_sheet = SheetId::parse("quoted").unwrap();
        let invalid_sheet = SheetId::parse("bad").unwrap();
        let malformed_sheet = SheetId::parse("malformed").unwrap();
        let final_sheet = SheetId::parse("final").unwrap();

        // The ordered collections preserve every occurrence, but only the
        // first `same` declaration and the final declaration establish
        // semantic SourceMap scopes. Each rejected @sheet is a hard boundary,
        // so its block cannot leak into the preceding accepted scope.
        assert_eq!(map.sheets().len(), 9);
        assert_eq!(map.csv_blocks().len(), 9);
        assert_eq!(
            span_bytes(source, map.sheet(&sheet).unwrap().label.unwrap()),
            b"\"First\""
        );
        assert!(map.cell(&sheet, Coordinate::parse("A1").unwrap()).is_some());
        for coordinate in ["B1", "C1", "D1", "E1", "F1", "G1", "H1"] {
            assert!(
                map.cell(&sheet, Coordinate::parse(coordinate).unwrap())
                    .is_none(),
                "rejected sheet payload {coordinate} must not be mapped to the prior sheet"
            );
        }
        for (rejected_sheet, coordinate) in [
            (&bare_sheet, "B1"),
            (&extra_sheet, "C1"),
            (&tab_sheet, "D1"),
            (&quoted_sheet, "F1"),
            (&invalid_sheet, "G1"),
            (&malformed_sheet, "H1"),
        ] {
            assert!(map.sheet(rejected_sheet).is_none());
            assert!(
                map.cell(rejected_sheet, Coordinate::parse(coordinate).unwrap())
                    .is_none(),
                "rejected sheet {rejected_sheet} must not have keyed cells"
            );
        }
        assert!(
            map.cell(&final_sheet, Coordinate::parse("I1").unwrap())
                .is_some()
        );
        assert_eq!(
            map.sheet_insertion(&sheet),
            Some(ByteSpan::empty(offset(source, b"@sheet bare Bare")))
        );
        assert_eq!(
            map.sheet_insertion(&final_sheet),
            Some(ByteSpan::empty(source.len() as u64))
        );
    }

    #[test]
    fn source_map_preserves_opaque_extensions_and_crlf_trivia_after_utf8_recovery() {
        let source = b"#!marksheet 0.1\r\n# retained comment\r\n\r\n@extension charts@1 \"Revenue\"\r\nopaque\xffpayload\r\n@end\r\n";
        let document = parse(source);
        assert!(document.has_errors(), "invalid UTF-8 remains a diagnostic");

        let map = &document.source_map;
        assert_eq!(map.extensions().len(), 1);
        let extension = map.extensions()[0];
        assert_eq!(
            span_bytes(source, extension.payload),
            b"opaque\xffpayload\r\n"
        );
        assert_eq!(
            span_bytes(source, extension.terminator.unwrap()),
            b"@end\r\n"
        );
        assert_eq!(
            span_bytes(source, extension.span),
            &source[usize::try_from(offset(source, b"@extension charts")).unwrap()..]
        );

        assert_eq!(map.trivia().len(), 2);
        assert_eq!(map.trivia()[0].kind, TriviaKind::Comment);
        assert_eq!(
            span_bytes(source, map.trivia()[0].content),
            b"# retained comment"
        );
        assert_eq!(span_bytes(source, map.trivia()[0].newline), b"\r\n");
        assert_eq!(map.trivia()[1].kind, TriviaKind::Blank);
        assert_eq!(span_bytes(source, map.trivia()[1].line), b"\r\n");
    }

    #[test]
    fn source_map_exposes_unterminated_opaque_extension_without_inventing_end_span() {
        let source = b"#!marksheet 0.1\n@extension charts@1 \"Revenue\"\nopaque\n";
        let document = parse(source);
        let extension = document.source_map.extensions()[0];

        assert_eq!(extension.terminator, None);
        assert_eq!(span_bytes(source, extension.payload), b"opaque\n");
        assert_eq!(
            span_bytes(source, extension.span),
            &source[usize::try_from(offset(source, b"@extension charts")).unwrap()..]
        );
    }

    #[test]
    fn noncanonical_extension_majors_are_semantic_errors() {
        for source in [
            b"#!marksheet 0.1\n@use assertions@01\n@sheet s \"Sheet\"\n".as_slice(),
            b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@extension assertions@01 \"checks\"\n@end\n"
                .as_slice(),
        ] {
            let document = parse(source);
            assert_eq!(
                document
                    .diagnostics
                    .iter()
                    .map(|diagnostic| diagnostic.code.as_str())
                    .collect::<Vec<_>>(),
                ["MS1201"]
            );
            assert!(document.has_errors());
        }
    }

    #[test]
    fn syntax_limit_defaults_are_finite_and_legacy_wrappers_are_unbounded() {
        let defaults = SyntaxLimits::default();
        assert!(defaults.max_input_bytes.is_some());
        assert!(defaults.max_physical_lines.is_some());
        assert!(defaults.max_csv_field_bytes.is_some());
        assert!(defaults.max_csv_cells.is_some());
        assert!(defaults.max_diagnostics.is_some());
        assert_eq!(defaults.max_reservations_per_sheet, Some(100_000));

        let source = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@block A1 csv\n1,2\n@end\n";
        let options = ParseOptions::default();
        let legacy = parse_with_options(source, &options);
        let explicit = parse_with_options_and_limits(source, &options, &SyntaxLimits::unbounded());
        assert_eq!(legacy.source_bytes(), explicit.source_bytes());
        assert_eq!(legacy.cst, explicit.cst);
        assert_eq!(legacy.workbook, explicit.workbook);
        assert_eq!(legacy.diagnostics, explicit.diagnostics);
        assert_eq!(parse(source).workbook, legacy.workbook);
    }

    #[test]
    fn bare_source_form_survives_a_limit_that_omits_the_cst_payload() {
        let source = b"value";
        let limits = SyntaxLimits {
            max_input_bytes: Some(source.len() - 1),
            ..SyntaxLimits::unbounded()
        };
        let document = parse_with_options_and_limits(source, &ParseOptions::default(), &limits);
        assert!(document.resource_limit_exceeded());
        assert_eq!(document.source_form(), SourceForm::BareCsv);
        assert!(document.is_bare_csv());
        assert!(!document.cst.is_bare_csv());
        assert_eq!(document.source_map.bare_csv(), None);
    }

    #[test]
    fn default_reservation_limit_accepts_more_than_the_previous_linear_bound() {
        use std::fmt::Write as _;

        let mut source = String::from("#!marksheet 0.1\n@sheet s \"Sheet\"\n");
        for row in 1..=4_097 {
            writeln!(source, "@block A{row} csv\n{row}\n@end").unwrap();
        }

        let document = parse_with_options_and_limits(
            source.as_bytes(),
            &ParseOptions::default(),
            &SyntaxLimits::default(),
        );

        assert!(!document.resource_limit_exceeded());
        assert!(document.workbook.is_some());
        assert!(!document.has_errors(), "{:?}", document.diagnostics);
    }

    #[test]
    fn ordinary_ms1101_and_ms1102_diagnostics_are_not_resource_outcomes() {
        for (source, expected_code) in [
            (
                b"#!marksheet 0.1\nunexpected\n@sheet s \"Sheet\"\n".as_slice(),
                "MS1101",
            ),
            (
                b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@block A1 csv\nvalue\n".as_slice(),
                "MS1102",
            ),
        ] {
            let document = parse_with_options_and_limits(
                source,
                &ParseOptions::default(),
                &SyntaxLimits::default(),
            );

            assert!(
                document
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code.as_str() == expected_code)
            );
            assert!(!document.resource_limit_exceeded());
        }
    }

    #[test]
    fn input_and_physical_line_limits_fail_closed_before_scanning() {
        let source = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n";
        for limits in [
            SyntaxLimits {
                max_input_bytes: Some(source.len() - 1),
                ..SyntaxLimits::unbounded()
            },
            SyntaxLimits {
                max_physical_lines: Some(1),
                ..SyntaxLimits::unbounded()
            },
        ] {
            let document = parse_with_options_and_limits(source, &ParseOptions::default(), &limits);
            assert_eq!(document.source_bytes(), source);
            assert_eq!(document.cst.span, cst::Span::new(0, source.len()));
            assert!(document.cst.nodes.is_empty());
            assert!(document.source_map.directives().is_empty());
            assert!(document.workbook.is_none());
            assert_eq!(document.diagnostics.len(), 1);
            assert_eq!(document.diagnostics[0].code.as_str(), "MS1101");
            assert!(document.resource_limit_exceeded());
        }
    }

    #[test]
    fn oversized_multiline_csv_field_keeps_the_outer_block_container() {
        let source = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@block A1 csv\n\"abc\ndef\",2\n@end\n";
        let limits = SyntaxLimits {
            max_csv_field_bytes: Some(6),
            ..SyntaxLimits::unbounded()
        };
        let document = parse_with_options_and_limits(source, &ParseOptions::default(), &limits);

        assert_eq!(document.source_bytes(), source);
        assert!(document.workbook.is_none());
        assert_eq!(document.diagnostics.len(), 1);
        assert_eq!(document.diagnostics[0].code.as_str(), "MS1102");
        assert!(document.diagnostics[0].message.contains("raw bytes"));
        let cst::Node::CsvBlock(block) = &document.cst.nodes[2] else {
            panic!("expected retained CSV container");
        };
        assert!(
            block.records.is_empty(),
            "limited fields must not be decoded"
        );
        assert!(block.terminator.is_some());
        assert_eq!(&source[block.span.range()], &source[block.span.start..]);
        let mapped = &document.source_map.csv_blocks()[0];
        assert!(mapped.terminator.is_some());
        assert_eq!(span_bytes(source, mapped.span), &source[block.span.start..]);
    }

    #[test]
    fn aggregate_csv_cell_limit_keeps_the_terminator_without_partial_records() {
        let source = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@block A1 csv\na,b,c\n@end\n";
        let limits = SyntaxLimits {
            max_csv_cells: Some(2),
            ..SyntaxLimits::unbounded()
        };
        let document = parse_with_options_and_limits(source, &ParseOptions::default(), &limits);

        assert!(document.workbook.is_none());
        assert_eq!(document.diagnostics.len(), 1);
        assert_eq!(document.diagnostics[0].code.as_str(), "MS1102");
        assert!(document.diagnostics[0].message.contains("cell count"));
        let cst::Node::CsvBlock(block) = &document.cst.nodes[2] else {
            panic!("expected retained CSV container");
        };
        assert!(block.records.is_empty());
        assert!(block.terminator.is_some());
        assert_eq!(document.source_map.csv_blocks().len(), 1);
    }

    #[test]
    fn diagnostic_flood_uses_the_reserved_final_slot_for_a_marker() {
        let source = b"#!marksheet 0.1\nbad one\nbad two\nbad terminal\n@sheet suffix \"Suffix\"\n";
        let limits = SyntaxLimits {
            max_diagnostics: Some(3),
            ..SyntaxLimits::unbounded()
        };
        let document = parse_with_options_and_limits(source, &ParseOptions::default(), &limits);

        assert_eq!(document.source_bytes(), source);
        assert!(document.workbook.is_none());
        assert_eq!(document.diagnostics.len(), 3);
        assert_eq!(
            document.diagnostics.last().unwrap().message,
            "syntax diagnostic limit exceeded"
        );
        assert_eq!(document.diagnostics.last().unwrap().code.as_str(), "MS1101");
        assert_eq!(document.cst.span, cst::Span::new(0, source.len()));
        assert_eq!(document.cst.nodes.len(), 3);
        assert!(matches!(document.cst.nodes[0], cst::Node::Header(_)));
        assert!(matches!(document.cst.nodes[1], cst::Node::Recovery(_)));
        assert!(matches!(document.cst.nodes[2], cst::Node::Recovery(_)));
        assert_eq!(
            document.cst.nodes[2].span().end,
            usize::try_from(offset(source, b"bad terminal")).expect("test offset fits usize")
        );
        assert!(document.source_map.sheets().is_empty());

        let zero_budget = parse_with_options_and_limits(
            source,
            &ParseOptions::default(),
            &SyntaxLimits {
                max_diagnostics: Some(0),
                ..SyntaxLimits::unbounded()
            },
        );
        assert_eq!(zero_budget.diagnostics.len(), 1);
        assert_eq!(
            zero_budget.diagnostics[0].message,
            "syntax diagnostic limit exceeded"
        );
        assert!(zero_budget.workbook.is_none());
        assert_eq!(zero_budget.cst.nodes.len(), 1);
        assert!(matches!(zero_budget.cst.nodes[0], cst::Node::Header(_)));
        assert!(zero_budget.source_map.sheets().is_empty());
        assert_eq!(zero_budget.source_map.top_level_insertion(), None);
    }

    #[test]
    fn scanner_terminal_paths_never_attempt_a_later_diagnostic() {
        let cases = [
            (
                b"\xef\xbb\xbf#!marksheet 0.1\n\xff\n".as_slice(),
                SyntaxLimits {
                    max_diagnostics: Some(1),
                    ..SyntaxLimits::unbounded()
                },
            ),
            (
                b"A \xe2\x94\x82 B\n\"bad \xe2\x94\x82 C\n".as_slice(),
                SyntaxLimits {
                    max_diagnostics: Some(1),
                    ..SyntaxLimits::unbounded()
                },
            ),
            (
                b"A | B\n--- | ---\n1 | 2\r3 | 4\n".as_slice(),
                SyntaxLimits {
                    max_diagnostics: Some(1),
                    ..SyntaxLimits::unbounded()
                },
            ),
            (
                b"bad\"one\nbad\"two\n".as_slice(),
                SyntaxLimits {
                    max_diagnostics: Some(2),
                    ..SyntaxLimits::unbounded()
                },
            ),
        ];

        for (source, limits) in cases {
            let mut diagnostics = DiagnosticCollector::new(limits.max_diagnostics);
            let scanned = scanner::scan(source, &limits, &mut diagnostics);
            assert!(diagnostics.is_terminal());
            assert_eq!(diagnostics.attempts_after_terminal(), 0, "{source:?}");
            assert!(scanned.cst.nodes.is_empty(), "{source:?}");
            assert_eq!(scanned.cst.span, cst::Span::new(0, source.len()));
        }
    }

    #[test]
    fn top_level_cr_terminal_omits_the_triggering_line_and_suffix() {
        let source =
            b"#!marksheet 0.1\n# retained\n@sheet trigger \"Trigger\"\r@sheet suffix \"Suffix\"\n";
        let limits = SyntaxLimits {
            max_diagnostics: Some(1),
            ..SyntaxLimits::unbounded()
        };
        let mut diagnostics = DiagnosticCollector::new(limits.max_diagnostics);
        let scanned = scanner::scan(source, &limits, &mut diagnostics);
        let source_map = SourceMap::from_cst(source, &scanned.cst);

        assert!(diagnostics.is_terminal());
        assert_eq!(diagnostics.attempts_after_terminal(), 0);
        assert_eq!(scanned.cst.nodes.len(), 2);
        assert!(matches!(scanned.cst.nodes[0], cst::Node::Header(_)));
        assert!(matches!(scanned.cst.nodes[1], cst::Node::Comment(_)));
        assert_eq!(
            scanned.cst.nodes[1].span().end,
            usize::try_from(offset(source, b"@sheet trigger")).expect("test offset fits usize")
        );
        assert!(source_map.sheets().is_empty());
        assert!(source_map.directives().is_empty());
        assert_eq!(source_map.top_level_insertion(), None);
    }

    #[test]
    fn csv_diagnostic_terminal_omits_its_container_and_suffix() {
        let source = b"#!marksheet 0.1\n@sheet first \"First\"\n@block A1 csv\nbad\"one\nbad\"two\n@end\n@sheet suffix \"Suffix\"\n";
        let limits = SyntaxLimits {
            max_diagnostics: Some(2),
            ..SyntaxLimits::unbounded()
        };
        let mut diagnostics = DiagnosticCollector::new(limits.max_diagnostics);
        let scanned = scanner::scan(source, &limits, &mut diagnostics);
        let source_map = SourceMap::from_cst(source, &scanned.cst);

        assert!(diagnostics.is_terminal());
        assert_eq!(diagnostics.attempts_after_terminal(), 0);
        assert_eq!(scanned.cst.nodes.len(), 2);
        assert!(matches!(scanned.cst.nodes[0], cst::Node::Header(_)));
        assert!(matches!(scanned.cst.nodes[1], cst::Node::Directive(_)));
        assert!(source_map.csv_blocks().is_empty());
        assert_eq!(source_map.sheets().len(), 1);
        assert_eq!(
            span_bytes(
                source,
                source_map.sheets()[0].id.expect("valid retained sheet ID"),
            ),
            b"first"
        );
        assert_eq!(
            source_map.sheet_insertion(&SheetId::parse("first").unwrap()),
            None
        );
    }

    #[test]
    fn csv_grid_limit_retains_only_its_bounded_container() {
        let source = b"#!marksheet 0.1\n@sheet first \"First\"\n@block A1 csv\nlong\n@end\r@sheet suffix \"Suffix\"\n";
        let limits = SyntaxLimits {
            max_csv_field_bytes: Some(1),
            ..SyntaxLimits::unbounded()
        };
        let mut diagnostics = DiagnosticCollector::new(limits.max_diagnostics);
        let scanned = scanner::scan(source, &limits, &mut diagnostics);
        let source_map = SourceMap::from_cst(source, &scanned.cst);

        assert!(diagnostics.is_terminal());
        assert_eq!(diagnostics.attempts_after_terminal(), 0);
        assert_eq!(scanned.cst.nodes.len(), 3);
        let cst::Node::CsvBlock(block) = &scanned.cst.nodes[2] else {
            panic!("expected retained bounded CSV container");
        };
        assert!(block.records.is_empty());
        assert!(block.terminator.is_some());
        assert_eq!(source_map.csv_blocks().len(), 1);
        assert_eq!(source_map.sheets().len(), 1);
        assert_eq!(
            source_map.sheet_insertion(&SheetId::parse("first").unwrap()),
            None
        );
    }

    #[test]
    fn extension_missing_terminator_terminal_omits_the_container_and_suffix() {
        let source = b"#!marksheet 0.1\n@extension charts@1 \"chart\"\npayload\n@end\r@sheet suffix \"Suffix\"\n";
        let limits = SyntaxLimits {
            max_diagnostics: Some(1),
            ..SyntaxLimits::unbounded()
        };
        let mut diagnostics = DiagnosticCollector::new(limits.max_diagnostics);
        let scanned = scanner::scan(source, &limits, &mut diagnostics);
        let source_map = SourceMap::from_cst(source, &scanned.cst);

        assert!(diagnostics.is_terminal());
        assert_eq!(diagnostics.attempts_after_terminal(), 0);
        assert_eq!(scanned.cst.nodes.len(), 1);
        assert!(matches!(scanned.cst.nodes[0], cst::Node::Header(_)));
        assert!(source_map.extensions().is_empty());
        assert!(source_map.sheets().is_empty());
    }

    #[test]
    fn reservation_limit_bounds_overlap_work_and_discards_semantic_output() {
        let source = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@block A1 csv\nfirst\n@end\n@block C1 csv\nsecond\n@end\n";
        let limits = SyntaxLimits {
            max_reservations_per_sheet: Some(1),
            ..SyntaxLimits::unbounded()
        };
        let document = parse_with_options_and_limits(source, &ParseOptions::default(), &limits);

        assert_eq!(document.source_bytes(), source);
        assert!(document.workbook.is_none());
        assert_eq!(document.source_map.csv_blocks().len(), 2);
        assert_eq!(document.cst.span, cst::Span::new(0, source.len()));
        assert_eq!(document.diagnostics.len(), 1);
        assert_eq!(document.diagnostics[0].code.as_str(), "MS1101");
        assert!(document.diagnostics[0].message.contains("reservations"));
    }

    #[test]
    fn rejected_overlap_does_not_consume_an_accepted_reservation_slot() {
        let source = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@block A1 csv\nfirst\n@end\n@block A1 csv\noverlap\n@end\n@block C1 csv\nlimited\n@end\n";
        let document = parse_with_options_and_limits(
            source,
            &ParseOptions::default(),
            &SyntaxLimits {
                max_reservations_per_sheet: Some(1),
                ..SyntaxLimits::unbounded()
            },
        );

        assert!(document.workbook.is_none());
        assert_eq!(
            document
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code.as_str())
                .collect::<Vec<_>>(),
            ["MS1302", "MS1101"]
        );
        assert!(document.diagnostics[1].message.contains("reservations"));
    }

    #[test]
    fn lowering_stops_immediately_after_a_reservation_limit() {
        let source = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@block A1 csv\nfirst\n@end\n@block C1 csv\nlimited\n@end\n@block invalid csv\nnot processed\n@end\n";
        let limits = SyntaxLimits {
            max_reservations_per_sheet: Some(1),
            ..SyntaxLimits::unbounded()
        };
        let mut diagnostics = DiagnosticCollector::new(limits.max_diagnostics);
        let scanned = scanner::scan(source, &limits, &mut diagnostics);
        assert!(!diagnostics.resource_limit_exceeded());

        let workbook = lower::lower(
            source,
            &scanned.cst.nodes,
            &ParseOptions::default(),
            &limits,
            &mut diagnostics,
        );
        assert!(workbook.is_none());
        assert!(diagnostics.resource_limit_exceeded());
        assert_eq!(
            diagnostics.attempts_after_terminal(),
            0,
            "no later node or final semantic pass may run after the terminal marker"
        );
        assert_eq!(diagnostics.diagnostics.len(), 1);
        assert!(diagnostics.diagnostics[0].message.contains("reservations"));
    }

    fn span_bytes(source: &[u8], span: ByteSpan) -> &[u8] {
        let start = usize::try_from(span.start).expect("test span fits platform usize");
        let end = usize::try_from(span.end).expect("test span fits platform usize");
        &source[start..end]
    }

    fn offset(source: &[u8], needle: &[u8]) -> u64 {
        source
            .windows(needle.len())
            .position(|window| window == needle)
            .map(|offset| u64::try_from(offset).expect("test offset fits u64"))
            .expect("test source contains needle")
    }
}
