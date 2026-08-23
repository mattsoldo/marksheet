use marksheet_model::{ByteSpan, Coordinate, SheetId, SheetItem, Value};
use marksheet_syntax::{
    ParseOptions, PromoteAlignedGridError, SourceForm, SyntaxLimits, aligned_grid_promotion_len,
    canonicalize, lossless_bytes, parse, parse_with_options_and_limits, promote_aligned_grid,
};

fn implicit_block(document: &marksheet_syntax::ParsedDocument) -> &marksheet_model::Block {
    let workbook = document.workbook.as_ref().expect("valid implicit workbook");
    assert_eq!(workbook.sheets.len(), 1);
    assert_eq!(workbook.sheets[0].id.as_str(), "sheet1");
    assert_eq!(workbook.sheets[0].label, "Sheet 1");
    let [SheetItem::Block(block)] = workbook.sheets[0].items.as_slice() else {
        panic!("expected one implicit unnamed block")
    };
    block
}

fn source_span(source: &[u8], span: ByteSpan) -> &[u8] {
    let start = usize::try_from(span.start).expect("test source span fits usize");
    let end = usize::try_from(span.end).expect("test source span fits usize");
    &source[start..end]
}

#[test]
fn detection_respects_precedence_qualification_and_valid_json_shielding() {
    let aligned = parse("A │ B\n".as_bytes());
    assert_eq!(aligned.source_form(), SourceForm::AlignedGrid);
    assert!(aligned.is_aligned_grid());
    assert!(!aligned.has_errors(), "{:?}", aligned.diagnostics);

    for source in ["a│b\n", "a│ b\n", "a │b\n"] {
        let unqualified = parse(source.as_bytes());
        assert_eq!(unqualified.source_form(), SourceForm::BareCsv, "{source:?}");
    }

    let quoted_bar = parse(" \"a │ b\" │ c\n".as_bytes());
    assert_eq!(quoted_bar.source_form(), SourceForm::AlignedGrid);
    assert!(!quoted_bar.has_errors(), "{:?}", quoted_bar.diagnostics);
    assert_eq!(
        implicit_block(&quoted_bar).cells[0]
            .iter()
            .map(|cell| &cell.value)
            .collect::<Vec<_>>(),
        vec![
            &Value::Text("a │ b".to_owned()),
            &Value::Text("c".to_owned())
        ]
    );

    let valid_surrogate = parse("\"\\uD83D\\uDE00 │ value\"\n".as_bytes());
    assert_eq!(valid_surrogate.source_form(), SourceForm::BareCsv);
    let invalid_surrogate = parse("\"\\uD800\" │ value\n".as_bytes());
    assert_eq!(invalid_surrogate.source_form(), SourceForm::AlignedGrid);
    assert!(
        invalid_surrogate
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.as_str() == "MS1103")
    );

    let malformed_quote = parse("A │ \"bad │ B\n".as_bytes());
    assert_eq!(malformed_quote.source_form(), SourceForm::AlignedGrid);
    assert!(
        malformed_quote
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.as_str() == "MS1103")
    );

    for csv in [
        "\"A │ B\",x\n",
        "\"A \\q │ B\",x\n",
        "\"A \"\"│\"\" B\",x\n",
        "\"A │\nB\",x\n",
        "a,b │ c\n1,2\n",
        "a,\"b │ c\"\nd,e\n",
    ] {
        let document = parse(csv.as_bytes());
        assert_eq!(document.source_form(), SourceForm::BareCsv, "{csv:?}");
        assert!(
            !document.has_errors(),
            "{csv:?}: {:?}",
            document.diagnostics
        );
        assert_eq!(implicit_block(&document).cells[0].len(), 2, "{csv:?}");
    }

    let non_json_rfc_field = parse("\"\\uD800 │ value\"\n".as_bytes());
    assert_eq!(non_json_rfc_field.source_form(), SourceForm::BareCsv);
    assert!(
        !non_json_rfc_field.has_errors(),
        "{:?}",
        non_json_rfc_field.diagnostics
    );
    assert_eq!(implicit_block(&non_json_rfc_field).cells[0].len(), 1);

    let unterminated_csv_quote = parse("\"bad │ B\n".as_bytes());
    assert_eq!(
        unterminated_csv_quote.source_form(),
        SourceForm::AlignedGrid
    );

    let comma_in_aligned_cell = parse("Last, First │ Age\nDoe, Jane │ 30\n".as_bytes());
    assert_eq!(comma_in_aligned_cell.source_form(), SourceForm::BareCsv);
    assert_eq!(implicit_block(&comma_in_aligned_cell).cells[0].len(), 2);

    let quoted_comma_in_aligned_cell =
        parse("\"Last, First\" │ Age\n\"Doe, Jane\" │ 30\n".as_bytes());
    assert_eq!(
        quoted_comma_in_aligned_cell.source_form(),
        SourceForm::AlignedGrid
    );
    assert_eq!(
        implicit_block(&quoted_comma_in_aligned_cell).cells[0].len(),
        2
    );

    let rich = parse("#!marksheet │ not aligned\n".as_bytes());
    assert_eq!(rich.source_form(), SourceForm::Extended);
}

