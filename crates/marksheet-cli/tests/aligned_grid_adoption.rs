use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_TEMP_DIRECTORY: AtomicU64 = AtomicU64::new(0);

const ALIGNED_GRID: &str = "Item │ Amount\nRent │ 1500\nTotal │ =B2\n";

#[test]
fn aligned_grid_commands_ignore_filename_extensions() {
    let temporary = TempDirectory::new("aligned-grid-commands");
    let paths = [
        temporary.path().join("budget.ms"),
        temporary.path().join("budget.csv"),
        temporary.path().join("budget.data"),
    ];
    for path in &paths {
        fs::write(path, ALIGNED_GRID).expect("write aligned-grid source");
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
        assert!(inspect.status.success(), "{}", text(&inspect.stderr));
        let inspect: serde_json::Value =
            serde_json::from_slice(&inspect.stdout).expect("inspect JSON");
        assert_eq!(inspect["workbook"]["sheets"][0]["id"], "sheet1");
        assert_eq!(inspect["workbook"]["sheets"][0]["label"], "Sheet 1");

        let calculation = marksheet()
            .args(["calc", "--sheet", "sheet1", "--range", "B3"])
            .arg(path)
            .output()
            .expect("CLI executes");
        assert!(
            calculation.status.success(),
            "{}",
            text(&calculation.stderr)
        );
        let calculation: serde_json::Value =
            serde_json::from_slice(&calculation.stdout).expect("calculation JSON");
        assert_eq!(calculation["cells"][0]["value"]["value"], 1500.0);

        let format_check = marksheet()
            .args(["fmt", "--check"])
            .arg(path)
            .output()
            .expect("CLI executes");
        assert!(
            format_check.status.success(),
            "{}: {}",
            path.display(),
            text(&format_check.stderr)
        );
    }
}

#[test]
fn aligned_grid_has_an_explicit_semantic_promotion_path() {
    let temporary = TempDirectory::new("aligned-grid-promotion");
    let source = temporary.path().join("budget.txt");
    let destination = temporary.path().join("budget.ms");
    fs::write(
        &source,
        "Name │ Note\nTea │ \"line\\nbreak, \\\"yes\\\"\"\n",
    )
    .expect("write aligned-grid source");

    let conversion = marksheet()
        .args(["convert", "--to", "marksheet", "--output"])
        .arg(&destination)
        .arg(&source)
        .output()
        .expect("CLI executes");
    assert!(
        conversion.status.success(),
        "stdout: {}; stderr: {}",
        text(&conversion.stdout),
        text(&conversion.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&conversion.stdout).expect("conversion report JSON");
    assert_eq!(report["source"]["format"], "marksheet");
    assert_eq!(report["destination"]["format"], "marksheet");
    assert_eq!(report["outcomes"][0]["feature"], "aligned_grid_promotion");

    let promoted = fs::read(&destination).expect("read promoted source");
    assert_eq!(
        promoted,
        b"#!marksheet 0.1\n@sheet sheet1 \"Sheet 1\"\n@block A1 csv\nName,Note\nTea,\"line\nbreak, \"\"yes\"\"\"\n@end\n"
    );
}

#[test]
fn aligned_ms_promotion_uses_a_collision_free_default_destination() {
    let temporary = TempDirectory::new("aligned-grid-default-promotion");
    let source = temporary.path().join("budget.ms");
    fs::write(&source, ALIGNED_GRID).expect("write aligned-grid source");

    let conversion = marksheet()
        .args(["convert", "--to", "marksheet"])
        .arg(&source)
        .output()
        .expect("CLI executes");
    assert!(
        conversion.status.success(),
        "stdout: {}; stderr: {}",
        text(&conversion.stdout),
        text(&conversion.stderr)
    );
    assert_eq!(
        fs::read_to_string(&source).expect("source remains readable"),
        ALIGNED_GRID
    );
    let promoted = temporary.path().join("budget.promoted.ms");
    assert!(
        fs::read(promoted)
            .expect("read default promoted destination")
            .starts_with(b"#!marksheet 0.1\n")
    );
}

#[test]
fn aligned_promotion_reports_parser_limits_before_selector_errors() {
    let temporary = TempDirectory::new("aligned-grid-limit-selector");
    let source = temporary.path().join("oversized.ms");
    let destination = temporary.path().join("output.ms");
    let mut value = "x".repeat(1024 * 1024 + 1);
    value.push_str(" │ B\n");
    fs::write(&source, value).expect("write oversized aligned grid");

    let conversion = marksheet()
        .args([
            "convert",
            "--to",
            "marksheet",
            "--sheet",
            "sheet1",
            "--output",
        ])
        .arg(&destination)
        .arg(&source)
        .output()
        .expect("CLI executes");
    assert_eq!(conversion.status.code(), Some(1));
    let report: serde_json::Value =
        serde_json::from_slice(&conversion.stdout).expect("conversion report JSON");
    assert_eq!(report["diagnostics"][0]["code"], "MS4101");
    assert_eq!(report["outcomes"][0]["feature"], "aligned_grid_promotion");
    assert!(
        !destination.exists(),
        "limited conversion must not write output"
    );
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
