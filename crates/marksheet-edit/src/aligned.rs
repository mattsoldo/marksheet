//! Canonical encoding for one edited aligned-grid cell.

use marksheet_model::Value;

use crate::csv::{EncodeError, encode_scalar, encode_text};

/// Encodes a semantic value as one aligned-grid token.
///
/// The result contains neither surrounding padding nor a `│` delimiter.
/// JSON quoting is transport syntax only: reparsing the decoded spelling still
/// applies the ordinary Marksheet scalar rules.
///
/// # Errors
///
/// Returns an error when the value has no portable Marksheet scalar spelling.
pub fn encode_field(value: &Value, protect_source_form: bool) -> Result<Vec<u8>, EncodeError> {
    let scalar = match value {
        // Unlike CSV, aligned JSON transport can represent a carriage return
        // without placing a bare CR byte in the document.
        Value::Text(text) => encode_text(text),
        value => encode_scalar(value)?,
    };
    let must_quote = protect_source_form
        && (scalar.contains(',')
            || scalar.starts_with("#!marksheet")
            || scalar.starts_with('\u{feff}'));
    if must_quote || aligned_token_requires_quotes(&scalar) {
        Ok(quote_json_string(&scalar))
    } else {
        Ok(scalar.into_bytes())
    }
}

fn aligned_token_requires_quotes(value: &str) -> bool {
    matches!(value.chars().next(), Some(' ' | '\t' | '"'))
        || matches!(value.chars().next_back(), Some(' ' | '\t'))
        || value.contains('│')
        || value.chars().any(char::is_control)
}

fn quote_json_string(value: &str) -> Vec<u8> {
    let mut output = Vec::with_capacity(value.len() + 2);
    output.push(b'"');
    for character in value.chars() {
        match character {
            '"' => output.extend_from_slice(br#"\""#),
            '\\' => output.extend_from_slice(br"\\"),
            '\u{08}' => output.extend_from_slice(br"\b"),
            '\u{0c}' => output.extend_from_slice(br"\f"),
            '\n' => output.extend_from_slice(br"\n"),
            '\r' => output.extend_from_slice(br"\r"),
            '\t' => output.extend_from_slice(br"\t"),
            control if control.is_control() => {
                let escaped = format!("\\u{:04x}", u32::from(control));
                output.extend_from_slice(escaped.as_bytes());
            }
            character => {
                let mut encoded = [0; 4];
                output.extend_from_slice(character.encode_utf8(&mut encoded).as_bytes());
            }
        }
    }
    output.push(b'"');
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_layout_sensitive_and_profile_sensitive_tokens() {
        assert_eq!(
            encode_field(&Value::Text("a │ b".to_owned()), false).unwrap(),
            "\"a │ b\"".as_bytes()
        );
        assert_eq!(
            encode_field(&Value::Text(" padded ".to_owned()), false).unwrap(),
            b"\" padded \""
        );
        assert_eq!(
            encode_field(&Value::Text("#!marksheet 0.1".to_owned()), true).unwrap(),
            b"\"#!marksheet 0.1\""
        );
        assert_eq!(
            encode_field(&Value::Text("Last, First".to_owned()), true).unwrap(),
            b"\"Last, First\""
        );
    }

    #[test]
    fn json_escapes_controls_but_retains_unicode() {
        assert_eq!(
            quote_json_string("line\n\t☕"),
            "\"line\\n\\t☕\"".as_bytes()
        );
        assert_eq!(
            encode_field(&Value::Text("line\rreturn".to_owned()), false).unwrap(),
            b"\"line\\rreturn\""
        );
    }
}
