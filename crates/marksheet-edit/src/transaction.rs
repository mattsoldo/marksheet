//! Atomic, source-preserving edit transactions.
//!
//! Planning always starts from one valid source snapshot.  Every patch refers
//! to that snapshot, and the patched document is reparsed and formula-validated
//! before any result is returned.  This keeps semantic edits, source patches,
//! and undo data on the same transactional boundary.

use std::{collections::HashMap, fmt, str, sync::Arc};

use marksheet_calc::{
    formula::{A1Move, FormulaPatch, FormulaRewrite, FormulaRewriteError, rewrite_formula_text},
    prepare::{CompileLimits, PrepareLimits, PreparedWorkbook, compile_formulas},
};
use marksheet_model::{
    ApplyTarget, Block, ByteSpan, Color, ColumnRange, Coordinate, Diagnostic, Fill, FillTarget,
    HorizontalAlignment, NameId, NameTarget, NumberFormat, Range, RowRange, SheetId, SheetItem,
    Style, StyleId, StyleProperties, Table, TableId, TableRegion, Value, VerticalAlignment,
    Workbook, canonical_number, is_iso_4217_currency_code, resembles_cell_address,
};
use marksheet_syntax::{
    ParseOptions, ParsedDocument, SourceMap, SyntaxLimits, parse_with_options_and_limits,
};
use serde::{Deserialize, Serialize};

use crate::{
    aligned::encode_field as encode_aligned_field,
    csv::{EncodeError, FieldContext, encode_field},
    inverse::InverseTransaction,
    markdown::encode_field as encode_markdown_field,
    patch::{PatchError, PatchSet, SourcePatch},
    resource::{EditParsePhase, EditResourceLimit},
    value_equality::values_equal,
};

/// A deterministic, inexpensive identity for one exact source snapshot.
///
/// [`PatchSet`] additionally binds itself to the complete source bytes.  The
/// fingerprint exists so callers can reject stale intent before planning and
/// can retain a compact precondition alongside an undo/redo entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SourceFingerprint {
    pub byte_len: u64,
    pub fnv1a64: u64,
}

impl SourceFingerprint {
    #[must_use]
    pub fn of(source: &[u8]) -> Self {
        // FNV-1a is stable across platforms and Rust versions.  It is not used
        // as a security primitive: applying the resulting PatchSet still
        // compares every byte of its bound source snapshot.
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for byte in source {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        Self {
            byte_len: u64::try_from(source.len()).unwrap_or(u64::MAX),
            fnv1a64: hash,
        }
    }
}

/// An exact source precondition retained with compact fingerprint metadata.
///
/// The bytes are authoritative. The fingerprint is useful for fast rejection
/// and logging, but never substitutes for the byte-for-byte comparison required
/// at the transaction boundary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SourceExpectation {
    pub fingerprint: SourceFingerprint,
    pub bytes: Vec<u8>,
}

impl SourceExpectation {
    #[must_use]
    pub fn capture(source: impl AsRef<[u8]>) -> Self {
        let bytes = source.as_ref().to_vec();
        Self {
            fingerprint: SourceFingerprint::of(&bytes),
            bytes,
        }
    }

    fn matches(&self, source: &[u8], fingerprint: SourceFingerprint) -> bool {
        self.fingerprint == fingerprint && self.bytes == source
    }
}

/// Preconditions checked before a transaction is planned.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct EditExpectations {
    /// When present, the source must still be the snapshot on which the caller
    /// based the semantic operation. Exact bytes are authoritative.
    pub source: Option<SourceExpectation>,
}

/// One semantic edit supported by the Milestone 3 transactional core.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EditOperation {
    SetCell {
        sheet: SheetId,
        coordinate: Coordinate,
        value: Value,
    },
    AppendTableRow {
        table: TableId,
        fields: Vec<Value>,
    },
    RenameSheetLabel {
        sheet: SheetId,
        label: String,
    },
    RenameSheetId {
        old: SheetId,
        new: SheetId,
    },
    RenameNameId {
        old: NameId,
        new: NameId,
    },
    /// Replaces the target of one existing workbook-scoped name.
    SetNameTarget {
        name: NameId,
        target: NameTarget,
    },
    /// Declares a workbook-scoped style before the first sheet.
    DefineStyle {
        style: StyleId,
        properties: StyleProperties,
    },
    ApplyStyle {
        sheet: SheetId,
        target: ApplyTarget,
        style: StyleId,
    },
    /// Appends a later column geometry declaration in the owning sheet.
    SetColumnWidth {
        sheet: SheetId,
        columns: ColumnRange,
        width: f64,
    },
    /// Appends a later row geometry declaration in the owning sheet.
    SetRowHeight {
        sheet: SheetId,
        rows: RowRange,
        height: f64,
    },
    MoveBlock {
        sheet: SheetId,
        source: Range,
        destination: Coordinate,
    },
}

/// A batch of semantic operations against one source snapshot.
///
/// Operations are planned against the same validated base snapshot. Disjoint
/// edits compose directly, identical replacements deduplicate, and insertions
/// at the same point concatenate in operation order. Conflicting overlapping
/// replacements are rejected as one unsupported combination, without exposing
/// any partial patch plan. [`EditOperation::MoveBlock`] is intentionally
/// single-operation-only: its contextual reference rewrites must see every
/// formula in the semantic snapshot, including formulas another operation
/// could create.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EditTransaction {
    pub operations: Vec<EditOperation>,
    #[serde(default)]
    pub expectations: EditExpectations,
}

impl EditTransaction {
    #[must_use]
    pub fn single(operation: EditOperation) -> Self {
        Self {
            operations: vec![operation],
            expectations: EditExpectations::default(),
        }
    }

    #[must_use]
    pub fn expecting_source(mut self, source: impl AsRef<[u8]>) -> Self {
        self.expectations.source = Some(SourceExpectation::capture(source));
        self
    }

    /// Plans, applies, validates, and constructs undo data atomically.
    ///
    /// # Errors
    ///
    /// Returns a structured error and no patches when a precondition, semantic
    /// target, source-location requirement, or final validation fails.
    /// This legacy entry point always uses [`SyntaxLimits::unbounded`].
    pub fn execute(&self, source: &[u8]) -> Result<EditResult, EditError> {
        let limits = SyntaxLimits::unbounded();
        self.execute_with_parse_options_and_limits(source, &ParseOptions::default(), &limits)
            .map_err(LimitedEditError::into_legacy_error)
    }

    /// Executes with the exact host extension capabilities used for both the
    /// base document and the edited result.
    ///
    /// # Errors
    ///
    /// Returns the same structured, atomic failures as [`Self::execute`]. This
    /// legacy entry point always uses [`SyntaxLimits::unbounded`].
    pub fn execute_with_parse_options(
        &self,
        source: &[u8],
        options: &ParseOptions,
    ) -> Result<EditResult, EditError> {
        let limits = SyntaxLimits::unbounded();
        self.execute_with_parse_options_and_limits(source, options, &limits)
            .map_err(LimitedEditError::into_legacy_error)
    }

    /// Executes with fixed parser capabilities and outer-syntax resource
    /// limits for both the base document and edited result.
    ///
    /// # Errors
    ///
    /// Returns [`LimitedEditError::ResourceLimit`] when either parse exceeds a
    /// configured limit, without exposing a partial patch plan or result.
    pub fn execute_with_parse_options_and_limits(
        &self,
        source: &[u8],
        options: &ParseOptions,
        limits: &SyntaxLimits,
    ) -> Result<EditResult, LimitedEditError> {
        execute_with_parse_options_and_limits(source, self, options, limits)
    }
}

/// A committed edit, including exact redo and undo patches.
#[derive(Clone, Debug)]
pub struct EditResult {
    pub operations: Vec<EditOperation>,
    /// Effective identifiers selected for any `DefineStyle` operations.
    ///
    /// A request can reuse an equivalent existing declaration under a different
    /// stable identifier. Callers that create then apply a style across
    /// separate transactions should use this mapping rather than assume the
    /// requested identifier was added.
    pub style_definitions: Vec<StyleDefinitionResolution>,
    pub patches: PatchSet,
    /// Validated, source-bound undo transaction. This is the single
    /// representation of the edit's undo data; use
    /// [`InverseTransaction::patch_set`] for the raw byte patches.
    pub inverse_transaction: InverseTransaction,
    /// Exact inverse patches retained for API compatibility.
    ///
    /// This is a copy of `inverse_transaction.patch_set()`, cloned from that
    /// single validated source when the result is built, so the two can never
    /// describe different undo data. Applying it directly skips the workbook
    /// and formula validation that [`InverseTransaction::execute`] performs.
    #[deprecated(
        since = "0.1.0",
        note = "use inverse_transaction.patch_set() for the raw patches, or inverse_transaction.execute() for a validated undo"
    )]
    pub inverse: PatchSet,
    /// Exact resulting source bytes, owned by the caller.
    ///
    /// This is a distinct buffer from the shared post-edit snapshot that
    /// `inverse` retains and that [`crate::history::EditSession`] adopts, so an edit
    /// materializes its result twice: once retained for undo and reused by
    /// every later patch set bound to that document version, and once handed
    /// over here. Dropping this field leaves the single retained snapshot.
    pub source: Vec<u8>,
    pub workbook: Workbook,
    pub diagnostics: Vec<Diagnostic>,
    pub before: SourceFingerprint,
    pub after: SourceFingerprint,
}

/// The stable style selected for one `DefineStyle` request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StyleDefinitionResolution {
    /// Index of the corresponding [`EditOperation::DefineStyle`] operation.
    pub operation_index: usize,
    /// Identifier supplied to [`EditOperation::DefineStyle`].
    pub requested: StyleId,
    /// Existing or newly-created stable identifier selected for this style.
    pub effective: StyleId,
    /// Whether this transaction authored a new `@style` declaration.
    pub created: bool,
}

impl EditResult {
    #[must_use]
    pub fn changed(&self) -> bool {
        !self.patches.is_empty()
    }
}

/// Stable categories for transaction failures.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditErrorKind {
    Conflict,
    InvalidBase,
    UnsupportedOperationCombination,
    TargetNotFound,
    AbsentCell,
    VirtualCell,
    UnlocatableSource,
    WidthMismatch,
    IdentifierCollision,
    InvalidIdentifier,
    PartialFootprint,
    DestinationOverlap,
    InvalidMove,
    InvalidValue,
    InvalidNameTarget,
    InvalidGeometry,
    InvalidStyle,
    ReferenceRewrite,
    PatchPlan,
    InvalidResult,
}

/// A transaction failure.  No patch plan is exposed on this path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditError {
    pub kind: EditErrorKind,
    /// Index in [`EditTransaction::operations`], when the failure belongs to a
    /// specific operation rather than the source snapshot as a whole.
    pub operation_index: Option<usize>,
    pub message: String,
    /// Parser/compiler diagnostics are retained when source validation failed.
    pub diagnostics: Vec<Diagnostic>,
}

impl EditError {
    fn new(
        kind: EditErrorKind,
        operation_index: Option<usize>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            operation_index,
            message: message.into(),
            diagnostics: Vec::new(),
        }
    }

    fn invalid_document(
        kind: EditErrorKind,
        message: impl Into<String>,
        diagnostics: Vec<Diagnostic>,
    ) -> Self {
        Self {
            kind,
            operation_index: None,
            message: message.into(),
            diagnostics,
        }
    }
}

impl fmt::Display for EditError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for EditError {}

/// A failure from an edit API that opts into parser resource limits.
///
/// Existing [`EditError`] variants intentionally remain stable. Callers using
/// a bounded API receive a separate resource outcome instead of inferring it
/// from ordinary parser diagnostics such as `MS1101` or `MS1102`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LimitedEditError {
    /// The transaction failed for an existing edit reason.
    Edit(EditError),
    /// A base or candidate parse exceeded a configured parser limit.
    ResourceLimit(EditResourceLimit),
}

impl LimitedEditError {
    /// The underlying ordinary edit error, when a resource limit was not hit.
    #[must_use]
    pub fn edit(&self) -> Option<&EditError> {
        match self {
            Self::Edit(error) => Some(error),
            Self::ResourceLimit(_) => None,
        }
    }

    /// Structured parser-limit details, when a configured limit was hit.
    #[must_use]
    pub fn resource_limit(&self) -> Option<&EditResourceLimit> {
        match self {
            Self::Edit(_) => None,
            Self::ResourceLimit(limit) => Some(limit),
        }
    }

    fn into_legacy_error(self) -> EditError {
        match self {
            Self::Edit(error) => error,
            Self::ResourceLimit(limit) => {
                debug_assert!(
                    false,
                    "an unbounded legacy edit unexpectedly reported a parser limit"
                );
                let kind = match limit.phase() {
                    EditParsePhase::Base => EditErrorKind::InvalidBase,
                    EditParsePhase::Result => EditErrorKind::InvalidResult,
                };
                EditError::invalid_document(kind, limit.to_string(), limit.diagnostics().to_vec())
            }
        }
    }
}

impl From<EditError> for LimitedEditError {
    fn from(error: EditError) -> Self {
        Self::Edit(error)
    }
}

impl fmt::Display for LimitedEditError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Edit(error) => error.fmt(formatter),
            Self::ResourceLimit(limit) => limit.fmt(formatter),
        }
    }
}

impl std::error::Error for LimitedEditError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Edit(error) => Some(error),
            Self::ResourceLimit(_) => None,
        }
    }
}

/// Executes a transaction against an exact source snapshot.
///
/// This free-function form is useful for callers that deserialize transaction
/// data before choosing an editor object.
///
/// # Errors
///
/// Returns [`EditError`] without a partial patch plan if a source precondition,
/// operation precondition, patch invariant, or final validation fails. This
/// legacy entry point always uses [`SyntaxLimits::unbounded`].
pub fn execute(source: &[u8], transaction: &EditTransaction) -> Result<EditResult, EditError> {
    let limits = SyntaxLimits::unbounded();
    execute_with_parse_options_and_limits(source, transaction, &ParseOptions::default(), &limits)
        .map_err(LimitedEditError::into_legacy_error)
}

/// Executes a transaction with host-controlled parser capabilities.
///
/// The same `options` value validates the initial snapshot and the patched
/// result, so extension availability cannot change inside the atomic edit.
///
/// # Errors
///
/// Returns [`EditError`] without a partial patch plan under the same
/// conditions as [`execute`]. This legacy entry point always uses
/// [`SyntaxLimits::unbounded`].
pub fn execute_with_parse_options(
    source: &[u8],
    transaction: &EditTransaction,
    options: &ParseOptions,
) -> Result<EditResult, EditError> {
    let limits = SyntaxLimits::unbounded();
    execute_with_parse_options_and_limits(source, transaction, options, &limits)
        .map_err(LimitedEditError::into_legacy_error)
}

/// Executes a transaction with host-controlled parser capabilities and fixed
/// outer-syntax resource limits.
///
/// The same `options` and `limits` values validate the initial snapshot and
/// the patched result, so host capability and resource policy cannot change
/// inside the atomic edit.
///
/// # Errors
///
/// Returns [`LimitedEditError::ResourceLimit`] for a limited base or result
/// parse, and [`LimitedEditError::Edit`] for ordinary transaction failures. A
/// limited base takes precedence over transaction preconditions, because no
/// transaction behavior runs on an unadmitted source snapshot.
pub fn execute_with_parse_options_and_limits(
    source: &[u8],
    transaction: &EditTransaction,
    options: &ParseOptions,
    limits: &SyntaxLimits,
) -> Result<EditResult, LimitedEditError> {
    let document = parse_with_options_and_limits(source, options, limits);
    if document.resource_limit_exceeded() {
        return Err(LimitedEditError::ResourceLimit(EditResourceLimit::new(
            EditParsePhase::Base,
            document.diagnostics,
        )));
    }
    let before = check_transaction(source, transaction)?;
    let workbook = base_workbook(&document, EditErrorKind::InvalidBase)?;
    plan_and_apply(
        ParsedBase {
            source: Arc::new(source.to_vec()),
            document,
            workbook,
        },
        transaction,
        before,
        options,
        limits,
    )
}

/// A transaction base that the caller has already parsed.
///
/// The history layer parses the current source to capture semantic
/// preconditions before it plans an edit. Handing that parse back leaves one
/// parse of the base bytes on the edit path instead of two.
pub(crate) struct ParsedBase {
    pub(crate) source: Arc<Vec<u8>>,
    pub(crate) document: ParsedDocument,
    pub(crate) workbook: Workbook,
}

/// Executes a transaction against a base parsed under the given fixed parser
/// policy.
pub(crate) fn execute_parsed_with_parse_options_and_limits(
    base: ParsedBase,
    transaction: &EditTransaction,
    options: &ParseOptions,
    limits: &SyntaxLimits,
) -> Result<EditResult, LimitedEditError> {
    if base.document.resource_limit_exceeded() {
        return Err(LimitedEditError::ResourceLimit(EditResourceLimit::new(
            EditParsePhase::Base,
            base.document.diagnostics,
        )));
    }
    let before = check_transaction(&base.source, transaction)?;
    plan_and_apply(base, transaction, before, options, limits)
}

/// Checks the preconditions that do not need a parsed base, and returns the
/// fingerprint of the source they were checked against.
fn check_transaction(
    source: &[u8],
    transaction: &EditTransaction,
) -> Result<SourceFingerprint, EditError> {
    let before = SourceFingerprint::of(source);
    if let Some(expected) = &transaction.expectations.source {
        if !expected.matches(source, before) {
            return Err(EditError::new(
                EditErrorKind::Conflict,
                None,
                "source bytes no longer match the transaction precondition",
            ));
        }
    }
    if transaction.operations.len() > 1
        && transaction
            .operations
            .iter()
            .any(|operation| matches!(operation, EditOperation::MoveBlock { .. }))
    {
        return Err(EditError::new(
            EditErrorKind::UnsupportedOperationCombination,
            None,
            "MoveBlock cannot be combined with another same-base operation",
        ));
    }
    Ok(before)
}

fn plan_and_apply(
    base: ParsedBase,
    transaction: &EditTransaction,
    before: SourceFingerprint,
    options: &ParseOptions,
    limits: &SyntaxLimits,
) -> Result<EditResult, LimitedEditError> {
    let ParsedBase {
        source,
        document,
        workbook,
    } = base;
    let base = ValidDocument::validate(document, workbook, EditErrorKind::InvalidBase)?;
    let defined_styles = resolve_style_definitions(&base, &transaction.operations)?;
    let mut patches = Vec::new();
    for (index, operation) in transaction.operations.iter().enumerate() {
        plan_operation(
            &source,
            &base,
            operation,
            index,
            &defined_styles,
            &mut patches,
        )?;
    }
    patches = normalize_combined_patches(patches)?;
    patches.sort_by_key(patch_order);
    remove_unchanged_patches(&source, &mut patches)?;

    let patch_set = PatchSet::for_shared_source(Arc::clone(&source), patches)
        .map_err(|error| patch_error(&error))?;
    let (edited, inverse) = patch_set
        .apply_with_inverse(&source)
        .map_err(|error| patch_error(&error))?;
    let source_form = base.document.source_form();
    let validated = ValidDocument::parse(&edited, EditErrorKind::InvalidResult, options, limits)?;
    if validated.document.source_form() != source_form {
        return Err(LimitedEditError::Edit(EditError::new(
            EditErrorKind::InvalidResult,
            None,
            "edit changed the document source form",
        )));
    }
    let inverse_transaction = InverseTransaction::from_patch_set(inverse);
    // The deprecated `inverse` field is derived from the validated transaction
    // rather than captured separately, so the two cannot describe different
    // undo data.
    let inverse_compat = inverse_transaction.patch_set().clone();
    let after = SourceFingerprint::of(&edited);

    #[allow(deprecated)]
    Ok(EditResult {
        operations: transaction.operations.clone(),
        style_definitions: defined_styles,
        patches: patch_set,
        inverse_transaction,
        inverse: inverse_compat,
        source: edited,
        workbook: validated.workbook,
        diagnostics: validated.diagnostics,
        before,
        after,
    })
}

