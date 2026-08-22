//! Helpers for the shared, stable diagnostic representation.

use marksheet_calc::formula::FormulaError;
pub use marksheet_model::Diagnostic;
use marksheet_model::{
    ByteSpan, Coordinate, DiagnosticCode, DiagnosticContext, LabeledSpan, Severity, SheetId,
};

use crate::cst::Span;

#[must_use]
pub(crate) fn error(code: &'static str, message: impl Into<String>, primary: Span) -> Diagnostic {
    diagnostic(code, Severity::Error, message, primary)
}

#[must_use]
pub(crate) fn warning(code: &'static str, message: impl Into<String>, primary: Span) -> Diagnostic {
    diagnostic(code, Severity::Warning, message, primary)
}

#[must_use]
pub(crate) fn formula_error(
    error: &FormulaError,
    primary: Span,
    sheet: Option<&SheetId>,
    cell: Option<Coordinate>,
) -> Diagnostic {
    Diagnostic {
        code: DiagnosticCode::new(error.diagnostic_code())
            .expect("formula diagnostics use a registered MS code"),
        severity: Severity::Error,
        message: error.message.clone(),
        primary: LabeledSpan {
            span: ByteSpan {
                start: primary.start as u64,
                end: primary.end as u64,
            },
            label: sheet
                .zip(cell)
                .map(|(sheet, cell)| format!("{sheet}!{cell}")),
        },
        related: Vec::new(),
        context: (sheet.is_some() || cell.is_some()).then(|| DiagnosticContext {
            sheet: sheet.cloned(),
            cell,
        }),
        suggestion: None,
    }
}

fn diagnostic(
    code: &'static str,
    severity: Severity,
    message: impl Into<String>,
    primary: Span,
) -> Diagnostic {
    Diagnostic {
        code: DiagnosticCode::new(code).expect("syntax diagnostics use registered MS codes"),
        severity,
        message: message.into(),
        primary: LabeledSpan {
            span: ByteSpan {
                start: primary.start as u64,
                end: primary.end as u64,
            },
            label: None,
        },
        related: Vec::new(),
        context: None,
        suggestion: None,
    }
}
