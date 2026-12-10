//! Core aggregation, logic, and inspection functions plus shared helpers used
//! across the domain-specific function modules.

use super::{
    CalcValue, CellError, EvaluationContext, EvaluationError, Evaluator, FunctionCall,
    RuntimeValue, equal_values, finite_or_error, logical_coercion, number_result, numeric_coercion,
};
use crate::formula::Expr;

impl<C: EvaluationContext + ?Sized> Evaluator<'_, C> {
    pub(super) fn aggregate(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        match call.name.as_str() {
            "COUNTBLANK" => return self.function_countblank(call),
            "SUMPRODUCT" => return self.function_sumproduct(call),
            _ => {}
        }
        if call.arguments.is_empty() {
            return Ok(error_value(CellError::Value));
        }

        let mut numbers = Vec::new();
        let mut counta = 0usize;
        for argument in &call.arguments {
            let value = self.evaluated_argument(argument)?;
            match value {
                RuntimeValue::Scalar(value) => {
                    let value = finite_or_error(value);
                    if let Some(error) = collect_aggregate_value(
                        call.name.as_str(),
                        &value,
                        &mut numbers,
                        &mut counta,
                    ) {
                        return Ok(error_value(error));
                    }
                }
                RuntimeValue::Range(range) => {
                    for value in range.values() {
                        self.range_cell()?;
                        if let Some(error) = collect_aggregate_value(
                            call.name.as_str(),
                            value,
                            &mut numbers,
                            &mut counta,
                        ) {
                            return Ok(error_value(error));
                        }
                    }
                }
            }
        }

        let value = match call.name.as_str() {
            "COUNTA" => count_result(counta),
            "COUNT" => count_result(numbers.len()),
            "SUM" => sum_numbers(&numbers),
            "PRODUCT" => product_numbers(&numbers),
            "AVERAGE" if numbers.is_empty() => CalcValue::Error(CellError::DivisionByZero),
            "AVERAGE" => match sum_numbers(&numbers) {
                #[allow(clippy::cast_precision_loss)]
                CalcValue::Number(sum) => number_result(sum / numbers.len() as f64),
                error => error,
            },
            "MIN" | "MAX" if numbers.is_empty() => CalcValue::Error(CellError::Value),
            "MIN" => CalcValue::Number(
                numbers
                    .iter()
                    .copied()
                    .reduce(f64::min)
                    .expect("non-empty numbers"),
            ),
            "MAX" => CalcValue::Number(
                numbers
                    .iter()
                    .copied()
                    .reduce(f64::max)
                    .expect("non-empty numbers"),
            ),
            _ => unreachable!("aggregate dispatcher validates the function name"),
        };
        Ok(RuntimeValue::Scalar(value))
    }

    fn function_countblank(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 1 {
            return Ok(error_value(CellError::Value));
        }
        let mut blanks = 0usize;
        match self.evaluated_argument(&call.arguments[0])? {
            RuntimeValue::Scalar(CalcValue::Blank) => blanks = 1,
            RuntimeValue::Scalar(_) => {}
            RuntimeValue::Range(range) => {
                for value in range.values() {
                    self.range_cell()?;
                    if matches!(value, CalcValue::Blank) {
                        blanks = blanks.saturating_add(1);
                    }
                }
            }
        }
        Ok(RuntimeValue::Scalar(count_result(blanks)))
    }

    fn function_sumproduct(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.is_empty() {
            return Ok(error_value(CellError::Value));
        }
        let mut arrays: Vec<(usize, usize, Vec<CalcValue>)> =
            Vec::with_capacity(call.arguments.len());
        let mut expected_dims = None;
        for argument in &call.arguments {
            let (rows, cols, values) = match self.evaluated_argument(argument)? {
                RuntimeValue::Scalar(scalar) => (1, 1, vec![finite_or_error(scalar)]),
                RuntimeValue::Range(range) => {
                    (range.rows(), range.columns(), range.values().to_vec())
                }
            };
            match expected_dims {
                None => expected_dims = Some((rows, cols)),
                Some(dims) if dims != (rows, cols) => return Ok(error_value(CellError::Value)),
                Some(_) => {}
            }
            arrays.push((rows, cols, values));
        }

        let len = arrays[0].2.len();
        let mut sum = 0.0_f64;
        for index in 0..len {
            let mut product = 1.0_f64;
            for (_, _, values) in &arrays {
                self.range_cell()?;
                let factor = match &values[index] {
                    CalcValue::Number(value) if value.is_finite() => *value,
                    CalcValue::Number(_) => return Ok(error_value(CellError::Number)),
                    CalcValue::Error(error) => return Ok(error_value(*error)),
                    _ => 0.0,
                };
                product *= factor;
                if !product.is_finite() {
                    return Ok(error_value(CellError::Number));
                }
            }
            sum += product;
            if !sum.is_finite() {
                return Ok(error_value(CellError::Number));
            }
        }
        Ok(RuntimeValue::Scalar(number_result(sum)))
    }

    pub(super) fn function_if(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 3 {
            return Ok(error_value(CellError::Value));
        }
        let condition = self.scalar(&call.arguments[0])?;
        let condition = match logical_coercion(&condition) {
            Ok(condition) => condition,
            Err(error) => return Ok(error_value(error)),
        };
        let value = self.scalar(&call.arguments[usize::from(!condition) + 1])?;
        Ok(RuntimeValue::Scalar(value))
    }

    pub(super) fn function_iferror(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 2 {
            return Ok(error_value(CellError::Value));
        }
        let value = self.scalar(&call.arguments[0])?;
        if matches!(value, CalcValue::Error(_)) {
            let fallback = self.scalar(&call.arguments[1])?;
            Ok(RuntimeValue::Scalar(fallback))
        } else {
            Ok(RuntimeValue::Scalar(value))
        }
    }

    pub(super) fn function_ifna(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 2 {
            return Ok(error_value(CellError::Value));
        }
        let value = self.scalar(&call.arguments[0])?;
        if matches!(value, CalcValue::Error(CellError::NotAvailable)) {
            let fallback = self.scalar(&call.arguments[1])?;
            Ok(RuntimeValue::Scalar(fallback))
        } else {
            Ok(RuntimeValue::Scalar(value))
        }
    }

    pub(super) fn function_ifs(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() < 2 || call.arguments.len() % 2 != 0 {
            return Ok(error_value(CellError::Value));
        }
        for pair in call.arguments.chunks_exact(2) {
            let condition = self.scalar(&pair[0])?;
            let matched = match logical_coercion(&condition) {
                Ok(value) => value,
                Err(error) => return Ok(error_value(error)),
            };
            if matched {
                let value = self.scalar(&pair[1])?;
                return Ok(RuntimeValue::Scalar(value));
            }
        }
        Ok(error_value(CellError::NotAvailable))
    }

    pub(super) fn function_switch(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() < 3 {
            return Ok(error_value(CellError::Value));
        }
        let target = self.scalar(&call.arguments[0])?;
        if let Some(error) = target.as_error() {
            return Ok(error_value(error));
        }
        let rest = &call.arguments[1..];
        let pair_count = rest.len() / 2;
        for i in 0..pair_count {
            let candidate = self.scalar(&rest[i * 2])?;
            if let Some(error) = candidate.as_error() {
                return Ok(error_value(error));
            }
            if equal_values(&target, &candidate) {
                let value = self.scalar(&rest[i * 2 + 1])?;
                return Ok(RuntimeValue::Scalar(value));
            }
        }
        if rest.len() % 2 == 1 {
            let default_value = self.scalar(&rest[rest.len() - 1])?;
            Ok(RuntimeValue::Scalar(default_value))
        } else {
            Ok(error_value(CellError::NotAvailable))
        }
    }

    pub(super) fn function_and_or(
        &mut self,
        call: &FunctionCall,
        is_or: bool,
    ) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.is_empty() {
            return Ok(error_value(CellError::Value));
        }
        for argument in &call.arguments {
            let value = self.expression(argument)?;
            match value {
                RuntimeValue::Scalar(value) => {
                    let logical = match logical_coercion(&finite_or_error(value)) {
                        Ok(value) => value,
                        Err(error) => return Ok(error_value(error)),
                    };
                    if logical == is_or {
                        return Ok(RuntimeValue::Scalar(CalcValue::Boolean(is_or)));
                    }
                }
                RuntimeValue::Range(range) => {
                    for value in range.values() {
                        self.range_cell()?;
                        let logical = match logical_coercion(value) {
                            Ok(value) => value,
                            Err(error) => return Ok(error_value(error)),
                        };
                        if logical == is_or {
                            return Ok(RuntimeValue::Scalar(CalcValue::Boolean(is_or)));
                        }
                    }
                }
            }
        }
        Ok(RuntimeValue::Scalar(CalcValue::Boolean(!is_or)))
    }

    pub(super) fn function_xor(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.is_empty() {
            return Ok(error_value(CellError::Value));
        }
        let mut parity = false;
        for argument in &call.arguments {
            match self.expression(argument)? {
                RuntimeValue::Scalar(value) => {
                    let logical = match logical_coercion(&finite_or_error(value)) {
                        Ok(value) => value,
                        Err(error) => return Ok(error_value(error)),
                    };
                    parity ^= logical;
                }
                RuntimeValue::Range(range) => {
                    for value in range.values() {
                        self.range_cell()?;
                        let logical = match logical_coercion(value) {
                            Ok(value) => value,
                            Err(error) => return Ok(error_value(error)),
                        };
                        parity ^= logical;
                    }
                }
            }
        }
        Ok(RuntimeValue::Scalar(CalcValue::Boolean(parity)))
    }

    pub(super) fn function_not(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 1 {
            return Ok(error_value(CellError::Value));
        }
        let value = self.scalar(&call.arguments[0])?;
        Ok(RuntimeValue::Scalar(match logical_coercion(&value) {
            Ok(value) => CalcValue::Boolean(!value),
            Err(error) => CalcValue::Error(error),
        }))
    }

    pub(super) fn inspection_function(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        if call.name == "NA" {
            if !call.arguments.is_empty() {
                return Ok(error_value(CellError::Value));
            }
            return Ok(error_value(CellError::NotAvailable));
        }
        if call.arguments.len() != 1 {
            return Ok(error_value(CellError::Value));
        }
        let value = self.expression(&call.arguments[0])?;

        if call.name == "TYPE" {
            let code = match value {
                RuntimeValue::Range(_) => 64.0,
                RuntimeValue::Scalar(CalcValue::Error(_)) => 16.0,
                RuntimeValue::Scalar(CalcValue::Number(n)) if !n.is_finite() => 16.0,
                RuntimeValue::Scalar(CalcValue::Boolean(_)) => 4.0,
                RuntimeValue::Scalar(CalcValue::Text(_)) => 2.0,
                RuntimeValue::Scalar(
                    CalcValue::Number(_)
                    | CalcValue::Blank
                    | CalcValue::Date(_)
                    | CalcValue::DateTime(_),
                ) => 1.0,
            };
            return Ok(RuntimeValue::Scalar(CalcValue::Number(code)));
        }

        let RuntimeValue::Scalar(value) = value else {
            return Ok(error_value(CellError::Value));
        };
        if call.name == "N" {
            let output = match value {
                CalcValue::Number(n) => number_result(n),
                CalcValue::Boolean(b) => CalcValue::Number(if b { 1.0 } else { 0.0 }),
                CalcValue::Error(error) => CalcValue::Error(error),
                CalcValue::Blank
                | CalcValue::Text(_)
                | CalcValue::Date(_)
                | CalcValue::DateTime(_) => CalcValue::Number(0.0),
            };
            return Ok(RuntimeValue::Scalar(output));
        }

        let is_nonfinite = matches!(value, CalcValue::Number(n) if !n.is_finite());
        let result = match call.name.as_str() {
            "ISBLANK" => matches!(value, CalcValue::Blank),
            "ISNUMBER" => matches!(value, CalcValue::Number(number) if number.is_finite()),
            "ISTEXT" => matches!(value, CalcValue::Text(_)),
            "ISLOGICAL" => matches!(value, CalcValue::Boolean(_)),
            "ISNONTEXT" => !matches!(value, CalcValue::Text(_)),
            "ISERROR" => matches!(value, CalcValue::Error(_)) || is_nonfinite,
            "ISNA" => matches!(value, CalcValue::Error(CellError::NotAvailable)),
            "ISERR" => {
                (matches!(value, CalcValue::Error(error) if error != CellError::NotAvailable))
                    || is_nonfinite
            }
            _ => unreachable!("inspection dispatcher validates the function name"),
        };
        Ok(RuntimeValue::Scalar(CalcValue::Boolean(result)))
    }
}

