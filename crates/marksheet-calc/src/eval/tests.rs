use std::collections::BTreeMap;

use marksheet_model::{ByteSpan, CellError, Coordinate};
use time::{Date, Month, OffsetDateTime, format_description::well_known::Rfc3339};

use super::*;
use crate::formula::{ParseLimits, Reference, parse};

#[derive(Default)]
struct TestContext {
    cells: BTreeMap<Coordinate, CalcValue>,
    names: BTreeMap<String, ResolvedValue>,
}

impl TestContext {
    fn with(mut self, address: &str, value: CalcValue) -> Self {
        self.cells
            .insert(Coordinate::parse(address).unwrap(), value);
        self
    }

    fn with_name(mut self, name: &str, value: ResolvedValue) -> Self {
        self.names.insert(name.to_owned(), value);
        self
    }
}

impl EvaluationContext for TestContext {
    fn resolve(&self, reference: &Reference, _span: ByteSpan) -> Result<ResolvedValue, CellError> {
        match reference {
            Reference::Cell { address, .. } => Ok(self
                .cells
                .get(&address.coordinate)
                .cloned()
                .unwrap_or(CalcValue::Blank)
                .into()),
            Reference::Range(range) => {
                let start_column = range
                    .start
                    .coordinate
                    .column
                    .min(range.end.coordinate.column);
                let end_column = range
                    .start
                    .coordinate
                    .column
                    .max(range.end.coordinate.column);
                let start_row = range.start.coordinate.row.min(range.end.coordinate.row);
                let end_row = range.start.coordinate.row.max(range.end.coordinate.row);
                let rows = usize::try_from(end_row - start_row + 1).unwrap();
                let columns = usize::try_from(end_column - start_column + 1).unwrap();
                let mut values = Vec::with_capacity(rows * columns);
                for row in start_row..=end_row {
                    for column in start_column..=end_column {
                        let coordinate = Coordinate::new(column, row).unwrap();
                        values.push(
                            self.cells
                                .get(&coordinate)
                                .cloned()
                                .unwrap_or(CalcValue::Blank),
                        );
                    }
                }
                Ok(RectangularRange::new(rows, columns, values).unwrap().into())
            }
            Reference::Name { name } => self
                .names
                .get(name.as_str())
                .cloned()
                .ok_or(CellError::Name),
            Reference::Structured(_) => Err(CellError::Reference),
        }
    }
}

fn value<C: EvaluationContext + ?Sized>(formula: &str, context: &C) -> CalcValue {
    let formula = parse(formula, &ParseLimits::default()).unwrap();
    evaluate_with_defaults(&formula, context).unwrap().value
}

fn empty() -> TestContext {
    TestContext::default()
}

mod operators {
    use super::*;

    #[test]
    fn arithmetic_and_coercion() {
        let context = TestContext::default().with("A1", CalcValue::Blank);
        assert_eq!(value("=1+2*3", &context), CalcValue::Number(7.0));
        assert_eq!(value("=2^3^2", &context), CalcValue::Number(512.0));
        assert_eq!(value("=-2^2", &context), CalcValue::Number(-4.0));
        assert_eq!(value("=2^-2", &context), CalcValue::Number(0.25));
        assert_eq!(value("=A1+TRUE+2", &context), CalcValue::Number(3.0));
        assert_eq!(
            value("=\"2\"+1", &context),
            CalcValue::Error(CellError::Value)
        );
    }

    #[test]
    fn arithmetic_domain_errors_are_values() {
        assert_eq!(
            value("=1/0", &empty()),
            CalcValue::Error(CellError::DivisionByZero)
        );
        assert_eq!(value("=0^0", &empty()), CalcValue::Number(1.0));
        assert_eq!(
            value("=0^-1", &empty()),
            CalcValue::Error(CellError::DivisionByZero)
        );
        assert_eq!(
            value("=(-1)^0.5", &empty()),
            CalcValue::Error(CellError::Number)
        );
        assert_eq!(
            value("=1e308*1e308", &empty()),
            CalcValue::Error(CellError::Number)
        );
    }

    #[test]
    fn concatenation_and_comparison_follow_typed_rules() {
        let date = Date::from_calendar_date(2026, Month::August, 16).unwrap();
        let context = TestContext::default()
            .with("A1", CalcValue::Blank)
            .with("A2", CalcValue::Text(String::new()))
            .with("A3", CalcValue::Date(date));
        assert_eq!(
            value("=A1&12&TRUE&A3", &context),
            CalcValue::Text("12TRUE2026-08-16".to_owned())
        );
        assert_eq!(value("=A1=A2", &context), CalcValue::Boolean(false));
        assert_eq!(value("=1=TRUE", &context), CalcValue::Boolean(false));
        assert_eq!(value("=\"A\"<\"a\"", &context), CalcValue::Boolean(true));
        assert_eq!(
            value("=1<TRUE", &context),
            CalcValue::Error(CellError::Value)
        );
    }

    #[test]
    fn errors_propagate_left_to_right() {
        assert_eq!(
            value("=#N/A+#REF!", &empty()),
            CalcValue::Error(CellError::NotAvailable)
        );
        assert_eq!(
            value("=1+#REF!", &empty()),
            CalcValue::Error(CellError::Reference)
        );
        assert_eq!(
            value("=MISSING(1/0)", &empty()),
            CalcValue::Error(CellError::Name)
        );
    }

    #[test]
    fn invalid_a1_shaped_calls_are_unknown_functions() {
        for formula in ["=A01()", "=A0()"] {
            assert_eq!(
                value(formula, &empty()),
                CalcValue::Error(CellError::Name),
                "{formula} should remain a syntactically valid unknown call"
            );
        }
    }

    #[test]
    fn one_cell_range_syntax_remains_a_range() {
        let context = TestContext::default().with("A1", CalcValue::Number(4.0));
        assert_eq!(
            value("=A1:A1", &context),
            CalcValue::Error(CellError::Value)
        );
        assert_eq!(value("=SUM(A1:A1)", &context), CalcValue::Number(4.0));
        assert_eq!(value("=INDEX(A1:A1,1)", &context), CalcValue::Number(4.0));
    }

