//! Black-box conformance coverage for the public syntax API.
//!
//! The fixture corpus is deliberately kept outside this crate so the CLI and
//! parser share one specification.  These tests exercise the parser directly:
//! a successful CLI check must not be the only guard against a syntax-library
//! regression.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

use marksheet_model::{Coordinate, Severity, SheetItem, Value, Workbook};
use marksheet_syntax::{canonicalize, lossless_bytes, parse};

// The semantic axis a canonical rewrite must preserve, compiled from the
// library's own source rather than copied. `canonicalize` applies the same
// definition as a debug admission assertion, so the gate inside the formatter
// and this gate over the fixture corpus cannot drift apart, and neither needs
// the crate to export it.
#[path = "../src/semantics.rs"]
mod semantics;

fn repository_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture_paths(directory: &str) -> Vec<PathBuf> {
    let directory = repository_root().join(directory);
    let mut paths = fs::read_dir(&directory)
        .unwrap_or_else(|error| {
            panic!(
                "could not read fixture directory {}: {error}",
                directory.display()
            )
        })
        .map(|entry| {
            entry
                .expect("fixture directory entry must be readable")
                .path()
        })
        .filter(|path| {
            path.extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| matches!(extension, "ms" | "csv"))
        })
        .collect::<Vec<_>>();
    paths.sort();
    assert!(
        !paths.is_empty(),
        "fixture directory {} unexpectedly contains no Marksheet sources",
        directory.display()
    );
    paths
}

fn source(path: &Path) -> Vec<u8> {
    fs::read(path)
        .unwrap_or_else(|error| panic!("could not read fixture {}: {error}", path.display()))
}

