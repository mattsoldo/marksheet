import { formatCoordinate, parseRange } from "./a1";
import {
  MemoryRecentStore,
  describeOpenedAt,
  formatByteSize,
  groupRecents,
  recordRecent,
  type PersistedFileHandle,
  type RecentEntry,
  type RecentStore,
} from "./library";
import {
  THEMES,
  loadPreferences,
  savePreferences,
  type Layout,
  type SidePanel,
  type Theme,
  type ViewerPreferences,
} from "./preferences";
import { ExternalFileChangeError, LocalFileSession, downloadSource } from "./local-file";
import type {
  A1Range,
  ByteSpan,
  Coordinate,
  Diagnostic,
  NameTarget,
  PresentedCell,
  ResolvedStyle,
  VisibleRegion,
  WorkbookSnapshot,
} from "./protocol";
import {
  applyResolvedStyle,
  buildViewportStyleMap,
  contrastingTextColor,
  columnTrackCss,
  formatPresentedCell,
  presentedValueKind,
  rowHeightCss,
} from "./presentation";
import {
  applyStyleTransaction,
  authoredCellText,
  defineStyleTransaction,
  setCellTransaction,
  setColumnWidthTransaction,
  setNameTargetTransaction,
  setRowHeightTransaction,
} from "./transactions";
import { computeViewport, viewportCellCount } from "./viewport";
import { formatSourceBytes, sourceSelectionOffsets } from "./source-view";
import type { WorkbenchAdapter } from "./worker-adapter";
import { StaleResponseGate, responsePayload } from "./worker-adapter";

interface FilePickerWindow extends Window {
  showOpenFilePicker?: (options?: unknown) => Promise<Array<{
    name: string;
    getFile(): Promise<File>;
    createWritable(): Promise<{
      write(data: Uint8Array): Promise<void>;
      close(): Promise<void>;
      abort(): Promise<void>;
    }>;
  }>>;
}

type DiagnosticScope = "document" | "viewport" | "error";
type DiagnosticOmissions = Partial<Record<DiagnosticScope, number>>;

export class ViewerApp {
  static readonly MAX_RENDERED_DIAGNOSTICS = 100;
  readonly #regionGate = new StaleResponseGate();
  #snapshot?: WorkbookSnapshot;
  #region?: VisibleRegion;
  #activeSheet: string | undefined;
  #selected: Coordinate = { column: 1, row: 1 };
  #fileName = "workbook.ms";
  #fileSession: LocalFileSession | undefined;
  #source: Uint8Array<ArrayBufferLike> = new Uint8Array();
  #disposed = false;
  #mutationBusy = false;
  /** The far corner of a range selection; `#selected` stays the active cell. */
  #selectionEnd: Coordinate | undefined;
  #dragSelecting = false;
  #pointerHandled = false;
  #preferences: ViewerPreferences = loadPreferences();
  #recents: RecentEntry[] = [];
  #recentId: string | undefined;
  readonly #events = new AbortController();

  constructor(
    private readonly root: HTMLElement,
    private readonly adapter: WorkbenchAdapter,
    private readonly recentStore: RecentStore = new MemoryRecentStore(),
  ) {
    this.renderShell();
    this.bindEvents();
    this.bindWorkbenchChrome();
    this.applyPreferences();
    void this.loadRecents();
  }

  dispose(): void {
    this.#disposed = true;
    this.#events.abort();
    this.#regionGate.invalidate();
    this.adapter.dispose();
  }

  async openSource(source: Uint8Array, fileName = "workbook.ms", session?: LocalFileSession): Promise<void> {
    if (!this.beginMutation("Another open, save, or edit is already in progress")) {
      throw new Error("another open, save, or edit is already in progress");
    }
    this.setBusy(true, `Opening ${fileName}…`);
    this.#regionGate.invalidate();
    try {
      const envelope = await this.adapter.open(source);
      if (envelope.response.kind !== "opened" && envelope.response.kind !== "replaced") {
        throw new Error(`expected worker response opened or replaced, received ${envelope.response.kind}`);
      }
      const opened = envelope.response;
      this.#snapshot = opened.snapshot;
      this.#source = source.slice();
      this.#fileName = fileName;
      this.#fileSession = session;
      this.#activeSheet = opened.snapshot.sheets[0]?.id;
      this.#selected = { column: 1, row: 1 };
      this.#selectionEnd = undefined;
      this.#recentId = undefined;
      this.updateWorkbookChrome();
      void this.rememberRecent(source, session?.handle as PersistedFileHandle | undefined);
      const refreshed = await this.refreshVisibleRegion();
      if (refreshed) {
        const snapshot = this.#snapshot ?? opened.snapshot;
        const extensionNotice = extensionOpenNotice(snapshot);
        if (!snapshot.editable) {
          this.setStatus(
            `Opened ${fileName} view-only; resolve formula diagnostics before editing`,
            "warning",
          );
        } else if (extensionNotice) {
          this.setStatus(`Opened ${fileName} ${extensionNotice}`, "warning");
        } else {
          this.setStatus(`Opened ${fileName} at revision ${snapshot.revision}`, "ok");
        }
      }
    } catch (error) {
      this.setError(error);
      throw error;
    } finally {
      this.setBusy(false);
      this.endMutation();
    }
  }

