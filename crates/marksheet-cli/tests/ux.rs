use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn marksheet() -> Command {
    Command::new(env!("CARGO_BIN_EXE_marksheet"))
}

fn workspace_file(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(relative)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).expect("UTF-8 CLI output")
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("marksheet-ux-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn init_test_and_calc_table_work_end_to_end() {
    let dir = TempDir::new("init-test-calc");
    let budget = dir.path.join("budget.ms");

    let init = marksheet()
        .args(["init", "--template", "budget"])
        .arg(&budget)
        .output()
        .expect("init runs");
    assert!(init.status.success(), "stderr: {}", text(&init.stderr));

    // Refuses to overwrite without --force.
    let second = marksheet()
        .args(["init", "--template", "table"])
        .arg(&budget)
        .output()
        .expect("init runs");
    assert_eq!(second.status.code(), Some(2));

    // `marksheet test` passes all assertions.
    let test_human = marksheet()
        .args(["test"])
        .arg(&budget)
        .output()
        .expect("test runs");
    assert!(
        test_human.status.success(),
        "stderr: {}",
        text(&test_human.stderr)
    );
    let stdout = text(&test_human.stdout);
    assert!(stdout.starts_with("PASS "), "stdout: {stdout}");
    assert!(stdout.contains("2/2 assertions passed"), "stdout: {stdout}");

    let test_json = marksheet()
        .args(["test", "--format", "json"])
        .arg(&budget)
        .output()
        .expect("test json runs");
    assert!(test_json.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&test_json.stdout).expect("valid json");
    assert_eq!(parsed["version"], "marksheet-test@1");
    assert_eq!(parsed["status"], "pass");
    assert_eq!(parsed["assertions_total"], 2);
    assert_eq!(parsed["assertions_passed"], 2);
    assert_eq!(parsed["assertions_failed"], 0);

    // Zero-arg `marksheet calc --format table` calculates every sheet and formats currency/percent.
    let calc_table = marksheet()
        .args(["calc", "--format", "table"])
        .arg(&budget)
        .output()
        .expect("calc table runs");
    assert!(
        calc_table.status.success(),
        "stderr: {}",
        text(&calc_table.stderr)
    );
    let rendered = text(&calc_table.stdout);
    assert!(rendered.contains("$2,480.00"), "rendered:\n{rendered}");
    assert!(rendered.contains("20.0%"), "rendered:\n{rendered}");
    assert!(rendered.contains("$1,984.00"), "rendered:\n{rendered}");
    assert!(rendered.contains('│'), "rendered:\n{rendered}");

    // Positional target `marksheet calc budget.ms summary!A1:B4 --format table --raw` works too.
    let calc_raw = marksheet()
        .args(["calc", "--format", "table", "--raw"])
        .arg(&budget)
        .arg("summary!A1:B4")
        .output()
        .expect("calc target runs");
    assert!(
        calc_raw.status.success(),
        "stderr: {}",
        text(&calc_raw.stderr)
    );
    let raw_text = text(&calc_raw.stdout);
    assert!(raw_text.contains("2480"), "raw:\n{raw_text}");
    assert!(!raw_text.contains("$2,480.00"), "raw:\n{raw_text}");
}

#[test]
fn test_command_reports_failing_assertions() {
    let dir = TempDir::new("test-fail");
    let path = dir.path.join("failing.ms");
    fs::write(
        &path,
        b"#!marksheet 0.1\n@use assertions@1\n@sheet s \"Sheet\"\n@block A1 pipe\nVal\n10\n@end\n@extension assertions@1 \"checks\"\nassert A2 = 10\nassert A2 = 99\n@end\n",
    )
    .expect("write");

    let run = marksheet()
        .args(["test", "--format", "json"])
        .arg(&path)
        .output()
        .expect("test runs");
    assert_eq!(run.status.code(), Some(1));
    let parsed: serde_json::Value = serde_json::from_slice(&run.stdout).expect("valid json");
    assert_eq!(parsed["status"], "fail");
    assert_eq!(parsed["assertions_total"], 2);
    assert_eq!(parsed["assertions_passed"], 1);
    assert_eq!(parsed["assertions_failed"], 1);
}

