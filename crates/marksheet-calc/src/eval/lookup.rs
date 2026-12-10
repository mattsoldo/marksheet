//! Pure deterministic lookup and reference shape functions (`INDEX`, `MATCH`,
//! `VLOOKUP`, `HLOOKUP`, `XLOOKUP`, `LOOKUP`, `CHOOSE`, `ROWS`, `COLUMNS`).

use std::cmp::Ordering;

use super::functions::{count_result, error_value};
use super::{
    CalcValue, CellError, EvaluationContext, EvaluationError, Evaluator, FunctionCall,
    RuntimeValue, equal_values, exact_mode, finite_or_error, logical_coercion, positive_index,
    strict_integer,
};

impl<C: EvaluationContext + ?Sized> Evaluator<'_, C> {
    pub(super) fn lookup_function(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        match call.name.as_str() {
            "INDEX" => self.function_index(call),
            "MATCH" => self.function_match(call),
            "VLOOKUP" => self.function_vh_lookup(call, false),
            "HLOOKUP" => self.function_vh_lookup(call, true),
            "XLOOKUP" => self.function_xlookup(call),
            "LOOKUP" => self.function_lookup(call),
            "CHOOSE" => self.function_choose(call),
            "ROWS" => self.function_rows_cols(call, false),
            "COLUMNS" => self.function_rows_cols(call, true),
            _ => unreachable!("lookup dispatcher validates the function name"),
        }
    }

    fn return_cell_value(&mut self, value: &CalcValue) -> Result<RuntimeValue, EvaluationError> {
        let value = finite_or_error(value.clone());
        if let CalcValue::Text(text) = &value {
            self.text(text.len())?;
        }
        Ok(RuntimeValue::Scalar(value))
    }

    fn function_index(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 2 | 3) {
            return Ok(error_value(CellError::Value));
        }
        let array = self.expression(&call.arguments[0])?;
        let range = match array {
            RuntimeValue::Range(range) => range,
            RuntimeValue::Scalar(CalcValue::Error(error)) => return Ok(error_value(error)),
            RuntimeValue::Scalar(_) => return Ok(error_value(CellError::Value)),
        };
        let row_or_position = self.scalar(&call.arguments[1])?;
        if let Some(error) = row_or_position.as_error() {
            return Ok(error_value(error));
        }
        let row_or_position = match positive_index(&row_or_position) {
            Ok(value) => value,
            Err(error) => return Ok(error_value(error)),
        };

        let (rows, columns, values) = (range.rows(), range.columns(), range.values());
        let position = if call.arguments.len() == 2 {
            if rows != 1 && columns != 1 {
                return Ok(error_value(CellError::Value));
            }
            row_or_position.checked_sub(1)
        } else {
            let column = self.scalar(&call.arguments[2])?;
            if let Some(error) = column.as_error() {
                return Ok(error_value(error));
            }
            let column = match positive_index(&column) {
                Ok(value) => value,
                Err(error) => return Ok(error_value(error)),
            };
            if row_or_position > rows || column > columns {
                return Ok(error_value(CellError::Reference));
            }
            (row_or_position - 1)
                .checked_mul(columns)
                .and_then(|offset| offset.checked_add(column - 1))
        };
        let Some(position) = position.filter(|position| *position < values.len()) else {
            return Ok(error_value(CellError::Reference));
        };
        self.range_cell()?;
        self.return_cell_value(&values[position])
    }

    fn function_match(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 2 | 3) {
            return Ok(error_value(CellError::Value));
        }
        let needle = self.scalar(&call.arguments[0])?;
        if let Some(error) = needle.as_error() {
            return Ok(error_value(error));
        }
        let array = self.expression(&call.arguments[1])?;
        let range = match array {
            RuntimeValue::Range(range) => range,
            RuntimeValue::Scalar(CalcValue::Error(error)) => return Ok(error_value(error)),
            RuntimeValue::Scalar(_) => return Ok(error_value(CellError::Value)),
        };
        if call.arguments.len() == 3 {
            let mode = self.scalar(&call.arguments[2])?;
            if let Some(error) = mode.as_error() {
                return Ok(error_value(error));
            }
            if let Err(error) = exact_mode(&mode) {
                return Ok(error_value(error));
            }
        }

        let (rows, columns, values) = (range.rows(), range.columns(), range.values());
        if rows != 1 && columns != 1 {
            return Ok(error_value(CellError::Value));
        }
        for (position, value) in values.iter().enumerate() {
            self.range_cell()?;
            if let CalcValue::Error(error) = value {
                return Ok(error_value(*error));
            }
            if matches!(value, CalcValue::Number(number) if !number.is_finite()) {
                return Ok(error_value(CellError::Number));
            }
            if equal_values(&needle, value) {
                return Ok(RuntimeValue::Scalar(count_result(position + 1)));
            }
        }
        Ok(error_value(CellError::NotAvailable))
    }

    fn function_vh_lookup(
        &mut self,
        call: &FunctionCall,
        horizontal: bool,
    ) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 3 | 4) {
            return Ok(error_value(CellError::Value));
        }
        let needle = self.scalar(&call.arguments[0])?;
        if let Some(error) = needle.as_error() {
            return Ok(error_value(error));
        }
        let table = match self.expression(&call.arguments[1])? {
            RuntimeValue::Range(range) => range,
            RuntimeValue::Scalar(CalcValue::Error(error)) => return Ok(error_value(error)),
            RuntimeValue::Scalar(_) => return Ok(error_value(CellError::NotAvailable)),
        };
        let index_raw = self.scalar(&call.arguments[2])?;
        if let Some(error) = index_raw.as_error() {
            return Ok(error_value(error));
        }
        let target_index = match positive_index(&index_raw) {
            Ok(v) => v,
            Err(CellError::Number) => return Ok(error_value(CellError::Value)),
            Err(error) => return Ok(error_value(error)),
        };
        let approximate = if call.arguments.len() == 4 {
            let mode = self.scalar(&call.arguments[3])?;
            match logical_coercion(&mode) {
                Ok(v) => v,
                Err(error) => return Ok(error_value(error)),
            }
        } else {
            true
        };

        let (rows, cols, values) = (table.rows(), table.columns(), table.values());
        let (key_count, max_target) = if horizontal {
            (cols, rows)
        } else {
            (rows, cols)
        };
        if target_index > max_target {
            return Ok(error_value(CellError::Reference));
        }

        let key_at = |i: usize| -> &CalcValue {
            if horizontal {
                &values[i]
            } else {
                &values[i * cols]
            }
        };
        let result_at = |i: usize| -> &CalcValue {
            if horizontal {
                &values[(target_index - 1) * cols + i]
            } else {
                &values[i * cols + (target_index - 1)]
            }
        };

        let matched = if approximate {
            let mut best = None;
            for i in 0..key_count {
                self.range_cell()?;
                let Some(ord) = compare_lookup_values(key_at(i), &needle) else {
                    continue;
                };
                match ord {
                    Ordering::Less | Ordering::Equal => best = Some(i),
                    Ordering::Greater => break,
                }
            }
            best
        } else {
            let mut found = None;
            for i in 0..key_count {
                self.range_cell()?;
                if equal_values(&needle, key_at(i)) {
                    found = Some(i);
                    break;
                }
            }
            found
        };

        match matched {
            Some(i) => {
                self.range_cell()?;
                self.return_cell_value(result_at(i))
            }
            None => Ok(error_value(CellError::NotAvailable)),
        }
    }

    fn function_xlookup(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 3..=6) {
            return Ok(error_value(CellError::Value));
        }
        let needle = self.scalar(&call.arguments[0])?;
        if let Some(error) = needle.as_error() {
            return Ok(error_value(error));
        }
        let lookup_values = match self.extract_vector(&call.arguments[1])? {
            Ok(v) => v,
            Err(error) => return Ok(error_value(error)),
        };
        let return_values = match self.extract_vector(&call.arguments[2])? {
            Ok(v) => v,
            Err(error) => return Ok(error_value(error)),
        };
        if lookup_values.len() != return_values.len() {
            return Ok(error_value(CellError::Value));
        }

        let match_mode = if let Some(arg) = call.arguments.get(4) {
            let raw = self.scalar(arg)?;
            if let Some(error) = raw.as_error() {
                return Ok(error_value(error));
            }
            match strict_integer(&raw) {
                Ok(v @ -1..=2) => v,
                Ok(_) => return Ok(error_value(CellError::Value)),
                Err(error) => return Ok(error_value(error)),
            }
        } else {
            0
        };
        let search_mode = if let Some(arg) = call.arguments.get(5) {
            let raw = self.scalar(arg)?;
            if let Some(error) = raw.as_error() {
                return Ok(error_value(error));
            }
            match strict_integer(&raw) {
                Ok(v @ (-2 | -1 | 1 | 2)) => v,
                Ok(_) => return Ok(error_value(CellError::Value)),
                Err(error) => return Ok(error_value(error)),
            }
        } else {
            1
        };

        let matched = self.xlookup_find_index(&needle, &lookup_values, match_mode, search_mode)?;

        if let Some(index) = matched {
            self.range_cell()?;
            self.return_cell_value(&return_values[index])
        } else if let Some(fallback) = call.arguments.get(3) {
            let value = self.scalar(fallback)?;
            Ok(RuntimeValue::Scalar(value))
        } else {
            Ok(error_value(CellError::NotAvailable))
        }
    }

    fn xlookup_find_index(
        &mut self,
        needle: &CalcValue,
        values: &[CalcValue],
        match_mode: i32,
        search_mode: i32,
    ) -> Result<Option<usize>, EvaluationError> {
        if matches!(search_mode, 2 | -2) && match_mode != 2 {
            return self.xlookup_binary_search(needle, values, match_mode, search_mode == 2);
        }

        let reverse = search_mode == -1;
        let len = values.len();
        let mut best_approx: Option<(usize, &CalcValue)> = None;

        for step in 0..len {
            let idx = if reverse { len - 1 - step } else { step };
            self.range_cell()?;
            let cell = &values[idx];
            match match_mode {
                0 => {
                    if equal_values(needle, cell) {
                        return Ok(Some(idx));
                    }
                }
                2 => {
                    if let (CalcValue::Text(pattern), CalcValue::Text(text)) = (needle, cell) {
                        if self.wildcard_matches_ci(pattern, text)? {
                            return Ok(Some(idx));
                        }
                    } else if equal_values(needle, cell) {
                        return Ok(Some(idx));
                    }
                }
                -1 => {
                    if equal_values(needle, cell) {
                        return Ok(Some(idx));
                    }
                    if compare_lookup_values(cell, needle) == Some(Ordering::Less) {
                        let better = match best_approx {
                            None => true,
                            Some((_, best_val)) => {
                                compare_lookup_values(cell, best_val) == Some(Ordering::Greater)
                            }
                        };
                        if better {
                            best_approx = Some((idx, cell));
                        }
                    }
                }
                1 => {
                    if equal_values(needle, cell) {
                        return Ok(Some(idx));
                    }
                    if compare_lookup_values(cell, needle) == Some(Ordering::Greater) {
                        let better = match best_approx {
                            None => true,
                            Some((_, best_val)) => {
                                compare_lookup_values(cell, best_val) == Some(Ordering::Less)
                            }
                        };
                        if better {
                            best_approx = Some((idx, cell));
                        }
                    }
                }
                _ => unreachable!("match_mode validated"),
            }
        }
        Ok(best_approx.map(|(idx, _)| idx))
    }

    fn xlookup_binary_search(
        &mut self,
        needle: &CalcValue,
        values: &[CalcValue],
        match_mode: i32,
        ascending: bool,
    ) -> Result<Option<usize>, EvaluationError> {
        if values.is_empty() {
            return Ok(None);
        }
        let mut low = 0usize;
        let mut high = values.len();
        let mut best_smaller: Option<usize> = None;
        let mut best_larger: Option<usize> = None;

        while low < high {
            self.range_cell()?;
            let mid = low + (high - low) / 2;
            let Some(ord) = compare_lookup_values(&values[mid], needle) else {
                // Fall back to shrinking right on incomparable elements.
                high = mid;
                continue;
            };
            match ord {
                Ordering::Equal => return Ok(Some(mid)),
                Ordering::Less => {
                    best_smaller = Some(mid);
                    if ascending {
                        low = mid + 1;
                    } else {
                        high = mid;
                    }
                }
                Ordering::Greater => {
                    best_larger = Some(mid);
                    if ascending {
                        high = mid;
                    } else {
                        low = mid + 1;
                    }
                }
            }
        }
        Ok(match match_mode {
            -1 => best_smaller,
            1 => best_larger,
            _ => None,
        })
    }

    fn function_lookup(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 2 | 3) {
            return Ok(error_value(CellError::Value));
        }
        let needle = self.scalar(&call.arguments[0])?;
        if let Some(error) = needle.as_error() {
            return Ok(error_value(error));
        }
        let lookup_vec = match self.extract_vector(&call.arguments[1])? {
            Ok(v) => v,
            Err(error) => return Ok(error_value(error)),
        };
        let result_vec = if call.arguments.len() == 3 {
            let values = match self.extract_vector(&call.arguments[2])? {
                Ok(v) => v,
                Err(error) => return Ok(error_value(error)),
            };
            if values.len() != lookup_vec.len() {
                return Ok(error_value(CellError::Value));
            }
            Some(values)
        } else {
            None
        };

        let mut best = None;
        for (index, cell) in lookup_vec.iter().enumerate() {
            self.range_cell()?;
            let Some(ord) = compare_lookup_values(cell, &needle) else {
                continue;
            };
            match ord {
                Ordering::Less | Ordering::Equal => best = Some(index),
                Ordering::Greater => break,
            }
        }
        let Some(index) = best else {
            return Ok(error_value(CellError::NotAvailable));
        };
        self.range_cell()?;
        let output = result_vec
            .as_ref()
            .map_or(&lookup_vec[index], |vec| &vec[index]);
        self.return_cell_value(output)
    }

    fn function_choose(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() < 2 {
            return Ok(error_value(CellError::Value));
        }
        let index_raw = self.scalar(&call.arguments[0])?;
        if let Some(error) = index_raw.as_error() {
            return Ok(error_value(error));
        }
        let index = match positive_index(&index_raw) {
            Ok(v) if v < call.arguments.len() => v,
            Ok(_) | Err(CellError::Number) => return Ok(error_value(CellError::Value)),
            Err(error) => return Ok(error_value(error)),
        };
        // Evaluate only the chosen branch lazily.
        let value = self.scalar(&call.arguments[index])?;
        Ok(RuntimeValue::Scalar(value))
    }

    fn function_rows_cols(
        &mut self,
        call: &FunctionCall,
        columns: bool,
    ) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 1 {
            return Ok(error_value(CellError::Value));
        }
        match self.expression(&call.arguments[0])? {
            RuntimeValue::Range(range) => {
                let count = if columns {
                    range.columns()
                } else {
                    range.rows()
                };
                Ok(RuntimeValue::Scalar(count_result(count)))
            }
            RuntimeValue::Scalar(CalcValue::Error(error)) => Ok(error_value(error)),
            RuntimeValue::Scalar(_) => Ok(RuntimeValue::Scalar(CalcValue::Number(1.0))),
        }
    }

    fn extract_vector(
        &mut self,
        expr: &crate::formula::Expr,
    ) -> Result<Result<Vec<CalcValue>, CellError>, EvaluationError> {
        match self.expression(expr)? {
            RuntimeValue::Range(range) => {
                if range.rows() != 1 && range.columns() != 1 {
                    return Ok(Err(CellError::Value));
                }
                Ok(Ok(range.values().to_vec()))
            }
            RuntimeValue::Scalar(CalcValue::Error(error)) => Ok(Err(error)),
            RuntimeValue::Scalar(scalar) => Ok(Ok(vec![finite_or_error(scalar)])),
        }
    }
}

fn compare_lookup_values(left: &CalcValue, right: &CalcValue) -> Option<Ordering> {
    match (left, right) {
        (CalcValue::Number(a), CalcValue::Number(b)) if a.is_finite() && b.is_finite() => {
            a.partial_cmp(b)
        }
        (CalcValue::Text(a), CalcValue::Text(b)) => Some(a.cmp(b)),
        (CalcValue::Boolean(a), CalcValue::Boolean(b)) => Some(a.cmp(b)),
        (CalcValue::Date(a), CalcValue::Date(b)) => Some(a.cmp(b)),
        (CalcValue::DateTime(a), CalcValue::DateTime(b)) => Some(a.cmp(b)),
        _ => None,
    }
}
