use marksheet_model::{Coordinate, SheetId, SheetItem, Value};
use marksheet_syntax::{
    MarkdownAlignment, SourceForm, SyntaxLimits, canonicalize, lossless_bytes,
    markdown_table_promotion_len, parse, parse_with_options_and_limits, promote_markdown_table,
};

fn implicit_block(document: &marksheet_syntax::ParsedDocument) -> &marksheet_model::Block {
    let workbook = document.workbook.as_ref().expect("valid implicit workbook");
    let [sheet] = workbook.sheets.as_slice() else {
        panic!("expected one implicit sheet")
    };
    assert_eq!(sheet.id.as_str(), "sheet1");
    assert_eq!(sheet.label, "Sheet 1");
    let [SheetItem::Block(block)] = sheet.items.as_slice() else {
        panic!("expected one implicit unnamed block")
    };
    block
}

#[test]
fn portable_header_and_delimiter_signature_selects_markdown_after_aligned() {
    let document = parse(b"A | B\n--- | ---\n1 | 2\n");
    assert_eq!(document.source_form(), SourceForm::MarkdownTable);
    assert!(document.is_markdown_table());
    assert!(!document.has_errors(), "{:?}", document.diagnostics);

    for csv in [
        "A | B\nordinary prose\n",
        "| A |\n| --- |\n",
        "A | B\n-- | ---\n",
    ] {
        assert_eq!(parse(csv.as_bytes()).source_form(), SourceForm::BareCsv);
    }

    assert_eq!(
        parse("A │ B\n--- | ---\n".as_bytes()).source_form(),
        SourceForm::AlignedGrid
    );
    assert_eq!(
        parse(b"#!marksheet 0.1\nA | B\n--- | ---\n").source_form(),
        SourceForm::Extended
    );
}

#[test]
fn header_is_data_delimiter_is_metadata_and_body_is_strictly_rectangular() {
    let source = b"| Name | Qty | Note |\n| :--- | ---: | :---: |\n| Tea | 2 | **hot** |\n| A\\|B | 3 | `x\\|y` |\n";
    let document = parse(source);
    assert!(!document.has_errors(), "{:?}", document.diagnostics);
    let block = implicit_block(&document);
    assert_eq!(block.cells.len(), 3);
    assert_eq!(block.cells[0][0].value, Value::Text("Name".to_owned()));
    assert_eq!(block.cells[1][1].value, Value::Number(2.0));
    assert_eq!(block.cells[1][2].value, Value::Text("**hot**".to_owned()));
    assert_eq!(block.cells[2][0].value, Value::Text("A|B".to_owned()));
    assert_eq!(block.cells[2][2].value, Value::Text("`x|y`".to_owned()));

    let marksheet_syntax::cst::Node::MarkdownTable(table) = &document.cst.nodes[0] else {
        panic!("expected Markdown-table CST")
    };
    let delimiter = table.delimiter.as_ref().expect("retained delimiter row");
    assert_eq!(
        delimiter
            .fields
            .iter()
            .map(|field| field.alignment)
            .collect::<Vec<_>>(),
        vec![
            MarkdownAlignment::Left,
            MarkdownAlignment::Right,
            MarkdownAlignment::Center,
        ]
    );

    let ragged = parse(b"A | B\n--- | ---\nonly one\n");
    assert_eq!(ragged.source_form(), SourceForm::MarkdownTable);
    assert!(
        ragged
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.as_str() == "MS1204")
    );
}

#[test]
fn borders_are_decorative_and_structural_escapes_are_reversible() {
    for source in [
        "| A | B |\n| --- | --- |\n| x | y |\n",
        "A | B |\n--- | --- |\nx | y |\n",
        "| A | B\n| --- | ---\n| x | y\n",
    ] {
        let document = parse(source.as_bytes());
        assert!(
            !document.has_errors(),
            "{source:?}: {:?}",
            document.diagnostics
        );
        assert_eq!(implicit_block(&document).cells[0].len(), 2);
    }

    let escaped = parse(b"A | B\n--- | ---\n\\\\ | C:\\temp\\|file\n");
    assert!(!escaped.has_errors(), "{:?}", escaped.diagnostics);
    assert_eq!(
        implicit_block(&escaped).cells[1][0].value,
        Value::Text("\\".to_owned())
    );
    assert_eq!(
        implicit_block(&escaped).cells[1][1].value,
        Value::Text("C:\\temp|file".to_owned())
    );
}

