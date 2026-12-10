//! Pure deterministic financial functions (`PMT`, `PV`, `FV`, `NPV`, `IRR`,
//! `NPER`, `RATE`, `SLN`, `DB`).

use super::functions::{collect_numeric_args, error_value, scalar_number};
use super::math::round_decimal;
use super::{
    CalcValue, CellError, EvaluationContext, EvaluationError, Evaluator, FunctionCall,
    RuntimeValue, number_result,
};

const MAX_SOLVER_ITERATIONS: usize = 100;
const SOLVER_TOLERANCE: f64 = 1e-10;

impl<C: EvaluationContext + ?Sized> Evaluator<'_, C> {
    pub(super) fn financial_function(
        &mut self,
        call: &FunctionCall,
    ) -> Result<RuntimeValue, EvaluationError> {
        match call.name.as_str() {
            "PMT" => self.function_pmt(call),
            "PV" => self.function_pv(call),
            "FV" => self.function_fv(call),
            "NPV" => self.function_npv(call),
            "IRR" => self.function_irr(call),
            "NPER" => self.function_nper(call),
            "RATE" => self.function_rate(call),
            "SLN" => self.function_sln(call),
            "DB" => self.function_db(call),
            _ => unreachable!("financial dispatcher validates the function name"),
        }
    }

    fn optional_number(
        &mut self,
        call: &FunctionCall,
        index: usize,
        default: f64,
    ) -> Result<Result<f64, CellError>, EvaluationError> {
        if let Some(argument) = call.arguments.get(index) {
            scalar_number(self, argument)
        } else {
            Ok(Ok(default))
        }
    }

    fn function_pmt(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 3..=5) {
            return Ok(error_value(CellError::Value));
        }
        let rate = match scalar_number(self, &call.arguments[0])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let nper = match scalar_number(self, &call.arguments[1])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let pv = match scalar_number(self, &call.arguments[2])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let fv = match self.optional_number(call, 3, 0.0)? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let pay_type = match self.optional_number(call, 4, 0.0)? {
            Ok(v) => {
                if v == 0.0 {
                    0.0
                } else {
                    1.0
                }
            }
            Err(e) => return Ok(error_value(e)),
        };
        if nper == 0.0 {
            return Ok(error_value(CellError::Number));
        }
        let result = if rate == 0.0 {
            -(pv + fv) / nper
        } else {
            let pvif = (1.0 + rate).powf(nper);
            let denom = (1.0 + rate * pay_type) * (pvif - 1.0);
            if denom == 0.0 {
                return Ok(error_value(CellError::DivisionByZero));
            }
            -rate * (pv * pvif + fv) / denom
        };
        Ok(RuntimeValue::Scalar(number_result(result)))
    }

    fn function_pv(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 3..=5) {
            return Ok(error_value(CellError::Value));
        }
        let rate = match scalar_number(self, &call.arguments[0])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let nper = match scalar_number(self, &call.arguments[1])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let pmt = match scalar_number(self, &call.arguments[2])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let fv = match self.optional_number(call, 3, 0.0)? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let pay_type = match self.optional_number(call, 4, 0.0)? {
            Ok(v) => {
                if v == 0.0 {
                    0.0
                } else {
                    1.0
                }
            }
            Err(e) => return Ok(error_value(e)),
        };
        let result = if rate == 0.0 {
            -(pmt * nper + fv)
        } else {
            let pvif = (1.0 + rate).powf(nper);
            if pvif == 0.0 {
                return Ok(error_value(CellError::DivisionByZero));
            }
            -(fv + pmt * (1.0 + rate * pay_type) * (pvif - 1.0) / rate) / pvif
        };
        Ok(RuntimeValue::Scalar(number_result(result)))
    }

    fn function_fv(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 3..=5) {
            return Ok(error_value(CellError::Value));
        }
        let rate = match scalar_number(self, &call.arguments[0])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let nper = match scalar_number(self, &call.arguments[1])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let pmt = match scalar_number(self, &call.arguments[2])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let pv = match self.optional_number(call, 3, 0.0)? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let pay_type = match self.optional_number(call, 4, 0.0)? {
            Ok(v) => {
                if v == 0.0 {
                    0.0
                } else {
                    1.0
                }
            }
            Err(e) => return Ok(error_value(e)),
        };
        let result = if rate == 0.0 {
            -(pv + pmt * nper)
        } else {
            let pvif = (1.0 + rate).powf(nper);
            -(pv * pvif + pmt * (1.0 + rate * pay_type) * (pvif - 1.0) / rate)
        };
        Ok(RuntimeValue::Scalar(number_result(result)))
    }

    fn function_npv(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() < 2 {
            return Ok(error_value(CellError::Value));
        }
        let rate = match scalar_number(self, &call.arguments[0])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        if (1.0 + rate) == 0.0 {
            return Ok(error_value(CellError::DivisionByZero));
        }
        let cashflows = match collect_numeric_args(self, &call.arguments[1..])? {
            Ok(values) => values,
            Err(error) => return Ok(error_value(error)),
        };
        let mut total = 0.0_f64;
        let factor = 1.0 + rate;
        let mut discount = factor;
        for cf in cashflows {
            self.step()?;
            total += cf / discount;
            if !total.is_finite() {
                return Ok(error_value(CellError::Number));
            }
            discount *= factor;
            if !discount.is_finite() {
                break;
            }
        }
        Ok(RuntimeValue::Scalar(number_result(total)))
    }

    fn function_irr(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 1 | 2) {
            return Ok(error_value(CellError::Value));
        }
        let cashflows = match collect_numeric_args(self, &call.arguments[..1])? {
            Ok(values) => values,
            Err(error) => return Ok(error_value(error)),
        };
        let guess = match self.optional_number(call, 1, 0.1)? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let has_positive = cashflows.iter().any(|&v| v > 0.0);
        let has_negative = cashflows.iter().any(|&v| v < 0.0);
        if !has_positive || !has_negative {
            return Ok(error_value(CellError::Number));
        }

        let mut rate = guess;
        for _ in 0..MAX_SOLVER_ITERATIONS {
            self.step()?;
            if rate <= -1.0 {
                return Ok(error_value(CellError::Number));
            }
            let (npv, d_npv) = irr_npv_and_derivative(&cashflows, rate);
            if !npv.is_finite() || !d_npv.is_finite() {
                return Ok(error_value(CellError::Number));
            }
            if npv.abs() < SOLVER_TOLERANCE {
                return Ok(RuntimeValue::Scalar(number_result(rate)));
            }
            if d_npv.abs() < 1e-15 {
                return Ok(error_value(CellError::Number));
            }
            let next = rate - npv / d_npv;
            if (next - rate).abs() < SOLVER_TOLERANCE {
                return Ok(RuntimeValue::Scalar(number_result(next)));
            }
            rate = next;
        }
        Ok(error_value(CellError::Number))
    }

    fn function_nper(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 3..=5) {
            return Ok(error_value(CellError::Value));
        }
        let rate = match scalar_number(self, &call.arguments[0])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let pmt = match scalar_number(self, &call.arguments[1])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let pv = match scalar_number(self, &call.arguments[2])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let fv = match self.optional_number(call, 3, 0.0)? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let pay_type = match self.optional_number(call, 4, 0.0)? {
            Ok(v) => {
                if v == 0.0 {
                    0.0
                } else {
                    1.0
                }
            }
            Err(e) => return Ok(error_value(e)),
        };
        if rate == 0.0 {
            if pmt == 0.0 {
                return Ok(error_value(CellError::DivisionByZero));
            }
            return Ok(RuntimeValue::Scalar(number_result(-(pv + fv) / pmt)));
        }
        if rate <= -1.0 {
            return Ok(error_value(CellError::Number));
        }
        let c = pmt * (1.0 + rate * pay_type) / rate;
        let ratio = (c - fv) / (pv + c);
        if !ratio.is_finite() || ratio <= 0.0 {
            return Ok(error_value(CellError::Number));
        }
        Ok(RuntimeValue::Scalar(number_result(
            ratio.ln() / (1.0 + rate).ln(),
        )))
    }

    fn function_rate(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 3..=6) {
            return Ok(error_value(CellError::Value));
        }
        let nper = match scalar_number(self, &call.arguments[0])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let pmt = match scalar_number(self, &call.arguments[1])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let pv = match scalar_number(self, &call.arguments[2])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let fv = match self.optional_number(call, 3, 0.0)? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let pay_type = match self.optional_number(call, 4, 0.0)? {
            Ok(v) => {
                if v == 0.0 {
                    0.0
                } else {
                    1.0
                }
            }
            Err(e) => return Ok(error_value(e)),
        };
        let guess = match self.optional_number(call, 5, 0.1)? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        if nper <= 0.0 {
            return Ok(error_value(CellError::Number));
        }

        let mut rate = guess;
        for _ in 0..MAX_SOLVER_ITERATIONS {
            self.step()?;
            if rate <= -1.0 {
                return Ok(error_value(CellError::Number));
            }
            let (f, df) = rate_residual_and_derivative(rate, nper, pmt, pv, fv, pay_type);
            if !f.is_finite() || !df.is_finite() {
                return Ok(error_value(CellError::Number));
            }
            if f.abs() < SOLVER_TOLERANCE {
                return Ok(RuntimeValue::Scalar(number_result(rate)));
            }
            if df.abs() < 1e-15 {
                return Ok(error_value(CellError::Number));
            }
            let next = rate - f / df;
            if (next - rate).abs() < SOLVER_TOLERANCE {
                return Ok(RuntimeValue::Scalar(number_result(next)));
            }
            rate = next;
        }
        Ok(error_value(CellError::Number))
    }

    fn function_sln(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if call.arguments.len() != 3 {
            return Ok(error_value(CellError::Value));
        }
        let cost = match scalar_number(self, &call.arguments[0])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let salvage = match scalar_number(self, &call.arguments[1])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let life = match scalar_number(self, &call.arguments[2])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        if life == 0.0 {
            return Ok(error_value(CellError::DivisionByZero));
        }
        Ok(RuntimeValue::Scalar(number_result((cost - salvage) / life)))
    }

    fn function_db(&mut self, call: &FunctionCall) -> Result<RuntimeValue, EvaluationError> {
        if !matches!(call.arguments.len(), 4 | 5) {
            return Ok(error_value(CellError::Value));
        }
        let cost = match scalar_number(self, &call.arguments[0])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let salvage = match scalar_number(self, &call.arguments[1])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let life = match scalar_number(self, &call.arguments[2])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let period = match scalar_number(self, &call.arguments[3])? {
            Ok(v) => v,
            Err(e) => return Ok(error_value(e)),
        };
        let month = match self.optional_number(call, 4, 12.0)? {
            Ok(v) => v.trunc(),
            Err(e) => return Ok(error_value(e)),
        };

        let period_int = period.trunc();
        let life_int = life.trunc();
        let max_period = if month < 12.0 {
            life_int + 1.0
        } else {
            life_int
        };
        if cost < 0.0
            || salvage < 0.0
            || life <= 0.0
            || period_int < 1.0
            || period_int > max_period
            || !(1.0..=12.0).contains(&month)
        {
            return Ok(error_value(CellError::Number));
        }
        if cost == 0.0 {
            return Ok(RuntimeValue::Scalar(CalcValue::Number(0.0)));
        }

        let raw_rate = 1.0 - (salvage / cost).powf(1.0 / life);
        let rate = match round_decimal(raw_rate, 3, "ROUND") {
            CalcValue::Number(rounded) => rounded,
            other => return Ok(RuntimeValue::Scalar(other)),
        };

        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let target_period = period_int as u64;
        if target_period > 1_000_000 {
            return Ok(error_value(CellError::Number));
        }
        let mut total = cost * rate * month / 12.0;
        if target_period == 1 {
            return Ok(RuntimeValue::Scalar(number_result(total)));
        }
        let mut depreciation = total;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let life_u64 = life_int as u64;
        for step_period in 2..=target_period {
            self.step()?;
            if step_period > life_u64 {
                depreciation = (cost - total) * rate * (12.0 - month) / 12.0;
            } else {
                depreciation = (cost - total) * rate;
            }
            total += depreciation;
        }
        Ok(RuntimeValue::Scalar(number_result(depreciation)))
    }
}

