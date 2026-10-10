import { describe, expect, it, vi } from "vitest";
import { ViewerApp } from "../src/app";
import { LocalFileSession } from "../src/local-file";
import { MemoryRecentStore } from "../src/library";
import type {
  A1Range,
  AuthoredValue,
  Diagnostic,
  EditTransaction,
  NameSummary,
  ExtensionSupportSummary,
  ScalarValue,
  StyledRegion,
  StyleProperties,
  ViewCompleteness,
  VisibleRegion,
  WorkbookSnapshot,
  WorkerResponseEnvelope,
} from "../src/protocol";
import type { WorkbenchAdapter } from "../src/worker-adapter";

const encoder = new TextEncoder();

function styleProperties(overrides: Partial<StyleProperties> = {}): StyleProperties {
  return {
    bold: null, italic: null, wrap: null, text_color: null, fill: null, font_size: null,
    align: null, valign: null, number: null, decimals: null, currency: null,
    ...overrides,
  };
}

function diagnostic(code: string, message: string, start = 0): Diagnostic {
  return {
    code,
    severity: "error",
    message,
    primary: { span: { start, end: start + 1 }, label: null },
    related: [],
    context: null,
    suggestion: null,
  };
}

function response(payload: WorkerResponseEnvelope["response"], revision = 1): WorkerResponseEnvelope {
  return { protocol: "marksheet-worker@1", request_id: crypto.randomUUID(), revision, response: payload };
}

const defaultSheets = [
  { id: "inputs", label: "Inputs", authored_cell_count: 1, table_count: 0 },
  { id: "summary", label: "Summary", authored_cell_count: 1, table_count: 0 },
];

const defaultNames: NameSummary[] = [
  { id: "first_input", target: { Cell: { sheet: "inputs", coordinate: { column: 1, row: 1 } } } },
];

type ExtensionState = Pick<
  WorkbookSnapshot,
  "extension_declarations" | "extension_instances" | "extension_support"
>;

function completeExtensions(
  overrides: Partial<ExtensionSupportSummary> = {},
): ExtensionState {
  return {
    extension_declarations: [],
    extension_instances: [],
    extension_support: {
      supported_capabilities: ["assertions@1"],
      capabilities_complete: true,
      calculation_complete: true,
      rendering_complete: true,
      validation_complete: true,
      valid: true,
      ...overrides,
    },
  };
}

function snapshot(
  revision = 1,
  editable = true,
  diagnostics: Diagnostic[] = [],
  sheets = defaultSheets,
  diagnosticsOmitted = 0,
  extensions = completeExtensions(),
  names = defaultNames,
): WorkbookSnapshot {
  return {
    revision,
    diagnostics,
    diagnostics_omitted: diagnosticsOmitted,
    editable,
    locale: "en-US",
    timezone: "UTC",
    formula_profile: "portable-v1",
    sheets,
    names,
    style_count: 1,
    name_count: names.length,
    ...extensions,
  };
}

function region(
  sheet: string,
  range: A1Range,
  completeness: ViewCompleteness = { calculation_complete: true, rendering_complete: true },
  cellValue: AuthoredValue = { kind: "formula", value: "=1+1" },
  calculated: ScalarValue | null = { kind: "number", value: 2 },
): VisibleRegion {
  return {
    sheet: {
      id: sheet,
      label: sheet === "inputs" ? "Inputs" : "Summary",
      authored_cell_count: 1,
      virtual_cell_count: 0,
      footprint_count: 1,
      source_span: null,
    },
    range,
    completeness,
    cells: [{
      coordinate: { column: 1, row: 1 },
      source: { Authored: { value: cellValue, source_span: { start: 10, end: 14 } } },
      calculated,
      style: {
        properties: styleProperties({ bold: true }),
        layers: [{ id: "headline", style_source_span: null, application_source_span: null }],
      },
      column: { size: null, source_span: null },
      row: { size: null, source_span: null },
    }],
    style_regions: [],
    columns: [],
    rows: [],
    diagnostics: [],
  };
}

class MockAdapter implements WorkbenchAdapter {
  currentRevision = 0;
  lastAcceptedSource: Uint8Array | undefined;
  source: Uint8Array<ArrayBufferLike> = encoder.encode("@marksheet 0.1\n@sheet inputs \"Inputs\"\n1\n");
  diagnostics: Diagnostic[] = [];
  diagnosticsOmitted = 0;
  regionDiagnosticsOmitted = 0;
  regionDiagnostics: Diagnostic[] = [];
  visibleRegionError: unknown;
  editable = true;
  extensionState = completeExtensions();
  regionCompleteness: ViewCompleteness = { calculation_complete: true, rendering_complete: true };
  sheets = defaultSheets;
  names: NameSummary[] = defaultNames;
  styleRegions: StyledRegion[] = [];
  cellValue: AuthoredValue = { kind: "formula", value: "=1+1" };
  cellCalculated: ScalarValue | null = { kind: "number", value: 2 };
  edit = vi.fn(async (_transaction: EditTransaction) => {
    this.currentRevision += 1;
    this.source = encoder.encode("@marksheet 0.1\n@sheet inputs \"Inputs\"\n2\n");
    return response({
      kind: "edited",
      changed: true,
      patches: [{ span: { start: 42, end: 43 }, replacement: [50] }],
      snapshot: snapshot(
        this.currentRevision,
        this.editable,
        this.diagnostics,
        this.sheets,
        this.diagnosticsOmitted,
        this.extensionState,
        this.names,
      ),
    }, this.currentRevision);
  });

  async open(source: Uint8Array) {
    const repeated = this.currentRevision > 0;
    this.currentRevision = repeated ? this.currentRevision + 1 : 1;
    this.source = source.slice();
    this.lastAcceptedSource = source.slice();
    this.sheets = new TextDecoder().decode(source) === "second"
      ? [{ id: "other", label: "Other", authored_cell_count: 0, table_count: 0 }]
      : defaultSheets;
    const kind: "opened" | "replaced" = repeated ? "replaced" : "opened";
    return response({
      kind,
      snapshot: snapshot(
        this.currentRevision,
        this.editable,
        this.diagnostics,
        this.sheets,
        this.diagnosticsOmitted,
        this.extensionState,
        this.names,
      ),
    }, this.currentRevision);
  }

