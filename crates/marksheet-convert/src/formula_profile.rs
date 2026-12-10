//! Capability checks for the `portable-a1@1` evaluator profile.
//!
//! The formula parser intentionally accepts unknown function names and any
//! argument count. Conversion needs a stricter boundary: a formula is only
//! preserved when the portable evaluator can execute both its function names
//! and their arities. Keeping that policy here prevents CSV and OOXML paths
//! from drifting apart.

use std::fmt;

use marksheet_calc::formula::{Expr, ExprKind};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum FormulaProfileError {
    UnsupportedFunction {
        name: String,
    },
    InvalidArity {
        name: String,
        actual: usize,
        expected: &'static str,
    },
}

impl FormulaProfileError {
    pub(crate) const fn is_invalid_arity(&self) -> bool {
        matches!(self, Self::InvalidArity { .. })
    }
}

impl fmt::Display for FormulaProfileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedFunction { name } => write!(
                formatter,
                "function {name} is outside the portable-a1@1 evaluation profile"
            ),
            Self::InvalidArity {
                name,
                actual,
                expected,
            } => write!(
                formatter,
                "function {name} has {actual} arguments; portable-a1@1 requires {expected}"
            ),
        }
    }
}

#[derive(Clone, Copy)]
enum Arity {
    Exact(usize),
    OneOf(&'static [usize]),
    AtLeast(usize),
    EvenAtLeast(usize),
    OddAtLeast(usize),
}

impl Arity {
    fn accepts(self, actual: usize) -> bool {
        match self {
            Self::Exact(expected) => actual == expected,
            Self::OneOf(expected) => expected.contains(&actual),
            Self::AtLeast(minimum) => actual >= minimum,
            Self::EvenAtLeast(minimum) => actual >= minimum && actual % 2 == 0,
            Self::OddAtLeast(minimum) => actual >= minimum && actual % 2 == 1,
        }
    }

    const fn description(self) -> &'static str {
        match self {
            Self::Exact(0) => "0 arguments",
            Self::Exact(1) => "exactly 1 argument",
            Self::Exact(2) => "exactly 2 arguments",
            Self::Exact(3) => "exactly 3 arguments",
            Self::Exact(4) => "exactly 4 arguments",
            Self::Exact(_) => "the evaluator-defined exact argument count",
            Self::OneOf(&[1, 2]) => "1 or 2 arguments",
            Self::OneOf(&[1, 2, 3]) => "1 to 3 arguments",
            Self::OneOf(&[2, 3]) => "2 or 3 arguments",
            Self::OneOf(&[3, 4]) => "3 or 4 arguments",
            Self::OneOf(&[4, 5]) => "4 or 5 arguments",
            Self::OneOf(&[3, 4, 5]) => "3 to 5 arguments",
            Self::OneOf(&[3, 4, 5, 6]) => "3 to 6 arguments",
            Self::OneOf(_) => "an evaluator-defined argument count",
            Self::AtLeast(1) => "at least 1 argument",
            Self::AtLeast(2) => "at least 2 arguments",
            Self::AtLeast(3) => "at least 3 arguments",
            Self::AtLeast(_) => "the evaluator-defined minimum argument count",
            Self::EvenAtLeast(_) => "an even number of arguments (at least 2)",
            Self::OddAtLeast(_) => "a target range plus one or more range/criteria pairs",
        }
    }
}

/// Validates every call in an expression against the portable evaluator.
pub(crate) fn validate_formula_expression(expression: &Expr) -> Result<(), FormulaProfileError> {
    match &expression.kind {
        ExprKind::Literal { .. } | ExprKind::Reference { .. } => Ok(()),
        ExprKind::Unary { operand, .. } => validate_formula_expression(operand),
        ExprKind::Binary { left, right, .. } => {
            validate_formula_expression(left)?;
            validate_formula_expression(right)
        }
        ExprKind::Call { call } => {
            let arity = function_arity(&call.name).ok_or_else(|| {
                FormulaProfileError::UnsupportedFunction {
                    name: call.name.clone(),
                }
            })?;
            if !arity.accepts(call.arguments.len()) {
                return Err(FormulaProfileError::InvalidArity {
                    name: call.name.clone(),
                    actual: call.arguments.len(),
                    expected: arity.description(),
                });
            }
            for argument in &call.arguments {
                validate_formula_expression(argument)?;
            }
            Ok(())
        }
    }
}

