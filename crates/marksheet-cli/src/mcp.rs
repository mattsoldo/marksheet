//! Native Model Context Protocol (MCP) server over stdio (JSON-RPC 2.0).
//!
//! Exposes Marksheet's structured inspection, calculation, validation,
//! testing, source-preserving editing, semantic diff, and conversion commands
//! to coding agents (Claude Code, Codex, Cursor, Gemini CLI, Antigravity,
//! Windsurf, and `OpenCode`) without any external runtime dependencies.

use std::{
    fs,
    io::{self, BufRead, Read, Write},
    path::{Component, Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    thread,
};

use serde_json::{Map, Value, json};

const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOOL_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];

const SERVER_INSTRUCTIONS: &str = "\
Marksheet manages plain-text, Git-friendly spreadsheets (.ms, bare CSV, aligned │ grids, and Markdown tables) with 148 pure deterministic formulas.\n\
Prefer marksheet_inspect before editing an unfamiliar workbook. Use marksheet_set and marksheet_append_table_row for source-preserving edits, and always validate with marksheet_check or marksheet_test after edits. Never infer XLSX or CSV fidelity without inspecting the conversion report.";

pub(crate) fn run(workspace: &Path) -> io::Result<ExitCode> {
    let root = fs::canonicalize(workspace).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "cannot resolve --workspace {}: {error}",
                workspace.display()
            ),
        )
    })?;
    if !root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("--workspace {} is not a directory", root.display()),
        ));
    }
    let exe = std::env::current_exe()?;
    let stdin = io::stdin();
    let stdout = io::stdout();
    serve(&root, &exe, &mut stdin.lock(), &mut stdout.lock())
}

fn serve(
    workspace: &Path,
    exe: &Path,
    reader: &mut impl BufRead,
    writer: &mut impl Write,
) -> io::Result<ExitCode> {
    while let Some(line) = read_bounded_line(reader, MAX_MESSAGE_BYTES)? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(error) => {
                write_error(
                    writer,
                    &Value::Null,
                    -32700,
                    &format!("Parse error: {error}"),
                )?;
                continue;
            }
        };
        handle_message(workspace, exe, &message, writer)?;
    }
    Ok(ExitCode::SUCCESS)
}

fn read_bounded_line(reader: &mut impl BufRead, max_bytes: usize) -> io::Result<Option<String>> {
    let mut bytes = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if bytes.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(newline) = available.iter().position(|&b| b == b'\n') {
            let take = newline + 1;
            if bytes.len().saturating_add(take) > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("MCP message exceeded {max_bytes}-byte limit"),
                ));
            }
            bytes.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let chunk_len = available.len();
        if bytes.len().saturating_add(chunk_len) > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("MCP message exceeded {max_bytes}-byte limit"),
            ));
        }
        bytes.extend_from_slice(available);
        reader.consume(chunk_len);
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn handle_message(
    workspace: &Path,
    exe: &Path,
    message: &Value,
    writer: &mut impl Write,
) -> io::Result<()> {
    let Some(object) = message.as_object() else {
        return write_error(writer, &Value::Null, -32600, "Invalid Request");
    };
    let id = object.get("id");
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        if let Some(id) = id {
            return write_error(writer, id, -32600, "Invalid Request: missing method");
        }
        return Ok(());
    };
    let params = object.get("params");

    // Notifications omit `id` and MUST NOT receive a JSON-RPC response.
    let Some(id) = id else {
        return Ok(());
    };

    match method {
        "initialize" => {
            let requested = params
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str);
            let negotiated = requested
                .filter(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(v))
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            write_result(
                writer,
                id,
                &json!({
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": {
                            "listChanged": false
                        }
                    },
                    "serverInfo": {
                        "name": "marksheet",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": SERVER_INSTRUCTIONS
                }),
            )
        }
        "ping" => write_result(writer, id, &json!({})),
        "tools/list" => write_result(writer, id, &json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let Some(call_params) = params.and_then(Value::as_object) else {
                return write_error(writer, id, -32602, "tools/call requires an object params");
            };
            let Some(name) = call_params.get("name").and_then(Value::as_str) else {
                return write_error(writer, id, -32602, "tools/call requires string `name`");
            };
            let empty_map = Map::new();
            let arguments = match call_params.get("arguments") {
                None | Some(Value::Null) => &empty_map,
                Some(Value::Object(map)) => map,
                Some(_) => {
                    return write_error(writer, id, -32602, "tool `arguments` must be an object");
                }
            };
            match dispatch_tool(workspace, exe, name, arguments) {
                Ok(tool_result) => write_result(writer, id, &tool_result),
                Err(ToolDispatchError::UnknownTool(tool)) => {
                    write_error(writer, id, -32602, &format!("Unknown tool: {tool}"))
                }
                Err(ToolDispatchError::InvalidArgument(msg)) => {
                    write_result(writer, id, &tool_error_result(&msg))
                }
                Err(ToolDispatchError::Io(error)) => {
                    write_result(writer, id, &tool_error_result(&error.to_string()))
                }
            }
        }
        other => write_error(writer, id, -32601, &format!("Method not found: {other}")),
    }
}