    #[test]
    fn datetime_equality_preserves_offset_but_ordering_uses_instant() {
        let first = OffsetDateTime::parse("2026-01-01T01:00:00+01:00", &Rfc3339).unwrap();
        let second = OffsetDateTime::parse("2026-01-01T00:00:00Z", &Rfc3339).unwrap();
        let context = TestContext::default()
            .with("A1", CalcValue::DateTime(first))
            .with("A2", CalcValue::DateTime(second));
        assert_eq!(value("=A1=A2", &context), CalcValue::Boolean(false));
        assert_eq!(value("=A1<=A2", &context), CalcValue::Boolean(true));
        assert_eq!(value("=A1>=A2", &context), CalcValue::Boolean(true));
    }
}

mod aggregation_and_logic {
    use super::*;

    #[derive(Default)]
    struct RangeResolutionCounter {
        resolutions: std::cell::Cell<usize>,
    }

    impl EvaluationContext for RangeResolutionCounter {
        fn resolve(
            &self,
            reference: &Reference,
            _span: ByteSpan,
        ) -> Result<ResolvedValue, CellError> {
            if matches!(reference, Reference::Range(_)) {
                self.resolutions
                    .set(self.resolutions.get().saturating_add(1));
                return Ok(RectangularRange::new(
                    2,
                    1,
                    vec![CalcValue::Number(2.0), CalcValue::Number(4.0)],
                )
                .unwrap()
                .into());
            }
            Err(CellError::Reference)
        }
    }

    fn mixed_context() -> TestContext {
        TestContext::default()
            .with("A1", CalcValue::Number(2.0))
            .with("A2", CalcValue::Blank)
            .with("A3", CalcValue::Text("3".to_owned()))
            .with("A4", CalcValue::Boolean(true))
            .with("A5", CalcValue::Number(4.0))
    }

    #[test]
    fn aggregations_filter_types_and_define_empty_results() {
        let context = mixed_context();
        assert_eq!(value("=SUM(A1:A5)", &context), CalcValue::Number(6.0));
        assert_eq!(value("=AVERAGE(A1:A5)", &context), CalcValue::Number(3.0));
        assert_eq!(value("=MIN(3,-1,2)", &context), CalcValue::Number(-1.0));
        assert_eq!(value("=MAX(3,-1,2)", &context), CalcValue::Number(3.0));
        assert_eq!(value("=COUNT(A1:A5)", &context), CalcValue::Number(2.0));
        assert_eq!(
            value("=AVERAGE(\"x\")", &context),
            CalcValue::Error(CellError::DivisionByZero)
        );
        assert_eq!(
            value("=MIN(\"x\")", &context),
            CalcValue::Error(CellError::Value)
        );
    }

    #[test]
    fn counta_counts_errors_while_other_aggregates_propagate_them() {
        let context = TestContext::default()
            .with("A1", CalcValue::Blank)
            .with("A2", CalcValue::Text(String::new()))
            .with("A3", CalcValue::Error(CellError::NotAvailable));
        assert_eq!(value("=COUNTA(A1:A3)", &context), CalcValue::Number(2.0));
        assert_eq!(
            value("=SUM(A1:A3)", &context),
            CalcValue::Error(CellError::NotAvailable)
        );
    }

    #[test]
    fn empty_ranges_have_normal_aggregate_results() {
        let context = TestContext::default().with_name(
            "empty_data",
            RectangularRange::new(0, 1, Vec::new()).unwrap().into(),
        );
        assert_eq!(value("=SUM(empty_data)", &context), CalcValue::Number(0.0));
        assert_eq!(
            value("=COUNT(empty_data)", &context),
            CalcValue::Number(0.0)
        );
        assert_eq!(
            value("=AVERAGE(empty_data)", &context),
            CalcValue::Error(CellError::DivisionByZero)
        );
    }

    #[test]
    fn lazy_logic_does_not_evaluate_unused_inputs() {
        assert_eq!(value("=IF(TRUE,7,1/0)", &empty()), CalcValue::Number(7.0));
        assert_eq!(value("=IFERROR(3,#N/A)", &empty()), CalcValue::Number(3.0));
        assert_eq!(
            value("=AND(FALSE,#N/A)", &empty()),
            CalcValue::Boolean(false)
        );
        assert_eq!(value("=OR(TRUE,#N/A)", &empty()), CalcValue::Boolean(true));
        assert_eq!(value("=NOT(0)", &empty()), CalcValue::Boolean(true));
        assert_eq!(
            value("=AND(#N/A,FALSE)", &empty()),
            CalcValue::Error(CellError::NotAvailable)
        );
    }

    #[test]
    fn lazy_scalar_logic_rejects_selected_ranges_without_evaluating_unused_branches() {
        let context = TestContext::default()
            .with("A1", CalcValue::Number(2.0))
            .with("A2", CalcValue::Number(4.0));

        assert_eq!(
            value("=SUM(IF(TRUE,A1:A2,#N/A))", &context),
            CalcValue::Error(CellError::Value)
        );
        assert_eq!(
            value("=SUM(IF(FALSE,#N/A,A1:A2))", &context),
            CalcValue::Error(CellError::Value)
        );
        assert_eq!(
            value("=SUM(IFERROR(#N/A,A1:A2))", &context),
            CalcValue::Error(CellError::Value)
        );
        assert_eq!(value("=IFERROR(A1:A2,9)", &context), CalcValue::Number(9.0));

        let counter = RangeResolutionCounter::default();
        assert_eq!(
            value("=SUM(IF(TRUE,7,A1:A2))", &counter),
            CalcValue::Number(7.0)
        );
        assert_eq!(counter.resolutions.get(), 0);
        assert_eq!(
            value("=SUM(IFERROR(3,A1:A2))", &counter),
            CalcValue::Number(3.0)
        );
        assert_eq!(counter.resolutions.get(), 0);
    }
}