  async replaceSource(source: Uint8Array) {
    this.source = source;
    this.currentRevision += 1;
    return response({
      kind: "replaced",
      snapshot: snapshot(
        this.currentRevision,
        this.editable,
        this.diagnostics,
        this.sheets,
        this.diagnosticsOmitted,
        this.extensionState,
        this.names,
      ),
    }, this.currentRevision);
  }

  async snapshot() {
    return response({
      kind: "snapshot",
      snapshot: snapshot(
        this.currentRevision,
        this.editable,
        this.diagnostics,
        this.sheets,
        this.diagnosticsOmitted,
        this.extensionState,
        this.names,
      ),
    }, this.currentRevision);
  }

  visibleRegion = vi.fn(async (sheet: string, range: A1Range) => {
    if (this.visibleRegionError) throw this.visibleRegionError;
    const visible = region(sheet, range, this.regionCompleteness, this.cellValue, this.cellCalculated);
    visible.style_regions = this.styleRegions;
    visible.diagnostics = this.regionDiagnostics;
    const payload = {
      kind: "visible_region" as const,
      region: visible,
      diagnostics_omitted: this.regionDiagnosticsOmitted,
    };
    return response(payload, this.currentRevision);
  });

  calculate = vi.fn(async (_sheet: string, _range: A1Range) => {
    throw new Error("visible-region refresh must not request standalone calculation");
  });

  async sourceBytes() {
    return response({ kind: "source_bytes", source: [...this.source] }, this.currentRevision);
  }

  async cancelAndRestart() {}
  dispose() {}
}

