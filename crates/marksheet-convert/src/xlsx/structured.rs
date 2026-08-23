//! XLSX's structured-reference selector spelling is not Marksheet's spelling.
//!
//! Excel escapes apostrophes, brackets, number signs, and at signs with an
//! apostrophe. Marksheet only doubles a closing bracket. Decode a complete
//! Excel selector before rendering it into portable source so a quoted Excel
//! column never changes into a Marksheet region or current-row selector.

use std::fmt;

use marksheet_calc::formula::{StructuredReference, TableRegion};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ExcelStructuredSelector {
    Column(String),
    Region(TableRegion),
    CurrentRow(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum StructuredSelectorError {
    Unterminated,
    InvalidEscape,
    UnescapedSpecialCharacter,
    EmptyCurrentRow,
    AmbiguousMarksheetSelector,
    UnsupportedCompositeSelector,
    InvalidExcelColumnHeader,
}

impl fmt::Display for StructuredSelectorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Unterminated => "unterminated Excel structured-reference selector",
            Self::InvalidEscape => "Excel structured-reference selector has an invalid apostrophe escape",
            Self::UnescapedSpecialCharacter => "Excel structured-reference selector leaves a special header character unescaped",
            Self::EmptyCurrentRow => "Excel current-row selector has no header",
            Self::AmbiguousMarksheetSelector => "Excel structured-reference column cannot be represented without changing its Marksheet selector kind",
            Self::UnsupportedCompositeSelector => "Excel structured-reference selector uses an unsupported multi-item form",
            Self::InvalidExcelColumnHeader => "Excel structured-reference column header is empty or has leading or trailing ASCII space",
        })
    }
}

/// Decodes the complete selector beginning at `start`, including its outer
/// brackets, and returns the byte offset immediately after its closing bracket.
///
/// A selector must be decoded atomically: `['#Data]` means the column named
/// `#Data`, whereas `[#Data]` means the table's data region.
pub(super) fn decode_excel_structured_selector(
    source: &str,
    start: usize,
) -> Result<(usize, ExcelStructuredSelector), StructuredSelectorError> {
    decode_excel_structured_selector_at_depth(source, start, 0)
}

/// The XLSX forms this adapter supports contain at most one nested child
/// selector. Reject deeper syntax before recursion can consume untrusted stack
/// space; the unsupported composite policy covers those forms anyway.
#[allow(clippy::too_many_lines)] // A single atom scanner keeps escape and nesting state together.
fn decode_excel_structured_selector_at_depth(
    source: &str,
    start: usize,
    nested_depth: u8,
) -> Result<(usize, ExcelStructuredSelector), StructuredSelectorError> {
    if nested_depth > 1 {
        return Err(StructuredSelectorError::UnsupportedCompositeSelector);
    }
    if source.as_bytes().get(start) != Some(&b'[') {
        return Err(StructuredSelectorError::Unterminated);
    }

    // Excel allows an empty table selector as an alias for the data body.
    if source.as_bytes().get(start + 1) == Some(&b']') {
        return Ok((
            start + 2,
            ExcelStructuredSelector::Region(TableRegion::Data),
        ));
    }

    // These nested spellings are equivalent to their simple portable forms.
    // Excel permits readability spaces around selector brackets and commas.
    let nested_start = skip_excel_selector_spaces(source, start + 1);
    if source.as_bytes().get(nested_start) == Some(&b'[') {
        return decode_excel_nested_selector(source, nested_start, nested_depth);
    }
    if source.as_bytes().get(nested_start) == Some(&b'@') {
        let header_start = skip_excel_selector_spaces(source, nested_start + 1);
        if source.as_bytes().get(header_start) == Some(&b'[') {
            let (header_end, selector) =
                decode_excel_structured_selector_at_depth(source, header_start, nested_depth + 1)?;
            let ExcelStructuredSelector::Column(header) = selector else {
                return Err(StructuredSelectorError::UnsupportedCompositeSelector);
            };
            return Ok((
                outer_selector_end(source, header_end)?,
                ExcelStructuredSelector::CurrentRow(header),
            ));
        }
    }

    let mut selector = String::new();
    // Excel cannot represent a literal leading/trailing ASCII space in a
    // column header, so spaces immediately inside a simple selector are
    // grammar, not header data.
    let mut index = nested_start;
    let mut escaped_character = false;
    let mut unescaped_special = false;
    let mut starts_with_unescaped_at = false;
    let mut first = true;

    while index < source.len() {
        let character = source[index..]
            .chars()
            .next()
            .expect("selector index is inside UTF-8 source");
        match character {
            ']' => {
                index += character.len_utf8();
                let selector = selector.trim_end_matches(' ');
                if selector == "#Headers" && !escaped_character {
                    return Ok((index, ExcelStructuredSelector::Region(TableRegion::Headers)));
                }
                if selector == "#Data" && !escaped_character {
                    return Ok((index, ExcelStructuredSelector::Region(TableRegion::Data)));
                }
                if starts_with_unescaped_at {
                    let header = selector.strip_prefix('@').expect("tracked leading at sign");
                    if header.is_empty() {
                        return Err(StructuredSelectorError::EmptyCurrentRow);
                    }
                    if unescaped_special {
                        return Err(StructuredSelectorError::UnescapedSpecialCharacter);
                    }
                    validate_excel_column_header(header)?;
                    return Ok((
                        index,
                        ExcelStructuredSelector::CurrentRow(header.to_owned()),
                    ));
                }
                if unescaped_special {
                    return Err(StructuredSelectorError::UnescapedSpecialCharacter);
                }
                validate_excel_column_header(selector)?;
                return Ok((index, ExcelStructuredSelector::Column(selector.to_owned())));
            }
            '\'' => {
                let escape_start = index;
                index += character.len_utf8();
                let Some(escaped) = source[index..].chars().next() else {
                    return Err(StructuredSelectorError::InvalidEscape);
                };
                if !matches!(escaped, '\'' | '[' | ']' | '#' | '@') {
                    return Err(StructuredSelectorError::InvalidEscape);
                }
                if first {
                    // An escaped at sign is header data, never a current-row
                    // selector. Keep `starts_with_unescaped_at` false.
                    debug_assert!(escape_start >= nested_start);
                }
                selector.push(escaped);
                escaped_character = true;
                first = false;
                index += escaped.len_utf8();
            }
            '[' | '#' | '@' => {
                if character == '@' && first {
                    starts_with_unescaped_at = true;
                } else {
                    unescaped_special = true;
                }
                selector.push(character);
                first = false;
                index += character.len_utf8();
            }
            _ => {
                selector.push(character);
                first = false;
                index += character.len_utf8();
            }
        }
    }

    Err(StructuredSelectorError::Unterminated)
}

