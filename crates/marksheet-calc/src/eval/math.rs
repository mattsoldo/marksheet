//! Pure deterministic math and trigonometry functions.

use super::functions::{collect_numeric_args, error_value, scalar_number};
use super::{
    CalcValue, CellError, EvaluationContext, EvaluationError, Evaluator, FunctionCall,
    RuntimeValue, number_result, strict_integer,
};

/// Maximum exact consecutive integer representable in binary64 (`2^53 - 1`).
const MAX_EXACT_INT: f64 = 9_007_199_254_740_991.0;

/// Every finite binary64 magnitude is an exact multiple of `2^-1074`, so a
/// fixed-precision spelling with this many fractional digits is the exact
/// value rather than a rounded approximation of it.
const EXACT_FRACTION_DIGITS: usize = 1074;

impl<C: EvaluationContext + ?Sized> Evaluator<'_, C> {
    pub(super) fn math_function(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        match call.name.as_str() {
            "PI" => {
                if !call.arguments.is_empty() {
                    return Ok(error_value(CellError::Value));
                }
                Ok(RuntimeValue::Scalar(CalcValue::Number(
                    std::f64::consts::PI,
                )))
            }
            "ABS" | "INT" | "SQRT" | "SQRTPI" | "SIGN" | "EVEN" | "ODD" | "EXP" | "LN"
            | "LOG10" | "SIN" | "COS" | "TAN" | "ASIN" | "ACOS" | "ATAN" | "DEGREES"
            | "RADIANS" | "FACT" => self.unary_math(call),
            "MOD" | "POWER" | "ROUND" | "ROUNDUP" | "ROUNDDOWN" | "CEILING" | "FLOOR"
            | "MROUND" | "QUOTIENT" | "ATAN2" | "COMBIN" | "PERMUT" => self.binary_math(call),
            "TRUNC" | "LOG" => self.optional_binary_math(call),
            "CEILING.MATH" | "FLOOR.MATH" => self.ceiling_floor_math(call),
            "GCD" | "LCM" => self.gcd_lcm(call),
            _ => unreachable!("math dispatcher validates the function name"),
        }
    }

    fn unary_math(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 1 {
            return Ok(error_value(CellError::Value));
        }
        let x = match scalar_number(self, &call.arguments[0])? {
            Ok(value) => value,
            Err(error) => return Ok(error_value(error)),
        };
        let value = match call.name.as_str() {
            "ABS" => number_result(x.abs()),
            "INT" => number_result(x.floor()),
            "SQRT" => {
                if x < 0.0 {
                    CalcValue::Error(CellError::Number)
                } else {
                    number_result(x.sqrt())
                }
            }
            "SQRTPI" => {
                if x < 0.0 {
                    CalcValue::Error(CellError::Number)
                } else {
                    number_result((x * std::f64::consts::PI).sqrt())
                }
            }
            "SIGN" => {
                if x > 0.0 {
                    CalcValue::Number(1.0)
                } else if x < 0.0 {
                    CalcValue::Number(-1.0)
                } else {
                    CalcValue::Number(0.0)
                }
            }
            "EVEN" => number_result(round_away_parity(x, true)),
            "ODD" => number_result(round_away_parity(x, false)),
            "EXP" => number_result(x.exp()),
            "LN" => {
                if x <= 0.0 {
                    CalcValue::Error(CellError::Number)
                } else {
                    number_result(x.ln())
                }
            }
            "LOG10" => {
                if x <= 0.0 {
                    CalcValue::Error(CellError::Number)
                } else {
                    number_result(x.log10())
                }
            }
            "SIN" => number_result(x.sin()),
            "COS" => number_result(x.cos()),
            "TAN" => number_result(x.tan()),
            "ASIN" => {
                if (-1.0..=1.0).contains(&x) {
                    number_result(x.asin())
                } else {
                    CalcValue::Error(CellError::Number)
                }
            }
            "ACOS" => {
                if (-1.0..=1.0).contains(&x) {
                    number_result(x.acos())
                } else {
                    CalcValue::Error(CellError::Number)
                }
            }
            "ATAN" => number_result(x.atan()),
            "DEGREES" => number_result(x.to_degrees()),
            "RADIANS" => number_result(x.to_radians()),
            "FACT" => factorial(x),
            _ => unreachable!("unary math dispatcher validates the function name"),
        };
        Ok(RuntimeValue::Scalar(value))
    }

    fn binary_math(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 2 {
            return Ok(error_value(CellError::Value));
        }
        let first = match scalar_number(self, &call.arguments[0])? {
            Ok(value) => value,
            Err(error) => return Ok(error_value(error)),
        };

        if matches!(call.name.as_str(), "ROUND" | "ROUNDUP" | "ROUNDDOWN") {
            let digits = self.scalar(&call.arguments[1])?;
            if let Some(error) = digits.as_error() {
                return Ok(error_value(error));
            }
            let digits = match strict_integer(&digits) {
                Ok(value @ -308..=308) => value,
                Ok(_) | Err(CellError::Number) => return Ok(error_value(CellError::Number)),
                Err(error) => return Ok(error_value(error)),
            };
            return Ok(RuntimeValue::Scalar(round_decimal(
                first,
                digits,
                call.name.as_str(),
            )));
        }

        let second = match scalar_number(self, &call.arguments[1])? {
            Ok(value) => value,
            Err(error) => return Ok(error_value(error)),
        };

        let value = match call.name.as_str() {
            "MOD" => {
                if second == 0.0 {
                    CalcValue::Error(CellError::DivisionByZero)
                } else {
                    number_result(first - second * (first / second).floor())
                }
            }
            "POWER" => {
                if first == 0.0 && second < 0.0 {
                    CalcValue::Error(CellError::DivisionByZero)
                } else if first < 0.0 && second.fract() != 0.0 {
                    CalcValue::Error(CellError::Number)
                } else {
                    number_result(first.powf(second))
                }
            }
            "CEILING" => {
                if second == 0.0 {
                    CalcValue::Number(0.0)
                } else if first > 0.0 && second < 0.0 {
                    CalcValue::Error(CellError::Number)
                } else {
                    number_result((first / second).ceil() * second)
                }
            }
            "FLOOR" => {
                if second == 0.0 {
                    CalcValue::Error(CellError::DivisionByZero)
                } else if first != 0.0 && (first > 0.0) != (second > 0.0) {
                    CalcValue::Error(CellError::Number)
                } else {
                    number_result((first / second).floor() * second)
                }
            }
            "MROUND" => {
                if second == 0.0 {
                    CalcValue::Number(0.0)
                } else if first != 0.0 && (first > 0.0) != (second > 0.0) {
                    CalcValue::Error(CellError::Number)
                } else {
                    number_result((first / second).round() * second)
                }
            }
            "QUOTIENT" => {
                if second == 0.0 {
                    CalcValue::Error(CellError::DivisionByZero)
                } else {
                    number_result((first / second).trunc())
                }
            }
            "ATAN2" => {
                // Excel parameter order is ATAN2(x_num, y_num).
                if first == 0.0 && second == 0.0 {
                    CalcValue::Error(CellError::DivisionByZero)
                } else {
                    number_result(second.atan2(first))
                }
            }
            "COMBIN" => self.combin(first, second)?,
            "PERMUT" => self.permut(first, second)?,
            _ => unreachable!("binary math dispatcher validates the function name"),
        };
        Ok(RuntimeValue::Scalar(value))
    }

    fn optional_binary_math(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 1 | 2) {
            return Ok(error_value(CellError::Value));
        }
        let first = match scalar_number(self, &call.arguments[0])? {
            Ok(value) => value,
            Err(error) => return Ok(error_value(error)),
        };
        if call.name == "TRUNC" {
            let digits = if call.arguments.len() == 1 {
                0
            } else {
                let raw = self.scalar(&call.arguments[1])?;
                if let Some(error) = raw.as_error() {
                    return Ok(error_value(error));
                }
                match strict_integer(&raw) {
                    Ok(value @ -308..=308) => value,
                    Ok(_) | Err(CellError::Number) => return Ok(error_value(CellError::Number)),
                    Err(error) => return Ok(error_value(error)),
                }
            };
            return Ok(RuntimeValue::Scalar(round_decimal(
                first,
                digits,
                "ROUNDDOWN",
            )));
        }

        // LOG(number[, base])
        let base = if call.arguments.len() == 1 {
            10.0
        } else {
            match scalar_number(self, &call.arguments[1])? {
                Ok(value) => value,
                Err(error) => return Ok(error_value(error)),
            }
        };
        if first <= 0.0 || base <= 0.0 || (base - 1.0).abs() == 0.0 {
            return Ok(error_value(CellError::Number));
        }
        Ok(RuntimeValue::Scalar(number_result(first.log(base))))
    }

    fn ceiling_floor_math(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 1..=3) {
            return Ok(error_value(CellError::Value));
        }
        let number = match scalar_number(self, &call.arguments[0])? {
            Ok(value) => value,
            Err(error) => return Ok(error_value(error)),
        };
        let significance = if call.arguments.len() >= 2 {
            match scalar_number(self, &call.arguments[1])? {
                Ok(value) => value,
                Err(error) => return Ok(error_value(error)),
            }
        } else {
            1.0
        };
        let mode = if call.arguments.len() == 3 {
            match scalar_number(self, &call.arguments[2])? {
                Ok(value) => value,
                Err(error) => return Ok(error_value(error)),
            }
        } else {
            0.0
        };
        if significance == 0.0 || number == 0.0 {
            return Ok(RuntimeValue::Scalar(CalcValue::Number(0.0)));
        }
        let step = significance.abs();
        let is_ceiling = call.name == "CEILING.MATH";
        let result = if number > 0.0 {
            if is_ceiling {
                (number / step).ceil() * step
            } else {
                (number / step).floor() * step
            }
        } else if is_ceiling {
            if mode == 0.0 {
                (number / step).ceil() * step
            } else {
                (number / step).floor() * step
            }
        } else if mode == 0.0 {
            (number / step).floor() * step
        } else {
            (number / step).ceil() * step
        };
        Ok(RuntimeValue::Scalar(number_result(result)))
    }

    fn gcd_lcm(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.is_empty() {
            return Ok(error_value(CellError::Value));
        }
        let numbers = match collect_numeric_args(self, &call.arguments)? {
            Ok(values) => values,
            Err(error) => return Ok(error_value(error)),
        };
        if numbers.is_empty() {
            return Ok(error_value(CellError::Number));
        }
        let mut integers = Vec::with_capacity(numbers.len());
        for value in numbers {
            let truncated = value.trunc();
            if !(0.0..=MAX_EXACT_INT).contains(&truncated) {
                return Ok(error_value(CellError::Number));
            }
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            integers.push(truncated as u128);
        }
        if call.name == "GCD" {
            let mut acc = 0_u128;
            for item in integers {
                self.step()?;
                acc = gcd_u128(acc, item);
            }
            #[allow(clippy::cast_precision_loss)]
            return Ok(RuntimeValue::Scalar(number_result(acc as f64)));
        }

        let mut acc = 1_u128;
        for item in integers {
            self.step()?;
            if item == 0 {
                return Ok(RuntimeValue::Scalar(CalcValue::Number(0.0)));
            }
            let divisor = gcd_u128(acc, item);
            let Some(next) = (acc / divisor).checked_mul(item) else {
                return Ok(error_value(CellError::Number));
            };
            #[allow(clippy::cast_precision_loss)]
            if (next as f64) > MAX_EXACT_INT {
                return Ok(error_value(CellError::Number));
            }
            acc = next;
        }
        #[allow(clippy::cast_precision_loss)]
        Ok(RuntimeValue::Scalar(number_result(acc as f64)))
    }

    fn combin(&mut self, n: f64, k: f64) -> Result<CalcValue, EvaluationError> {
        let (n, k) = match nonneg_pair(n, k) {
            Ok(pair) => pair,
            Err(error) => return Ok(CalcValue::Error(error)),
        };
        if k > n {
            return Ok(CalcValue::Error(CellError::Number));
        }
        let m = k.min(n - k);
        let mut result = 1.0_f64;
        for i in 0..m {
            self.step()?;
            #[allow(clippy::cast_precision_loss)]
            {
                result = result * (n - i) as f64 / (i + 1) as f64;
            }
            if !result.is_finite() {
                return Ok(CalcValue::Error(CellError::Number));
            }
        }
        Ok(number_result(result.round()))
    }

    fn permut(&mut self, n: f64, k: f64) -> Result<CalcValue, EvaluationError> {
        let (n, k) = match nonneg_pair(n, k) {
            Ok(pair) => pair,
            Err(error) => return Ok(CalcValue::Error(error)),
        };
        if k > n {
            return Ok(CalcValue::Error(CellError::Number));
        }
        let mut result = 1.0_f64;
        for i in 0..k {
            self.step()?;
            #[allow(clippy::cast_precision_loss)]
            {
                result *= (n - i) as f64;
            }
            if !result.is_finite() {
                return Ok(CalcValue::Error(CellError::Number));
            }
        }
        Ok(number_result(result))
    }
}

