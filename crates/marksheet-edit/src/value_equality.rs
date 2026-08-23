//! Exact typed-value equality for authored scalars.
//!
//! SPEC section 13.3 compares values of the same type exactly: `DateTime`
//! equality compares both the represented instant and the stored UTC offset,
//! so two spellings of one instant are unequal, and numbers are binary64
//! values whose distinct representations have distinct canonical spellings
//! (`-0` and `0` per section 11.1). `Value`'s derived `PartialEq` honors
//! neither rule: `time::OffsetDateTime` compares instants alone, and `f64`
//! equality folds `-0.0` into `0.0` while denying every NaN equality with
//! itself.
//!
//! Every edit-layer decision that asks whether a cell still holds the same
//! authored value uses this predicate rather than `==`: no-op detection when
//! planning a `SetCell`, and the semantic preconditions guarding a rebase.

use marksheet_model::Value;

/// Compares two authored scalars by exact typed value.
pub(crate) fn values_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        // Compared by representation, so `-0` stays distinct from `0` and a
        // NaN stays equal to itself. Reflexivity matters wherever a captured
        // value is rechecked against the value it was captured from.
        (Value::Number(left), Value::Number(right)) => left.to_bits() == right.to_bits(),
        // The stored offset is part of a DateTime's exact typed value, so the
        // same instant spelled under a different offset is a real edit.
        (Value::DateTime(left), Value::DateTime(right)) => {
            left == right && left.offset() == right.offset()
        }
        _ => left == right,
    }
}

#[cfg(test)]
mod tests {
    use super::values_equal;

    use marksheet_model::Value;
    use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

    #[test]
    fn numbers_compare_by_binary64_representation() {
        assert!(values_equal(
            &Value::Number(f64::NAN),
            &Value::Number(f64::NAN)
        ));
        assert!(!values_equal(&Value::Number(-0.0), &Value::Number(0.0)));
        assert!(values_equal(&Value::Number(1.5), &Value::Number(1.5)));
    }

    #[test]
    fn datetimes_compare_by_instant_and_stored_offset() {
        let utc = OffsetDateTime::parse("2026-08-16T14:30:00Z", &Rfc3339).expect("valid datetime");
        let shifted = utc.to_offset(UtcOffset::from_hms(-4, 0, 0).expect("valid offset"));
        assert_eq!(utc, shifted, "time compares instants");

        assert!(!values_equal(
            &Value::DateTime(utc),
            &Value::DateTime(shifted)
        ));
        assert!(values_equal(&Value::DateTime(utc), &Value::DateTime(utc)));
    }

    #[test]
    fn other_variants_keep_their_derived_comparison() {
        assert!(values_equal(&Value::Blank, &Value::Blank));
        assert!(!values_equal(&Value::Blank, &Value::Text(String::new())));
        assert!(!values_equal(&Value::Number(1.0), &Value::Boolean(true)));
    }
}
