use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_TEMP_DIRECTORY: AtomicU64 = AtomicU64::new(0);

const BARE_CSV: &[u8] = b"Item,Amount\nRent,1500\nTotal,=B2\n";

#[test]
fn bare_csv_commands_ignore_filename_extensions() {
    let temporary = TempDirectory::new("bare-csv-commands");
    let paths = [
        temporary.path().join("budget.csv"),
        temporary.path().join("budget.ms"),
        temporary.path().join("budget.data"),
    ];
    for path in &paths {
        fs::write(path, BARE_CSV).expect("write bare CSV source");
    }

    for path in &paths {
        let check = marksheet()
            .arg("check")
            .arg(path)
            .output()
            .expect("CLI executes");
        assert!(
            check.status.success(),
            "{}: {}",
            path.display(),
            text(&check.stderr)
        );

        let inspect = marksheet()
            .arg("inspect")
            .arg(path)
            .output()
            .expect("CLI executes");
        assert!(
            inspect.status.success(),
            "{}: {}",
            path.display(),
            text(&inspect.stderr)
        );
        let inspect: serde_json::Value =
            serde_json::from_slice(&inspect.stdout).expect("inspect JSON");
        assert_eq!(inspect["workbook"]["sheets"][0]["id"], "sheet1");
        assert_eq!(inspect["workbook"]["sheets"][0]["label"], "Sheet 1");

        let get = marksheet()
            .arg("get")
            .arg(path)
            .arg("sheet1!A1:B1")
            .output()
            .expect("CLI executes");
        assert!(
            get.status.success(),
            "{}: {}",
            path.display(),
            text(&get.stderr)
        );
        let get: serde_json::Value = serde_json::from_slice(&get.stdout).expect("get JSON");
        assert_eq!(get["target"]["sheet"], "sheet1");
        assert_eq!(get["cells"][0]["authored"]["value"], "Item");
        assert_eq!(get["cells"][1]["authored"]["value"], "Amount");

        let calculation = marksheet()
            .args(["calc", "--sheet", "sheet1", "--range", "B3"])
            .arg(path)
            .output()
            .expect("CLI executes");
        assert!(
            calculation.status.success(),
            "{}: {}",
            path.display(),
            text(&calculation.stderr)
        );
        let calculation: serde_json::Value =
            serde_json::from_slice(&calculation.stdout).expect("calculation JSON");
        assert_eq!(calculation["selection"]["sheet"], "sheet1");
        assert_eq!(calculation["cells"][0]["value"]["value"], 1500.0);
    }
}

#[test]
fn bare_csv_conversion_uses_contents_and_promotes_only_on_request() {
    let temporary = TempDirectory::new("bare-csv-conversion");
    let sources = [
        temporary.path().join("budget.csv"),
        temporary.path().join("budget.ms"),
        temporary.path().join("budget.data"),
    ];
    for source in &sources {
        fs::write(source, BARE_CSV).expect("write bare CSV source");
    }

    let xlsx_outputs = [
        temporary.path().join("from-csv.xlsx"),
        temporary.path().join("from-ms.xlsx"),
        temporary.path().join("from-data.xlsx"),
    ];
    let conversions = sources
        .iter()
        .zip(&xlsx_outputs)
        .map(|(source, output)| {
            convert(
                source,
                "xlsx",
                &["--output", output.to_str().expect("UTF-8 output path")],
            )
        })
        .collect::<Vec<_>>();
    for conversion in &conversions {
        assert!(
            conversion.status.success(),
            "stderr: {}",
            text(&conversion.stderr)
        );
        let conversion_report = report(conversion);
        assert_eq!(conversion_report["source"]["format"], "marksheet");
        assert_eq!(conversion_report["destination"]["format"], "xlsx");
    }
    assert_eq!(conversions[0].stdout, conversions[1].stdout);
    assert_eq!(conversions[0].stdout, conversions[2].stdout);
    assert_eq!(
        fs::read(&xlsx_outputs[0]).expect("read CSV-named XLSX"),
        fs::read(&xlsx_outputs[1]).expect("read MS-named XLSX")
    );
    assert_eq!(
        fs::read(&xlsx_outputs[0]).expect("read CSV-named XLSX"),
        fs::read(&xlsx_outputs[2]).expect("read unrelated-named XLSX")
    );

    let renamed_xlsx = temporary.path().join("workbook.payload");
    fs::copy(&xlsx_outputs[0], &renamed_xlsx).expect("copy XLSX under unrelated extension");
    let imported = temporary.path().join("imported.ms");
    let xlsx_import = convert(
        &renamed_xlsx,
        "marksheet",
        &["--output", imported.to_str().expect("UTF-8 output path")],
    );
    assert!(
        xlsx_import.status.success(),
        "stderr: {}",
        text(&xlsx_import.stderr)
    );
    assert_eq!(report(&xlsx_import)["source"]["format"], "xlsx");
    assert!(
        fs::read(&imported)
            .expect("read imported Marksheet")
            .starts_with(b"#!marksheet 0.1\n")
    );

    let promoted = temporary.path().join("promoted.ms");
    let promotion = convert(
        &sources[1],
        "marksheet",
        &[
            "--output",
            promoted.to_str().expect("UTF-8 output path"),
            "--sheet",
            "records",
            "--label",
            "Records",
            "--range",
            "A1:B3",
        ],
    );
    assert!(
        promotion.status.success(),
        "stderr: {}",
        text(&promotion.stderr)
    );
    let promotion_report = report(&promotion);
    assert_eq!(promotion_report["source"]["format"], "csv");
    assert_eq!(promotion_report["destination"]["format"], "marksheet");
    let promoted_source = fs::read(&promoted).expect("read promoted Marksheet");
    assert!(promoted_source.starts_with(b"#!marksheet 0.1\n"));
    assert!(
        promoted_source
            .windows(b"@sheet records \"Records\"".len())
            .any(|window| window == b"@sheet records \"Records\"")
    );
}

