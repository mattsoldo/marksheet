//! Pure deterministic calendar date functions (no volatile clocks or system
//! timezones).

use std::collections::BTreeSet;

use time::{Date, Duration, Month, Weekday};

use super::criteria::parse_iso_date;
use super::functions::error_value;
use super::{
    CalcValue, CellError, EvaluationContext, EvaluationError, Evaluator, FunctionCall,
    RuntimeValue, number_result, strict_integer, text_coercion,
};

impl<C: EvaluationContext + ?Sized> Evaluator<'_, C> {
    pub(super) fn date_function(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        match call.name.as_str() {
            "DATE" => self.function_date(call),
            "YEAR" | "MONTH" | "DAY" | "ISOWEEKNUM" => self.date_component(call),
            "DAYS" => self.function_days(call),
            "DATEDIF" => self.function_datedif(call),
            "EDATE" => self.function_edate_eomonth(call, false),
            "EOMONTH" => self.function_edate_eomonth(call, true),
            "WEEKDAY" => self.function_weekday(call),
            "WEEKNUM" => self.function_weeknum(call),
            "NETWORKDAYS" => self.function_networkdays(call),
            "WORKDAY" => self.function_workday(call),
            "DATEVALUE" => self.function_datevalue(call),
            _ => unreachable!("date dispatcher validates the function name"),
        }
    }

    fn scalar_date(
        &mut self,
        expr: &crate::formula::Expr,
    ) -> Result<Result<Date, CellError>, EvaluationError> {
        let value = self.scalar(expr)?;
        if let Some(error) = value.as_error() {
            return Ok(Err(error));
        }
        Ok(extract_date(&value))
    }

    fn function_date(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 3 {
            return Ok(error_value(CellError::Value));
        }
        let mut components = [0_i32; 3];
        for (target, argument) in components.iter_mut().zip(&call.arguments) {
            let value = self.scalar(argument)?;
            if let Some(error) = value.as_error() {
                return Ok(error_value(error));
            }
            *target = match strict_integer(&value) {
                Ok(value) => value,
                Err(error) => return Ok(error_value(error)),
            };
        }
        let [year, month, day] = components;
        let date = u8::try_from(month)
            .ok()
            .and_then(|month| Month::try_from(month).ok())
            .and_then(|month| {
                u8::try_from(day)
                    .ok()
                    .and_then(|day| Date::from_calendar_date(year, month, day).ok())
            });
        Ok(RuntimeValue::Scalar(match date {
            Some(date) if (1..=9999).contains(&year) => CalcValue::Date(date),
            _ => CalcValue::Error(CellError::Number),
        }))
    }

    fn date_component(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 1 {
            return Ok(error_value(CellError::Value));
        }
        let date = match self.scalar_date(&call.arguments[0])? {
            Ok(d) => d,
            Err(e) => return Ok(error_value(e)),
        };
        let component = match call.name.as_str() {
            "YEAR" => date.year(),
            "MONTH" => i32::from(u8::from(date.month())),
            "DAY" => i32::from(date.day()),
            "ISOWEEKNUM" => i32::from(date.iso_week()),
            _ => unreachable!("date component dispatcher validates the function name"),
        };
        Ok(RuntimeValue::Scalar(CalcValue::Number(f64::from(
            component,
        ))))
    }

    fn function_days(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 2 {
            return Ok(error_value(CellError::Value));
        }
        let end = match self.scalar_date(&call.arguments[0])? {
            Ok(d) => d,
            Err(e) => return Ok(error_value(e)),
        };
        let start = match self.scalar_date(&call.arguments[1])? {
            Ok(d) => d,
            Err(e) => return Ok(error_value(e)),
        };
        #[allow(clippy::cast_precision_loss)]
        Ok(RuntimeValue::Scalar(number_result(
            (end - start).whole_days() as f64,
        )))
    }

    fn function_datedif(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 3 {
            return Ok(error_value(CellError::Value));
        }
        let start = match self.scalar_date(&call.arguments[0])? {
            Ok(d) => d,
            Err(e) => return Ok(error_value(e)),
        };
        let end = match self.scalar_date(&call.arguments[1])? {
            Ok(d) => d,
            Err(e) => return Ok(error_value(e)),
        };
        let unit_raw = self.scalar(&call.arguments[2])?;
        let unit = match text_coercion(&unit_raw) {
            Ok(v) => v.to_ascii_uppercase(),
            Err(e) => return Ok(error_value(e)),
        };
        if start > end {
            return Ok(error_value(CellError::Number));
        }

        let result: i64 = match unit.as_str() {
            "D" => (end - start).whole_days(),
            "Y" => complete_years(start, end),
            "M" => complete_months(start, end),
            "YM" => complete_months(start, end) % 12,
            "YD" => {
                let years = complete_years(start, end);
                #[allow(clippy::cast_possible_truncation)]
                let shifted_year = start.year() + years as i32;
                let clamped_day = start.day().min(days_in_month(shifted_year, start.month()));
                let Some(anniversary) =
                    Date::from_calendar_date(shifted_year, start.month(), clamped_day).ok()
                else {
                    return Ok(error_value(CellError::Number));
                };
                (end - anniversary).whole_days()
            }
            "MD" => {
                if end.day() >= start.day() {
                    i64::from(end.day() - start.day())
                } else {
                    let (prev_year, prev_month) = previous_month(end.year(), end.month());
                    let prev_days = days_in_month(prev_year, prev_month);
                    i64::from(prev_days.saturating_sub(start.day())) + i64::from(end.day())
                }
            }
            _ => return Ok(error_value(CellError::Number)),
        };
        #[allow(clippy::cast_precision_loss)]
        Ok(RuntimeValue::Scalar(number_result(result as f64)))
    }

    fn function_edate_eomonth(
        &mut self,
        call: &FunctionCall,
        end_of_month: bool,
    ) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 2 {
            return Ok(error_value(CellError::Value));
        }
        let start = match self.scalar_date(&call.arguments[0])? {
            Ok(d) => d,
            Err(e) => return Ok(error_value(e)),
        };
        let months_raw = self.scalar(&call.arguments[1])?;
        if let Some(error) = months_raw.as_error() {
            return Ok(error_value(error));
        }
        let months = match strict_integer(&months_raw) {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };

        let total_months = i64::from(start.year()) * 12
            + i64::from(u8::from(start.month()) - 1)
            + i64::from(months);
        let year = total_months.div_euclid(12);
        let month_zero = total_months.rem_euclid(12);
        if !(1..=9999).contains(&year) {
            return Ok(error_value(CellError::Number));
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let year_i32 = year as i32;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let month = Month::try_from((month_zero + 1) as u8).expect("month 1..=12");
        let max_day = days_in_month(year_i32, month);
        let day = if end_of_month {
            max_day
        } else {
            start.day().min(max_day)
        };
        match Date::from_calendar_date(year_i32, month, day) {
            Ok(date) => Ok(RuntimeValue::Scalar(CalcValue::Date(date))),
            Err(_) => Ok(error_value(CellError::Number)),
        }
    }

    fn function_weekday(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 1 | 2) {
            return Ok(error_value(CellError::Value));
        }
        let date = match self.scalar_date(&call.arguments[0])? {
            Ok(d) => d,
            Err(e) => return Ok(error_value(e)),
        };
        let return_type = if call.arguments.len() == 2 {
            let raw = self.scalar(&call.arguments[1])?;
            if let Some(error) = raw.as_error() {
                return Ok(error_value(error));
            }
            match strict_integer(&raw) {
                Ok(v) => v,
                Err(e) => return Ok(error_value(e)),
            }
        } else {
            1
        };

        let mon0 = i32::from(date.weekday().number_days_from_monday()); // Mon=0..Sun=6
        let value = match return_type {
            1 | 17 => (mon0 + 1) % 7 + 1, // Sun=1..Sat=7
            2 | 11 => mon0 + 1,           // Mon=1..Sun=7
            3 => mon0,                    // Mon=0..Sun=6
            12 => (mon0 + 6) % 7 + 1,     // Tue=1..Mon=7
            13 => (mon0 + 5) % 7 + 1,     // Wed=1..Tue=7
            14 => (mon0 + 4) % 7 + 1,     // Thu=1..Wed=7
            15 => (mon0 + 3) % 7 + 1,     // Fri=1..Thu=7
            16 => (mon0 + 2) % 7 + 1,     // Sat=1..Fri=7
            _ => return Ok(error_value(CellError::Number)),
        };
        Ok(RuntimeValue::Scalar(CalcValue::Number(f64::from(value))))
    }

    fn function_weeknum(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 1 | 2) {
            return Ok(error_value(CellError::Value));
        }
        let date = match self.scalar_date(&call.arguments[0])? {
            Ok(d) => d,
            Err(e) => return Ok(error_value(e)),
        };
        let return_type = if call.arguments.len() == 2 {
            let raw = self.scalar(&call.arguments[1])?;
            if let Some(error) = raw.as_error() {
                return Ok(error_value(error));
            }
            match strict_integer(&raw) {
                Ok(v) => v,
                Err(e) => return Ok(error_value(e)),
            }
        } else {
            1
        };

        if return_type == 21 {
            return Ok(RuntimeValue::Scalar(CalcValue::Number(f64::from(
                date.iso_week(),
            ))));
        }

        // Weekday offset (Mon=0..Sun=6) for day 1 of the week:
        let week_start_mon0 = match return_type {
            1 | 17 => 6, // Sunday
            2 | 11 => 0, // Monday
            12 => 1,     // Tuesday
            13 => 2,     // Wednesday
            14 => 3,     // Thursday
            15 => 4,     // Friday
            16 => 5,     // Saturday
            _ => return Ok(error_value(CellError::Number)),
        };
        let jan1 = Date::from_calendar_date(date.year(), Month::January, 1).expect("Jan 1 valid");
        let jan1_offset =
            (i32::from(jan1.weekday().number_days_from_monday()) - week_start_mon0).rem_euclid(7);
        let ordinal0 = i32::from(date.ordinal() - 1);
        let week = (ordinal0 + jan1_offset) / 7 + 1;
        Ok(RuntimeValue::Scalar(CalcValue::Number(f64::from(week))))
    }

    fn collect_holidays(
        &mut self,
        expr: &crate::formula::Expr,
    ) -> Result<Result<BTreeSet<Date>, CellError>, EvaluationError> {
        let mut holidays = BTreeSet::new();
        match self.expression(expr)? {
            RuntimeValue::Scalar(CalcValue::Blank) => {}
            RuntimeValue::Scalar(scalar) => match extract_date(&scalar) {
                Ok(date) => {
                    holidays.insert(date);
                }
                Err(error) => return Ok(Err(error)),
            },
            RuntimeValue::Range(range) => {
                for cell in range.values() {
                    self.range_cell()?;
                    match cell {
                        CalcValue::Blank => {}
                        other => match extract_date(other) {
                            Ok(date) => {
                                holidays.insert(date);
                            }
                            Err(error) => return Ok(Err(error)),
                        },
                    }
                }
            }
        }
        Ok(Ok(holidays))
    }

    fn function_networkdays(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 2 | 3) {
            return Ok(error_value(CellError::Value));
        }
        let start = match self.scalar_date(&call.arguments[0])? {
            Ok(d) => d,
            Err(e) => return Ok(error_value(e)),
        };
        let end = match self.scalar_date(&call.arguments[1])? {
            Ok(d) => d,
            Err(e) => return Ok(error_value(e)),
        };
        let holidays = if call.arguments.len() == 3 {
            match self.collect_holidays(&call.arguments[2])? {
                Ok(h) => h,
                Err(e) => return Ok(error_value(e)),
            }
        } else {
            BTreeSet::new()
        };

        let (lo, hi, sign) = if start <= end {
            (start, end, 1_i64)
        } else {
            (end, start, -1_i64)
        };
        let mut count = weekdays_inclusive(lo, hi);
        for holiday in holidays {
            if holiday >= lo && holiday <= hi && is_weekday(holiday) {
                count -= 1;
            }
        }
        #[allow(clippy::cast_precision_loss)]
        Ok(RuntimeValue::Scalar(number_result((count * sign) as f64)))
    }

    fn function_workday(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 2 | 3) {
            return Ok(error_value(CellError::Value));
        }
        let start = match self.scalar_date(&call.arguments[0])? {
            Ok(d) => d,
            Err(e) => return Ok(error_value(e)),
        };
        let days_raw = self.scalar(&call.arguments[1])?;
        if let Some(error) = days_raw.as_error() {
            return Ok(error_value(error));
        }
        let days = match strict_integer(&days_raw) {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let holidays = if call.arguments.len() == 3 {
            match self.collect_holidays(&call.arguments[2])? {
                Ok(h) => h,
                Err(e) => return Ok(error_value(e)),
            }
        } else {
            BTreeSet::new()
        };

        if days == 0 {
            return Ok(RuntimeValue::Scalar(CalcValue::Date(start)));
        }

        let step = if days > 0 { 1_i64 } else { -1_i64 };
        let mut remaining = i64::from(days).abs();
        let mut current = start;

        // Fast jump over full weeks when no holidays interfere in the span.
        // Using `(remaining - 1) / 5` always leaves 1..=5 workdays for the
        // tail walk so the result is guaranteed to land on a weekday even when
        // `start` is a Saturday or Sunday.
        if holidays.is_empty() && remaining > 5 {
            let full_weeks = (remaining - 1) / 5;
            let Some(next) = current.checked_add(Duration::days(full_weeks * 7 * step)) else {
                return Ok(error_value(CellError::Number));
            };
            if !(1..=9999).contains(&next.year()) {
                return Ok(error_value(CellError::Number));
            }
            current = next;
            remaining -= full_weeks * 5;
        }

        // Step remaining days one-by-one (or across holiday-bearing spans),
        // jumping week chunks outside holiday bounds to stay fast and bounded.
        while remaining > 0 {
            self.step()?;
            let Some(next) = current.checked_add(Duration::days(step)) else {
                return Ok(error_value(CellError::Number));
            };
            if !(1..=9999).contains(&next.year()) {
                return Ok(error_value(CellError::Number));
            }
            current = next;
            if is_weekday(current) && !holidays.contains(&current) {
                remaining -= 1;
            }
        }
        Ok(RuntimeValue::Scalar(CalcValue::Date(current)))
    }

    fn function_datevalue(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 1 {
            return Ok(error_value(CellError::Value));
        }
        let raw = self.scalar(&call.arguments[0])?;
        if let Some(error) = raw.as_error() {
            return Ok(error_value(error));
        }
        let CalcValue::Text(text) = raw else {
            return Ok(error_value(CellError::Value));
        };
        match parse_iso_date(&text) {
            Some(date) => Ok(RuntimeValue::Scalar(CalcValue::Date(date))),
            None => Ok(error_value(CellError::Value)),
        }
    }
}