describe("viewer browser shell", () => {
  it("keeps source-order tabs and realizes only the bounded viewport", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    const app = new ViewerApp(root, adapter);

    await app.openSource(encoder.encode("fixture"), "fixture.ms");

    expect([...root.querySelectorAll(".sheet-tab")].map((tab) => tab.textContent)).toEqual(["Inputs", "Summary"]);
    expect(root.querySelectorAll(".grid-cell")).toHaveLength(648);
    expect(root.querySelector<HTMLElement>("[data-coordinate='1:1']")?.textContent).toBe("2");
    expect((root.querySelector("#formula-input") as HTMLInputElement).value).toBe("=1+1");
    expect(adapter.calculate).not.toHaveBeenCalled();
    app.dispose();
    root.remove();
  });

  it("opens CSV files through the byte-based worker path and preserves their save filename", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    const open = vi.spyOn(adapter, "open");
    const app = new ViewerApp(root, adapter);
    const csv = "Name,Amount\nRent,1500\n";
    const file = new File([csv], "budget.csv", { type: "text/csv" });
    const input = root.querySelector<HTMLInputElement>("#file-input")!;
    Object.defineProperty(input, "files", { configurable: true, value: [file] });

    input.dispatchEvent(new Event("change", { bubbles: true }));

    await vi.waitFor(() => expect(open).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(root.querySelector("#status")?.textContent)
      .toBe("Opened budget.csv at revision 1"));
    expect(open).toHaveBeenCalledWith(encoder.encode(csv));
    expect(root.querySelector("#file-name")?.textContent).toBe("budget.csv");

    const anchorClick = vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(() => {});
    (root.querySelector("#save-file") as HTMLButtonElement).click();
    await vi.waitFor(() => expect(anchorClick).toHaveBeenCalledTimes(1));
    expect(anchorClick.mock.instances[0]).toHaveProperty("download", "budget.csv");
    anchorClick.mockRestore();
    app.dispose();
    root.remove();
  });

  it("opens Markdown tables through the byte-based worker path and preserves their save filename", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    const open = vi.spyOn(adapter, "open");
    const app = new ViewerApp(root, adapter);
    const markdown = "| Name | Amount |\n| --- | ---: |\n| Rent | 1500 |\n";
    const file = new File([markdown], "budget.md", { type: "text/markdown" });
    const input = root.querySelector<HTMLInputElement>("#file-input")!;
    Object.defineProperty(input, "files", { configurable: true, value: [file] });

    input.dispatchEvent(new Event("change", { bubbles: true }));

    await vi.waitFor(() => expect(open).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(root.querySelector("#status")?.textContent)
      .toBe("Opened budget.md at revision 1"));
    expect(open).toHaveBeenCalledWith(encoder.encode(markdown));
    expect(root.querySelector("#file-name")?.textContent).toBe("budget.md");

    const anchorClick = vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(() => {});
    (root.querySelector("#save-file") as HTMLButtonElement).click();
    await vi.waitFor(() => expect(anchorClick).toHaveBeenCalledTimes(1));
    expect(anchorClick.mock.instances[0]).toHaveProperty("download", "budget.md");
    anchorClick.mockRestore();
    app.dispose();
    root.remove();
  });

  it("renders calculated values from visible-region without standalone calculation", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    adapter.cellCalculated = { kind: "number", value: 17 };
    const app = new ViewerApp(root, adapter);

    await app.openSource(encoder.encode("fixture"), "projection.ms");

    expect(root.querySelector<HTMLElement>("[data-coordinate='1:1']")?.textContent).toBe("17");
    expect(adapter.visibleRegion).toHaveBeenCalledTimes(1);
    expect(adapter.calculate).not.toHaveBeenCalled();
    app.dispose();
    root.remove();
  });

  it("supports arrow-key focus movement within the ARIA grid", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const app = new ViewerApp(root, new MockAdapter());
    await app.openSource(encoder.encode("fixture"), "fixture.ms");
    const a1 = root.querySelector<HTMLElement>("[data-coordinate='1:1']")!;
    a1.focus();
    a1.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true }));
    await vi.waitFor(() => expect(root.querySelector(".cell-selected")?.getAttribute("data-coordinate")).toBe("2:1"));
    expect((document.activeElement as HTMLElement).dataset.coordinate).toBe("2:1");
    app.dispose();
    root.remove();
  });

  it("materially renders a style region on an un-authored blank cell", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    adapter.styleRegions = [{
      range: { start: { column: 3, row: 3 }, end: { column: 3, row: 3 } },
      source_order: 4,
      style: {
        properties: styleProperties({ italic: true, fill: "#123456", valign: "Bottom" }),
        layers: [{ id: "blank_note", style_source_span: null, application_source_span: null }],
      },
    }];
    const app = new ViewerApp(root, adapter);
    await app.openSource(encoder.encode("fixture"), "blank-style.ms");
    const c3 = root.querySelector<HTMLElement>("[data-coordinate='3:3']")!;
    expect(c3.classList.contains("cell-styled-blank")).toBe(true);
    expect(c3.style.backgroundColor).toBe("#123456");
    expect(c3.style.fontStyle).toBe("italic");
    expect(c3.style.alignItems).toBe("flex-end");
    app.dispose();
    root.remove();
  });

  it("keeps distant virtual-grid ARIA indices internally bounded", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const app = new ViewerApp(root, new MockAdapter());
    await app.openSource(encoder.encode("fixture"), "fixture.ms");
    const nameBox = root.querySelector("#name-box") as HTMLInputElement;
    nameBox.value = "BDW1000000";
    nameBox.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    await vi.waitFor(() => expect(root.querySelector("#viewport-status")?.textContent).toContain("999997"));
    const grid = root.querySelector("#grid")!;
    expect(grid.getAttribute("aria-rowcount")).toBe("37");
    expect(grid.getAttribute("aria-colcount")).toBe("19");
    expect(grid.querySelectorAll(":scope > [role='row']")).toHaveLength(37);
    for (const cell of grid.querySelectorAll("[role='gridcell']")) {
      expect(cell.parentElement?.getAttribute("role")).toBe("row");
      expect(Number(cell.getAttribute("aria-colindex"))).toBeLessThanOrEqual(19);
    }
    app.dispose();
    root.remove();
  });

  it("deduplicates and caps diagnostic DOM rows", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    adapter.diagnostics = Array.from({ length: 150 }, (_, index) => ({
      ...diagnostic(`W${index}`, `warning ${index}`, index),
      severity: "warning" as const,
    }));
    adapter.diagnostics.push(adapter.diagnostics[0]!);
    const app = new ViewerApp(root, adapter);
    await app.openSource(encoder.encode("fixture"), "fixture.ms");
    expect(root.querySelectorAll(".diagnostic:not(.diagnostic-overflow)")).toHaveLength(100);
    expect(root.querySelector(".diagnostic-overflow")?.textContent).toContain("50 additional");
    expect(root.querySelector("#diagnostic-count")?.textContent).toBe("100 of 150");
    app.dispose();
    root.remove();
  });

  it("reports worker-level diagnostic truncation separately from the DOM cap", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    adapter.diagnostics = [diagnostic("MS1000", "first"), diagnostic("MS1001", "second", 2)];
    adapter.diagnosticsOmitted = 17;
    adapter.regionDiagnosticsOmitted = 19;
    const app = new ViewerApp(root, adapter);

    await app.openSource(encoder.encode("fixture"), "truncated.ms");

    expect(root.querySelector("#diagnostic-count")?.textContent)
      .toBe("2 rendered · document +17 · viewport +19");
    expect([...root.querySelectorAll(".diagnostic-overflow")].map((row) => row.textContent)).toEqual([
      "17 additional document diagnostics were omitted by the worker resource cap.",
      "19 additional viewport diagnostics were omitted by the worker resource cap.",
    ]);
    expect(root.querySelectorAll(".diagnostic:not(.diagnostic-overflow)")).toHaveLength(2);
    app.dispose();
    root.remove();
  });

  it("accepts a repeat-open replacement and keeps UI/source coherent", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    const app = new ViewerApp(root, adapter);
    await app.openSource(encoder.encode("fixture"), "first.ms");
    await app.openSource(encoder.encode("second"), "second.ms");
    expect([...root.querySelectorAll(".sheet-tab")].map((tab) => tab.textContent)).toEqual(["Other"]);
    expect((root.querySelector("#source-view") as HTMLTextAreaElement).value).toBe("second");
    expect(adapter.lastAcceptedSource).toEqual(encoder.encode("second"));
    app.dispose();
    root.remove();
  });

  it("does not send overlapping open requests", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    const originalOpen = adapter.open.bind(adapter);
    let releaseOpen: (() => void) | undefined;
    const gate = new Promise<void>((resolve) => { releaseOpen = resolve; });
    adapter.open = vi.fn(async (source: Uint8Array) => {
      await gate;
      return originalOpen(source);
    });
    const app = new ViewerApp(root, adapter);
    const first = app.openSource(encoder.encode("fixture"), "first.ms");
    await vi.waitFor(() => expect(adapter.open).toHaveBeenCalledTimes(1));
    await expect(app.openSource(encoder.encode("second"), "second.ms"))
      .rejects.toThrow("another open, save, or edit is already in progress");
    expect(adapter.open).toHaveBeenCalledTimes(1);
    releaseOpen?.();
    await first;
    expect((root.querySelector("#source-view") as HTMLTextAreaElement).value).toBe("fixture");
    app.dispose();
    root.remove();
  });

  it("commits one semantic edit and reports its focused source patch", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    const app = new ViewerApp(root, adapter);
    await app.openSource(encoder.encode("fixture"), "fixture.ms");
    const formula = root.querySelector("#formula-input") as HTMLInputElement;
    formula.value = "=2+2";
    formula.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    await vi.waitFor(() => expect(adapter.edit).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(root.querySelector("#status")?.textContent).toContain("42..43"));

    expect(adapter.edit).toHaveBeenCalledWith({
      operations: [{
        kind: "set_cell",
        sheet: "inputs",
        coordinate: { column: 1, row: 1 },
        value: { kind: "formula", value: "=2+2" },
      }],
    });
    app.dispose();
    root.remove();
  });

  /**
   * A name's kind follows its A1 spelling (SPEC §13.4): `inputs!A1` reads as
   * one scalar, `inputs!A1:A1` is a one-cell range that yields `#VALUE!` in
   * scalar position. The shell's selection is a bare range with no kind, so
   * retargeting has to read the kind off the name it is retargeting — taking
   * it from the selection's cardinality would silently turn a one-cell range
   * name into a cell name before any core writer ran.
   */
  const retargetCases: Array<{ label: string; declared: NameSummary; expected: unknown }> = [
    {
      label: "range",
      declared: {
        id: "one_cell",
        target: {
          Range: {
            sheet: "inputs",
            range: { start: { column: 1, row: 1 }, end: { column: 1, row: 1 } },
          },
        },
      },
      expected: {
        Range: {
          sheet: "inputs",
          range: { start: { column: 2, row: 2 }, end: { column: 2, row: 2 } },
        },
      },
    },
    {
      label: "cell",
      declared: {
        id: "one_cell",
        target: { Cell: { sheet: "inputs", coordinate: { column: 1, row: 1 } } },
      },
      expected: { Cell: { sheet: "inputs", coordinate: { column: 2, row: 2 } } },
    },
  ];

  it.each(retargetCases)(
    "retargets a declared $label name to a one-cell selection without changing its kind",
    async ({ declared, expected }) => {
      const root = document.createElement("main");
      document.body.append(root);
      const adapter = new MockAdapter();
      adapter.names = [declared];
      const app = new ViewerApp(root, adapter);
      await app.openSource(encoder.encode("fixture"), "fixture.ms");

      (root.querySelector("#name-id") as HTMLInputElement).value = "one_cell";
      (root.querySelector("#name-box") as HTMLInputElement).value = "B2";
      (root.querySelector("#set-name") as HTMLButtonElement).click();
      await vi.waitFor(() => expect(adapter.edit).toHaveBeenCalledTimes(1));

      expect(adapter.edit).toHaveBeenCalledWith({
        operations: [{ kind: "set_name_target", name: "one_cell", target: expected }],
      });
      app.dispose();
      root.remove();
    },
  );

  it("names a one-cell selection as a cell when the workbook declares no such name", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    const app = new ViewerApp(root, adapter);
    await app.openSource(encoder.encode("fixture"), "fixture.ms");

    (root.querySelector("#name-id") as HTMLInputElement).value = "undeclared";
    (root.querySelector("#name-box") as HTMLInputElement).value = "B2";
    (root.querySelector("#set-name") as HTMLButtonElement).click();
    await vi.waitFor(() => expect(adapter.edit).toHaveBeenCalledTimes(1));

    expect(adapter.edit).toHaveBeenCalledWith({
      operations: [{
        kind: "set_name_target",
        name: "undeclared",
        target: { Cell: { sheet: "inputs", coordinate: { column: 2, row: 2 } } },
      }],
    });
    app.dispose();
    root.remove();
  });

  it("retargets a multi-cell selection as a range whatever kind the name holds", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    const app = new ViewerApp(root, adapter);
    await app.openSource(encoder.encode("fixture"), "fixture.ms");

    (root.querySelector("#name-id") as HTMLInputElement).value = "first_input";
    (root.querySelector("#name-box") as HTMLInputElement).value = "B2:D5";
    (root.querySelector("#set-name") as HTMLButtonElement).click();
    await vi.waitFor(() => expect(adapter.edit).toHaveBeenCalledTimes(1));

    expect(adapter.edit).toHaveBeenCalledWith({
      operations: [{
        kind: "set_name_target",
        name: "first_input",
        target: {
          Range: {
            sheet: "inputs",
            range: { start: { column: 2, row: 2 }, end: { column: 4, row: 5 } },
          },
        },
      }],
    });
    app.dispose();
    root.remove();
  });

  const roundTripCases: Array<{
    label: string;
    value: AuthoredValue;
    calculated: ScalarValue;
    expectedSource: string;
  }> = [
    { label: "blank", value: { kind: "blank" }, calculated: { kind: "blank" }, expectedSource: "" },
    {
      label: "text that looks like a number",
      value: { kind: "text", value: "42" },
      calculated: { kind: "text", value: "42" },
      expectedSource: "'42",
    },
    {
      label: "text that looks like a boolean",
      value: { kind: "text", value: "true" },
      calculated: { kind: "text", value: "true" },
      expectedSource: "'true",
    },
    {
      label: "text that looks like a formula",
      value: { kind: "text", value: "=SUM(A1)" },
      calculated: { kind: "text", value: "=SUM(A1)" },
      expectedSource: "'=SUM(A1)",
    },
    {
      label: "text that looks like a date",
      value: { kind: "text", value: "2024-01-01" },
      calculated: { kind: "text", value: "2024-01-01" },
      expectedSource: "'2024-01-01",
    },
    {
      label: "text that looks like a datetime",
      value: { kind: "text", value: "2024-01-01T12:30:00Z" },
      calculated: { kind: "text", value: "2024-01-01T12:30:00Z" },
      expectedSource: "'2024-01-01T12:30:00Z",
    },
    {
      label: "text that looks like an error",
      value: { kind: "text", value: "#REF!" },
      calculated: { kind: "text", value: "#REF!" },
      expectedSource: "'#REF!",
    },
    {
      label: "plain text",
      value: { kind: "text", value: "hello" },
      calculated: { kind: "text", value: "hello" },
      expectedSource: "hello",
    },
    {
      label: "empty text",
      value: { kind: "text", value: "" },
      calculated: { kind: "text", value: "" },
      expectedSource: "'",
    },
    {
      label: "boolean",
      value: { kind: "boolean", value: true },
      calculated: { kind: "boolean", value: true },
      expectedSource: "true",
    },
    {
      label: "number",
      value: { kind: "number", value: 42 },
      calculated: { kind: "number", value: 42 },
      expectedSource: "42",
    },
    {
      label: "date",
      value: { kind: "date", value: "2024-01-01" },
      calculated: { kind: "date", value: "2024-01-01" },
      expectedSource: "2024-01-01",
    },
    {
      label: "datetime",
      value: { kind: "date_time", value: "2024-01-01T12:30:00Z" },
      calculated: { kind: "date_time", value: "2024-01-01T12:30:00Z" },
      expectedSource: "2024-01-01T12:30:00Z",
    },
    {
      label: "datetime with a non-UTC offset",
      value: { kind: "date_time", value: "2024-01-01T12:30:00-05:00" },
      calculated: { kind: "date_time", value: "2024-01-01T12:30:00-05:00" },
      expectedSource: "2024-01-01T12:30:00-05:00",
    },
    {
      label: "error",
      value: { kind: "error", value: "#REF!" },
      calculated: { kind: "error", value: "#REF!" },
      expectedSource: "#REF!",
    },
    {
      label: "formula",
      value: { kind: "formula", value: "=SUM(A1)" },
      calculated: { kind: "number", value: 4 },
      expectedSource: "=SUM(A1)",
    },
  ];

  it("exercises every authored value kind in the formula-bar round trip", () => {
    expect(new Set(roundTripCases.map((testCase) => testCase.value.kind))).toEqual(
      new Set(["blank", "text", "number", "boolean", "date", "date_time", "formula", "error"]),
    );
  });

  it.each(roundTripCases)(
    "round-trips an authored $label value through the formula bar unchanged",
    async ({ value, calculated, expectedSource }) => {
      const root = document.createElement("main");
      document.body.append(root);
      const adapter = new MockAdapter();
      adapter.cellValue = value;
      adapter.cellCalculated = calculated;
      const app = new ViewerApp(root, adapter);
      await app.openSource(encoder.encode("fixture"), "fixture.ms");

      const formula = root.querySelector("#formula-input") as HTMLInputElement;
      expect(formula.value).toBe(expectedSource);

      // Recommit the formula bar's own displayed text, unmodified by the user.
      formula.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
      await vi.waitFor(() => expect(adapter.edit).toHaveBeenCalledTimes(1));

      expect(adapter.edit).toHaveBeenCalledWith({
        operations: [{
          kind: "set_cell",
          sheet: "inputs",
          coordinate: { column: 1, row: 1 },
          value,
        }],
      });
      app.dispose();
      root.remove();
    },
  );

  it("keeps a cell authored as text \"42\" as text when recommitted unchanged", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    adapter.cellValue = { kind: "text", value: "42" };
    adapter.cellCalculated = { kind: "text", value: "42" };
    const app = new ViewerApp(root, adapter);
    await app.openSource(encoder.encode("fixture"), "fixture.ms");

    const formula = root.querySelector("#formula-input") as HTMLInputElement;
    // The formula bar must show the escaped form, not the bare "42" that
    // would reparse as Number 42 on the next commit.
    expect(formula.value).toBe("'42");

    formula.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    await vi.waitFor(() => expect(adapter.edit).toHaveBeenCalledTimes(1));

    expect(adapter.edit).toHaveBeenCalledWith({
      operations: [{
        kind: "set_cell",
        sheet: "inputs",
        coordinate: { column: 1, row: 1 },
        value: { kind: "text", value: "42" },
      }],
    });
    app.dispose();
    root.remove();
  });

  it("does not overwrite an incomplete post-edit refresh with a success status", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    const edit = adapter.edit;
    adapter.edit = vi.fn(async (transaction: EditTransaction) => {
      const result = await edit(transaction);
      adapter.regionCompleteness = { calculation_complete: false, rendering_complete: false };
      return result;
    });
    const app = new ViewerApp(root, adapter);
    await app.openSource(encoder.encode("fixture"), "fixture.ms");

    const formula = root.querySelector("#formula-input") as HTMLInputElement;
    formula.value = "=2+2";
    formula.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));

    await vi.waitFor(() => expect(root.querySelector("#status")?.textContent).toContain("Incomplete workbook view"));
    expect(root.querySelector("#status")?.className).toBe("status-error");
    expect(root.querySelector("#status")?.textContent).not.toContain("Committed");
    app.dispose();
    root.remove();
  });

  it("reports a committed edit when it makes the refreshed workbook view-only", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    const edit = adapter.edit;
    adapter.edit = vi.fn(async (transaction: EditTransaction) => {
      const result = await edit(transaction);
      adapter.editable = false;
      adapter.cellCalculated = { kind: "error", value: "#CIRC!" };
      return result;
    });
    const app = new ViewerApp(root, adapter);
    await app.openSource(encoder.encode("fixture"), "cycle.ms");

    const formula = root.querySelector("#formula-input") as HTMLInputElement;
    formula.value = "=A1";
    formula.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));

    await vi.waitFor(() => expect(root.querySelector("#status")?.textContent).toContain("Committed 1 focused patch"));
    expect((root.querySelector("#formula-input") as HTMLInputElement).disabled).toBe(true);
    expect(adapter.calculate).not.toHaveBeenCalled();
    app.dispose();
    root.remove();
  });

  it("switches to view-only controls for an opened workbook with formula errors", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    adapter.editable = false;
    adapter.diagnostics = [diagnostic("MS2303", "formula cycle")];
    const app = new ViewerApp(root, adapter);

    await app.openSource(encoder.encode("fixture"), "cycles.ms");

    expect((root.querySelector("#formula-input") as HTMLInputElement).disabled).toBe(true);
    expect((root.querySelector("#apply-style") as HTMLButtonElement).disabled).toBe(true);
    expect((root.querySelector("#column-width") as HTMLInputElement).disabled).toBe(true);
    expect(root.querySelector("#diagnostic-list")?.textContent).toContain("formula cycle");
    app.dispose();
    root.remove();
  });

  it("keeps a complete-flagged view-only projection non-ready after navigation", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    adapter.editable = false;
    adapter.cellCalculated = null;
    const app = new ViewerApp(root, adapter);

    await app.openSource(encoder.encode("fixture"), "view-only.ms");
    expect(root.querySelector("#status")?.textContent)
      .toBe("Opened view-only.ms view-only; resolve formula diagnostics before editing");

    (root.querySelector("#pan-down") as HTMLButtonElement).click();
    await vi.waitFor(() => expect(adapter.visibleRegion).toHaveBeenCalledTimes(2));
    await vi.waitFor(() => expect(root.querySelector("#status")?.textContent)
      .toBe("Workbook is view-only; resolve formula diagnostics before editing"));

    expect(root.querySelector("#status")?.textContent)
      .toBe("Workbook is view-only; resolve formula diagnostics before editing");
    expect(root.querySelector("#status")?.className).toBe("status-warning");
    expect(root.querySelector("#status")?.textContent).not.toContain("Ready at revision");
    expect(adapter.calculate).not.toHaveBeenCalled();
    app.dispose();
    root.remove();
  });

  it("surfaces a truncated visible-region failure without standalone calculation", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    adapter.visibleRegionError = Object.assign(new Error("unsupported formula function"), {
      diagnostics: [diagnostic("MS2401", "unsupported formula")],
      diagnostics_omitted: 7,
    });
    const app = new ViewerApp(root, adapter);

    await app.openSource(encoder.encode("fixture"), "unsupported.ms");

    expect(root.querySelector("#status")?.textContent)
      .toBe("unsupported formula function");
    expect(root.querySelector("#status")?.className).toBe("status-error");
    expect(root.querySelector("#diagnostic-count")?.textContent).toBe("1 rendered · error +7");
    expect(root.querySelector("#diagnostic-list")?.textContent).toContain("unsupported formula");
    expect(root.querySelector("#diagnostic-list")?.textContent)
      .toContain("7 additional error diagnostics were omitted by the worker resource cap.");
    expect(adapter.calculate).not.toHaveBeenCalled();
    app.dispose();
    root.remove();
  });

  it("marks a required-extension workbook as incomplete without presenting calculated rendering as complete", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    adapter.editable = false;
    adapter.diagnostics = [diagnostic("MS3101", "required extension assertions@2 is unavailable")];
    adapter.extensionState = completeExtensions({
      capabilities_complete: false,
      calculation_complete: false,
      rendering_complete: false,
      valid: false,
    });
    adapter.extensionState.extension_declarations = [{
      capability: "assertions@2",
      required: true,
      availability: "unavailable_required",
    }];
    adapter.extensionState.extension_instances = [{
      capability: "assertions@2",
      declared: true,
      name: "checks",
      outcome: "skipped_unavailable",
      scope: { kind: "workbook" },
      supported: false,
    }];
    adapter.regionCompleteness = { calculation_complete: false, rendering_complete: false };
    const app = new ViewerApp(root, adapter);

    await app.openSource(encoder.encode("fixture"), "required.ms");

    expect(root.querySelector("#grid")?.hasAttribute("hidden")).toBe(false);
    expect(root.querySelector("#status")?.textContent).toBe(
      "Incomplete workbook view: required extension support is unavailable (assertions@2); "
      + "the viewer cannot provide calculated values or complete rendering.",
    );
    expect(root.querySelector("#status")?.className).toBe("status-error");
    expect(root.querySelector("#diagnostic-list")?.textContent).toContain("required extension assertions@2");
    expect((root.querySelector("#formula-input") as HTMLInputElement).disabled).toBe(true);
    expect((root.querySelector("#apply-style") as HTMLButtonElement).disabled).toBe(true);
    app.dispose();
    root.remove();
  });

  it("keeps optional and undeclared extension warnings usable", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    adapter.diagnostics = [
      { ...diagnostic("MS3102", "optional assertions@2 unavailable"), severity: "warning" },
      { ...diagnostic("MS3103", "undeclared vendor instance skipped", 2), severity: "warning" },
    ];
    adapter.extensionState.extension_declarations = [{
      capability: "assertions@2",
      required: false,
      availability: "unavailable_optional",
    }];
    adapter.extensionState.extension_instances = [{
      capability: "vendor_data@1",
      declared: false,
      name: "opaque-secret",
      outcome: "skipped_undeclared",
      scope: { kind: "workbook" },
      supported: false,
    }];
    const app = new ViewerApp(root, adapter);

    await app.openSource(encoder.encode("fixture"), "warnings.ms");

    expect(root.querySelector("#status")?.textContent).toBe(
      "Opened warnings.ms with extension warnings (optional capability unavailable; undeclared instance skipped); "
      + "calculation and rendering remain complete",
    );
    expect(root.querySelector("#status")?.textContent).not.toContain("opaque-secret");
    expect(root.querySelector("#status")?.className).toBe("status-warning");
    expect(root.querySelector("#diagnostic-list")?.textContent).toContain("optional assertions@2 unavailable");
    expect(root.querySelector("#diagnostic-list")?.textContent).toContain("undeclared vendor instance skipped");
    expect((root.querySelector("#formula-input") as HTMLInputElement).disabled).toBe(false);
    expect((root.querySelector("#apply-style") as HTMLButtonElement).disabled).toBe(false);
    app.dispose();
    root.remove();
  });

  it("keeps failed extension assertions editable for repair", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    adapter.diagnostics = [diagnostic("MS3201", "assertion failed")];
    adapter.extensionState = completeExtensions({ valid: false });
    adapter.extensionState.extension_declarations = [{
      capability: "assertions@1",
      required: true,
      availability: "available",
    }];
    adapter.extensionState.extension_instances = [{
      capability: "assertions@1",
      declared: true,
      name: "checks",
      outcome: "processed",
      scope: { kind: "workbook" },
      supported: true,
    }];
    const app = new ViewerApp(root, adapter);

    await app.openSource(encoder.encode("fixture"), "assertions.ms");

    expect(root.querySelector("#status")?.textContent).toBe(
      "Opened assertions.ms with extension validation failures; the workbook remains editable for repair",
    );
    expect(root.querySelector("#diagnostic-list")?.textContent).toContain("assertion failed");
    const formula = root.querySelector("#formula-input") as HTMLInputElement;
    expect(formula.disabled).toBe(false);
    expect((root.querySelector("#apply-style") as HTMLButtonElement).disabled).toBe(false);
    formula.value = "=2+2";
    formula.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    await vi.waitFor(() => expect(adapter.edit).toHaveBeenCalledTimes(1));
    app.dispose();
    root.remove();
  });

  it("serializes a deferred local save against semantic edits", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    const base = encoder.encode("fixture");
    let releaseWritable: (() => void) | undefined;
    const write = vi.fn(async (_source: Uint8Array) => undefined);
    const writable = { write, close: vi.fn(async () => undefined), abort: vi.fn(async () => undefined) };
    const createWritable = vi.fn(() => new Promise<typeof writable>((resolve) => {
      releaseWritable = () => resolve(writable);
    }));
    const session = new LocalFileSession({
      getFile: vi.fn(async () => ({ arrayBuffer: async () => base.buffer })),
      createWritable,
    }, base);
    const app = new ViewerApp(root, adapter);
    await app.openSource(base, "fixture.ms", session);
    adapter.source = encoder.encode("changed");

    (root.querySelector("#save-file") as HTMLButtonElement).click();
    await vi.waitFor(() => expect(createWritable).toHaveBeenCalledTimes(1));
    expect((root.querySelector("#formula-input") as HTMLInputElement).disabled).toBe(true);
    expect((root.querySelector("#save-file") as HTMLButtonElement).disabled).toBe(true);
    releaseWritable?.();
    await vi.waitFor(() => expect(write).toHaveBeenCalledWith(adapter.source));
    await vi.waitFor(() => expect((root.querySelector("#formula-input") as HTMLInputElement).disabled).toBe(false));
    app.dispose();
    root.remove();
  });

  it("shows invalid external bytes and structured diagnostics without writing", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    const base = encoder.encode("fixture");
    const external = Uint8Array.of(0xff, 0x20, 0x62, 0x61, 0x64);
    adapter.replaceSource = vi.fn(async () => {
      throw Object.assign(new Error("cannot parse external source"), {
        diagnostics: [diagnostic("MS1001", "invalid directive")],
        diagnostics_omitted: 3,
      });
    });
    const createWritable = vi.fn();
    const session = new LocalFileSession({
      getFile: vi.fn(async () => ({ arrayBuffer: async () => external.buffer })),
      createWritable,
    }, base);
    const app = new ViewerApp(root, adapter);
    await app.openSource(base, "fixture.ms", session);
    (root.querySelector("#save-file") as HTMLButtonElement).click();
    await vi.waitFor(() => expect(root.querySelector("#status")?.textContent).toContain("could not be parsed"));
    expect((root.querySelector("#source-view") as HTMLTextAreaElement).value).toBe("ff 20 62 61 64");
    expect((root.querySelector("#source-view") as HTMLTextAreaElement).dataset.encoding).toBe("hex");
    expect(root.querySelector("#source-title")?.textContent).toContain("invalid UTF-8");
    expect(root.querySelector("#diagnostic-list")?.textContent).toContain("invalid directive");
    expect(root.querySelector("#diagnostic-count")?.textContent).toBe("1 rendered · error +3");
    expect(root.querySelector("#diagnostic-list")?.textContent)
      .toContain("3 additional error diagnostics were omitted by the worker resource cap.");
    expect(createWritable).not.toHaveBeenCalled();
    app.dispose();
    root.remove();
  });

  it("requires and emits an ISO code for a Currency style", async () => {
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    const app = new ViewerApp(root, adapter);
    await app.openSource(encoder.encode("fixture"), "fixture.ms");
    (root.querySelector("#style-id") as HTMLInputElement).value = "money2";
    (root.querySelector("#style-number") as HTMLSelectElement).value = "Currency";
    (root.querySelector("#style-currency") as HTMLInputElement).value = "";
    (root.querySelector("#define-style") as HTMLButtonElement).click();
    expect(root.querySelector("#status")?.textContent).toContain("three-letter ISO code");
    expect(adapter.edit).not.toHaveBeenCalled();

    (root.querySelector("#style-currency") as HTMLInputElement).value = "usd";
    (root.querySelector("#define-style") as HTMLButtonElement).click();
    await vi.waitFor(() => expect(adapter.edit).toHaveBeenCalled());
    expect(adapter.edit).toHaveBeenCalledWith(expect.objectContaining({
      operations: [expect.objectContaining({
        kind: "define_style",
        style: "money2",
        properties: expect.objectContaining({ number: "Currency", currency: "USD" }),
      })],
    }));
    app.dispose();
    root.remove();
  });
});