#[test]
fn bare_csv_zip_signature_is_not_misclassified_as_xlsx() {
    let temporary = TempDirectory::new("bare-csv-zip-signature");
    let source = temporary.path().join("zip-looking.csv");
    let payload = b"PK\x03\x04\n";
    fs::write(&source, payload).expect("write ZIP-looking bare CSV");
    let output = temporary.path().join("zip-looking.csv.out");

    let conversion = convert(
        &source,
        "csv",
        &[
            "--output",
            output.to_str().expect("UTF-8 output path"),
            "--sheet",
            "sheet1",
            "--range",
            "A1",
        ],
    );

    assert!(
        conversion.status.success(),
        "stdout: {}; stderr: {}",
        text(&conversion.stdout),
        text(&conversion.stderr)
    );
    assert_eq!(report(&conversion)["source"]["format"], "marksheet");
    assert_eq!(fs::read(output).expect("read converted CSV"), payload);
}

#[test]
fn malformed_zip_candidates_still_report_xlsx_failures() {
    let temporary = TempDirectory::new("malformed-zip-candidate");
    let source = temporary.path().join("broken.payload");
    fs::write(&source, b"PK\x03\x04\xff").expect("write malformed ZIP candidate");
    let output = temporary.path().join("broken.ms");

    let conversion = convert(
        &source,
        "marksheet",
        &["--output", output.to_str().expect("UTF-8 output path")],
    );

    assert_eq!(conversion.status.code(), Some(1));
    assert!(!output.exists(), "invalid ZIP candidate must not write");
    let conversion_report = report(&conversion);
    assert_eq!(conversion_report["source"]["format"], "xlsx");
    assert_eq!(conversion_report["destination"]["format"], "marksheet");
    assert_eq!(conversion_report["fidelity"], "unsupported");
}

#[test]
fn bare_csv_promotion_preserves_payload_bytes() {
    let temporary = TempDirectory::new("bare-csv-payload-promotion");
    let source = temporary.path().join("source.data");
    let payload = b"@end\r\n=1+1\r\n42";
    fs::write(&source, payload).expect("write bare CSV payload");
    let output = temporary.path().join("promoted.ms");

    let conversion = convert(
        &source,
        "marksheet",
        &["--output", output.to_str().expect("UTF-8 output path")],
    );

    assert!(
        conversion.status.success(),
        "stdout: {}; stderr: {}",
        text(&conversion.stdout),
        text(&conversion.stderr)
    );
    let conversion_report = report(&conversion);
    assert_eq!(conversion_report["source"]["format"], "csv");
    assert_eq!(conversion_report["destination"]["format"], "marksheet");
    assert_eq!(
        fs::read(output).expect("read promoted Marksheet"),
        b"#!marksheet 0.1\n@sheet sheet1 \"Sheet 1\"\n@block A1 csv\n\"@end\"\r\n=1+1\r\n42\n@end\n"
    );
}