mod numeric_and_text {
    use super::*;

    #[test]
    fn numeric_functions_cover_sign_and_rounding_modes() {
        assert_eq!(value("=ABS(-3)", &empty()), CalcValue::Number(3.0));
        assert_eq!(value("=INT(-1.2)", &empty()), CalcValue::Number(-2.0));
        assert_eq!(value("=MOD(-5,3)", &empty()), CalcValue::Number(1.0));
        assert_eq!(value("=MOD(5,-3)", &empty()), CalcValue::Number(-1.0));
        assert_eq!(value("=ROUND(-2.5,0)", &empty()), CalcValue::Number(-3.0));
        assert_eq!(value("=ROUND(125,-1)", &empty()), CalcValue::Number(130.0));
        assert_eq!(
            value("=ROUNDUP(-1.21,1)", &empty()),
            CalcValue::Number(-1.3)
        );
        assert_eq!(
            value("=ROUNDDOWN(-1.29,1)", &empty()),
            CalcValue::Number(-1.2)
        );
    }

    #[test]
    fn rounding_uses_the_exact_binary64_value() {
        assert_eq!(value("=ROUND(0.15,1)", &empty()), CalcValue::Number(0.1));
        assert_eq!(value("=ROUND(2.675,2)", &empty()), CalcValue::Number(2.67));
        assert_eq!(value("=ROUND(-0.15,1)", &empty()), CalcValue::Number(-0.1));
        assert_eq!(value("=ROUNDUP(0.15,1)", &empty()), CalcValue::Number(0.2));
        assert_eq!(value("=ROUNDUP(0.25,2)", &empty()), CalcValue::Number(0.25));
        assert_eq!(
            value("=ROUNDDOWN(2.675,2)", &empty()),
            CalcValue::Number(2.67)
        );
    }

    #[test]
    fn rounding_places_left_of_the_point_keep_their_sign() {
        assert_eq!(
            value("=ROUND(-1500,-3)", &empty()),
            CalcValue::Number(-2000.0)
        );
        assert_eq!(
            value("=ROUNDUP(-125,-2)", &empty()),
            CalcValue::Number(-200.0)
        );
        assert_eq!(
            value("=ROUNDDOWN(-125,-1)", &empty()),
            CalcValue::Number(-120.0)
        );
        assert_eq!(
            value("=ROUNDDOWN(125,-3)", &empty()),
            CalcValue::Number(0.0)
        );
        assert_eq!(
            value("=ROUNDUP(125,-3)", &empty()),
            CalcValue::Number(1000.0)
        );
    }

    #[test]
    fn numeric_function_domains_are_checked() {
        assert_eq!(
            value("=MOD(1,0)", &empty()),
            CalcValue::Error(CellError::DivisionByZero)
        );
        assert_eq!(
            value("=ROUND(1,1.5)", &empty()),
            CalcValue::Error(CellError::Number)
        );
        assert_eq!(
            value("=ROUND(1,309)", &empty()),
            CalcValue::Error(CellError::Number)
        );
        assert_eq!(
            value("=ROUNDUP(1.7976931348623157E308,-308)", &empty()),
            CalcValue::Error(CellError::Number)
        );
    }

    #[test]
    fn text_functions_use_unicode_scalar_positions_and_ascii_case() {
        assert_eq!(
            value("=LEFT(\"A😀b\",2)", &empty()),
            CalcValue::Text("A😀".to_owned())
        );
        assert_eq!(
            value("=RIGHT(\"A😀b\",2)", &empty()),
            CalcValue::Text("😀b".to_owned())
        );
        assert_eq!(
            value("=MID(\"A😀bc\",2,2)", &empty()),
            CalcValue::Text("😀b".to_owned())
        );
        assert_eq!(value("=LEN(\"A😀\")", &empty()), CalcValue::Number(2.0));
        assert_eq!(
            value("=LOWER(\"ÄBC\")", &empty()),
            CalcValue::Text("Äbc".to_owned())
        );
        assert_eq!(
            value("=UPPER(\"äbc\")", &empty()),
            CalcValue::Text("äBC".to_owned())
        );
        assert_eq!(
            value("=TRIM(\"  a   b  \")", &empty()),
            CalcValue::Text("a b".to_owned())
        );
    }

    #[test]
    fn concat_flattens_ranges_row_major() {
        let context = TestContext::default()
            .with("A1", CalcValue::Text("a".to_owned()))
            .with("B1", CalcValue::Number(2.0))
            .with("A2", CalcValue::Boolean(true))
            .with("B2", CalcValue::Text("z".to_owned()));
        assert_eq!(
            value("=CONCAT(A1:B2)", &context),
            CalcValue::Text("a2TRUEz".to_owned())
        );
    }

    #[test]
    fn numeric_text_uses_canonical_number_spelling() {
        assert_eq!(
            value("=CONCAT(1e20)", &empty()),
            CalcValue::Text("100000000000000000000".to_owned())
        );
        assert_eq!(
            value("=CONCAT(6e4)", &empty()),
            CalcValue::Text("60000".to_owned())
        );
        assert_eq!(
            value("=CONCAT(1e21)", &empty()),
            CalcValue::Text("1e21".to_owned())
        );
        assert_eq!(
            value("=CONCAT(1e-7)", &empty()),
            CalcValue::Text("1e-7".to_owned())
        );
        assert_eq!(
            value("=CONCAT(-0)", &empty()),
            CalcValue::Text("-0".to_owned())
        );
        assert_eq!(
            text_coercion(&CalcValue::Number(f64::INFINITY)),
            Err(CellError::Number)
        );
    }
}

mod lookup_date_and_inspection {
    use super::*;