#[test]
fn canonical_markdown_is_idempotent_and_preserves_alignment() {
    let source = b" A|B \r\n :-----|---: \r\n x\\|y|z \r\n";
    let document = parse(source);
    assert!(!document.has_errors(), "{:?}", document.diagnostics);
    assert_eq!(lossless_bytes(&document), source);
    let canonical = canonicalize(&document).expect("valid Markdown canonicalizes");
    assert_eq!(canonical, b"|A|B|\n|:---|---:|\n|x\\|y|z|\n");
    let reparsed = parse(&canonical);
    assert_eq!(reparsed.source_form(), SourceForm::MarkdownTable);
    assert!(!reparsed.has_errors(), "{:?}", reparsed.diagnostics);
    assert_eq!(canonicalize(&reparsed).unwrap(), canonical);

    let edge_bar = parse("a │|b\n---|---\n".as_bytes());
    assert_eq!(edge_bar.source_form(), SourceForm::MarkdownTable);
    let edge_canonical = canonicalize(&edge_bar).unwrap();
    assert_eq!(edge_canonical, "|a │|b|\n|---|---|\n".as_bytes());
    assert_eq!(
        parse(&edge_canonical).source_form(),
        SourceForm::MarkdownTable
    );
}

#[test]
fn canonical_bare_csv_does_not_accidentally_become_markdown() {
    let document = parse(b"\"A | B\"\n\"--- | ---\"\n");
    assert_eq!(document.source_form(), SourceForm::BareCsv);
    assert!(!document.has_errors(), "{:?}", document.diagnostics);

    let canonical = canonicalize(&document).unwrap();
    assert_eq!(canonical, b"A | B\n\"--- | ---\"\n");
    let reparsed = parse(&canonical);
    assert_eq!(reparsed.source_form(), SourceForm::BareCsv);
    assert!(!reparsed.has_errors(), "{:?}", reparsed.diagnostics);
    assert_eq!(implicit_block(&reparsed).cells.len(), 2);
}

#[test]
fn source_map_skips_delimiter_row_and_retains_cell_layout() {
    let source = b"|  A  | B |\n| --- | --- |\n| x | y |\n";
    let document = parse(source);
    let sheet = SheetId::parse("sheet1").unwrap();
    let a1 = document
        .source_map
        .cell(&sheet, Coordinate::parse("A1").unwrap())
        .expect("header cell location");
    assert_eq!(
        &source[a1.token.start as usize..a1.token.end as usize],
        b"A"
    );
    let a2 = document
        .source_map
        .cell(&sheet, Coordinate::parse("A2").unwrap())
        .expect("first body cell location");
    assert_eq!(
        &source[a2.token.start as usize..a2.token.end as usize],
        b"x"
    );
    assert!(
        document
            .source_map
            .cell(&sheet, Coordinate::parse("A3").unwrap())
            .is_none()
    );
    let location = document.source_map.markdown_table().unwrap();
    assert_eq!(location.payload.end, source.len() as u64);
    assert_eq!(
        &source
            [location.delimiter.unwrap().start as usize..location.delimiter.unwrap().end as usize],
        b"| --- | --- |"
    );
}

#[test]
fn markdown_form_survives_limits_and_lone_carriage_return_recovery() {
    let limited = parse_with_options_and_limits(
        b"A | B\n--- | ---\n1 | 2\n",
        &Default::default(),
        &SyntaxLimits {
            max_csv_cells: Some(2),
            ..SyntaxLimits::unbounded()
        },
    );
    assert_eq!(limited.source_form(), SourceForm::MarkdownTable);
    assert!(limited.resource_limit_exceeded());
    assert!(limited.workbook.is_none());
    assert!(limited.source_map.markdown_table().is_some());

    let lone_cr = parse(b"A | B\r--- | ---\r1 | 2\n");
    assert_eq!(lone_cr.source_form(), SourceForm::MarkdownTable);
    assert!(
        lone_cr
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.as_str() == "MS1004")
    );
}

#[test]
fn explicit_promotion_omits_the_delimiter_row_and_preserves_cells() {
    let document = parse(b"| Name | Note |\n| :--- | ---: |\n| Tea | a\\|b, c |\n");
    let promoted = promote_markdown_table(&document).expect("valid Markdown table promotes");
    assert_eq!(markdown_table_promotion_len(&document), Ok(promoted.len()));
    assert_eq!(
        promoted,
        b"#!marksheet 0.1\n@sheet sheet1 \"Sheet 1\"\n@block A1 csv\nName,Note\nTea,\"a|b, c\"\n@end\n"
    );
    let reparsed = parse(&promoted);
    assert_eq!(reparsed.source_form(), SourceForm::Extended);
    assert!(!reparsed.has_errors(), "{:?}", reparsed.diagnostics);
}
