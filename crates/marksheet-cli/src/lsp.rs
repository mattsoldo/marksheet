//! Minimal Language Server Protocol transport for editor diagnostics.
//!
//! This intentionally implements only full-document synchronization and
//! diagnostics. Workbook semantics remain in the normal parser and validator;
//! the transport adds no editor-specific grammar or recovery behavior.

use std::{
    io::{self, BufRead, Write},
    process::ExitCode,
};

use marksheet_model::{Diagnostic, Severity};
use serde_json::{Value, json};

const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

pub(crate) fn run() -> io::Result<ExitCode> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    serve(&mut stdin.lock(), &mut stdout.lock())?;
    Ok(ExitCode::SUCCESS)
}

fn serve(reader: &mut impl BufRead, writer: &mut impl Write) -> io::Result<()> {
    while let Some(payload) = read_message(reader)? {
        let message: Value = serde_json::from_slice(&payload).map_err(io::Error::other)?;
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        let id = message.get("id").cloned();
        match method {
            "initialize" => {
                if let Some(id) = id {
                    write_message(
                        writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "capabilities": {
                                    "textDocumentSync": 1
                                },
                                "serverInfo": {
                                    "name": "marksheet",
                                    "version": env!("CARGO_PKG_VERSION")
                                }
                            }
                        }),
                    )?;
                }
            }
            "textDocument/didOpen" => {
                let text_document = &message["params"]["textDocument"];
                if let (Some(uri), Some(text)) = (
                    text_document["uri"].as_str(),
                    text_document["text"].as_str(),
                ) {
                    publish_diagnostics(writer, uri, text)?;
                }
            }
            "textDocument/didChange" => {
                let uri = message["params"]["textDocument"]["uri"].as_str();
                let text = message["params"]["contentChanges"]
                    .as_array()
                    .and_then(|changes| changes.last())
                    .and_then(|change| change["text"].as_str());
                if let (Some(uri), Some(text)) = (uri, text) {
                    publish_diagnostics(writer, uri, text)?;
                }
            }
            "textDocument/didClose" => {
                if let Some(uri) = message["params"]["textDocument"]["uri"].as_str() {
                    write_message(writer, &publish_message(uri, &[]))?;
                }
            }
            "shutdown" => {
                if let Some(id) = id {
                    write_message(writer, &json!({"jsonrpc": "2.0", "id": id, "result": null}))?;
                }
            }
            "exit" => break,
            "initialized" | "$/cancelRequest" => {}
            _ if id.is_some() => {
                write_message(
                    writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32601, "message": "method not supported"}
                    }),
                )?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn publish_diagnostics(writer: &mut impl Write, uri: &str, text: &str) -> io::Result<()> {
    let diagnostics: Vec<_> = crate::commands::diagnostics_for_source(text.as_bytes())
        .iter()
        .map(|diagnostic| lsp_diagnostic(text, diagnostic))
        .collect();
    write_message(writer, &publish_message(uri, &diagnostics))
}

fn publish_message(uri: &str, diagnostics: &[Value]) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "textDocument/publishDiagnostics",
        "params": {"uri": uri, "diagnostics": diagnostics}
    })
}

fn lsp_diagnostic(source: &str, diagnostic: &Diagnostic) -> Value {
    let range = diagnostic.primary.span;
    json!({
        "range": {
            "start": lsp_position(source, range.start),
            "end": lsp_position(source, range.end)
        },
        "severity": match diagnostic.severity {
            Severity::Error => 1,
            Severity::Warning => 2,
            Severity::Info => 3,
        },
        "code": diagnostic.code.as_str(),
        "source": "marksheet",
        "message": diagnostic.message
    })
}

fn lsp_position(source: &str, byte_offset: u64) -> Value {
    let mut offset = usize::try_from(byte_offset)
        .unwrap_or(source.len())
        .min(source.len());
    while !source.is_char_boundary(offset) {
        offset = offset.saturating_sub(1);
    }
    let prefix = &source[..offset];
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count();
    let line_start = prefix.rfind('\n').map_or(0, |index| index + 1);
    let character = prefix[line_start..].encode_utf16().count();
    json!({"line": line, "character": character})
}

fn read_message(reader: &mut impl BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut content_length = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 {
            return Ok(None);
        }
        if header == "\r\n" || header == "\n" {
            break;
        }
        if let Some(value) = header
            .strip_suffix("\r\n")
            .or_else(|| header.strip_suffix('\n'))
            .and_then(|line| line.strip_prefix("Content-Length:"))
        {
            content_length = Some(
                value
                    .trim()
                    .parse::<usize>()
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
            );
        }
    }
    let length = content_length
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length"))?;
    if length > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "language-server message exceeds 16 MiB",
        ));
    }
    let mut payload = vec![0; length];
    reader.read_exact(&mut payload)?;
    Ok(Some(payload))
}

fn write_message(writer: &mut impl Write, message: &Value) -> io::Result<()> {
    let payload = serde_json::to_vec(message).map_err(io::Error::other)?;
    write!(writer, "Content-Length: {}\r\n\r\n", payload.len())?;
    writer.write_all(&payload)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn framed(value: &Value) -> Vec<u8> {
        let payload = serde_json::to_vec(value).unwrap();
        let mut message = format!("Content-Length: {}\r\n\r\n", payload.len()).into_bytes();
        message.extend(payload);
        message
    }

    #[test]
    fn positions_count_utf16_code_units() {
        assert_eq!(lsp_position("A│😀B", 4), json!({"line": 0, "character": 2}));
        assert_eq!(lsp_position("A│😀B", 8), json!({"line": 0, "character": 4}));
        assert_eq!(lsp_position("A\nB", 3), json!({"line": 1, "character": 1}));
    }

    #[test]
    fn open_publishes_parser_diagnostics() {
        let mut input = Vec::new();
        input.extend(framed(
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        ));
        input.extend(framed(&json!({
            "jsonrpc":"2.0",
            "method":"textDocument/didOpen",
            "params":{"textDocument":{"uri":"file:///bad.csv","languageId":"marksheet","version":1,"text":"A,B\n1,\"bad\n"}}
        })));
        input.extend(framed(
            &json!({"jsonrpc":"2.0","id":2,"method":"shutdown","params":null}),
        ));
        input.extend(framed(
            &json!({"jsonrpc":"2.0","method":"exit","params":null}),
        ));
        let mut output = Vec::new();
        serve(&mut Cursor::new(input), &mut output).unwrap();
        let rendered = String::from_utf8(output).unwrap();
        assert!(rendered.contains("MS1102"));
        assert!(rendered.contains("publishDiagnostics"));
        assert!(rendered.contains("textDocumentSync"));
    }

    #[test]
    fn rejects_oversized_protocol_messages_before_allocation() {
        let input = format!("Content-Length: {}\r\n\r\n", MAX_MESSAGE_BYTES + 1);
        let error = read_message(&mut Cursor::new(input)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn diagnostic_range_uses_byte_span() {
        let diagnostic = Diagnostic {
            code: marksheet_model::DiagnosticCode::new("MS1102").unwrap(),
            severity: Severity::Error,
            message: "bad".to_owned(),
            primary: marksheet_model::LabeledSpan {
                span: marksheet_model::ByteSpan { start: 4, end: 8 },
                label: None,
            },
            related: Vec::new(),
            context: None,
            suggestion: None,
        };
        let value = lsp_diagnostic("A│😀B", &diagnostic);
        assert_eq!(value["range"]["start"], json!({"line": 0, "character": 2}));
        assert_eq!(value["range"]["end"], json!({"line": 0, "character": 4}));
    }
}
