//! Criteria matching and conditional aggregation (`COUNTIF`, `SUMIF`,
//! `AVERAGEIF`, `COUNTIFS`, `SUMIFS`, `AVERAGEIFS`).

use std::cmp::Ordering;

use time::{Date, Month};

use super::functions::{count_result, error_value};
use super::{
    CalcValue, CellError, EvaluationContext, EvaluationError, Evaluator, FunctionCall,
    RuntimeValue, equal_values, finite_or_error, number_result,
};

#[derive(Clone, Copy, Eq, PartialEq)]
enum CompareOp {
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

enum Criteria {
    Blank,
    EmptyTextOrBlank,
    NonBlank,
    Exact(CalcValue),
    Compare {
        op: CompareOp,
        operand: CriteriaOperand,
    },
    PlainText {
        raw: String,
        numeric: Option<f64>,
        boolean: Option<bool>,
        date: Option<Date>,
    },
}

enum CriteriaOperand {
    Number(f64),
    Boolean(bool),
    Date(Date),
    Text(String),
}

#[derive(Clone, Copy)]
enum WildToken {
    Star,
    Any,
    Literal(char),
}

struct OwnedCellView {
    rows: usize,
    columns: usize,
    values: Vec<CalcValue>,
}

impl OwnedCellView {
    fn from_runtime(value: RuntimeValue) -> Self {
        match value {
            RuntimeValue::Scalar(scalar) => Self {
                rows: 1,
                columns: 1,
                values: vec![finite_or_error(scalar)],
            },
            RuntimeValue::Range(range) => Self {
                rows: range.rows(),
                columns: range.columns(),
                values: range.values().to_vec(),
            },
        }
    }

    fn dimensions(&self) -> (usize, usize) {
        (self.rows, self.columns)
    }
}

impl<C: EvaluationContext + ?Sized> Evaluator<'_, C> {
    pub(super) fn conditional_aggregate(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        match call.name.as_str() {
            "COUNTIF" => self.function_countif(call),
            "SUMIF" => self.function_sum_or_average_if(call, false),
            "AVERAGEIF" => self.function_sum_or_average_if(call, true),
            "COUNTIFS" => self.function_countifs(call),
            "SUMIFS" => self.function_sum_or_average_ifs(call, false),
            "AVERAGEIFS" => self.function_sum_or_average_ifs(call, true),
            _ => unreachable!("conditional aggregate dispatcher validates the function name"),
        }
    }

    fn function_countif(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 2 {
            return Ok(error_value(CellError::Value));
        }
        let range = OwnedCellView::from_runtime(self.evaluated_argument(&call.arguments[0])?);
        let criteria_value = self.scalar(&call.arguments[1])?;
        let criteria = Criteria::parse(&criteria_value);

        let mut count = 0usize;
        for cell in &range.values {
            self.range_cell()?;
            if self.matches_criteria(cell, &criteria)? {
                count = count.saturating_add(1);
            }
        }
        Ok(RuntimeValue::Scalar(count_result(count)))
    }

