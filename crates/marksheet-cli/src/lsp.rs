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
const MAX_HEADER_BYTES: usize = 8 * 1024;
const POSITION_CHECKPOINT_BYTES: usize = 128;

pub(crate) fn run() -> io::Result<ExitCode> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    serve(&mut stdin.lock(), &mut stdout.lock())
}

fn serve(reader: &mut impl BufRead, writer: &mut impl Write) -> io::Result<ExitCode> {
    let mut lifecycle = Lifecycle::Uninitialized;
    while let Some(payload) = read_message(reader)? {
        let Some(message) = decode_message(writer, &payload)? else {
            continue;
        };
        if let Some(exit_code) = handle_message(&message, &mut lifecycle, writer)? {
            return Ok(exit_code);
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn handle_message(
    message: &Value,
    lifecycle: &mut Lifecycle,
    writer: &mut impl Write,
) -> io::Result<Option<ExitCode>> {
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    let id = message.get("id");
    if method == "exit" {
        return Ok(Some(if *lifecycle == Lifecycle::Shutdown {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }));
    }
    if *lifecycle == Lifecycle::Uninitialized && method != "initialize" {
        if let Some(id) = id {
            write_error(writer, id, -32002, "Server not initialized")?;
        }
        return Ok(None);
    }
    if *lifecycle == Lifecycle::Shutdown {
        if let Some(id) = id {
            write_error(writer, id, -32600, "Server has shut down")?;
        }
        return Ok(None);
    }
    handle_active_message(message, lifecycle, writer, method, id)?;
    Ok(None)
}

fn handle_active_message(
    message: &Value,
    lifecycle: &mut Lifecycle,
    writer: &mut impl Write,
    method: &str,
    id: Option<&Value>,
) -> io::Result<()> {
    match method {
        "initialize" => initialize(lifecycle, writer, id),
        "textDocument/didOpen" => {
            let text_document = &message["params"]["textDocument"];
            if let (Some(uri), Some(text)) = (
                text_document["uri"].as_str(),
                text_document["text"].as_str(),
            ) {
                publish_diagnostics(writer, uri, text)?;
            }
            Ok(())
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
            Ok(())
        }
        "textDocument/didClose" => {
            if let Some(uri) = message["params"]["textDocument"]["uri"].as_str() {
                write_message(writer, &publish_message(uri, &[]))?;
            }
            Ok(())
        }
        "shutdown" => {
            let Some(id) = id else {
                return Ok(());
            };
            *lifecycle = Lifecycle::Shutdown;
            write_message(writer, &json!({"jsonrpc": "2.0", "id": id, "result": null}))?;
            Ok(())
        }
        "initialized" | "$/cancelRequest" => Ok(()),
        _ => {
            if let Some(id) = id {
                write_error(writer, id, -32601, "method not supported")?;
            }
            Ok(())
        }
    }
}

fn initialize(
    lifecycle: &mut Lifecycle,
    writer: &mut impl Write,
    id: Option<&Value>,
) -> io::Result<()> {
    let Some(id) = id else {
        return Ok(());
    };
    if *lifecycle != Lifecycle::Uninitialized {
        write_error(writer, id, -32600, "Server is already initialized")?;
        return Ok(());
    }
    *lifecycle = Lifecycle::Initialized;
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
    Ok(())
}

fn decode_message(writer: &mut impl Write, payload: &[u8]) -> io::Result<Option<Value>> {
    let Ok(message) = serde_json::from_slice(payload) else {
        write_error(writer, &Value::Null, -32700, "parse error")?;
        return Ok(None);
    };
    Ok(Some(message))
}

fn publish_diagnostics(writer: &mut impl Write, uri: &str, text: &str) -> io::Result<()> {
    let positions = SourcePositions::new(text);
    let diagnostics: Vec<_> = crate::commands::diagnostics_for_source(text.as_bytes())
        .iter()
        .map(|diagnostic| lsp_diagnostic_with_positions(diagnostic, &positions))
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

fn lsp_diagnostic_with_positions(
    diagnostic: &Diagnostic,
    positions: &SourcePositions<'_>,
) -> Value {
    let range = diagnostic.primary.span;
    json!({
        "range": {
            "start": positions.position(range.start),
            "end": positions.position(range.end)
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

#[derive(Clone, Copy, Eq, PartialEq)]
enum Lifecycle {
    Uninitialized,
    Initialized,
    Shutdown,
}

struct SourcePositions<'source> {
    source: &'source str,
    line_starts: Vec<u32>,
    checkpoints: Vec<Utf16Checkpoint>,
}

#[derive(Clone, Copy)]
struct Utf16Checkpoint {
    byte_offset: u32,
    line_index: u32,
    utf16_offset: u32,
}

impl<'source> SourcePositions<'source> {
    fn new(source: &'source str) -> Self {
        let mut line_starts = vec![0];
        let mut checkpoints = Vec::with_capacity(source.len() / POSITION_CHECKPOINT_BYTES);
        let mut line_index = 0;
        let mut line_utf16_offset = 0;
        let mut last_checkpoint_byte_offset = 0;

        for (byte_offset, character) in source.char_indices() {
            if character == '\n' {
                let next_line_start = byte_offset + character.len_utf8();
                line_starts.push(to_position_offset(next_line_start));
                line_index += 1;
                line_utf16_offset = 0;
                last_checkpoint_byte_offset = next_line_start;
                continue;
            }

            if byte_offset - last_checkpoint_byte_offset >= POSITION_CHECKPOINT_BYTES {
                checkpoints.push(Utf16Checkpoint {
                    byte_offset: to_position_offset(byte_offset),
                    line_index: to_position_offset(line_index),
                    utf16_offset: to_position_offset(line_utf16_offset),
                });
                last_checkpoint_byte_offset = byte_offset;
            }
            line_utf16_offset += character.len_utf16();
        }

        Self {
            source,
            line_starts,
            checkpoints,
        }
    }

    fn position(&self, byte_offset: u64) -> Value {
        let offset = usize::try_from(byte_offset)
            .unwrap_or(self.source.len())
            .min(self.source.len());
        let offset = to_position_offset(offset);
        let line_index = self
            .line_starts
            .partition_point(|line_start| *line_start <= offset)
            .saturating_sub(1);
        let checkpoint_count = self
            .checkpoints
            .partition_point(|checkpoint| checkpoint.byte_offset <= offset);
        let checkpoint = checkpoint_count
            .checked_sub(1)
            .and_then(|index| self.checkpoints.get(index))
            .filter(|checkpoint| from_position_offset(checkpoint.line_index) == line_index);
        let (start, mut character) = checkpoint.map_or_else(
            || (from_position_offset(self.line_starts[line_index]), 0),
            |checkpoint| {
                (
                    from_position_offset(checkpoint.byte_offset),
                    from_position_offset(checkpoint.utf16_offset),
                )
            },
        );

        for (relative_offset, next_character) in self.source[start..].char_indices() {
            let character_start = start + relative_offset;
            let character_end = character_start + next_character.len_utf8();
            if character_end > from_position_offset(offset) || next_character == '\n' {
                break;
            }
            character += next_character.len_utf16();
        }

        json!({"line": line_index, "character": character})
    }
}

fn to_position_offset(value: usize) -> u32 {
    u32::try_from(value).expect("language-server messages are bounded below 4 GiB")
}

fn from_position_offset(value: u32) -> usize {
    usize::try_from(value).expect("position index uses u32 offsets")
}

fn read_message(reader: &mut impl BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut content_length = None;
    let mut header_bytes = 0;
    loop {
        let Some(header) = read_header_line(reader, &mut header_bytes)? else {
            return if content_length.is_some() {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "language-server header ended before its terminator",
                ))
            } else {
                Ok(None)
            };
        };
        if header == b"\r\n" || header == b"\n" {
            break;
        }
        let header = std::str::from_utf8(&header).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid header encoding: {error}"),
            )
        })?;
        if let Some(value) = header
            .strip_suffix("\r\n")
            .or_else(|| header.strip_suffix('\n'))
            .and_then(|line| line.split_once(':'))
            .filter(|(name, _)| name.eq_ignore_ascii_case("Content-Length"))
            .map(|(_, value)| value)
        {
            if content_length.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "duplicate Content-Length header",
                ));
            }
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

fn read_header_line(
    reader: &mut impl BufRead,
    header_bytes: &mut usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    loop {
        if *header_bytes == MAX_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "language-server headers exceed 8 KiB",
            ));
        }
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "language-server header line ended unexpectedly",
                ))
            };
        }
        let remaining = MAX_HEADER_BYTES.checked_sub(*header_bytes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "language-server headers exceed 8 KiB",
            )
        })?;
        let available = buffer.len().min(remaining);
        let consumed = buffer[..available]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available, |index| index + 1);
        let has_line_ending = consumed <= available && buffer[consumed - 1] == b'\n';
        line.extend_from_slice(&buffer[..consumed]);
        reader.consume(consumed);
        *header_bytes += consumed;
        if has_line_ending {
            return Ok(Some(line));
        }
        if *header_bytes == MAX_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "language-server headers exceed 8 KiB",
            ));
        }
    }
}