struct ValidDocument {
    document: ParsedDocument,
    workbook: Workbook,
    prepared: PreparedWorkbook,
    diagnostics: Vec<Diagnostic>,
}

impl ValidDocument {
    fn parse(
        source: &[u8],
        error_kind: EditErrorKind,
        options: &ParseOptions,
        limits: &SyntaxLimits,
    ) -> Result<Self, LimitedEditError> {
        let document = parse_with_options_and_limits(source, options, limits);
        if document.resource_limit_exceeded() {
            return Err(LimitedEditError::ResourceLimit(EditResourceLimit::new(
                EditParsePhase::Result,
                document.diagnostics,
            )));
        }
        let workbook = base_workbook(&document, error_kind)?;
        Self::validate(document, workbook, error_kind).map_err(LimitedEditError::from)
    }

    /// Prepares and compiles an already-parsed document and its workbook.
    fn validate(
        document: ParsedDocument,
        workbook: Workbook,
        error_kind: EditErrorKind,
    ) -> Result<Self, EditError> {
        let prepared =
            PreparedWorkbook::build(&workbook, PrepareLimits::default()).map_err(|error| {
                EditError::invalid_document(
                    error_kind,
                    format!("workbook preparation failed: {error}"),
                    document.diagnostics.clone(),
                )
            })?;
        let program =
            compile_formulas(&workbook, &prepared, &CompileLimits::default()).map_err(|error| {
                EditError::invalid_document(
                    error_kind,
                    error.to_string(),
                    document.diagnostics.clone(),
                )
            })?;
        let mut formula_diagnostics = program
            .issues
            .iter()
            .map(marksheet_calc::prepare::CompileIssue::to_diagnostic)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| {
                EditError::invalid_document(
                    error_kind,
                    format!("could not construct a formula diagnostic: {error}"),
                    document.diagnostics.clone(),
                )
            })?;
        let lowered_formula_spans = lowered_formula_error_spans(&document);
        formula_diagnostics.retain(|diagnostic| {
            !is_duplicate_lowered_formula_diagnostic(&lowered_formula_spans, diagnostic)
        });
        if document.has_formula_errors() || !formula_diagnostics.is_empty() {
            let mut diagnostics = document.diagnostics.clone();
            diagnostics.extend(formula_diagnostics);
            return Err(EditError::invalid_document(
                error_kind,
                "transaction source contains invalid or unresolved formulas",
                diagnostics,
            ));
        }
        let diagnostics = document.diagnostics.clone();
        Ok(Self {
            document,
            workbook,
            prepared,
            diagnostics,
        })
    }
}

/// Extracts the semantic workbook a parsed document must have produced before
/// a transaction may be planned against it.
fn base_workbook(
    document: &ParsedDocument,
    error_kind: EditErrorKind,
) -> Result<Workbook, EditError> {
    if document.has_non_formula_errors() {
        return Err(EditError::invalid_document(
            error_kind,
            "transaction source is not a valid Marksheet document",
            document.diagnostics.clone(),
        ));
    }
    document.workbook.clone().ok_or_else(|| {
        EditError::invalid_document(
            error_kind,
            "transaction source did not produce a complete workbook",
            document.diagnostics.clone(),
        )
    })
}

pub(crate) fn lowered_formula_error_spans(document: &ParsedDocument) -> Vec<ByteSpan> {
    let mut spans = document
        .diagnostics
        .iter()
        .filter(|diagnostic| {
            diagnostic.severity == marksheet_model::Severity::Error
                && diagnostic.code.as_str() == marksheet_calc::formula::FORMULA_SYNTAX_DIAGNOSTIC
        })
        .map(|diagnostic| diagnostic.primary.span)
        .collect::<Vec<_>>();
    spans.sort_unstable();
    spans
}

pub(crate) fn is_duplicate_lowered_formula_diagnostic(
    lowered_formula_spans: &[ByteSpan],
    diagnostic: &Diagnostic,
) -> bool {
    diagnostic.code.as_str() == marksheet_calc::formula::FORMULA_SYNTAX_DIAGNOSTIC
        && source_span_index_overlaps(lowered_formula_spans, diagnostic.primary.span)
}

fn source_span_index_overlaps(index: &[ByteSpan], candidate: ByteSpan) -> bool {
    if candidate.start >= candidate.end {
        return false;
    }
    // Lowering contributes at most one diagnostic per disjoint authored
    // formula token, so the predecessor is the only possible overlap.
    let position = index.partition_point(|span| span.start < candidate.end);
    position
        .checked_sub(1)
        .and_then(|position| index.get(position))
        .is_some_and(|span| span.end > candidate.start)
}

fn plan_operation(
    source: &[u8],
    base: &ValidDocument,
    operation: &EditOperation,
    index: usize,
    defined_styles: &[StyleDefinitionResolution],
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    match operation {
        EditOperation::SetCell {
            sheet,
            coordinate,
            value,
        } => plan_set_cell(source, base, sheet, *coordinate, value, index, patches),
        EditOperation::AppendTableRow { table, fields } => {
            plan_append_table_row(source, base, table, fields, index, patches)
        }
        EditOperation::RenameSheetLabel { sheet, label } => {
            plan_rename_sheet_label(source, base, sheet, label, index, patches)
        }
        EditOperation::RenameSheetId { old, new } => {
            plan_rename_sheet_id(source, base, old, new, index, patches)
        }
        EditOperation::RenameNameId { old, new } => {
            plan_rename_name_id(source, base, old, new, index, patches)
        }
        EditOperation::SetNameTarget { name, target } => {
            plan_set_name_target(source, base, name, target, index, patches)
        }
        EditOperation::DefineStyle { style, properties } => {
            let definition = style_definition_at(defined_styles, index).ok_or_else(|| {
                operation_error(
                    index,
                    EditErrorKind::PatchPlan,
                    "style definition was not resolved before planning",
                )
            })?;
            plan_define_style(source, base, style, properties, definition, index, patches)
        }
        EditOperation::ApplyStyle {
            sheet,
            target,
            style,
        } => plan_apply_style(
            source,
            base,
            sheet,
            target,
            style,
            defined_styles,
            index,
            patches,
        ),
        EditOperation::SetColumnWidth {
            sheet,
            columns,
            width,
        } => plan_set_column_width(source, base, sheet, *columns, *width, index, patches),
        EditOperation::SetRowHeight {
            sheet,
            rows,
            height,
        } => plan_set_row_height(source, base, sheet, *rows, *height, index, patches),
        EditOperation::MoveBlock {
            sheet,
            source: footprint,
            destination,
        } => plan_move_block(
            source,
            base,
            sheet,
            *footprint,
            *destination,
            index,
            patches,
        ),
    }
}

fn plan_set_cell(
    source: &[u8],
    base: &ValidDocument,
    sheet: &SheetId,
    coordinate: Coordinate,
    value: &Value,
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    let prepared_sheet = base.prepared.sheet(sheet).ok_or_else(|| {
        operation_error(index, EditErrorKind::TargetNotFound, "sheet does not exist")
    })?;
    // A fill destination has an authored blank placeholder, but its visible
    // value is virtual.  Editing it would materialize over the fill and make
    // the source invalid, so virtual ownership takes precedence here.
    if prepared_sheet.virtual_cell(coordinate).is_some() {
        return Err(operation_error(
            index,
            EditErrorKind::VirtualCell,
            "cannot set a cell represented by an @fill",
        ));
    }
    let Some(authored) = prepared_sheet.authored_cell(coordinate) else {
        return Err(operation_error(
            index,
            EditErrorKind::AbsentCell,
            "cannot set an absent coordinate",
        ));
    };
    if values_equal(&authored.cell.value, value) {
        return Ok(());
    }
    let location = base
        .document
        .source_map
        .cell(sheet, coordinate)
        .ok_or_else(|| {
            operation_error(
                index,
                EditErrorKind::UnlocatableSource,
                "authored cell does not have one unambiguous source field",
            )
        })?;
    if base.document.is_aligned_grid() {
        let protect_source_form = coordinate.row == 1;
        let encoded = encode_aligned_field(value, protect_source_form)
            .map_err(|error| encode_error(index, error))?;
        if location.token.is_empty() {
            // An authored padding-only segment is already a blank cell.  A
            // blank-to-blank edit must not manufacture another padding byte
            // merely to keep the delimiter qualified; its existing layout
            // already does that job.
            if encoded.is_empty() {
                return Ok(());
            }
            let has_left_delimiter = location.segment.start > location.record.start;
            let has_right_delimiter = location.segment.end < location.record.end;
            let mut replacement = Vec::with_capacity(
                encoded.len() + usize::from(has_left_delimiter) + usize::from(has_right_delimiter),
            );
            if has_left_delimiter && location.segment.is_empty() {
                replacement.push(b' ');
            }
            replacement.extend_from_slice(&encoded);
            if has_right_delimiter {
                replacement.push(b' ');
            }
            return push_patch(source, patches, location.token, replacement, index);
        }
        return push_patch(source, patches, location.token, encoded, index);
    }
    if base.document.is_markdown_table() {
        let encoded = encode_markdown_field(value, coordinate.row == 1)
            .map_err(|error| encode_error(index, error))?;
        return push_patch(source, patches, location.token, encoded, index);
    }
    let context = if base.document.is_bare_csv()
        && coordinate == Coordinate::parse(marksheet_syntax::BARE_CSV_BLOCK_ANCHOR).unwrap()
    {
        FieldContext::BareCsvFirstField
    } else if base.document.is_bare_csv() {
        // `@end` has no terminator meaning until a bare document is explicitly
        // promoted, so a sole-field bare record needs no special quoting.
        FieldContext::DelimitedRecord
    } else if location.field == location.record {
        FieldContext::SoleFieldRecord
    } else {
        FieldContext::DelimitedRecord
    };
    let mut replacement = encode_field(value, context, location.encoding)
        .map_err(|error| encode_error(index, error))?;
    if base.document.is_bare_csv()
        && bare_csv_prefix_selects_markdown(source, location.field, &replacement)
    {
        let quoted = encode_field(
            value,
            FieldContext::BareCsvMarkdownSignature,
            location.encoding,
        )
        .map_err(|error| encode_error(index, error))?;
        // Quotes only leave the signature when they change the physical field
        // count of the line the value lands on, which a header value with no
        // leading or trailing pipe cannot do.  Keeping the minimal spelling
        // then lets the post-apply source-form check report the refusal
        // instead of writing a quote that changes nothing.
        if !bare_csv_prefix_selects_markdown(source, location.field, &quoted) {
            replacement = quoted;
        }
    }
    push_patch(source, patches, location.field, replacement, index)
}

/// Returns whether replacing `field` with `replacement` leaves a bare CSV
/// document whose first two physical lines select the Markdown-table grammar.
///
/// Source-form selection reads only that prefix, so only that prefix is
/// rebuilt; a field beyond the second line ending cannot change the answer.
/// The scanner stays the sole judge of the signature, exactly as the canonical
/// formatter's `bare_records_would_select_markdown` keeps it: see
/// `must_quote_markdown_signature` in `marksheet-syntax`'s `format` module,
/// which is the source of truth for this policy.
fn bare_csv_prefix_selects_markdown(source: &[u8], field: ByteSpan, replacement: &[u8]) -> bool {
    /// A Markdown-table signature is a header line plus a delimiter line.
    const PREFIX_LINES: usize = 2;

    let (Ok(start), Ok(end)) = (usize::try_from(field.start), usize::try_from(field.end)) else {
        return false;
    };
    let (Some(head), Some(tail)) = (source.get(..start), source.get(end..)) else {
        return false;
    };
    let mut candidate = Vec::new();
    let mut lines = 0_usize;
    for byte in head {
        candidate.push(*byte);
        if *byte == b'\n' {
            lines += 1;
            if lines == PREFIX_LINES {
                // The field starts after the signature prefix, so this edit
                // leaves the prefix the valid base already parses as bare CSV.
                return false;
            }
        }
    }
    for chunk in [replacement, tail] {
        for byte in chunk {
            candidate.push(*byte);
            if *byte == b'\n' {
                lines += 1;
                if lines == PREFIX_LINES {
                    return prefix_selects_markdown(&candidate);
                }
            }
        }
    }
    prefix_selects_markdown(&candidate)
}

fn prefix_selects_markdown(prefix: &[u8]) -> bool {
    parse_with_options_and_limits(prefix, &ParseOptions::default(), &SyntaxLimits::unbounded())
        .is_markdown_table()
}

fn plan_append_table_row(
    source: &[u8],
    base: &ValidDocument,
    table: &TableId,
    fields: &[Value],
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    let semantic_table = base
        .workbook
        .sheets
        .iter()
        .flat_map(|sheet| &sheet.items)
        .find_map(|item| match item {
            SheetItem::Table(candidate) if &candidate.id == table => Some(candidate),
            _ => None,
        })
        .ok_or_else(|| {
            operation_error(index, EditErrorKind::TargetNotFound, "table does not exist")
        })?;
    let width = semantic_table.block.cells.first().map_or(0, Vec::len);
    if fields.len() != width {
        return Err(operation_error(
            index,
            EditErrorKind::WidthMismatch,
            format!(
                "table {table} requires {width} fields, received {}",
                fields.len()
            ),
        ));
    }
    let location = base.document.source_map.table(table).ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "table does not have one unambiguous source construct",
        )
    })?;
    let insertion = location.insertion.ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "table does not have a located @end terminator",
        )
    })?;
    let field_context = if width == 1 {
        FieldContext::SoleFieldRecord
    } else {
        FieldContext::DelimitedRecord
    };
    let mut record = Vec::new();
    for (field_index, field) in fields.iter().enumerate() {
        if field_index != 0 {
            record.push(location.encoding.delimiter());
        }
        record.extend_from_slice(
            &encode_field(field, field_context, location.encoding)
                .map_err(|error| encode_error(index, error))?,
        );
    }
    record.extend_from_slice(table_newline(source, location.body));
    push_patch(source, patches, insertion, record, index)
}

fn plan_rename_sheet_label(
    source: &[u8],
    base: &ValidDocument,
    sheet: &SheetId,
    label: &str,
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    let semantic_sheet = base
        .workbook
        .sheets
        .iter()
        .find(|candidate| &candidate.id == sheet)
        .ok_or_else(|| {
            operation_error(index, EditErrorKind::TargetNotFound, "sheet does not exist")
        })?;
    if semantic_sheet.label == label {
        return Ok(());
    }
    let location = base.document.source_map.sheet(sheet).ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "sheet does not have one unambiguous declaration",
        )
    })?;
    let label_span = location.label.ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "sheet label token could not be located",
        )
    })?;
    push_patch(
        source,
        patches,
        label_span,
        encode_json_string(label),
        index,
    )
}

/// A hashable projection of [`StyleProperties`] that reproduces its `PartialEq`
/// semantics exactly.
///
/// [`StyleProperties`] is only `PartialEq` because `font_size` is a float, so
/// the key carries the size's bit pattern instead.  `-0.0` normalizes onto
/// `0.0` because the two compare equal, and a `NaN` size yields no key at all
/// because it compares equal to nothing: such a property map is simply left out
/// of every index, which is what a linear `==` scan would conclude anyway.
#[derive(Clone, Eq, Hash, PartialEq)]
struct StylePropertiesKey<'a> {
    bold: Option<bool>,
    italic: Option<bool>,
    wrap: Option<bool>,
    text_color: Option<&'a str>,
    fill: Option<&'a str>,
    font_size: Option<u64>,
    align: Option<HorizontalAlignment>,
    valign: Option<VerticalAlignment>,
    number: Option<NumberFormat>,
    decimals: Option<u8>,
    currency: Option<&'a str>,
}

fn style_properties_key(properties: &StyleProperties) -> Option<StylePropertiesKey<'_>> {
    let font_size = match properties.font_size {
        None => None,
        Some(size) if size.is_nan() => return None,
        Some(0.0) => Some(0.0_f64.to_bits()),
        Some(size) => Some(size.to_bits()),
    };
    Some(StylePropertiesKey {
        bold: properties.bold,
        italic: properties.italic,
        wrap: properties.wrap,
        text_color: properties.text_color.as_ref().map(Color::as_str),
        fill: properties.fill.as_ref().map(Color::as_str),
        font_size,
        align: properties.align,
        valign: properties.valign,
        number: properties.number,
        decimals: properties.decimals,
        currency: properties.currency.as_deref(),
    })
}

/// Selects the stable identifier for every `DefineStyle` request.
///
/// A request coalesces onto an existing declaration in four ordered cases: a
/// base style with the same ID, a base style with equal properties, an earlier
/// request for the same ID, and an earlier request whose ID was first defined
/// with equal properties.  Each case reads a precomputed index, so the pass
/// stays linear in the operation count instead of rescanning the operations for
/// every candidate resolution.
fn resolve_style_definitions(
    base: &ValidDocument,
    operations: &[EditOperation],
) -> Result<Vec<StyleDefinitionResolution>, EditError> {
    let mut base_by_id: HashMap<&StyleId, &Style> = HashMap::new();
    let mut base_by_properties: HashMap<StylePropertiesKey<'_>, &Style> = HashMap::new();
    for style in &base.workbook.styles {
        base_by_id.entry(&style.id).or_insert(style);
        if let Some(key) = style_properties_key(&style.properties) {
            base_by_properties.entry(key).or_insert(style);
        }
    }

    // The properties of the first request for each identifier. The first
    // request owns the declaration, so it also defines the property map that
    // every later request for that identifier must match.
    let mut first_request: HashMap<&StyleId, &StyleProperties> = HashMap::new();
    for operation in operations {
        if let EditOperation::DefineStyle { style, properties } = operation {
            first_request.entry(style).or_insert(properties);
        }
    }

    let mut resolutions: Vec<StyleDefinitionResolution> = Vec::new();
    // Position in `resolutions` of the first resolution requesting an
    // identifier, and of the first resolution whose identifier was first
    // requested with a given property map.
    let mut resolved_by_id: HashMap<&StyleId, usize> = HashMap::new();
    let mut resolved_by_properties: HashMap<StylePropertiesKey<'_>, usize> = HashMap::new();

    for (index, operation) in operations.iter().enumerate() {
        let EditOperation::DefineStyle { style, properties } = operation else {
            continue;
        };
        validate_style_properties(properties, index)?;
        let requested_properties = first_request
            .get(style)
            .copied()
            .expect("every requested style identifier is indexed");

        let (effective, created) = if let Some(existing) = base_by_id.get(style).copied() {
            if existing.properties != *properties {
                return Err(operation_error(
                    index,
                    EditErrorKind::IdentifierCollision,
                    "style identifier already has different declared properties",
                ));
            }
            (existing.id.clone(), false)
        } else if let Some(existing) =
            style_properties_key(properties).and_then(|key| base_by_properties.get(&key).copied())
        {
            (existing.id.clone(), false)
        } else if let Some(previous) = resolved_by_id.get(style).copied() {
            // The first identical in-transaction definition owns the new
            // declaration. A later request for the same ID must not quietly
            // change its meaning.
            if requested_properties != properties {
                return Err(operation_error(
                    index,
                    EditErrorKind::IdentifierCollision,
                    "style identifier is requested with different declared properties",
                ));
            }
            (resolutions[previous].effective.clone(), false)
        } else if let Some(previous) = style_properties_key(properties)
            .and_then(|key| resolved_by_properties.get(&key).copied())
        {
            // Two fresh IDs with equal property maps in one transaction also
            // coalesce. Operation order supplies the deterministic stable ID.
            // Only the property map of an ID's first request can match here: a
            // later request that redefines the same ID with these properties is
            // a collision, which the case above rejects before this transaction
            // can return any resolution.
            (resolutions[previous].effective.clone(), false)
        } else {
            (style.clone(), true)
        };

        let position = resolutions.len();
        resolutions.push(StyleDefinitionResolution {
            operation_index: index,
            requested: style.clone(),
            effective,
            created,
        });
        resolved_by_id.entry(style).or_insert(position);
        if let Some(key) = style_properties_key(requested_properties) {
            resolved_by_properties.entry(key).or_insert(position);
        }
    }
    Ok(resolutions)
}