    #[test]
    fn index_and_match_observe_shape_order_and_errors() {
        let context = TestContext::default()
            .with("A1", CalcValue::Text("x".to_owned()))
            .with("B1", CalcValue::Text("b".to_owned()))
            .with("A2", CalcValue::Text("y".to_owned()))
            .with("B2", CalcValue::Text("x".to_owned()));
        assert_eq!(
            value("=INDEX(A1:B2,2,2)", &context),
            CalcValue::Text("x".to_owned())
        );
        assert_eq!(
            value("=MATCH(\"x\",A1:A2,0)", &context),
            CalcValue::Number(1.0)
        );
        assert_eq!(
            value("=INDEX(A1:B2,2)", &context),
            CalcValue::Error(CellError::Value)
        );
        assert_eq!(
            value("=MATCH(\"q\",A1:A2)", &context),
            CalcValue::Error(CellError::NotAvailable)
        );
        assert_eq!(
            value("=MATCH(\"x\",A1:A2,1)", &context),
            CalcValue::Error(CellError::Value)
        );
        assert_eq!(
            value("=INDEX(A1,1)", &context),
            CalcValue::Error(CellError::Value)
        );
        assert_eq!(
            value("=MATCH(\"x\",A1,0)", &context),
            CalcValue::Error(CellError::Value)
        );
    }

    #[test]
    fn empty_lookup_ranges_return_ordinary_errors() {
        let context = TestContext::default().with_name(
            "empty_data",
            RectangularRange::new(0, 1, Vec::new()).unwrap().into(),
        );
        assert_eq!(
            value("=INDEX(empty_data,1)", &context),
            CalcValue::Error(CellError::Reference)
        );
        assert_eq!(
            value("=MATCH(1,empty_data,0)", &context),
            CalcValue::Error(CellError::NotAvailable)
        );
    }

    #[test]
    fn dates_are_strict_and_datetimes_use_their_stored_offset() {
        let datetime = OffsetDateTime::parse("2026-01-01T00:30:00+02:00", &Rfc3339).unwrap();
        let context = TestContext::default().with("A1", CalcValue::DateTime(datetime));
        assert_eq!(
            value("=DATE(2024,2,29)", &context),
            CalcValue::Date(Date::from_calendar_date(2024, Month::February, 29).unwrap())
        );
        assert_eq!(
            value("=DATE(2023,2,29)", &context),
            CalcValue::Error(CellError::Number)
        );
        assert_eq!(value("=YEAR(A1)", &context), CalcValue::Number(2026.0));
        assert_eq!(value("=MONTH(A1)", &context), CalcValue::Number(1.0));
        assert_eq!(value("=DAY(A1)", &context), CalcValue::Number(1.0));
    }

    #[test]
    fn inspection_functions_do_not_propagate_errors() {
        let context = TestContext::default()
            .with("A1", CalcValue::Blank)
            .with("A2", CalcValue::Text(String::new()));
        assert_eq!(value("=ISBLANK(A1)", &context), CalcValue::Boolean(true));
        assert_eq!(value("=ISBLANK(A2)", &context), CalcValue::Boolean(false));
        assert_eq!(value("=ISNUMBER(1)", &context), CalcValue::Boolean(true));
        assert_eq!(value("=ISTEXT(\"1\")", &context), CalcValue::Boolean(true));
        assert_eq!(value("=ISERROR(#N/A)", &context), CalcValue::Boolean(true));
        assert_eq!(
            value("=ISNUMBER(#N/A)", &context),
            CalcValue::Boolean(false)
        );
    }
}

mod limits {
    use super::*;

    #[test]
    fn work_limits_are_operational_errors() {
        let formula = parse("=1", &ParseLimits::default()).unwrap();
        let error = evaluate(
            &formula,
            &empty(),
            &EvaluationLimits {
                max_steps: 0,
                ..EvaluationLimits::default()
            },
        )
        .unwrap_err();
        assert!(matches!(
            error,
            EvaluationError::StepLimitExceeded { limit: 0, .. }
        ));
        assert_eq!(
            error.stats(),
            EvaluationStats {
                steps: 1,
                range_cells: 0,
                text_bytes: 0,
            }
        );

        let formula = parse("=SUM(A1:A2)", &ParseLimits::default()).unwrap();
        let error = evaluate(
            &formula,
            &empty(),
            &EvaluationLimits {
                max_range_cells: 1,
                ..EvaluationLimits::default()
            },
        )
        .unwrap_err();
        assert!(matches!(
            error,
            EvaluationError::RangeCellLimitExceeded { limit: 1, .. }
        ));
        assert_eq!(
            error.stats(),
            EvaluationStats {
                steps: 2,
                range_cells: 2,
                text_bytes: 0,
            }
        );
    }

    #[test]
    fn text_limit_is_not_a_cell_error() {
        let formula = parse("=\"abcd\"", &ParseLimits::default()).unwrap();
        let error = evaluate(
            &formula,
            &empty(),
            &EvaluationLimits {
                max_text_bytes: 3,
                ..EvaluationLimits::default()
            },
        )
        .unwrap_err();
        assert!(matches!(
            error,
            EvaluationError::TextByteLimitExceeded { limit: 3, .. }
        ));
        assert_eq!(
            error.stats(),
            EvaluationStats {
                steps: 1,
                range_cells: 0,
                text_bytes: 4,
            }
        );

        let formula = parse("=A1", &ParseLimits::default()).unwrap();
        let context = TestContext::default().with("A1", CalcValue::Text("abcd".to_owned()));
        let error = evaluate(
            &formula,
            &context,
            &EvaluationLimits {
                max_text_bytes: 3,
                ..EvaluationLimits::default()
            },
        )
        .unwrap_err();
        assert!(matches!(
            error,
            EvaluationError::TextByteLimitExceeded { limit: 3, .. }
        ));
        assert_eq!(
            error.stats(),
            EvaluationStats {
                steps: 1,
                range_cells: 0,
                text_bytes: 4,
            }
        );
    }
}

/// The limits-aware resolution path is additive: it is a defaulted trait
/// method, so a context written against the original [`EvaluationContext`]
/// API keeps compiling and keeps behaving exactly as it did.
mod context_compatibility {
    use super::*;