fn write_error(writer: &mut impl Write, id: &Value, code: i32, message: &str) -> io::Result<()> {
    write_message(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message}
        }),
    )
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
        framed_payload(&payload)
    }

    fn framed_payload(payload: &[u8]) -> Vec<u8> {
        let mut message = format!("Content-Length: {}\r\n\r\n", payload.len()).into_bytes();
        message.extend(payload);
        message
    }

    fn output_messages(output: Vec<u8>) -> Vec<Value> {
        let mut reader = Cursor::new(output);
        let mut messages = Vec::new();
        while let Some(payload) = read_message(&mut reader).unwrap() {
            messages.push(serde_json::from_slice(&payload).unwrap());
        }
        messages
    }

    fn naive_position(source: &str, byte_offset: u64) -> Value {
        let mut offset = usize::try_from(byte_offset)
            .unwrap_or(source.len())
            .min(source.len());
        while !source.is_char_boundary(offset) {
            offset -= 1;
        }
        let prefix = &source[..offset];
        let line = prefix.bytes().filter(|byte| *byte == b'\n').count();
        let line_start = prefix.rfind('\n').map_or(0, |index| index + 1);
        json!({"line": line, "character": prefix[line_start..].encode_utf16().count()})
    }

    #[test]
    fn positions_count_utf16_code_units() {
        let positions = SourcePositions::new("A│😀B");
        assert_eq!(positions.position(4), json!({"line": 0, "character": 2}));
        assert_eq!(positions.position(8), json!({"line": 0, "character": 4}));
        assert_eq!(
            SourcePositions::new("A\nB").position(3),
            json!({"line": 1, "character": 1})
        );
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
        assert_eq!(
            serve(&mut Cursor::new(input), &mut output).unwrap(),
            ExitCode::SUCCESS
        );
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
    fn rejects_oversized_protocol_headers_without_reading_unbounded_lines() {
        let input = vec![b'x'; MAX_HEADER_BYTES + 1];
        let error = read_message(&mut Cursor::new(input)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("headers exceed 8 KiB"));
    }

    #[test]
    fn rejects_headers_that_reach_the_limit_before_the_terminator() {
        let mut input = b"Content-Length: 0\r\nX:".to_vec();
        input.extend(std::iter::repeat_n(
            b'x',
            MAX_HEADER_BYTES - input.len() - b"\r\n".len(),
        ));
        input.extend(b"\r\n\r\n");

        let error = read_message(&mut Cursor::new(input)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("headers exceed 8 KiB"));
    }

    #[test]
    fn parse_errors_are_reported_and_do_not_end_the_session() {
        let mut input = framed_payload(br#"{"jsonrpc":"2.0","method":]"#);
        input.extend(framed(
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        ));
        input.extend(framed(
            &json!({"jsonrpc":"2.0","id":2,"method":"shutdown","params":null}),
        ));
        input.extend(framed(
            &json!({"jsonrpc":"2.0","method":"exit","params":null}),
        ));

        let mut output = Vec::new();
        assert_eq!(
            serve(&mut Cursor::new(input), &mut output).unwrap(),
            ExitCode::SUCCESS
        );
        let messages = output_messages(output);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["id"], Value::Null);
        assert_eq!(messages[0]["error"]["code"], -32700);
        assert_eq!(messages[1]["id"], 1);
        assert_eq!(messages[2]["id"], 2);
    }

    #[test]
    fn lifecycle_requires_shutdown_and_ignores_messages_afterward() {
        let mut without_shutdown = Vec::new();
        without_shutdown.extend(framed(
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        ));
        without_shutdown.extend(framed(
            &json!({"jsonrpc":"2.0","method":"shutdown","params":null}),
        ));
        without_shutdown.extend(framed(
            &json!({"jsonrpc":"2.0","method":"exit","params":null}),
        ));
        assert_eq!(
            serve(&mut Cursor::new(without_shutdown), &mut Vec::new()).unwrap(),
            ExitCode::FAILURE
        );

        let mut after_shutdown = Vec::new();
        after_shutdown.extend(framed(
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        ));
        after_shutdown.extend(framed(
            &json!({"jsonrpc":"2.0","id":2,"method":"shutdown","params":null}),
        ));
        after_shutdown.extend(framed(&json!({
            "jsonrpc":"2.0",
            "method":"textDocument/didOpen",
            "params":{"textDocument":{"uri":"file:///bad.csv","languageId":"marksheet","version":1,"text":"A,B\n1,\"bad\n"}}
        })));
        after_shutdown.extend(framed(
            &json!({"jsonrpc":"2.0","method":"exit","params":null}),
        ));
        let mut output = Vec::new();
        assert_eq!(
            serve(&mut Cursor::new(after_shutdown), &mut output).unwrap(),
            ExitCode::SUCCESS
        );
        let messages = output_messages(output);
        assert_eq!(messages.len(), 2);
        assert!(
            messages
                .iter()
                .all(|message| message["method"] != "textDocument/publishDiagnostics")
        );
    }

    #[test]
    fn positions_scale_with_sparse_utf16_checkpoints() {
        let ascii_prefix = "a".repeat(POSITION_CHECKPOINT_BYTES * 4);
        let source = format!("{ascii_prefix}😀");
        let positions = SourcePositions::new(&source);
        assert!(positions.checkpoints.len() > 1);
        assert_eq!(positions.position(1), json!({"line": 0, "character": 1}));
        assert_eq!(
            positions.position(u64::try_from(ascii_prefix.len()).unwrap()),
            json!({"line": 0, "character": ascii_prefix.len()})
        );
        assert_eq!(
            positions.position(u64::try_from(source.len()).unwrap()),
            json!({"line": 0, "character": ascii_prefix.len() + 2})
        );
        assert_eq!(
            positions.position(u64::try_from(ascii_prefix.len() + 2).unwrap()),
            json!({"line": 0, "character": ascii_prefix.len()})
        );
    }

    #[test]
    fn positions_store_short_lines_without_per_line_checkpoint_allocations() {
        let source = "\n".repeat(10_000);
        let positions = SourcePositions::new(&source);
        assert_eq!(positions.line_starts.len(), 10_001);
        assert!(positions.checkpoints.is_empty());
        assert_eq!(
            positions.position(u64::try_from(source.len()).unwrap()),
            json!({"line": 10_000, "character": 0})
        );
    }

    #[test]
    fn sparse_positions_match_naive_utf16_conversion() {
        let source = format!(
            "{}😀{}\n{}\n{}",
            "a".repeat(POSITION_CHECKPOINT_BYTES * 2),
            "b".repeat(POSITION_CHECKPOINT_BYTES),
            "│".repeat(POSITION_CHECKPOINT_BYTES),
            "😀".repeat(POSITION_CHECKPOINT_BYTES),
        );
        let positions = SourcePositions::new(&source);

        for offset in 0..=source.len() {
            let offset = u64::try_from(offset).unwrap();
            assert_eq!(positions.position(offset), naive_position(&source, offset));
        }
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
        let positions = SourcePositions::new("A│😀B");
        let value = lsp_diagnostic_with_positions(&diagnostic, &positions);
        assert_eq!(value["range"]["start"], json!({"line": 0, "character": 2}));
        assert_eq!(value["range"]["end"], json!({"line": 0, "character": 4}));
    }
}