fn sidecar_codes(path: &Path) -> Vec<String> {
    let sidecar = path.with_extension("diagnostics");
    fs::read_to_string(&sidecar)
        .unwrap_or_else(|error| {
            panic!(
                "could not read diagnostics sidecar {}: {error}",
                sidecar.display()
            )
        })
        .lines()
        .map(str::trim)
        .filter(|code| !code.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn diagnostic_codes(document: &marksheet_syntax::ParsedDocument) -> Vec<String> {
    document
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code.as_str().to_owned())
        .collect()
}

fn code_counts(codes: &[String]) -> HashMap<&str, usize> {
    let mut counts = HashMap::new();
    for code in codes {
        *counts.entry(code.as_str()).or_insert(0) += 1;
    }
    counts
}

fn assert_expected_codes_are_present(path: &Path, expected: &[String], actual: &[String]) {
    let expected_counts = code_counts(expected);
    let actual_counts = code_counts(actual);
    for (code, expected_count) in expected_counts {
        let actual_count = actual_counts.get(code).copied().unwrap_or_default();
        assert!(
            actual_count >= expected_count,
            "{} is missing expected diagnostic {code}: expected at least {expected_count}, got {actual_count}; all diagnostics: {actual:?}",
            path.display()
        );
    }
}

/// Byte ranges that SPEC section 17 makes opaque: the payload of every
/// `@extension` block, whose unknown bytes must survive verbatim.
///
/// Everything outside these ranges is structural, and SPEC section 18 item 2
/// requires it to use LF line endings.
fn opaque_payload_ranges(document: &marksheet_syntax::ParsedDocument) -> Vec<(usize, usize)> {
    document
        .source_map
        .extensions()
        .iter()
        .map(|extension| {
            let start = usize::try_from(extension.payload.start).expect("payload start fits usize");
            let end = usize::try_from(extension.payload.end).expect("payload end fits usize");
            (start, end)
        })
        .collect()
}

/// Whether `offset` falls inside one of the half-open `[start, end)` opaque
/// payload ranges.
///
/// The two questions asked of an offset are the same question. Of an existing
/// byte, it is whether that byte is payload data. Of an insertion point, it is
/// whether a byte inserted there extends the payload rather than disturbing the
/// structure around it — and `end` is the offset of the structural `@end`
/// line's first byte, so inserting at the end bound rewrites structure and the
/// bound is excluded either way.
fn is_inside_opaque_payload(ranges: &[(usize, usize)], offset: usize) -> bool {
    ranges
        .iter()
        .any(|&(start, end)| offset >= start && offset < end)
}

/// Asserts that no structural byte of `bytes` is a carriage return.
///
/// SPEC section 18 item 12 keeps opaque payload bytes other than CRLF, so the
/// LF-only rule is checked against structural content only.
fn assert_no_structural_carriage_return(path: &Path, bytes: &[u8], description: &str) {
    let document = parse(bytes);
    let ranges = opaque_payload_ranges(&document);
    for (offset, byte) in bytes.iter().enumerate() {
        assert!(
            *byte != b'\r' || is_inside_opaque_payload(&ranges, offset),
            "{} {description} must use LF line endings; a structural carriage return remains at byte {offset}",
            path.display()
        );
    }
}

fn assert_canonicalizes_cleanly(path: &Path, original: &[u8]) {
    let document = parse(original);
    assert!(
        !document.has_errors(),
        "{} should parse without errors before canonicalization: {:?}",
        path.display(),
        diagnostic_codes(&document)
    );
    assert_eq!(
        lossless_bytes(&document),
        original,
        "{} must preserve every source byte during a lossless parse",
        path.display()
    );

    let canonical = canonicalize(&document).unwrap_or_else(|diagnostics| {
        panic!("{} should canonicalize: {diagnostics:?}", path.display())
    });
    assert_no_structural_carriage_return(path, &canonical, "canonical output");

    let reparsed = parse(&canonical);
    assert!(
        !reparsed.has_errors(),
        "canonical output from {} must reparse without errors: {:?}",
        path.display(),
        diagnostic_codes(&reparsed)
    );
    let canonical_again = canonicalize(&reparsed).unwrap_or_else(|diagnostics| {
        panic!(
            "canonical output from {} must canonicalize again: {diagnostics:?}",
            path.display()
        )
    });
    assert_eq!(
        canonical_again,
        canonical,
        "canonicalization must be idempotent for {}",
        path.display()
    );

    // Canonicalization must also keep the document in the source form it
    // selected; the debug-only formatter assertions check this too, but this
    // is the only gate that runs in release.
    assert_eq!(
        document.source_form(),
        reparsed.source_form(),
        "canonicalizing {} must not change its source form",
        path.display()
    );

    // Losslessness, a clean reparse, and idempotence are all satisfied by a
    // rewrite that quietly changes what the document means: every one of them
    // holds while a one-cell named range collapses into a named cell, or a
    // markerless document's cell values are destroyed by a form change. SPEC
    // section 18 permits canonicalization to change spelling only, so the
    // last check is that the document still lowers to the same workbook.
    let source_text = String::from_utf8_lossy(original);
    let canonical_text = String::from_utf8_lossy(&canonical);
    semantics::assert_semantics_preserved(
        &format!("canonicalizing {}", path.display()),
        &semantics::SemanticSide {
            label: "source",
            source: Some(source_text.as_ref()),
            workbook: lowered_workbook(&document, path, "source"),
        },
        &semantics::SemanticSide {
            label: "canonical output",
            source: Some(canonical_text.as_ref()),
            workbook: lowered_workbook(&reparsed, path, "canonical output"),
        },
    );
}

fn lowered_workbook<'a>(
    document: &'a marksheet_syntax::ParsedDocument,
    path: &Path,
    description: &str,
) -> &'a Workbook {
    document
        .workbook
        .as_ref()
        .unwrap_or_else(|| panic!("{} {description} must lower to a workbook", path.display()))
}

#[test]
fn valid_conformance_diagnostics_match_sidecars_exactly() {
    for path in fixture_paths("tests/conformance/valid") {
        let document = parse(&source(&path));
        let actual = diagnostic_codes(&document);
        assert_eq!(
            actual,
            sidecar_codes(&path),
            "{} diagnostics must exactly match its sidecar, including warnings",
            path.display()
        );
        assert!(
            !document.has_errors(),
            "valid fixture {} emitted errors: {actual:?}",
            path.display()
        );
    }
}

#[test]
fn invalid_conformance_diagnostics_cover_sidecars_deterministically() {
    for path in fixture_paths("tests/conformance/invalid") {
        let input = source(&path);
        let document = parse(&input);
        let actual = diagnostic_codes(&document);
        assert!(
            document.has_errors(),
            "invalid fixture {} must emit at least one error; diagnostics: {actual:?}",
            path.display()
        );
        assert_expected_codes_are_present(&path, &sidecar_codes(&path), &actual);
        assert_eq!(
            diagnostic_codes(&parse(&input)),
            actual,
            "{} diagnostics must have a stable code order across parses",
            path.display()
        );
    }
}