    /// Implements *only* the original `resolve(&self, &Reference, ByteSpan)
    /// -> Result<ResolvedValue, CellError>`, with no knowledge that
    /// `resolve_within_limits` exists. That this compiles is the point of the
    /// test module: adding the budget-aware path did not change the published
    /// trait's required surface.
    struct LegacyContext;

    impl EvaluationContext for LegacyContext {
        fn resolve(
            &self,
            reference: &Reference,
            _span: ByteSpan,
        ) -> Result<ResolvedValue, CellError> {
            match reference {
                Reference::Cell { .. } => Ok(ResolvedValue::Scalar(CalcValue::Number(2.0))),
                Reference::Range(_) => Ok(ResolvedValue::Range(
                    RectangularRange::new(
                        2,
                        1,
                        vec![CalcValue::Number(1.0), CalcValue::Number(2.0)],
                    )
                    .unwrap(),
                )),
                Reference::Name { .. } => Err(CellError::Name),
                Reference::Structured(_) => Err(CellError::Reference),
            }
        }
    }

    #[test]
    fn a_context_implementing_only_resolve_still_evaluates() {
        let formula = parse("=A1+SUM(B1:B2)", &ParseLimits::default()).unwrap();
        assert_eq!(
            evaluate_with_defaults(&formula, &LegacyContext)
                .unwrap()
                .value,
            CalcValue::Number(5.0)
        );
    }

    #[test]
    fn the_default_resolve_within_limits_delegates_to_resolve() {
        let formula = parse("=undefined_name", &ParseLimits::default()).unwrap();
        let crate::formula::ExprKind::Reference { reference } = &formula.expression.kind else {
            panic!("expected a reference expression");
        };
        assert_eq!(
            LegacyContext.resolve_within_limits(
                reference,
                formula.expression.span,
                &EvaluationLimits::default(),
                EvaluationStats::default(),
            ),
            Err(ResolveError::Cell(CellError::Name)),
            "a cell error from the original method surfaces as ResolveError::Cell"
        );
    }

    #[test]
    fn a_legacy_context_is_still_bounded_by_per_cell_accounting() {
        // Without an override the range is materialized first and rejected as
        // it is consumed -- the pre-existing behavior, unchanged.
        let formula = parse("=SUM(B1:B2)", &ParseLimits::default()).unwrap();
        let error = evaluate(
            &formula,
            &LegacyContext,
            &EvaluationLimits {
                max_range_cells: 1,
                ..EvaluationLimits::default()
            },
        )
        .unwrap_err();
        assert!(matches!(
            error,
            EvaluationError::RangeCellLimitExceeded { limit: 1, .. }
        ));
    }

    /// Overrides `resolve_within_limits` to reject an oversized range before
    /// materializing it, the way the workbook engine's context does.
    struct BoundedContext;

    impl EvaluationContext for BoundedContext {
        fn resolve(
            &self,
            reference: &Reference,
            span: ByteSpan,
        ) -> Result<ResolvedValue, CellError> {
            LegacyContext.resolve(reference, span)
        }

        fn resolve_within_limits(
            &self,
            reference: &Reference,
            span: ByteSpan,
            limits: &EvaluationLimits,
            stats: EvaluationStats,
        ) -> Result<ResolvedValue, ResolveError> {
            if matches!(reference, Reference::Range(_)) {
                let projected = stats.range_cells.saturating_add(2);
                if projected > limits.max_range_cells {
                    return Err(ResolveError::Limit(
                        EvaluationError::RangeCellLimitExceeded {
                            limit: limits.max_range_cells,
                            stats: EvaluationStats {
                                range_cells: projected,
                                ..stats
                            },
                        },
                    ));
                }
            }
            self.resolve(reference, span).map_err(ResolveError::Cell)
        }
    }

    #[test]
    fn an_overriding_context_reports_the_limit_before_materializing() {
        let formula = parse("=SUM(B1:B2)", &ParseLimits::default()).unwrap();
        let error = evaluate(
            &formula,
            &BoundedContext,
            &EvaluationLimits {
                max_range_cells: 1,
                ..EvaluationLimits::default()
            },
        )
        .unwrap_err();
        assert!(matches!(
            error,
            EvaluationError::RangeCellLimitExceeded { limit: 1, .. }
        ));
        assert_eq!(
            error.stats().range_cells,
            2,
            "the whole range is accounted for atomically, not one cell at a time"
        );
    }
}

mod expanded_functions {
    use super::*;

    fn assert_approx(actual: CalcValue, expected: f64, tolerance: f64) {
        match actual {
            CalcValue::Number(value) => assert!(
                (value - expected).abs() <= tolerance,
                "expected {expected} ± {tolerance}, got {value}"
            ),
            other => panic!("expected Number({expected}), got {other:?}"),
        }
    }

    #[test]
    fn conditional_and_extra_aggregates() {
        let ctx = TestContext::default()
            .with("A1", CalcValue::Text("us".into()))
            .with("A2", CalcValue::Text("eu".into()))
            .with("A3", CalcValue::Text("US".into()))
            .with("A4", CalcValue::Blank)
            .with("B1", CalcValue::Number(10.0))
            .with("B2", CalcValue::Number(20.0))
            .with("B3", CalcValue::Number(30.0))
            .with("B4", CalcValue::Number(40.0))
            .with("C1", CalcValue::Number(2.0))
            .with("C2", CalcValue::Number(3.0))
            .with("C3", CalcValue::Number(4.0))
            .with("C4", CalcValue::Number(5.0));

        assert_eq!(value("=COUNTBLANK(A1:A4)", &ctx), CalcValue::Number(1.0));
        assert_eq!(value("=PRODUCT(B1:B3)", &ctx), CalcValue::Number(6000.0));
        assert_eq!(value("=PRODUCT(A4)", &ctx), CalcValue::Number(0.0));
        assert_eq!(
            value("=SUMPRODUCT(B1:B3,C1:C3)", &ctx),
            CalcValue::Number(200.0)
        );
        assert_eq!(
            value("=COUNTIF(A1:A4,\"us\")", &ctx),
            CalcValue::Number(2.0)
        );
        assert_eq!(
            value("=COUNTIF(B1:B4,\">15\")", &ctx),
            CalcValue::Number(3.0)
        );
        assert_eq!(
            value("=COUNTIF(A1:A4,\"u?\")", &ctx),
            CalcValue::Number(2.0)
        );
        assert_eq!(
            value("=SUMIF(A1:A4,\"us\",B1:B4)", &ctx),
            CalcValue::Number(40.0)
        );
        assert_eq!(
            value("=AVERAGEIF(A1:A4,\"us\",B1:B4)", &ctx),
            CalcValue::Number(20.0)
        );
        assert_eq!(
            value("=COUNTIFS(A1:A4,\"us\",B1:B4,\">15\")", &ctx),
            CalcValue::Number(1.0)
        );
        assert_eq!(
            value("=SUMIFS(C1:C4,A1:A4,\"us\",B1:B4,\">=10\")", &ctx),
            CalcValue::Number(6.0)
        );
        assert_eq!(
            value("=AVERAGEIFS(C1:C4,A1:A4,\"us\",B1:B4,\">=10\")", &ctx),
            CalcValue::Number(3.0)
        );
    }

