use marksheet_calc::{CalcEngine, CalcLimits, ReferenceCalcEngine};
use marksheet_model::{ByteSpan, Coordinate, Severity, SheetId, SheetItem, Value};
use marksheet_syntax::parse;

fn formula_errors(
    document: &marksheet_syntax::ParsedDocument,
) -> Vec<&marksheet_model::Diagnostic> {
    document
        .diagnostics
        .iter()
        .filter(|diagnostic| {
            diagnostic.severity == Severity::Error && diagnostic.code.as_str() == "MS2202"
        })
        .collect()
}

#[test]
fn portable_cell_formula_is_diagnosed_at_its_authored_field() {
    let source = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@block B2 csv\n1,\"=SUM(1,\"\n@end\n";
    let document = parse(source);
    let diagnostics = formula_errors(&document);

    assert_eq!(diagnostics.len(), 1);
    let diagnostic = diagnostics[0];
    let field = document
        .source_map
        .cell(
            &SheetId::parse("s").unwrap(),
            Coordinate::parse("C2").unwrap(),
        )
        .expect("malformed formula retains an authored source location");
    assert_eq!(diagnostic.primary.span, field.field);
    assert_eq!(diagnostic.primary.label.as_deref(), Some("s!C2"));
    assert_eq!(
        diagnostic
            .context
            .as_ref()
            .and_then(|context| context.sheet.as_ref()),
        Some(&SheetId::parse("s").unwrap())
    );
    assert_eq!(
        diagnostic.context.as_ref().and_then(|context| context.cell),
        Some(Coordinate::parse("C2").unwrap())
    );
    assert!(document.workbook.is_some());
    assert_eq!(document.source_bytes(), source);
}

#[test]
fn malformed_fill_template_is_diagnosed_once_before_expansion() {
    let source = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@block A1 csv\nInput,Output\n1,\n2,\n3,\n@end\n@fill B2:B4 =SUM(A2,\n";
    let document = parse(source);
    let diagnostics = formula_errors(&document);

    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostic_context(diagnostics[0]),
        ("s".to_owned(), Coordinate::parse("B2").unwrap())
    );
    let fill = document
        .source_map
        .fills()
        .first()
        .expect("fill source location");
    assert_eq!(diagnostics[0].primary.span, fill.formula.unwrap());
}

#[test]
fn unresolved_fill_keeps_formula_span_without_inventing_cell_context() {
    let source = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@fill missing[Value] =SUM(\n";
    let document = parse(source);
    let diagnostics = formula_errors(&document);

    assert_eq!(diagnostics.len(), 1);
    let fill = document.source_map.fills().first().unwrap();
    assert_eq!(diagnostics[0].primary.span, fill.formula.unwrap());
    let context = diagnostics[0].context.as_ref().unwrap();
    assert_eq!(
        context.sheet.as_ref().map(ToString::to_string).as_deref(),
        Some("s")
    );
    assert_eq!(context.cell, None);
    assert!(document.has_non_formula_errors());
}

#[test]
fn unresolved_range_fill_keeps_sheet_context_without_inventing_a_cell() {
    let source = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@fill A1:A2 =SUM(\n";
    let document = parse(source);
    let diagnostics = formula_errors(&document);

    assert_eq!(diagnostics.len(), 1);
    let context = diagnostics[0].context.as_ref().unwrap();
    assert_eq!(context.sheet.as_ref().unwrap().to_string(), "s");
    assert_eq!(context.cell, None);
    assert_eq!(diagnostics[0].primary.label, None);
    assert!(document.has_non_formula_errors());
}

#[test]
fn malformed_table_fill_uses_the_first_data_cell_once() {
    let source = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@table costs A1 csv\nUnit,Total\n1,\n2,\n@end\n@fill costs[Total] =SUM(\n";
    let document = parse(source);
    let diagnostics = formula_errors(&document);

    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostic_context(diagnostics[0]),
        ("s".to_owned(), Coordinate::parse("B2").unwrap())
    );
    assert_eq!(
        diagnostics[0].primary.span,
        document.source_map.fills()[0].formula.unwrap()
    );
}

#[test]
fn header_only_table_fill_does_not_invent_a_data_cell() {
    let source = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@table costs A1 csv\nTotal\n@end\n@fill costs[Total] =SUM(\n";
    let document = parse(source);
    let diagnostics = formula_errors(&document);

    assert_eq!(diagnostics.len(), 1);
    let context = diagnostics[0].context.as_ref().unwrap();
    assert_eq!(context.sheet.as_ref().unwrap().to_string(), "s");
    assert_eq!(context.cell, None);
    assert_eq!(diagnostics[0].primary.label, None);
    assert!(document.has_non_formula_errors());
}

#[test]
fn ragged_csv_retains_both_structural_and_formula_diagnostics() {
    let source = b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@block A1 csv\n1,2\n=SUM(\n@end\n";
    let document = parse(source);
    let diagnostics = formula_errors(&document);

    assert_eq!(diagnostics.len(), 1);
    assert!(
        document
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.as_str() == "MS1204")
    );
    assert_eq!(diagnostics[0].primary.span, source_span(source, b"=SUM("));
    assert_eq!(
        diagnostic_context(diagnostics[0]),
        ("s".to_owned(), Coordinate::parse("A2").unwrap())
    );
}

#[test]
fn malformed_top_level_fill_has_no_grid_context() {
    let source = b"#!marksheet 0.1\n@fill A1 =SUM(\n";
    let document = parse(source);
    let diagnostics = formula_errors(&document);

    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].primary.span, source_span(source, b"=SUM("));
    assert_eq!(diagnostics[0].primary.label, None);
    assert_eq!(diagnostics[0].context, None);
    assert!(document.has_non_formula_errors());
}

#[test]
fn structural_csv_directive_errors_do_not_skip_formula_validation() {
    for source in [
        b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@block A1 csv extra\n=SUM(\n@end\n".as_slice(),
        b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@block A1 \"csv\"\n=SUM(\n@end\n".as_slice(),
        b"#!marksheet 0.1\n@sheet s \"Sheet\"\n@block invalid csv\n=SUM(\n@end\n".as_slice(),
    ] {
        let document = parse(source);
        let diagnostics = formula_errors(&document);

        assert_eq!(diagnostics.len(), 1, "{:?}", document.diagnostics);
        assert_eq!(diagnostics[0].primary.span, source_span(source, b"=SUM("));
        assert_eq!(diagnostics[0].primary.label, None);
        assert!(document.has_non_formula_errors());
    }
}

#[test]
fn nonportable_profiles_remain_opaque_to_the_portable_formula_parser() {
    let source = b"#!marksheet 0.1\n@book formula-profile=\"vendor@1\"\n@sheet s \"Sheet\"\n@block A1 csv\n=SUM(\n\n@end\n@fill A2 =ALSO(\n";
    let document = parse(source);

    assert!(formula_errors(&document).is_empty());
    assert!(document.workbook.is_some());
    let report = ReferenceCalcEngine::new()
        .prepare(document.workbook.as_ref().unwrap(), CalcLimits::default());
    assert_eq!(
        report
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code.as_str())
            .collect::<Vec<_>>(),
        ["MS2104"]
    );
}

#[test]
fn formula_errors_do_not_hide_mixed_structural_errors() {
    let source = b"missing header\n@sheet s \"Sheet\"\n@block A1 csv\n=SUM(\n@end\n";
    let document = parse(source);

    assert!(document.has_formula_errors());
    assert!(document.has_non_formula_errors());
    assert!(
        document
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.as_str() == "MS1001")
    );
}