/// Renders the selector spelling that the portable parser will type as the
/// already-decoded Excel selector. Columns whose header would be retyped as a
/// Marksheet region or current-row selector deliberately fail instead.
pub(super) fn render_portable_selector(
    selector: &ExcelStructuredSelector,
) -> Result<String, StructuredSelectorError> {
    match selector {
        ExcelStructuredSelector::Column(header)
            if matches!(header.as_str(), "#Headers" | "#Data")
                || header.starts_with('@')
                || header.is_empty() =>
        {
            Err(StructuredSelectorError::AmbiguousMarksheetSelector)
        }
        ExcelStructuredSelector::Column(header) => Ok(format!("[{}]", header.replace(']', "]]"))),
        ExcelStructuredSelector::Region(TableRegion::Headers) => Ok("[#Headers]".to_owned()),
        ExcelStructuredSelector::Region(TableRegion::Data) => Ok("[#Data]".to_owned()),
        ExcelStructuredSelector::CurrentRow(header) => {
            Ok(format!("[@{}]", header.replace(']', "]]")))
        }
    }
}

/// Renders an Excel column selector from a typed Marksheet column header.
/// Unlike Marksheet, Excel requires apostrophe escapes for each special
/// character, including a leading at sign and region-looking hash header.
pub(super) fn render_excel_column_selector(
    header: &str,
) -> Result<String, StructuredSelectorError> {
    validate_excel_column_header(header)?;
    let header = escape_excel_column_header(header);
    Ok(format!("[{header}]"))
}

/// Renders a typed portable structured selector using Excel's grammar.
pub(super) fn render_excel_structured_selector(
    reference: &StructuredReference,
) -> Result<String, StructuredSelectorError> {
    match reference {
        StructuredReference::Column { header, .. } => render_excel_column_selector(header),
        StructuredReference::Region { region, .. } => match region {
            TableRegion::Headers => Ok("[#Headers]".to_owned()),
            TableRegion::Data => Ok("[#Data]".to_owned()),
        },
        StructuredReference::CurrentRow { header, .. } => {
            validate_excel_column_header(header)?;
            let header = escape_excel_column_header(header);
            if requires_excel_nested_current_row_selector(&header) {
                Ok(format!("[@[{header}]]"))
            } else {
                Ok(format!("[@{header}]"))
            }
        }
    }
}

/// Column names containing formula punctuation use Excel's nested column
/// spelling. Apostrophe escaping is a separate rule: it protects the five
/// selector-control characters, while nesting keeps punctuation such as comma
/// and percent from being parsed as a list, range, or formula operator.
fn requires_excel_nested_current_row_selector(header: &str) -> bool {
    header.chars().any(|character| {
        matches!(
            character,
            '\t' | '\n'
                | '\r'
                | ','
                | ':'
                | '.'
                | '"'
                | '{'
                | '}'
                | '$'
                | '^'
                | '&'
                | '*'
                | '+'
                | '='
                | '-'
                | '<'
                | '>'
                | '/'
                | '\\'
                | '!'
                | '('
                | ')'
                | '%'
                | '?'
                | '`'
                | ';'
                | '~'
                | '_'
        )
    })
}