/// The corpus gate above is only as strong as the meanings its fixtures
/// happen to carry, and no fixture currently declares a one-cell named range.
/// That construct is the smallest one whose meaning lives entirely in a
/// directive's spelling — `data!A1:A1` is a range that still yields `#VALUE!`
/// in scalar position, while `data!A1` is a scalar cell (SPEC section 13.4) —
/// so the semantic gate is pinned against it here rather than left to the
/// corpus.
#[test]
fn canonicalization_preserves_the_kind_of_a_one_cell_named_range() {
    let source = b"#!marksheet 0.1\n\
                   @name one_range = data!A1:A1\n\
                   @name one_cell = data!A1\n\
                   \n\
                   @sheet data \"Data\"\n\
                   \n\
                   @block A1 csv\n\
                   Value\n\
                   1\n\
                   @end\n";
    assert_canonicalizes_cleanly(Path::new("<one-cell named range>"), source);
}

/// SPEC section 18 item 12 is the only canonical rewrite that reaches inside an
/// opaque payload. `tests/conformance/valid/extension_payload_crlf.ms` carries
/// the corpus half of that coverage; this pins the half a checked fixture
/// cannot carry, because a lone carriage return anywhere in an extended source
/// is an `MS1101` error to the independent Python consumer that projects every
/// corpus file — the divergence `tests/conformance/README.md` records.
#[test]
fn canonicalization_normalizes_a_payload_crlf_and_keeps_other_payload_bytes() {
    let source = b"#!marksheet 0.1\n\
                   @use archive@1\n\
                   @extension archive@1 \"crlf_payload\"\n\
                   first=1\r\n\
                   lone\rbyte\n\
                   @end\n\
                   \n\
                   @sheet data \"Data\"\n\
                   @block A1 csv\n\
                   Value\n\
                   @end\n";
    assert_canonicalizes_cleanly(Path::new("<CRLF extension payload>"), source);

    let canonical = canonicalize(&parse(source)).expect("CRLF payload canonicalizes");
    assert!(
        !canonical.windows(2).any(|pair| pair == b"\r\n"),
        "item 12 normalizes an isolated payload CRLF to LF"
    );
    assert!(
        canonical.contains(&b'\r'),
        "item 12 preserves every other payload byte, including a lone carriage return"
    );
}

/// SPEC section 18 item 12 exempts a CRLF whose carriage return follows another
/// carriage return, and `\r\r\n` is the byte sequence that exemption exists
/// for: normalizing its CRLF would leave the surviving carriage return against
/// the new LF, so a second canonicalization would read the pair as a line
/// ending and delete a payload byte item 12 promises to preserve.
///
/// This is not a hypothetical shape.
/// `a_lone_carriage_return_is_diagnosed_unless_it_is_opaque_payload_data`
/// manufactures it from every payload CRLF in the corpus, so the exemption is
/// what lets `extension_payload_crlf.ms` be a fixture at all.
#[test]
fn canonicalization_keeps_a_payload_carriage_return_run_whole_and_idempotent() {
    let source = b"#!marksheet 0.1\n\
                   @use archive@1\n\
                   @extension archive@1 \"cr_run\"\n\
                   run\r\r\n\
                   tail\r\n\
                   @end\n\
                   \n\
                   @sheet data \"Data\"\n\
                   @block A1 csv\n\
                   Value\n\
                   @end\n";
    assert_canonicalizes_cleanly(Path::new("<carriage-return run payload>"), source);

    let canonical = canonicalize(&parse(source)).expect("carriage-return run canonicalizes");
    let payload = b"run\r\r\ntail\n";
    assert!(
        canonical
            .windows(payload.len())
            .any(|window| window == payload),
        "item 12 keeps a carriage-return run whole while normalizing the isolated CRLF beside it"
    );
    // Idempotence is what the exemption buys, and it is the property the old
    // rule lost: a second pass must not consume the run's trailing CRLF.
    let twice = canonicalize(&parse(&canonical)).expect("canonical output canonicalizes again");
    assert_eq!(twice, canonical);
}