enum ToolDispatchError {
    UnknownTool(String),
    InvalidArgument(String),
    Io(io::Error),
}

#[allow(clippy::too_many_lines)]
fn dispatch_tool(
    workspace: &Path,
    exe: &Path,
    name: &str,
    args: &Map<String, Value>,
) -> Result<Value, ToolDispatchError> {
    match name {
        "marksheet_check" => {
            let path = resolve_existing_file(workspace, required_string(args, "path")?)?;
            let cli_args = vec![
                "check".to_owned(),
                "--format".to_owned(),
                "json".to_owned(),
                path_string(&path)?,
            ];
            run_cli_tool(exe, &cli_args)
        }
        "marksheet_test" => {
            let path = resolve_existing_file(workspace, required_string(args, "path")?)?;
            let cli_args = vec![
                "test".to_owned(),
                "--format".to_owned(),
                "json".to_owned(),
                path_string(&path)?,
            ];
            run_cli_tool(exe, &cli_args)
        }
        "marksheet_inspect" => {
            let path = resolve_existing_file(workspace, required_string(args, "path")?)?;
            let cli_args = vec!["inspect".to_owned(), path_string(&path)?];
            run_cli_tool(exe, &cli_args)
        }
        "marksheet_get" => {
            let path = resolve_existing_file(workspace, required_string(args, "path")?)?;
            let target = required_string(args, "target")?;
            let calculated = optional_bool(args, "calculated")?.unwrap_or(true);
            let cli_args = vec![
                "get".to_owned(),
                "--calculated".to_owned(),
                if calculated { "true" } else { "false" }.to_owned(),
                path_string(&path)?,
                target.to_owned(),
            ];
            run_cli_tool(exe, &cli_args)
        }
        "marksheet_set" => {
            let path = resolve_existing_file(workspace, required_string(args, "path")?)?;
            let target = required_string(args, "target")?;
            let value = required_string(args, "value_or_formula")?;
            let cli_args = vec![
                "set".to_owned(),
                path_string(&path)?,
                target.to_owned(),
                value.to_owned(),
            ];
            run_cli_tool(exe, &cli_args)
        }
        "marksheet_append_table_row" => {
            let path = resolve_existing_file(workspace, required_string(args, "path")?)?;
            let table = required_string(args, "table")?;
            let values = required_string_array(args, "values")?;
            let mut cli_args = vec![
                "append-table-row".to_owned(),
                path_string(&path)?,
                table.to_owned(),
            ];
            for value in values {
                cli_args.push("--value".to_owned());
                cli_args.push(value);
            }
            run_cli_tool(exe, &cli_args)
        }
        "marksheet_calculate" => {
            let path = resolve_existing_file(workspace, required_string(args, "path")?)?;
            let format = optional_string(args, "format")?.unwrap_or("json");
            if !matches!(format, "json" | "table" | "csv" | "text") {
                return Err(ToolDispatchError::InvalidArgument(format!(
                    "unsupported format {format:?}; expected json, table, csv, or text"
                )));
            }
            let mut cli_args = vec!["calc".to_owned(), "--format".to_owned(), format.to_owned()];
            if let Some(sheet) = optional_string(args, "sheet")? {
                cli_args.push("--sheet".to_owned());
                cli_args.push(sheet.to_owned());
            }
            if let Some(range) = optional_string(args, "range")? {
                cli_args.push("--range".to_owned());
                cli_args.push(range.to_owned());
            }
            if optional_bool(args, "raw")?.unwrap_or(false) {
                cli_args.push("--raw".to_owned());
            }
            cli_args.push(path_string(&path)?);
            if let Some(target) = optional_string(args, "target")? {
                cli_args.push(target.to_owned());
            }
            run_cli_tool(exe, &cli_args)
        }
        "marksheet_format" => {
            let path = resolve_existing_file(workspace, required_string(args, "path")?)?;
            let check_only = optional_bool(args, "check_only")?.unwrap_or(true);
            let mut cli_args = vec!["fmt".to_owned(), "--format".to_owned(), "json".to_owned()];
            if check_only {
                cli_args.push("--check".to_owned());
            }
            cli_args.push(path_string(&path)?);
            run_cli_tool(exe, &cli_args)
        }
        "marksheet_convert" => dispatch_convert(workspace, exe, args),
        "marksheet_semantic_diff" => {
            let old_path = resolve_existing_file(workspace, required_string(args, "old_path")?)?;
            let new_path = resolve_existing_file(workspace, required_string(args, "new_path")?)?;
            let cli_args = vec![
                "diff".to_owned(),
                "--format".to_owned(),
                "json".to_owned(),
                path_string(&old_path)?,
                path_string(&new_path)?,
            ];
            run_cli_tool(exe, &cli_args)
        }
        other => Err(ToolDispatchError::UnknownTool(other.to_owned())),
    }
}