    fn function_sum_or_average_if(
        &mut self,
        call: &FunctionCall,
        average: bool,
    ) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 2 | 3) {
            return Ok(error_value(CellError::Value));
        }
        let range = OwnedCellView::from_runtime(self.evaluated_argument(&call.arguments[0])?);
        let criteria_value = self.scalar(&call.arguments[1])?;
        let criteria = Criteria::parse(&criteria_value);
        let sum_range = if call.arguments.len() == 3 {
            let values = OwnedCellView::from_runtime(self.evaluated_argument(&call.arguments[2])?);
            if values.dimensions() != range.dimensions() {
                return Ok(error_value(CellError::Value));
            }
            Some(values)
        } else {
            None
        };

        let target_slice = sum_range
            .as_ref()
            .map_or_else(|| range.values.as_slice(), |r| r.values.as_slice());

        let mut sum = 0.0_f64;
        let mut count = 0usize;
        for (index, cell) in range.values.iter().enumerate() {
            self.range_cell()?;
            if self.matches_criteria(cell, &criteria)? {
                if sum_range.is_some() {
                    self.range_cell()?;
                }
                match &target_slice[index] {
                    CalcValue::Number(value) if value.is_finite() => {
                        sum += *value;
                        if !sum.is_finite() {
                            return Ok(error_value(CellError::Number));
                        }
                        count = count.saturating_add(1);
                    }
                    CalcValue::Number(_) => return Ok(error_value(CellError::Number)),
                    CalcValue::Error(error) => return Ok(error_value(*error)),
                    _ => {}
                }
            }
        }
        Ok(RuntimeValue::Scalar(finalize_sum_or_average(
            sum, count, average,
        )))
    }

    fn function_countifs(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() < 2 || call.arguments.len() % 2 != 0 {
            return Ok(error_value(CellError::Value));
        }
        let mut pairs = Vec::with_capacity(call.arguments.len() / 2);
        let mut expected_dims = None;
        for chunk in call.arguments.chunks_exact(2) {
            let range = OwnedCellView::from_runtime(self.evaluated_argument(&chunk[0])?);
            let criteria_value = self.scalar(&chunk[1])?;
            match expected_dims {
                None => expected_dims = Some(range.dimensions()),
                Some(dims) if dims != range.dimensions() => {
                    return Ok(error_value(CellError::Value));
                }
                Some(_) => {}
            }
            pairs.push((range, Criteria::parse(&criteria_value)));
        }
        let len = pairs[0].0.values.len();
        let mut count = 0usize;
        for index in 0..len {
            let mut matched = true;
            for (range, criteria) in &pairs {
                self.range_cell()?;
                if !self.matches_criteria(&range.values[index], criteria)? {
                    matched = false;
                    break;
                }
            }
            if matched {
                count = count.saturating_add(1);
            }
        }
        Ok(RuntimeValue::Scalar(count_result(count)))
    }

    fn function_sum_or_average_ifs(
        &mut self,
        call: &FunctionCall,
        average: bool,
    ) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() < 3 || call.arguments.len() % 2 != 1 {
            return Ok(error_value(CellError::Value));
        }
        let target = OwnedCellView::from_runtime(self.evaluated_argument(&call.arguments[0])?);
        let expected_dims = target.dimensions();
        let mut pairs = Vec::with_capacity((call.arguments.len() - 1) / 2);
        for chunk in call.arguments[1..].chunks_exact(2) {
            let range = OwnedCellView::from_runtime(self.evaluated_argument(&chunk[0])?);
            let criteria_value = self.scalar(&chunk[1])?;
            if range.dimensions() != expected_dims {
                return Ok(error_value(CellError::Value));
            }
            pairs.push((range, Criteria::parse(&criteria_value)));
        }

        let mut sum = 0.0_f64;
        let mut count = 0usize;
        for (index, target_cell) in target.values.iter().enumerate() {
            let mut matched = true;
            for (range, criteria) in &pairs {
                self.range_cell()?;
                if !self.matches_criteria(&range.values[index], criteria)? {
                    matched = false;
                    break;
                }
            }
            if matched {
                self.range_cell()?;
                match target_cell {
                    CalcValue::Number(value) if value.is_finite() => {
                        sum += *value;
                        if !sum.is_finite() {
                            return Ok(error_value(CellError::Number));
                        }
                        count = count.saturating_add(1);
                    }
                    CalcValue::Number(_) => return Ok(error_value(CellError::Number)),
                    CalcValue::Error(error) => return Ok(error_value(*error)),
                    _ => {}
                }
            }
        }
        Ok(RuntimeValue::Scalar(finalize_sum_or_average(
            sum, count, average,
        )))
    }

    fn matches_criteria(
        &mut self,
        cell: &CalcValue,
        criteria: &Criteria,
    ) -> Result<bool, EvaluationError> {
        match criteria {
            Criteria::Blank => Ok(matches!(cell, CalcValue::Blank)),
            Criteria::EmptyTextOrBlank => Ok(matches!(cell, CalcValue::Blank)
                || matches!(cell, CalcValue::Text(text) if text.is_empty())),
            Criteria::NonBlank => Ok(!matches!(cell, CalcValue::Blank)),
            Criteria::Exact(expected) => Ok(equal_values(cell, expected)),
            Criteria::PlainText {
                raw,
                numeric,
                boolean,
                date,
            } => match cell {
                CalcValue::Number(value) =>
                {
                    #[allow(clippy::float_cmp)]
                    Ok(numeric.is_some_and(|expected| *value == expected))
                }
                CalcValue::Boolean(value) => Ok(boolean.is_some_and(|expected| *value == expected)),
                CalcValue::Date(value) => Ok(date.is_some_and(|expected| *value == expected)),
                CalcValue::Text(text) => self.wildcard_matches_ci(raw, text),
                _ => Ok(false),
            },
            Criteria::Compare { op, operand } => self.matches_compare(cell, *op, operand),
        }
    }

    fn matches_compare(
        &mut self,
        cell: &CalcValue,
        op: CompareOp,
        operand: &CriteriaOperand,
    ) -> Result<bool, EvaluationError> {
        match operand {
            CriteriaOperand::Number(expected) => match cell {
                CalcValue::Number(value) if value.is_finite() => {
                    Ok(compare_ordering(value.partial_cmp(expected), op))
                }
                _ => Ok(op == CompareOp::NotEqual),
            },
            CriteriaOperand::Boolean(expected) => match cell {
                CalcValue::Boolean(value) => Ok(compare_ordering(Some(value.cmp(expected)), op)),
                _ => Ok(op == CompareOp::NotEqual),
            },
            CriteriaOperand::Date(expected) => match cell {
                CalcValue::Date(value) => Ok(compare_ordering(Some(value.cmp(expected)), op)),
                _ => Ok(op == CompareOp::NotEqual),
            },
            CriteriaOperand::Text(expected) => match cell {
                CalcValue::Text(text) => match op {
                    CompareOp::Equal => self.wildcard_matches_ci(expected, text),
                    CompareOp::NotEqual => Ok(!self.wildcard_matches_ci(expected, text)?),
                    _ => Ok(compare_ordering(
                        Some(cmp_ascii_case_insensitive(text, expected)),
                        op,
                    )),
                },
                _ => Ok(op == CompareOp::NotEqual),
            },
        }
    }

    /// Bounded ASCII case-insensitive wildcard match (`*`, `?`, `~*`, `~?`, `~~`).
    /// Uses a two-pointer algorithm without recursive backtracking so adversarial
    /// patterns cannot cause exponential time, while charging `self.step()`.
    pub(super) fn wildcard_matches_ci(
        &mut self,
        pattern: &str,
        text: &str,
    ) -> Result<bool, EvaluationError> {
        let tokens = parse_wildcard_tokens(pattern);
        let chars: Vec<char> = text.chars().collect();
        self.wildcard_match_tokens(&tokens, &chars)
    }

    /// Bounded ASCII case-insensitive wildcard substring search returning the
    /// 1-based Unicode scalar index of the first match at or after `start_index`
    /// (0-based char offset).
    pub(super) fn wildcard_search_ci(
        &mut self,
        pattern: &str,
        text: &str,
        start_index: usize,
    ) -> Result<Option<usize>, EvaluationError> {
        let tokens = parse_wildcard_tokens(pattern);
        let chars: Vec<char> = text.chars().collect();
        if start_index > chars.len() {
            return Ok(None);
        }
        if tokens.is_empty() {
            return Ok(Some(start_index + 1));
        }
        // Match pattern as a prefix at each candidate start position (allowing
        // arbitrary trailing characters in `text`).
        let mut anchored = tokens;
        anchored.push(WildToken::Star);
        for candidate in start_index..=chars.len() {
            self.step()?;
            if self.wildcard_match_tokens(&anchored, &chars[candidate..])? {
                return Ok(Some(candidate + 1));
            }
        }
        Ok(None)
    }

    fn wildcard_match_tokens(
        &mut self,
        tokens: &[WildToken],
        chars: &[char],
    ) -> Result<bool, EvaluationError> {
        let mut pat_idx = 0usize;
        let mut text_idx = 0usize;
        let mut backtrack_pat: Option<usize> = None;
        let mut backtrack_text = 0usize;

        while text_idx < chars.len() {
            self.step()?;
            match tokens.get(pat_idx) {
                Some(WildToken::Literal(expected))
                    if chars[text_idx].eq_ignore_ascii_case(expected) =>
                {
                    pat_idx += 1;
                    text_idx += 1;
                }
                Some(WildToken::Any) => {
                    pat_idx += 1;
                    text_idx += 1;
                }
                Some(WildToken::Star) => {
                    backtrack_pat = Some(pat_idx);
                    backtrack_text = text_idx;
                    pat_idx += 1;
                }
                _ => {
                    if let Some(saved_pat) = backtrack_pat {
                        backtrack_text += 1;
                        text_idx = backtrack_text;
                        pat_idx = saved_pat + 1;
                    } else {
                        return Ok(false);
                    }
                }
            }
        }
        while matches!(tokens.get(pat_idx), Some(WildToken::Star)) {
            pat_idx += 1;
        }
        Ok(pat_idx == tokens.len())
    }
}