  private renderShell(): void {
    this.root.innerHTML = `
      <div class="app-shell" id="app-shell">
        <nav class="rail" aria-label="Panels">
          <span class="rail-logo" aria-hidden="true">M</span>
          <button class="rail-button" type="button" data-panel="library" title="Library (Ctrl+B)" aria-label="Library">
            <svg class="icon" viewBox="0 0 16 16" aria-hidden="true"><path d="M2 4.5h4l1.3 1.3H14v6.7H2z"/></svg>
          </button>
          <button class="rail-button" type="button" data-panel="outline" title="Names and styles" aria-label="Names and styles">
            <svg class="icon" viewBox="0 0 16 16" aria-hidden="true"><path d="M2.5 4.5h11M2.5 8h7M2.5 11.5h9"/></svg>
          </button>
          <button class="rail-button" type="button" data-panel="problems" title="Problems" aria-label="Problems">
            <svg class="icon" viewBox="0 0 16 16" aria-hidden="true"><circle cx="8" cy="8" r="5.5"/><path d="M8 5.2v3.3M8 10.9v.1"/></svg><span class="rail-badge" id="problem-badge" hidden></span>
          </button>
          <span class="rail-spacer"></span>
          <button class="rail-button" type="button" id="open-palette" title="Command palette (Ctrl+K)" aria-label="Command palette">
            <svg class="icon" viewBox="0 0 16 16" aria-hidden="true"><path d="M5.5 2.5a2 2 0 1 0 0 4h5a2 2 0 1 0 0-4v11a2 2 0 1 0 0-4h-5a2 2 0 1 0 0 4z"/></svg>
          </button>
        </nav>

        <aside class="side-panel" id="side-panel" aria-labelledby="side-title">
          <div class="side-head">
            <span class="side-title" id="side-title">Library</span>
            <button class="icon-button" type="button" id="collapse-side" title="Hide panel (Ctrl+B)" aria-label="Hide panel"><svg class="icon" viewBox="0 0 16 16" aria-hidden="true"><path d="m10 4-4 4 4 4"/></svg></button>
          </div>
          <section class="side-view library-view" data-side-view="library">
            <input class="sr-only" id="file-input" type="file" accept=".ms,.csv,.md,text/plain,text/markdown" />
            <button class="open-file" id="open-file" type="button"><svg class="icon" viewBox="0 0 16 16" aria-hidden="true"><path d="M8 3v10M3 8h10"/></svg> Open file…</button>
            <label class="side-filter"><svg class="icon" viewBox="0 0 16 16" aria-hidden="true"><circle cx="7" cy="7" r="4.3"/><path d="m10.3 10.3 3.2 3.2"/></svg><span class="sr-only">Filter recent workbooks</span><input id="library-filter" type="search" placeholder="Filter recent" autocomplete="off" /></label>
            <div class="library-list" id="library-list" role="list" aria-label="Recent workbooks"></div>
            <p class="side-foot">Recent workbooks stay in this browser. Linked files reopen in place; others reopen from the copy saved here.</p>
          </section>
          <section class="side-view" data-side-view="outline" hidden>
            <div class="side-heading">Declared names</div>
            <div class="outline-list" id="name-list"></div>
            <div class="side-heading">Styles in view</div>
            <div class="outline-list" id="style-list"></div>
          </section>
          <section class="side-view diagnostics" data-side-view="problems" hidden aria-live="polite">
            <div class="diagnostics-header"><span class="side-heading">Diagnostics</span><span class="count-pill" id="diagnostic-count">0</span></div>
            <div id="diagnostic-list"><span class="muted-note">No diagnostics.</span></div>
          </section>
        </aside>

        <main class="editor">
          <header class="topbar">
            <nav class="crumbs" aria-label="Location">
              <span class="file-name" id="file-name">No workbook open</span>
              <span class="crumb-sep" aria-hidden="true">›</span><span class="crumb" id="crumb-sheet"></span>
              <span class="crumb-sep" aria-hidden="true">›</span><span class="crumb crumb-cell" id="crumb-cell"></span>
            </nav>
            <span class="topbar-spacer"></span>
            <button class="ghost-button" id="cancel-work" type="button" disabled>Cancel work</button>
            <button class="palette-hint" id="palette-hint" type="button">Commands <kbd>Ctrl K</kbd></button>
            <div class="segmented" role="group" aria-label="Layout">
              <button type="button" data-layout="grid" title="Grid only">Grid</button>
              <button type="button" data-layout="split" title="Grid and source (Ctrl+J)">Split</button>
              <button type="button" data-layout="source" title="Source only">Source</button>
            </div>
            <button class="icon-button" id="toggle-toolbar" type="button" title="Show or hide toolbar (Ctrl+F1)" aria-label="Toolbar"><svg class="icon" viewBox="0 0 16 16" aria-hidden="true"><path d="m4 10 4-4 4 4"/></svg></button>
            <button class="icon-button" id="toggle-full-view" type="button" title="Full view (Ctrl+.)" aria-label="Full view"><svg class="icon" viewBox="0 0 16 16" aria-hidden="true"><path d="M2.5 6V2.5H6M13.5 6V2.5H10M2.5 10v3.5H6M13.5 10v3.5H10"/></svg></button>
            <button class="primary" id="save-file" type="button" disabled>Save</button>
          </header>

          <div class="toolbar-wrap" id="toolbar-wrap">
            <div class="toolbar" id="toolbar" role="toolbar" aria-label="Editing controls">
              <div class="tool-group" aria-label="Move viewport">
                <button class="tool-button" id="pan-left" type="button" title="Move viewport left" aria-label="Move viewport left"><svg class="icon" viewBox="0 0 16 16" aria-hidden="true"><path d="M13 8H3M7 4 3 8l4 4"/></svg></button>
                <button class="tool-button" id="pan-up" type="button" title="Move viewport up" aria-label="Move viewport up"><svg class="icon" viewBox="0 0 16 16" aria-hidden="true"><path d="M8 13V3M4 7l4-4 4 4"/></svg></button>
                <button class="tool-button" id="pan-down" type="button" title="Move viewport down" aria-label="Move viewport down"><svg class="icon" viewBox="0 0 16 16" aria-hidden="true"><path d="M8 3v10M4 9l4 4 4-4"/></svg></button>
                <button class="tool-button" id="pan-right" type="button" title="Move viewport right" aria-label="Move viewport right"><svg class="icon" viewBox="0 0 16 16" aria-hidden="true"><path d="M3 8h10M9 4l4 4-4 4"/></svg></button>
              </div>
              <div class="tool-group" aria-label="Style">
                <label class="tool-field"><span class="tool-label">Style</span><input id="style-id" size="9" placeholder="money" list="style-options" autocomplete="off" /></label>
                <datalist id="style-options"></datalist>
                <button class="tool-button text" id="apply-style" type="button" title="Apply the named style to the selection">Apply</button>
              </div>
              <div class="tool-group" aria-label="Define style">
                <label class="tool-toggle" title="Bold"><input id="style-bold" type="checkbox" /><span aria-hidden="true">B</span><span class="sr-only">Bold</span></label>
                <label class="tool-color" title="Fill"><span class="sr-only">Fill</span><input id="style-fill" type="color" value="#e8eef7" /></label>
                <label class="tool-field"><span class="sr-only">Number</span><select id="style-number" aria-label="Number format"><option value="">Number…</option><option>General</option><option>Integer</option><option>Decimal</option><option>Percent</option><option>Currency</option><option>Date</option><option>DateTime</option></select></label>
                <label class="tool-field"><span class="sr-only">Currency</span><input id="style-currency" size="4" maxlength="3" value="USD" aria-label="ISO currency code" /></label>
                <button class="tool-button text" id="define-style" type="button" title="Define the named style from these settings">Define</button>
              </div>
              <div class="tool-group" aria-label="Name">
                <label class="tool-field"><span class="tool-label">#</span><input id="name-id" size="9" placeholder="tax_rate" aria-label="Declared name" autocomplete="off" /></label>
                <button class="tool-button text" id="set-name" type="button" title="Point the name at the selection">Set target</button>
              </div>
              <div class="tool-group" aria-label="Geometry">
                <label class="tool-field"><span class="tool-label">Width</span><input id="column-width" type="number" min="1" step="0.5" size="5" /><span class="tool-unit">ch</span></label>
                <label class="tool-field"><span class="tool-label">Height</span><input id="row-height" type="number" min="1" step="0.5" size="5" /><span class="tool-unit">pt</span></label>
              </div>
            </div>
          </div>

          <div class="formula-strip">
            <label class="sr-only" for="name-box">Name box</label>
            <input class="cell-address" id="name-box" value="A1" aria-label="Coordinate, range, or declared name" autocomplete="off" spellcheck="false" />
            <span class="fx" aria-hidden="true">fx</span>
            <label class="sr-only" for="formula-input">Formula or cell value</label>
            <input id="formula-input" placeholder="Select an authored cell to edit" disabled autocomplete="off" spellcheck="false" />
            <span class="cell-kind" id="cell-kind" hidden></span>
          </div>

          <section class="workspace" id="workspace" aria-label="Workbook">
            <div class="grid-shell" id="grid-shell">
              <div class="empty-state" id="grid-empty">
                <div class="empty-card">
                  <div class="empty-mark" aria-hidden="true">M</div>
                  <h1>Open a workbook</h1>
                  <p>Marksheet <code>.ms</code>, CSV, or Markdown-table files. Everything stays on this device.</p>
                  <button class="primary" id="empty-open" type="button">Open file…</button>
                  <p class="muted-note">or drop a file anywhere in this window</p>
                </div>
              </div>
              <div class="grid" id="grid" role="grid" aria-label="Workbook cells" aria-multiselectable="true" hidden></div>
            </div>
            <div class="pane-divider" id="source-divider" role="separator" aria-orientation="vertical" aria-label="Resize source pane" aria-controls="inspector" tabindex="0" title="Drag to resize · double-click to reset"></div>
            <section class="source-pane" id="inspector" aria-label="Source">
              <div class="source-head"><span class="source-title" id="source-title">Exact source bytes</span><span class="source-meta" id="source-meta"></span></div>
              <div class="source-code">
                <div class="source-gutter" id="source-gutter" aria-hidden="true"></div>
                <div class="source-scroll">
                  <div class="source-line-highlight" id="source-highlight" hidden></div>
                  <textarea id="source-view" readonly wrap="off" spellcheck="false" aria-label="Exact workbook source"></textarea>
                </div>
              </div>
            </section>
          </section>

          <div class="sheet-bar">
            <nav class="sheet-tabs" id="sheet-tabs" role="tablist" aria-label="Sheets"></nav>
            <span class="topbar-spacer"></span>
            <button class="ghost-button exit-full-view" id="exit-full-view" type="button">Exit full view <kbd>Esc</kbd></button>
          </div>
        </main>

        <footer class="statusbar" aria-live="polite">
          <span id="status" class="status-ok">Ready</span>
          <span class="status-spacer"></span>
          <span class="selection-summary" id="selection-summary" hidden></span>
          <span id="viewport-status">No viewport</span>
          <label class="theme-picker"><span>Theme</span><select id="theme-select" aria-label="Theme"><option value="light">Light</option><option value="dark">Dark</option><option value="solar">Solar</option><option value="nord">Nord</option></select></label>
        </footer>

        <dialog class="palette" id="command-palette" aria-label="Command palette">
          <input id="palette-input" placeholder="Type a command, a cell such as B4, a declared name, or a recent file…" autocomplete="off" spellcheck="false" />
          <div class="palette-list" id="palette-list" role="listbox" aria-label="Commands"></div>
        </dialog>
        <div class="drop-overlay" id="drop-overlay" hidden><div>Drop to open</div></div>
      </div>`;
  }