fn dispatch_convert(
    workspace: &Path,
    exe: &Path,
    args: &Map<String, Value>,
) -> Result<Value, ToolDispatchError> {
    let path = resolve_existing_file(workspace, required_string(args, "path")?)?;
    let target_format = required_string(args, "target_format")?;
    if !matches!(
        target_format,
        "marksheet" | "xlsx" | "csv" | "aligned-grid" | "markdown-table"
    ) {
        return Err(ToolDispatchError::InvalidArgument(format!(
            "unsupported target_format {target_format:?}"
        )));
    }
    let mut cli_args = vec![
        "convert".to_owned(),
        "--to".to_owned(),
        target_format.to_owned(),
    ];
    if let Some(output_raw) = optional_string(args, "output")? {
        let output = resolve_output_file(workspace, output_raw)?;
        cli_args.push("--output".to_owned());
        cli_args.push(path_string(&output)?);
    }
    for (key, flag) in [
        ("sheet", "--sheet"),
        ("label", "--label"),
        ("range", "--range"),
        ("table", "--table"),
        ("anchor", "--anchor"),
    ] {
        if let Some(value) = optional_string(args, key)? {
            cli_args.push(flag.to_owned());
            cli_args.push(value.to_owned());
        }
    }
    if optional_bool(args, "strict")?.unwrap_or(false) {
        cli_args.push("--strict".to_owned());
    }
    cli_args.push(path_string(&path)?);
    run_cli_tool(exe, &cli_args)
}