/// The corpus half of item 12: a checked fixture whose opaque payload is
/// spelled with CRLF while every structural byte around it is LF, so canonical
/// output has to rewrite the payload and nothing else.
#[test]
fn extension_payload_crlf_fixture_normalizes_only_its_payload_line_endings() {
    let path = repository_root().join("tests/conformance/valid/extension_payload_crlf.ms");
    let input = source(&path);
    assert!(
        input.windows(2).any(|bytes| bytes == b"\r\n"),
        "fixture must still carry the CRLF payload it exists for"
    );
    let canonical = canonicalize(&parse(&input)).expect("valid CRLF payload fixture canonicalizes");
    assert!(
        !canonical.contains(&b'\r'),
        "every payload CRLF in this fixture is isolated, so canonical output is all LF"
    );
    assert!(
        canonical
            .windows(b"owner=finance\n\n  stable=true\n".len())
            .any(|window| window == b"owner=finance\n\n  stable=true\n"),
        "item 12 rewrites the line endings and preserves every other payload byte"
    );
}

#[test]
fn all_valid_fixtures_are_lossless_and_canonicalizable() {
    let mut fixtures = fixture_paths("tests/conformance/valid");
    fixtures.extend(fixture_paths("tests/roundtrip"));
    for path in fixtures {
        let input = source(&path);
        assert_canonicalizes_cleanly(&path, &input);
    }
}

/// Canonical output normalizes structural line endings, so any structural
/// position where a lone carriage return could slip through undiagnosed is a
/// position where `fmt` would silently rewrite a byte. Injecting one at every
/// byte offset of every valid fixture keeps that guarantee from regressing in a
/// code path no fixture happens to cover.
///
/// Opaque `@extension` payload interiors are exempt by SPEC sections 17 and 18
/// item 12: a carriage return there is unknown payload data that must survive
/// rather than a line ending. Payload offsets are therefore asserted the other
/// way round — no diagnostic, and canonical output that still carries the byte.
///
/// A structural injection can also relocate the byte into a payload, because
/// splitting an `@end` line makes the payload run on. That mutation damages the
/// document elsewhere, so the only guarantee left is the one that matters: the
/// byte is never silently rewritten.
#[test]
fn a_lone_carriage_return_is_diagnosed_unless_it_is_opaque_payload_data() {
    let mut fixtures = fixture_paths("tests/conformance/valid");
    fixtures.extend(fixture_paths("tests/roundtrip"));
    for path in fixtures {
        let input = source(&path);
        let payloads = opaque_payload_ranges(&parse(&input));
        for offset in 0..=input.len() {
            // Inserting before an LF spells a legal CRLF rather than a lone CR.
            if input.get(offset) == Some(&b'\n') {
                continue;
            }
            let mut mutated = input[..offset].to_vec();
            mutated.push(b'\r');
            mutated.extend_from_slice(&input[offset..]);
            let document = parse(&mutated);
            assert_eq!(
                lossless_bytes(&document),
                mutated,
                "{} must stay byte-identical after a carriage return at byte {offset}",
                path.display()
            );
            // Ranges from the unmutated input, so this asks whether the
            // inserted byte lands in a payload rather than in structure.
            if is_inside_opaque_payload(&payloads, offset) {
                assert!(
                    !document.has_errors(),
                    "{} must accept a carriage return at byte {offset} as opaque payload data: {:?}",
                    path.display(),
                    diagnostic_codes(&document)
                );
                let canonical = canonicalize(&document).unwrap_or_else(|diagnostics| {
                    panic!(
                        "{} must canonicalize with an opaque payload carriage return at byte {offset}: {diagnostics:?}",
                        path.display()
                    )
                });
                assert!(
                    canonical.contains(&b'\r'),
                    "{} must keep the opaque payload carriage return injected at byte {offset}",
                    path.display()
                );
                continue;
            }
            if is_inside_opaque_payload(&opaque_payload_ranges(&document), offset) {
                assert!(
                    !diagnostic_codes(&document).contains(&"MS1004".to_owned()),
                    "{} must not report a carriage return at byte {offset} as a line ending once it is payload data",
                    path.display()
                );
                if let Ok(canonical) = canonicalize(&document) {
                    assert!(
                        canonical.contains(&b'\r'),
                        "{} must keep the relocated payload carriage return injected at byte {offset}",
                        path.display()
                    );
                }
                continue;
            }
            assert!(
                document.has_errors(),
                "{} with a lone carriage return injected at byte {offset} parsed without errors, so canonical output would rewrite it silently",
                path.display()
            );
            assert!(
                canonicalize(&document).is_err(),
                "{} must refuse canonicalization with a lone carriage return at byte {offset}",
                path.display()
            );
        }
    }
}

