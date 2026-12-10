//! Command-line interface for inspecting, validating, formatting, calculating,
//! editing, comparing, testing, and converting Marksheet workbooks.
//!
//! The command layer deliberately stays thin: parsing and serialization remain
//! in `marksheet-syntax`, so native clients and future bindings observe the
//! same behavior.

mod automation;
mod commands;
mod lsp;
mod mcp;
mod render;
mod ux;

use std::{path::PathBuf, process::ExitCode};

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(
    name = "marksheet",
    version,
    about = "Inspect, validate, test, calculate, edit, compare, and convert Marksheet workbooks"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the Marksheet language server over standard input/output.
    Lsp,
    /// Run the native Marksheet Model Context Protocol (MCP) server over stdio.
    Mcp {
        /// Workspace root directory that confines all file tool operations.
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
    },
    /// Validate Marksheet source and report all recoverable diagnostics.
    Check {
        /// Diagnostic output format.
        #[arg(long, value_enum, default_value_t = OutputFormat::Human)]
        format: OutputFormat,
        /// Marksheet workbook to validate (use `-` for standard input).
        path: PathBuf,
    },
    /// Validate a workbook and execute all `assertions@1` checks.
    Test {
        /// Output format (`human` or `json`).
        #[arg(long, value_enum, default_value_t = OutputFormat::Human)]
        format: OutputFormat,
        /// Marksheet workbook to test (use `-` for standard input).
        path: PathBuf,
    },
    /// Inspect workbook structure, names, tables, extensions, and diagnostics.
    Inspect {
        /// Output format (`json` by default for automation, or `human`).
        #[arg(long, value_enum, default_value_t = OutputFormat::Json)]
        format: OutputFormat,
        /// Marksheet workbook to inspect (use `-` for standard input).
        path: PathBuf,
    },
    /// Read an explicit sheet-qualified range, workbook name, or table.
    Get {
        /// Marksheet workbook to query (use `-` for standard input).
        path: PathBuf,
        /// Stable name/table ID or a target such as `inputs!A1:B4`.
        target: String,
        /// Include calculated values alongside authored source values.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        calculated: bool,
        /// Output format (`json` by default for automation, or `human`).
        #[arg(long, value_enum, default_value_t = OutputFormat::Json)]
        format: OutputFormat,
    },
    /// Apply one source-aware cell or single-cell-name edit atomically.
    Set {
        /// Marksheet workbook to edit.
        path: PathBuf,
        /// Stable single-cell name or target such as `inputs!G2`.
        target: String,
        /// Strict scalar spelling or formula beginning with `=`.
        #[arg(allow_hyphen_values = true)]
        value_or_formula: String,
    },
    /// Append one source-aware table data row atomically.
    AppendTableRow {
        /// Marksheet workbook to edit.
        path: PathBuf,
        /// Stable table identifier.
        table: String,
        /// One strict scalar spelling per table column, in header order.
        #[arg(long = "value", allow_hyphen_values = true)]
        values: Vec<String>,
    },
    /// Explicitly rewrite a workbook using canonical Marksheet formatting.
    Fmt {
        /// Exit nonzero when the workbook is not canonically formatted.
        #[arg(long)]
        check: bool,
        /// Formatting result output format.
        #[arg(long, value_enum, default_value_t = OutputFormat::Human)]
        format: OutputFormat,
        /// Marksheet workbook to format.
        path: PathBuf,
    },
    /// Pretty-align columns in an aligned-grid (`│`) or Markdown-table (`|`) file.
    Align {
        /// Exit nonzero if the file is not already column-aligned.
        #[arg(long)]
        check: bool,
        /// Destination file (`-` for standard output; defaults to in-place update).
        #[arg(long)]
        output: Option<PathBuf>,
        /// Visual-table Marksheet file to align (use `-` for standard input).
        path: PathBuf,
    },
    /// Explicitly promote bare CSV, aligned-grid, or Markdown-table input to extended `.ms`.
    Promote {
        /// Block encoding for the promoted workbook (`pipe` or `csv`).
        #[arg(long, value_enum, default_value_t = BlockDialect::Pipe)]
        encoding: BlockDialect,
        /// Sheet identifier for the promoted workbook (defaults to `sheet1`).
        #[arg(long)]
        sheet: Option<marksheet_model::SheetId>,
        /// Human-readable sheet label (defaults to `Sheet 1`).
        #[arg(long)]
        label: Option<String>,
        /// Destination path (`-` for standard output; defaults to a `.ms` sibling).
        #[arg(long)]
        output: Option<PathBuf>,
        /// Bare CSV, aligned-grid, or Markdown-table file (use `-` for standard input).
        path: PathBuf,
    },
    /// Scaffold a ready-to-run Marksheet workbook.
    Init {
        /// Starter template (`budget`, `table`, or `minimal`).
        #[arg(long, value_enum, default_value_t = InitTemplate::Budget)]
        template: InitTemplate,
        /// Overwrite an existing file.
        #[arg(long)]
        force: bool,
        /// Destination `.ms` path (use `-` for standard output).
        path: PathBuf,
    },
    /// Calculate a workbook, sheet, named target, table, or rectangular range.
    Calc {
        /// Sheet identifier containing the selection (optional when using positional target or whole-workbook mode).
        #[arg(long)]
        sheet: Option<marksheet_model::SheetId>,
        /// Inclusive A1 selection to calculate and print (requires `--sheet`).
        #[arg(long)]
        range: Option<marksheet_model::Range>,
        /// Calculated-value output format (`json`, `table`, `csv`, or `text`).
        #[arg(long, value_enum, default_value_t = CalcOutputFormat::Json)]
        format: CalcOutputFormat,
        /// Disable style formatting when rendering `--format table`.
        #[arg(long)]
        raw: bool,
        /// Marksheet workbook to calculate (use `-` for standard input).
        path: PathBuf,
        /// Optional target such as `summary!A1:B4`, a named range, or a table ID.
        target: Option<String>,
    },
    /// Compare two workbooks by their semantic projection, not source spelling.
    ///
    /// A successful empty comparison exits 0. Differences and invalid inputs
    /// exit 1, so the command is suitable for use in CI and shell guards.
    Diff {
        /// Difference output format.
        #[arg(long, value_enum, default_value_t = DiffOutputFormat::Human)]
        format: DiffOutputFormat,
        /// Baseline Marksheet workbook.
        old: PathBuf,
        /// Candidate Marksheet workbook.
        new: PathBuf,
    },
    /// Convert between Marksheet, visual tables, XLSX, and selected CSV.
    ///
    /// The destination artifact is written atomically (or to stdout with `--output -`).
    /// A `marksheet-conversion@1` report is emitted as JSON on standard output (or
    /// stderr when `--output -` is used).
    Convert {
        /// Destination format.
        #[arg(long, value_enum)]
        to: ConversionTarget,
        /// Destination artifact (`-` for stdout; defaults to a sibling with the target extension).
        #[arg(long)]
        output: Option<PathBuf>,
        /// Source sheet for tabular export, or target sheet identifier for CSV import.
        #[arg(long)]
        sheet: Option<marksheet_model::SheetId>,
        /// Target sheet label for CSV import.
        #[arg(long)]
        label: Option<String>,
        /// Explicit source or target rectangle for tabular conversion.
        #[arg(long)]
        range: Option<marksheet_model::Range>,
        /// Source table for tabular export, or target table identifier for CSV import.
        #[arg(long)]
        table: Option<marksheet_model::TableId>,
        /// Target table anchor for CSV import.
        #[arg(long)]
        anchor: Option<marksheet_model::Coordinate>,
        /// Refuse any conversion that would not be exact.
        ///
        /// Importing rejects a source whose fidelity is not `lossless`, and
        /// exporting additionally rejects formulas that evaluate to a defined
        /// error value such as `#CIRC!` or `#NAME?`, which are otherwise
        /// converted and reported.
        #[arg(long)]
        strict: bool,
        /// Source workbook or CSV file (use `-` for standard input).
        path: PathBuf,
    },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
enum OutputFormat {
    #[default]
    Human,
    Json,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
enum CalcOutputFormat {
    Csv,
    #[default]
    Json,
    Table,
    Text,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
enum DiffOutputFormat {
    #[default]
    Human,
    Json,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
enum BlockDialect {
    #[default]
    Pipe,
    Csv,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
enum InitTemplate {
    #[default]
    Budget,
    Table,
    Minimal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum ConversionTarget {
    Marksheet,
    Xlsx,
    Csv,
    AlignedGrid,
    MarkdownTable,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Lsp => lsp::run().map_err(commands::CliError::Lsp),
        Command::Mcp { workspace } => mcp::run(&workspace).map_err(commands::CliError::Mcp),
        Command::Check { format, path } => commands::check(&path, format),
        Command::Test { format, path } => ux::test_workbook(&path, format),
        Command::Inspect { format, path } => automation::inspect(&path, format),
        Command::Get {
            path,
            target,
            calculated,
            format,
        } => automation::get(&path, &target, calculated, format),
        Command::Set {
            path,
            target,
            value_or_formula,
        } => automation::set(&path, &target, &value_or_formula),
        Command::AppendTableRow {
            path,
            table,
            values,
        } => automation::append_table_row(&path, &table, &values),
        Command::Fmt {
            check,
            format,
            path,
        } => match format {
            OutputFormat::Human => commands::format(&path, check),
            OutputFormat::Json => automation::format(&path, check),
        },
        Command::Align {
            check,
            output,
            path,
        } => ux::align_workbook(&path, check, output.as_deref()),
        Command::Promote {
            encoding,
            sheet,
            label,
            output,
            path,
        } => ux::promote_workbook(&path, encoding, sheet, label, output.as_deref()),
        Command::Init {
            template,
            force,
            path,
        } => ux::init_workbook(&path, template, force),
        Command::Calc {
            sheet,
            range,
            format,
            raw,
            path,
            target,
        } => ux::calc_flexible(&ux::CalcOptions {
            path: &path,
            sheet,
            range,
            target: target.as_deref(),
            format,
            raw,
        }),
        Command::Diff { format, old, new } => commands::diff(&old, &new, format),
        Command::Convert {
            to,
            output,
            sheet,
            label,
            range,
            table,
            anchor,
            strict,
            path,
        } => commands::convert(
            &path,
            &commands::ConvertOptions {
                target: to,
                output: output.as_deref(),
                sheet,
                label,
                range,
                table,
                anchor,
                strict,
            },
        ),
    };

    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("marksheet: {error}");
            ExitCode::from(2)
        }
    }
}
