use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_TEMP_DIRECTORY: AtomicU64 = AtomicU64::new(0);

#[test]
fn bare_csv_exports_losslessly_to_both_visual_forms_without_selectors() {
    let temporary = TempDirectory::new("implicit-visual-export");
    let source = temporary.path().join("people.csv");
    fs::write(&source, "Name,Note\nAda,A | B\n").unwrap();

    let aligned = temporary.path().join("people.aligned.ms");
    let aligned_result = convert(&source, "aligned-grid", &aligned, &["--strict"]);
    assert!(
        aligned_result.status.success(),
        "stdout: {}; stderr: {}",
        text(&aligned_result.stdout),
        text(&aligned_result.stderr)
    );
    let aligned_report = report(&aligned_result);
    assert_eq!(aligned_report["fidelity"], "lossless");
    assert_eq!(aligned_report["destination"]["version"], "aligned-grid@0.1");
    assert_eq!(
        fs::read_to_string(&aligned).unwrap(),
        "Name │ Note\nAda │ A | B\n"
    );

    let markdown = temporary.path().join("people.markdown.ms");
    let markdown_result = convert(&source, "markdown-table", &markdown, &["--strict"]);
    assert!(
        markdown_result.status.success(),
        "stdout: {}; stderr: {}",
        text(&markdown_result.stdout),
        text(&markdown_result.stderr)
    );
    let markdown_report = report(&markdown_result);
    assert_eq!(markdown_report["fidelity"], "lossless");
    assert_eq!(
        markdown_report["destination"]["version"],
        "markdown-table@0.1"
    );
    assert_eq!(
        fs::read_to_string(&markdown).unwrap(),
        "|Name|Note|\n|---|---|\n|Ada|A \\| B|\n"
    );
}

#[test]
fn visual_exports_use_collision_free_ms_defaults() {
    let temporary = TempDirectory::new("visual-defaults");
    let source = temporary.path().join("grid.ms");
    let original = "A │ B\n1 │ 2\n";
    fs::write(&source, original).unwrap();

    let aligned = marksheet()
        .args(["convert", "--to", "aligned-grid"])
        .arg(&source)
        .output()
        .unwrap();
    assert!(aligned.status.success(), "{}", text(&aligned.stderr));
    assert!(temporary.path().join("grid.aligned.ms").exists());

    let markdown = marksheet()
        .args(["convert", "--to", "markdown-table"])
        .arg(&source)
        .output()
        .unwrap();
    assert!(markdown.status.success(), "{}", text(&markdown.stderr));
    assert!(temporary.path().join("grid.markdown.ms").exists());
    assert_eq!(fs::read_to_string(source).unwrap(), original);
}

#[test]
fn extended_visual_export_requires_selection_and_strict_refuses_omissions() {
    let temporary = TempDirectory::new("visual-selection");
    let source = temporary.path().join("book.ms");
    fs::write(
        &source,
        "#!marksheet 0.1\n@sheet data \"Data\"\n@block B2 csv\nA,B\n1,2\n@end\n",
    )
    .unwrap();
    let missing_output = temporary.path().join("missing.ms");
    let missing = convert(&source, "aligned-grid", &missing_output, &[]);
    assert_eq!(missing.status.code(), Some(1));
    assert_eq!(report(&missing)["diagnostics"][0]["code"], "MS4106");
    assert!(!missing_output.exists());

    let strict_output = temporary.path().join("strict.ms");
    let strict = convert(
        &source,
        "markdown-table",
        &strict_output,
        &["--sheet", "data", "--range", "B2:C3", "--strict"],
    );
    assert_eq!(strict.status.code(), Some(1));
    assert_eq!(report(&strict)["fidelity"], "lossy");
    assert!(!strict_output.exists());

    let selected_output = temporary.path().join("selected.md");
    let selected = convert(
        &source,
        "markdown-table",
        &selected_output,
        &["--sheet", "data", "--range", "B2:C3"],
    );
    assert!(selected.status.success(), "{}", text(&selected.stderr));
    assert_eq!(
        fs::read_to_string(selected_output).unwrap(),
        "|A|B|\n|---|---|\n|1|2|\n"
    );
}

#[test]
fn visual_export_rejects_one_column_without_artifact() {
    let temporary = TempDirectory::new("visual-one-column");
    let source = temporary.path().join("one.csv");
    fs::write(&source, "A\n1\n").unwrap();
    for target in ["aligned-grid", "markdown-table"] {
        let output = temporary.path().join(format!("{target}.ms"));
        let result = convert(&source, target, &output, &[]);
        assert_eq!(result.status.code(), Some(1));
        assert_eq!(report(&result)["diagnostics"][0]["code"], "MS4105");
        assert!(!output.exists());
    }
}

#[test]
fn visual_export_rejects_formula_references_outside_the_selected_rectangle() {
    let temporary = TempDirectory::new("visual-relocation-cycle");
    let source = temporary.path().join("cycle.ms");
    fs::write(
        &source,
        "#!marksheet 0.1\n@sheet data \"Data\"\n@block B2 csv\n1,=B1\n@end\n",
    )
    .unwrap();
    let output = temporary.path().join("cycle.aligned.ms");
    let result = convert(
        &source,
        "aligned-grid",
        &output,
        &["--sheet", "data", "--range", "B2:C2"],
    );
    assert_eq!(result.status.code(), Some(1));
    let report = report(&result);
    assert_eq!(report["fidelity"], "unsupported");
    assert!(
        report["diagnostics"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("outside selected range"))
    );
    assert!(!output.exists());
}

#[test]
fn visual_export_relocates_selected_formula_references_before_re_admission() {
    let temporary = TempDirectory::new("visual-relocation-formula");
    let source = temporary.path().join("formula.ms");
    fs::write(
        &source,
        "#!marksheet 0.1\n@sheet data \"Data\"\n@block B2 csv\n1,=B2\n@end\n",
    )
    .unwrap();
    let output = temporary.path().join("formula.aligned.ms");
    let result = convert(
        &source,
        "aligned-grid",
        &output,
        &["--sheet", "data", "--range", "B2:C2"],
    );
    assert!(
        result.status.success(),
        "stdout: {}; stderr: {}",
        text(&result.stdout),
        text(&result.stderr)
    );
    assert_eq!(fs::read_to_string(output).unwrap(), "1 │ =A1\n");
    assert_eq!(report(&result)["fidelity"], "lossy");
}

#[test]
fn visual_export_keeps_an_existing_cycle_in_lenient_mode() {
    let temporary = TempDirectory::new("visual-existing-cycle");
    let source = temporary.path().join("cycle.csv");
    fs::write(&source, "A,=B1\n").unwrap();
    let output = temporary.path().join("cycle.aligned.ms");
    let result = convert(&source, "aligned-grid", &output, &[]);
    assert!(
        result.status.success(),
        "stdout: {}; stderr: {}",
        text(&result.stdout),
        text(&result.stderr)
    );
    assert_eq!(fs::read_to_string(output).unwrap(), "A │ =B1\n");
}

fn convert(source: &Path, target: &str, output: &Path, options: &[&str]) -> std::process::Output {
    marksheet()
        .args(["convert", "--to", target, "--output"])
        .arg(output)
        .args(options)
        .arg(source)
        .output()
        .expect("CLI executes")
}

fn marksheet() -> Command {
    Command::new(env!("CARGO_BIN_EXE_marksheet"))
}

fn report(output: &std::process::Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).expect("conversion report JSON")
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
