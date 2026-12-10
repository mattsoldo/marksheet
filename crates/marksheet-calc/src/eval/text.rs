//! Pure deterministic text functions.

use super::criteria::parse_finite_number;
use super::functions::{count_result, error_value, nonnegative_count, scalar_number};
use super::{
    CalcValue, CellError, EvaluationContext, EvaluationError, Evaluator, FunctionCall,
    RuntimeValue, finite_or_error, logical_coercion, number_result, positive_index, text_coercion,
};

enum AppendTextError {
    Cell(CellError),
    Operational(EvaluationError),
}

impl<C: EvaluationContext + ?Sized> Evaluator<'_, C> {
    pub(super) fn text_function(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        match call.name.as_str() {
            "CONCAT" => self.function_concat(call),
            "CONCATENATE" => self.function_concatenate(call),
            "TEXTJOIN" => self.function_textjoin(call),
            "LEFT" | "RIGHT" | "MID" | "LEN" | "LOWER" | "UPPER" | "TRIM" | "PROPER" | "CLEAN"
            | "CODE" => self.single_text_transform(call),
            "SUBSTITUTE" => self.function_substitute(call),
            "REPLACE" => self.function_replace(call),
            "FIND" => self.function_find(call),
            "SEARCH" => self.function_search(call),
            "EXACT" => self.function_exact(call),
            "REPT" => self.function_rept(call),
            "VALUE" => self.function_value(call),
            "NUMBERVALUE" => self.function_numbervalue(call),
            "T" => self.function_t(call),
            "CHAR" => self.function_char(call),
            _ => unreachable!("text dispatcher validates the function name"),
        }
    }

    fn scalar_text(
        &mut self,
        expr: &crate::formula::Expr,
    ) -> Result<Result<String, CellError>, EvaluationError> {
        let value = self.scalar(expr)?;
        if let Some(error) = value.as_error() {
            return Ok(Err(error));
        }
        Ok(text_coercion(&value))
    }

    fn single_text_transform(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        let valid_arity = match call.name.as_str() {
            "LEFT" | "RIGHT" => matches!(call.arguments.len(), 1 | 2),
            "MID" => call.arguments.len() == 3,
            "LEN" | "LOWER" | "UPPER" | "TRIM" | "PROPER" | "CLEAN" | "CODE" => {
                call.arguments.len() == 1
            }
            _ => false,
        };
        if !valid_arity {
            return Ok(error_value(CellError::Value));
        }

        let input = match self.scalar_text(&call.arguments[0])? {
            Ok(value) => value,
            Err(error) => return Ok(error_value(error)),
        };

        let value = match call.name.as_str() {
            "LEN" => count_result(input.chars().count()),
            "LOWER" => {
                let output = input.to_ascii_lowercase();
                self.text(output.len())?;
                CalcValue::Text(output)
            }
            "UPPER" => {
                let output = input.to_ascii_uppercase();
                self.text(output.len())?;
                CalcValue::Text(output)
            }
            "PROPER" => {
                let output = proper_ascii(&input);
                self.text(output.len())?;
                CalcValue::Text(output)
            }
            "TRIM" => {
                let output = trim_ascii_spaces(&input);
                self.text(output.len())?;
                CalcValue::Text(output)
            }
            "CLEAN" => {
                let output: String = input.chars().filter(|&c| c > '\x1F').collect();
                self.text(output.len())?;
                CalcValue::Text(output)
            }
            "CODE" => {
                let Some(first) = input.chars().next() else {
                    return Ok(error_value(CellError::Value));
                };
                CalcValue::Number(f64::from(u32::from(first)))
            }
            "LEFT" | "RIGHT" => self.slice_left_right(&input, call)?,
            "MID" => self.slice_mid(&input, call)?,
            _ => unreachable!("text transform dispatcher validates the function name"),
        };
        Ok(RuntimeValue::Scalar(value))
    }

    fn slice_left_right(
        &mut self,
        input: &str,
        call: &FunctionCall,
    ) -> Result<CalcValue, EvaluationError> {
        let count = if call.arguments.len() == 1 {
            1
        } else {
            let value = self.scalar(&call.arguments[1])?;
            if let Some(error) = value.as_error() {
                return Ok(CalcValue::Error(error));
            }
            match nonnegative_count(&value) {
                Ok(value) => value,
                Err(error) => return Ok(CalcValue::Error(error)),
            }
        };
        let output = if call.name == "LEFT" {
            input.chars().take(count).collect::<String>()
        } else {
            let length = input.chars().count();
            input
                .chars()
                .skip(length.saturating_sub(count))
                .collect::<String>()
        };
        self.text(output.len())?;
        Ok(CalcValue::Text(output))
    }

    fn slice_mid(
        &mut self,
        input: &str,
        call: &FunctionCall,
    ) -> Result<CalcValue, EvaluationError> {
        let start = self.scalar(&call.arguments[1])?;
        if let Some(error) = start.as_error() {
            return Ok(CalcValue::Error(error));
        }
        let start = match positive_index(&start) {
            Ok(value) => value,
            Err(error) => return Ok(CalcValue::Error(error)),
        };
        let count = self.scalar(&call.arguments[2])?;
        if let Some(error) = count.as_error() {
            return Ok(CalcValue::Error(error));
        }
        let count = match nonnegative_count(&count) {
            Ok(value) => value,
            Err(error) => return Ok(CalcValue::Error(error)),
        };
        let output = input
            .chars()
            .skip(start - 1)
            .take(count)
            .collect::<String>();
        self.text(output.len())?;
        Ok(CalcValue::Text(output))
    }

    fn function_concat(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.is_empty() {
            return Ok(error_value(CellError::Value));
        }
        let mut output = String::new();
        for argument in &call.arguments {
            let value = self.expression(argument)?;
            match value {
                RuntimeValue::Scalar(value) => {
                    if let Err(error) = self.append_text(&mut output, &finite_or_error(value)) {
                        return match error {
                            AppendTextError::Cell(error) => Ok(error_value(error)),
                            AppendTextError::Operational(error) => Err(error),
                        };
                    }
                }
                RuntimeValue::Range(range) => {
                    for value in range.values() {
                        self.range_cell()?;
                        if let Err(error) =
                            self.append_text(&mut output, &finite_or_error(value.clone()))
                        {
                            return match error {
                                AppendTextError::Cell(error) => Ok(error_value(error)),
                                AppendTextError::Operational(error) => Err(error),
                            };
                        }
                    }
                }
            }
        }
        Ok(RuntimeValue::Scalar(CalcValue::Text(output)))
    }

    fn function_concatenate(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.is_empty() {
            return Ok(error_value(CellError::Value));
        }
        let mut output = String::new();
        for argument in &call.arguments {
            let value = self.scalar(argument)?;
            if let Err(error) = self.append_text(&mut output, &value) {
                return match error {
                    AppendTextError::Cell(error) => Ok(error_value(error)),
                    AppendTextError::Operational(error) => Err(error),
                };
            }
        }
        Ok(RuntimeValue::Scalar(CalcValue::Text(output)))
    }

    fn function_textjoin(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() < 3 {
            return Ok(error_value(CellError::Value));
        }
        let delimiter = match self.scalar_text(&call.arguments[0])? {
            Ok(value) => value,
            Err(error) => return Ok(error_value(error)),
        };
        let ignore_raw = self.scalar(&call.arguments[1])?;
        let ignore_empty = match logical_coercion(&ignore_raw) {
            Ok(value) => value,
            Err(error) => return Ok(error_value(error)),
        };

        let mut output = String::new();
        let mut emitted_any = false;
        for argument in &call.arguments[2..] {
            let value = self.expression(argument)?;
            match value {
                RuntimeValue::Scalar(scalar) => {
                    if let Err(error) = self.append_joined_item(
                        &mut output,
                        &delimiter,
                        ignore_empty,
                        &mut emitted_any,
                        &finite_or_error(scalar),
                    ) {
                        return match error {
                            AppendTextError::Cell(error) => Ok(error_value(error)),
                            AppendTextError::Operational(error) => Err(error),
                        };
                    }
                }
                RuntimeValue::Range(range) => {
                    for cell in range.values() {
                        self.range_cell()?;
                        if let Err(error) = self.append_joined_item(
                            &mut output,
                            &delimiter,
                            ignore_empty,
                            &mut emitted_any,
                            &finite_or_error(cell.clone()),
                        ) {
                            return match error {
                                AppendTextError::Cell(error) => Ok(error_value(error)),
                                AppendTextError::Operational(error) => Err(error),
                            };
                        }
                    }
                }
            }
        }
        Ok(RuntimeValue::Scalar(CalcValue::Text(output)))
    }

    fn append_joined_item(
        &mut self,
        output: &mut String,
        delimiter: &str,
        ignore_empty: bool,
        emitted_any: &mut bool,
        value: &CalcValue,
    ) -> Result<(), AppendTextError> {
        let piece = text_coercion(value).map_err(AppendTextError::Cell)?;
        if ignore_empty && piece.is_empty() {
            return Ok(());
        }
        if *emitted_any && !delimiter.is_empty() {
            self.text(delimiter.len())
                .map_err(AppendTextError::Operational)?;
            output.push_str(delimiter);
        }
        self.text(piece.len())
            .map_err(AppendTextError::Operational)?;
        output.push_str(&piece);
        *emitted_any = true;
        Ok(())
    }

    fn append_text(
        &mut self,
        output: &mut String,
        value: &CalcValue,
    ) -> Result<(), AppendTextError> {
        let value = text_coercion(value).map_err(AppendTextError::Cell)?;
        self.text(value.len())
            .map_err(AppendTextError::Operational)?;
        output.push_str(&value);
        Ok(())
    }

    fn function_substitute(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 3 | 4) {
            return Ok(error_value(CellError::Value));
        }
        let text = match self.scalar_text(&call.arguments[0])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let old_text = match self.scalar_text(&call.arguments[1])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let new_text = match self.scalar_text(&call.arguments[2])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let instance = if call.arguments.len() == 4 {
            let raw = self.scalar(&call.arguments[3])?;
            if let Some(error) = raw.as_error() {
                return Ok(error_value(error));
            }
            match positive_index(&raw) {
                Ok(n) => Some(n),
                Err(_) => return Ok(error_value(CellError::Value)),
            }
        } else {
            None
        };

        if old_text.is_empty() {
            self.text(text.len())?;
            return Ok(RuntimeValue::Scalar(CalcValue::Text(text)));
        }

        let mut output = String::new();
        let mut cursor = 0usize;
        let mut seen = 0usize;
        while let Some(offset) = text[cursor..].find(&old_text) {
            self.step()?;
            let match_start = cursor + offset;
            let prefix = &text[cursor..match_start];
            self.text(prefix.len())?;
            output.push_str(prefix);

            seen = seen.saturating_add(1);
            let replace_this = instance.is_none_or(|target| target == seen);
            if replace_this {
                self.text(new_text.len())?;
                output.push_str(&new_text);
            } else {
                self.text(old_text.len())?;
                output.push_str(&old_text);
            }
            cursor = match_start + old_text.len();
            if instance == Some(seen) {
                break;
            }
        }
        let tail = &text[cursor..];
        self.text(tail.len())?;
        output.push_str(tail);
        Ok(RuntimeValue::Scalar(CalcValue::Text(output)))
    }

    fn function_replace(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 4 {
            return Ok(error_value(CellError::Value));
        }
        let old_text = match self.scalar_text(&call.arguments[0])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let start_raw = self.scalar(&call.arguments[1])?;
        if let Some(error) = start_raw.as_error() {
            return Ok(error_value(error));
        }
        let start = match positive_index(&start_raw) {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let count_raw = self.scalar(&call.arguments[2])?;
        if let Some(error) = count_raw.as_error() {
            return Ok(error_value(error));
        }
        let count = match nonnegative_count(&count_raw) {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let new_text = match self.scalar_text(&call.arguments[3])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };

        let chars: Vec<char> = old_text.chars().collect();
        let prefix_len = (start - 1).min(chars.len());
        let suffix_start = prefix_len.saturating_add(count).min(chars.len());
        let prefix: String = chars[..prefix_len].iter().collect();
        let suffix: String = chars[suffix_start..].iter().collect();
        let total = prefix
            .len()
            .saturating_add(new_text.len())
            .saturating_add(suffix.len());
        self.text(total)?;
        let mut output = String::with_capacity(total);
        output.push_str(&prefix);
        output.push_str(&new_text);
        output.push_str(&suffix);
        Ok(RuntimeValue::Scalar(CalcValue::Text(output)))
    }

    fn function_find(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 2 | 3) {
            return Ok(error_value(CellError::Value));
        }
        let needle = match self.scalar_text(&call.arguments[0])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let haystack = match self.scalar_text(&call.arguments[1])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let start = if call.arguments.len() == 3 {
            let raw = self.scalar(&call.arguments[2])?;
            if let Some(error) = raw.as_error() {
                return Ok(error_value(error));
            }
            match positive_index(&raw) {
                Ok(v) => v,
                Err(_) => return Ok(error_value(CellError::Value)),
            }
        } else {
            1
        };

        let hay_chars: Vec<char> = haystack.chars().collect();
        if start - 1 > hay_chars.len() {
            return Ok(error_value(CellError::Value));
        }
        if needle.is_empty() {
            return Ok(RuntimeValue::Scalar(count_result(start)));
        }
        let needle_chars: Vec<char> = needle.chars().collect();
        if needle_chars.len() > hay_chars.len() - (start - 1) {
            return Ok(error_value(CellError::Value));
        }
        for pos in (start - 1)..=(hay_chars.len() - needle_chars.len()) {
            self.step()?;
            if hay_chars[pos..pos + needle_chars.len()] == needle_chars[..] {
                return Ok(RuntimeValue::Scalar(count_result(pos + 1)));
            }
        }
        Ok(error_value(CellError::Value))
    }

    fn function_search(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 2 | 3) {
            return Ok(error_value(CellError::Value));
        }
        let pattern = match self.scalar_text(&call.arguments[0])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let haystack = match self.scalar_text(&call.arguments[1])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let start = if call.arguments.len() == 3 {
            let raw = self.scalar(&call.arguments[2])?;
            if let Some(error) = raw.as_error() {
                return Ok(error_value(error));
            }
            match positive_index(&raw) {
                Ok(v) => v,
                Err(_) => return Ok(error_value(CellError::Value)),
            }
        } else {
            1
        };

        match self.wildcard_search_ci(&pattern, &haystack, start - 1)? {
            Some(found) => Ok(RuntimeValue::Scalar(count_result(found))),
            None => Ok(error_value(CellError::Value)),
        }
    }

    fn function_exact(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 2 {
            return Ok(error_value(CellError::Value));
        }
        let left = match self.scalar_text(&call.arguments[0])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let right = match self.scalar_text(&call.arguments[1])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        Ok(RuntimeValue::Scalar(CalcValue::Boolean(left == right)))
    }

    fn function_rept(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 2 {
            return Ok(error_value(CellError::Value));
        }
        let text = match self.scalar_text(&call.arguments[0])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let times_raw = match scalar_number(self, &call.arguments[1])? {
            Ok(v) => v.trunc(),
            Err(e) => return Ok(error_value(e)),
        };
        #[allow(clippy::cast_precision_loss)]
        if times_raw < 0.0 || times_raw > usize::MAX as f64 {
            return Ok(error_value(CellError::Value));
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let times = times_raw as usize;
        if times == 0 || text.is_empty() {
            return Ok(RuntimeValue::Scalar(CalcValue::Text(String::new())));
        }
        // Check byte budget BEFORE allocating so huge repeat counts fail cleanly
        // with TextByteLimitExceeded instead of attempting an unbounded allocation.
        let total_bytes = text.len().saturating_mul(times);
        self.text(total_bytes)?;
        Ok(RuntimeValue::Scalar(CalcValue::Text(text.repeat(times))))
    }

    fn function_value(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 1 {
            return Ok(error_value(CellError::Value));
        }
        let input = self.scalar(&call.arguments[0])?;
        match input {
            CalcValue::Error(error) => Ok(error_value(error)),
            CalcValue::Number(value) => Ok(RuntimeValue::Scalar(number_result(value))),
            CalcValue::Text(text) => {
                let Some(parsed) = parse_value_text(&text) else {
                    return Ok(error_value(CellError::Value));
                };
                Ok(RuntimeValue::Scalar(number_result(parsed)))
            }
            _ => Ok(error_value(CellError::Value)),
        }
    }

    fn function_numbervalue(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 1..=3) {
            return Ok(error_value(CellError::Value));
        }
        let text = match self.scalar_text(&call.arguments[0])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let decimal_sep = if call.arguments.len() >= 2 {
            let raw = match self.scalar_text(&call.arguments[1])? {
                Ok(v) => v,
                Err(e) => return Ok(error_value(e)),
            };
            let Some(ch) = raw.chars().next() else {
                return Ok(error_value(CellError::Value));
            };
            ch
        } else {
            '.'
        };
        let group_sep = if call.arguments.len() == 3 {
            let raw = match self.scalar_text(&call.arguments[2])? {
                Ok(v) => v,
                Err(e) => return Ok(error_value(e)),
            };
            let Some(ch) = raw.chars().next() else {
                return Ok(error_value(CellError::Value));
            };
            Some(ch)
        } else {
            Some(',')
        };
        if group_sep == Some(decimal_sep) {
            return Ok(error_value(CellError::Value));
        }
        let Some(parsed) = parse_numbervalue(&text, decimal_sep, group_sep) else {
            return Ok(error_value(CellError::Value));
        };
        Ok(RuntimeValue::Scalar(number_result(parsed)))
    }

    fn function_t(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 1 {
            return Ok(error_value(CellError::Value));
        }
        let value = self.scalar(&call.arguments[0])?;
        Ok(RuntimeValue::Scalar(match value {
            CalcValue::Text(text) => CalcValue::Text(text),
            CalcValue::Error(error) => CalcValue::Error(error),
            _ => CalcValue::Text(String::new()),
        }))
    }

    fn function_char(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 1 {
            return Ok(error_value(CellError::Value));
        }
        let code = match scalar_number(self, &call.arguments[0])? {
            Ok(v) => v.trunc(),
            Err(e) => return Ok(error_value(e)),
        };
        if !(1.0..=255.0).contains(&code) {
            return Ok(error_value(CellError::Value));
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let ch = char::from(code as u8);
        let output = ch.to_string();
        self.text(output.len())?;
        Ok(RuntimeValue::Scalar(CalcValue::Text(output)))
    }
}