#[test]
fn edges_blank_cells_scalars_and_formulas_lower_like_an_implicit_grid() {
    let document = parse("│ \"42\" │ \"=SUM(A1)\" │\n│ │ │\n".as_bytes());
    assert!(!document.has_errors(), "{:?}", document.diagnostics);
    let block = implicit_block(&document);
    assert_eq!(block.anchor, Coordinate::parse("A1").unwrap());
    assert_eq!(block.cells[0].len(), 4);
    assert_eq!(block.cells[0][0].value, Value::Blank);
    assert_eq!(block.cells[0][1].value, Value::Number(42.0));
    assert!(matches!(block.cells[0][2].value, Value::Formula(_)));
    assert_eq!(block.cells[0][3].value, Value::Blank);
    assert!(block.cells[1].iter().all(|cell| cell.value == Value::Blank));
}

#[test]
fn aligned_rows_use_physical_lf_or_crlf_and_reject_lone_cr() {
    let crlf = parse("A │ B\r\n1 │ 2\r\n".as_bytes());
    assert!(!crlf.has_errors(), "{:?}", crlf.diagnostics);
    assert_eq!(canonicalize(&crlf).unwrap(), "A │ B\n1 │ 2\n".as_bytes());

    let lone_cr = parse("A │ B\r1 │ 2\n".as_bytes());
    assert_eq!(lone_cr.source_form(), SourceForm::AlignedGrid);
    assert!(
        lone_cr
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.as_str() == "MS1004")
    );
}

#[test]
fn malformed_json_and_ragged_rows_have_dedicated_grid_diagnostics() {
    let malformed = parse("A │ \"not json\" trailing\n".as_bytes());
    assert!(
        malformed
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.as_str() == "MS1103")
    );

    let ragged = parse("A │ B\nonly one\n".as_bytes());
    assert!(
        ragged
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.as_str() == "MS1204")
    );
}

#[test]
fn canonical_aligned_output_is_compact_idempotent_and_preserves_trailing_blank_rows() {
    let document = parse(" A  │\tB\t\r\n │ \r\n".as_bytes());
    assert!(!document.has_errors(), "{:?}", document.diagnostics);
    let once = canonicalize(&document).unwrap();
    assert_eq!(once, "A │ B\n │ \n".as_bytes());
    let reparsed = parse(&once);
    assert_eq!(reparsed.source_form(), SourceForm::AlignedGrid);
    assert!(!reparsed.has_errors(), "{:?}", reparsed.diagnostics);
    assert_eq!(canonicalize(&reparsed).unwrap(), once);
}

#[test]
fn canonical_aligned_output_quotes_first_row_commas_to_preserve_its_profile() {
    let document = parse("\"Last, First\" │ Age\nDoe, Jane │ 30\n".as_bytes());
    assert!(document.is_aligned_grid());

    let canonical = canonicalize(&document).expect("valid aligned grid canonicalizes");
    assert_eq!(
        canonical,
        "\"Last, First\" │ Age\nDoe, Jane │ 30\n".as_bytes()
    );
    let reparsed = parse(&canonical);
    assert!(reparsed.is_aligned_grid());
    assert!(!reparsed.has_errors(), "{:?}", reparsed.diagnostics);
}

