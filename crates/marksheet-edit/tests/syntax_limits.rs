use marksheet_edit::{
    history::{EditSession, HistoryErrorKind},
    inverse::LimitedInverseEditError,
    resource::{EditParsePhase, EditResourceLimit},
    transaction::{
        EditErrorKind, EditExpectations, EditOperation, EditTransaction, LimitedEditError,
    },
};
use marksheet_model::{Coordinate, Range, SheetId, TableId, Value};
use marksheet_syntax::{ParseOptions, SyntaxLimits};

const SOURCE: &[u8] = b"#!marksheet 0.1\n\
@sheet data \"Data\"\n\
@block A1 csv\n\
1\n\
@end\n";

const LONG_FIELD_SOURCE: &[u8] = b"#!marksheet 0.1\n\
@sheet data \"Data\"\n\
@block A1 csv\n\
1234\n\
@end\n";

const REQUIRED_EXTENSION_SOURCE: &[u8] = b"#!marksheet 0.1\n\
@require assertions@1\n\
\n\
@sheet data \"Data\"\n\
@block A1 csv\n\
Value\n\
1\n\
@end\n";

const REQUIRED_EXTENSION_SMALL_SOURCE: &[u8] = b"#!marksheet 0.1\n\
@require assertions@1\n\
\n\
@sheet data \"Data\"\n\
@block A1 csv\n\
1\n\
@end\n";

const TABLE_SOURCE: &[u8] = b"#!marksheet 0.1\n\
@sheet data \"Data\"\n\
@table values A1 csv\n\
Value\n\
1\n\
@end\n";

fn set_a1(value: Value) -> EditTransaction {
    EditTransaction::single(EditOperation::SetCell {
        sheet: SheetId::parse("data").expect("valid sheet id"),
        coordinate: Coordinate::parse("A1").expect("valid coordinate"),
        value,
    })
}

fn set_a2(value: Value) -> EditTransaction {
    EditTransaction::single(EditOperation::SetCell {
        sheet: SheetId::parse("data").expect("valid sheet id"),
        coordinate: Coordinate::parse("A2").expect("valid coordinate"),
        value,
    })
}

fn one_field_limit() -> SyntaxLimits {
    SyntaxLimits {
        max_csv_field_bytes: Some(1),
        ..SyntaxLimits::unbounded()
    }
}

fn diagnostic_codes(diagnostics: &[marksheet_model::Diagnostic]) -> Vec<&str> {
    diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code.as_str())
        .collect()
}

#[test]
fn limited_transaction_reports_base_and_candidate_parser_limits_without_partial_results() {
    let base_limits = SyntaxLimits {
        max_input_bytes: Some(SOURCE.len() - 1),
        ..SyntaxLimits::unbounded()
    };
    let base_error = set_a1(Value::Number(2.0))
        .execute_with_parse_options_and_limits(SOURCE, &ParseOptions::default(), &base_limits)
        .expect_err("base source exceeds the configured input limit");
    let base_limit = base_error.resource_limit().expect("structured base limit");
    assert_eq!(base_limit.phase(), EditParsePhase::Base);
    assert_eq!(diagnostic_codes(base_limit.diagnostics()), ["MS1101"]);
    assert!(base_error.edit().is_none());

    let limits = one_field_limit();
    let candidate_error = set_a1(Value::Text("long".to_owned()))
        .execute_with_parse_options_and_limits(SOURCE, &ParseOptions::default(), &limits)
        .expect_err("candidate field exceeds the configured field limit");
    let candidate_limit = candidate_error
        .resource_limit()
        .expect("structured candidate limit");
    assert_eq!(candidate_limit.phase(), EditParsePhase::Result);
    assert_eq!(diagnostic_codes(candidate_limit.diagnostics()), ["MS1102"]);
    assert!(candidate_error.edit().is_none());

    let committed = set_a1(Value::Number(2.0))
        .execute(LONG_FIELD_SOURCE)
        .expect("legacy execution remains unbounded");
    let inverse_error = committed
        .inverse_transaction
        .execute_with_parse_options_and_limits(&committed.source, &ParseOptions::default(), &limits)
        .expect_err("inverse candidate field exceeds the configured field limit");
    let inverse_limit = inverse_error
        .resource_limit()
        .expect("structured inverse candidate limit");
    assert_eq!(inverse_limit.phase(), EditParsePhase::Result);
    assert_eq!(diagnostic_codes(inverse_limit.diagnostics()), ["MS1102"]);
    assert!(inverse_error.inverse().is_none());

    let committed = set_a1(Value::Text("long".to_owned()))
        .execute(SOURCE)
        .expect("legacy execution remains unbounded");
    let inverse_base_error = committed
        .inverse_transaction
        .execute_with_parse_options_and_limits(&committed.source, &ParseOptions::default(), &limits)
        .expect_err("inverse base field exceeds the configured field limit");
    let inverse_base_limit = inverse_base_error
        .resource_limit()
        .expect("structured inverse base limit");
    assert_eq!(inverse_base_limit.phase(), EditParsePhase::Base);
    assert_eq!(
        diagnostic_codes(inverse_base_limit.diagnostics()),
        ["MS1102"]
    );
    assert!(inverse_base_error.inverse().is_none());

    let cell_limits = SyntaxLimits {
        max_csv_cells: Some(2),
        ..SyntaxLimits::unbounded()
    };
    let append_error = EditTransaction::single(EditOperation::AppendTableRow {
        table: TableId::parse("values").expect("valid table id"),
        fields: vec![Value::Number(2.0)],
    })
    .execute_with_parse_options_and_limits(TABLE_SOURCE, &ParseOptions::default(), &cell_limits)
    .expect_err("appended cell exceeds the candidate cell limit");
    assert_eq!(
        append_error.resource_limit().map(EditResourceLimit::phase),
        Some(EditParsePhase::Result)
    );
}

