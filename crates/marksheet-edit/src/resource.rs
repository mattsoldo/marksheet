//! Structured parser-limit outcomes shared by bounded edit APIs.
//!
//! The legacy edit APIs intentionally keep their unbounded parser behavior.
//! Callers that opt into [`marksheet_syntax::SyntaxLimits`] receive these
//! details instead of having to infer a resource failure from ordinary parser
//! diagnostics such as `MS1101` or `MS1102`.

use std::fmt;

use marksheet_model::Diagnostic;

/// The source snapshot whose parse exceeded a configured resource limit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditParsePhase {
    /// The transaction's existing source could not be admitted.
    Base,
    /// A candidate source produced by applying patches could not be admitted.
    Result,
}

/// A structured parser resource-limit outcome from a bounded edit operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditResourceLimit {
    /// The parsed source snapshot that exceeded the configured limit.
    pub phase: EditParsePhase,
    /// Bounded parser diagnostics retained for the rejected source. Result
    /// spans are relative to the rejected candidate, whose bytes are not
    /// exposed on this atomic failure path.
    pub diagnostics: Vec<Diagnostic>,
}

impl EditResourceLimit {
    pub(crate) fn new(phase: EditParsePhase, diagnostics: Vec<Diagnostic>) -> Self {
        Self { phase, diagnostics }
    }

    /// The parsed source snapshot that exceeded the configured limit.
    #[must_use]
    pub const fn phase(&self) -> EditParsePhase {
        self.phase
    }

    /// Bounded parser diagnostics retained for the rejected source.
    #[must_use]
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }
}

impl fmt::Display for EditResourceLimit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let phase = match self.phase {
            EditParsePhase::Base => "base",
            EditParsePhase::Result => "result",
        };
        write!(
            formatter,
            "{phase} source exceeded a configured parser resource limit"
        )
    }
}