fn style_definition_for<'a>(
    definitions: &'a [StyleDefinitionResolution],
    requested: &StyleId,
) -> Option<&'a StyleDefinitionResolution> {
    definitions
        .iter()
        .find(|definition| &definition.requested == requested)
}

fn style_definition_at(
    definitions: &[StyleDefinitionResolution],
    operation_index: usize,
) -> Option<&StyleDefinitionResolution> {
    definitions
        .iter()
        .find(|definition| definition.operation_index == operation_index)
}

fn effective_style_id(definitions: &[StyleDefinitionResolution], requested: &StyleId) -> StyleId {
    style_definition_for(definitions, requested).map_or_else(
        || requested.clone(),
        |definition| definition.effective.clone(),
    )
}

fn plan_set_name_target(
    source: &[u8],
    base: &ValidDocument,
    name: &NameId,
    target: &NameTarget,
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    let existing = base
        .workbook
        .names
        .iter()
        .find(|candidate| &candidate.id == name)
        .ok_or_else(|| {
            operation_error(index, EditErrorKind::TargetNotFound, "name does not exist")
        })?;
    if &existing.target == target {
        return Ok(());
    }
    validate_name_target(base, target, index)?;
    let location = base.document.source_map.name(name).ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "name does not have one unambiguous declaration",
        )
    })?;
    let span = location.target.ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "name target token could not be located",
        )
    })?;
    push_patch(source, patches, span, format_name_target(target), index)
}

fn validate_name_target(
    base: &ValidDocument,
    target: &NameTarget,
    index: usize,
) -> Result<(), EditError> {
    match target {
        NameTarget::Cell(target) => {
            validate_name_coordinate(target.coordinate, index)?;
            if !base
                .workbook
                .sheets
                .iter()
                .any(|sheet| sheet.id == target.sheet)
            {
                return Err(operation_error(
                    index,
                    EditErrorKind::TargetNotFound,
                    "named cell target sheet does not exist",
                ));
            }
        }
        NameTarget::Range(target) => {
            validate_name_range(target.range, index)?;
            if !base
                .workbook
                .sheets
                .iter()
                .any(|sheet| sheet.id == target.sheet)
            {
                return Err(operation_error(
                    index,
                    EditErrorKind::TargetNotFound,
                    "named range target sheet does not exist",
                ));
            }
        }
        NameTarget::TableColumn { table, header } => {
            let Some(table) = base.prepared.table(table) else {
                return Err(operation_error(
                    index,
                    EditErrorKind::TargetNotFound,
                    "named table target does not exist",
                ));
            };
            if !table.headers.contains_key(header) {
                return Err(operation_error(
                    index,
                    EditErrorKind::TargetNotFound,
                    "named table target header does not exist",
                ));
            }
        }
    }
    Ok(())
}

fn validate_name_coordinate(coordinate: Coordinate, index: usize) -> Result<(), EditError> {
    if coordinate.column == 0 || coordinate.row == 0 {
        return Err(operation_error(
            index,
            EditErrorKind::InvalidNameTarget,
            "named cell target must use one-based coordinates",
        ));
    }
    Ok(())
}

fn validate_name_range(range: Range, index: usize) -> Result<(), EditError> {
    validate_name_coordinate(range.start, index)?;
    validate_name_coordinate(range.end, index)?;
    if range.start.column > range.end.column || range.start.row > range.end.row {
        return Err(operation_error(
            index,
            EditErrorKind::InvalidNameTarget,
            "named range target must have ordered coordinates",
        ));
    }
    Ok(())
}

fn format_name_target(target: &NameTarget) -> String {
    match target {
        NameTarget::Cell(target) => format!("{}!{}", target.sheet, target.coordinate),
        // A range target always spells both endpoints. `Display for Range`
        // collapses `A1:A1` to `A1`, but the two spellings declare different
        // kinds (SPEC §13.4): writing the collapsed form back into the
        // declaration would turn a named range into a named cell and change
        // how the name evaluates, so the colon is emitted unconditionally,
        // matching the serializer and the XLSX defined-name exporter.
        NameTarget::Range(target) => format!(
            "{}!{}:{}",
            target.sheet, target.range.start, target.range.end
        ),
        NameTarget::TableColumn { table, header } => {
            format!("{table}[{}]", header.replace(']', "]]"))
        }
    }
}

fn plan_define_style(
    source: &[u8],
    base: &ValidDocument,
    style: &StyleId,
    properties: &StyleProperties,
    definition: &StyleDefinitionResolution,
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    if !definition.created {
        return Ok(());
    }
    debug_assert_eq!(&definition.requested, style);
    debug_assert_eq!(&definition.effective, style);
    let insertion = base
        .document
        .source_map
        .top_level_insertion()
        .ok_or_else(|| {
            operation_error(
                index,
                EditErrorKind::UnlocatableSource,
                "workbook does not have a safe root directive insertion point",
            )
        })?;
    append_directive(
        source,
        patches,
        insertion,
        &format!("@style {style}{}", format_style_properties(properties)?),
        index,
        "style declaration insertion point has no local line-ending convention",
    )
}

fn plan_set_column_width(
    source: &[u8],
    base: &ValidDocument,
    sheet: &SheetId,
    columns: ColumnRange,
    width: f64,
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    validate_column_geometry(columns, width, index)?;
    let semantic_sheet = base
        .workbook
        .sheets
        .iter()
        .find(|candidate| &candidate.id == sheet)
        .ok_or_else(|| {
            operation_error(index, EditErrorKind::TargetNotFound, "sheet does not exist")
        })?;
    if effective_column_geometry_is(semantic_sheet, columns, width) {
        return Ok(());
    }
    append_sheet_directive(
        source,
        base,
        sheet,
        &format!(
            "@column {} width={}",
            format_column_range(columns),
            format_finite_number(width).expect("validated finite geometry width")
        ),
        index,
        patches,
    )
}

fn plan_set_row_height(
    source: &[u8],
    base: &ValidDocument,
    sheet: &SheetId,
    rows: RowRange,
    height: f64,
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    validate_row_geometry(rows, height, index)?;
    let semantic_sheet = base
        .workbook
        .sheets
        .iter()
        .find(|candidate| &candidate.id == sheet)
        .ok_or_else(|| {
            operation_error(index, EditErrorKind::TargetNotFound, "sheet does not exist")
        })?;
    if effective_row_geometry_is(semantic_sheet, rows, height) {
        return Ok(());
    }
    append_sheet_directive(
        source,
        base,
        sheet,
        &format!(
            "@row {} height={}",
            format_row_range(rows),
            format_finite_number(height).expect("validated finite row height")
        ),
        index,
        patches,
    )
}

fn validate_style_properties(properties: &StyleProperties, index: usize) -> Result<(), EditError> {
    if properties
        .font_size
        .is_some_and(|size| !size.is_finite() || size <= 0.0)
    {
        return Err(operation_error(
            index,
            EditErrorKind::InvalidStyle,
            "style font size must be a positive finite number",
        ));
    }
    if properties.decimals.is_some_and(|decimals| decimals > 15) {
        return Err(operation_error(
            index,
            EditErrorKind::InvalidStyle,
            "style decimals must be between 0 and 15",
        ));
    }
    if let Some(currency) = &properties.currency {
        if !is_iso_4217_currency_code(currency) {
            return Err(operation_error(
                index,
                EditErrorKind::InvalidStyle,
                "style currency must be a three-letter uppercase ISO 4217 code",
            ));
        }
    }
    if properties.number == Some(NumberFormat::Currency) && properties.currency.is_none() {
        return Err(operation_error(
            index,
            EditErrorKind::InvalidStyle,
            "currency number styles require a currency code",
        ));
    }
    Ok(())
}

fn format_style_properties(properties: &StyleProperties) -> Result<String, EditError> {
    let mut fields = Vec::new();
    if let Some(value) = properties.bold {
        fields.push(format!("bold={value}"));
    }
    if let Some(value) = properties.italic {
        fields.push(format!("italic={value}"));
    }
    if let Some(value) = properties.wrap {
        fields.push(format!("wrap={value}"));
    }
    if let Some(value) = &properties.text_color {
        fields.push(format!(
            "text-color={}",
            encode_json_string_text(value.as_str())
        ));
    }
    if let Some(value) = &properties.fill {
        fields.push(format!("fill={}", encode_json_string_text(value.as_str())));
    }
    if let Some(value) = properties.font_size {
        fields.push(format!(
            "font-size={}",
            format_finite_number(value).ok_or_else(|| {
                EditError::new(
                    EditErrorKind::InvalidStyle,
                    None,
                    "style font size must be a finite JSON number",
                )
            })?
        ));
    }
    if let Some(value) = properties.align {
        fields.push(format!("align={}", format_align(value)));
    }
    if let Some(value) = properties.valign {
        fields.push(format!("valign={}", format_valign(value)));
    }
    if let Some(value) = properties.number {
        fields.push(format!("number={}", format_number_format(value)));
    }
    if let Some(value) = properties.decimals {
        fields.push(format!("decimals={value}"));
    }
    if let Some(value) = &properties.currency {
        fields.push(format!("currency={}", encode_json_string_text(value)));
    }
    Ok(if fields.is_empty() {
        String::new()
    } else {
        format!(" {}", fields.join(" "))
    })
}

fn format_align(value: HorizontalAlignment) -> &'static str {
    match value {
        HorizontalAlignment::Left => "left",
        HorizontalAlignment::Center => "center",
        HorizontalAlignment::Right => "right",
        HorizontalAlignment::General => "general",
    }
}

fn format_valign(value: VerticalAlignment) -> &'static str {
    match value {
        VerticalAlignment::Top => "top",
        VerticalAlignment::Middle => "middle",
        VerticalAlignment::Bottom => "bottom",
    }
}

fn format_number_format(value: NumberFormat) -> &'static str {
    match value {
        NumberFormat::General => "general",
        NumberFormat::Integer => "integer",
        NumberFormat::Decimal => "decimal",
        NumberFormat::Percent => "percent",
        NumberFormat::Currency => "currency",
        NumberFormat::Date => "date",
        NumberFormat::DateTime => "datetime",
    }
}

fn validate_column_geometry(
    columns: ColumnRange,
    width: f64,
    index: usize,
) -> Result<(), EditError> {
    if columns.start == 0 || columns.end == 0 || columns.start > columns.end {
        return Err(operation_error(
            index,
            EditErrorKind::InvalidGeometry,
            "column range must be ordered and use one-based columns",
        ));
    }
    if !width.is_finite() || width <= 0.0 {
        return Err(operation_error(
            index,
            EditErrorKind::InvalidGeometry,
            "column width must be a positive finite number",
        ));
    }
    Ok(())
}

fn validate_row_geometry(rows: RowRange, height: f64, index: usize) -> Result<(), EditError> {
    if rows.start == 0 || rows.end == 0 || rows.start > rows.end {
        return Err(operation_error(
            index,
            EditErrorKind::InvalidGeometry,
            "row range must be ordered and use one-based rows",
        ));
    }
    if !height.is_finite() || height <= 0.0 {
        return Err(operation_error(
            index,
            EditErrorKind::InvalidGeometry,
            "row height must be a positive finite number",
        ));
    }
    Ok(())
}

fn effective_column_geometry_is(
    sheet: &marksheet_model::Sheet,
    target: ColumnRange,
    width: f64,
) -> bool {
    sheet.items.iter().rev().find_map(|item| match item {
        SheetItem::ColumnGeometry(geometry) if column_ranges_overlap(geometry.columns, target) => {
            Some(geometry.columns == target && geometry.width.to_bits() == width.to_bits())
        }
        _ => None,
    }) == Some(true)
}

fn effective_row_geometry_is(
    sheet: &marksheet_model::Sheet,
    target: RowRange,
    height: f64,
) -> bool {
    sheet.items.iter().rev().find_map(|item| match item {
        SheetItem::RowGeometry(geometry) if row_ranges_overlap(geometry.rows, target) => {
            Some(geometry.rows == target && geometry.height.to_bits() == height.to_bits())
        }
        _ => None,
    }) == Some(true)
}

fn column_ranges_overlap(left: ColumnRange, right: ColumnRange) -> bool {
    left.start <= right.end && right.start <= left.end
}

fn row_ranges_overlap(left: RowRange, right: RowRange) -> bool {
    left.start <= right.end && right.start <= left.end
}

fn format_column_range(columns: ColumnRange) -> String {
    let start = Coordinate {
        column: columns.start,
        row: 1,
    }
    .column_name();
    let end = Coordinate {
        column: columns.end,
        row: 1,
    }
    .column_name();
    if columns.start == columns.end {
        start
    } else {
        format!("{start}:{end}")
    }
}

fn format_row_range(rows: RowRange) -> String {
    if rows.start == rows.end {
        rows.start.to_string()
    } else {
        format!("{}:{}", rows.start, rows.end)
    }
}

fn format_finite_number(value: f64) -> Option<String> {
    // Emit the same canonical spelling as `marksheet fmt`, so edited
    // directives need no further normalization. Non-finite values are
    // excluded before this helper is called.
    canonical_number(value).ok()
}

fn append_sheet_directive(
    source: &[u8],
    base: &ValidDocument,
    sheet: &SheetId,
    line: &str,
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    let insertion = base.document.source_map.sheet_insertion(sheet).or_else(|| {
        // A syntactically valid final `@sheet` may omit its final line ending.
        // It is still safe to append a new directive after adding that one
        // separator; recovered CSV/extension constructs were already rejected
        // by `ValidDocument::parse`.
        let location = base.document.source_map.sheet(sheet)?;
        let last_sheet = base
            .document
            .source_map
            .sheets()
            .iter()
            .map(|candidate| candidate.directive.line.start)
            .max()?;
        (location.directive.line.start == last_sheet)
            .then_some(ByteSpan::empty(u64::try_from(source.len()).ok()?))
    });
    let insertion = insertion.ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "sheet does not have a safe directive insertion point",
        )
    })?;
    append_directive(
        source,
        patches,
        insertion,
        line,
        index,
        "sheet directive insertion point has no local line-ending convention",
    )
}

fn append_directive(
    source: &[u8],
    patches: &mut Vec<SourcePatch>,
    insertion: ByteSpan,
    line: &str,
    index: usize,
    missing_newline_message: &'static str,
) -> Result<(), EditError> {
    let ends_on_newline = newline_before(source, insertion.start);
    let newline = ends_on_newline
        .or_else(|| newline_at_or_before(source, insertion.start))
        .ok_or_else(|| {
            operation_error(
                index,
                EditErrorKind::UnlocatableSource,
                missing_newline_message,
            )
        })?;
    let mut replacement = Vec::new();
    if ends_on_newline.is_none() {
        replacement.extend_from_slice(newline);
    }
    replacement.extend_from_slice(line.as_bytes());
    replacement.extend_from_slice(newline);
    push_patch(source, patches, insertion, replacement, index)
}

#[allow(clippy::too_many_arguments)]
fn plan_apply_style(
    source: &[u8],
    base: &ValidDocument,
    sheet: &SheetId,
    target: &ApplyTarget,
    style: &StyleId,
    defined_styles: &[StyleDefinitionResolution],
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    let effective_style = effective_style_id(defined_styles, style);
    if !base
        .workbook
        .styles
        .iter()
        .any(|candidate| candidate.id == effective_style)
        && !defined_styles
            .iter()
            .any(|candidate| candidate.created && candidate.effective == effective_style)
    {
        return Err(operation_error(
            index,
            EditErrorKind::TargetNotFound,
            "style does not exist",
        ));
    }
    let semantic_sheet = base
        .workbook
        .sheets
        .iter()
        .find(|candidate| &candidate.id == sheet)
        .ok_or_else(|| {
            operation_error(index, EditErrorKind::TargetNotFound, "sheet does not exist")
        })?;
    validate_apply_target(base, sheet, target, index)?;

    let last_application = semantic_sheet
        .items
        .iter()
        .rev()
        .find_map(|item| match item {
            SheetItem::Apply(apply) => Some(apply),
            _ => None,
        });
    if last_application.is_some_and(|apply| {
        &apply.target == target && apply.styles.as_slice() == std::slice::from_ref(&effective_style)
    }) {
        return Ok(());
    }

    let (insertion, replacement) = apply_style_patch(
        source,
        base,
        semantic_sheet,
        sheet,
        target,
        &effective_style,
        index,
    )?;
    push_patch(source, patches, insertion, replacement, index)
}

#[allow(clippy::too_many_arguments)]
fn apply_style_patch(
    source: &[u8],
    base: &ValidDocument,
    semantic_sheet: &marksheet_model::Sheet,
    sheet: &SheetId,
    target: &ApplyTarget,
    style: &StyleId,
    index: usize,
) -> Result<(ByteSpan, Vec<u8>), EditError> {
    let sheet_location = base.document.source_map.sheet(sheet).ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "sheet does not have one unambiguous declaration",
        )
    })?;
    let next_sheet_start = base
        .document
        .source_map
        .sheets()
        .iter()
        .filter_map(|location| {
            (location.directive.line.start > sheet_location.directive.line.start)
                .then_some(location.directive.line.start)
        })
        .min()
        .unwrap_or_else(|| u64::try_from(source.len()).unwrap_or(u64::MAX));
    let apply_locations = base
        .document
        .source_map
        .applies()
        .iter()
        .filter(|location| {
            location.directive.line.start > sheet_location.directive.line.start
                && location.directive.line.start < next_sheet_start
        })
        .collect::<Vec<_>>();
    let semantic_apply_count = semantic_sheet
        .items
        .iter()
        .filter(|item| matches!(item, SheetItem::Apply(_)))
        .count();
    if apply_locations.len() != semantic_apply_count {
        return Err(operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "not every existing style application has an unambiguous source location",
        ));
    }

    let insertion = apply_locations
        .last()
        .map_or_else(
            || {
                base.document.source_map.sheet_insertion(sheet).or_else(|| {
                    // A valid last sheet may end without a physical
                    // newline. Add its separator as part of this insertion.
                    (next_sheet_start == u64::try_from(source.len()).unwrap_or(u64::MAX))
                        .then_some(ByteSpan::empty(next_sheet_start))
                })
            },
            |location| Some(ByteSpan::empty(location.directive.line.end)),
        )
        .ok_or_else(|| {
            operation_error(
                index,
                EditErrorKind::UnlocatableSource,
                "sheet does not have a safe directive insertion point",
            )
        })?;
    let line_terminated = newline_before(source, insertion.start);
    let newline = line_terminated
        .or_else(|| newline_at_or_before(source, insertion.start))
        .ok_or_else(|| {
            operation_error(
                index,
                EditErrorKind::UnlocatableSource,
                "style application insertion point has no local line-ending convention",
            )
        })?;
    let mut replacement = Vec::new();
    if line_terminated.is_none() {
        replacement.extend_from_slice(newline);
    }
    replacement.extend_from_slice(
        format!("@apply {} {}", format_apply_target(target), style.as_str()).as_bytes(),
    );
    replacement.extend_from_slice(newline);
    Ok((insertion, replacement))
}

fn validate_apply_target(
    base: &ValidDocument,
    sheet: &SheetId,
    target: &ApplyTarget,
    index: usize,
) -> Result<(), EditError> {
    let ApplyTarget::Table { table, region } = target else {
        // Ranges are permitted independently of authored occupancy; this is
        // how a style can intentionally cover future values in sparse sheets.
        return Ok(());
    };
    let table_index = base.prepared.table(table).ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::TargetNotFound,
            "style application table does not exist",
        )
    })?;
    if &table_index.sheet != sheet {
        return Err(operation_error(
            index,
            EditErrorKind::TargetNotFound,
            "style application table is not owned by the target sheet",
        ));
    }
    if let TableRegion::Column { header } = region {
        if !table_index.headers.contains_key(header) {
            return Err(operation_error(
                index,
                EditErrorKind::TargetNotFound,
                "style application table header does not exist",
            ));
        }
    }
    Ok(())
}