impl Criteria {
    fn parse(value: &CalcValue) -> Self {
        match value {
            CalcValue::Blank => Self::Blank,
            CalcValue::Text(raw) => parse_text_criteria(raw),
            other => Self::Exact(finite_or_error(other.clone())),
        }
    }
}

fn parse_text_criteria(raw: &str) -> Criteria {
    if raw.is_empty() {
        return Criteria::EmptyTextOrBlank;
    }
    if raw == "=" {
        return Criteria::Blank;
    }
    if raw == "<>" {
        return Criteria::NonBlank;
    }
    let prefixes = [
        (">=", CompareOp::GreaterEqual),
        ("<=", CompareOp::LessEqual),
        ("<>", CompareOp::NotEqual),
        (">", CompareOp::Greater),
        ("<", CompareOp::Less),
        ("=", CompareOp::Equal),
    ];
    for (prefix, op) in prefixes {
        if let Some(rhs) = raw.strip_prefix(prefix) {
            let operand = parse_criteria_operand(rhs);
            return Criteria::Compare { op, operand };
        }
    }
    Criteria::PlainText {
        raw: raw.to_owned(),
        numeric: parse_finite_number(raw),
        boolean: parse_boolean(raw),
        date: parse_iso_date(raw),
    }
}

fn parse_criteria_operand(rhs: &str) -> CriteriaOperand {
    if let Some(number) = parse_finite_number(rhs) {
        return CriteriaOperand::Number(number);
    }
    if let Some(boolean) = parse_boolean(rhs) {
        return CriteriaOperand::Boolean(boolean);
    }
    if let Some(date) = parse_iso_date(rhs) {
        return CriteriaOperand::Date(date);
    }
    CriteriaOperand::Text(rhs.to_owned())
}

