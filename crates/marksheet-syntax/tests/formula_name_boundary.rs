use marksheet_syntax::parse;

#[test]
fn declared_a1_shaped_name_has_no_formula_lexical_error() {
    let source =
        b"#!marksheet 0.1\n@name a01 = s!A1\n@sheet s \"Sheet\"\n@block A1 csv\nvalue,=a01\n@end\n";
    let document = parse(source);

    assert!(
        document
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code.as_str() != "MS2202"),
        "declared a01 name should not be rejected as a malformed formula: {:?}",
        document.diagnostics
    );
    assert!(
        !document.has_errors(),
        "unexpected diagnostics: {:?}",
        document.diagnostics
    );
    assert!(document.workbook.is_some());
}