#[test]
fn bare_csv_promotion_preserves_unknown_functions_without_importing_them() {
    let temporary = TempDirectory::new("bare-csv-unknown-function-promotion");
    let source = temporary.path().join("source.data");
    let payload = b"\"=XLOOKUP(A1,A1:A2,B1:B2)\"\n";
    fs::write(&source, payload).expect("write bare CSV formula");
    let output = temporary.path().join("promoted.ms");

    let conversion = convert(
        &source,
        "marksheet",
        &["--output", output.to_str().expect("UTF-8 output path")],
    );

    assert!(
        conversion.status.success(),
        "stdout: {}; stderr: {}",
        text(&conversion.stdout),
        text(&conversion.stderr)
    );
    let conversion_report = report(&conversion);
    assert_eq!(conversion_report["fidelity"], "lossless");
    assert_eq!(
        conversion_report["outcomes"][0]["feature"],
        "bare_csv_promotion"
    );
    assert_eq!(
        fs::read(output).expect("read promoted Marksheet"),
        b"#!marksheet 0.1\n@sheet sheet1 \"Sheet 1\"\n@block A1 csv\n\"=XLOOKUP(A1,A1:A2,B1:B2)\"\n@end\n"
    );
}

#[test]
fn invalid_bare_csv_without_selectors_reports_the_source_failure() {
    let temporary = TempDirectory::new("invalid-bare-csv-promotion");
    let source = temporary.path().join("source.data");
    fs::write(&source, b"").expect("write invalid bare CSV source");
    let output = temporary.path().join("promoted.ms");

    let conversion = convert(
        &source,
        "marksheet",
        &["--output", output.to_str().expect("UTF-8 output path")],
    );

    assert_eq!(conversion.status.code(), Some(1));
    assert!(!output.exists(), "invalid source must not write");
    let conversion_report = report(&conversion);
    assert_eq!(
        conversion_report["outcomes"][0]["feature"],
        "bare_csv_promotion"
    );
    assert!(
        conversion_report["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("MS1101"))
    );
}

#[test]
fn resource_limited_bare_csv_without_selectors_reports_a_resource_failure() {
    let temporary = TempDirectory::new("resource-limited-bare-csv-promotion");
    let source = temporary.path().join("source.data");
    fs::write(&source, vec![b'x'; 1024 * 1024 + 1]).expect("write oversized bare CSV field");
    let output = temporary.path().join("promoted.ms");

    let conversion = convert(
        &source,
        "marksheet",
        &["--output", output.to_str().expect("UTF-8 output path")],
    );

    assert_eq!(conversion.status.code(), Some(1));
    assert!(!output.exists(), "resource-limited source must not write");
    let conversion_report = report(&conversion);
    assert_eq!(conversion_report["diagnostics"][0]["code"], "MS4101");
    assert!(
        conversion_report["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("MS1102"))
    );
}

#[test]
fn bare_csv_promotion_refuses_identity_changes_that_would_stale_formulas() {
    let temporary = TempDirectory::new("bare-csv-identity-promotion");
    let source = temporary.path().join("source.data");
    fs::write(&source, b"1\n=sheet1!A1\n").expect("write bare CSV formula");
    let output = temporary.path().join("renamed.ms");

    let conversion = convert(
        &source,
        "marksheet",
        &[
            "--output",
            output.to_str().expect("UTF-8 output path"),
            "--sheet",
            "records",
            "--label",
            "Records",
            "--range",
            "A1:A2",
        ],
    );

    assert_eq!(conversion.status.code(), Some(1));
    assert!(!output.exists(), "identity-changing reshape must not write");
    let conversion_report = report(&conversion);
    assert_eq!(
        conversion_report["outcomes"][0]["feature"],
        "source_workbook"
    );
    assert!(
        conversion_report["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("MS2103"))
    );

    let strict_output = temporary.path().join("strict-renamed.ms");
    fs::write(&strict_output, b"existing destination").expect("write sentinel");
    let strict = convert(
        &source,
        "marksheet",
        &[
            "--strict",
            "--output",
            strict_output.to_str().expect("UTF-8 output path"),
            "--sheet",
            "records",
            "--label",
            "Records",
            "--range",
            "A1:A2",
        ],
    );
    assert_eq!(strict.status.code(), Some(1));
    assert_eq!(
        fs::read(strict_output).expect("read sentinel"),
        b"existing destination"
    );
}

#[test]
fn bare_csv_reshape_keeps_preexisting_evaluation_outcomes_lenient() {
    let temporary = TempDirectory::new("bare-csv-existing-evaluation-outcome");
    let source = temporary.path().join("source.data");
    fs::write(&source, b"=unknown_name\n").expect("write bare CSV formula");
    let output = temporary.path().join("reshaped.ms");

    let conversion = convert(
        &source,
        "marksheet",
        &[
            "--output",
            output.to_str().expect("UTF-8 output path"),
            "--sheet",
            "records",
            "--label",
            "Records",
            "--range",
            "A1",
        ],
    );

    assert!(
        conversion.status.success(),
        "stderr: {}",
        text(&conversion.stderr)
    );
    let check = marksheet()
        .arg("check")
        .arg(output)
        .output()
        .expect("CLI executes");
    assert_eq!(check.status.code(), Some(1));
    assert!(text(&check.stderr).contains("error[MS2103]"));
}

#[test]
fn bare_csv_reshape_keeps_preexisting_cycles_in_lenient_and_strict_modes() {
    let temporary = TempDirectory::new("bare-csv-existing-cycle");
    let source = temporary.path().join("source.data");
    fs::write(&source, b"=A2\n=A1\n").expect("write bare CSV cycle");
    let reshaped = temporary.path().join("reshaped.ms");

    let lenient = convert(
        &source,
        "marksheet",
        &[
            "--output",
            reshaped.to_str().expect("UTF-8 output path"),
            "--sheet",
            "records",
            "--label",
            "Records",
            "--range",
            "A1:A2",
        ],
    );
    assert!(
        lenient.status.success(),
        "stderr: {}",
        text(&lenient.stderr)
    );
    let check = marksheet()
        .arg("check")
        .arg(&reshaped)
        .output()
        .expect("CLI executes");
    assert_eq!(check.status.code(), Some(1));
    assert!(text(&check.stderr).contains("error[MS2303]"));

    let strict_output = temporary.path().join("strict.ms");
    let strict = convert(
        &source,
        "marksheet",
        &[
            "--strict",
            "--output",
            strict_output.to_str().expect("UTF-8 output path"),
            "--sheet",
            "records",
            "--label",
            "Records",
            "--range",
            "A1:A2",
        ],
    );
    assert!(strict.status.success(), "stderr: {}", text(&strict.stderr));
    let strict_check = marksheet()
        .arg("check")
        .arg(strict_output)
        .output()
        .expect("CLI executes");
    assert_eq!(strict_check.status.code(), Some(1));
    assert!(text(&strict_check.stderr).contains("error[MS2303]"));
}

#[test]
fn bare_csv_reshape_refuses_replaced_cycles_with_the_same_size() {
    let temporary = TempDirectory::new("bare-csv-replaced-cycle");
    let source = temporary.path().join("source.data");
    // At A1:A3, only the first formula is self-referential. Moving the same
    // bytes to A2:A4 instead makes the second formula self-referential.
    fs::write(&source, b"=A1\n=A3\n0\n").expect("write bare CSV cycle");
    let output = temporary.path().join("reshaped.ms");
    fs::write(&output, b"existing destination").expect("write sentinel");

    let conversion = convert(
        &source,
        "marksheet",
        &[
            "--output",
            output.to_str().expect("UTF-8 output path"),
            "--sheet",
            "records",
            "--label",
            "Records",
            "--range",
            "A2:A4",
        ],
    );

    assert_eq!(conversion.status.code(), Some(1));
    assert_eq!(
        fs::read(output).expect("read sentinel"),
        b"existing destination"
    );
    assert!(
        report(&conversion)["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("MS2303"))
    );
}

fn convert(source: &Path, target: &str, extra: &[&str]) -> Output {
    let mut command = marksheet();
    command.arg("convert").arg("--to").arg(target);
    command.args(extra).arg(source);
    command.output().expect("CLI executes")
}

fn report(output: &Output) -> serde_json::Value {
    assert!(output.stderr.is_empty(), "stderr: {}", text(&output.stderr));
    serde_json::from_slice(&output.stdout).expect("conversion report JSON")
}

fn marksheet() -> Command {
    Command::new(env!("CARGO_BIN_EXE_marksheet"))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

struct TempDirectory {
    path: PathBuf,
}

impl TempDirectory {
    fn new(name: &str) -> Self {
        let sequence = NEXT_TEMP_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "marksheet-cli-{name}-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&path).expect("create temporary directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}