fn format_apply_target(target: &ApplyTarget) -> String {
    match target {
        ApplyTarget::Range(range) => range.to_string(),
        ApplyTarget::Table { table, region } => {
            let region = match region {
                TableRegion::Headers => "#Headers".to_owned(),
                TableRegion::Data => "#Data".to_owned(),
                TableRegion::Column { header } => header.replace(']', "]]"),
            };
            format!("{table}[{region}]")
        }
    }
}

#[derive(Clone, Copy)]
enum MoveOwner<'a> {
    Block(&'a Block),
    Table(&'a Table),
}

impl<'a> MoveOwner<'a> {
    fn block(self) -> &'a Block {
        match self {
            Self::Block(block) => block,
            Self::Table(table) => &table.block,
        }
    }
}

fn plan_move_block(
    source_bytes: &[u8],
    base: &ValidDocument,
    sheet_id: &SheetId,
    source: Range,
    destination: Coordinate,
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    validate_move_range(source, destination, index)?;
    let sheet = base
        .workbook
        .sheets
        .iter()
        .find(|candidate| &candidate.id == sheet_id)
        .ok_or_else(|| {
            operation_error(index, EditErrorKind::TargetNotFound, "sheet does not exist")
        })?;
    let owner = find_move_owner(sheet, source, index)?;
    let destination_range = validate_move_destination(sheet, source, destination, index)?;
    if destination_range == source {
        return Ok(());
    }
    plan_move_scoped_targets(
        source_bytes,
        base,
        sheet,
        source,
        destination,
        index,
        patches,
    )?;
    let anchor_span = move_anchor_span(base, owner, index)?;
    push_patch(
        source_bytes,
        patches,
        anchor_span,
        destination.to_string().as_bytes(),
        index,
    )?;
    plan_move_reference_rewrites(
        source_bytes,
        base,
        sheet_id,
        source,
        destination,
        index,
        patches,
    )
}

fn find_move_owner(
    sheet: &marksheet_model::Sheet,
    source: Range,
    index: usize,
) -> Result<MoveOwner<'_>, EditError> {
    let mut exact_owner = None;
    let mut intersects_footprint = false;
    for item in &sheet.items {
        let owner = match item {
            SheetItem::Block(block) => MoveOwner::Block(block),
            SheetItem::Table(table) => MoveOwner::Table(table),
            _ => continue,
        };
        let range = owner
            .block()
            .footprint()
            .and_then(marksheet_model::Footprint::range)
            .map_err(|error| {
                operation_error(
                    index,
                    EditErrorKind::InvalidMove,
                    format!("source footprint cannot be represented: {error}"),
                )
            })?;
        if range == source {
            exact_owner = Some(owner);
        } else if range.overlaps(source) {
            intersects_footprint = true;
        }
    }
    let Some(owner) = exact_owner else {
        let (kind, message) = if intersects_footprint {
            (
                EditErrorKind::PartialFootprint,
                "move source must match one complete block or table footprint",
            )
        } else {
            (
                EditErrorKind::TargetNotFound,
                "move source does not identify a block or table footprint",
            )
        };
        return Err(operation_error(index, kind, message));
    };
    Ok(owner)
}

fn validate_move_destination(
    sheet: &marksheet_model::Sheet,
    source: Range,
    destination: Coordinate,
    index: usize,
) -> Result<Range, EditError> {
    let destination_range = moved_range(source, destination).ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::InvalidMove,
            "move destination overflows the coordinate domain",
        )
    })?;
    if destination_range == source {
        return Ok(destination_range);
    }
    for item in &sheet.items {
        let other = match item {
            SheetItem::Block(block) => block,
            SheetItem::Table(table) => &table.block,
            _ => continue,
        };
        let other_range = other
            .footprint()
            .and_then(marksheet_model::Footprint::range)
            .map_err(|error| {
                operation_error(
                    index,
                    EditErrorKind::InvalidMove,
                    format!("destination footprint cannot be checked: {error}"),
                )
            })?;
        if other_range != source && other_range.overlaps(destination_range) {
            return Err(operation_error(
                index,
                EditErrorKind::DestinationOverlap,
                "move destination overlaps another authored footprint",
            ));
        }
    }
    Ok(destination_range)
}

fn move_anchor_span(
    base: &ValidDocument,
    owner: MoveOwner<'_>,
    index: usize,
) -> Result<ByteSpan, EditError> {
    let owner_span = owner
        .block()
        .origin
        .map(|origin| origin.span)
        .ok_or_else(|| {
            operation_error(
                index,
                EditErrorKind::UnlocatableSource,
                "move source has no source origin",
            )
        })?;
    let mut locations = base
        .document
        .source_map
        .csv_blocks()
        .iter()
        .filter(|location| location.span == owner_span);
    let location = locations.next().ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "move source does not have a located CSV construct",
        )
    })?;
    if locations.next().is_some() {
        return Err(operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "move source has ambiguous CSV construct locations",
        ));
    }
    location.anchor.ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "move source anchor token could not be located",
        )
    })
}

fn validate_move_range(
    source: Range,
    destination: Coordinate,
    index: usize,
) -> Result<(), EditError> {
    if source.start.column == 0
        || source.start.row == 0
        || source.end.column == 0
        || source.end.row == 0
        || source.start.column > source.end.column
        || source.start.row > source.end.row
        || destination.column == 0
        || destination.row == 0
    {
        return Err(operation_error(
            index,
            EditErrorKind::InvalidMove,
            "move coordinates must be ordered and use one-based axes",
        ));
    }
    Ok(())
}

fn moved_range(source: Range, destination: Coordinate) -> Option<Range> {
    let width = source.width().ok()?;
    let height = source.height().ok()?;
    Some(Range {
        start: destination,
        end: destination
            .offset(width.checked_sub(1)?, height.checked_sub(1)?)
            .ok()?,
    })
}

fn shift_move_range(target: Range, source: Range, destination: Coordinate) -> Option<Range> {
    Some(Range {
        start: shift_move_coordinate(target.start, source.start, destination)?,
        end: shift_move_coordinate(target.end, source.start, destination)?,
    })
}

fn shift_move_coordinate(
    coordinate: Coordinate,
    source: Coordinate,
    destination: Coordinate,
) -> Option<Coordinate> {
    Some(Coordinate {
        column: shift_move_axis(coordinate.column, source.column, destination.column)?,
        row: shift_move_axis(coordinate.row, source.row, destination.row)?,
    })
}

fn shift_move_axis(value: u64, source: u64, destination: u64) -> Option<u64> {
    if destination >= source {
        value.checked_add(destination - source)
    } else {
        value
            .checked_sub(source - destination)
            .filter(|axis| *axis > 0)
    }
}

#[allow(clippy::too_many_arguments)]
fn plan_move_scoped_targets(
    source_bytes: &[u8],
    base: &ValidDocument,
    sheet: &marksheet_model::Sheet,
    source: Range,
    destination: Coordinate,
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    for item in &sheet.items {
        let candidate = match item {
            SheetItem::Fill(Fill {
                target: FillTarget::Range(target),
                origin,
                ..
            }) => Some((*target, *origin, ScopedTargetKind::Fill)),
            SheetItem::Apply(marksheet_model::Apply {
                target: ApplyTarget::Range(target),
                origin,
                ..
            }) => Some((*target, *origin, ScopedTargetKind::Apply)),
            _ => None,
        };
        let Some((target, origin, kind)) = candidate else {
            continue;
        };
        let Some(rewritten) = moved_scoped_range(target, source, destination, index)? else {
            continue;
        };
        let origin = origin.map(|origin| origin.span).ok_or_else(|| {
            operation_error(
                index,
                EditErrorKind::UnlocatableSource,
                format!("moved {} target has no source origin", kind.description()),
            )
        })?;
        let span = locate_scoped_target(&base.document.source_map, kind, origin, index)?;
        push_patch(
            source_bytes,
            patches,
            span,
            rewritten.to_string().as_bytes(),
            index,
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ScopedTargetKind {
    Fill,
    Apply,
}

impl ScopedTargetKind {
    fn description(self) -> &'static str {
        match self {
            Self::Fill => "fill",
            Self::Apply => "style",
        }
    }
}

fn locate_scoped_target(
    source_map: &SourceMap,
    kind: ScopedTargetKind,
    origin: ByteSpan,
    index: usize,
) -> Result<ByteSpan, EditError> {
    let targets = match kind {
        ScopedTargetKind::Fill => source_map
            .fills()
            .iter()
            .filter(|location| location.directive.line == origin)
            .map(|location| location.target)
            .collect::<Vec<_>>(),
        ScopedTargetKind::Apply => source_map
            .applies()
            .iter()
            .filter(|location| location.directive.line == origin)
            .map(|location| location.target)
            .collect::<Vec<_>>(),
    };
    if targets.len() != 1 {
        return Err(operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            format!(
                "moved {} target does not have one source location",
                kind.description()
            ),
        ));
    }
    targets[0].ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            format!(
                "moved {} target token could not be located",
                kind.description()
            ),
        )
    })
}

fn moved_scoped_range(
    target: Range,
    source: Range,
    destination: Coordinate,
    index: usize,
) -> Result<Option<Range>, EditError> {
    let fully_contained = source.contains(target.start) && source.contains(target.end);
    if fully_contained {
        return shift_move_range(target, source, destination)
            .map(Some)
            .ok_or_else(|| {
                operation_error(
                    index,
                    EditErrorKind::InvalidMove,
                    "moving a sheet-scoped target exceeds the coordinate domain",
                )
            });
    }
    if source.overlaps(target) {
        return Err(operation_error(
            index,
            EditErrorKind::PartialFootprint,
            "a coordinate fill or style target partially overlaps the moved footprint",
        ));
    }
    Ok(None)
}

fn move_rewrite(
    moved_sheet: &SheetId,
    source: Range,
    destination: Coordinate,
    formula_sheet: &SheetId,
    formula_origin: Option<Coordinate>,
) -> FormulaRewrite {
    FormulaRewrite::MoveA1 {
        movement: A1Move {
            moved_sheet: moved_sheet.clone(),
            source,
            destination,
            formula_sheet: formula_sheet.clone(),
            formula_origin,
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn plan_move_reference_rewrites(
    source_bytes: &[u8],
    base: &ValidDocument,
    moved_sheet: &SheetId,
    source: Range,
    destination: Coordinate,
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    for sheet in &base.workbook.sheets {
        for item in &sheet.items {
            let block = match item {
                SheetItem::Block(block) => block,
                SheetItem::Table(table) => &table.block,
                _ => continue,
            };
            plan_move_formulas_in_block(
                source_bytes,
                &base.document.source_map,
                &sheet.id,
                block,
                moved_sheet,
                source,
                destination,
                index,
                patches,
            )?;
        }
    }

    for sheet in &base.workbook.sheets {
        for item in &sheet.items {
            let SheetItem::Fill(fill) = item else {
                continue;
            };
            let fill_span = fill.origin.map(|origin| origin.span).ok_or_else(|| {
                operation_error(
                    index,
                    EditErrorKind::UnlocatableSource,
                    "fill formula has no source origin",
                )
            })?;
            let mut locations = base
                .document
                .source_map
                .fills()
                .iter()
                .filter(|location| location.directive.line == fill_span);
            let location = locations.next().ok_or_else(|| {
                operation_error(
                    index,
                    EditErrorKind::UnlocatableSource,
                    "fill formula does not have a source location",
                )
            })?;
            if locations.next().is_some() {
                return Err(operation_error(
                    index,
                    EditErrorKind::UnlocatableSource,
                    "fill formula has ambiguous source locations",
                ));
            }
            let formula_span = location.formula.ok_or_else(|| {
                operation_error(
                    index,
                    EditErrorKind::UnlocatableSource,
                    "fill formula token could not be located",
                )
            })?;
            let formula_origin = fill_formula_origin(base, fill, index)?;
            let rewrite = move_rewrite(
                moved_sheet,
                source,
                destination,
                &sheet.id,
                Some(formula_origin),
            );
            plan_plain_formula_rewrite(source_bytes, formula_span, &rewrite, index, patches)?;
        }
    }

    for name in &base.workbook.names {
        let formula_sheet = match &name.target {
            marksheet_model::NameTarget::Cell(target) => &target.sheet,
            marksheet_model::NameTarget::Range(target) => &target.sheet,
            marksheet_model::NameTarget::TableColumn { .. } => continue,
        };
        let location = base.document.source_map.name(&name.id).ok_or_else(|| {
            operation_error(
                index,
                EditErrorKind::UnlocatableSource,
                "direct A1 name target does not have one unambiguous declaration",
            )
        })?;
        let target_span = location.target.ok_or_else(|| {
            operation_error(
                index,
                EditErrorKind::UnlocatableSource,
                "direct A1 name target token could not be located",
            )
        })?;
        let rewrite = move_rewrite(moved_sheet, source, destination, formula_sheet, None);
        plan_name_target_rewrite(source_bytes, target_span, &rewrite, index, patches)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn plan_move_formulas_in_block(
    source_bytes: &[u8],
    source_map: &SourceMap,
    formula_sheet: &SheetId,
    block: &Block,
    moved_sheet: &SheetId,
    source: Range,
    destination: Coordinate,
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    for (row_offset, row) in block.cells.iter().enumerate() {
        for (column_offset, cell) in row.iter().enumerate() {
            let Value::Formula(formula) = &cell.value else {
                continue;
            };
            let formula_origin = block
                .anchor
                .offset(
                    u64::try_from(column_offset).map_err(|_| {
                        operation_error(
                            index,
                            EditErrorKind::InvalidMove,
                            "formula column offset exceeds the coordinate domain",
                        )
                    })?,
                    u64::try_from(row_offset).map_err(|_| {
                        operation_error(
                            index,
                            EditErrorKind::InvalidMove,
                            "formula row offset exceeds the coordinate domain",
                        )
                    })?,
                )
                .map_err(|error| {
                    operation_error(
                        index,
                        EditErrorKind::InvalidMove,
                        format!("formula origin cannot be represented: {error}"),
                    )
                })?;
            let location = source_map
                .cell(formula_sheet, formula_origin)
                .ok_or_else(|| {
                    operation_error(
                        index,
                        EditErrorKind::UnlocatableSource,
                        "formula cell does not have one unambiguous source field",
                    )
                })?;
            let rewrite = move_rewrite(
                moved_sheet,
                source,
                destination,
                formula_sheet,
                Some(formula_origin),
            );
            let result = rewrite_formula_text(formula.as_str(), &[rewrite])
                .map_err(|error| rewrite_error(index, &error))?;
            for formula_patch in result.patches {
                let raw_span = csv_formula_span(
                    source_bytes,
                    location.field,
                    formula.as_str(),
                    formula_patch.span,
                )
                .ok_or_else(|| {
                    operation_error(
                        index,
                        EditErrorKind::UnlocatableSource,
                        "moved formula token could not be mapped through its CSV spelling",
                    )
                })?;
                push_patch(
                    source_bytes,
                    patches,
                    raw_span,
                    formula_patch.replacement.as_bytes(),
                    index,
                )?;
            }
        }
    }
    Ok(())
}

fn fill_formula_origin(
    base: &ValidDocument,
    fill: &Fill,
    index: usize,
) -> Result<Coordinate, EditError> {
    match &fill.target {
        FillTarget::Range(range) => Ok(range.start),
        FillTarget::TableColumn { table, header } => base
            .prepared
            .table(table)
            .and_then(|table| table.data_column(header))
            .map(|range| range.start)
            .ok_or_else(|| {
                operation_error(
                    index,
                    EditErrorKind::UnlocatableSource,
                    "table fill formula origin could not be resolved",
                )
            }),
    }
}

fn plan_rename_sheet_id(
    source: &[u8],
    base: &ValidDocument,
    old: &SheetId,
    new: &SheetId,
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    if !base.workbook.sheets.iter().any(|sheet| &sheet.id == old) {
        return Err(operation_error(
            index,
            EditErrorKind::TargetNotFound,
            "sheet to rename does not exist",
        ));
    }
    if old == new {
        return Ok(());
    }
    // Unlike names, sheet identifiers are never bare in formula syntax --
    // a reference always carries a `!` sigil (SPEC.md section 13.2) -- so a
    // sheet id that resembles a cell address or a boolean literal is not
    // ambiguous and does not need the `validate_name_identifier` rejection.
    if base.workbook.sheets.iter().any(|sheet| &sheet.id == new) {
        return Err(operation_error(
            index,
            EditErrorKind::IdentifierCollision,
            "new sheet identifier is already in use",
        ));
    }
    let declaration = base.document.source_map.sheet(old).ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "sheet does not have one unambiguous declaration",
        )
    })?;
    let id_span = declaration.id.ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "sheet identifier token could not be located",
        )
    })?;
    push_patch(source, patches, id_span, new.as_str().as_bytes(), index)?;
    plan_reference_rewrites(
        source,
        base,
        &FormulaRewrite::RenameSheet {
            from: old.clone(),
            to: new.clone(),
        },
        true,
        index,
        patches,
    )
}

fn plan_rename_name_id(
    source: &[u8],
    base: &ValidDocument,
    old: &NameId,
    new: &NameId,
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    if !base.workbook.names.iter().any(|name| &name.id == old) {
        return Err(operation_error(
            index,
            EditErrorKind::TargetNotFound,
            "name to rename does not exist",
        ));
    }
    if old == new {
        return Ok(());
    }
    validate_name_identifier(new, index)?;
    let identifier_in_use = base.workbook.names.iter().any(|name| &name.id == new)
        || base
            .workbook
            .sheets
            .iter()
            .flat_map(|sheet| &sheet.items)
            .any(
                |item| matches!(item, SheetItem::Table(table) if table.id.as_str() == new.as_str()),
            );
    if identifier_in_use {
        return Err(operation_error(
            index,
            EditErrorKind::IdentifierCollision,
            "new name identifier is already in use",
        ));
    }
    let declaration = base.document.source_map.name(old).ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "name does not have one unambiguous declaration",
        )
    })?;
    let id_span = declaration.id.ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "name identifier token could not be located",
        )
    })?;
    push_patch(source, patches, id_span, new.as_str().as_bytes(), index)?;
    plan_reference_rewrites(
        source,
        base,
        &FormulaRewrite::RenameName {
            from: old.clone(),
            to: new.clone(),
        },
        false,
        index,
        patches,
    )
}

/// Rejects new name identifiers the document grammar forbids (SPEC.md
/// section 4.1): the boolean literals `true`/`false`, and any spelling that
/// would parse as an A1 or R1C1 cell address. Bare names share formula
/// expression syntax with cell references and boolean literals, so a
/// colliding spelling would be ambiguous. Mirrors the checks `lower_name`
/// applies when a document is parsed, so a rename cannot plan and patch its
/// way past the same rule and fail only on final whole-result validation.
fn validate_name_identifier(new: &NameId, index: usize) -> Result<(), EditError> {
    let value = new.as_str();
    if matches!(value, "true" | "false") {
        return Err(operation_error(
            index,
            EditErrorKind::InvalidIdentifier,
            "boolean literals are reserved and cannot be workbook names",
        ));
    }
    if resembles_cell_address(value) {
        return Err(operation_error(
            index,
            EditErrorKind::InvalidIdentifier,
            "a name cannot resemble a cell address",
        ));
    }
    Ok(())
}