fn nonneg_pair(n: f64, k: f64) -> Result<(u64, u64), CellError> {
    let n = n.trunc();
    let k = k.trunc();
    if !(0.0..=MAX_EXACT_INT).contains(&n) || !(0.0..=MAX_EXACT_INT).contains(&k) {
        return Err(CellError::Number);
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok((n as u64, k as u64))
}

fn factorial(x: f64) -> CalcValue {
    let n = x.trunc();
    if n < 0.0 || !n.is_finite() || n > 170.0 {
        return CalcValue::Error(CellError::Number);
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let count = n as u32;
    let mut product = 1.0_f64;
    for factor in 2..=count {
        product *= f64::from(factor);
    }
    number_result(product)
}

fn round_away_parity(x: f64, even: bool) -> f64 {
    if x == 0.0 {
        return if even { 0.0 } else { 1.0 };
    }
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let mut mag = x.abs().ceil();
    #[allow(clippy::float_cmp)]
    let is_even = (mag % 2.0) == 0.0;
    if is_even != even {
        mag += 1.0;
    }
    sign * mag
}

fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    a
}

/// Rounds the exact binary64 value in decimal-digit space. Scaling by a
/// power of ten in binary64 would round twice and report the rounding of a
/// nearby decimal literal instead of the stored value.
pub(super) fn round_decimal(value: f64, digits: i32, mode: &str) -> CalcValue {
    if !value.is_finite() {
        return CalcValue::Error(CellError::Number);
    }
    let exact = format!("{:.*}", EXACT_FRACTION_DIGITS, value.abs());
    let (integer, fraction) = exact
        .split_once('.')
        .expect("fixed-precision formatting emits a fractional part");
    // Digits kept from the left of the expansion. Negative `digits` can move
    // the rounding place above the leading digit, so pad with zeroes to leave
    // one retained digit for a carry to land in.
    let retained = i64::try_from(integer.len())
        .unwrap_or(i64::MAX)
        .saturating_add(i64::from(digits));
    let padding = usize::try_from(1 - retained).unwrap_or(0);
    let retained = usize::try_from(retained).unwrap_or(0).max(1);
    let mut expansion = vec![b'0'; padding];
    expansion.extend_from_slice(integer.as_bytes());
    expansion.extend_from_slice(fraction.as_bytes());
    let mut point = integer.len() + padding;

    let away_from_zero = match mode {
        "ROUND" => expansion.get(retained).is_some_and(|digit| *digit >= b'5'),
        "ROUNDUP" => expansion[retained..].iter().any(|digit| *digit != b'0'),
        "ROUNDDOWN" => false,
        _ => unreachable!("rounding dispatcher validates the function name"),
    };
    expansion.truncate(retained);
    if away_from_zero {
        carry_one(&mut expansion, &mut point);
    }

    let mut literal = String::with_capacity(expansion.len() + point + 2);
    if value.is_sign_negative() {
        literal.push('-');
    }
    let kept = String::from_utf8(expansion).expect("expansion holds ASCII digits");
    if let Some(fraction) = kept.get(point..) {
        literal.push_str(&kept[..point]);
        if !fraction.is_empty() {
            literal.push('.');
            literal.push_str(fraction);
        }
    } else {
        literal.push_str(&kept);
        for _ in kept.len()..point {
            literal.push('0');
        }
    }
    number_result(
        literal
            .parse::<f64>()
            .expect("rounded literal is decimal syntax"),
    )
}

/// Adds one unit in the last place of a decimal digit string, growing it by a
/// leading digit when the carry runs off the front.
fn carry_one(expansion: &mut Vec<u8>, point: &mut usize) {
    for index in (0..expansion.len()).rev() {
        if expansion[index] == b'9' {
            expansion[index] = b'0';
        } else {
            expansion[index] += 1;
            return;
        }
    }
    expansion.insert(0, b'1');
    *point += 1;
}
