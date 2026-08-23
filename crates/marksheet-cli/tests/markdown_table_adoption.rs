use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_TEMP_DIRECTORY: AtomicU64 = AtomicU64::new(0);

const MARKDOWN_TABLE: &str =
    "| Item | Amount |\n| --- | ---: |\n| Rent | 1500 |\n| Total | =B2 |\n";

#[test]
fn markdown_table_commands_use_contents_not_extensions() {
    let temporary = TempDirectory::new("markdown-commands");
    for extension in ["ms", "md", "csv", "data"] {
        let path = temporary.path().join(format!("budget.{extension}"));
        fs::write(&path, MARKDOWN_TABLE).expect("write Markdown table");

        let check = marksheet().arg("check").arg(&path).output().unwrap();
        assert!(check.status.success(), "{}", text(&check.stderr));

        let calculation = marksheet()
            .args(["calc", "--sheet", "sheet1", "--range", "B3"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            calculation.status.success(),
            "{}",
            text(&calculation.stderr)
        );
        let result: serde_json::Value = serde_json::from_slice(&calculation.stdout).unwrap();
        assert_eq!(result["cells"][0]["value"]["value"], 1500.0);
    }
}

#[test]
fn markdown_table_promotes_without_treating_the_delimiter_as_data() {
    let temporary = TempDirectory::new("markdown-promotion");
    let source = temporary.path().join("budget.ms");
    fs::write(&source, MARKDOWN_TABLE).expect("write Markdown table");

    let conversion = marksheet()
        .args(["convert", "--to", "marksheet"])
        .arg(&source)
        .output()
        .unwrap();
    assert!(
        conversion.status.success(),
        "stdout: {}; stderr: {}",
        text(&conversion.stdout),
        text(&conversion.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&conversion.stdout).unwrap();
    assert_eq!(report["outcomes"][0]["feature"], "markdown_table_promotion");
    assert_eq!(fs::read_to_string(&source).unwrap(), MARKDOWN_TABLE);
    assert_eq!(
        fs::read(temporary.path().join("budget.promoted.ms")).unwrap(),
        b"#!marksheet 0.1\n@sheet sheet1 \"Sheet 1\"\n@block A1 csv\nItem,Amount\nRent,1500\nTotal,=B2\n@end\n"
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
