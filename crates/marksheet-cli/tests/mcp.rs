use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

use serde_json::{Value, json};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempWorkspace {
    path: PathBuf,
}

impl TempWorkspace {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("marksheet-mcp-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp workspace");
        Self { path }
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct McpSession {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl McpSession {
    fn spawn(workspace: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_marksheet"))
            .args(["mcp", "--workspace"])
            .arg(workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn marksheet mcp");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn send(&mut self, message: &Value) {
        let line = serde_json::to_string(message).expect("serialize request");
        writeln!(self.stdin, "{line}").expect("write request");
        self.stdin.flush().expect("flush");
    }

    fn recv(&mut self) -> Value {
        let mut line = String::new();
        let read = self.stdout.read_line(&mut line).expect("read response");
        assert!(read > 0, "MCP server closed stdout unexpectedly");
        serde_json::from_str(&line).expect("valid JSON-RPC response")
    }

    fn request(&mut self, message: &Value) -> Value {
        self.send(message);
        self.recv()
    }

    fn close(mut self) {
        drop(self.stdin);
        let status = self.child.wait().expect("wait mcp exit");
        assert!(status.success(), "mcp server exited with {status}");
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn mcp_initialize_list_tools_and_execute_full_workflow() {
    let ws = TempWorkspace::new("workflow");
    let budget_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/budget.ms");
    let target_file = ws.path.join("budget.ms");
    fs::copy(&budget_src, &target_file).expect("copy budget.ms");

    let mut session = McpSession::spawn(&ws.path);

    let init = session.request(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "1.0" }
        }
    }));
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "marksheet");

    // Notification must not produce a response.
    session.send(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    }));

    let ping = session.request(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "ping"
    }));
    assert_eq!(ping["id"], 2);
    assert_eq!(ping["result"], json!({}));

    let tools = session.request(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/list"
    }));
    let tool_names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(tool_names.len(), 10);
    assert!(tool_names.contains(&"marksheet_check"));
    assert!(tool_names.contains(&"marksheet_test"));
    assert!(tool_names.contains(&"marksheet_convert"));

    // Inspect + get + set + append + calculate + convert + diff.
    let inspect = session.request(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "marksheet_inspect",
            "arguments": { "path": "budget.ms" }
        }
    }));
    assert_eq!(inspect["result"]["isError"], false);
    let inspect_body: Value =
        serde_json::from_str(inspect["result"]["content"][0]["text"].as_str().unwrap())
            .expect("inspect json");
    assert_eq!(inspect_body["status"], "ok");

    let set_resp = session.request(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "tools/call",
        "params": {
            "name": "marksheet_set",
            "arguments": {
                "path": "budget.ms",
                "target": "tax_rate",
                "value_or_formula": "0.25"
            }
        }
    }));
    assert_eq!(set_resp["result"]["isError"], false);
    let set_body: Value =
        serde_json::from_str(set_resp["result"]["content"][0]["text"].as_str().unwrap())
            .expect("set json");
    assert_eq!(set_body["changed"], true);

    let calc = session.request(&json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "tools/call",
        "params": {
            "name": "marksheet_calculate",
            "arguments": {
                "path": "budget.ms",
                "target": "summary!B4",
                "format": "json"
            }
        }
    }));
    assert_eq!(calc["result"]["isError"], false);
    let calc_body: Value =
        serde_json::from_str(calc["result"]["content"][0]["text"].as_str().unwrap())
            .expect("calc json");
    assert_eq!(calc_body["cells"][0]["value"]["value"], 1545.0);

    // Convert self-contained slice to aligned-grid inside workspace.
    let convert = session.request(&json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tools/call",
        "params": {
            "name": "marksheet_convert",
            "arguments": {
                "path": "budget.ms",
                "target_format": "aligned-grid",
                "sheet": "inputs",
                "range": "A1:C4",
                "output": "inputs.aligned.ms"
            }
        }
    }));
    assert_eq!(convert["result"]["isError"], false);
    let conv_body: Value =
        serde_json::from_str(convert["result"]["content"][0]["text"].as_str().unwrap())
            .expect("convert json");
    assert_eq!(conv_body["schema"], "marksheet-conversion@1");
    assert!(ws.path.join("inputs.aligned.ms").exists());

    session.close();
}

#[test]
fn mcp_enforces_workspace_containment_and_handles_malformed_requests() {
    let ws = TempWorkspace::new("containment");
    let mut session = McpSession::spawn(&ws.path);

    // Malformed JSON yields -32700 and keeps session alive.
    writeln!(session.stdin, "{{not valid json").expect("write malformed");
    session.stdin.flush().expect("flush");
    let parse_err = session.recv();
    assert_eq!(parse_err["error"]["code"], -32700);

    // Path traversal is rejected.
    let escape = session.request(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "tools/call",
        "params": {
            "name": "marksheet_check",
            "arguments": { "path": "../Cargo.toml" }
        }
    }));
    assert_eq!(escape["result"]["isError"], true);
    assert!(
        escape["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("traversal")
    );

    // Absolute path outside workspace is rejected.
    let outside = session.request(&json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "tools/call",
        "params": {
            "name": "marksheet_check",
            "arguments": { "path": "/etc/hosts" }
        }
    }));
    assert_eq!(outside["result"]["isError"], true);
    assert!(
        outside["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("escapes")
    );

    // Unknown tool returns JSON-RPC -32602.
    let unknown = session.request(&json!({
        "jsonrpc": "2.0",
        "id": 12,
        "method": "tools/call",
        "params": {
            "name": "marksheet_nonexistent",
            "arguments": {}
        }
    }));
    assert_eq!(unknown["error"]["code"], -32602);

    session.close();
}