fn irr_npv_and_derivative(cashflows: &[f64], rate: f64) -> (f64, f64) {
    let mut npv = 0.0_f64;
    let mut d_npv = 0.0_f64;
    let base = 1.0 + rate;
    for (index, &cf) in cashflows.iter().enumerate() {
        #[allow(clippy::cast_precision_loss)]
        let t = index as f64;
        let denom = base.powf(t);
        npv += cf / denom;
        if index > 0 {
            d_npv -= t * cf / (denom * base);
        }
    }
    (npv, d_npv)
}

fn rate_residual_and_derivative(
    rate: f64,
    nper: f64,
    pmt: f64,
    pv: f64,
    fv: f64,
    pay_type: f64,
) -> (f64, f64) {
    if rate.abs() < 1e-12 {
        let f = pv + pmt * nper + fv;
        let df = pv * nper + pmt * nper * (nper - 1.0) / 2.0 + pmt * nper * pay_type;
        return (f, df);
    }
    let y = (1.0 + rate).powf(nper);
    let dy = nper * (1.0 + rate).powf(nper - 1.0);
    let a = (y - 1.0) / rate;
    let da = (dy * rate - (y - 1.0)) / (rate * rate);
    let f = pv * y + pmt * (1.0 + rate * pay_type) * a + fv;
    let df = pv * dy + pmt * (pay_type * a + (1.0 + rate * pay_type) * da);
    (f, df)
}
