"use strict";

const vscode = require("vscode");
const childProcess = require("node:child_process");
const fs = require("node:fs/promises");
const os = require("node:os");
const path = require("node:path");
const { columnName, parseProtocol, previewHtml, utf8ByteToUtf16Offset } = require("./core");

const candidateExtensions = new Set([".ms", ".csv", ".md"]);

function isCandidate(document) {
  return document.languageId === "marksheet" || candidateExtensions.has(path.extname(document.fileName).toLowerCase());
}

function run(command, args) {
  return new Promise((resolve, reject) => {
    childProcess.execFile(command, args, { encoding: "utf8", maxBuffer: 16 * 1024 * 1024 }, (error, stdout, stderr) => {
      if (error && !stdout) {
        reject(new Error(stderr.trim() || error.message));
      } else {
        resolve(stdout);
      }
    });
  });
}

async function withTemporarySource(document, operation) {
  const directory = await fs.mkdtemp(path.join(os.tmpdir(), "marksheet-editor-"));
  const suffix = candidateExtensions.has(path.extname(document.fileName).toLowerCase())
    ? path.extname(document.fileName)
    : ".ms";
  const sourcePath = path.join(directory, `workbook${suffix}`);
  try {
    await fs.writeFile(sourcePath, document.getText(), "utf8");
    return await operation(sourcePath);
  } finally {
    await fs.rm(directory, { recursive: true, force: true });
  }
}

function executable() {
  return vscode.workspace.getConfiguration("marksheet").get("executablePath", "marksheet");
}

function diagnosticSeverity(severity) {
  if (severity === "warning") return vscode.DiagnosticSeverity.Warning;
  if (severity === "info") return vscode.DiagnosticSeverity.Information;
  return vscode.DiagnosticSeverity.Error;
}

async function validate(document, collection) {
  if (!isCandidate(document) || document.isClosed) return;
  try {
    const report = await withTemporarySource(document, async (sourcePath) =>
      parseProtocol(await run(executable(), ["check", "--format", "json", sourcePath]), "marksheet-check@1"));
    const text = document.getText();
    const diagnostics = report.diagnostics.map((item) => {
      const start = document.positionAt(utf8ByteToUtf16Offset(text, item.primary.start));
      const end = document.positionAt(utf8ByteToUtf16Offset(text, item.primary.end));
      const diagnostic = new vscode.Diagnostic(new vscode.Range(start, end), `${item.code}: ${item.message}`, diagnosticSeverity(item.severity));
      diagnostic.code = item.code;
      diagnostic.source = "marksheet";
      return diagnostic;
    });
    collection.set(document.uri, diagnostics);
  } catch (error) {
    collection.delete(document.uri);
    vscode.window.showErrorMessage(`Marksheet validation failed: ${error.message}`);
  }
}

async function preview(document) {
  if (!document || !isCandidate(document)) {
    throw new Error("open a .ms, .csv, or .md workbook first");
  }
  const configuration = vscode.workspace.getConfiguration("marksheet");
  const rowCount = configuration.get("previewRows", 30);
  const columnCount = configuration.get("previewColumns", 12);
  const result = await withTemporarySource(document, async (sourcePath) => {
    const inspection = parseProtocol(await run(executable(), ["inspect", sourcePath]), "marksheet-inspect@1");
    const sheet = inspection.workbook?.sheets?.[0];
    if (!sheet) throw new Error(inspection.error?.message || "workbook has no previewable sheet");
    const range = `A1:${columnName(columnCount)}${rowCount}`;
    const calculation = parseProtocol(await run(executable(), ["calc", sourcePath, "--sheet", sheet.id, "--range", range, "--format", "json"]), "marksheet-calc@1");
    return { sheet, range, calculation };
  });
  const panel = vscode.window.createWebviewPanel("marksheet.preview", `Preview ${path.basename(document.fileName)}`, vscode.ViewColumn.Beside, { enableScripts: false });
  panel.webview.html = previewHtml(path.basename(document.fileName), result.sheet.label, result.range, result.calculation);
}

function activate(context) {
  const diagnostics = vscode.languages.createDiagnosticCollection("marksheet");
  const timers = new Map();
  const queueValidation = (document, immediate = false) => {
    if (!isCandidate(document)) return;
    clearTimeout(timers.get(document.uri.toString()));
    const delay = immediate ? 0 : vscode.workspace.getConfiguration("marksheet").get("validationDelay", 300);
    timers.set(document.uri.toString(), setTimeout(() => void validate(document, diagnostics), delay));
  };

  context.subscriptions.push(
    diagnostics,
    vscode.workspace.onDidOpenTextDocument((document) => queueValidation(document, true)),
    vscode.workspace.onDidChangeTextDocument((event) => queueValidation(event.document)),
    vscode.workspace.onDidCloseTextDocument((document) => diagnostics.delete(document.uri)),
    vscode.commands.registerCommand("marksheet.validate", () => {
      const document = vscode.window.activeTextEditor?.document;
      if (document) return validate(document, diagnostics);
      return undefined;
    }),
    vscode.commands.registerCommand("marksheet.preview", async () => {
      try {
        await preview(vscode.window.activeTextEditor?.document);
      } catch (error) {
        vscode.window.showErrorMessage(`Marksheet preview failed: ${error.message}`);
      }
    }),
    { dispose: () => { for (const timer of timers.values()) clearTimeout(timer); } },
  );
  for (const document of vscode.workspace.textDocuments) queueValidation(document, true);
}

function deactivate() {}

module.exports = { activate, deactivate };