#[test]
fn align_and_promote_visual_tables() {
    let dir = TempDir::new("align-promote");
    let grid = dir.path.join("grid.ms");
    fs::write(
        &grid,
        "Item │ Qty │ Total\nA │ 2 │ =B2*10\nLongName │ 100 │ =B3*10\n",
    )
    .expect("write");

    let check_before = marksheet()
        .args(["align", "--check"])
        .arg(&grid)
        .output()
        .expect("align check");
    assert_eq!(check_before.status.code(), Some(1));

    let aligned = marksheet()
        .args(["align"])
        .arg(&grid)
        .output()
        .expect("align in-place");
    assert!(
        aligned.status.success(),
        "stderr: {}",
        text(&aligned.stderr)
    );

    let check_after = marksheet()
        .args(["align", "--check"])
        .arg(&grid)
        .output()
        .expect("align check after");
    assert!(check_after.status.success());

    let content = fs::read_to_string(&grid).expect("read aligned");
    let pipe_cols: Vec<usize> = content
        .lines()
        .map(|line| line.chars().position(|c| c == '│').unwrap())
        .collect();
    assert_eq!(pipe_cols[0], pipe_cols[1]);
    assert_eq!(pipe_cols[1], pipe_cols[2]);

    // Promote aligned grid to extended `.ms` with pipe encoding and custom sheet ID.
    let promoted_path = dir.path.join("promoted.ms");
    let promote = marksheet()
        .args([
            "promote",
            "--encoding",
            "pipe",
            "--sheet",
            "costs",
            "--label",
            "Costs",
            "--output",
        ])
        .arg(&promoted_path)
        .arg(&grid)
        .output()
        .expect("promote");
    assert!(
        promote.status.success(),
        "stderr: {}",
        text(&promote.stderr)
    );
    let promoted = fs::read_to_string(&promoted_path).expect("read promoted");
    assert!(promoted.starts_with("#!marksheet 0.1\n"));
    assert!(promoted.contains("@sheet costs \"Costs\""));
    assert!(promoted.contains("@block A1 pipe"));
}

#[test]
fn stdin_and_stdout_piping_and_human_inspect_get() {
    let budget = workspace_file("examples/budget.ms");
    let bytes = fs::read(&budget).expect("read example");

    let mut check_stdin = marksheet()
        .args(["check", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn check");
    check_stdin
        .stdin
        .as_mut()
        .unwrap()
        .write_all(&bytes)
        .expect("write stdin");
    let check_out = check_stdin.wait_with_output().expect("wait");
    assert!(
        check_out.status.success(),
        "stderr: {}",
        text(&check_out.stderr)
    );

    let convert_stdout = marksheet()
        .args([
            "convert", "--to", "csv", "--sheet", "inputs", "--range", "A1:C4", "--output", "-",
        ])
        .arg(&budget)
        .output()
        .expect("convert to stdout");
    assert!(
        convert_stdout.status.success(),
        "stderr: {}",
        text(&convert_stdout.stderr)
    );
    let csv = text(&convert_stdout.stdout);
    assert!(csv.starts_with("Item,Cost,Quantity\n"), "csv: {csv}");
    // Report went cleanly to stderr as valid JSON.
    let report: serde_json::Value =
        serde_json::from_slice(&convert_stdout.stderr).expect("report JSON on stderr");
    assert_eq!(report["schema"], "marksheet-conversion@1");

    let inspect_human = marksheet()
        .args(["inspect", "--format", "human"])
        .arg(&budget)
        .output()
        .expect("inspect human");
    assert!(inspect_human.status.success());
    let inspect_text = text(&inspect_human.stdout);
    assert!(inspect_text.contains("Sheets (2):"), "out:\n{inspect_text}");
    assert!(inspect_text.contains("tax_rate"), "out:\n{inspect_text}");

    let get_human = marksheet()
        .args(["get", "--format", "human"])
        .arg(&budget)
        .arg("summary!A1:B4")
        .output()
        .expect("get human");
    assert!(get_human.status.success());
    let get_text = text(&get_human.stdout);
    assert!(get_text.contains("2060"), "out:\n{get_text}");
}