    #[test]
    fn statistics_functions() {
        let ctx = TestContext::default()
            .with("A1", CalcValue::Number(10.0))
            .with("A2", CalcValue::Number(20.0))
            .with("A3", CalcValue::Number(20.0))
            .with("A4", CalcValue::Number(40.0))
            .with("A5", CalcValue::Number(50.0));

        assert_eq!(value("=MEDIAN(A1:A5)", &ctx), CalcValue::Number(20.0));
        assert_eq!(value("=MEDIAN(1,2,3,4)", &ctx), CalcValue::Number(2.5));
        assert_eq!(value("=LARGE(A1:A5,2)", &ctx), CalcValue::Number(40.0));
        assert_eq!(value("=SMALL(A1:A5,1)", &ctx), CalcValue::Number(10.0));
        assert_eq!(value("=RANK(20,A1:A5)", &ctx), CalcValue::Number(3.0));
        assert_eq!(value("=RANK.EQ(20,A1:A5,1)", &ctx), CalcValue::Number(2.0));
        assert_eq!(value("=RANK.AVG(20,A1:A5)", &ctx), CalcValue::Number(3.5));
        assert_approx(value("=VAR.S(A1:A5)", &ctx), 270.0, 1e-9);
        assert_approx(value("=VAR.P(A1:A5)", &ctx), 216.0, 1e-9);
        assert_approx(value("=STDEV.S(A1:A5)", &ctx), 270.0_f64.sqrt(), 1e-9);
        assert_approx(value("=STDEV.P(A1:A5)", &ctx), 216.0_f64.sqrt(), 1e-9);
        assert_eq!(
            value("=PERCENTILE.INC(A1:A5,0.5)", &ctx),
            CalcValue::Number(20.0)
        );
        assert_eq!(
            value("=PERCENTILE.EXC(A1:A5,0.5)", &ctx),
            CalcValue::Number(20.0)
        );
        assert_eq!(
            value("=QUARTILE.INC(A1:A5,3)", &ctx),
            CalcValue::Number(40.0)
        );
        assert_eq!(
            value("=QUARTILE.EXC(A1:A5,1)", &ctx),
            CalcValue::Number(15.0)
        );
    }

    #[test]
    fn logic_and_information_functions() {
        assert_eq!(value("=IFNA(#N/A,42)", &empty()), CalcValue::Number(42.0));
        assert_eq!(
            value("=IFNA(1/0,42)", &empty()),
            CalcValue::Error(CellError::DivisionByZero)
        );
        assert_eq!(
            value("=IFS(FALSE,1,TRUE,2,1/0,3)", &empty()),
            CalcValue::Number(2.0)
        );
        assert_eq!(
            value("=SWITCH(\"b\",\"a\",1,\"b\",2,9)", &empty()),
            CalcValue::Number(2.0)
        );
        assert_eq!(
            value("=SWITCH(\"z\",\"a\",1,9)", &empty()),
            CalcValue::Number(9.0)
        );
        assert_eq!(
            value("=XOR(TRUE,FALSE,FALSE)", &empty()),
            CalcValue::Boolean(true)
        );
        assert_eq!(
            value("=XOR(TRUE,TRUE)", &empty()),
            CalcValue::Boolean(false)
        );
        assert_eq!(value("=ISNA(NA())", &empty()), CalcValue::Boolean(true));
        assert_eq!(value("=ISERR(NA())", &empty()), CalcValue::Boolean(false));
        assert_eq!(value("=ISERR(1/0)", &empty()), CalcValue::Boolean(true));
        assert_eq!(
            value("=ISLOGICAL(TRUE)", &empty()),
            CalcValue::Boolean(true)
        );
        assert_eq!(value("=ISNONTEXT(123)", &empty()), CalcValue::Boolean(true));
        assert_eq!(
            value("=ISNONTEXT(\"x\")", &empty()),
            CalcValue::Boolean(false)
        );
        assert_eq!(value("=TYPE(\"x\")", &empty()), CalcValue::Number(2.0));
        assert_eq!(value("=TYPE(TRUE)", &empty()), CalcValue::Number(4.0));
        assert_eq!(value("=TYPE(#N/A)", &empty()), CalcValue::Number(16.0));
        assert_eq!(value("=N(TRUE)", &empty()), CalcValue::Number(1.0));
        assert_eq!(value("=N(\"abc\")", &empty()), CalcValue::Number(0.0));
    }