pub(super) fn error_value(error: CellError) -> RuntimeValue {
    RuntimeValue::Scalar(CalcValue::Error(error))
}

pub(super) fn scalar_number<C: EvaluationContext + ?Sized>(
    evaluator: &mut Evaluator<'_, C>,
    expression: &Expr,
) -> Result<Result<f64, CellError>, EvaluationError> {
    let value = evaluator.scalar(expression)?;
    if let Some(error) = value.as_error() {
        return Ok(Err(error));
    }
    Ok(numeric_coercion(&value))
}

pub(super) fn collect_numeric_args<C: EvaluationContext + ?Sized>(
    evaluator: &mut Evaluator<'_, C>,
    arguments: &[Expr],
) -> Result<Result<Vec<f64>, CellError>, EvaluationError> {
    let mut numbers = Vec::new();
    for argument in arguments {
        match evaluator.evaluated_argument(argument)? {
            RuntimeValue::Scalar(value) => match finite_or_error(value) {
                CalcValue::Number(n) => numbers.push(n),
                CalcValue::Error(error) => return Ok(Err(error)),
                _ => {}
            },
            RuntimeValue::Range(range) => {
                for value in range.values() {
                    evaluator.range_cell()?;
                    match value {
                        CalcValue::Number(n) if n.is_finite() => numbers.push(*n),
                        CalcValue::Number(_) => return Ok(Err(CellError::Number)),
                        CalcValue::Error(error) => return Ok(Err(*error)),
                        _ => {}
                    }
                }
            }
        }
    }
    Ok(Ok(numbers))
}