#[test]
fn formula_parse_limit_failure_is_source_located_and_recoverable() {
    let formula = format!("={}", "a".repeat(1_048_576));
    let source = format!("#!marksheet 0.1\n@sheet s \"Sheet\"\n@block A1 csv\n{formula}\n@end\n");
    let document = parse(source.as_bytes());
    let diagnostics = formula_errors(&document);

    assert_eq!(diagnostics.len(), 1);
    assert!(diagnostics[0].message.contains("configured limit"));
    assert_eq!(
        diagnostics[0].primary.span,
        document
            .source_map
            .cell(
                &SheetId::parse("s").unwrap(),
                Coordinate::parse("A1").unwrap()
            )
            .unwrap()
            .field
    );
    assert!(document.workbook.is_some());
    assert!(!document.has_non_formula_errors());
}

#[test]
fn every_invalid_formula_corpus_case_crosses_the_public_parse_boundary() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/formula/parser/invalid.json");
    let corpus: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let cases = corpus["cases"].as_array().unwrap();
    assert!(!cases.is_empty());

    for case in cases {
        let id = case["id"].as_str().unwrap();
        let formula = case["formula"].as_str().unwrap();
        let encoded = formula.replace('"', "\"\"");
        let source =
            format!("#!marksheet 0.1\n@sheet s \"Sheet\"\n@block A1 csv\n\"{encoded}\"\n@end\n");
        let document = parse(source.as_bytes());
        let diagnostics = formula_errors(&document);

        assert_eq!(diagnostics.len(), 1, "{id}: {:?}", document.diagnostics);
        assert!(!document.has_non_formula_errors(), "{id}");
        assert_eq!(document.source_bytes(), source.as_bytes(), "{id}");
        let cell = Coordinate::parse("A1").unwrap();
        let location = document
            .source_map
            .cell(&SheetId::parse("s").unwrap(), cell)
            .unwrap();
        assert_eq!(diagnostics[0].primary.span, location.field, "{id}");
        assert_eq!(
            diagnostics[0]
                .context
                .as_ref()
                .and_then(|context| context.cell),
            Some(cell),
            "{id}"
        );
        let workbook = document.workbook.as_ref().expect("recovered workbook");
        let SheetItem::Block(block) = &workbook.sheets[0].items[0] else {
            panic!("{id}: expected recovered block");
        };
        assert!(
            matches!(&block.cells[0][0].value, Value::Formula(value) if value.as_str() == formula),
            "{id}: formula source was not retained"
        );
    }
}

fn diagnostic_context(diagnostic: &marksheet_model::Diagnostic) -> (String, Coordinate) {
    let context = diagnostic.context.as_ref().expect("formula grid context");
    (
        context.sheet.as_ref().expect("formula sheet").to_string(),
        context.cell.expect("formula cell"),
    )
}

fn source_span(source: &[u8], needle: &[u8]) -> ByteSpan {
    let start = source
        .windows(needle.len())
        .position(|window| window == needle)
        .unwrap();
    ByteSpan {
        start: u64::try_from(start).unwrap(),
        end: u64::try_from(start + needle.len()).unwrap(),
    }
}