fn outer_selector_end(source: &str, inner_end: usize) -> Result<usize, StructuredSelectorError> {
    let end = skip_excel_selector_spaces(source, inner_end);
    (source.as_bytes().get(end) == Some(&b']'))
        .then_some(end + 1)
        .ok_or(StructuredSelectorError::UnsupportedCompositeSelector)
}

fn decode_excel_nested_selector(
    source: &str,
    first_start: usize,
    nested_depth: u8,
) -> Result<(usize, ExcelStructuredSelector), StructuredSelectorError> {
    enum FirstSelector {
        Selector(ExcelStructuredSelector),
        ThisRow,
    }

    let (first_end, first) = if source[first_start..].starts_with("[#This Row]") {
        (first_start + "[#This Row]".len(), FirstSelector::ThisRow)
    } else {
        let (end, selector) =
            decode_excel_structured_selector_at_depth(source, first_start, nested_depth + 1)?;
        (end, FirstSelector::Selector(selector))
    };
    let separator = skip_excel_selector_spaces(source, first_end);
    if source.as_bytes().get(separator) != Some(&b',') {
        let FirstSelector::Selector(selector) = first else {
            return Err(StructuredSelectorError::UnsupportedCompositeSelector);
        };
        return Ok((outer_selector_end(source, first_end)?, selector));
    }
    let second_start = skip_excel_selector_spaces(source, separator + 1);
    let (second_end, second) =
        decode_excel_structured_selector_at_depth(source, second_start, nested_depth + 1)?;
    let ExcelStructuredSelector::Column(header) = second else {
        return Err(StructuredSelectorError::UnsupportedCompositeSelector);
    };
    let end = outer_selector_end(source, second_end)?;
    match first {
        FirstSelector::Selector(ExcelStructuredSelector::Region(TableRegion::Data)) => {
            Ok((end, ExcelStructuredSelector::Column(header)))
        }
        FirstSelector::ThisRow => Ok((end, ExcelStructuredSelector::CurrentRow(header))),
        FirstSelector::Selector(_) => Err(StructuredSelectorError::UnsupportedCompositeSelector),
    }
}

fn skip_excel_selector_spaces(source: &str, mut index: usize) -> usize {
    while source.as_bytes().get(index) == Some(&b' ') {
        index += 1;
    }
    index
}

fn validate_excel_column_header(header: &str) -> Result<(), StructuredSelectorError> {
    if header.is_empty() || header.starts_with(' ') || header.ends_with(' ') {
        return Err(StructuredSelectorError::InvalidExcelColumnHeader);
    }
    Ok(())
}

fn escape_excel_column_header(header: &str) -> String {
    let mut output = String::with_capacity(header.len());
    for character in header.chars() {
        if matches!(character, '\'' | '[' | ']' | '#' | '@') {
            output.push('\'');
        }
        output.push(character);
    }
    output
}

#[cfg(test)]
mod tests {
    use marksheet_calc::formula::{ParseLimits, Reference, StructuredReference, parse};
    use marksheet_model::TableId;

    use super::{
        ExcelStructuredSelector, StructuredSelectorError, decode_excel_structured_selector,
        render_excel_column_selector, render_excel_structured_selector, render_portable_selector,
    };

    #[test]
    fn special_excel_column_headers_round_trip_through_typed_selectors() {
        for (header, excel) in [
            ("#Items", "['#Items]"),
            ("[Items", "['[Items]"),
            ("Items]", "[Items']]"),
            ("O'Neil", "[O''Neil]"),
            ("@Items", "['@Items]"),
            ("Comma,colon:header", "[Comma,colon:header]"),
            ("% Commission", "[% Commission]"),
        ] {
            assert_eq!(
                render_excel_column_selector(header),
                Ok(excel.to_owned()),
                "{header:?}"
            );
            let (end, selector) = decode_excel_structured_selector(excel, 0).unwrap();
            assert_eq!(end, excel.len(), "{header:?}");
            assert_eq!(selector, ExcelStructuredSelector::Column(header.to_owned()));
            if header.starts_with('@') {
                assert_eq!(
                    render_portable_selector(&selector),
                    Err(StructuredSelectorError::AmbiguousMarksheetSelector)
                );
            } else {
                let portable = render_portable_selector(&selector).unwrap();
                let source = format!("=sales{portable}");
                let parsed = parse(&source, &ParseLimits::default()).unwrap();
                assert!(matches!(
                    parsed.expression.kind,
                    marksheet_calc::formula::ExprKind::Reference {
                        reference: Reference::Structured(StructuredReference::Column { header: ref parsed_header, .. })
                    } if parsed_header == header
                ));
            }
        }
    }