#[test]
fn canonical_roundtrip_pair_matches_fixture() {
    let input_path = repository_root().join("tests/roundtrip/canonical_mixed_input.ms");
    let expected_path =
        repository_root().join("tests/roundtrip/canonical_mixed_input.canonical.ms");
    let document = parse(&source(&input_path));
    assert!(
        !document.has_errors(),
        "{} should parse cleanly: {:?}",
        input_path.display(),
        diagnostic_codes(&document)
    );
    assert_eq!(
        canonicalize(&document).expect("canonical mixed input must format"),
        source(&expected_path),
        "canonical round-trip output must match {}",
        expected_path.display()
    );
}

#[test]
fn crlf_input_is_lossless_but_canonical_output_is_lf() {
    let path = repository_root().join("tests/roundtrip/crlf_input.ms");
    let input = source(&path);
    assert!(input.windows(2).any(|bytes| bytes == b"\r\n"));
    let document = parse(&input);
    assert_eq!(lossless_bytes(&document), input);
    let canonical = canonicalize(&document).expect("valid CRLF fixture must canonicalize");
    assert!(!canonical.contains(&b'\r'));
}

#[test]
fn unknown_extension_fixture_stays_byte_identical_when_saved_losslessly() {
    let path = repository_root().join("tests/roundtrip/lossless_unknown_extension.ms");
    let input = source(&path);
    let document = parse(&input);
    assert!(
        !document.has_errors(),
        "unknown optional extensions may warn but must remain parseable: {:?}",
        diagnostic_codes(&document)
    );
    assert_eq!(lossless_bytes(&document), input);
}

#[test]
fn sparse_fixture_stores_only_declared_cells() {
    let path = repository_root().join("tests/conformance/valid/sparse_blocks.ms");
    let document = parse(&source(&path));
    assert!(!document.has_errors(), "{:?}", diagnostic_codes(&document));
    let workbook = document
        .workbook
        .expect("valid sparse fixture must lower to a workbook");
    let stored_cells = workbook
        .sheets
        .iter()
        .flat_map(|sheet| &sheet.items)
        .map(|item| match item {
            SheetItem::Block(block) => block.cells.iter().map(Vec::len).sum::<usize>(),
            SheetItem::Table(table) => table.block.cells.iter().map(Vec::len).sum::<usize>(),
            SheetItem::Fill(_)
            | SheetItem::Apply(_)
            | SheetItem::ColumnGeometry(_)
            | SheetItem::RowGeometry(_)
            | SheetItem::Extension(_) => 0,
        })
        .sum::<usize>();

    assert_eq!(
        stored_cells, 2,
        "only the two declared fields should be stored"
    );
    assert!(
        stored_cells < 1_000,
        "storage must remain proportional to declared fields rather than the million-row coordinate gap"
    );
}

#[test]
fn malformed_utf8_is_diagnosed_without_losing_bytes() {
    let input = b"#!marksheet 0.1\n@sheet main \"Main\"\n\xff";
    let document = parse(input);
    let codes = diagnostic_codes(&document);
    assert!(document.has_errors());
    assert!(
        codes.iter().any(|code| code == "MS1003"),
        "expected MS1003, got {codes:?}"
    );
    assert_eq!(lossless_bytes(&document), input);
    assert!(
        canonicalize(&document).is_err(),
        "invalid UTF-8 must not be rewritten"
    );
}

#[test]
fn utf8_bom_is_diagnosed_without_losing_bytes() {
    let input = b"\xef\xbb\xbf#!marksheet 0.1\n@sheet main \"Main\"\n";
    let document = parse(input);
    let codes = diagnostic_codes(&document);
    assert!(document.has_errors());
    assert!(
        codes.iter().any(|code| code == "MS1002"),
        "expected MS1002, got {codes:?}"
    );
    assert_eq!(lossless_bytes(&document), input);
    assert!(
        canonicalize(&document).is_err(),
        "a BOM must not be rewritten implicitly"
    );
}

#[test]
fn warning_only_documents_are_still_canonicalizable() {
    let document = parse(&source(
        &repository_root().join("tests/conformance/valid/all_core.ms"),
    ));
    assert!(
        document
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.severity == Severity::Warning)
    );
    assert!(!document.has_errors());
    assert!(canonicalize(&document).is_ok());
}