fn run_cli_tool(exe: &Path, args: &[String]) -> Result<Value, ToolDispatchError> {
    let mut child = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(ToolDispatchError::Io)?;

    let mut child_stdout = child.stdout.take().expect("piped stdout");
    let mut child_stderr = child.stderr.take().expect("piped stderr");

    let (stdout_res, stderr_res) = thread::scope(|scope| {
        let out_handle =
            scope.spawn(move || read_bounded(&mut child_stdout, MAX_TOOL_OUTPUT_BYTES));
        let err_handle =
            scope.spawn(move || read_bounded(&mut child_stderr, MAX_TOOL_OUTPUT_BYTES));
        (
            out_handle.join().expect("stdout thread panicked"),
            err_handle.join().expect("stderr thread panicked"),
        )
    });

    let status = child.wait().map_err(ToolDispatchError::Io)?;
    let (stdout_bytes, stdout_truncated) = stdout_res.map_err(ToolDispatchError::Io)?;
    let (stderr_bytes, _) = stderr_res.map_err(ToolDispatchError::Io)?;

    if stdout_truncated {
        return Ok(tool_error_result(&format!(
            "tool output exceeded the {MAX_TOOL_OUTPUT_BYTES}-byte MCP response limit"
        )));
    }

    let stdout_text = String::from_utf8_lossy(&stdout_bytes).trim().to_owned();
    let stderr_text = String::from_utf8_lossy(&stderr_bytes).trim().to_owned();
    let exit_code = status.code().unwrap_or(2);
    // Exit 0 is success; exit 1 for diff/check/test/get/set carries structured
    // JSON on stdout (still report isError=true for operational exit 2 or empty stdout).
    let is_error = exit_code >= 2 || (exit_code != 0 && stdout_text.is_empty());
    let text = if stdout_text.is_empty() {
        if stderr_text.is_empty() {
            format!("marksheet exited with status {exit_code}")
        } else {
            stderr_text
        }
    } else if stderr_text.is_empty() || exit_code == 0 {
        stdout_text
    } else {
        format!("{stdout_text}\n\nstderr:\n{stderr_text}")
    };

    Ok(json!({
        "content": [{
            "type": "text",
            "text": text
        }],
        "isError": is_error
    }))
}

fn read_bounded(reader: &mut impl Read, limit: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut buf = Vec::new();
    let mut limited = reader.take(u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1));
    limited.read_to_end(&mut buf)?;
    if buf.len() > limit {
        buf.truncate(limit);
        Ok((buf, true))
    } else {
        Ok((buf, false))
    }
}

fn resolve_existing_file(workspace: &Path, raw: &str) -> Result<PathBuf, ToolDispatchError> {
    validate_raw_path(raw)?;
    let candidate = resolve_relative_or_abs(workspace, raw);
    let canonical = fs::canonicalize(&candidate).map_err(|error| {
        ToolDispatchError::InvalidArgument(format!("cannot access {raw:?}: {error}"))
    })?;
    if !canonical.starts_with(workspace) {
        return Err(ToolDispatchError::InvalidArgument(format!(
            "path {raw:?} escapes the configured workspace"
        )));
    }
    let metadata = fs::metadata(&canonical).map_err(|error| {
        ToolDispatchError::InvalidArgument(format!("cannot inspect {raw:?}: {error}"))
    })?;
    if !metadata.is_file() {
        return Err(ToolDispatchError::InvalidArgument(format!(
            "path {raw:?} is not a regular file"
        )));
    }
    Ok(canonical)
}

fn resolve_output_file(workspace: &Path, raw: &str) -> Result<PathBuf, ToolDispatchError> {
    validate_raw_path(raw)?;
    let candidate = resolve_relative_or_abs(workspace, raw);
    if let Ok(meta) = fs::symlink_metadata(&candidate) {
        if meta.file_type().is_symlink() {
            return Err(ToolDispatchError::InvalidArgument(format!(
                "refusing symbolic-link output path {raw:?}"
            )));
        }
    }
    let file_name = candidate.file_name().ok_or_else(|| {
        ToolDispatchError::InvalidArgument(format!("output path {raw:?} has no filename"))
    })?;
    let parent = candidate.parent().unwrap_or(workspace);
    let canonical_parent = fs::canonicalize(parent).map_err(|error| {
        ToolDispatchError::InvalidArgument(format!(
            "output directory for {raw:?} does not exist: {error}"
        ))
    })?;
    if !canonical_parent.starts_with(workspace) {
        return Err(ToolDispatchError::InvalidArgument(format!(
            "output path {raw:?} escapes the configured workspace"
        )));
    }
    Ok(canonical_parent.join(file_name))
}