    #[test]
    fn typed_special_columns_render_to_excel_without_region_or_row_retyping() {
        let table = TableId::parse("sales").unwrap();
        for (header, excel) in [
            ("#Headers", "['#Headers]"),
            ("#Data", "['#Data]"),
            ("@Items", "['@Items]"),
            ("% Commission", "[% Commission]"),
        ] {
            assert_eq!(
                render_excel_structured_selector(&StructuredReference::Column {
                    table: table.clone(),
                    header: header.to_owned(),
                }),
                Ok(excel.to_owned())
            );
        }
        assert_eq!(
            render_excel_structured_selector(&StructuredReference::CurrentRow {
                table: Some(table),
                header: "% Commission".to_owned(),
            }),
            Ok("[@[% Commission]]".to_owned())
        );
    }

    #[test]
    fn malformed_excel_selector_escapes_are_rejected() {
        for malformed in ["[bad'escape]", "[bad[bracket]", "[#Items]", "[@]"] {
            assert!(
                decode_excel_structured_selector(malformed, 0).is_err(),
                "{malformed}"
            );
        }
    }

    #[test]
    fn representable_nested_excel_selectors_normalize_to_one_typed_selector() {
        assert_eq!(
            decode_excel_structured_selector("[]", 0),
            Ok((
                2,
                ExcelStructuredSelector::Region(marksheet_calc::formula::TableRegion::Data)
            ))
        );
        assert_eq!(
            decode_excel_structured_selector("[[Amount]]", 0),
            Ok((10, ExcelStructuredSelector::Column("Amount".to_owned())))
        );
        assert_eq!(
            decode_excel_structured_selector("[@[Amount]]", 0),
            Ok((11, ExcelStructuredSelector::CurrentRow("Amount".to_owned())))
        );
        assert_eq!(
            decode_excel_structured_selector("[[#Data],[Amount]]", 0),
            Ok((18, ExcelStructuredSelector::Column("Amount".to_owned())))
        );
        assert_eq!(
            decode_excel_structured_selector("[[#This Row],[Amount]]", 0),
            Ok((22, ExcelStructuredSelector::CurrentRow("Amount".to_owned())))
        );
        assert_eq!(
            decode_excel_structured_selector("[[Amount]:[Cost]]", 0),
            Err(StructuredSelectorError::UnsupportedCompositeSelector)
        );
        let deeply_nested = format!("{}Amount{}", "[".repeat(4_096), "]".repeat(4_096));
        assert_eq!(
            decode_excel_structured_selector(&deeply_nested, 0),
            Err(StructuredSelectorError::UnsupportedCompositeSelector)
        );
    }

    #[test]
    fn simple_excel_column_headers_cannot_be_empty_or_edge_spaced() {
        for header in ["", " leading", "trailing "] {
            assert_eq!(
                render_excel_column_selector(header),
                Err(StructuredSelectorError::InvalidExcelColumnHeader),
                "{header:?}"
            );
        }
        assert_eq!(
            render_excel_column_selector("comma,colon:header"),
            Ok("[comma,colon:header]".to_owned())
        );
        assert_eq!(
            decode_excel_structured_selector("[comma,colon:header]", 0),
            Ok((
                "[comma,colon:header]".len(),
                ExcelStructuredSelector::Column("comma,colon:header".to_owned())
            ))
        );
    }

    #[test]
    fn nested_excel_selectors_accept_readability_spaces() {
        for (source, selector) in [
            (
                "[ Amount ]",
                ExcelStructuredSelector::Column("Amount".to_owned()),
            ),
            (
                "[ [Amount] ]",
                ExcelStructuredSelector::Column("Amount".to_owned()),
            ),
            (
                "[[ Amount ]]",
                ExcelStructuredSelector::Column("Amount".to_owned()),
            ),
            (
                "[ @[Amount] ]",
                ExcelStructuredSelector::CurrentRow("Amount".to_owned()),
            ),
            (
                "[ [#Data], [Amount] ]",
                ExcelStructuredSelector::Column("Amount".to_owned()),
            ),
            (
                "[[#Data], [ Amount ]]",
                ExcelStructuredSelector::Column("Amount".to_owned()),
            ),
            (
                "[ [#This Row], [Amount] ]",
                ExcelStructuredSelector::CurrentRow("Amount".to_owned()),
            ),
            (
                "[@[ Amount ]]",
                ExcelStructuredSelector::CurrentRow("Amount".to_owned()),
            ),
        ] {
            assert_eq!(
                decode_excel_structured_selector(source, 0),
                Ok((source.len(), selector)),
                "{source}"
            );
        }
    }
}