    #[test]
    fn math_and_trig_functions() {
        assert_eq!(value("=SQRT(9)", &empty()), CalcValue::Number(3.0));
        assert_eq!(
            value("=SQRT(-1)", &empty()),
            CalcValue::Error(CellError::Number)
        );
        assert_approx(
            value("=SQRTPI(1)", &empty()),
            std::f64::consts::PI.sqrt(),
            1e-12,
        );
        assert_eq!(value("=POWER(2,10)", &empty()), CalcValue::Number(1024.0));
        assert_eq!(value("=SIGN(-5)", &empty()), CalcValue::Number(-1.0));
        assert_eq!(value("=TRUNC(-3.78,1)", &empty()), CalcValue::Number(-3.7));
        assert_eq!(value("=CEILING(2.5,1)", &empty()), CalcValue::Number(3.0));
        assert_eq!(
            value("=CEILING.MATH(-5.5,2,0)", &empty()),
            CalcValue::Number(-4.0)
        );
        assert_eq!(
            value("=CEILING.MATH(-5.5,2,1)", &empty()),
            CalcValue::Number(-6.0)
        );
        assert_eq!(value("=FLOOR(2.5,1)", &empty()), CalcValue::Number(2.0));
        assert_eq!(
            value("=FLOOR.MATH(-5.5,2,0)", &empty()),
            CalcValue::Number(-6.0)
        );
        assert_eq!(
            value("=FLOOR.MATH(-5.5,2,1)", &empty()),
            CalcValue::Number(-4.0)
        );
        assert_eq!(value("=MROUND(10,3)", &empty()), CalcValue::Number(9.0));
        assert_eq!(value("=EVEN(3)", &empty()), CalcValue::Number(4.0));
        assert_eq!(value("=ODD(2)", &empty()), CalcValue::Number(3.0));
        assert_eq!(value("=QUOTIENT(7,2)", &empty()), CalcValue::Number(3.0));
        assert_approx(value("=PI()", &empty()), std::f64::consts::PI, 1e-12);
        assert_approx(value("=LN(EXP(2))", &empty()), 2.0, 1e-12);
        assert_approx(value("=LOG10(1000)", &empty()), 3.0, 1e-12);
        assert_approx(value("=LOG(8,2)", &empty()), 3.0, 1e-12);
        assert_approx(value("=SIN(RADIANS(30))", &empty()), 0.5, 1e-12);
        assert_approx(value("=COS(RADIANS(60))", &empty()), 0.5, 1e-12);
        assert_approx(value("=TAN(RADIANS(45))", &empty()), 1.0, 1e-12);
        assert_approx(value("=DEGREES(ASIN(0.5))", &empty()), 30.0, 1e-12);
        assert_approx(value("=DEGREES(ACOS(0.5))", &empty()), 60.0, 1e-12);
        assert_approx(value("=DEGREES(ATAN(1))", &empty()), 45.0, 1e-12);
        assert_approx(value("=DEGREES(ATAN2(1,1))", &empty()), 45.0, 1e-12);
        assert_eq!(value("=FACT(5)", &empty()), CalcValue::Number(120.0));
        assert_eq!(value("=GCD(24,36,60)", &empty()), CalcValue::Number(12.0));
        assert_eq!(value("=LCM(4,6,15)", &empty()), CalcValue::Number(60.0));
        assert_eq!(value("=COMBIN(10,3)", &empty()), CalcValue::Number(120.0));
        assert_eq!(value("=PERMUT(5,3)", &empty()), CalcValue::Number(60.0));
    }

    #[test]
    fn text_functions_and_rept_budget() {
        let ctx = TestContext::default()
            .with("A1", CalcValue::Text("alpha".into()))
            .with("A2", CalcValue::Blank)
            .with("A3", CalcValue::Text("beta".into()));

        assert_eq!(
            value("=CONCATENATE(\"hi\",\" \",\"there\")", &ctx),
            CalcValue::Text("hi there".into())
        );
        assert_eq!(
            value("=TEXTJOIN(\", \",TRUE,A1:A3)", &ctx),
            CalcValue::Text("alpha, beta".into())
        );
        assert_eq!(
            value("=SUBSTITUTE(\"a-b-a\",\"a\",\"x\",2)", &ctx),
            CalcValue::Text("a-b-x".into())
        );
        assert_eq!(
            value("=REPLACE(\"abcdef\",2,3,\"XY\")", &ctx),
            CalcValue::Text("aXYef".into())
        );
        assert_eq!(
            value("=FIND(\"cd\",\"abcdef\")", &ctx),
            CalcValue::Number(3.0)
        );
        assert_eq!(
            value("=SEARCH(\"c?e\",\"ABCDEF\")", &ctx),
            CalcValue::Number(3.0)
        );
        assert_eq!(
            value("=EXACT(\"Abc\",\"abc\")", &ctx),
            CalcValue::Boolean(false)
        );
        assert_eq!(
            value("=REPT(\"ab\",3)", &ctx),
            CalcValue::Text("ababab".into())
        );
        assert_eq!(
            value("=PROPER(\"hello WORLD-test\")", &ctx),
            CalcValue::Text("Hello World-Test".into())
        );
        assert_eq!(value("=VALUE(\" 12.5% \")", &ctx), CalcValue::Number(0.125));
        assert_eq!(
            value("=NUMBERVALUE(\"1.234,56\",\",\",\".\")", &ctx),
            CalcValue::Number(1234.56)
        );
        assert_eq!(value("=T(123)", &ctx), CalcValue::Text(String::new()));
        assert_eq!(value("=T(\"ok\")", &ctx), CalcValue::Text("ok".into()));
        assert_eq!(value("=CHAR(65)", &ctx), CalcValue::Text("A".into()));
        assert_eq!(value("=CODE(\"A\")", &ctx), CalcValue::Number(65.0));

        // Oversized REPT must hit the text byte limit before allocating.
        let formula = parse("=REPT(\"x\",100000000)", &ParseLimits::default()).unwrap();
        let error = evaluate(
            &formula,
            &empty(),
            &EvaluationLimits {
                max_text_bytes: 1024,
                ..EvaluationLimits::default()
            },
        )
        .unwrap_err();
        assert!(matches!(
            error,
            EvaluationError::TextByteLimitExceeded { .. }
        ));
    }