#[test]
fn header_like_comment_after_version_header_is_not_a_duplicate_header() {
    let source =
        b"#!marksheet 0.1\n#!marksheet note\n@sheet main \"Main\"\n@block A1 csv\nRetained\n@end\n";
    let document = parse(source);

    assert!(
        !diagnostic_codes(&document)
            .iter()
            .any(|code| code == "MS1001"),
        "header-like comments after the first line must not be version headers: {:?}",
        diagnostic_codes(&document)
    );
    assert!(!document.has_errors(), "{:?}", diagnostic_codes(&document));
    let workbook = document
        .workbook
        .as_ref()
        .expect("the valid document must retain its semantic workbook");
    assert_eq!(workbook.sheets.len(), 1);
    assert_eq!(workbook.sheets[0].id.as_str(), "main");
    assert_eq!(lossless_bytes(&document), source);

    let canonical = canonicalize(&document).expect("the valid document must canonicalize");
    assert!(
        canonical
            .windows(b"#!marksheet note\n".len())
            .any(|window| window == b"#!marksheet note\n"),
        "canonical output must retain the comment: {}",
        String::from_utf8_lossy(&canonical)
    );
}

#[test]
fn bare_csv_is_extension_independent_and_lossless() {
    let csv_path = repository_root().join("tests/conformance/valid/bare_csv.csv");
    let ms_path = repository_root().join("tests/conformance/valid/bare_csv.ms");
    let csv_source = source(&csv_path);
    let ms_source = source(&ms_path);
    assert_eq!(
        csv_source, ms_source,
        "the extension pair must contain identical bytes"
    );

    let csv_document = parse(&csv_source);
    let ms_document = parse(&ms_source);
    assert!(csv_document.is_bare_csv());
    assert!(ms_document.is_bare_csv());
    assert!(
        !csv_document.has_errors(),
        "CSV diagnostics: {:?}",
        diagnostic_codes(&csv_document)
    );
    assert!(
        !ms_document.has_errors(),
        "MS diagnostics: {:?}",
        diagnostic_codes(&ms_document)
    );
    assert_eq!(csv_document.workbook, ms_document.workbook);
    assert_eq!(lossless_bytes(&csv_document), csv_source.as_slice());
    assert_eq!(lossless_bytes(&ms_document), ms_source.as_slice());

    let canonical = canonicalize(&csv_document).expect("bare CSV must canonicalize");
    assert_eq!(
        canonical, csv_source,
        "already-canonical bare CSV remains bare and unchanged"
    );
    assert_eq!(
        canonicalize(&parse(&canonical)).expect("bare output must be idempotent"),
        canonical
    );
    assert!(!canonical.starts_with(b"#!marksheet"));
}

#[test]
fn bare_csv_lowers_to_the_implicit_sheet_and_a1_block_with_typed_values() {
    let document = parse(&source(
        &repository_root().join("tests/conformance/valid/bare_csv.csv"),
    ));
    assert!(document.is_bare_csv());
    let workbook = document
        .workbook
        .as_ref()
        .expect("valid bare CSV must lower to a workbook");
    assert_eq!(workbook.sheets.len(), 1);
    let sheet = &workbook.sheets[0];
    assert_eq!(sheet.id.as_str(), marksheet_syntax::BARE_CSV_SHEET_ID);
    assert_eq!(sheet.label, marksheet_syntax::BARE_CSV_SHEET_LABEL);
    let [SheetItem::Block(block)] = sheet.items.as_slice() else {
        panic!(
            "bare CSV must lower to one unnamed block: {:?}",
            sheet.items
        );
    };
    assert_eq!(block.anchor, Coordinate::new(1, 1).unwrap());
    assert_eq!(block.cells.len(), 3);
    assert_eq!(block.cells[0].len(), 6);
    assert_eq!(block.cells[1][1].value, Value::Number(4.0));
    assert_eq!(block.cells[1][2].value, Value::Boolean(true));
    assert!(matches!(block.cells[1][3].value, Value::Date(_)));
    assert!(matches!(
        &block.cells[1][4].value,
        Value::Formula(formula) if formula.as_str() == "=B2*2"
    ));
    assert_eq!(
        block.cells[1][5].value,
        Value::Text("line\nbreak".to_owned())
    );
}