describe("viewer workbench chrome", () => {
  async function openFixture(store = new MemoryRecentStore()) {
    localStorage.clear();
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    const app = new ViewerApp(root, adapter, store);
    await app.openSource(encoder.encode("fixture"), "fixture.ms");
    const cleanup = () => {
      app.dispose();
      root.remove();
      localStorage.clear();
      delete document.documentElement.dataset.theme;
    };
    return { root, adapter, app, store, cleanup };
  }

  it("records opened workbooks in the library and reopens the saved copy", async () => {
    const { root, adapter, store, cleanup } = await openFixture();
    await vi.waitFor(() => expect(root.querySelectorAll(".library-open")).toHaveLength(1));
    const entry = root.querySelector(".library-item")!;
    expect(entry.getAttribute("aria-current")).toBe("true");
    expect(entry.textContent).toContain("fixture.ms");
    expect(entry.textContent).toContain("2 sheets");
    expect(entry.textContent).toContain("Saved copy");
    const [recorded] = await store.list();
    expect(new TextDecoder().decode(recorded!.source)).toBe("fixture");

    adapter.lastAcceptedSource = undefined;
    root.querySelector<HTMLButtonElement>(".library-open")!.click();
    await vi.waitFor(() => expect(adapter.lastAcceptedSource).toBeDefined());
    expect(new TextDecoder().decode(adapter.lastAcceptedSource)).toBe("fixture");
    expect(await store.list()).toHaveLength(1);
    cleanup();
  });

  it("filters and removes library entries without touching the open workbook", async () => {
    const store = new MemoryRecentStore();
    await store.put({ id: "old", name: "archive.csv", openedAt: 1, size: 3, sheetCount: 1, source: encoder.encode("a,b") });
    const { root, cleanup } = await openFixture(store);
    await vi.waitFor(() => expect(root.querySelectorAll(".library-open")).toHaveLength(2));
    const filter = root.querySelector<HTMLInputElement>("#library-filter")!;
    filter.value = "arch";
    filter.dispatchEvent(new Event("input"));
    expect([...root.querySelectorAll(".library-name")].map((name) => name.textContent)).toEqual(["archive.csv"]);
    root.querySelector<HTMLButtonElement>(".library-remove")!.click();
    await vi.waitFor(() => expect(root.querySelector("#status")?.textContent).toBe("Removed archive.csv from recent workbooks"));
    expect((await store.list()).map((entry) => entry.name)).toEqual(["fixture.ms"]);
    expect(root.querySelector("#file-name")?.textContent).toBe("fixture.ms");
    cleanup();
  });

  it("switches layouts, hides the toolbar and side panel, and persists the choices", async () => {
    const { root, cleanup } = await openFixture();
    const shell = root.querySelector("#app-shell")!;
    expect(shell.classList.contains("layout-split")).toBe(true);
    root.querySelector<HTMLButtonElement>("[data-layout='grid']")!.click();
    expect(shell.classList.contains("layout-grid")).toBe(true);
    expect(root.querySelector("#inspector")?.getAttribute("aria-hidden")).toBe("true");

    window.dispatchEvent(new KeyboardEvent("keydown", { key: "j", ctrlKey: true }));
    expect(shell.classList.contains("layout-split")).toBe(true);
    root.querySelector<HTMLButtonElement>("[data-layout='source']")!.click();
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "j", ctrlKey: true }));
    expect(shell.classList.contains("layout-split")).toBe(true);

    root.querySelector<HTMLButtonElement>("#toggle-toolbar")!.click();
    expect(shell.classList.contains("toolbar-hidden")).toBe(true);
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "F1", ctrlKey: true }));
    expect(shell.classList.contains("toolbar-hidden")).toBe(false);

    window.dispatchEvent(new KeyboardEvent("keydown", { key: "b", ctrlKey: true }));
    expect(shell.classList.contains("side-collapsed")).toBe(true);
    root.querySelector<HTMLButtonElement>("[data-panel='outline']")!.click();
    expect(shell.classList.contains("side-collapsed")).toBe(false);
    expect(root.querySelector<HTMLElement>("[data-side-view='outline']")!.hidden).toBe(false);
    expect(root.querySelector("#name-list")?.textContent).toContain("first_input");

    root.querySelector<HTMLButtonElement>("[data-layout='grid']")!.click();
    const saved = JSON.parse(localStorage.getItem("marksheet.viewer.preferences") ?? "{}");
    expect(saved).toMatchObject({ layout: "grid", toolbar: true, sideOpen: true, sidePanel: "outline" });
    cleanup();
  });

  it("applies and remembers the selected theme, defaulting to light", async () => {
    const { root, cleanup } = await openFixture();
    expect(document.documentElement.dataset.theme).toBe("light");
    const select = root.querySelector<HTMLSelectElement>("#theme-select")!;
    select.value = "nord";
    select.dispatchEvent(new Event("change"));
    expect(document.documentElement.dataset.theme).toBe("nord");
    expect(JSON.parse(localStorage.getItem("marksheet.viewer.preferences") ?? "{}").theme).toBe("nord");
    cleanup();
  });

  it("enters and leaves full view", async () => {
    const { root, cleanup } = await openFixture();
    const shell = root.querySelector("#app-shell")!;
    window.dispatchEvent(new KeyboardEvent("keydown", { key: ".", ctrlKey: true }));
    expect(shell.classList.contains("full-view")).toBe(true);
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    expect(shell.classList.contains("full-view")).toBe(false);
    root.querySelector<HTMLButtonElement>("#toggle-full-view")!.click();
    root.querySelector<HTMLButtonElement>("#exit-full-view")!.click();
    expect(shell.classList.contains("full-view")).toBe(false);
    cleanup();
  });

  it("extends a range selection, summarizes it, and uses it as the edit target", async () => {
    const { root, adapter, cleanup } = await openFixture();
    root.querySelector<HTMLElement>("[data-coordinate='1:1']")!.click();
    root.querySelector<HTMLElement>("[data-coordinate='2:3']")!.dispatchEvent(new MouseEvent("click", { bubbles: true, shiftKey: true }));
    expect((root.querySelector("#name-box") as HTMLInputElement).value).toBe("A1:B3");
    expect(root.querySelectorAll(".cell-in-range")).toHaveLength(6);
    expect(root.querySelector("#selection-summary")?.textContent).toBe("Average 2   Count 1   Sum 2");
    expect(root.querySelector(".column-header[data-column='2']")?.classList.contains("header-active")).toBe(true);
    expect(root.querySelector("#crumb-cell")?.textContent).toBe("A1:B3");

    (root.querySelector("#style-id") as HTMLInputElement).value = "headline";
    root.querySelector<HTMLButtonElement>("#apply-style")!.click();
    await vi.waitFor(() => expect(adapter.edit).toHaveBeenCalled());
    expect(JSON.stringify(adapter.edit.mock.calls.at(-1)?.[0])).toContain("\"end\":{\"column\":2,\"row\":3}");

    root.querySelector<HTMLElement>("[data-coordinate='1:2']")!.click();
    expect((root.querySelector("#name-box") as HTMLInputElement).value).toBe("A2");
    expect(root.querySelector("#selection-summary")?.hasAttribute("hidden")).toBe(true);
    cleanup();
  });

  it("navigates to sheet-qualified coordinates from the name box", async () => {
    const { root, adapter, cleanup } = await openFixture();
    const nameBox = root.querySelector("#name-box") as HTMLInputElement;
    nameBox.value = "Summary!B4";
    nameBox.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter" }));
    await vi.waitFor(() => expect(adapter.visibleRegion.mock.calls.at(-1)?.[0]).toBe("summary"));
    await vi.waitFor(() => expect(nameBox.value).toBe("B4"));
    expect(root.querySelector(".sheet-tab[aria-selected='true']")?.textContent).toBe("Summary");
    expect(root.querySelector("#crumb-sheet")?.textContent).toBe("Summary");

    nameBox.value = "nowhere!A1";
    nameBox.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter" }));
    expect(root.querySelector("#status")?.textContent).toBe("Invalid sheet-qualified coordinate or range: nowhere!A1");
    cleanup();
  });

  it("badges diagnostics on the problems rail button", async () => {
    localStorage.clear();
    const root = document.createElement("main");
    document.body.append(root);
    const adapter = new MockAdapter();
    adapter.diagnostics = [diagnostic("E1", "formula cycle")];
    const app = new ViewerApp(root, adapter);
    await app.openSource(encoder.encode("fixture"), "fixture.ms");
    const badge = root.querySelector<HTMLElement>("#problem-badge")!;
    expect(badge.hidden).toBe(false);
    expect(badge.textContent).toBe("1");
    expect(badge.dataset.severity).toBe("error");
    app.dispose();
    root.remove();
    localStorage.clear();
  });
});