fn extract_date(value: &CalcValue) -> Result<Date, CellError> {
    match value {
        CalcValue::Date(date) => Ok(*date),
        CalcValue::DateTime(dt) => Ok(dt.date()),
        CalcValue::Error(error) => Err(*error),
        _ => Err(CellError::Value),
    }
}

fn is_weekday(date: Date) -> bool {
    !matches!(date.weekday(), Weekday::Saturday | Weekday::Sunday)
}

fn weekdays_inclusive(lo: Date, hi: Date) -> i64 {
    let total_days = (hi - lo).whole_days() + 1;
    let full_weeks = total_days / 7;
    let remainder = total_days % 7;
    let mut count = full_weeks * 5;
    let start_day = i64::from(lo.weekday().number_days_from_monday());
    for offset in 0..remainder {
        if (start_day + offset) % 7 < 5 {
            count += 1;
        }
    }
    count
}

fn complete_years(start: Date, end: Date) -> i64 {
    let mut years = i64::from(end.year()) - i64::from(start.year());
    if (u8::from(end.month()), end.day()) < (u8::from(start.month()), start.day()) {
        years -= 1;
    }
    years.max(0)
}

fn complete_months(start: Date, end: Date) -> i64 {
    let mut months = (i64::from(end.year()) - i64::from(start.year())) * 12
        + (i64::from(u8::from(end.month())) - i64::from(u8::from(start.month())));
    if end.day() < start.day() {
        months -= 1;
    }
    months.max(0)
}

fn previous_month(year: i32, month: Month) -> (i32, Month) {
    let m = u8::from(month);
    if m == 1 {
        (year - 1, Month::December)
    } else {
        (year, Month::try_from(m - 1).expect("month 1..=11"))
    }
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i32, month: Month) -> u8 {
    match month {
        Month::January
        | Month::March
        | Month::May
        | Month::July
        | Month::August
        | Month::October
        | Month::December => 31,
        Month::April | Month::June | Month::September | Month::November => 30,
        Month::February => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
    }
}