#[test]
fn bounded_base_limit_precedes_stale_and_unsupported_transaction_preconditions() {
    let limits = SyntaxLimits {
        max_input_bytes: Some(SOURCE.len() - 1),
        ..SyntaxLimits::unbounded()
    };
    let stale = set_a1(Value::Number(2.0)).expecting_source(b"out of date source");
    let stale_limited = stale
        .execute_with_parse_options_and_limits(SOURCE, &ParseOptions::default(), &limits)
        .expect_err("the oversized base takes precedence over a stale source expectation");
    assert_eq!(
        stale_limited.resource_limit().map(EditResourceLimit::phase),
        Some(EditParsePhase::Base)
    );
    assert!(stale_limited.edit().is_none());

    let stale_unbounded = stale
        .execute_with_parse_options_and_limits(
            SOURCE,
            &ParseOptions::default(),
            &SyntaxLimits::unbounded(),
        )
        .expect_err("an admitted stale base remains an ordinary conflict");
    assert_eq!(
        stale_unbounded.edit().map(|error| error.kind),
        Some(EditErrorKind::Conflict)
    );

    let unsupported = EditTransaction {
        operations: vec![
            EditOperation::MoveBlock {
                sheet: SheetId::parse("data").expect("valid sheet id"),
                source: Range::parse("A1").expect("valid range"),
                destination: Coordinate::parse("B1").expect("valid coordinate"),
            },
            EditOperation::SetCell {
                sheet: SheetId::parse("data").expect("valid sheet id"),
                coordinate: Coordinate::parse("A1").expect("valid coordinate"),
                value: Value::Number(2.0),
            },
        ],
        expectations: EditExpectations::default(),
    };
    let unsupported_limited = unsupported
        .execute_with_parse_options_and_limits(SOURCE, &ParseOptions::default(), &limits)
        .expect_err("the oversized base takes precedence over an invalid operation combination");
    assert_eq!(
        unsupported_limited
            .resource_limit()
            .map(EditResourceLimit::phase),
        Some(EditParsePhase::Base)
    );
    assert!(unsupported_limited.edit().is_none());

    let unsupported_unbounded = unsupported
        .execute_with_parse_options_and_limits(
            SOURCE,
            &ParseOptions::default(),
            &SyntaxLimits::unbounded(),
        )
        .expect_err("an admitted invalid transaction remains an ordinary operation error");
    assert_eq!(
        unsupported_unbounded.edit().map(|error| error.kind),
        Some(EditErrorKind::UnsupportedOperationCombination)
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn limited_calls_retain_extension_capabilities_and_legacy_calls_remain_unbounded() {
    let exact_options = ParseOptions {
        supported_extensions: vec!["assertions@1".to_owned()],
    };
    let limits = SyntaxLimits::unbounded();
    let edited = set_a2(Value::Number(2.0))
        .execute_with_parse_options_and_limits(REQUIRED_EXTENSION_SOURCE, &exact_options, &limits)
        .expect("exact extension capability works through the limited API");
    assert!(edited.source.windows(3).any(|window| window == b"\n2\n"));

    let extension_candidate_error = set_a1(Value::Text("long".to_owned()))
        .execute_with_parse_options_and_limits(
            REQUIRED_EXTENSION_SMALL_SOURCE,
            &exact_options,
            &one_field_limit(),
        )
        .expect_err("candidate limits apply with exact extension support");
    assert_eq!(
        extension_candidate_error
            .resource_limit()
            .map(EditResourceLimit::phase),
        Some(EditParsePhase::Result)
    );

    let wrong_options = ParseOptions {
        supported_extensions: vec!["assertions@2".to_owned()],
    };
    let wrong_extension_error = set_a2(Value::Number(2.0))
        .execute_with_parse_options_and_limits(
            REQUIRED_EXTENSION_SOURCE,
            &wrong_options,
            &SyntaxLimits::unbounded(),
        )
        .expect_err("wrong extension major remains an ordinary edit error");
    assert!(wrong_extension_error.resource_limit().is_none());
    assert_eq!(
        diagnostic_codes(
            &wrong_extension_error
                .edit()
                .expect("edit error")
                .diagnostics
        ),
        ["MS3101"]
    );

    let bounded_error = set_a1(Value::Number(2.0))
        .execute_with_parse_options_and_limits(
            LONG_FIELD_SOURCE,
            &ParseOptions::default(),
            &one_field_limit(),
        )
        .expect_err("the bounded API rejects the long base field");
    assert!(matches!(bounded_error, LimitedEditError::ResourceLimit(_)));

    let legacy = set_a1(Value::Number(2.0));
    assert!(legacy.execute(LONG_FIELD_SOURCE).is_ok());
    assert!(
        legacy
            .execute_with_parse_options(LONG_FIELD_SOURCE, &ParseOptions::default())
            .is_ok()
    );
    assert!(marksheet_edit::transaction::execute(LONG_FIELD_SOURCE, &legacy).is_ok());
    assert!(
        marksheet_edit::transaction::execute_with_parse_options(
            LONG_FIELD_SOURCE,
            &legacy,
            &ParseOptions::default(),
        )
        .is_ok()
    );

    let committed = legacy
        .execute(LONG_FIELD_SOURCE)
        .expect("legacy transaction succeeds");
    assert!(
        committed
            .inverse_transaction
            .execute(&committed.source)
            .is_ok()
    );
    assert!(
        committed
            .inverse_transaction
            .execute_with_parse_options(&committed.source, &ParseOptions::default())
            .is_ok()
    );
    let mut default_session = EditSession::new(LONG_FIELD_SOURCE);
    assert!(default_session.execute(legacy.clone()).is_ok());
    let mut option_session =
        EditSession::new_with_parse_options(LONG_FIELD_SOURCE, &ParseOptions::default());
    assert!(option_session.execute(legacy).is_ok());

    let malformed_outer = b"#!marksheet 0.1\n@unknown\n@sheet data \"Data\"\n";
    let malformed_csv = b"#!marksheet 0.1\n@sheet data \"Data\"\n@block A1 csv\n1\"2\n@end\n";
    for source in [malformed_outer.as_slice(), malformed_csv.as_slice()] {
        let error = set_a1(Value::Number(2.0))
            .execute_with_parse_options_and_limits(
                source,
                &ParseOptions::default(),
                &SyntaxLimits::unbounded(),
            )
            .expect_err("ordinary malformed source remains an edit error");
        assert!(error.resource_limit().is_none());
        let edit = error.edit().expect("ordinary edit error");
        assert!(
            diagnostic_codes(&edit.diagnostics)
                .iter()
                .any(|code| matches!(*code, "MS1101" | "MS1102")),
            "expected ordinary syntax diagnostic: {edit:?}"
        );
    }
}

#[test]
fn limited_session_rejects_base_and_result_without_changing_source_or_history() {
    let limits = one_field_limit();
    let mut options = ParseOptions {
        supported_extensions: vec!["assertions@1".to_owned()],
    };
    let mut session = EditSession::new_with_parse_options_and_limits(SOURCE, &options, &limits);
    options.supported_extensions.clear();
    assert_eq!(session.syntax_limits(), limits);
    assert_eq!(
        session.parse_options().supported_extensions,
        ["assertions@1"],
        "session owns a cloned extension policy"
    );
    let before = session.source().to_vec();

    let error = session
        .execute(set_a1(Value::Text("long".to_owned())))
        .expect_err("candidate field exceeds the session limit");
    assert_eq!(error.kind, HistoryErrorKind::Edit);
    assert_eq!(
        error.resource_limit().map(EditResourceLimit::phase),
        Some(EditParsePhase::Result)
    );
    assert_eq!(session.source(), before);
    assert_eq!(session.undo_len(), 0);
    assert_eq!(session.redo_len(), 0);

    let base_session = EditSession::new_with_parse_options_and_limits(
        LONG_FIELD_SOURCE,
        &ParseOptions::default(),
        &limits,
    );
    let base_error = base_session
        .intent(set_a1(Value::Number(2.0)))
        .expect_err("base field exceeds the session limit");
    assert_eq!(base_error.kind, HistoryErrorKind::InvalidSource);
    assert_eq!(
        base_error.resource_limit().map(EditResourceLimit::phase),
        Some(EditParsePhase::Base)
    );
    assert_eq!(base_session.source(), LONG_FIELD_SOURCE);
    assert_eq!(base_session.undo_len(), 0);
    assert_eq!(base_session.redo_len(), 0);
}

#[test]
fn limited_session_preserves_history_when_rebase_or_undo_hits_a_limit() {
    let limits = one_field_limit();
    let mut session =
        EditSession::new_with_parse_options_and_limits(SOURCE, &ParseOptions::default(), &limits);
    let intent = session
        .intent(set_a1(Value::Number(2.0)))
        .expect("initial source is admitted");
    let before_rebase = session.source().to_vec();
    let rebase_error = session
        .rebase_and_execute(LONG_FIELD_SOURCE, intent)
        .expect_err("external base exceeds the session limit");
    assert_eq!(rebase_error.kind, HistoryErrorKind::InvalidSource);
    assert_eq!(
        rebase_error.resource_limit().map(EditResourceLimit::phase),
        Some(EditParsePhase::Base)
    );
    assert_eq!(session.source(), before_rebase);
    assert_eq!(session.undo_len(), 0);
    assert_eq!(session.redo_len(), 0);

    session
        .execute(set_a1(Value::Number(2.0)))
        .expect("within-limit edit commits");
    session.replace_source(LONG_FIELD_SOURCE);
    let undo_error = session
        .undo_edit()
        .expect_err("changed source exceeds the session limit before undo patch validation");
    assert_eq!(undo_error.kind, HistoryErrorKind::InvalidSource);
    assert_eq!(
        undo_error.resource_limit().map(EditResourceLimit::phase),
        Some(EditParsePhase::Base)
    );
    assert_eq!(session.source(), LONG_FIELD_SOURCE);
    assert_eq!(session.undo_len(), 1);
    assert_eq!(session.redo_len(), 0);
}

#[test]
fn limited_rebase_candidate_and_redo_failures_leave_history_untouched() {
    let limits = one_field_limit();
    let mut session =
        EditSession::new_with_parse_options_and_limits(SOURCE, &ParseOptions::default(), &limits);
    session
        .execute(set_a1(Value::Number(2.0)))
        .expect("within-limit edit commits");
    session.undo_edit().expect("within-limit undo commits");
    assert_eq!(session.source(), SOURCE);
    assert_eq!(session.undo_len(), 0);
    assert_eq!(session.redo_len(), 1);

    let intent = session
        .intent(set_a1(Value::Text("long".to_owned())))
        .expect("base source remains admitted");
    let external =
        b"#!marksheet 0.1\n# external comment\n@sheet data \"Data\"\n@block A1 csv\n1\n@end\n";
    let rebase_error = session
        .rebase_and_execute(external, intent)
        .expect_err("rebased candidate exceeds the fixed field limit");
    assert_eq!(rebase_error.kind, HistoryErrorKind::Edit);
    assert_eq!(
        rebase_error.resource_limit().map(EditResourceLimit::phase),
        Some(EditParsePhase::Result)
    );
    assert_eq!(session.source(), SOURCE);
    assert_eq!(session.undo_len(), 0);
    assert_eq!(session.redo_len(), 1);

    session.replace_source(LONG_FIELD_SOURCE);
    let redo_error = session
        .redo_edit()
        .expect_err("changed source exceeds the limit before redo patch validation");
    assert_eq!(redo_error.kind, HistoryErrorKind::InvalidSource);
    assert_eq!(
        redo_error.resource_limit().map(EditResourceLimit::phase),
        Some(EditParsePhase::Base)
    );
    assert_eq!(session.source(), LONG_FIELD_SOURCE);
    assert_eq!(session.undo_len(), 0);
    assert_eq!(session.redo_len(), 1);
}

#[test]
fn limited_inverse_error_remains_separate_from_legacy_inverse_errors() {
    let committed = set_a1(Value::Number(2.0))
        .execute(LONG_FIELD_SOURCE)
        .expect("legacy execution remains unbounded");
    let error = committed
        .inverse_transaction
        .execute_with_parse_options_and_limits(
            &committed.source,
            &ParseOptions::default(),
            &one_field_limit(),
        )
        .expect_err("bounded inverse reports the resource limit separately");
    assert!(matches!(error, LimitedInverseEditError::ResourceLimit(_)));
}
