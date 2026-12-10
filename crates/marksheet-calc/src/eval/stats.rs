//! Pure deterministic statistical functions (`MEDIAN`, `LARGE`, `SMALL`,
//! `RANK*`, `VAR*`, `STDEV*`, `PERCENTILE*`, `QUARTILE*`).

use super::functions::{collect_numeric_args, error_value, scalar_number};
use super::{
    CalcValue, CellError, EvaluationContext, EvaluationError, Evaluator, FunctionCall,
    RuntimeValue, number_result, positive_index, strict_integer,
};

impl<C: EvaluationContext + ?Sized> Evaluator<'_, C> {
    pub(super) fn stats_function(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        match call.name.as_str() {
            "MEDIAN" => self.function_median(call),
            "LARGE" | "SMALL" => self.function_large_small(call),
            "RANK" | "RANK.EQ" | "RANK.AVG" => self.function_rank(call),
            "VAR" | "VAR.S" | "VARP" | "VAR.P" | "STDEV" | "STDEV.S" | "STDEVP" | "STDEV.P" => {
                self.function_variance_stdev(call)
            }
            "PERCENTILE" | "PERCENTILE.INC" | "PERCENTILE.EXC" => self.function_percentile(call),
            "QUARTILE" | "QUARTILE.INC" | "QUARTILE.EXC" => self.function_quartile(call),
            _ => unreachable!("stats dispatcher validates the function name"),
        }
    }

    fn function_median(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.is_empty() {
            return Ok(error_value(CellError::Value));
        }
        let mut numbers = match collect_numeric_args(self, &call.arguments)? {
            Ok(values) => values,
            Err(error) => return Ok(error_value(error)),
        };
        if numbers.is_empty() {
            return Ok(error_value(CellError::Number));
        }
        numbers.sort_by(f64::total_cmp);
        let mid = numbers.len() / 2;
        let result = if numbers.len() % 2 == 1 {
            numbers[mid]
        } else {
            f64::midpoint(numbers[mid - 1], numbers[mid])
        };
        Ok(RuntimeValue::Scalar(number_result(result)))
    }

    fn function_large_small(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 2 {
            return Ok(error_value(CellError::Value));
        }
        let mut numbers = match collect_numeric_args(self, &call.arguments[..1])? {
            Ok(values) => values,
            Err(error) => return Ok(error_value(error)),
        };
        let k_raw = self.scalar(&call.arguments[1])?;
        if let Some(error) = k_raw.as_error() {
            return Ok(error_value(error));
        }
        let k = match positive_index(&k_raw) {
            Ok(value) => value,
            Err(error) => return Ok(error_value(error)),
        };
        if k > numbers.len() {
            return Ok(error_value(CellError::Number));
        }
        numbers.sort_by(f64::total_cmp);
        let value = if call.name == "LARGE" {
            numbers[numbers.len() - k]
        } else {
            numbers[k - 1]
        };
        Ok(RuntimeValue::Scalar(number_result(value)))
    }

    fn function_rank(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 2 | 3) {
            return Ok(error_value(CellError::Value));
        }
        let target = match scalar_number(self, &call.arguments[0])? {
            Ok(value) => value,
            Err(error) => return Ok(error_value(error)),
        };
        let numbers = match collect_numeric_args(self, &call.arguments[1..2])? {
            Ok(values) => values,
            Err(error) => return Ok(error_value(error)),
        };
        let ascending = if call.arguments.len() == 3 {
            match scalar_number(self, &call.arguments[2])? {
                Ok(order) => order != 0.0,
                Err(error) => return Ok(error_value(error)),
            }
        } else {
            false
        };

        let mut before = 0usize;
        let mut ties = 0usize;
        for value in numbers {
            #[allow(clippy::float_cmp)]
            if value == target {
                ties = ties.saturating_add(1);
            } else if (ascending && value < target) || (!ascending && value > target) {
                before = before.saturating_add(1);
            }
        }
        if ties == 0 {
            return Ok(error_value(CellError::NotAvailable));
        }
        #[allow(clippy::cast_precision_loss)]
        let rank = if call.name == "RANK.AVG" {
            1.0 + before as f64 + (ties - 1) as f64 / 2.0
        } else {
            1.0 + before as f64
        };
        Ok(RuntimeValue::Scalar(number_result(rank)))
    }

    fn function_variance_stdev(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.is_empty() {
            return Ok(error_value(CellError::Value));
        }
        let numbers = match collect_numeric_args(self, &call.arguments)? {
            Ok(values) => values,
            Err(error) => return Ok(error_value(error)),
        };
        let is_population = matches!(call.name.as_str(), "VARP" | "VAR.P" | "STDEVP" | "STDEV.P");
        let is_stdev = matches!(
            call.name.as_str(),
            "STDEV" | "STDEV.S" | "STDEVP" | "STDEV.P"
        );
        let min_count = if is_population { 1 } else { 2 };
        if numbers.len() < min_count {
            return Ok(error_value(CellError::DivisionByZero));
        }
        #[allow(clippy::cast_precision_loss)]
        let n = numbers.len() as f64;
        let mut sum = 0.0_f64;
        for &x in &numbers {
            sum += x;
            if !sum.is_finite() {
                return Ok(error_value(CellError::Number));
            }
        }
        let mean = sum / n;
        let mut sq_diff = 0.0_f64;
        for &x in &numbers {
            let delta = x - mean;
            sq_diff += delta * delta;
            if !sq_diff.is_finite() {
                return Ok(error_value(CellError::Number));
            }
        }
        let denom = if is_population { n } else { n - 1.0 };
        let variance = sq_diff / denom;
        let value = if is_stdev { variance.sqrt() } else { variance };
        Ok(RuntimeValue::Scalar(number_result(value)))
    }

    fn function_percentile(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 2 {
            return Ok(error_value(CellError::Value));
        }
        let mut numbers = match collect_numeric_args(self, &call.arguments[..1])? {
            Ok(values) => values,
            Err(error) => return Ok(error_value(error)),
        };
        let k = match scalar_number(self, &call.arguments[1])? {
            Ok(value) => value,
            Err(error) => return Ok(error_value(error)),
        };
        let exclusive = call.name == "PERCENTILE.EXC";
        Ok(RuntimeValue::Scalar(compute_percentile(
            &mut numbers,
            k,
            exclusive,
        )))
    }

    fn function_quartile(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 2 {
            return Ok(error_value(CellError::Value));
        }
        let mut numbers = match collect_numeric_args(self, &call.arguments[..1])? {
            Ok(values) => values,
            Err(error) => return Ok(error_value(error)),
        };
        let quart_raw = self.scalar(&call.arguments[1])?;
        if let Some(error) = quart_raw.as_error() {
            return Ok(error_value(error));
        }
        let quart = match strict_integer(&quart_raw) {
            Ok(value) => value,
            Err(error) => return Ok(error_value(error)),
        };
        let exclusive = call.name == "QUARTILE.EXC";
        let valid_range = if exclusive { 1..=3 } else { 0..=4 };
        if !valid_range.contains(&quart) {
            return Ok(error_value(CellError::Number));
        }
        Ok(RuntimeValue::Scalar(compute_percentile(
            &mut numbers,
            f64::from(quart) / 4.0,
            exclusive,
        )))
    }
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn compute_percentile(numbers: &mut [f64], k: f64, exclusive: bool) -> CalcValue {
    if numbers.is_empty() {
        return CalcValue::Error(CellError::Number);
    }
    numbers.sort_by(f64::total_cmp);
    let n = numbers.len();
    let position = if exclusive {
        if k <= 0.0 || k >= 1.0 {
            return CalcValue::Error(CellError::Number);
        }
        let scaled = k * (n + 1) as f64;
        if scaled < 1.0 || scaled > n as f64 {
            return CalcValue::Error(CellError::Number);
        }
        scaled - 1.0
    } else {
        if !(0.0..=1.0).contains(&k) {
            return CalcValue::Error(CellError::Number);
        }
        k * (n - 1) as f64
    };
    let lower = position.floor() as usize;
    let upper = (lower + 1).min(n - 1);
    let fraction = position - lower as f64;
    number_result(numbers[lower] + fraction * (numbers[upper] - numbers[lower]))
}