fn plan_reference_rewrites(
    source: &[u8],
    base: &ValidDocument,
    rewrite: &FormulaRewrite,
    rewrite_name_targets: bool,
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    for sheet in &base.workbook.sheets {
        for item in &sheet.items {
            match item {
                SheetItem::Block(block) => plan_block_formula_rewrites(
                    source,
                    &base.document.source_map,
                    &sheet.id,
                    block,
                    rewrite,
                    index,
                    patches,
                )?,
                SheetItem::Table(table) => plan_block_formula_rewrites(
                    source,
                    &base.document.source_map,
                    &sheet.id,
                    &table.block,
                    rewrite,
                    index,
                    patches,
                )?,
                _ => {}
            }
        }
    }

    let semantic_fill_count = base
        .workbook
        .sheets
        .iter()
        .flat_map(|sheet| &sheet.items)
        .filter(|item| matches!(item, SheetItem::Fill(_)))
        .count();
    if base.document.source_map.fills().len() != semantic_fill_count {
        return Err(operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "not every @fill formula has an unambiguous source location",
        ));
    }
    for fill in base.document.source_map.fills() {
        let span = fill.formula.ok_or_else(|| {
            operation_error(
                index,
                EditErrorKind::UnlocatableSource,
                "@fill formula token could not be located",
            )
        })?;
        plan_plain_formula_rewrite(source, span, rewrite, index, patches)?;
    }

    if rewrite_name_targets {
        if base.document.source_map.names().len() != base.workbook.names.len() {
            return Err(operation_error(
                index,
                EditErrorKind::UnlocatableSource,
                "not every @name target has an unambiguous source location",
            ));
        }
        for name in base.document.source_map.names() {
            let span = name.target.ok_or_else(|| {
                operation_error(
                    index,
                    EditErrorKind::UnlocatableSource,
                    "@name target token could not be located",
                )
            })?;
            plan_name_target_rewrite(source, span, rewrite, index, patches)?;
        }
    }
    Ok(())
}

fn plan_block_formula_rewrites(
    source: &[u8],
    source_map: &SourceMap,
    sheet: &SheetId,
    block: &marksheet_model::Block,
    rewrite: &FormulaRewrite,
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    for (row_offset, row) in block.cells.iter().enumerate() {
        for (column_offset, cell) in row.iter().enumerate() {
            let Value::Formula(formula) = &cell.value else {
                continue;
            };
            let coordinate = block
                .anchor
                .offset(
                    u64::try_from(column_offset).map_err(|_| {
                        operation_error(
                            index,
                            EditErrorKind::UnlocatableSource,
                            "cell column offset exceeds the coordinate domain",
                        )
                    })?,
                    u64::try_from(row_offset).map_err(|_| {
                        operation_error(
                            index,
                            EditErrorKind::UnlocatableSource,
                            "cell row offset exceeds the coordinate domain",
                        )
                    })?,
                )
                .map_err(|error| {
                    operation_error(
                        index,
                        EditErrorKind::UnlocatableSource,
                        format!("formula coordinate could not be located: {error}"),
                    )
                })?;
            let location = source_map.cell(sheet, coordinate).ok_or_else(|| {
                operation_error(
                    index,
                    EditErrorKind::UnlocatableSource,
                    "formula cell does not have one unambiguous source field",
                )
            })?;
            let result = rewrite_formula_text(formula.as_str(), std::slice::from_ref(rewrite))
                .map_err(|error| rewrite_error(index, &error))?;
            for formula_patch in result.patches {
                let raw_span =
                    csv_formula_span(source, location.field, formula.as_str(), formula_patch.span)
                        .ok_or_else(|| {
                            operation_error(
                                index,
                                EditErrorKind::UnlocatableSource,
                                "formula token could not be mapped through its CSV field spelling",
                            )
                        })?;
                push_patch(
                    source,
                    patches,
                    raw_span,
                    formula_patch.replacement.as_bytes(),
                    index,
                )?;
            }
        }
    }
    Ok(())
}

fn plan_plain_formula_rewrite(
    source: &[u8],
    span: ByteSpan,
    rewrite: &FormulaRewrite,
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    let text = source_text(source, span).ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "formula source span is not valid UTF-8",
        )
    })?;
    let result = rewrite_formula_text(text, std::slice::from_ref(rewrite))
        .map_err(|error| rewrite_error(index, &error))?;
    append_relative_formula_patches(source, span.start, result.patches, index, patches)
}

fn plan_name_target_rewrite(
    source: &[u8],
    span: ByteSpan,
    rewrite: &FormulaRewrite,
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    let target = source_text(source, span).ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "name target span is not valid UTF-8",
        )
    })?;
    let synthetic = format!("={target}");
    let result = rewrite_formula_text(&synthetic, std::slice::from_ref(rewrite))
        .map_err(|error| rewrite_error(index, &error))?;
    for formula_patch in result.patches {
        if formula_patch.span.start == 0 {
            return Err(operation_error(
                index,
                EditErrorKind::ReferenceRewrite,
                "name-target rewrite unexpectedly touched the synthetic formula marker",
            ));
        }
        let relative = ByteSpan {
            start: formula_patch.span.start - 1,
            end: formula_patch.span.end - 1,
        };
        let absolute = offset_span(span.start, relative).ok_or_else(|| {
            operation_error(
                index,
                EditErrorKind::UnlocatableSource,
                "name-target rewrite span overflowed the source coordinate space",
            )
        })?;
        push_patch(
            source,
            patches,
            absolute,
            formula_patch.replacement.as_bytes(),
            index,
        )?;
    }
    Ok(())
}

fn append_relative_formula_patches(
    source: &[u8],
    base_offset: u64,
    formula_patches: Vec<FormulaPatch>,
    index: usize,
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    for formula_patch in formula_patches {
        let span = offset_span(base_offset, formula_patch.span).ok_or_else(|| {
            operation_error(
                index,
                EditErrorKind::UnlocatableSource,
                "formula rewrite span overflowed the source coordinate space",
            )
        })?;
        push_patch(
            source,
            patches,
            span,
            formula_patch.replacement.as_bytes(),
            index,
        )?;
    }
    Ok(())
}

fn csv_formula_span(
    source: &[u8],
    field_span: ByteSpan,
    decoded_formula: &str,
    decoded_span: ByteSpan,
) -> Option<ByteSpan> {
    if decoded_span.end > u64::try_from(decoded_formula.len()).ok()? {
        return None;
    }
    let field = source_slice(source, field_span)?;
    if !(field.starts_with(b"\"") && field.ends_with(b"\"") && field.len() >= 2) {
        return offset_span(field_span.start, decoded_span)
            .filter(|span| span.end <= field_span.end);
    }

    let content = &field[1..field.len() - 1];
    let mut raw_boundaries = Vec::with_capacity(decoded_formula.len() + 1);
    raw_boundaries.push(field_span.start.checked_add(1)?);
    let mut raw = 0_usize;
    let mut decoded = Vec::with_capacity(decoded_formula.len());
    while raw < content.len() {
        if content[raw] == b'"' && content.get(raw + 1) == Some(&b'"') {
            decoded.push(b'"');
            raw += 2;
        } else if content[raw] == b'\r' {
            // Keep these decoded boundaries in lockstep with the CSV scanner:
            // an embedded CRLF (and its malformed lone-CR recovery) is one
            // decoded LF.  The boundary after that LF must be after both raw
            // bytes of a CRLF so a formula token following a physical line
            // break maps to its actual source offset.
            decoded.push(b'\n');
            raw += 1;
            if content.get(raw) == Some(&b'\n') {
                raw += 1;
            }
        } else {
            decoded.push(content[raw]);
            raw += 1;
        }
        raw_boundaries.push(field_span.start.checked_add(1 + u64::try_from(raw).ok()?)?);
    }
    if decoded != decoded_formula.as_bytes() {
        return None;
    }
    Some(ByteSpan {
        start: *raw_boundaries.get(usize::try_from(decoded_span.start).ok()?)?,
        end: *raw_boundaries.get(usize::try_from(decoded_span.end).ok()?)?,
    })
}

fn push_patch(
    source: &[u8],
    patches: &mut Vec<SourcePatch>,
    span: ByteSpan,
    replacement: impl AsRef<[u8]>,
    index: usize,
) -> Result<(), EditError> {
    let current = source_slice(source, span).ok_or_else(|| {
        operation_error(
            index,
            EditErrorKind::UnlocatableSource,
            "source location is outside the transaction snapshot",
        )
    })?;
    let replacement = replacement.as_ref();
    if current != replacement {
        patches.push(SourcePatch::new(span, replacement.to_vec()));
    }
    Ok(())
}

fn remove_unchanged_patches(
    source: &[u8],
    patches: &mut Vec<SourcePatch>,
) -> Result<(), EditError> {
    for patch in patches.iter() {
        source_slice(source, patch.span).ok_or_else(|| {
            EditError::new(
                EditErrorKind::PatchPlan,
                None,
                "planned patch is outside the source snapshot",
            )
        })?;
    }
    patches.retain(|patch| source_slice(source, patch.span) != Some(&patch.replacement));
    Ok(())
}

fn normalize_combined_patches(
    mut patches: Vec<SourcePatch>,
) -> Result<Vec<SourcePatch>, EditError> {
    // Sorting first turns the all-pairs comparison this used to do into a
    // single linear scan against just the most recently accepted patch.
    // Accepted patches are pairwise non-overlapping by construction, so once
    // sorted by `patch_order` their `end` offsets are monotonically
    // non-decreasing; a later patch can only conflict with the accepted span
    // that has the greatest `end` so far, which is always the last one
    // pushed. The sort is stable, so patches that land on the exact same
    // span still merge in their original relative order.
    patches.sort_by_key(patch_order);
    let mut normalized: Vec<SourcePatch> = Vec::with_capacity(patches.len());
    for patch in patches {
        if let Some(last) = normalized.last_mut() {
            if patch.span == last.span {
                if patch.span.is_empty() {
                    last.replacement.extend_from_slice(&patch.replacement);
                    continue;
                }
                if patch.replacement == last.replacement {
                    continue;
                }
                return Err(EditError::new(
                    EditErrorKind::UnsupportedOperationCombination,
                    None,
                    "operations plan different replacements for the same source span",
                ));
            }
            if patch.span.overlaps(last.span) {
                return Err(EditError::new(
                    EditErrorKind::UnsupportedOperationCombination,
                    None,
                    "operations plan overlapping source replacements",
                ));
            }
        }
        normalized.push(patch);
    }
    Ok(normalized)
}

fn encode_json_string(value: &str) -> Vec<u8> {
    let mut encoded = String::with_capacity(value.len() + 2);
    encoded.push('"');
    for character in value.chars() {
        match character {
            '"' => encoded.push_str("\\\""),
            '\\' => encoded.push_str("\\\\"),
            '\u{08}' => encoded.push_str("\\b"),
            '\u{0c}' => encoded.push_str("\\f"),
            '\n' => encoded.push_str("\\n"),
            '\r' => encoded.push_str("\\r"),
            '\t' => encoded.push_str("\\t"),
            '\u{00}'..='\u{1f}' => {
                use fmt::Write as _;
                write!(encoded, "\\u{:04x}", u32::from(character))
                    .expect("writing to a String is infallible");
            }
            _ => encoded.push(character),
        }
    }
    encoded.push('"');
    encoded.into_bytes()
}

fn encode_json_string_text(value: &str) -> String {
    // `encode_json_string` only emits ASCII syntax plus UTF-8 source
    // characters, so this conversion cannot fail. Keeping the byte-oriented
    // primitive avoids a second implementation for source patches.
    String::from_utf8(encode_json_string(value)).expect("JSON string encoder emits UTF-8")
}

fn table_newline(source: &[u8], body: ByteSpan) -> &'static [u8] {
    let bytes = source_slice(source, body).unwrap_or_default();
    if bytes.ends_with(b"\r\n") {
        return b"\r\n";
    }
    if bytes.ends_with(b"\n") {
        return b"\n";
    }
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'\r' {
            return if bytes.get(index + 1) == Some(&b'\n') {
                b"\r\n"
            } else {
                b"\r"
            };
        }
        if *byte == b'\n' {
            return b"\n";
        }
    }
    if source.windows(2).any(|window| window == b"\r\n") {
        b"\r\n"
    } else if source.contains(&b'\r') && !source.contains(&b'\n') {
        b"\r"
    } else {
        b"\n"
    }
}

fn newline_before(source: &[u8], offset: u64) -> Option<&'static [u8]> {
    let offset = usize::try_from(offset).ok()?;
    if source.get(offset.saturating_sub(2)..offset) == Some(b"\r\n") {
        Some(b"\r\n")
    } else if source.get(offset.checked_sub(1)?..offset) == Some(b"\n") {
        Some(b"\n")
    } else if source.get(offset.checked_sub(1)?..offset) == Some(b"\r") {
        Some(b"\r")
    } else {
        None
    }
}

fn newline_at_or_before(source: &[u8], offset: u64) -> Option<&'static [u8]> {
    let offset = usize::try_from(offset).ok()?.min(source.len());
    if let Some(newline) = source[..offset].iter().rposition(|byte| *byte == b'\n') {
        return if newline > 0 && source[newline - 1] == b'\r' {
            Some(b"\r\n")
        } else {
            Some(b"\n")
        };
    }
    source[..offset]
        .iter()
        .rposition(|byte| *byte == b'\r')
        .map(|_| b"\r".as_slice())
}

fn patch_order(patch: &SourcePatch) -> (u64, u8, u64) {
    (
        patch.span.start,
        u8::from(!patch.span.is_empty()),
        patch.span.end,
    )
}

fn source_slice(source: &[u8], span: ByteSpan) -> Option<&[u8]> {
    source.get(usize::try_from(span.start).ok()?..usize::try_from(span.end).ok()?)
}

fn source_text(source: &[u8], span: ByteSpan) -> Option<&str> {
    str::from_utf8(source_slice(source, span)?).ok()
}

fn offset_span(base: u64, relative: ByteSpan) -> Option<ByteSpan> {
    Some(ByteSpan {
        start: base.checked_add(relative.start)?,
        end: base.checked_add(relative.end)?,
    })
}

fn operation_error(index: usize, kind: EditErrorKind, message: impl Into<String>) -> EditError {
    EditError::new(kind, Some(index), message)
}

fn encode_error(index: usize, error: EncodeError) -> EditError {
    operation_error(index, EditErrorKind::InvalidValue, error.to_string())
}

fn rewrite_error(index: usize, error: &FormulaRewriteError) -> EditError {
    operation_error(index, EditErrorKind::ReferenceRewrite, error.to_string())
}

