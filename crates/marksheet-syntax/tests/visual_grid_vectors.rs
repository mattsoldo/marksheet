use std::{fs, path::PathBuf};

use marksheet_syntax::{SourceForm, cst::Node, parse};
use serde_json::Value;

#[test]
fn markdown_ecosystem_vectors_match_the_reference_parser() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../integrations/markdown/visual-grid-vectors.json");
    let bytes = fs::read(path).expect("read visual-grid vectors");
    let vectors: Value = serde_json::from_slice(&bytes).expect("parse visual-grid vectors");
    assert_eq!(vectors["version"], "marksheet-visual-grid-vectors@1");

    for case in vectors["cases"].as_array().expect("case array") {
        let id = case["id"].as_str().expect("case id");
        let source = case["source"].as_str().expect("case source");
        let document = parse(source.as_bytes());
        let expected_form = match case["form"].as_str().expect("source form") {
            "aligned_grid" => SourceForm::AlignedGrid,
            "bare_csv" => SourceForm::BareCsv,
            unexpected => panic!("unknown vector source form {unexpected:?}"),
        };
        assert_eq!(document.source_form(), expected_form, "case {id}");

        let actual_codes = document
            .diagnostics
            .iter()
            .map(|diagnostic| Value::String(diagnostic.code.as_str().to_owned()))
            .collect::<Vec<_>>();
        assert_eq!(Value::Array(actual_codes), case["diagnostics"], "case {id}");

        if let Some(expected) = case.get("decoded") {
            let grid = document
                .cst
                .nodes
                .iter()
                .find_map(|node| match node {
                    Node::AlignedGrid(grid) => Some(grid),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("case {id} has no aligned-grid CST"));
            let decoded = grid
                .records
                .iter()
                .map(|record| {
                    Value::Array(
                        record
                            .fields
                            .iter()
                            .map(|field| Value::String(field.decoded.clone()))
                            .collect(),
                    )
                })
                .collect();
            assert_eq!(Value::Array(decoded), *expected, "case {id}");
        }
    }
}