pub(super) fn parse_finite_number(text: &str) -> Option<f64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Reject non-numeric literals accepted by Rust's f64::parse ("inf", "NaN").
    let first = trimmed.as_bytes()[0];
    if !(first.is_ascii_digit() || matches!(first, b'+' | b'-' | b'.')) {
        return None;
    }
    let value = trimmed.parse::<f64>().ok()?;
    value.is_finite().then_some(value)
}

fn parse_boolean(text: &str) -> Option<bool> {
    if text.eq_ignore_ascii_case("TRUE") {
        Some(true)
    } else if text.eq_ignore_ascii_case("FALSE") {
        Some(false)
    } else {
        None
    }
}

pub(super) fn parse_iso_date(text: &str) -> Option<Date> {
    let trimmed = text.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    if !bytes[..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let year: i32 = trimmed[..4].parse().ok()?;
    if !(1..=9999).contains(&year) {
        return None;
    }
    let month: u8 = trimmed[5..7].parse().ok()?;
    let day: u8 = trimmed[8..10].parse().ok()?;
    let month = Month::try_from(month).ok()?;
    Date::from_calendar_date(year, month, day).ok()
}

fn parse_wildcard_tokens(pattern: &str) -> Vec<WildToken> {
    let mut tokens = Vec::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(character) = chars.next() {
        match character {
            '*' => {
                if !matches!(tokens.last(), Some(WildToken::Star)) {
                    tokens.push(WildToken::Star);
                }
            }
            '?' => tokens.push(WildToken::Any),
            '~' => {
                if let Some(escaped) = chars.next() {
                    tokens.push(WildToken::Literal(escaped));
                } else {
                    tokens.push(WildToken::Literal('~'));
                }
            }
            other => tokens.push(WildToken::Literal(other)),
        }
    }
    tokens
}

fn compare_ordering(ordering: Option<Ordering>, op: CompareOp) -> bool {
    let Some(ordering) = ordering else {
        return false;
    };
    match op {
        CompareOp::Equal => ordering == Ordering::Equal,
        CompareOp::NotEqual => ordering != Ordering::Equal,
        CompareOp::Less => ordering == Ordering::Less,
        CompareOp::LessEqual => ordering != Ordering::Greater,
        CompareOp::Greater => ordering == Ordering::Greater,
        CompareOp::GreaterEqual => ordering != Ordering::Less,
    }
}

fn cmp_ascii_case_insensitive(left: &str, right: &str) -> Ordering {
    left.chars()
        .map(|c| c.to_ascii_lowercase())
        .cmp(right.chars().map(|c| c.to_ascii_lowercase()))
}

#[allow(clippy::cast_precision_loss)]
fn finalize_sum_or_average(sum: f64, count: usize, average: bool) -> CalcValue {
    if !average {
        return number_result(sum);
    }
    if count == 0 {
        CalcValue::Error(CellError::DivisionByZero)
    } else {
        number_result(sum / count as f64)
    }
}