fn validate_raw_path(raw: &str) -> Result<(), ToolDispatchError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(ToolDispatchError::InvalidArgument(
            "path must be a non-empty UTF-8 file path".to_owned(),
        ));
    }
    if raw == "-" {
        return Err(ToolDispatchError::InvalidArgument(
            "stdin/stdout '-' paths are not permitted over MCP".to_owned(),
        ));
    }
    for component in Path::new(raw).components() {
        if matches!(component, Component::ParentDir) {
            return Err(ToolDispatchError::InvalidArgument(format!(
                "path {raw:?} must not contain '..' traversal segments"
            )));
        }
    }
    Ok(())
}

fn resolve_relative_or_abs(workspace: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        workspace.join(p)
    }
}

fn path_string(path: &Path) -> Result<String, ToolDispatchError> {
    path.to_str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| ToolDispatchError::InvalidArgument("path is not valid UTF-8".to_owned()))
}

fn required_string<'a>(
    args: &'a Map<String, Value>,
    key: &str,
) -> Result<&'a str, ToolDispatchError> {
    args.get(key).and_then(Value::as_str).ok_or_else(|| {
        ToolDispatchError::InvalidArgument(format!("missing string argument `{key}`"))
    })
}

fn optional_string<'a>(
    args: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, ToolDispatchError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(ToolDispatchError::InvalidArgument(format!(
            "argument `{key}` must be a string"
        ))),
    }
}

fn optional_bool(args: &Map<String, Value>, key: &str) -> Result<Option<bool>, ToolDispatchError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(ToolDispatchError::InvalidArgument(format!(
            "argument `{key}` must be a boolean"
        ))),
    }
}

fn required_string_array(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Vec<String>, ToolDispatchError> {
    let Some(array) = args.get(key).and_then(Value::as_array) else {
        return Err(ToolDispatchError::InvalidArgument(format!(
            "missing array argument `{key}`"
        )));
    };
    let mut values = Vec::with_capacity(array.len());
    for item in array {
        let Some(text) = item.as_str() else {
            return Err(ToolDispatchError::InvalidArgument(format!(
                "all items in `{key}` must be strings"
            )));
        };
        values.push(text.to_owned());
    }
    Ok(values)
}

fn tool_error_result(message: &str) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": message
        }],
        "isError": true
    })
}

fn write_result(writer: &mut impl Write, id: &Value, result: &Value) -> io::Result<()> {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    });
    serde_json::to_writer(&mut *writer, &payload).map_err(io::Error::other)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn write_error(writer: &mut impl Write, id: &Value, code: i32, message: &str) -> io::Result<()> {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    });
    serde_json::to_writer(&mut *writer, &payload).map_err(io::Error::other)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