fn patch_error(error: &PatchError) -> EditError {
    EditError::new(EditErrorKind::PatchPlan, None, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use marksheet_model::FormulaSource;
    use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

    fn coordinate(value: &str) -> Coordinate {
        Coordinate::parse(value).unwrap()
    }

    fn sheet(value: &str) -> SheetId {
        SheetId::parse(value).unwrap()
    }

    fn table(value: &str) -> TableId {
        TableId::parse(value).unwrap()
    }

    fn range(value: &str) -> Range {
        Range::parse(value).unwrap()
    }

    fn name(value: &str) -> NameId {
        NameId::parse(value).unwrap()
    }

    fn style_id(value: &str) -> StyleId {
        StyleId::parse(value).unwrap()
    }

    fn execute_one(source: &[u8], operation: EditOperation) -> EditResult {
        EditTransaction::single(operation).execute(source).unwrap()
    }

    /// Reads one cell of the single-column block of a bare CSV result.
    fn bare_csv_cell(result: &EditResult, row: usize) -> &Value {
        let block = result
            .workbook
            .sheets
            .iter()
            .flat_map(|sheet| &sheet.items)
            .find_map(|item| match item {
                SheetItem::Block(block) => Some(block),
                _ => None,
            })
            .expect("bare CSV lowers to one block");
        &block.cells[row - 1][0].value
    }

    fn assert_undo(result: &EditResult, original: &[u8]) {
        assert_eq!(
            result
                .inverse_transaction
                .patch_set()
                .apply(&result.source)
                .unwrap(),
            original
        );
        assert_eq!(
            result
                .inverse_transaction
                .execute(&result.source)
                .unwrap()
                .source,
            original
        );
    }

    /// The deprecated `EditResult::inverse` field still compiles and carries
    /// exactly the data behind `inverse_transaction.patch_set()`, so callers
    /// written against the pre-deprecation API keep working.
    #[test]
    #[allow(deprecated)]
    fn deprecated_inverse_field_mirrors_the_validated_inverse_transaction() {
        let original = include_bytes!("../../../tests/edit/scalar_csv_quote.before.ms");
        let result = execute_one(
            original,
            EditOperation::SetCell {
                sheet: sheet("data"),
                coordinate: coordinate("B2"),
                value: Value::Text("two, too".to_owned()),
            },
        );
        assert!(result.changed());
        assert_eq!(&result.inverse, result.inverse_transaction.patch_set());
        assert_eq!(result.inverse.apply(&result.source).unwrap(), original);
    }

    #[test]
    fn set_cell_matches_source_fixture_and_preserves_extension_bytes() {
        let before = include_bytes!("../../../tests/edit/scalar_csv_quote.before.ms");
        let after = include_bytes!("../../../tests/edit/scalar_csv_quote.after.ms");
        let result = execute_one(
            before,
            EditOperation::SetCell {
                sheet: sheet("data"),
                coordinate: coordinate("B2"),
                value: Value::Text("two, too".to_owned()),
            },
        );

        assert_eq!(result.source, after);
        assert_eq!(result.patches.patches().len(), 1);
        assert_eq!(
            result.patches.patches()[0].span,
            ByteSpan { start: 68, end: 69 }
        );
        assert_undo(&result, before);
    }

    #[test]
    fn set_formula_changes_only_the_selected_field() {
        let before = include_bytes!("../../../tests/edit/formula_field.before.ms");
        let after = include_bytes!("../../../tests/edit/formula_field.after.ms");
        let result = execute_one(
            before,
            EditOperation::SetCell {
                sheet: sheet("data"),
                coordinate: coordinate("B2"),
                value: Value::Formula(FormulaSource::new("=A2*3").unwrap()),
            },
        );

        assert_eq!(result.source, after);
        assert_undo(&result, before);
    }

    #[test]
    fn bare_csv_set_cell_preserves_the_selected_source_form() {
        let source = b"value\ntail\n";
        let marker = execute_one(
            source,
            EditOperation::SetCell {
                sheet: sheet(marksheet_syntax::BARE_CSV_SHEET_ID),
                coordinate: coordinate("A1"),
                value: Value::Text("#!marksheet 0.1".to_owned()),
            },
        );
        assert_eq!(marker.source, b"\"#!marksheet 0.1\"\ntail\n");
        assert!(marksheet_syntax::parse(&marker.source).is_bare_csv());

        let aligned_signature = execute_one(
            source,
            EditOperation::SetCell {
                sheet: sheet(marksheet_syntax::BARE_CSV_SHEET_ID),
                coordinate: coordinate("A1"),
                value: Value::Text("A │ B".to_owned()),
            },
        );
        assert_eq!(aligned_signature.source, "\"A │ B\"\ntail\n".as_bytes());
        assert!(marksheet_syntax::parse(&aligned_signature.source).is_bare_csv());

        let end = execute_one(
            source,
            EditOperation::SetCell {
                sheet: sheet(marksheet_syntax::BARE_CSV_SHEET_ID),
                coordinate: coordinate("A2"),
                value: Value::Text("@end".to_owned()),
            },
        );
        assert_eq!(end.source, b"value\n@end\n");
        assert!(marksheet_syntax::parse(&end.source).is_bare_csv());
    }

    #[test]
    fn bare_csv_set_cell_quotes_a_markdown_table_signature() {
        // The delimiter row is the second physical line, so a sole-field edit
        // there must stay quoted or the two-row prefix selects Markdown.
        let source = b"a|b\nx\n";
        let delimiter_row = execute_one(
            source,
            EditOperation::SetCell {
                sheet: sheet(marksheet_syntax::BARE_CSV_SHEET_ID),
                coordinate: coordinate("A2"),
                value: Value::Text("---|---".to_owned()),
            },
        );
        assert_eq!(delimiter_row.source, b"a|b\n\"---|---\"\n");
        assert!(marksheet_syntax::parse(&delimiter_row.source).is_bare_csv());
        assert_eq!(
            bare_csv_cell(&delimiter_row, 2),
            &Value::Text("---|---".to_owned())
        );
        assert_undo(&delimiter_row, source);

        // A header edit participates in the same signature: quoting changes
        // the header width here, so the bare form remains expressible.
        let delimiter_tail = b"x\n---|---\n";
        let header_row = execute_one(
            delimiter_tail,
            EditOperation::SetCell {
                sheet: sheet(marksheet_syntax::BARE_CSV_SHEET_ID),
                coordinate: coordinate("A1"),
                value: Value::Text("|a|b".to_owned()),
            },
        );
        assert_eq!(header_row.source, b"\"|a|b\"\n---|---\n");
        assert!(marksheet_syntax::parse(&header_row.source).is_bare_csv());
        assert_eq!(
            bare_csv_cell(&header_row, 1),
            &Value::Text("|a|b".to_owned())
        );
        assert_undo(&header_row, delimiter_tail);

        // No spelling of this one field withdraws the signature — expressing
        // the value would require re-quoting the delimiter row, which a
        // focused edit does not touch — so the minimal spelling is kept and
        // the post-apply source-form check refuses instead of quoting
        // pointlessly: quoting a header cannot change its field count.
        let refused = EditTransaction::single(EditOperation::SetCell {
            sheet: sheet(marksheet_syntax::BARE_CSV_SHEET_ID),
            coordinate: coordinate("A1"),
            value: Value::Text("a|b".to_owned()),
        })
        .execute(delimiter_tail)
        .unwrap_err();
        assert_eq!(refused.kind, EditErrorKind::InvalidResult);

        // Line counting is physical, so a CRLF document and a document with
        // no final line ending reach the same conclusion.
        let crlf = execute_one(
            b"a|b\r\nx\r\n",
            EditOperation::SetCell {
                sheet: sheet(marksheet_syntax::BARE_CSV_SHEET_ID),
                coordinate: coordinate("A2"),
                value: Value::Text("---|---".to_owned()),
            },
        );
        assert_eq!(crlf.source, b"a|b\r\n\"---|---\"\r\n");
        assert!(marksheet_syntax::parse(&crlf.source).is_bare_csv());

        let unterminated = execute_one(
            b"a|b\nx",
            EditOperation::SetCell {
                sheet: sheet(marksheet_syntax::BARE_CSV_SHEET_ID),
                coordinate: coordinate("A2"),
                value: Value::Text("---|---".to_owned()),
            },
        );
        assert_eq!(unterminated.source, b"a|b\n\"---|---\"");
        assert!(marksheet_syntax::parse(&unterminated.source).is_bare_csv());

        // Rows below the two-line prefix cannot select Markdown, so they keep
        // the minimal unquoted spelling.
        let tail_row = execute_one(
            b"a|b\nx\ny\n",
            EditOperation::SetCell {
                sheet: sheet(marksheet_syntax::BARE_CSV_SHEET_ID),
                coordinate: coordinate("A3"),
                value: Value::Text("---|---".to_owned()),
            },
        );
        assert_eq!(tail_row.source, b"a|b\nx\n---|---\n");
        assert!(marksheet_syntax::parse(&tail_row.source).is_bare_csv());
    }

    #[test]
    fn aligned_grid_set_cell_is_local_and_preserves_the_selected_source_form() {
        let source = "Name    │ Value │ Note\nalpha   │       │ keep\n".as_bytes();
        let value = execute_one(
            source,
            EditOperation::SetCell {
                sheet: sheet(marksheet_syntax::BARE_CSV_SHEET_ID),
                coordinate: coordinate("B2"),
                value: Value::Text("a │ b".to_owned()),
            },
        );
        assert_eq!(
            value.source,
            "Name    │ Value │ Note\nalpha   │       \"a │ b\" │ keep\n".as_bytes()
        );
        assert!(marksheet_syntax::parse(&value.source).is_aligned_grid());

        let marker = execute_one(
            source,
            EditOperation::SetCell {
                sheet: sheet(marksheet_syntax::BARE_CSV_SHEET_ID),
                coordinate: coordinate("A1"),
                value: Value::Text("#!marksheet 0.1".to_owned()),
            },
        );
        assert_eq!(
            marker.source,
            "\"#!marksheet 0.1\"    │ Value │ Note\nalpha   │       │ keep\n".as_bytes()
        );
        assert!(marksheet_syntax::parse(&marker.source).is_aligned_grid());
    }

    #[test]
    fn aligned_grid_edge_blank_edit_keeps_the_separator_qualified() {
        let source = " │ B\nx │ y\n".as_bytes();
        let result = execute_one(
            source,
            EditOperation::SetCell {
                sheet: sheet(marksheet_syntax::BARE_CSV_SHEET_ID),
                coordinate: coordinate("A1"),
                value: Value::Text("X".to_owned()),
            },
        );
        assert_eq!(result.source, " X │ B\nx │ y\n".as_bytes());
        assert!(marksheet_syntax::parse(&result.source).is_aligned_grid());
    }

    #[test]
    fn aligned_grid_blank_to_blank_edit_keeps_authored_padding_exactly() {
        let source = "A │   │ B\n".as_bytes();
        let result = execute_one(
            source,
            EditOperation::SetCell {
                sheet: sheet(marksheet_syntax::BARE_CSV_SHEET_ID),
                coordinate: coordinate("B1"),
                value: Value::Blank,
            },
        );

        assert!(result.patches.is_empty());
        assert_eq!(result.source, source);
        assert_undo(&result, source);
    }

    #[test]
    fn aligned_grid_first_row_comma_edit_stays_aligned() {
        let source = "Name │ Label\nAda │ Person\n".as_bytes();
        let result = execute_one(
            source,
            EditOperation::SetCell {
                sheet: sheet(marksheet_syntax::BARE_CSV_SHEET_ID),
                coordinate: coordinate("B1"),
                value: Value::Text("Last, First".to_owned()),
            },
        );

        assert_eq!(
            result.source,
            "Name │ \"Last, First\"\nAda │ Person\n".as_bytes()
        );
        assert!(marksheet_syntax::parse(&result.source).is_aligned_grid());
        assert_undo(&result, source);
    }

    #[test]
    fn markdown_table_set_cell_preserves_layout_and_structural_escapes() {
        let source = b"| Name | Note        |\n| --- | ---         |\n| Tea  |             |\n";
        let result = execute_one(
            source,
            EditOperation::SetCell {
                sheet: sheet(marksheet_syntax::BARE_CSV_SHEET_ID),
                coordinate: coordinate("B2"),
                value: Value::Text("C:\\tmp|hot".to_owned()),
            },
        );
        assert_eq!(
            result.source,
            b"| Name | Note        |\n| --- | ---         |\n| Tea  |             C:\\\\tmp\\|hot|\n"
        );
        let reparsed = marksheet_syntax::parse(&result.source);
        assert!(reparsed.is_markdown_table());
        assert!(!reparsed.has_errors(), "{:?}", reparsed.diagnostics);
        let workbook = reparsed.workbook.unwrap();
        let SheetItem::Block(block) = &workbook.sheets[0].items[0] else {
            panic!("expected implicit block")
        };
        assert_eq!(
            block.cells[1][1].value,
            Value::Text("C:\\tmp|hot".to_owned())
        );
        assert_undo(&result, source);
    }

    #[test]
    fn markdown_table_a1_edit_guards_the_extended_marker() {
        let source = b"A | B\n--- | ---\nx | y\n";
        let result = execute_one(
            source,
            EditOperation::SetCell {
                sheet: sheet(marksheet_syntax::BARE_CSV_SHEET_ID),
                coordinate: coordinate("A1"),
                value: Value::Text("#!marksheet 0.1".to_owned()),
            },
        );
        assert_eq!(result.source, b"'#!marksheet 0.1 | B\n--- | ---\nx | y\n");
        assert!(marksheet_syntax::parse(&result.source).is_markdown_table());
    }

    #[test]
    fn authored_blank_is_editable_but_virtual_and_absent_cells_are_not() {
        let source = b"#!marksheet 0.1\n@sheet data \"Data\"\n@block A1 csv\nValue,Derived\n4,\n@end\n@fill B2 =A2*2\n";
        let authored_blank = execute_one(
            source,
            EditOperation::SetCell {
                sheet: sheet("data"),
                coordinate: coordinate("B1"),
                value: Value::Number(9.0),
            },
        );
        assert!(authored_blank.changed());

        let virtual_error = EditTransaction::single(EditOperation::SetCell {
            sheet: sheet("data"),
            coordinate: coordinate("B2"),
            value: Value::Number(9.0),
        })
        .execute(source)
        .unwrap_err();
        assert_eq!(virtual_error.kind, EditErrorKind::VirtualCell);

        let absent_error = EditTransaction::single(EditOperation::SetCell {
            sheet: sheet("data"),
            coordinate: coordinate("C3"),
            value: Value::Number(9.0),
        })
        .execute(source)
        .unwrap_err();
        assert_eq!(absent_error.kind, EditErrorKind::AbsentCell);
    }

    #[test]
    fn semantic_no_op_has_no_patches_and_still_has_an_inverse() {
        let source = include_bytes!("../../../tests/edit/no_op.before.ms");
        let result = execute_one(
            source,
            EditOperation::SetCell {
                sheet: sheet("data"),
                coordinate: coordinate("A1"),
                value: Value::Text("unchanged".to_owned()),
            },
        );

        assert!(!result.changed());
        assert!(result.patches.is_empty());
        assert_undo(&result, source);
    }

    /// A `DateTime`'s stored offset is part of its value, so respelling the same
    /// instant under a different offset is a real edit rather than a no-op.
    /// `time::OffsetDateTime` compares instants alone, which would otherwise
    /// let the planner drop the operation and commit an empty patch set.
    #[test]
    fn set_cell_rewrites_a_datetime_that_changes_only_its_stored_offset() {
        let source =
            b"#!marksheet 0.1\n@sheet data \"Data\"\n@block A1 csv\n2026-08-16T14:30:00Z\n@end\n";
        let utc = OffsetDateTime::parse("2026-08-16T14:30:00Z", &Rfc3339).expect("valid datetime");
        let shifted = utc.to_offset(UtcOffset::from_hms(-4, 0, 0).expect("valid offset"));
        assert_eq!(utc, shifted, "time compares instants");

        let authored = Value::parse_strict("2026-08-16T14:30:00Z");
        assert!(
            matches!(
                authored,
                Ok(Value::DateTime(datetime))
                    if datetime == utc && datetime.offset() == UtcOffset::UTC
            ),
            "the source scalar must author the UTC DateTime, not text: {authored:?}"
        );
        assert!(!values_equal(
            &Value::DateTime(utc),
            &Value::DateTime(shifted)
        ));

        let result = execute_one(
            source,
            EditOperation::SetCell {
                sheet: sheet("data"),
                coordinate: coordinate("A1"),
                value: Value::DateTime(shifted),
            },
        );

        assert!(result.changed());
        assert_eq!(result.patches.patches().len(), 1);
        assert!(
            result
                .source
                .windows(25)
                .any(|window| window == b"2026-08-16T10:30:00-04:00")
        );
        assert_undo(&result, source);
    }

    #[test]
    fn append_table_row_matches_fixture_and_preserves_crlf() {
        let before = include_bytes!("../../../tests/edit/table_append.before.ms");
        let after = include_bytes!("../../../tests/edit/table_append.after.ms");
        let result = execute_one(
            before,
            EditOperation::AppendTableRow {
                table: table("things"),
                fields: vec![Value::Text("Gadget".to_owned()), Value::Number(2.0)],
            },
        );
        assert_eq!(result.source, after);
        assert_undo(&result, before);

        let crlf = b"#!marksheet 0.1\r\n@sheet s \"S\"\r\n@table t A1 csv\r\nH\r\nold\r\n@end\r\n";
        let crlf_result = execute_one(
            crlf,
            EditOperation::AppendTableRow {
                table: table("t"),
                fields: vec![Value::Text("new".to_owned())],
            },
        );
        assert!(
            crlf_result
                .source
                .windows(5)
                .any(|window| window == b"new\r\n")
        );
    }

    #[test]
    fn append_refuses_wrong_width() {
        let source = include_bytes!("../../../tests/edit/table_append.before.ms");
        let error = EditTransaction::single(EditOperation::AppendTableRow {
            table: table("things"),
            fields: vec![Value::Text("only one".to_owned())],
        })
        .execute(source)
        .unwrap_err();
        assert_eq!(error.kind, EditErrorKind::WidthMismatch);
    }

    #[test]
    fn sheet_label_rename_only_changes_the_json_token() {
        let before = include_bytes!("../../../tests/edit/rename_label.before.ms");
        let after = include_bytes!("../../../tests/edit/rename_label.after.ms");
        let result = execute_one(
            before,
            EditOperation::RenameSheetLabel {
                sheet: sheet("data"),
                label: "New label".to_owned(),
            },
        );
        assert_eq!(result.source, after);
        assert_undo(&result, before);
    }

    #[test]
    fn apply_existing_style_matches_fixture() {
        let before = include_bytes!("../../../tests/edit/apply_existing_style.before.ms");
        let after = include_bytes!("../../../tests/edit/apply_existing_style.after.ms");
        let result = execute_one(
            before,
            EditOperation::ApplyStyle {
                sheet: sheet("data"),
                target: ApplyTarget::Range(marksheet_model::Range::parse("B2").unwrap()),
                style: StyleId::parse("warning").unwrap(),
            },
        );

        assert_eq!(result.source, after);
        assert_eq!(result.patches.patches().len(), 1);
        assert_eq!(
            result.patches.patches()[0],
            SourcePatch::new(ByteSpan::empty(118), b"@apply B2 warning\n".to_vec())
        );
        assert_undo(&result, before);
    }

    #[test]
    fn apply_style_is_focused_ordered_and_idempotent() {
        let source = b"#!marksheet 0.1\n@style warning bold=true\n@sheet data \"Data\"\n@apply A1 warning\n@column A width=12\n";
        let operation = EditOperation::ApplyStyle {
            sheet: sheet("data"),
            target: ApplyTarget::Range(marksheet_model::Range::parse("B2").unwrap()),
            style: StyleId::parse("warning").unwrap(),
        };
        let result = execute_one(source, operation.clone());
        assert_eq!(
            result.source,
            b"#!marksheet 0.1\n@style warning bold=true\n@sheet data \"Data\"\n@apply A1 warning\n@apply B2 warning\n@column A width=12\n"
        );
        assert_undo(&result, source);

        let no_op = execute_one(&result.source, operation);
        assert!(!no_op.changed());

        let no_final_newline = b"#!marksheet 0.1\n@style warning bold=true\n@sheet data \"Data\"";
        let appended = execute_one(
            no_final_newline,
            EditOperation::ApplyStyle {
                sheet: sheet("data"),
                target: ApplyTarget::Range(range("A1")),
                style: StyleId::parse("warning").unwrap(),
            },
        );
        assert_eq!(
            appended.source,
            b"#!marksheet 0.1\n@style warning bold=true\n@sheet data \"Data\"\n@apply A1 warning\n"
        );
    }

    #[test]
    fn apply_style_reasserts_after_a_later_overlapping_override() {
        let source = b"#!marksheet 0.1\n@style warning fill=\"#fff000\"\n@style clear fill=\"#ffffff\"\n@sheet data \"Data\"\n@apply B2 warning\n@apply A1:C3 clear\n";
        let result = execute_one(
            source,
            EditOperation::ApplyStyle {
                sheet: sheet("data"),
                target: ApplyTarget::Range(range("B2")),
                style: StyleId::parse("warning").unwrap(),
            },
        );
        assert_eq!(
            result.source,
            b"#!marksheet 0.1\n@style warning fill=\"#fff000\"\n@style clear fill=\"#ffffff\"\n@sheet data \"Data\"\n@apply B2 warning\n@apply A1:C3 clear\n@apply B2 warning\n"
        );
        assert_undo(&result, source);
    }

    #[test]
    fn apply_style_validates_style_and_structured_target() {
        let source = b"#!marksheet 0.1\n@style money bold=true\n@sheet data \"Data\"\n@table things A1 csv\nCost]Net\n1\n@end\n@sheet other \"Other\"\n";
        let target = ApplyTarget::Table {
            table: table("things"),
            region: TableRegion::Column {
                header: "Cost]Net".to_owned(),
            },
        };
        let result = execute_one(
            source,
            EditOperation::ApplyStyle {
                sheet: sheet("data"),
                target: target.clone(),
                style: StyleId::parse("money").unwrap(),
            },
        );
        assert!(
            str::from_utf8(&result.source)
                .unwrap()
                .contains("@apply things[Cost]]Net] money\n@sheet other")
        );

        let wrong_sheet = EditTransaction::single(EditOperation::ApplyStyle {
            sheet: sheet("other"),
            target,
            style: StyleId::parse("money").unwrap(),
        })
        .execute(source)
        .unwrap_err();
        assert_eq!(wrong_sheet.kind, EditErrorKind::TargetNotFound);

        let missing_style = EditTransaction::single(EditOperation::ApplyStyle {
            sheet: sheet("data"),
            target: ApplyTarget::Range(marksheet_model::Range::parse("A1").unwrap()),
            style: StyleId::parse("missing").unwrap(),
        })
        .execute(source)
        .unwrap_err();
        assert_eq!(missing_style.kind, EditErrorKind::TargetNotFound);
    }

    #[test]
    fn set_name_target_replaces_only_the_target_token_and_validates_it() {
        let source = b"#!marksheet 0.1\n@name selected = data!A1\n@sheet data \"Data\"\n@block A1 csv\nOne,Two\n1,2\n@end\n";
        let target = NameTarget::Range(marksheet_model::SheetRange {
            sheet: sheet("data"),
            range: range("A2:B2"),
        });
        let result = execute_one(
            source,
            EditOperation::SetNameTarget {
                name: name("selected"),
                target,
            },
        );
        assert_eq!(
            result.source,
            b"#!marksheet 0.1\n@name selected = data!A2:B2\n@sheet data \"Data\"\n@block A1 csv\nOne,Two\n1,2\n@end\n"
        );
        assert_undo(&result, source);

        let missing_sheet = EditTransaction::single(EditOperation::SetNameTarget {
            name: name("selected"),
            target: NameTarget::Cell(marksheet_model::SheetCoordinate {
                sheet: sheet("missing"),
                coordinate: coordinate("A1"),
            }),
        })
        .execute(source)
        .unwrap_err();
        assert_eq!(missing_sheet.kind, EditErrorKind::TargetNotFound);

        let invalid_coordinate = EditTransaction::single(EditOperation::SetNameTarget {
            name: name("selected"),
            target: NameTarget::Cell(marksheet_model::SheetCoordinate {
                sheet: sheet("data"),
                coordinate: Coordinate { column: 0, row: 1 },
            }),
        })
        .execute(source)
        .unwrap_err();
        assert_eq!(invalid_coordinate.kind, EditErrorKind::InvalidNameTarget);
    }

    /// `data!A1` is a scalar named cell while `data!A1:A1` stays a range over
    /// the same coordinate (SPEC §13.4), so retargeting a name to a one-cell
    /// range has to keep the colon. Collapsing the spelling would rewrite the
    /// declaration into a named cell and silently flip how the name evaluates
    /// in scalar position, the defect the XLSX defined-name spelling fixed.
    #[test]
    fn set_name_target_keeps_a_one_cell_range_spelled_as_a_range() {
        let source = b"#!marksheet 0.1\n@name selected = data!A1\n@sheet data \"Data\"\n@block A1 csv\nOne,Two\n1,2\n@end\n";
        let one_cell_range = NameTarget::Range(marksheet_model::SheetRange {
            sheet: sheet("data"),
            range: range("A2:A2"),
        });
        let result = execute_one(
            source,
            EditOperation::SetNameTarget {
                name: name("selected"),
                target: one_cell_range.clone(),
            },
        );
        assert_eq!(
            result.source,
            b"#!marksheet 0.1\n@name selected = data!A2:A2\n@sheet data \"Data\"\n@block A1 csv\nOne,Two\n1,2\n@end\n"
        );
        assert_eq!(result.workbook.names[0].target, one_cell_range);
        assert_undo(&result, source);
    }

    /// The inverse spellings stay exact too: a cell target is written without a
    /// range colon, and undoing that edit restores the authored one-cell range
    /// rather than leaving the name a scalar cell.
    #[test]
    fn set_name_target_preserves_the_declared_kind_of_a_one_cell_target() {
        let source = b"#!marksheet 0.1\n@name selected = data!A2:A2\n@sheet data \"Data\"\n@block A1 csv\nOne,Two\n1,2\n@end\n";
        let one_cell_range = NameTarget::Range(marksheet_model::SheetRange {
            sheet: sheet("data"),
            range: range("A2:A2"),
        });
        let one_cell = NameTarget::Cell(marksheet_model::SheetCoordinate {
            sheet: sheet("data"),
            coordinate: coordinate("A2"),
        });

        // The authored `A2:A2` really is a range: requesting that exact target
        // is a no-op, while requesting the cell over the same coordinate is a
        // real change of kind.
        let unchanged = execute_one(
            source,
            EditOperation::SetNameTarget {
                name: name("selected"),
                target: one_cell_range.clone(),
            },
        );
        assert!(!unchanged.changed());

        let result = execute_one(
            source,
            EditOperation::SetNameTarget {
                name: name("selected"),
                target: one_cell.clone(),
            },
        );
        assert_eq!(
            result.source,
            b"#!marksheet 0.1\n@name selected = data!A2\n@sheet data \"Data\"\n@block A1 csv\nOne,Two\n1,2\n@end\n"
        );
        assert_eq!(result.workbook.names[0].target, one_cell);
        assert_undo(&result, source);
        let undone = result.inverse_transaction.execute(&result.source).unwrap();
        assert_eq!(undone.workbook.names[0].target, one_cell_range);
    }

    /// The other writer of a name target is the move rewriter, which shifts
    /// the declaration through the formula rewriter rather than reformatting
    /// the model. It has to keep the declared kind for the same reason.
    #[test]
    fn move_block_keeps_a_one_cell_named_range_spelled_as_a_range() {
        let source = b"#!marksheet 0.1\n@name selected = data!A1:A1\n@sheet data \"Data\"\n@block A1 csv\nOne,Two\n1,2\n@end\n";
        let result = execute_one(
            source,
            EditOperation::MoveBlock {
                sheet: sheet("data"),
                source: range("A1:B2"),
                destination: coordinate("C3"),
            },
        );
        assert_eq!(
            result.source,
            b"#!marksheet 0.1\n@name selected = data!C3:C3\n@sheet data \"Data\"\n@block C3 csv\nOne,Two\n1,2\n@end\n"
        );
        assert_eq!(
            result.workbook.names[0].target,
            NameTarget::Range(marksheet_model::SheetRange {
                sheet: sheet("data"),
                range: range("C3:C3"),
            })
        );
        assert_undo(&result, source);
    }

    #[test]
    fn geometry_controls_append_later_directives_in_the_target_sheet() {
        let source = b"#!marksheet 0.1\n@sheet data \"Data\"\n@block A1 csv\nValue\n1\n@end\n@sheet report \"Report\"\n";
        let transaction = EditTransaction {
            operations: vec![
                EditOperation::SetColumnWidth {
                    sheet: sheet("data"),
                    columns: ColumnRange::new(2, 4).unwrap(),
                    width: 18.0,
                },
                EditOperation::SetRowHeight {
                    sheet: sheet("data"),
                    rows: RowRange::new(2, 3).unwrap(),
                    height: 24.0,
                },
            ],
            expectations: EditExpectations::default(),
        };
        let result = transaction.execute(source).unwrap();
        assert_eq!(
            result.source,
            b"#!marksheet 0.1\n@sheet data \"Data\"\n@block A1 csv\nValue\n1\n@end\n@column B:D width=18\n@row 2:3 height=24\n@sheet report \"Report\"\n"
        );
        assert_undo(&result, source);

        let no_op = execute_one(
            &result.source,
            EditOperation::SetColumnWidth {
                sheet: sheet("data"),
                columns: ColumnRange::new(2, 4).unwrap(),
                width: 18.0,
            },
        );
        assert!(!no_op.changed());
    }

    #[test]
    fn geometry_controls_reject_unrepresentable_inputs() {
        let source = b"#!marksheet 0.1\n@sheet data \"Data\"\n";
        let bad_column = EditTransaction::single(EditOperation::SetColumnWidth {
            sheet: sheet("data"),
            columns: ColumnRange { start: 0, end: 1 },
            width: 12.0,
        })
        .execute(source)
        .unwrap_err();
        assert_eq!(bad_column.kind, EditErrorKind::InvalidGeometry);

        let bad_row = EditTransaction::single(EditOperation::SetRowHeight {
            sheet: sheet("data"),
            rows: RowRange { start: 1, end: 1 },
            height: f64::INFINITY,
        })
        .execute(source)
        .unwrap_err();
        assert_eq!(bad_row.kind, EditErrorKind::InvalidGeometry);
    }

    #[test]
    fn define_style_can_be_applied_in_the_same_exact_transaction() {
        let source = b"#!marksheet 0.1\n@name amount = data!A2\n@sheet data \"Data\"\n@block A1 csv\nValue\n1\n@end\n";
        let transaction = EditTransaction {
            operations: vec![
                EditOperation::DefineStyle {
                    style: StyleId::parse("currency").unwrap(),
                    properties: StyleProperties {
                        bold: Some(true),
                        number: Some(NumberFormat::Currency),
                        currency: Some("USD".to_owned()),
                        decimals: Some(2),
                        ..StyleProperties::default()
                    },
                },
                EditOperation::ApplyStyle {
                    sheet: sheet("data"),
                    target: ApplyTarget::Range(range("A2")),
                    style: StyleId::parse("currency").unwrap(),
                },
            ],
            expectations: EditExpectations::default(),
        };
        let result = transaction.execute(source).unwrap();
        assert_eq!(
            result.source,
            b"#!marksheet 0.1\n@name amount = data!A2\n@style currency bold=true number=currency decimals=2 currency=\"USD\"\n@sheet data \"Data\"\n@block A1 csv\nValue\n1\n@end\n@apply A2 currency\n"
        );
        assert_undo(&result, source);

        let invalid = EditTransaction::single(EditOperation::DefineStyle {
            style: StyleId::parse("bad_currency").unwrap(),
            properties: StyleProperties {
                number: Some(NumberFormat::Currency),
                ..StyleProperties::default()
            },
        })
        .execute(source)
        .unwrap_err();
        assert_eq!(invalid.kind, EditErrorKind::InvalidStyle);
    }

    #[test]
    fn define_style_requires_codes_from_the_frozen_iso_4217_snapshot() {
        let source = b"#!marksheet 0.1\n@sheet data \"Data\"\n";
        for (index, currency) in ["USD", "BGN", "XCG", "ZWG", "XTS", "XXX"]
            .into_iter()
            .enumerate()
        {
            let result = execute_one(
                source,
                EditOperation::DefineStyle {
                    style: style_id(&format!("style{index}")),
                    properties: StyleProperties {
                        number: Some(NumberFormat::Currency),
                        currency: Some(currency.to_owned()),
                        ..StyleProperties::default()
                    },
                },
            );
            assert!(
                String::from_utf8_lossy(&result.source)
                    .contains(&format!("currency=\"{currency}\"")),
                "did not preserve {currency}"
            );
        }

        for currency in ["CNH", "ZZZ", "usd", "US", "USDD"] {
            let error = EditTransaction::single(EditOperation::DefineStyle {
                style: style_id("invalid_currency"),
                properties: StyleProperties {
                    currency: Some(currency.to_owned()),
                    ..StyleProperties::default()
                },
            })
            .execute(source)
            .unwrap_err();
            assert_eq!(
                error.kind,
                EditErrorKind::InvalidStyle,
                "accepted {currency}"
            );
        }
    }

    #[test]
    fn define_style_reuses_structurally_equal_declarations_and_binds_apply() {
        let source = b"#!marksheet 0.1\n@style money bold=true number=currency decimals=2 currency=\"USD\"\n@sheet data \"Data\"\n@block A1 csv\nValue\n1\n@end\n";
        let properties = StyleProperties {
            bold: Some(true),
            number: Some(NumberFormat::Currency),
            currency: Some("USD".to_owned()),
            decimals: Some(2),
            ..StyleProperties::default()
        };
        let transaction = EditTransaction {
            operations: vec![
                EditOperation::DefineStyle {
                    style: StyleId::parse("requested_currency").unwrap(),
                    properties: properties.clone(),
                },
                EditOperation::ApplyStyle {
                    sheet: sheet("data"),
                    target: ApplyTarget::Range(range("A2")),
                    style: StyleId::parse("requested_currency").unwrap(),
                },
            ],
            expectations: EditExpectations::default(),
        };
        let result = transaction.execute(source).unwrap();
        assert_eq!(
            result.source,
            b"#!marksheet 0.1\n@style money bold=true number=currency decimals=2 currency=\"USD\"\n@sheet data \"Data\"\n@block A1 csv\nValue\n1\n@end\n@apply A2 money\n"
        );
        assert_eq!(
            result.style_definitions,
            vec![StyleDefinitionResolution {
                operation_index: 0,
                requested: StyleId::parse("requested_currency").unwrap(),
                effective: StyleId::parse("money").unwrap(),
                created: false,
            }]
        );
        assert_undo(&result, source);

        let same_id = execute_one(
            source,
            EditOperation::DefineStyle {
                style: StyleId::parse("money").unwrap(),
                properties: properties.clone(),
            },
        );
        assert!(!same_id.changed());
        assert_eq!(same_id.style_definitions[0].effective.as_str(), "money");
        assert!(!same_id.style_definitions[0].created);

        let conflict = EditTransaction::single(EditOperation::DefineStyle {
            style: StyleId::parse("money").unwrap(),
            properties: StyleProperties {
                bold: Some(false),
                ..StyleProperties::default()
            },
        })
        .execute(source)
        .unwrap_err();
        assert_eq!(conflict.kind, EditErrorKind::IdentifierCollision);
    }

    #[test]
    fn define_style_coalescing_cases_select_stable_identifiers() {
        let source = b"#!marksheet 0.1\n@sheet data \"Data\"\n@block A1 csv\nValue\n1\n@end\n";
        let bold = StyleProperties {
            bold: Some(true),
            ..StyleProperties::default()
        };
        let italic = StyleProperties {
            italic: Some(true),
            ..StyleProperties::default()
        };

        // Same ID with the same properties coalesces onto the first request,
        // a fresh ID with equal properties coalesces onto it as well, and a
        // later operation referencing either ID binds to the effective one.
        let coalesced = EditTransaction {
            operations: vec![
                EditOperation::DefineStyle {
                    style: style_id("emphasis"),
                    properties: bold.clone(),
                },
                EditOperation::DefineStyle {
                    style: style_id("emphasis"),
                    properties: bold.clone(),
                },
                EditOperation::DefineStyle {
                    style: style_id("strong"),
                    properties: bold,
                },
                EditOperation::DefineStyle {
                    style: style_id("slanted"),
                    properties: italic,
                },
                EditOperation::ApplyStyle {
                    sheet: sheet("data"),
                    target: ApplyTarget::Range(range("A2")),
                    style: style_id("strong"),
                },
            ],
            expectations: EditExpectations::default(),
        }
        .execute(source)
        .unwrap();
        assert_eq!(
            coalesced.style_definitions,
            vec![
                StyleDefinitionResolution {
                    operation_index: 0,
                    requested: style_id("emphasis"),
                    effective: style_id("emphasis"),
                    created: true,
                },
                StyleDefinitionResolution {
                    operation_index: 1,
                    requested: style_id("emphasis"),
                    effective: style_id("emphasis"),
                    created: false,
                },
                StyleDefinitionResolution {
                    operation_index: 2,
                    requested: style_id("strong"),
                    effective: style_id("emphasis"),
                    created: false,
                },
                StyleDefinitionResolution {
                    operation_index: 3,
                    requested: style_id("slanted"),
                    effective: style_id("slanted"),
                    created: true,
                },
            ]
        );
        assert_eq!(
            coalesced.source,
            b"#!marksheet 0.1\n@style emphasis bold=true\n@style slanted italic=true\n@sheet data \"Data\"\n@block A1 csv\nValue\n1\n@end\n@apply A2 emphasis\n"
        );
        assert_undo(&coalesced, source);
    }

    #[test]
    fn define_style_prefers_base_declarations_over_new_ones() {
        let bold = StyleProperties {
            bold: Some(true),
            ..StyleProperties::default()
        };

        // Base declarations win over in-transaction ones, by ID first and by
        // equal properties second.
        let existing = b"#!marksheet 0.1\n@style base_bold bold=true\n@sheet data \"Data\"\n";
        let reused = EditTransaction {
            operations: vec![
                EditOperation::DefineStyle {
                    style: style_id("fresh_bold"),
                    properties: bold.clone(),
                },
                EditOperation::DefineStyle {
                    style: style_id("base_bold"),
                    properties: bold,
                },
            ],
            expectations: EditExpectations::default(),
        }
        .execute(existing)
        .unwrap();
        assert!(!reused.changed());
        assert_eq!(
            reused
                .style_definitions
                .iter()
                .map(|definition| definition.effective.as_str())
                .collect::<Vec<_>>(),
            ["base_bold", "base_bold"]
        );
        assert!(
            reused
                .style_definitions
                .iter()
                .all(|definition| !definition.created)
        );
    }

    #[test]
    fn define_style_rejects_one_identifier_with_two_property_maps() {
        let source = b"#!marksheet 0.1\n@sheet data \"Data\"\n@block A1 csv\nValue\n1\n@end\n";
        let bold = StyleProperties {
            bold: Some(true),
            ..StyleProperties::default()
        };
        let italic = StyleProperties {
            italic: Some(true),
            ..StyleProperties::default()
        };

        // The same ID requested with different properties is a collision, and
        // the collision is reported for the operation that diverges.
        let collision = EditTransaction {
            operations: vec![
                EditOperation::DefineStyle {
                    style: style_id("emphasis"),
                    properties: bold.clone(),
                },
                EditOperation::DefineStyle {
                    style: style_id("emphasis"),
                    properties: italic.clone(),
                },
            ],
            expectations: EditExpectations::default(),
        }
        .execute(source)
        .unwrap_err();
        assert_eq!(collision.kind, EditErrorKind::IdentifierCollision);
        assert_eq!(collision.operation_index, Some(1));

        // A later request that redefines an earlier ID still collides even
        // when an intervening request shares its property map.
        let late_collision = EditTransaction {
            operations: vec![
                EditOperation::DefineStyle {
                    style: style_id("emphasis"),
                    properties: bold,
                },
                EditOperation::DefineStyle {
                    style: style_id("slanted"),
                    properties: italic.clone(),
                },
                EditOperation::DefineStyle {
                    style: style_id("emphasis"),
                    properties: italic,
                },
            ],
            expectations: EditExpectations::default(),
        }
        .execute(source)
        .unwrap_err();
        assert_eq!(late_collision.kind, EditErrorKind::IdentifierCollision);
        assert_eq!(late_collision.operation_index, Some(2));
    }

    #[test]
    fn define_style_distinguishes_property_maps_that_only_look_alike() {
        let source = b"#!marksheet 0.1\n@sheet data \"Data\"\n";
        let definitions = EditTransaction {
            operations: vec![
                EditOperation::DefineStyle {
                    style: style_id("small"),
                    properties: StyleProperties {
                        font_size: Some(10.0),
                        ..StyleProperties::default()
                    },
                },
                EditOperation::DefineStyle {
                    style: style_id("smaller"),
                    properties: StyleProperties {
                        font_size: Some(10.5),
                        ..StyleProperties::default()
                    },
                },
                EditOperation::DefineStyle {
                    style: style_id("also_small"),
                    properties: StyleProperties {
                        font_size: Some(10.0),
                        ..StyleProperties::default()
                    },
                },
                EditOperation::DefineStyle {
                    style: style_id("tinted"),
                    properties: StyleProperties {
                        font_size: Some(10.0),
                        text_color: Some(Color::parse("#101010").unwrap()),
                        ..StyleProperties::default()
                    },
                },
            ],
            expectations: EditExpectations::default(),
        }
        .execute(source)
        .unwrap()
        .style_definitions;
        assert_eq!(
            definitions
                .iter()
                .map(|definition| (definition.effective.as_str(), definition.created))
                .collect::<Vec<_>>(),
            [
                ("small", true),
                ("smaller", true),
                ("small", false),
                ("tinted", true),
            ]
        );
    }

    #[test]
    fn move_block_matches_fixture_and_partial_move_is_refused() {
        let before = include_bytes!("../../../tests/edit/move_block.before.ms");
        let after = include_bytes!("../../../tests/edit/move_block.after.ms");
        let result = execute_one(
            before,
            EditOperation::MoveBlock {
                sheet: sheet("data"),
                source: range("A1:B2"),
                destination: coordinate("C3"),
            },
        );
        assert_eq!(result.source, after);
        assert_eq!(
            result.patches.patches(),
            [
                SourcePatch::new(ByteSpan { start: 42, end: 44 }, b"C3".to_vec()),
                SourcePatch::new(ByteSpan { start: 54, end: 56 }, b"G3".to_vec()),
            ]
        );
        assert_undo(&result, before);

        let partial = include_bytes!("../../../tests/edit/partial_block_move_refused.before.ms");
        let error = EditTransaction::single(EditOperation::MoveBlock {
            sheet: sheet("data"),
            source: range("A1:A2"),
            destination: coordinate("D1"),
        })
        .execute(partial)
        .unwrap_err();
        assert_eq!(error.kind, EditErrorKind::PartialFootprint);
    }

    #[test]
    fn move_table_updates_names_fills_cross_sheet_and_absolute_references() {
        let source = b"#!marksheet 0.1\n@name selected = data!A1:B2\n@sheet data \"Data\"\n@table things A1 csv\nInput,Output\n1,\n@end\n@fill things[Output] =A2*2\n@sheet report \"Report\"\n@block A1 csv\n=data!$A$1+data!B2\n@end\n";
        let result = execute_one(
            source,
            EditOperation::MoveBlock {
                sheet: sheet("data"),
                source: range("A1:B2"),
                destination: coordinate("D4"),
            },
        );
        let edited = str::from_utf8(&result.source).unwrap();
        assert!(edited.contains("@name selected = data!D4:E5"));
        assert!(edited.contains("@table things D4 csv"));
        assert!(edited.contains("@fill things[Output] =D5*2"));
        assert!(edited.contains("=data!$D$4+data!E5"));
        assert_undo(&result, source);
    }

    #[test]
    fn move_adjusts_formula_context_once_and_preserves_unrelated_source() {
        let source = b"#!marksheet 0.1\n@sheet data \"Data\"\n@block A1 csv\n1,2\n=A1,=G1\n@end\n@extension vendor@1 \"opaque\"\n A1 and G1\n@end\n";
        let result = execute_one(
            source,
            EditOperation::MoveBlock {
                sheet: sheet("data"),
                source: range("A1:B2"),
                destination: coordinate("D4"),
            },
        );
        let edited = str::from_utf8(&result.source).unwrap();
        assert!(edited.contains("@block D4 csv\n1,2\n=D4,=J4\n@end"));
        assert!(edited.contains("@extension vendor@1 \"opaque\"\n A1 and G1\n@end"));
        assert_undo(&result, source);
    }

    #[test]
    fn move_shifts_contained_fill_and_style_ranges_and_rejects_partial_targets() {
        let source = b"#!marksheet 0.1\n@style warning bold=true\n@sheet data \"Data\"\n@block A1 csv\nInput,Output\n1,\n@end\n@fill B2 =A2*2\n@apply A1:B2 warning\n";
        let result = execute_one(
            source,
            EditOperation::MoveBlock {
                sheet: sheet("data"),
                source: range("A1:B2"),
                destination: coordinate("D4"),
            },
        );
        let edited = str::from_utf8(&result.source).unwrap();
        assert!(edited.contains("@fill E5 =D5*2"));
        assert!(edited.contains("@apply D4:E5 warning"));
        assert_undo(&result, source);

        let partial = b"#!marksheet 0.1\n@style warning bold=true\n@sheet data \"Data\"\n@block A1 csv\n1,2\n3,4\n@end\n@apply B2:C3 warning\n";
        let error = EditTransaction::single(EditOperation::MoveBlock {
            sheet: sheet("data"),
            source: range("A1:B2"),
            destination: coordinate("D4"),
        })
        .execute(partial)
        .unwrap_err();
        assert_eq!(error.kind, EditErrorKind::PartialFootprint);
    }

    #[test]
    fn move_refuses_destination_overlap_and_coordinate_overflow() {
        let source = b"#!marksheet 0.1\n@sheet data \"Data\"\n@block A1 csv\n1,2\n3,4\n@end\n@block D4 csv\noccupied\n@end\n";
        let overlap = EditTransaction::single(EditOperation::MoveBlock {
            sheet: sheet("data"),
            source: range("A1:B2"),
            destination: coordinate("D4"),
        })
        .execute(source)
        .unwrap_err();
        assert_eq!(overlap.kind, EditErrorKind::DestinationOverlap);

        let overflow = EditTransaction::single(EditOperation::MoveBlock {
            sheet: sheet("data"),
            source: range("A1:B2"),
            destination: Coordinate {
                column: u64::MAX,
                row: 1,
            },
        })
        .execute(source)
        .unwrap_err();
        assert_eq!(overflow.kind, EditErrorKind::InvalidMove);
    }

    #[test]
    fn sheet_id_rename_matches_fixture_atomically() {
        let before = include_bytes!("../../../tests/edit/rename_sheet_id.before.ms");
        let after = include_bytes!("../../../tests/edit/rename_sheet_id.after.ms");
        let result = execute_one(
            before,
            EditOperation::RenameSheetId {
                old: sheet("data"),
                new: sheet("values"),
            },
        );
        assert_eq!(result.source, after);
        assert_eq!(result.patches.patches().len(), 3);
        assert_undo(&result, before);
    }

    #[test]
    fn name_id_rename_matches_fixture_atomically() {
        let before = include_bytes!("../../../tests/edit/rename_name_id.before.ms");
        let after = include_bytes!("../../../tests/edit/rename_name_id.after.ms");
        let result = execute_one(
            before,
            EditOperation::RenameNameId {
                old: name("rate"),
                new: name("tax_rate"),
            },
        );
        assert_eq!(result.source, after);
        assert_eq!(result.patches.patches().len(), 2);
        assert_undo(&result, before);
    }

    #[test]
    fn name_rename_rejects_identifiers_that_resemble_a_cell_address() {
        let before = include_bytes!("../../../tests/edit/rename_name_id.before.ms");
        for invalid in ["r2", "r1c1", "a18446744073709551616", "zzzzzzzzzzzzzz1"] {
            let error = EditTransaction::single(EditOperation::RenameNameId {
                old: name("rate"),
                new: NameId::parse(invalid).unwrap(),
            })
            .execute(before)
            .unwrap_err();
            assert_eq!(
                error.kind,
                EditErrorKind::InvalidIdentifier,
                "{invalid} should be rejected"
            );
            assert_eq!(error.operation_index, Some(0));
        }

        for valid in ["a0", "a01"] {
            let result = execute_one(
                before,
                EditOperation::RenameNameId {
                    old: name("rate"),
                    new: NameId::parse(valid).unwrap(),
                },
            );
            assert!(result.changed(), "{valid} should be accepted");
        }
    }

    #[test]
    fn name_rename_rejection_is_atomic_across_operations() {
        // A leading operation that would itself produce a patch must not
        // leave any trace once a later operation in the same transaction is
        // rejected for an invalid identifier: the whole transaction fails
        // and no patches are ever exposed to the caller.
        let before = include_bytes!("../../../tests/edit/rename_name_id.before.ms");
        let leading_operation = EditOperation::RenameSheetLabel {
            sheet: sheet("data"),
            label: "Renamed".to_owned(),
        };

        // Confirm the leading operation is not itself a no-op: run alone, it
        // does produce a patch.
        let leading_alone = execute_one(before, leading_operation.clone());
        assert!(leading_alone.changed());

        let error = EditTransaction {
            operations: vec![
                leading_operation,
                EditOperation::RenameNameId {
                    old: name("rate"),
                    new: NameId::parse("r2").unwrap(),
                },
            ],
            expectations: EditExpectations::default(),
        }
        .execute(before)
        .unwrap_err();
        assert_eq!(error.kind, EditErrorKind::InvalidIdentifier);
        assert_eq!(error.operation_index, Some(1));
    }

    #[test]
    fn sheet_rename_permits_identifiers_that_would_be_invalid_for_names() {
        // Sheet references always carry a `!` sigil (SPEC.md section 13.2),
        // so unlike names, a sheet id resembling a cell address or a boolean
        // literal is unambiguous and must not be rejected.
        let before = include_bytes!("../../../tests/edit/rename_sheet_id.before.ms");
        for candidate in ["r2", "true", "false"] {
            let result = execute_one(
                before,
                EditOperation::RenameSheetId {
                    old: sheet("data"),
                    new: SheetId::parse(candidate).unwrap(),
                },
            );
            assert!(result.changed(), "{candidate} should be accepted");
        }
    }

    #[test]
    fn renames_refs_inside_quoted_formula_without_reserializing_field() {
        let source = b"#!marksheet 0.1\n@name rate = data!A2\n@sheet data \"Data\"\n@block A1 csv\nValue,Formula\n1,\"=IF(rate>0, \"\"rate text\"\", rate)\"\n@end\n";
        let result = execute_one(
            source,
            EditOperation::RenameNameId {
                old: name("rate"),
                new: name("tax_rate"),
            },
        );
        assert_eq!(
            result.source,
            b"#!marksheet 0.1\n@name tax_rate = data!A2\n@sheet data \"Data\"\n@block A1 csv\nValue,Formula\n1,\"=IF(tax_rate>0, \"\"rate text\"\", tax_rate)\"\n@end\n"
        );
        assert_undo(&result, source);
    }

    #[test]
    fn quoted_formula_span_matches_csv_newline_normalization() {
        let crlf = b"\"=1+\r\nold!A1\"";
        assert_eq!(
            csv_formula_span(
                crlf,
                ByteSpan {
                    start: 0,
                    end: u64::try_from(crlf.len()).unwrap(),
                },
                "=1+\nold!A1",
                ByteSpan { start: 4, end: 7 },
            ),
            Some(ByteSpan { start: 6, end: 9 }),
            "the boundary after a decoded LF must be after both CRLF bytes"
        );

        let lone_carriage_return = b"\"=1+\rA1\"";
        assert_eq!(
            csv_formula_span(
                lone_carriage_return,
                ByteSpan {
                    start: 0,
                    end: u64::try_from(lone_carriage_return.len()).unwrap(),
                },
                "=1+\nA1",
                ByteSpan { start: 4, end: 6 },
            ),
            Some(ByteSpan { start: 5, end: 7 }),
            "the mapper must retain the scanner's malformed lone-CR recovery"
        );
    }

    #[test]
    fn rename_preserves_comments_labels_and_opaque_extensions() {
        let source = b"#!marksheet 0.1\n@name n = data!A1\n@sheet data \"data label\"\n# data!A1\n@block A1 csv\n=data!A1\n@end\n@extension vendor@1 \"data\"\n data!A1\n@end\n";
        let result = execute_one(
            source,
            EditOperation::RenameSheetId {
                old: sheet("data"),
                new: sheet("values"),
            },
        );
        let edited = str::from_utf8(&result.source).unwrap();
        assert!(edited.contains("@name n = values!A1"));
        assert!(edited.contains("@sheet values \"data label\""));
        assert!(edited.contains("# data!A1"));
        assert!(edited.contains("@extension vendor@1 \"data\"\n data!A1\n@end"));
    }

    #[test]
    fn exact_source_precondition_rejects_stale_intent() {
        let source = include_bytes!("../../../tests/edit/no_op.before.ms");
        let conflict = EditTransaction::single(EditOperation::SetCell {
            sheet: sheet("data"),
            coordinate: coordinate("A1"),
            value: Value::Text("changed".to_owned()),
        })
        .expecting_source(b"another source")
        .execute(source)
        .unwrap_err();
        assert_eq!(conflict.kind, EditErrorKind::Conflict);
    }

    #[test]
    fn exact_source_precondition_defeats_same_length_drift_and_forged_hash() {
        let expected = b"#!marksheet 0.1\n@sheet data \"Data\"\n@block A1 csv\n1\n@end\n";
        let current = b"#!marksheet 0.1\n@sheet data \"Data\"\n@block A1 csv\n2\n@end\n";
        assert_eq!(expected.len(), current.len());
        let operation = EditOperation::SetCell {
            sheet: sheet("data"),
            coordinate: coordinate("A1"),
            value: Value::Number(3.0),
        };

        let accepted = EditTransaction::single(operation.clone())
            .expecting_source(expected)
            .execute(expected)
            .unwrap();
        assert_eq!(
            accepted.source,
            b"#!marksheet 0.1\n@sheet data \"Data\"\n@block A1 csv\n3\n@end\n"
        );

        let drift = EditTransaction::single(operation.clone())
            .expecting_source(expected)
            .execute(current)
            .unwrap_err();
        assert_eq!(drift.kind, EditErrorKind::Conflict);

        let mut forged = EditTransaction::single(operation);
        forged.expectations.source = Some(SourceExpectation {
            // A caller/deserializer can forge compact metadata, but cannot
            // bypass the retained authoritative bytes.
            fingerprint: SourceFingerprint::of(current),
            bytes: expected.to_vec(),
        });
        let forged_error = forged.execute(current).unwrap_err();
        assert_eq!(forged_error.kind, EditErrorKind::Conflict);
    }

    #[test]
    fn disjoint_operations_commit_as_one_atomic_patch_set() {
        let source = b"#!marksheet 0.1\n@name rate = data!A2\n@sheet data \"Data\"\n@block A1 csv\nFirst,Second,Formula\n1,2,=rate*2\n@end\n";
        let transaction = EditTransaction {
            operations: vec![
                EditOperation::SetCell {
                    sheet: sheet("data"),
                    coordinate: coordinate("A2"),
                    value: Value::Number(10.0),
                },
                EditOperation::SetCell {
                    sheet: sheet("data"),
                    coordinate: coordinate("B2"),
                    value: Value::Number(20.0),
                },
            ],
            expectations: EditExpectations::default(),
        };
        let result = transaction.execute(source).unwrap();
        assert_eq!(result.patches.patches().len(), 2);
        assert!(
            str::from_utf8(&result.source)
                .unwrap()
                .contains("10,20,=rate*2")
        );
        assert_undo(&result, source);

        let rename_and_set = EditTransaction {
            operations: vec![
                EditOperation::RenameNameId {
                    old: name("rate"),
                    new: name("tax_rate"),
                },
                EditOperation::SetCell {
                    sheet: sheet("data"),
                    coordinate: coordinate("A2"),
                    value: Value::Number(10.0),
                },
            ],
            expectations: EditExpectations::default(),
        }
        .execute(source)
        .unwrap();
        let edited = str::from_utf8(&rename_and_set.source).unwrap();
        assert!(edited.contains("@name tax_rate"));
        assert!(edited.contains("10,2,=tax_rate*2"));
        assert_undo(&rename_and_set, source);
    }

    #[test]
    fn conflicting_or_failing_second_operation_rejects_the_whole_batch() {
        let source =
            b"#!marksheet 0.1\n@sheet data \"Data\"\n@block A1 csv\nFirst,Second\n1,2\n@end\n";
        let unsupported = EditTransaction {
            operations: vec![
                EditOperation::SetCell {
                    sheet: sheet("data"),
                    coordinate: coordinate("A2"),
                    value: Value::Number(10.0),
                },
                EditOperation::SetCell {
                    sheet: sheet("data"),
                    coordinate: coordinate("A2"),
                    value: Value::Number(20.0),
                },
            ],
            expectations: EditExpectations::default(),
        }
        .execute(source)
        .unwrap_err();
        assert_eq!(
            unsupported.kind,
            EditErrorKind::UnsupportedOperationCombination
        );

        let failure = EditTransaction {
            operations: vec![
                EditOperation::SetCell {
                    sheet: sheet("data"),
                    coordinate: coordinate("A2"),
                    value: Value::Number(10.0),
                },
                EditOperation::SetCell {
                    sheet: sheet("data"),
                    coordinate: coordinate("Z99"),
                    value: Value::Number(20.0),
                },
            ],
            expectations: EditExpectations::default(),
        }
        .execute(source)
        .unwrap_err();
        assert_eq!(failure.kind, EditErrorKind::AbsentCell);
        assert_eq!(failure.operation_index, Some(1));
    }

    fn patch(start: u64, end: u64, replacement: impl Into<Vec<u8>>) -> SourcePatch {
        SourcePatch::new(ByteSpan { start, end }, replacement)
    }

    #[test]
    fn normalize_combined_patches_rejects_overlapping_spans() {
        for patches in [
            vec![patch(0, 5, b"a".to_vec()), patch(3, 8, b"b".to_vec())],
            // Input order must not change the outcome.
            vec![patch(3, 8, b"b".to_vec()), patch(0, 5, b"a".to_vec())],
            // An insertion strictly inside a replacement overlaps it too.
            vec![patch(0, 5, b"a".to_vec()), patch(2, 2, b"b".to_vec())],
        ] {
            let error = normalize_combined_patches(patches).unwrap_err();
            assert_eq!(error.kind, EditErrorKind::UnsupportedOperationCombination);
        }
    }

    #[test]
    fn normalize_combined_patches_sorts_accepted_output_and_allows_adjacent_spans() {
        let normalized = normalize_combined_patches(vec![
            patch(10, 15, b"c".to_vec()),
            patch(0, 5, b"a".to_vec()),
            patch(5, 10, b"b".to_vec()),
        ])
        .unwrap();
        assert_eq!(
            normalized,
            vec![
                patch(0, 5, b"a".to_vec()),
                patch(5, 10, b"b".to_vec()),
                patch(10, 15, b"c".to_vec()),
            ]
        );

        // An insertion at the exact start of a replacement is adjacent, not
        // overlapping, and sorts before the replacement it shares a start with.
        let normalized = normalize_combined_patches(vec![
            patch(5, 10, b"replaced".to_vec()),
            patch(5, 5, b"before".to_vec()),
        ])
        .unwrap();
        assert_eq!(
            normalized,
            vec![
                patch(5, 5, b"before".to_vec()),
                patch(5, 10, b"replaced".to_vec())
            ]
        );
    }

    #[test]
    fn normalize_combined_patches_merges_duplicate_insertions_in_input_order() {
        let normalized = normalize_combined_patches(vec![
            patch(5, 5, b"a".to_vec()),
            patch(5, 5, b"b".to_vec()),
            patch(5, 5, b"c".to_vec()),
        ])
        .unwrap();
        assert_eq!(normalized, vec![patch(5, 5, b"abc".to_vec())]);
    }

    #[test]
    fn normalize_combined_patches_dedupes_matching_replacements_and_rejects_conflicting_ones() {
        let normalized = normalize_combined_patches(vec![
            patch(0, 3, b"same".to_vec()),
            patch(0, 3, b"same".to_vec()),
        ])
        .unwrap();
        assert_eq!(normalized, vec![patch(0, 3, b"same".to_vec())]);

        let error = normalize_combined_patches(vec![
            patch(0, 3, b"one".to_vec()),
            patch(0, 3, b"other".to_vec()),
        ])
        .unwrap_err();
        assert_eq!(error.kind, EditErrorKind::UnsupportedOperationCombination);
    }

    #[test]
    fn move_cannot_batch_with_a_formula_created_from_the_base_snapshot() {
        let source = b"#!marksheet 0.1\n@sheet data \"Data\"\n@block A1 csv\n1,2\n3,4\n@end\n";
        let error = EditTransaction {
            operations: vec![
                EditOperation::SetCell {
                    sheet: sheet("data"),
                    coordinate: coordinate("B2"),
                    value: Value::Formula(FormulaSource::new("=A1").unwrap()),
                },
                EditOperation::MoveBlock {
                    sheet: sheet("data"),
                    source: range("A1:B2"),
                    destination: coordinate("D4"),
                },
            ],
            expectations: EditExpectations::default(),
        }
        .execute(source)
        .unwrap_err();

        assert_eq!(error.kind, EditErrorKind::UnsupportedOperationCombination);
        assert_eq!(error.operation_index, None);
    }

    #[test]
    fn rename_batches_validate_formulas_created_by_set_and_append() {
        let source = b"#!marksheet 0.1\n@name rate = data!A2\n@sheet data \"Data\"\n@table things A1 csv\nValue,Formula\n1,\n@end\n";
        let rename = EditOperation::RenameNameId {
            old: name("rate"),
            new: name("tax_rate"),
        };
        let stale_set = EditTransaction {
            operations: vec![
                rename.clone(),
                EditOperation::SetCell {
                    sheet: sheet("data"),
                    coordinate: coordinate("B2"),
                    value: Value::Formula(FormulaSource::new("=rate*2").unwrap()),
                },
            ],
            expectations: EditExpectations::default(),
        }
        .execute(source)
        .unwrap_err();
        assert_eq!(stale_set.kind, EditErrorKind::InvalidResult);

        let stale_append = EditTransaction {
            operations: vec![
                rename.clone(),
                EditOperation::AppendTableRow {
                    table: table("things"),
                    fields: vec![
                        Value::Number(2.0),
                        Value::Formula(FormulaSource::new("=rate*2").unwrap()),
                    ],
                },
            ],
            expectations: EditExpectations::default(),
        }
        .execute(source)
        .unwrap_err();
        assert_eq!(stale_append.kind, EditErrorKind::InvalidResult);

        let current = EditTransaction {
            operations: vec![
                rename,
                EditOperation::SetCell {
                    sheet: sheet("data"),
                    coordinate: coordinate("B2"),
                    value: Value::Formula(FormulaSource::new("=tax_rate*2").unwrap()),
                },
            ],
            expectations: EditExpectations::default(),
        }
        .execute(source)
        .unwrap();
        let edited = str::from_utf8(&current.source).unwrap();
        assert!(edited.contains("@name tax_rate = data!A2"));
        assert!(edited.contains("1,=tax_rate*2"));
        assert_undo(&current, source);
    }

    #[test]
    fn patched_source_must_pass_formula_validation() {
        let source = b"#!marksheet 0.1\n@sheet data \"Data\"\n@block A1 csv\nValue\n1\n@end\n";
        let error = EditTransaction::single(EditOperation::SetCell {
            sheet: sheet("data"),
            coordinate: coordinate("A2"),
            value: Value::Formula(FormulaSource::new("=missing").unwrap()),
        })
        .execute(source)
        .unwrap_err();
        assert_eq!(error.kind, EditErrorKind::InvalidResult);
        assert!(!error.diagnostics.is_empty());
    }

    #[test]
    fn lowered_formula_error_retains_the_existing_invalid_base_boundary() {
        let source =
            b"#!marksheet 0.1\n@sheet data \"Data\"\n@block A1 csv\nValue,Formula\n1,=SUM(\n@end\n";
        let error = EditTransaction::single(EditOperation::SetCell {
            sheet: sheet("data"),
            coordinate: coordinate("A2"),
            value: Value::Number(2.0),
        })
        .execute(source)
        .unwrap_err();

        assert_eq!(error.kind, EditErrorKind::InvalidBase);
        assert_eq!(
            error
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code.as_str() == "MS2202")
                .count(),
            1
        );
    }

    #[test]
    fn malformed_formula_result_is_rejected_atomically_as_invalid_result() {
        let source = b"#!marksheet 0.1\n@sheet data \"Data\"\n@block A1 csv\nValue\n1\n@end\n";
        let error = EditTransaction::single(EditOperation::SetCell {
            sheet: sheet("data"),
            coordinate: coordinate("A2"),
            value: Value::Formula(FormulaSource::new("=SUM(").unwrap()),
        })
        .execute(source)
        .unwrap_err();

        assert_eq!(error.kind, EditErrorKind::InvalidResult);
        assert_eq!(
            error
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code.as_str() == "MS2202")
                .count(),
            1
        );
    }
}
