//! Canonical encoding for one edited Markdown-table cell.

use marksheet_model::Value;

use crate::csv::{EncodeError, encode_scalar};

/// Encodes one semantic value as a Markdown-table token.
///
/// The result contains no padding, border, or structural delimiter. Only the
/// table transport escapes are introduced; inline Markdown remains literal.
///
/// # Errors
///
/// Returns an error when the scalar cannot be represented without changing
/// its value or the selected source form.
pub fn encode_field(value: &Value, protect_header_form: bool) -> Result<Vec<u8>, EncodeError> {
    let mut scalar = encode_scalar(value)?;
    if scalar.contains('\n') || scalar.contains('\r') {
        return Err(EncodeError::MarkdownLineBreak);
    }
    if matches!(scalar.as_bytes().first(), Some(b' ' | b'\t'))
        || matches!(scalar.as_bytes().last(), Some(b' ' | b'\t'))
    {
        return Err(EncodeError::MarkdownEdgeWhitespace);
    }
    if protect_header_form && contains_qualified_aligned_delimiter(&scalar) {
        return Err(EncodeError::MarkdownAlignedSignature);
    }
    if protect_header_form && (scalar.starts_with("#!marksheet") || scalar.starts_with('\u{feff}'))
    {
        scalar.insert(0, '\'');
    }

    let mut encoded = Vec::with_capacity(scalar.len());
    for byte in scalar.bytes() {
        if matches!(byte, b'\\' | b'|') {
            encoded.push(b'\\');
        }
        encoded.push(byte);
    }
    Ok(encoded)
}

fn contains_qualified_aligned_delimiter(value: &str) -> bool {
    const DELIMITER: &[u8] = &[0xe2, 0x94, 0x82];
    let bytes = value.as_bytes();
    let mut offset = 0;
    while offset + DELIMITER.len() <= bytes.len() {
        if bytes[offset..].starts_with(DELIMITER)
            && (offset == 0 || matches!(bytes[offset - 1], b' ' | b'\t'))
            && (offset + DELIMITER.len() == bytes.len()
                || matches!(bytes[offset + DELIMITER.len()], b' ' | b'\t'))
        {
            return true;
        }
        offset += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_only_structural_bytes_and_guards_byte_zero_markers() {
        assert_eq!(
            encode_field(&Value::Text("C:\\tmp|x".to_owned()), false).unwrap(),
            b"C:\\\\tmp\\|x"
        );
        assert_eq!(
            encode_field(&Value::Text("#!marksheet 0.1".to_owned()), true).unwrap(),
            b"'#!marksheet 0.1"
        );
    }

    #[test]
    fn rejects_values_without_a_markdown_cell_transport() {
        assert_eq!(
            encode_field(&Value::Text(" padded".to_owned()), false),
            Err(EncodeError::MarkdownEdgeWhitespace)
        );
        assert_eq!(
            encode_field(&Value::Text("line\nbreak".to_owned()), false),
            Err(EncodeError::MarkdownLineBreak)
        );
        assert_eq!(
            encode_field(&Value::Text("A │ B".to_owned()), true),
            Err(EncodeError::MarkdownAlignedSignature)
        );
    }
}