fn collect_aggregate_value(
    function: &str,
    value: &CalcValue,
    numbers: &mut Vec<f64>,
    counta: &mut usize,
) -> Option<CellError> {
    if function == "COUNTA" {
        if !matches!(value, CalcValue::Blank) {
            *counta = counta.saturating_add(1);
        }
        return None;
    }
    match value {
        CalcValue::Number(value) if value.is_finite() => numbers.push(*value),
        CalcValue::Number(_) => return Some(CellError::Number),
        CalcValue::Error(error) => return Some(*error),
        CalcValue::Blank
        | CalcValue::Text(_)
        | CalcValue::Boolean(_)
        | CalcValue::Date(_)
        | CalcValue::DateTime(_) => {}
    }
    None
}

#[allow(clippy::cast_precision_loss)]
pub(super) fn count_result(count: usize) -> CalcValue {
    let value = count as f64;
    number_result(value)
}

pub(super) fn sum_numbers(numbers: &[f64]) -> CalcValue {
    let mut sum = 0.0;
    for number in numbers {
        sum += number;
        if !sum.is_finite() {
            return CalcValue::Error(CellError::Number);
        }
    }
    CalcValue::Number(sum)
}

fn product_numbers(numbers: &[f64]) -> CalcValue {
    if numbers.is_empty() {
        return CalcValue::Number(0.0);
    }
    let mut product = 1.0_f64;
    for number in numbers {
        product *= number;
        if !product.is_finite() {
            return CalcValue::Error(CellError::Number);
        }
    }
    CalcValue::Number(product)
}

#[allow(clippy::cast_precision_loss)]
pub(super) fn nonnegative_count(value: &CalcValue) -> Result<usize, CellError> {
    match value {
        CalcValue::Number(number)
            if number.is_finite()
                && number.fract() == 0.0
                && *number >= 0.0
                && *number <= usize::MAX as f64 =>
        {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            Ok(*number as usize)
        }
        CalcValue::Number(_) => Err(CellError::Number),
        CalcValue::Error(error) => Err(*error),
        _ => Err(CellError::Value),
    }
}