    #[test]
    fn lookup_functions() {
        let ctx = TestContext::default()
            .with("A1", CalcValue::Number(10.0))
            .with("B1", CalcValue::Text("low".into()))
            .with("A2", CalcValue::Number(20.0))
            .with("B2", CalcValue::Text("mid".into()))
            .with("A3", CalcValue::Number(30.0))
            .with("B3", CalcValue::Text("high".into()));

        assert_eq!(
            value("=VLOOKUP(20,A1:B3,2,FALSE)", &ctx),
            CalcValue::Text("mid".into())
        );
        assert_eq!(
            value("=VLOOKUP(25,A1:B3,2,TRUE)", &ctx),
            CalcValue::Text("mid".into())
        );
        assert_eq!(
            value("=HLOOKUP(10,A1:B3,2,FALSE)", &ctx),
            CalcValue::Number(20.0)
        );
        assert_eq!(
            value("=XLOOKUP(99,A1:A3,B1:B3,\"none\")", &ctx),
            CalcValue::Text("none".into())
        );
        assert_eq!(
            value("=XLOOKUP(25,A1:A3,B1:B3,\"none\",-1)", &ctx),
            CalcValue::Text("mid".into())
        );
        assert_eq!(
            value("=XLOOKUP(25,A1:A3,B1:B3,\"none\",1)", &ctx),
            CalcValue::Text("high".into())
        );
        assert_eq!(
            value("=XLOOKUP(\"h*\",B1:B3,A1:A3,\"none\",2)", &ctx),
            CalcValue::Number(30.0)
        );
        assert_eq!(
            value("=LOOKUP(25,A1:A3,B1:B3)", &ctx),
            CalcValue::Text("mid".into())
        );
        assert_eq!(
            value("=CHOOSE(2,1/0,\"picked\",1/0)", &ctx),
            CalcValue::Text("picked".into())
        );
        assert_eq!(value("=ROWS(A1:B3)", &ctx), CalcValue::Number(3.0));
        assert_eq!(value("=COLUMNS(A1:B3)", &ctx), CalcValue::Number(2.0));
    }

    #[test]
    fn pure_date_functions() {
        let ctx = TestContext::default()
            .with(
                "A1",
                CalcValue::Date(Date::from_calendar_date(2026, Month::January, 1).unwrap()),
            )
            .with(
                "A2",
                CalcValue::Date(Date::from_calendar_date(2026, Month::January, 19).unwrap()),
            );

        assert_eq!(
            value("=DAYS(DATE(2026,1,10),DATE(2026,1,1))", &ctx),
            CalcValue::Number(9.0)
        );
        assert_eq!(
            value("=DATEDIF(DATE(2024,1,15),DATE(2026,3,20),\"Y\")", &ctx),
            CalcValue::Number(2.0)
        );
        assert_eq!(
            value("=DATEDIF(DATE(2024,1,15),DATE(2026,3,20),\"YM\")", &ctx),
            CalcValue::Number(2.0)
        );
        assert_eq!(
            value("=EDATE(DATE(2026,1,31),1)", &ctx),
            CalcValue::Date(Date::from_calendar_date(2026, Month::February, 28).unwrap())
        );
        assert_eq!(
            value("=EOMONTH(DATE(2024,2,5),0)", &ctx),
            CalcValue::Date(Date::from_calendar_date(2024, Month::February, 29).unwrap())
        );
        assert_eq!(
            value("=WEEKDAY(DATE(2026,1,5),2)", &ctx),
            CalcValue::Number(1.0)
        );
        assert_eq!(
            value("=ISOWEEKNUM(DATE(2026,1,1))", &ctx),
            CalcValue::Number(1.0)
        );
        assert_eq!(
            value("=WEEKNUM(DATE(2026,1,8),1)", &ctx),
            CalcValue::Number(2.0)
        );
        // Jan 1..Jan 10, 2026: Thu 1, Fri 2, Mon 5..Fri 9 = 7 weekdays minus Jan 1 holiday = 6.
        assert_eq!(
            value("=NETWORKDAYS(DATE(2026,1,1),DATE(2026,1,10),A1)", &ctx),
            CalcValue::Number(6.0)
        );
        // Starting Saturday Jan 3, 2026 + 5 workdays = Friday Jan 9, 2026.
        assert_eq!(
            value("=WORKDAY(DATE(2026,1,3),5)", &ctx),
            CalcValue::Date(Date::from_calendar_date(2026, Month::January, 9).unwrap())
        );
        assert_eq!(
            value("=WORKDAY(DATE(2026,1,3),10)", &ctx),
            CalcValue::Date(Date::from_calendar_date(2026, Month::January, 16).unwrap())
        );
        assert_eq!(
            value("=DATEVALUE(\"2026-07-04\")", &ctx),
            CalcValue::Date(Date::from_calendar_date(2026, Month::July, 4).unwrap())
        );
    }

    #[test]
    fn financial_functions() {
        let ctx = TestContext::default()
            .with("A1", CalcValue::Number(-100.0))
            .with("A2", CalcValue::Number(50.0))
            .with("A3", CalcValue::Number(60.0));

        assert_approx(
            value("=PMT(0.05/12,360,200000)", &ctx),
            -1_073.643_246,
            1e-5,
        );
        assert_approx(value("=PV(0.08/12,240,-500)", &ctx), 59_777.145_85, 1e-4);
        assert_approx(value("=FV(0.06/12,120,-100,-1000)", &ctx), 18_207.331, 1e-2);
        assert_approx(
            value("=NPV(0.1,-10000,3000,4200,6800)", &ctx),
            1_188.443_412,
            1e-4,
        );
        assert_approx(value("=IRR(A1:A3)", &ctx), 0.063_941_029_8, 1e-6);
        assert_approx(
            value("=NPER(0.05/12,-1000,100000)", &ctx),
            129.628_471_66,
            1e-6,
        );
        assert_approx(value("=RATE(48,-200,8000)", &ctx), 0.007_701_472, 1e-6);
        assert_eq!(
            value("=SLN(30000,7500,10)", &ctx),
            CalcValue::Number(2250.0)
        );
        assert_approx(value("=DB(1000000,100000,6,1,7)", &ctx), 186_083.33, 1e-2);
    }
}