  private bindEvents(): void {
    this.byId("open-file").addEventListener("click", () => void this.pickFile());
    this.byId("empty-open").addEventListener("click", () => void this.pickFile());
    this.byId<HTMLInputElement>("file-input").addEventListener("change", (event) => {
      const file = (event.currentTarget as HTMLInputElement).files?.[0];
      if (file) void this.openBrowserFile(file);
    });
    this.byId("save-file").addEventListener("click", () => void this.save());
    this.byId("cancel-work").addEventListener("click", () => void this.cancelWork());
    this.byId("pan-up").addEventListener("click", () => void this.pan(0, -20));
    this.byId("pan-down").addEventListener("click", () => void this.pan(0, 20));
    this.byId("pan-left").addEventListener("click", () => void this.pan(-8, 0));
    this.byId("pan-right").addEventListener("click", () => void this.pan(8, 0));
    this.byId("name-box").addEventListener("keydown", (event) => {
      if (event.key === "Enter") void this.navigate((event.currentTarget as HTMLInputElement).value);
    });
    this.byId("formula-input").addEventListener("keydown", (event) => {
      if (event.key === "Enter") void this.commitCell((event.currentTarget as HTMLInputElement).value);
    });
    this.byId("apply-style").addEventListener("click", () => {
      const style = this.byId<HTMLInputElement>("style-id").value.trim();
      if (style) void this.commitTransaction(applyStyleTransaction(this.requireSheet(), this.selectionRange(), style));
    });
    this.byId("define-style").addEventListener("click", () => {
      const style = this.byId<HTMLInputElement>("style-id").value.trim();
      const numberValue = this.byId<HTMLSelectElement>("style-number").value;
      const allowedNumbers = ["General", "Integer", "Decimal", "Percent", "Currency", "Date", "DateTime"] as const;
      const number = allowedNumbers.find((value) => value === numberValue);
      const currency = this.byId<HTMLInputElement>("style-currency").value.trim().toUpperCase();
      if (number === "Currency" && !/^[A-Z]{3}$/.test(currency)) {
        this.setStatus("Currency styles require a three-letter ISO code", "error");
        return;
      }
      if (style) {
        void this.commitTransaction(defineStyleTransaction(style, {
          bold: this.byId<HTMLInputElement>("style-bold").checked,
          fill: this.byId<HTMLInputElement>("style-fill").value,
          ...(number ? { number } : {}),
          ...(number === "Currency" ? { currency } : {}),
        }));
      }
    });
    this.byId("set-name").addEventListener("click", () => {
      const name = this.byId<HTMLInputElement>("name-id").value.trim();
      if (name) {
        void this.commitTransaction(setNameTargetTransaction(
          name,
          this.requireSheet(),
          this.selectionRange(),
          this.declaredNameTarget(name),
        ));
      }
    });
    this.byId("column-width").addEventListener("change", (event) => {
      const width = Number((event.currentTarget as HTMLInputElement).value);
      if (Number.isFinite(width)) {
        void this.commitTransaction(setColumnWidthTransaction(this.requireSheet(), this.#selected.column, width));
      }
    });
    this.byId("row-height").addEventListener("change", (event) => {
      const height = Number((event.currentTarget as HTMLInputElement).value);
      if (Number.isFinite(height)) {
        void this.commitTransaction(setRowHeightTransaction(this.requireSheet(), this.#selected.row, height));
      }
    });
  }

  private async pickFile(): Promise<void> {
    try {
      const picker = (window as FilePickerWindow).showOpenFilePicker;
      if (!picker) {
        this.byId<HTMLInputElement>("file-input").click();
        return;
      }
      const handles = await picker({
        multiple: false,
        types: [{
          description: "Marksheet workbook",
          accept: {
            "text/plain": [".ms", ".csv"],
            "text/markdown": [".md"],
          },
        }],
      });
      const handle = handles[0];
      if (!handle) return;
      const file = await handle.getFile();
      const bytes = new Uint8Array(await file.arrayBuffer());
      await this.openSource(bytes, handle.name, new LocalFileSession(handle, bytes));
    } catch (error) {
      if ((error as DOMException).name !== "AbortError") this.setError(error);
    }
  }

  private async openBrowserFile(file: File): Promise<void> {
    try {
      await this.openSource(new Uint8Array(await file.arrayBuffer()), file.name);
    } catch {
      // `openSource` already presents the structured worker error.
    }
  }

  private async save(): Promise<void> {
    if (!this.beginMutation("Saving is already in progress")) return;
    this.setBusy(true, "Checking local file…");
    try {
      if (this.#fileSession) {
        const result = await this.#fileSession.save(this.adapter);
        this.#source = this.#fileSession.baseSource;
        this.updateSourceView();
        this.setStatus(result === "saved" ? "Saved focused source patches" : "No changes to save", "ok");
        void this.rememberRecent(this.#source, this.#fileSession.handle as PersistedFileHandle);
      } else {
        const payload = responsePayload(await this.adapter.sourceBytes(), "source_bytes");
        const source = Uint8Array.from(payload.source);
        downloadSource(source, this.#fileName);
        this.#source = source;
        this.setStatus(`Downloaded ${this.#fileName}`, "ok");
        void this.rememberRecent(source);
      }
    } catch (error) {
      if (error instanceof ExternalFileChangeError) {
        this.#source = error.externalSource.slice();
        this.updateSourceView();
        if (error.workerReplaced) await this.afterSourceReplacement();
        else this.renderDiagnostics(errorDiagnostics(error.reparseError), {
          error: diagnosticsOmitted(error.reparseError),
        });
      }
      this.setError(error);
    } finally {
      this.setBusy(false);
      this.endMutation();
    }
  }

  private async afterSourceReplacement(): Promise<void> {
    const snapshot = responsePayload(await this.adapter.snapshot(), "snapshot").snapshot;
    this.#snapshot = snapshot;
    this.#activeSheet = snapshot.sheets.some((sheet) => sheet.id === this.#activeSheet)
      ? this.#activeSheet
      : snapshot.sheets[0]?.id;
    this.updateWorkbookChrome();
    await this.refreshVisibleRegion();
  }

  private async cancelWork(): Promise<void> {
    this.#regionGate.invalidate();
    this.setBusy(true, "Restarting worker…");
    try {
      await this.adapter.cancelAndRestart();
      if (this.#snapshot) await this.afterSourceReplacement();
      this.setStatus("Cancelled outstanding work and reopened the last accepted source", "warning");
    } catch (error) {
      this.setError(error);
    } finally {
      this.setBusy(false);
    }
  }

  private async refreshVisibleRegion(): Promise<boolean> {
    const sheet = this.#activeSheet;
    if (!sheet) return false;
    const generation = this.#regionGate.begin();
    const range = computeViewport({
      anchor: this.#selected,
      visibleRows: 30,
      visibleColumns: 12,
      overscan: 3,
    });
    this.setBusy(true, `Loading ${sheet}…`);
    try {
      const envelope = await this.adapter.visibleRegion(sheet, range);
      if (!this.#regionGate.isCurrent(generation) || this.#disposed) return false;
      const refreshedSnapshot = responsePayload(await this.adapter.snapshot(), "snapshot").snapshot;
      if (!this.#regionGate.isCurrent(generation) || this.#disposed) return false;
      this.#snapshot = refreshedSnapshot;
      this.updateWorkbookChrome();
      const region = responsePayload(envelope, "visible_region").region;
      const upstreamDiagnosticsOmitted: DiagnosticOmissions = {
        document: diagnosticsOmitted(refreshedSnapshot),
        viewport: diagnosticsOmitted(envelope.response),
      };
      this.#region = region;
      this.renderGrid();
      this.renderDiagnostics(
        [
          ...(this.#snapshot?.diagnostics ?? []),
          ...region.diagnostics,
        ],
        upstreamDiagnosticsOmitted,
      );
      const incompleteMessage = incompleteViewMessage(this.#snapshot, region);
      if (incompleteMessage) {
        this.setStatus(incompleteMessage, "error");
        return false;
      }
      if (!refreshedSnapshot.editable) {
        this.setStatus("Workbook is view-only; resolve formula diagnostics before editing", "warning");
        return true;
      }
      this.setStatus(`Ready at revision ${this.adapter.currentRevision}`, "ok");
      return true;
    } catch (error) {
      if (this.#regionGate.isCurrent(generation)) this.setError(error);
      return false;
    } finally {
      if (this.#regionGate.isCurrent(generation)) this.setBusy(false);
    }
  }

  private async commitCell(source: string): Promise<void> {
    const cell = this.selectedCell();
    if (cell && "VirtualFill" in cell.source) {
      this.setStatus("Fill-derived cells are virtual and cannot be directly edited", "error");
      return;
    }
    await this.commitTransaction(setCellTransaction(this.requireSheet(), this.#selected, source));
  }

  private async commitTransaction(transaction: ReturnType<typeof setCellTransaction>): Promise<void> {
    if (!this.#snapshot?.editable) {
      this.setStatus("This workbook is view-only until its formula diagnostics are resolved", "error");
      return;
    }
    if (!this.beginMutation("Another save or edit is already in progress")) return;
    this.setBusy(true, "Planning source-aware edit…");
    try {
      const edited = responsePayload(await this.adapter.edit(transaction), "edited");
      this.#snapshot = edited.snapshot;
      if (edited.changed) {
        const source = responsePayload(await this.adapter.sourceBytes(), "source_bytes");
        this.#source = Uint8Array.from(source.source);
        this.updateSourceView();
      }
      const refreshed = await this.refreshVisibleRegion();
      if (!refreshed) return;
      const patchSummary = edited.patches
        .map((patch) => `${patch.span.start}..${patch.span.end}`)
        .join(", ");
      this.setStatus(
        edited.changed
          ? `Committed ${edited.patches.length} focused patch${edited.patches.length === 1 ? "" : "es"}: ${patchSummary}`
          : "Edit was a semantic no-op",
        "ok",
      );
    } catch (error) {
      this.setError(error);
    } finally {
      this.setBusy(false);
      this.endMutation();
    }
  }

  private async navigate(target: string): Promise<void> {
    const qualified = /^(?:'([^']+)'|([^!]+))!(.+)$/.exec(target.trim());
    if (qualified) {
      const sheetText = qualified[1] ?? qualified[2] ?? "";
      const sheet = this.#snapshot?.sheets.find((candidate) => candidate.id === sheetText)
        ?? this.#snapshot?.sheets.find((candidate) => candidate.label.toLowerCase() === sheetText.toLowerCase());
      const range = parseRange(qualified[3] ?? "");
      if (!sheet || !range) {
        this.setStatus(`Invalid sheet-qualified coordinate or range: ${target}`, "error");
        return;
      }
      this.#activeSheet = sheet.id;
      this.#selected = range.start;
      this.#selectionEnd = sameCoordinate(range.start, range.end) ? undefined : range.end;
      this.updateWorkbookChrome();
      await this.refreshVisibleRegion();
      return;
    }
    const parsed = parseRange(target);
    if (parsed) {
      this.#selected = parsed.start;
      this.#selectionEnd = sameCoordinate(parsed.start, parsed.end) ? undefined : parsed.end;
      await this.refreshVisibleRegion();
      return;
    }

    const matches = this.#snapshot?.names.filter((name) => name.id === target.trim()) ?? [];
    if (matches.length !== 1) {
      this.setStatus(matches.length > 1 ? `Ambiguous declared name: ${target}` : `Invalid coordinate, range, or declared name: ${target}`, "error");
      return;
    }
    const name = matches[0];
    if (!name) return;
    const resolved = name.resolved ?? nameTargetRange(name.target);
    if (!resolved) {
      this.setStatus(`Declared name “${name.id}” targets a table column whose resolved range is unavailable`, "error");
      return;
    }
    if (!this.#snapshot?.sheets.some((sheet) => sheet.id === resolved.sheet)) {
      this.setStatus(`Declared name “${name.id}” resolves to an unavailable sheet`, "error");
      return;
    }
    this.#activeSheet = resolved.sheet;
    this.#selected = resolved.range.start;
    this.#selectionEnd = sameCoordinate(resolved.range.start, resolved.range.end) ? undefined : resolved.range.end;
    this.updateWorkbookChrome();
    await this.refreshVisibleRegion();
  }

  private async pan(columns: number, rows: number): Promise<void> {
    this.#selected = {
      column: Math.max(1, this.#selected.column + columns),
      row: Math.max(1, this.#selected.row + rows),
    };
    this.#selectionEnd = undefined;
    this.byId<HTMLInputElement>("name-box").value = formatCoordinate(this.#selected);
    await this.refreshVisibleRegion();
  }

  private updateWorkbookChrome(): void {
    this.byId("file-name").textContent = this.#fileName;
    this.updateEditingState();
    const tabs = this.byId("sheet-tabs");
    tabs.replaceChildren();
    for (const sheet of this.#snapshot?.sheets ?? []) {
      const button = document.createElement("button");
      button.type = "button";
      button.className = "sheet-tab";
      button.textContent = sheet.label;
      button.title = `${sheet.id} · ${sheet.authored_cell_count} authored cells`;
      button.setAttribute("aria-selected", String(sheet.id === this.#activeSheet));
      button.setAttribute("role", "tab");
      button.addEventListener("click", () => {
        this.#activeSheet = sheet.id;
        this.#selected = { column: 1, row: 1 };
        this.#selectionEnd = undefined;
        this.updateWorkbookChrome();
        void this.refreshVisibleRegion();
      });
      tabs.append(button);
    }
    this.byId("crumb-sheet").textContent = this.#snapshot?.sheets.find((sheet) => sheet.id === this.#activeSheet)?.label ?? "";
    this.root.querySelector(".app-shell")?.classList.toggle("has-workbook", Boolean(this.#snapshot));
    this.renderOutline();
    this.updateSourceView();
  }

  private updateEditingState(): void {
    const editable = this.#snapshot?.editable === true && !this.#mutationBusy;
    this.byId<HTMLButtonElement>("save-file").disabled = !this.#snapshot || this.#mutationBusy;
    this.byId<HTMLButtonElement>("open-file").disabled = this.#mutationBusy;
    this.byId<HTMLInputElement>("file-input").disabled = this.#mutationBusy;
    for (const id of ["define-style", "apply-style", "set-name", "column-width", "row-height", "style-id", "style-bold", "style-fill", "style-number", "style-currency", "name-id"]) {
      this.byId<HTMLInputElement | HTMLButtonElement | HTMLSelectElement>(id).disabled = !editable;
    }
    const formula = this.byId<HTMLInputElement>("formula-input");
    const selected = this.selectedCell();
    formula.disabled = !editable || Boolean(selected && "VirtualFill" in selected.source);
  }

  private renderGrid(): void {
    const region = this.#region;
    if (!region) return;
    const grid = this.byId("grid");
    const empty = this.byId("grid-empty");
    grid.hidden = false;
    empty.hidden = true;
    grid.replaceChildren();

    const columns = inclusiveNumbers(region.range.start.column, region.range.end.column);
    const rows = inclusiveNumbers(region.range.start.row, region.range.end.row);
    const columnGeometry = new Map(region.columns.map((column) => [column.column, column.geometry]));
    const rowGeometry = new Map(region.rows.map((row) => [row.row, row.geometry]));
    grid.style.gridTemplateColumns = `46px ${columns
      .map((column) => columnTrackCss(columnGeometry.get(column)?.size))
      .join(" ")}`;
    grid.setAttribute("aria-rowcount", String(rows.length + 1));
    grid.setAttribute("aria-colcount", String(columns.length + 1));

    const headerRow = this.gridElement("div", "grid-row", "", undefined, "row");
    headerRow.setAttribute("aria-rowindex", "1");
    const corner = this.gridElement("div", "corner", "", undefined, "columnheader");
    corner.setAttribute("aria-colindex", "1");
    headerRow.append(corner);
    for (const [columnIndex, column] of columns.entries()) {
      const header = this.gridElement("div", "column-header", columnName(column), undefined, "columnheader");
      header.dataset.column = String(column);
      header.setAttribute("aria-colindex", String(columnIndex + 2));
      headerRow.append(header);
    }
    grid.append(headerRow);

    const sparse = new Map(region.cells.map((cell) => [coordinateKey(cell.coordinate), cell]));
    const blankStyles = buildViewportStyleMap(region.style_regions, region.range);
    for (const [rowIndex, row] of rows.entries()) {
      const height = rowHeightCss(rowGeometry.get(row)?.size);
      const gridRow = this.gridElement("div", "grid-row", "", undefined, "row");
      gridRow.setAttribute("aria-rowindex", String(rowIndex + 2));
      const header = this.gridElement("div", "row-header", String(row), undefined, "rowheader");
      header.dataset.row = String(row);
      header.style.height = height;
      header.setAttribute("aria-colindex", "1");
      gridRow.append(header);
      for (const [columnIndex, column] of columns.entries()) {
        const coordinate = { column, row };
        const cell = sparse.get(coordinateKey(coordinate));
        const element = this.gridElement(
          "button",
          "grid-cell",
          formatPresentedCell(cell, this.#snapshot?.locale ?? "en-US"),
          coordinate,
          "gridcell",
        );
        element.style.height = height;
        element.setAttribute("aria-colindex", String(columnIndex + 2));
        this.decorateCell(element, cell, cell?.style ?? blankStyles.get(coordinateKey(coordinate)));
        gridRow.append(element);
      }
      grid.append(gridRow);
    }
    this.updateSelectionChrome();
    this.renderStyleOptions(region);
    this.byId("viewport-status").textContent = `${region.sheet.label} · ${formatCoordinate(region.range.start)}:${formatCoordinate(region.range.end)} · ${region.cells.length} sparse / ${viewportCellCount(region.range)} rendered`;
  }

  private gridElement(
    tag: "button" | "div",
    className: string,
    text: string,
    coordinate?: Coordinate,
    role?: string,
  ): HTMLElement {
    const element = document.createElement(tag);
    if (tag === "button") (element as HTMLButtonElement).type = "button";
    element.className = className;
    element.textContent = text;
    if (role) element.setAttribute("role", role);
    if (coordinate) {
      element.dataset.coordinate = coordinateKey(coordinate);
      element.addEventListener("pointerdown", (rawEvent) => {
        const event = rawEvent as PointerEvent;
        if (event.button !== 0) return;
        if (event.shiftKey) {
          this.#selectionEnd = sameCoordinate(coordinate, this.#selected) ? undefined : coordinate;
        } else {
          this.#selected = coordinate;
          this.#selectionEnd = undefined;
        }
        this.#dragSelecting = true;
        this.#pointerHandled = true;
        this.updateSelectionChrome();
      });
      element.addEventListener("pointerenter", () => {
        if (!this.#dragSelecting) return;
        this.#selectionEnd = sameCoordinate(coordinate, this.#selected) ? undefined : coordinate;
        this.updateSelectionChrome();
      });
      element.addEventListener("click", (event) => {
        // A real pointer press already selected (and possibly dragged); clicks
        // without one come from the keyboard or assistive technology.
        if (this.#pointerHandled) {
          this.#pointerHandled = false;
          return;
        }
        if ((event as MouseEvent).shiftKey) {
          this.#selectionEnd = sameCoordinate(coordinate, this.#selected) ? undefined : coordinate;
        } else {
          this.#selected = coordinate;
          this.#selectionEnd = undefined;
        }
        this.updateSelectionChrome();
      });
      element.addEventListener("dblclick", () => this.byId<HTMLInputElement>("formula-input").focus());
      element.addEventListener("keydown", (event) => {
        const keyboard = event as KeyboardEvent;
        if (["ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight"].includes(keyboard.key)) {
          keyboard.preventDefault();
          if (keyboard.shiftKey) this.extendSelection(keyboard.key);
          else void this.moveGridSelection(coordinate, keyboard.key);
        }
      });
    }
    return element;
  }

  private decorateCell(element: HTMLElement, cell?: PresentedCell, style?: ResolvedStyle): void {
    if (!cell) {
      if (style) {
        element.classList.add("cell-styled-blank");
        element.title = `Un-authored blank\nStyle layers: ${style.layers.map((layer) => layer.id).join(", ") || "resolved region"}`;
        element.setAttribute("aria-label", "Un-authored blank with resolved style");
        applyResolvedStyle(element, style.properties, "blank");
        applyFillContrast(element, style.properties);
      }
      return;
    }
    const isVirtual = "VirtualFill" in cell.source;
    const authored = "Authored" in cell.source ? cell.source.Authored.value : undefined;
    element.classList.add(isVirtual ? "cell-virtual" : "cell-authored");
    if (isVirtual || authored?.kind === "formula") element.classList.add("cell-formula");
    if (cell.calculated?.kind === "error" || authored?.kind === "error") element.classList.add("cell-error");
    if (authored?.kind === "blank") element.classList.add("cell-blank");
    if (authored?.kind === "text" && authored.value === "") element.classList.add("cell-empty-text");
    element.title = cellTitle(cell);
    element.setAttribute("aria-label", `${formatCoordinate(cell.coordinate)}: ${semanticCellLabel(cell)}`);
    element.dataset.layer = isVirtual ? "virtual" : "authored";
    applyResolvedStyle(element, cell.style.properties, presentedValueKind(cell));
    applyFillContrast(element, cell.style.properties);
  }

  private async moveGridSelection(origin: Coordinate, key: string): Promise<void> {
    const delta = key === "ArrowUp"
      ? { column: 0, row: -1 }
      : key === "ArrowDown"
        ? { column: 0, row: 1 }
        : key === "ArrowLeft"
          ? { column: -1, row: 0 }
          : { column: 1, row: 0 };
    const next = {
      column: Math.max(1, origin.column + delta.column),
      row: Math.max(1, origin.row + delta.row),
    };
    if (next.column === origin.column && next.row === origin.row) return;
    this.#selected = next;
    this.#selectionEnd = undefined;
    const range = this.#region?.range;
    const inViewport = range
      && next.column >= range.start.column
      && next.column <= range.end.column
      && next.row >= range.start.row
      && next.row <= range.end.row;
    if (inViewport) this.updateSelectionChrome();
    else await this.refreshVisibleRegion();
    this.root.querySelector<HTMLElement>(`.grid-cell[data-coordinate="${coordinateKey(next)}"]`)?.focus();
  }

  private updateSelectionChrome(): void {
    const key = coordinateKey(this.#selected);
    const bounds = this.selectionBounds();
    for (const element of this.root.querySelectorAll<HTMLElement>(".grid-cell")) {
      const [column = 0, row = 0] = (element.dataset.coordinate ?? "").split(":").map(Number);
      const inRange = this.#selectionEnd !== undefined && within(bounds, { column, row });
      element.classList.toggle("cell-selected", element.dataset.coordinate === key);
      element.classList.toggle("cell-in-range", inRange);
      element.setAttribute("aria-selected", String(inRange || element.dataset.coordinate === key));
      element.tabIndex = element.dataset.coordinate === key ? 0 : -1;
    }
    for (const header of this.root.querySelectorAll<HTMLElement>(".column-header[data-column]")) {
      const column = Number(header.dataset.column);
      header.classList.toggle("header-active", column >= bounds.start.column && column <= bounds.end.column);
    }
    for (const header of this.root.querySelectorAll<HTMLElement>(".row-header[data-row]")) {
      const row = Number(header.dataset.row);
      header.classList.toggle("header-active", row >= bounds.start.row && row <= bounds.end.row);
    }
    const label = this.selectionLabel();
    this.byId<HTMLInputElement>("name-box").value = label;
    this.byId("crumb-cell").textContent = this.#snapshot ? label : "";
    this.updateCellKind();
    this.updateSelectionSummary();
    const selected = this.selectedCell();
    const formula = this.byId<HTMLInputElement>("formula-input");
    formula.value = sourceText(selected);
    formula.disabled = !this.#snapshot?.editable || this.#mutationBusy || Boolean(selected && "VirtualFill" in selected.source);
    formula.placeholder = !this.#snapshot?.editable
      ? "View-only workbook"
      : formula.disabled
        ? "Virtual fill cell: edit the @fill source instead"
        : "Enter a value or formula";
    const span = cellSpan(selected);
    if (span) this.selectSourceSpan(span, false);
  }

  private renderDiagnostics(diagnostics: Diagnostic[], omissions: DiagnosticOmissions = {}): void {
    const unique = dedupeDiagnostics(diagnostics);
    const rendered = unique.slice(0, ViewerApp.MAX_RENDERED_DIAGNOSTICS);
    const truncatedScopes = diagnosticOmissionEntries(omissions);
    this.byId("diagnostic-count").textContent = truncatedScopes.length > 0
      ? `${rendered.length} rendered · ${truncatedScopes.map(([scope, count]) => `${scope} +${count}`).join(" · ")}`
      : unique.length > rendered.length
        ? `${rendered.length} of ${unique.length}`
        : String(unique.length);
    const badge = this.byId("problem-badge");
    const problemCount = unique.length + truncatedScopes.reduce((total, [, count]) => total + count, 0);
    badge.textContent = problemCount > 99 ? "99+" : String(problemCount);
    badge.hidden = problemCount === 0;
    badge.dataset.severity = unique.some((diagnostic) => diagnostic.severity === "error") || truncatedScopes.length > 0
      ? "error"
      : unique.some((diagnostic) => diagnostic.severity === "warning") ? "warning" : "info";
    const list = this.byId("diagnostic-list");
    list.replaceChildren();
    if (rendered.length === 0 && truncatedScopes.length === 0) {
      const empty = document.createElement("span");
      empty.className = "muted-note";
      empty.textContent = "No diagnostics in this viewport.";
      list.append(empty);
      return;
    }
    for (const diagnostic of rendered) {
      const row = document.createElement("div");
      const severity = diagnostic.severity ?? "info";
      row.className = `diagnostic ${severity}`;
      const level = document.createElement("span");
      level.className = "diagnostic-level";
      level.textContent = severity;
      const button = document.createElement("button");
      button.type = "button";
      button.textContent = diagnostic.message ?? diagnostic.code ?? "Workbook diagnostic";
      const span = diagnosticSpan(diagnostic);
      button.disabled = !span;
      if (span) button.addEventListener("click", () => this.selectSourceSpan(span, true));
      row.append(level, button);
      list.append(row);
    }
    if (unique.length > rendered.length) {
      const overflow = document.createElement("div");
      overflow.className = "diagnostic diagnostic-overflow";
      overflow.textContent = `${unique.length - rendered.length} additional diagnostics are not rendered.`;
      list.append(overflow);
    }
    for (const [scope, count] of truncatedScopes) {
      const upstreamOverflow = document.createElement("div");
      upstreamOverflow.className = "diagnostic diagnostic-overflow";
      upstreamOverflow.textContent = `${count} additional ${scope} diagnostics were omitted by the worker resource cap.`;
      list.append(upstreamOverflow);
    }
  }

  private selectSourceSpan(span: ByteSpan, focus: boolean): void {
    const source = this.byId<HTMLTextAreaElement>("source-view");
    const offsets = sourceSelectionOffsets(
      this.#source,
      span,
      source.dataset.encoding === "hex" ? "hex" : "utf8",
    );
    source.setSelectionRange(offsets.start, offsets.end);
    this.highlightSourceLine(offsets.start, true);
    if (focus) {
      if (this.#preferences.layout === "grid") this.setLayout("split");
      source.focus();
    }
  }

  private updateSourceView(): void {
    const formatted = formatSourceBytes(this.#source);
    const view = this.byId<HTMLTextAreaElement>("source-view");
    view.value = formatted.text;
    view.dataset.encoding = formatted.encoding;
    this.renderSourceGutter(formatted.text);
    this.byId("source-highlight").hidden = true;
    this.byId("source-meta").textContent = this.#snapshot || this.#source.length > 0
      ? `${formatted.text.split("\n").length} lines · ${formatByteSize(this.#source.byteLength)}`
      : "";
    this.byId("source-title").textContent = formatted.encoding === "utf8"
      ? "Exact source bytes"
      : "Exact source bytes (hex; invalid UTF-8)";
  }

  private toggleSource(): void {
    // Split hides the source; grid-only and source-only both return to split.
    this.setLayout(this.#preferences.layout === "split" ? "grid" : "split");
  }


  // ---------------------------------------------------------------------------
  // Workbench chrome: panels, layout, themes, library, palette, and resizing.

  private bindWorkbenchChrome(): void {
    const signal = this.#events.signal;
    for (const button of this.root.querySelectorAll<HTMLButtonElement>("[data-panel]")) {
      button.addEventListener("click", () => {
        const panel = button.dataset.panel as SidePanel;
        if (this.#preferences.sideOpen && this.#preferences.sidePanel === panel) this.setSideOpen(false);
        else this.setSidePanel(panel);
      });
    }
    this.byId("collapse-side").addEventListener("click", () => this.setSideOpen(false));
    for (const button of this.root.querySelectorAll<HTMLButtonElement>("[data-layout]")) {
      button.addEventListener("click", () => this.setLayout(button.dataset.layout as Layout));
    }
    this.byId("toggle-toolbar").addEventListener("click", () => this.setToolbar(!this.#preferences.toolbar));
    this.byId("toggle-full-view").addEventListener("click", () => this.setFullView(true));
    this.byId("exit-full-view").addEventListener("click", () => this.setFullView(false));
    this.byId<HTMLSelectElement>("theme-select").addEventListener("change", (event) => {
      this.setTheme((event.currentTarget as HTMLSelectElement).value as Theme);
    });
    this.byId("library-filter").addEventListener("input", () => this.renderLibrary());
    this.byId("open-palette").addEventListener("click", () => this.openPalette());
    this.byId("palette-hint").addEventListener("click", () => this.openPalette());
    this.bindPalette();
    this.bindSourceDivider();
    this.bindFileDrop();

    const source = this.byId<HTMLTextAreaElement>("source-view");
    source.addEventListener("scroll", () => {
      this.byId("source-gutter").style.transform = `translateY(${-source.scrollTop}px)`;
      this.positionSourceHighlight();
    });

    window.addEventListener("pointerup", () => {
      this.#dragSelecting = false;
      setTimeout(() => { this.#pointerHandled = false; }, 0);
    }, { signal });
    window.addEventListener("keydown", (event) => this.handleShortcut(event), { signal });
  }

  private handleShortcut(event: KeyboardEvent): void {
    const command = event.ctrlKey || event.metaKey;
    const key = event.key.toLowerCase();
    if (event.key === "Escape" && this.root.querySelector(".app-shell")?.classList.contains("full-view")) {
      event.preventDefault();
      this.setFullView(false);
    } else if (event.ctrlKey && event.key === "F1") {
      event.preventDefault();
      this.setToolbar(!this.#preferences.toolbar);
    } else if (!command || event.altKey) {
      return;
    } else if (key === "b") {
      event.preventDefault();
      this.setSideOpen(!this.#preferences.sideOpen);
    } else if (key === "j") {
      event.preventDefault();
      this.toggleSource();
    } else if (key === ".") {
      event.preventDefault();
      this.setFullView(!this.root.querySelector(".app-shell")?.classList.contains("full-view"));
    } else if (key === "k") {
      event.preventDefault();
      this.openPalette();
    } else if (key === "o") {
      event.preventDefault();
      void this.pickFile();
    } else if (key === "s" && this.#snapshot) {
      event.preventDefault();
      void this.save();
    }
  }

  private applyPreferences(): void {
    this.setTheme(this.#preferences.theme, false);
    this.setLayout(this.#preferences.layout, false);
    this.setSidePanel(this.#preferences.sidePanel, false);
    this.setSideOpen(this.#preferences.sideOpen, false);
    this.setToolbar(this.#preferences.toolbar, false);
    this.setSourceWidth(this.#preferences.sourceWidth, false);
  }

  private updatePreferences(patch: Partial<ViewerPreferences>, persist = true): void {
    this.#preferences = { ...this.#preferences, ...patch };
    if (persist) savePreferences(this.#preferences);
  }

  private shell(): HTMLElement {
    return this.byId("app-shell");
  }

  private setTheme(theme: Theme, persist = true): void {
    const resolved = THEMES.includes(theme) ? theme : "light";
    document.documentElement.dataset.theme = resolved;
    this.byId<HTMLSelectElement>("theme-select").value = resolved;
    this.updatePreferences({ theme: resolved }, persist);
  }

  private setLayout(layout: Layout, persist = true): void {
    const shell = this.shell();
    shell.classList.remove("layout-grid", "layout-split", "layout-source");
    shell.classList.add(`layout-${layout}`);
    for (const button of this.root.querySelectorAll<HTMLButtonElement>("[data-layout]")) {
      button.setAttribute("aria-pressed", String(button.dataset.layout === layout));
    }
    this.byId("inspector").setAttribute("aria-hidden", String(layout === "grid"));
    this.updatePreferences({ layout }, persist);
    if (layout !== "grid") this.positionSourceHighlight();
  }

  private setSidePanel(panel: SidePanel, persist = true): void {
    for (const view of this.root.querySelectorAll<HTMLElement>("[data-side-view]")) {
      view.hidden = view.dataset.sideView !== panel;
    }
    for (const button of this.root.querySelectorAll<HTMLButtonElement>("[data-panel]")) {
      button.setAttribute("aria-current", String(button.dataset.panel === panel));
    }
    this.byId("side-title").textContent = panel === "library" ? "Library" : panel === "outline" ? "Names & styles" : "Problems";
    this.updatePreferences({ sidePanel: panel }, persist);
    this.setSideOpen(true, persist);
  }

  private setSideOpen(open: boolean, persist = true): void {
    this.shell().classList.toggle("side-collapsed", !open);
    for (const button of this.root.querySelectorAll<HTMLButtonElement>("[data-panel]")) {
      button.setAttribute("aria-expanded", String(open && button.dataset.panel === this.#preferences.sidePanel));
    }
    this.updatePreferences({ sideOpen: open }, persist);
  }

  private setToolbar(visible: boolean, persist = true): void {
    this.shell().classList.toggle("toolbar-hidden", !visible);
    const button = this.byId("toggle-toolbar");
    button.setAttribute("aria-pressed", String(visible));
    button.setAttribute("aria-expanded", String(visible));
    this.byId("toolbar").inert = !visible;
    this.updatePreferences({ toolbar: visible }, persist);
  }

  private setFullView(on: boolean): void {
    this.shell().classList.toggle("full-view", on);
    this.byId("toggle-full-view").setAttribute("aria-pressed", String(on));
    if (on) this.root.querySelector<HTMLElement>(".grid-cell.cell-selected")?.focus();
  }

  // -- Source pane --------------------------------------------------------------

  private setSourceWidth(width: number | null, persist = true): void {
    const workspace = this.byId("workspace");
    if (width === null) workspace.style.removeProperty("--source-width");
    else workspace.style.setProperty("--source-width", `${Math.round(width)}px`);
    this.byId("source-divider").setAttribute("aria-valuenow", String(width === null ? 0 : Math.round(width)));
    this.updatePreferences({ sourceWidth: width === null ? null : Math.round(width) }, persist);
  }

  private clampSourceWidth(width: number): number {
    const available = this.byId("workspace").getBoundingClientRect().width;
    const max = available > 0 ? Math.max(240, available - 320) : width;
    return Math.max(240, Math.min(max, width));
  }

  private bindSourceDivider(): void {
    const divider = this.byId("source-divider");
    divider.addEventListener("pointerdown", (event) => {
      if (event.button !== 0) return;
      event.preventDefault();
      divider.setPointerCapture?.(event.pointerId);
      divider.classList.add("dragging");
      this.shell().classList.add("resizing");
      const right = this.byId("workspace").getBoundingClientRect().right;
      const move = (moveEvent: PointerEvent) => this.setSourceWidth(this.clampSourceWidth(right - moveEvent.clientX), false);
      const end = (endEvent: PointerEvent) => {
        divider.releasePointerCapture?.(endEvent.pointerId);
        divider.removeEventListener("pointermove", move);
        divider.removeEventListener("pointerup", end);
        divider.removeEventListener("pointercancel", end);
        divider.classList.remove("dragging");
        this.shell().classList.remove("resizing");
        this.setSourceWidth(this.clampSourceWidth(right - endEvent.clientX));
      };
      divider.addEventListener("pointermove", move);
      divider.addEventListener("pointerup", end);
      divider.addEventListener("pointercancel", end);
    });
    divider.addEventListener("dblclick", () => this.setSourceWidth(null));
    divider.addEventListener("keydown", (event) => {
      if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
      event.preventDefault();
      const current = this.byId("inspector").getBoundingClientRect().width;
      const step = (event.shiftKey ? 64 : 16) * (event.key === "ArrowLeft" ? 1 : -1);
      this.setSourceWidth(this.clampSourceWidth(current + step));
    });
  }

  private renderSourceGutter(text: string): void {
    const lines = text.length === 0 ? 0 : text.split("\n").length;
    const gutter = this.byId("source-gutter");
    gutter.textContent = Array.from({ length: lines }, (_, index) => String(index + 1)).join("\n");
    gutter.style.minWidth = `${Math.max(2, String(lines).length) + 2}ch`;
  }

  #highlightedLine: number | undefined;

  private highlightSourceLine(offset: number, reveal: boolean): void {
    const view = this.byId<HTMLTextAreaElement>("source-view");
    if (view.dataset.encoding === "hex") {
      this.#highlightedLine = undefined;
      this.byId("source-highlight").hidden = true;
      return;
    }
    const line = view.value.slice(0, offset).split("\n").length - 1;
    this.#highlightedLine = line;
    if (reveal) {
      const lineHeight = sourceLineHeight(view);
      const top = line * lineHeight;
      if (top < view.scrollTop || top + lineHeight > view.scrollTop + view.clientHeight) {
        view.scrollTop = Math.max(0, top - view.clientHeight / 3);
      }
    }
    this.positionSourceHighlight();
  }

  private positionSourceHighlight(): void {
    const highlight = this.byId("source-highlight");
    if (this.#highlightedLine === undefined) {
      highlight.hidden = true;
      return;
    }
    const view = this.byId<HTMLTextAreaElement>("source-view");
    const lineHeight = sourceLineHeight(view);
    highlight.hidden = false;
    highlight.style.height = `${lineHeight}px`;
    highlight.style.transform = `translateY(${this.#highlightedLine * lineHeight - view.scrollTop}px)`;
  }

  // -- Selection details -----------------------------------------------------

  private updateCellKind(): void {
    const badge = this.byId("cell-kind");
    const cell = this.selectedCell();
    if (!this.#snapshot) {
      badge.hidden = true;
      return;
    }
    badge.hidden = false;
    let kind: string;
    if (!cell) kind = "blank";
    else if ("VirtualFill" in cell.source) kind = "fill";
    else kind = cell.source.Authored.value.kind;
    const labels: Record<string, string> = {
      blank: "Blank", fill: "Fill", formula: "Formula", number: "Number", text: "Text",
      boolean: "Boolean", date: "Date", date_time: "Date-time", error: "Error",
    };
    const styles = cell?.style.layers.map((layer) => layer.id).filter(Boolean) ?? [];
    badge.dataset.kind = kind;
    badge.textContent = [labels[kind] ?? kind, ...styles].join(" · ");
    badge.title = kind === "fill"
      ? "Virtual cell produced by an @fill rule; edit the rule in the source"
      : `Cell kind${styles.length > 0 ? ` and style layers: ${styles.join(", ")}` : ""}`;
  }

  private updateSelectionSummary(): void {
    const summary = this.byId("selection-summary");
    if (!this.#selectionEnd || !this.#region) {
      summary.hidden = true;
      return;
    }
    const bounds = this.selectionBounds();
    const cells = this.#region.cells.filter((cell) => within(bounds, cell.coordinate));
    const numbers = cells.map(numericValue).filter((value): value is number => value !== undefined);
    const parts: string[] = [];
    if (numbers.length > 0) {
      const sum = numbers.reduce((total, value) => total + value, 0);
      parts.push(`Average ${formatSummaryNumber(sum / numbers.length)}`);
      parts.push(`Count ${cells.length}`);
      parts.push(`Sum ${formatSummaryNumber(sum)}`);
    } else {
      parts.push(`Count ${cells.length}`);
    }
    summary.textContent = parts.join("   ");
    summary.hidden = false;
  }

  // -- Outline: names and styles -----------------------------------------------

  private renderOutline(): void {
    const names = this.byId("name-list");
    names.replaceChildren();
    const declared = this.#snapshot?.names ?? [];
    if (declared.length === 0) {
      names.append(mutedNote(this.#snapshot ? "No declared names." : "Open a workbook to see its names."));
    }
    for (const name of declared) {
      const button = document.createElement("button");
      button.type = "button";
      button.className = "outline-item";
      const id = document.createElement("span");
      id.className = "outline-id";
      id.textContent = name.id;
      const target = document.createElement("span");
      target.className = "outline-detail";
      target.textContent = describeNameTarget(name.target, name.resolved);
      button.append(id, target);
      button.addEventListener("click", () => {
        void this.navigate(name.id);
        if (name.source_span) this.selectSourceSpan(name.source_span, false);
      });
      names.append(button);
    }
  }

  private renderStyleOptions(region: VisibleRegion): void {
    const ids = new Set<string>();
    for (const cell of region.cells) for (const layer of cell.style.layers) if (layer.id) ids.add(layer.id);
    for (const styled of region.style_regions) for (const layer of styled.style.layers) if (layer.id) ids.add(layer.id);
    const sorted = [...ids].sort();
    const options = this.byId("style-options");
    options.replaceChildren(...sorted.map((id) => Object.assign(document.createElement("option"), { value: id })));
    const list = this.byId("style-list");
    list.replaceChildren();
    if (sorted.length === 0) list.append(mutedNote("No styles in the visible region."));
    for (const id of sorted) {
      const button = document.createElement("button");
      button.type = "button";
      button.className = "outline-item";
      button.title = "Use this style in the toolbar";
      const label = document.createElement("span");
      label.className = "outline-id";
      label.textContent = id;
      button.append(label);
      button.addEventListener("click", () => {
        this.byId<HTMLInputElement>("style-id").value = id;
        this.setToolbar(true);
        this.byId("style-id").focus();
      });
      list.append(button);
    }
  }

  // -- Library -------------------------------------------------------------

  private async loadRecents(): Promise<void> {
    try {
      this.#recents = await this.recentStore.list();
    } catch {
      this.#recents = [];
    }
    if (!this.#disposed) this.renderLibrary();
  }

  private async rememberRecent(source: Uint8Array, handle?: PersistedFileHandle): Promise<void> {
    try {
      const entry = await recordRecent(this.recentStore, {
        name: this.#fileName,
        source,
        sheetCount: this.#snapshot?.sheets.length ?? 0,
        ...(handle ? { handle } : {}),
      });
      this.#recentId = entry.id;
      await this.loadRecents();
    } catch {
      // The library is a convenience; failing to record never blocks the workbook.
    }
  }

  private renderLibrary(): void {
    const list = this.byId("library-list");
    const filter = this.byId<HTMLInputElement>("library-filter").value.trim().toLowerCase();
    const entries = this.#recents.filter((entry) => entry.name.toLowerCase().includes(filter));
    list.replaceChildren();
    if (entries.length === 0) {
      list.append(mutedNote(this.#recents.length === 0
        ? "Workbooks you open appear here."
        : "No recent workbooks match."));
      return;
    }
    const now = Date.now();
    for (const { group, entries: grouped } of groupRecents(entries, now)) {
      const heading = document.createElement("div");
      heading.className = "library-group";
      heading.textContent = group;
      list.append(heading);
      for (const entry of grouped) list.append(this.libraryItem(entry, now));
    }
  }

  private libraryItem(entry: RecentEntry, now: number): HTMLElement {
    const row = document.createElement("div");
    row.className = "library-item";
    row.setAttribute("role", "listitem");
    row.setAttribute("aria-current", String(entry.id === this.#recentId));
    const open = document.createElement("button");
    open.type = "button";
    open.className = "library-open";
    open.dataset.recentId = entry.id;
    const name = document.createElement("span");
    name.className = "library-name";
    name.textContent = entry.name;
    const meta = document.createElement("span");
    meta.className = "library-meta";
    meta.textContent = [
      describeOpenedAt(entry.openedAt, now),
      `${entry.sheetCount} sheet${entry.sheetCount === 1 ? "" : "s"}`,
      formatByteSize(entry.size),
    ].join(" · ");
    const mode = document.createElement("span");
    mode.className = "library-mode";
    mode.textContent = entry.handle ? "Linked file" : "Saved copy";
    open.title = entry.handle
      ? `${entry.name}\nReopens the original file in place`
      : `${entry.name}\nReopens the copy saved in this browser; Save downloads a new file`;
    open.append(name, meta, mode);
    open.addEventListener("click", () => void this.openRecent(entry));
    const remove = document.createElement("button");
    remove.type = "button";
    remove.className = "library-remove";
    remove.title = "Remove from recent workbooks (the file itself is not deleted)";
    remove.setAttribute("aria-label", `Remove ${entry.name} from recent workbooks`);
    remove.textContent = "×";
    remove.addEventListener("click", () => void this.removeRecent(entry));
    row.append(open, remove);
    return row;
  }

  private async openRecent(entry: RecentEntry): Promise<void> {
    if (this.#mutationBusy) {
      this.setStatus("Another open, save, or edit is already in progress", "warning");
      return;
    }
    try {
      if (entry.handle) {
        const linked = await this.readLinkedFile(entry.handle);
        if (linked) {
          await this.openSource(linked, entry.handle.name || entry.name, new LocalFileSession(entry.handle, linked));
          return;
        }
        await this.openSource(entry.source, entry.name);
        this.setStatus(`Opened the copy of ${entry.name} saved in this browser; the original file is unavailable`, "warning");
        return;
      }
      await this.openSource(entry.source, entry.name);
    } catch {
      // `openSource` already presents the structured worker error.
    }
  }

  /** Reads a linked file if the browser grants access; `undefined` means fall back to the snapshot. */
  private async readLinkedFile(handle: PersistedFileHandle): Promise<Uint8Array | undefined> {
    try {
      const descriptor = { mode: "readwrite" as const };
      let permission = await handle.queryPermission?.(descriptor) ?? "granted";
      if (permission !== "granted") permission = await handle.requestPermission?.(descriptor) ?? "denied";
      if (permission !== "granted") return undefined;
      return new Uint8Array(await (await handle.getFile()).arrayBuffer());
    } catch {
      return undefined;
    }
  }

  private async removeRecent(entry: RecentEntry): Promise<void> {
    try {
      await this.recentStore.remove(entry.id);
      if (this.#recentId === entry.id) this.#recentId = undefined;
      await this.loadRecents();
      this.setStatus(`Removed ${entry.name} from recent workbooks`, "ok");
    } catch (error) {
      this.setError(error);
    }
  }

  // -- File drop ---------------------------------------------------------------

  private bindFileDrop(): void {
    const shell = this.shell();
    const overlay = this.byId("drop-overlay");
    let depth = 0;
    const hasFiles = (event: DragEvent) => [...(event.dataTransfer?.types ?? [])].includes("Files");
    shell.addEventListener("dragenter", (event) => {
      if (!hasFiles(event)) return;
      depth += 1;
      overlay.hidden = false;
    });
    shell.addEventListener("dragleave", () => {
      depth = Math.max(0, depth - 1);
      if (depth === 0) overlay.hidden = true;
    });
    shell.addEventListener("dragover", (event) => {
      if (hasFiles(event)) event.preventDefault();
    });
    shell.addEventListener("drop", (event) => {
      if (!hasFiles(event)) return;
      event.preventDefault();
      depth = 0;
      overlay.hidden = true;
      void this.openDroppedFile(event.dataTransfer);
    });
  }

  private async openDroppedFile(transfer: DataTransfer | null): Promise<void> {
    const item = [...(transfer?.items ?? [])].find((candidate) => candidate.kind === "file");
    const withHandle = item as (DataTransferItem & { getAsFileSystemHandle?: () => Promise<unknown> }) | undefined;
    try {
      const handle = await withHandle?.getAsFileSystemHandle?.() as (PersistedFileHandle & { kind?: string }) | null | undefined;
      if (handle && handle.kind === "file" && typeof handle.createWritable === "function") {
        const bytes = new Uint8Array(await (await handle.getFile()).arrayBuffer());
        await this.openSource(bytes, handle.name, new LocalFileSession(handle, bytes));
        return;
      }
    } catch {
      // Fall back to the dropped File below.
    }
    const file = transfer?.files[0];
    if (file) await this.openBrowserFile(file);
  }

  // -- Command palette ---------------------------------------------------------

  #paletteItems: PaletteItem[] = [];
  #paletteIndex = 0;

  private bindPalette(): void {
    const dialog = this.byId<HTMLDialogElement>("command-palette");
    const input = this.byId<HTMLInputElement>("palette-input");
    input.addEventListener("input", () => {
      this.#paletteIndex = 0;
      this.renderPalette();
    });
    input.addEventListener("keydown", (event) => {
      if (event.key === "ArrowDown" || event.key === "ArrowUp") {
        event.preventDefault();
        const count = this.#paletteItems.length;
        if (count === 0) return;
        this.#paletteIndex = (this.#paletteIndex + (event.key === "ArrowDown" ? 1 : -1) + count) % count;
        this.renderPalette();
      } else if (event.key === "Enter") {
        event.preventDefault();
        const item = this.#paletteItems[this.#paletteIndex];
        if (item) this.runPaletteItem(item);
      }
    });
    dialog.addEventListener("click", (event) => {
      if (event.target === dialog) this.closePalette();
    });
  }

  private openPalette(): void {
    const dialog = this.byId<HTMLDialogElement>("command-palette");
    const input = this.byId<HTMLInputElement>("palette-input");
    input.value = "";
    this.#paletteIndex = 0;
    this.renderPalette();
    if (!dialog.open) {
      if (typeof dialog.showModal === "function") dialog.showModal();
      else dialog.setAttribute("open", "");
    }
    input.focus();
  }

  private closePalette(): void {
    const dialog = this.byId<HTMLDialogElement>("command-palette");
    if (typeof dialog.close === "function") dialog.close();
    else dialog.removeAttribute("open");
  }

  private paletteCandidates(query: string): PaletteItem[] {
    const items: PaletteItem[] = [];
    const trimmed = query.trim();
    if (trimmed && this.#snapshot && (parseRange(trimmed) || /^[A-Za-z_][\w.]*$/.test(trimmed) || trimmed.includes("!"))) {
      items.push({ group: "Go to", label: `Go to ${trimmed}`, run: () => void this.navigate(trimmed) });
    }
    for (const name of this.#snapshot?.names ?? []) {
      items.push({
        group: "Names",
        label: name.id,
        detail: describeNameTarget(name.target, name.resolved),
        run: () => void this.navigate(name.id),
      });
    }
    const commands: Array<[string, string | undefined, () => void]> = [
      ["Open file…", "Ctrl+O", () => void this.pickFile()],
      ["Save", "Ctrl+S", () => void this.save()],
      ["Layout: grid only", undefined, () => this.setLayout("grid")],
      ["Layout: grid and source", "Ctrl+J", () => this.setLayout("split")],
      ["Layout: source only", undefined, () => this.setLayout("source")],
      ["Toggle side panel", "Ctrl+B", () => this.setSideOpen(!this.#preferences.sideOpen)],
      ["Toggle toolbar", "Ctrl+F1", () => this.setToolbar(!this.#preferences.toolbar)],
      ["Full view", "Ctrl+.", () => this.setFullView(true)],
      ["Show names and styles", undefined, () => this.setSidePanel("outline")],
      ["Show problems", undefined, () => this.setSidePanel("problems")],
    ];
    for (const [label, detail, run] of commands) items.push({ group: "Commands", label, ...(detail ? { detail } : {}), run });
    for (const theme of THEMES) {
      items.push({ group: "Theme", label: `Theme: ${theme[0]?.toUpperCase()}${theme.slice(1)}`, run: () => this.setTheme(theme) });
    }
    for (const entry of this.#recents) {
      items.push({ group: "Recent", label: entry.name, detail: entry.handle ? "Linked file" : "Saved copy", run: () => void this.openRecent(entry) });
    }
    const needle = trimmed.toLowerCase();
    return needle
      ? items.filter((item) => item.group === "Go to" || `${item.label} ${item.detail ?? ""}`.toLowerCase().includes(needle))
      : items;
  }

  private renderPalette(): void {
    const query = this.byId<HTMLInputElement>("palette-input").value;
    this.#paletteItems = this.paletteCandidates(query).slice(0, 60);
    const list = this.byId("palette-list");
    list.replaceChildren();
    let group: string | undefined;
    for (const [index, item] of this.#paletteItems.entries()) {
      if (item.group !== group) {
        group = item.group;
        const heading = document.createElement("div");
        heading.className = "palette-group";
        heading.textContent = group;
        list.append(heading);
      }
      const button = document.createElement("button");
      button.type = "button";
      button.className = "palette-item";
      button.setAttribute("role", "option");
      button.setAttribute("aria-selected", String(index === this.#paletteIndex));
      const label = document.createElement("span");
      label.textContent = item.label;
      button.append(label);
      if (item.detail) {
        const detail = document.createElement("span");
        detail.className = "palette-detail";
        detail.textContent = item.detail;
        button.append(detail);
      }
      button.addEventListener("click", () => this.runPaletteItem(item));
      list.append(button);
      if (index === this.#paletteIndex) button.scrollIntoView?.({ block: "nearest" });
    }
    if (this.#paletteItems.length === 0) list.append(mutedNote("No matching commands."));
  }

  private runPaletteItem(item: PaletteItem): void {
    this.closePalette();
    item.run();
  }

  private selectionRange(): A1Range {
    const text = this.byId<HTMLInputElement>("name-box").value;
    return parseRange(text) ?? this.selectionBounds();
  }

  /** The normalized selection rectangle, from the active cell to the range end. */
  private selectionBounds(): A1Range {
    const end = this.#selectionEnd ?? this.#selected;
    return {
      start: { column: Math.min(this.#selected.column, end.column), row: Math.min(this.#selected.row, end.row) },
      end: { column: Math.max(this.#selected.column, end.column), row: Math.max(this.#selected.row, end.row) },
    };
  }

  private selectionLabel(): string {
    const bounds = this.selectionBounds();
    return sameCoordinate(bounds.start, bounds.end)
      ? formatCoordinate(bounds.start)
      : `${formatCoordinate(bounds.start)}:${formatCoordinate(bounds.end)}`;
  }

  private extendSelection(key: string): void {
    const end = this.#selectionEnd ?? this.#selected;
    const next = {
      column: Math.max(1, end.column + (key === "ArrowLeft" ? -1 : key === "ArrowRight" ? 1 : 0)),
      row: Math.max(1, end.row + (key === "ArrowUp" ? -1 : key === "ArrowDown" ? 1 : 0)),
    };
    const range = this.#region?.range;
    if (!range || !within(range, next)) return;
    this.#selectionEnd = sameCoordinate(next, this.#selected) ? undefined : next;
    this.updateSelectionChrome();
    this.root.querySelector<HTMLElement>(`.grid-cell[data-coordinate="${coordinateKey(next)}"]`)?.scrollIntoView?.({ block: "nearest", inline: "nearest" });
  }

  private selectedCell(): PresentedCell | undefined {
    return this.#region?.cells.find((cell) => coordinateKey(cell.coordinate) === coordinateKey(this.#selected));
  }

  /**
   * The target a declared name currently holds, or `undefined` when the
   * snapshot does not declare exactly one name with that ID. Retargeting must
   * keep the name's kind, which a one-cell selection cannot supply on its own
   * (SPEC §13.4), so `set_name_target` reads it from here. An ambiguous ID
   * is reported as absent for the same reason `navigate` refuses it: there is
   * no one name whose kind to preserve.
   */
  private declaredNameTarget(id: string): NameTarget | undefined {
    const matches = this.#snapshot?.names.filter((name) => name.id === id) ?? [];
    return matches.length === 1 ? matches[0]?.target : undefined;
  }

  private requireSheet(): string {
    if (!this.#activeSheet) throw new Error("Open a workbook before editing");
    return this.#activeSheet;
  }

  private setBusy(busy: boolean, message?: string): void {
    this.byId<HTMLButtonElement>("cancel-work").disabled = !busy;
    if (message) this.setStatus(message, "warning");
  }

  private beginMutation(message: string): boolean {
    if (this.#mutationBusy) {
      this.setStatus(message, "warning");
      return false;
    }
    this.#mutationBusy = true;
    this.updateEditingState();
    return true;
  }

  private endMutation(): void {
    this.#mutationBusy = false;
    this.updateEditingState();
  }

  private setStatus(message: string, kind: "ok" | "warning" | "error"): void {
    const status = this.byId("status");
    status.textContent = message;
    status.className = `status-${kind}`;
    status.title = message;
  }

  private setError(error: unknown): void {
    const diagnostics = errorDiagnostics(error);
    const omitted = diagnosticsOmitted(error);
    if (diagnostics.length > 0 || omitted > 0) this.renderDiagnostics(diagnostics, { error: omitted });
    this.setStatus(error instanceof Error ? error.message : String(error), "error");
  }

  private byId<T extends HTMLElement = HTMLElement>(id: string): T {
    const element = this.root.querySelector<T>(`#${id}`);
    if (!element) throw new Error(`viewer shell is missing #${id}`);
    return element;
  }
}

function coordinateKey(coordinate: Coordinate): string {
  return `${coordinate.column}:${coordinate.row}`;
}

interface PaletteItem {
  group: string;
  label: string;
  detail?: string;
  run: () => void;
}

function mutedNote(text: string): HTMLElement {
  const note = document.createElement("p");
  note.className = "muted-note";
  note.textContent = text;
  return note;
}

function describeNameTarget(target: NameTarget, resolved?: { sheet: string; range: A1Range } | null): string {
  if ("Cell" in target) return `${target.Cell.sheet}!${formatCoordinate(target.Cell.coordinate)}`;
  if ("Range" in target) {
    return `${target.Range.sheet}!${formatCoordinate(target.Range.range.start)}:${formatCoordinate(target.Range.range.end)}`;
  }
  if (resolved) return `${resolved.sheet}!${formatCoordinate(resolved.range.start)}:${formatCoordinate(resolved.range.end)}`;
  return Object.keys(target)[0]?.replace(/([a-z])([A-Z])/g, "$1 $2").toLowerCase() ?? "target";
}

function sourceLineHeight(view: HTMLElement): number {
  const parsed = Number.parseFloat(getComputedStyle(view).lineHeight);
  return Number.isFinite(parsed) && parsed > 0 ? parsed : 20;
}

function sameCoordinate(left: Coordinate, right: Coordinate): boolean {
  return left.column === right.column && left.row === right.row;
}

function within(range: A1Range, coordinate: Coordinate): boolean {
  return coordinate.column >= range.start.column
    && coordinate.column <= range.end.column
    && coordinate.row >= range.start.row
    && coordinate.row <= range.end.row;
}

/**
 * Authored fills are shown exactly in every theme. When the workbook does not
 * also set a text color, pick a readable one so a light fill stays legible
 * under a dark theme's default text.
 */
function applyFillContrast(element: HTMLElement, properties: ResolvedStyle["properties"]): void {
  if (typeof properties.fill !== "string" || typeof properties.text_color === "string") return;
  const color = contrastingTextColor(properties.fill);
  if (color) element.style.color = color;
}

function numericValue(cell: PresentedCell): number | undefined {
  if (cell.calculated?.kind === "number") return cell.calculated.value;
  if (!cell.calculated && "Authored" in cell.source && cell.source.Authored.value.kind === "number") {
    return cell.source.Authored.value.value;
  }
  return undefined;
}

function formatSummaryNumber(value: number): string {
  const rounded = Math.round(value * 1e6) / 1e6;
  return rounded.toLocaleString("en-US", { maximumFractionDigits: 6 });
}

function nameTargetRange(target: NameTarget): { sheet: string; range: A1Range } | undefined {
  if ("Cell" in target) {
    return { sheet: target.Cell.sheet, range: { start: target.Cell.coordinate, end: target.Cell.coordinate } };
  }
  if ("Range" in target) return { sheet: target.Range.sheet, range: target.Range.range };
  return undefined;
}

function columnName(column: number): string {
  return formatCoordinate({ column, row: 1 }).replace(/1$/, "");
}

function inclusiveNumbers(start: number, end: number): number[] {
  const length = end - start + 1;
  return Array.from({ length }, (_, index) => start + index);
}

function sourceText(cell?: PresentedCell): string {
  if (!cell) return "";
  if ("VirtualFill" in cell.source) return cell.source.VirtualFill.formula;
  return authoredCellText(cell.source.Authored.value);
}

function cellTitle(cell: PresentedCell): string {
  const source = sourceText(cell);
  const calculated = cell.calculated ? formatPresentedCell(cell, "en-US") : "";
  const layer = "VirtualFill" in cell.source ? "Virtual fill" : "Authored";
  const styles = cell.style.layers.map((style) => style.id).join(", ") || "none";
  return `${semanticCellLabel(cell)}\n${layer} source: ${source || "(empty)"}\nCalculated: ${calculated || "(blank)"}\nStyle layers: ${styles}`;
}

function semanticCellLabel(cell: PresentedCell): string {
  if ("VirtualFill" in cell.source) return `Virtual formula ${cell.source.VirtualFill.formula}`;
  const value = cell.source.Authored.value;
  if (value.kind === "blank") return "Authored blank";
  if (value.kind === "text" && value.value === "") return "Authored empty text";
  return `Authored ${value.kind} ${authoredCellText(value)}`;
}

function cellSpan(cell?: PresentedCell): ByteSpan | undefined {
  if (!cell) return undefined;
  return ("VirtualFill" in cell.source
    ? cell.source.VirtualFill.fill_source_span
    : cell.source.Authored.source_span) ?? undefined;
}

function diagnosticSpan(diagnostic: Diagnostic): ByteSpan | undefined {
  return isSpan(diagnostic.primary.span) ? diagnostic.primary.span : undefined;
}

function isSpan(value: unknown): value is ByteSpan {
  return Boolean(
    value
      && typeof value === "object"
      && "start" in value
      && "end" in value
      && Number.isSafeInteger((value as ByteSpan).start)
      && Number.isSafeInteger((value as ByteSpan).end),
  );
}

function dedupeDiagnostics(diagnostics: Diagnostic[]): Diagnostic[] {
  const unique = new Map<string, Diagnostic>();
  for (const diagnostic of diagnostics) {
    const span = diagnosticSpan(diagnostic);
    const key = JSON.stringify([
      diagnostic.severity ?? "",
      diagnostic.code ?? "",
      diagnostic.message ?? "",
      span?.start ?? null,
      span?.end ?? null,
    ]);
    if (!unique.has(key)) unique.set(key, diagnostic);
  }
  return [...unique.values()];
}

function errorDiagnostics(error: unknown): Diagnostic[] {
  if (!error || typeof error !== "object" || !("diagnostics" in error)) return [];
  const diagnostics = error.diagnostics;
  return Array.isArray(diagnostics)
    ? diagnostics.filter((entry): entry is Diagnostic => Boolean(entry && typeof entry === "object"))
    : [];
}

/** Reads additive wire metadata without weakening the generated protocol types. */
function diagnosticsOmitted(value: unknown): number {
  if (!value || typeof value !== "object" || !("diagnostics_omitted" in value)) return 0;
  const omitted = value.diagnostics_omitted;
  return Number.isSafeInteger(omitted) && Number(omitted) > 0 ? Number(omitted) : 0;
}

function diagnosticOmissionEntries(omissions: DiagnosticOmissions): Array<[DiagnosticScope, number]> {
  return (Object.entries(omissions) as Array<[DiagnosticScope, number | undefined]>)
    .filter((entry): entry is [DiagnosticScope, number] => Number.isSafeInteger(entry[1]) && (entry[1] ?? 0) > 0);
}

function incompleteViewMessage(snapshot: WorkbookSnapshot, region: VisibleRegion): string | undefined {
  const support = snapshot.extension_support;
  const calculationComplete = support.calculation_complete && region.completeness.calculation_complete;
  const renderingComplete = support.rendering_complete && region.completeness.rendering_complete;
  if (calculationComplete && renderingComplete) return undefined;

  const required = snapshot.extension_declarations
    .filter((declaration) => declaration.availability === "unavailable_required")
    .map((declaration) => declaration.capability);
  const capability = required.length > 0 ? ` (${required.join(", ")})` : "";
  const unavailable = [
    !calculationComplete ? "calculated values" : undefined,
    !renderingComplete ? "complete rendering" : undefined,
  ].filter((value): value is string => Boolean(value));
  const reason = required.length > 0
    ? `required extension support is unavailable${capability}`
    : "workbook capabilities are incomplete";
  return `Incomplete workbook view: ${reason}; the viewer cannot provide ${unavailable.join(" or ")}.`;
}

function extensionOpenNotice(snapshot: WorkbookSnapshot): string | undefined {
  if (!snapshot.extension_support.valid) {
    return "with extension validation failures; the workbook remains editable for repair";
  }
  const optionalUnavailable = snapshot.extension_declarations.some(
    (declaration) => declaration.availability === "unavailable_optional",
  );
  const undeclaredInstance = snapshot.extension_instances.some(
    (instance) => instance.outcome === "skipped_undeclared",
  );
  const skippedUnavailable = snapshot.extension_instances.some(
    (instance) => instance.outcome === "skipped_unavailable",
  );
  const warnings = [
    optionalUnavailable ? "optional capability unavailable" : undefined,
    undeclaredInstance ? "undeclared instance skipped" : undefined,
    skippedUnavailable && !optionalUnavailable ? "unavailable instance skipped" : undefined,
  ].filter((value): value is string => Boolean(value));
  return warnings.length > 0
    ? `with extension warnings (${warnings.join("; ")}); calculation and rendering remain complete`
    : undefined;
}