fn proper_ascii(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut after_letter = false;
    for ch in input.chars() {
        if ch.is_ascii_alphabetic() {
            if after_letter {
                output.push(ch.to_ascii_lowercase());
            } else {
                output.push(ch.to_ascii_uppercase());
            }
            after_letter = true;
        } else {
            output.push(ch);
            after_letter = false;
        }
    }
    output
}

fn trim_ascii_spaces(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut pending_space = false;
    for character in input.trim_matches(' ').chars() {
        if character == ' ' {
            pending_space = true;
        } else {
            if pending_space && !output.is_empty() {
                output.push(' ');
            }
            output.push(character);
            pending_space = false;
        }
    }
    output
}

fn parse_value_text(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(body) = trimmed.strip_suffix('%') {
        let base = parse_finite_number(body.trim_end())?;
        return Some(base / 100.0);
    }
    parse_finite_number(trimmed)
}

fn parse_numbervalue(raw: &str, decimal_sep: char, group_sep: Option<char>) -> Option<f64> {
    let compact: String = raw.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if compact.is_empty() {
        return Some(0.0);
    }
    let mut body = compact.as_str();
    let mut percent_count = 0_i32;
    while let Some(stripped) = body.strip_suffix('%') {
        percent_count = percent_count.saturating_add(1);
        body = stripped;
    }
    if body.is_empty() {
        return None;
    }
    let mut normalized = String::with_capacity(body.len());
    let mut seen_decimal = false;
    for ch in body.chars() {
        if ch == decimal_sep {
            if seen_decimal {
                return None;
            }
            seen_decimal = true;
            normalized.push('.');
        } else if Some(ch) == group_sep {
            if seen_decimal {
                return None;
            }
        } else {
            normalized.push(ch);
        }
    }
    let mut value = parse_finite_number(&normalized)?;
    if percent_count > 0 {
        value /= 100.0_f64.powi(percent_count);
    }
    value.is_finite().then_some(value)
}