fn function_arity(name: &str) -> Option<Arity> {
    Some(match name {
        "PI" | "NA" => Arity::Exact(0),
        "COUNTBLANK" | "NOT" | "ABS" | "INT" | "SQRT" | "SQRTPI" | "SIGN" | "EVEN" | "ODD"
        | "EXP" | "LN" | "LOG10" | "SIN" | "COS" | "TAN" | "ASIN" | "ACOS" | "ATAN" | "DEGREES"
        | "RADIANS" | "FACT" | "LEN" | "LOWER" | "UPPER" | "PROPER" | "TRIM" | "CLEAN"
        | "VALUE" | "T" | "CHAR" | "CODE" | "ROWS" | "COLUMNS" | "YEAR" | "MONTH" | "DAY"
        | "ISOWEEKNUM" | "DATEVALUE" | "ISBLANK" | "ISNUMBER" | "ISTEXT" | "ISERROR" | "ISNA"
        | "ISERR" | "ISLOGICAL" | "ISNONTEXT" | "TYPE" | "N" => Arity::Exact(1),
        "COUNTIF" | "LARGE" | "SMALL" | "PERCENTILE" | "PERCENTILE.INC" | "PERCENTILE.EXC"
        | "QUARTILE" | "QUARTILE.INC" | "QUARTILE.EXC" | "IFERROR" | "IFNA" | "MOD" | "POWER"
        | "ROUND" | "ROUNDUP" | "ROUNDDOWN" | "CEILING" | "FLOOR" | "MROUND" | "QUOTIENT"
        | "ATAN2" | "COMBIN" | "PERMUT" | "EXACT" | "REPT" | "DAYS" | "EDATE" | "EOMONTH" => {
            Arity::Exact(2)
        }
        "IF" | "MID" | "DATE" | "DATEDIF" | "SLN" => Arity::Exact(3),
        "REPLACE" => Arity::Exact(4),
        "TRUNC" | "LOG" | "LEFT" | "RIGHT" | "WEEKDAY" | "WEEKNUM" | "IRR" => Arity::OneOf(&[1, 2]),
        "CEILING.MATH" | "FLOOR.MATH" | "NUMBERVALUE" => Arity::OneOf(&[1, 2, 3]),
        "SUMIF" | "AVERAGEIF" | "RANK" | "RANK.EQ" | "RANK.AVG" | "FIND" | "SEARCH" | "INDEX"
        | "MATCH" | "LOOKUP" | "NETWORKDAYS" | "WORKDAY" => Arity::OneOf(&[2, 3]),
        "SUBSTITUTE" | "VLOOKUP" | "HLOOKUP" => Arity::OneOf(&[3, 4]),
        "DB" => Arity::OneOf(&[4, 5]),
        "PMT" | "PV" | "FV" | "NPER" => Arity::OneOf(&[3, 4, 5]),
        "XLOOKUP" | "RATE" => Arity::OneOf(&[3, 4, 5, 6]),
        "SUM" | "AVERAGE" | "MIN" | "MAX" | "COUNT" | "COUNTA" | "PRODUCT" | "SUMPRODUCT"
        | "MEDIAN" | "VAR" | "VAR.S" | "VARP" | "VAR.P" | "STDEV" | "STDEV.S" | "STDEVP"
        | "STDEV.P" | "AND" | "OR" | "XOR" | "GCD" | "LCM" | "CONCAT" | "CONCATENATE" => {
            Arity::AtLeast(1)
        }
        "CHOOSE" | "NPV" => Arity::AtLeast(2),
        "SWITCH" | "TEXTJOIN" => Arity::AtLeast(3),
        "COUNTIFS" | "IFS" => Arity::EvenAtLeast(2),
        "SUMIFS" | "AVERAGEIFS" => Arity::OddAtLeast(3),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use marksheet_calc::formula::{ParseLimits, parse};

    use super::{FormulaProfileError, validate_formula_expression};

    fn validate(source: &str) -> Result<(), FormulaProfileError> {
        let formula = parse(source, &ParseLimits::default()).expect("test formula parses");
        validate_formula_expression(&formula.expression)
    }

    #[test]
    fn rejects_known_function_with_wrong_arity() {
        let error = validate("=IF(TRUE,1)").unwrap_err();
        assert!(matches!(
            error,
            FormulaProfileError::InvalidArity {
                ref name,
                actual: 2,
                ..
            } if name == "IF"
        ));
        assert!(matches!(
            validate("=IFS(TRUE,1,FALSE)"),
            Err(FormulaProfileError::InvalidArity { .. })
        ));
        assert!(matches!(
            validate("=SUMIFS(A1:A2,B1:B2)"),
            Err(FormulaProfileError::InvalidArity { .. })
        ));
        assert!(matches!(
            validate("=PI(1)"),
            Err(FormulaProfileError::InvalidArity { .. })
        ));
    }

    #[test]
    fn accepts_optional_and_variable_arities() {
        for source in [
            "=PI()",
            "=NA()",
            "=LEFT(\"abc\")",
            "=LEFT(\"abc\",2)",
            "=INDEX(A1:A2,1)",
            "=INDEX(A1:B2,1,2)",
            "=SUM(1)",
            "=SUM(1,2,3)",
            "=CONCAT(\"a\")",
            "=CONCAT(\"a\",\"b\")",
            "=XLOOKUP(A1,A1:A2,B1:B2)",
            "=XLOOKUP(A1,A1:A2,B1:B2,\"missing\",0,1)",
            "=STDEV.S(A1:A5)",
            "=SUMIFS(C1:C5,A1:A5,\">0\",B1:B5,\"us\")",
            "=IFS(A1>10,\"high\",TRUE,\"low\")",
            "=PMT(0.05/12,360,200000)",
        ] {
            validate(source).unwrap_or_else(|error| panic!("{source}: {error}"));
        }
    }

    #[test]
    fn rejects_empty_variable_arity_and_unknown_calls_recursively() {
        assert!(matches!(
            validate("=SUM()"),
            Err(FormulaProfileError::InvalidArity { .. })
        ));
        assert!(matches!(
            validate("=IF(TRUE,OFFSET(A1,1,1),0)"),
            Err(FormulaProfileError::UnsupportedFunction { .. })
        ));
        assert!(matches!(
            validate("=TODAY()"),
            Err(FormulaProfileError::UnsupportedFunction { .. })
        ));
    }
}