#[allow(clippy::too_many_lines)]
fn tool_definitions() -> Value {
    let read_only = json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false
    });
    let mutating = json!({
        "readOnlyHint": false,
        "destructiveHint": false,
        "idempotentHint": false,
        "openWorldHint": false
    });
    json!([
        {
            "name": "marksheet_check",
            "description": "Validate a Marksheet workbook (.ms, bare CSV, aligned grid, or Markdown table) and return structured diagnostics.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the workbook relative to workspace." }
                },
                "required": ["path"],
                "additionalProperties": false
            },
            "annotations": read_only
        },
        {
            "name": "marksheet_test",
            "description": "Validate a Marksheet workbook and execute all assertions@1 checks, returning pass/fail assertion counts and diagnostics.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the workbook relative to workspace." }
                },
                "required": ["path"],
                "additionalProperties": false
            },
            "annotations": read_only
        },
        {
            "name": "marksheet_inspect",
            "description": "Inspect workbook structure: sheets, tables, named ranges, extensions, and diagnostics.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the workbook relative to workspace." }
                },
                "required": ["path"],
                "additionalProperties": false
            },
            "annotations": read_only
        },
        {
            "name": "marksheet_get",
            "description": "Read a cell, range (`sheet!A1:B4`), workbook name, or table with authored source and deterministic calculated values.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the workbook relative to workspace." },
                    "target": { "type": "string", "description": "Stable name, table ID, or sheet-qualified target such as `summary!A1:B4`." },
                    "calculated": { "type": "boolean", "description": "Include calculated values alongside authored values (default: true)." }
                },
                "required": ["path", "target"],
                "additionalProperties": false
            },
            "annotations": read_only
        },
        {
            "name": "marksheet_set",
            "description": "Apply one source-preserving atomic edit to an existing authored cell or single-cell workbook name, returning exact byte patches and post-edit diagnostics.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the workbook relative to workspace." },
                    "target": { "type": "string", "description": "Single-cell name or target such as `inputs!G2`." },
                    "value_or_formula": { "type": "string", "description": "Strict scalar spelling or formula beginning with `=`." }
                },
                "required": ["path", "target", "value_or_formula"],
                "additionalProperties": false
            },
            "annotations": mutating
        },
        {
            "name": "marksheet_append_table_row",
            "description": "Append one data row atomically to a named Marksheet table in header order, preserving the table's pipe or csv delimiter.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the workbook relative to workspace." },
                    "table": { "type": "string", "description": "Stable table identifier." },
                    "values": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "One strict scalar or formula spelling per column in header order (use empty string for fill-owned blank columns)."
                    }
                },
                "required": ["path", "table", "values"],
                "additionalProperties": false
            },
            "annotations": mutating
        },
        {
            "name": "marksheet_calculate",
            "description": "Calculate a whole workbook, named target, table, or explicit sheet/range and return JSON, styled table, CSV, or text output.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the workbook relative to workspace." },
                    "target": { "type": "string", "description": "Optional target such as `summary!A1:B4`, a name, or a table ID." },
                    "sheet": { "type": "string", "description": "Optional sheet ID (must pair with `range`)." },
                    "range": { "type": "string", "description": "Optional A1 range (must pair with `sheet`)." },
                    "format": { "type": "string", "enum": ["json", "table", "csv", "text"], "description": "Output format (default: json)." },
                    "raw": { "type": "boolean", "description": "Disable style formatting when `format` is `table`." }
                },
                "required": ["path"],
                "additionalProperties": false
            },
            "annotations": read_only
        },
        {
            "name": "marksheet_format",
            "description": "Check canonical formatting (default check_only=true) or canonically format a Marksheet workbook.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the workbook relative to workspace." },
                    "check_only": { "type": "boolean", "description": "If true (default), inspect without modifying the file." }
                },
                "required": ["path"],
                "additionalProperties": false
            },
            "annotations": mutating
        },
        {
            "name": "marksheet_convert",
            "description": "Convert between Marksheet, XLSX, CSV, aligned-grid, and Markdown-table formats and return the structured marksheet-conversion@1 fidelity report.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Source workbook or CSV path relative to workspace." },
                    "target_format": {
                        "type": "string",
                        "enum": ["marksheet", "xlsx", "csv", "aligned-grid", "markdown-table"],
                        "description": "Destination format."
                    },
                    "output": { "type": "string", "description": "Optional destination path inside workspace." },
                    "sheet": { "type": "string", "description": "Optional sheet ID for CSV or visual table selection." },
                    "label": { "type": "string", "description": "Optional sheet label for CSV import." },
                    "range": { "type": "string", "description": "Optional A1 range for tabular selection." },
                    "table": { "type": "string", "description": "Optional table ID for tabular selection." },
                    "anchor": { "type": "string", "description": "Optional anchor cell for CSV table import." },
                    "strict": { "type": "boolean", "description": "Refuse any conversion whose fidelity is not lossless." }
                },
                "required": ["path", "target_format"],
                "additionalProperties": false
            },
            "annotations": mutating
        },
        {
            "name": "marksheet_semantic_diff",
            "description": "Compare two Marksheet workbooks by their semantic projection (ignoring unrelated formatting), returning structured marksheet-diff@1 changes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "old_path": { "type": "string", "description": "Baseline workbook path relative to workspace." },
                    "new_path": { "type": "string", "description": "Candidate workbook path relative to workspace." }
                },
                "required": ["old_path", "new_path"],
                "additionalProperties": false
            },
            "annotations": read_only
        }
    ])
}