#[test]
fn canonical_bare_output_keeps_a_one_cell_aligned_signature_quoted() {
    let document = parse("\"A │ B\"\n".as_bytes());
    assert_eq!(document.source_form(), SourceForm::BareCsv);
    assert!(!document.has_errors(), "{:?}", document.diagnostics);

    let canonical = canonicalize(&document).expect("valid bare CSV canonicalizes");
    assert_eq!(canonical, "\"A │ B\"\n".as_bytes());
    let reparsed = parse(&canonical);
    assert_eq!(reparsed.source_form(), SourceForm::BareCsv);
    assert!(!reparsed.has_errors(), "{:?}", reparsed.diagnostics);
    assert_eq!(
        implicit_block(&reparsed).cells[0][0].value,
        Value::Text("A │ B".to_owned())
    );
}

#[test]
fn canonical_aligned_output_guards_the_marker_and_semantic_bom() {
    let marker = parse("'#!marksheet │ value\n".as_bytes());
    assert_eq!(marker.source_form(), SourceForm::AlignedGrid);
    assert_eq!(
        canonicalize(&marker).unwrap(),
        "\"#!marksheet\" │ value\n".as_bytes()
    );

    let bom = parse("'\u{feff}text │ value\n".as_bytes());
    assert_eq!(bom.source_form(), SourceForm::AlignedGrid);
    assert_eq!(
        canonicalize(&bom).unwrap(),
        "\"\u{feff}text\" │ value\n".as_bytes()
    );
}

#[test]
fn aligned_cst_and_source_map_keep_segment_token_and_padding_spans() {
    let source = "  \"hello\"  │\tworld\t\n".as_bytes();
    let document = parse(source);
    assert_eq!(lossless_bytes(&document), source);
    let marksheet_syntax::cst::Node::AlignedGrid(grid) = &document.cst.nodes[0] else {
        panic!("expected aligned-grid CST")
    };
    let field = &grid.records[0].fields[0];
    assert_eq!(&source[field.segment.range()], b"  \"hello\"  ");
    assert_eq!(&source[field.token.range()], b"\"hello\"");
    assert_eq!(&source[field.leading_padding.range()], b"  ");
    assert_eq!(&source[field.trailing_padding.range()], b"  ");

    let sheet = SheetId::parse("sheet1").unwrap();
    let location = document
        .source_map
        .cell(&sheet, Coordinate::parse("A1").unwrap())
        .expect("implicit aligned cell location");
    assert_eq!(source_span(source, location.segment), b"  \"hello\"  ");
    assert_eq!(source_span(source, location.token), b"\"hello\"");
    assert_eq!(
        document.source_map.aligned_grid().unwrap().payload.end,
        source.len() as u64
    );
}

#[test]
fn aligned_form_survives_a_grid_resource_limit_without_exposing_a_workbook() {
    let document = parse_with_options_and_limits(
        "A │ B\n".as_bytes(),
        &ParseOptions::default(),
        &SyntaxLimits {
            max_csv_cells: Some(1),
            ..SyntaxLimits::unbounded()
        },
    );
    assert_eq!(document.source_form(), SourceForm::AlignedGrid);
    assert!(document.resource_limit_exceeded());
    assert!(document.workbook.is_none());
    assert!(document.source_map.aligned_grid().is_some());
}

#[test]
fn explicit_promotion_transcodes_json_cells_to_rich_csv() {
    let document = parse("Name │ Note\nTea │ \"line\\nbreak, \\\"yes\\\"\"\n".as_bytes());
    assert!(!document.has_errors(), "{:?}", document.diagnostics);
    let promoted = promote_aligned_grid(&document).expect("valid aligned grid promotes");
    assert_eq!(aligned_grid_promotion_len(&document), Ok(promoted.len()));
    assert_eq!(
        promoted,
        b"#!marksheet 0.1\n@sheet sheet1 \"Sheet 1\"\n@block A1 csv\nName,Note\nTea,\"line\nbreak, \"\"yes\"\"\"\n@end\n"
    );
    let reparsed = parse(&promoted);
    assert_eq!(reparsed.source_form(), SourceForm::Extended);
    assert!(!reparsed.has_errors(), "{:?}", reparsed.diagnostics);

    let carriage_return = parse("A │ B\nx │ \"bad\\rvalue\"\n".as_bytes());
    assert_eq!(
        promote_aligned_grid(&carriage_return),
        Err(PromoteAlignedGridError::CarriageReturnInCell)
    );
}
