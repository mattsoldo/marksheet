import type { LocalFileHandleLike } from "./local-file";

/**
 * A recently opened workbook. `source` is the exact byte snapshot taken when
 * the workbook was last opened or saved here, so it can always be reopened even
 * when the browser cannot grant access to the original file again. `handle`
 * is present only where the browser can persist a File System Access handle.
 */
export interface RecentEntry {
  id: string;
  name: string;
  openedAt: number;
  size: number;
  sheetCount: number;
  source: Uint8Array;
  handle?: PersistedFileHandle;
}

export interface PersistedFileHandle extends LocalFileHandleLike {
  name: string;
  isSameEntry?(other: unknown): Promise<boolean>;
  queryPermission?(descriptor: { mode: "read" | "readwrite" }): Promise<PermissionState>;
  requestPermission?(descriptor: { mode: "read" | "readwrite" }): Promise<PermissionState>;
}

export interface RecordRecentInput {
  name: string;
  source: Uint8Array;
  sheetCount: number;
  handle?: PersistedFileHandle;
  now?: number;
}

export interface RecentStore {
  list(): Promise<RecentEntry[]>;
  put(entry: RecentEntry): Promise<void>;
  remove(id: string): Promise<void>;
}

/** The library keeps at most this many recent workbooks. */
export const MAX_RECENT_ENTRIES = 25;

export class MemoryRecentStore implements RecentStore {
  readonly #entries = new Map<string, RecentEntry>();

  async list(): Promise<RecentEntry[]> {
    return sortRecents([...this.#entries.values()]);
  }

  async put(entry: RecentEntry): Promise<void> {
    this.#entries.set(entry.id, entry);
  }

  async remove(id: string): Promise<void> {
    this.#entries.delete(id);
  }
}

const DATABASE = "marksheet-viewer";
const STORE = "recent";

/** Browser-local recents. Nothing here leaves the device. */
export class IndexedDbRecentStore implements RecentStore {
  #database: Promise<IDBDatabase> | undefined;

  constructor(private readonly factory: IDBFactory = indexedDB) {}

  async list(): Promise<RecentEntry[]> {
    const entries = await this.request<RecentEntry[]>("readonly", (store) => store.getAll());
    return sortRecents(entries);
  }

  async put(entry: RecentEntry): Promise<void> {
    try {
      await this.request("readwrite", (store) => store.put(entry));
    } catch (error) {
      // Some browsers can open files through a handle but cannot clone it into
      // storage; keep the byte snapshot rather than losing the entry.
      if (!entry.handle || (error as DOMException).name !== "DataCloneError") throw error;
      const { handle: _handle, ...withoutHandle } = entry;
      await this.request("readwrite", (store) => store.put(withoutHandle));
    }
  }

  async remove(id: string): Promise<void> {
    await this.request("readwrite", (store) => store.delete(id));
  }

  private database(): Promise<IDBDatabase> {
    this.#database ??= new Promise((resolve, reject) => {
      const open = this.factory.open(DATABASE, 1);
      open.onupgradeneeded = () => {
        if (!open.result.objectStoreNames.contains(STORE)) open.result.createObjectStore(STORE, { keyPath: "id" });
      };
      open.onsuccess = () => resolve(open.result);
      open.onerror = () => reject(open.error ?? new Error("could not open recent workbook storage"));
    });
    return this.#database;
  }

  private async request<T>(mode: IDBTransactionMode, run: (store: IDBObjectStore) => IDBRequest): Promise<T> {
    const database = await this.database();
    return new Promise<T>((resolve, reject) => {
      const transaction = database.transaction(STORE, mode);
      const request = run(transaction.objectStore(STORE));
      transaction.oncomplete = () => resolve(request.result as T);
      transaction.onerror = () => reject(transaction.error ?? request.error);
      transaction.onabort = () => reject(transaction.error ?? new Error("recent workbook storage aborted"));
    });
  }
}

/**
 * Records an open or save, replacing the entry for the same file and trimming
 * the list to `MAX_RECENT_ENTRIES`. Files are the same when their handles say
 * so; handle-less files are matched by name.
 */
export async function recordRecent(store: RecentStore, input: RecordRecentInput): Promise<RecentEntry> {
  const existing = await store.list();
  let match: RecentEntry | undefined;
  for (const entry of existing) {
    if (await sameFile(entry, input)) {
      match = entry;
      break;
    }
  }
  const entry: RecentEntry = {
    id: match?.id ?? newRecentId(input.name),
    name: input.name,
    openedAt: input.now ?? Date.now(),
    size: input.source.byteLength,
    sheetCount: input.sheetCount,
    source: input.source.slice(),
    ...(input.handle ? { handle: input.handle } : match?.handle ? { handle: match.handle } : {}),
  };
  await store.put(entry);
  const overflow = sortRecents([...existing.filter((candidate) => candidate.id !== entry.id), entry])
    .slice(MAX_RECENT_ENTRIES);
  for (const stale of overflow) await store.remove(stale.id);
  return entry;
}

async function sameFile(entry: RecentEntry, input: RecordRecentInput): Promise<boolean> {
  if (entry.handle && input.handle) {
    if (entry.handle.isSameEntry && input.handle.isSameEntry) {
      try {
        return await entry.handle.isSameEntry(input.handle);
      } catch {
        return false;
      }
    }
    return entry.handle === input.handle;
  }
  return !entry.handle && !input.handle && entry.name === input.name;
}

function newRecentId(name: string): string {
  const random = typeof crypto !== "undefined" && "randomUUID" in crypto
    ? crypto.randomUUID()
    : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
  return `${name}:${random}`;
}

function sortRecents(entries: RecentEntry[]): RecentEntry[] {
  return entries.sort((left, right) => right.openedAt - left.openedAt);
}

export type RecentGroup = "Today" | "Yesterday" | "Previous 7 days" | "Older";

/** Groups recents by local calendar day relative to `now`. */
export function groupRecents(entries: RecentEntry[], now: number): Array<{ group: RecentGroup; entries: RecentEntry[] }> {
  const startOfToday = new Date(now);
  startOfToday.setHours(0, 0, 0, 0);
  const today = startOfToday.getTime();
  const day = 24 * 60 * 60 * 1000;
  const groups = new Map<RecentGroup, RecentEntry[]>();
  for (const entry of sortRecents([...entries])) {
    const group: RecentGroup = entry.openedAt >= today
      ? "Today"
      : entry.openedAt >= today - day
        ? "Yesterday"
        : entry.openedAt >= today - 7 * day
          ? "Previous 7 days"
          : "Older";
    groups.set(group, [...(groups.get(group) ?? []), entry]);
  }
  return [...groups.entries()].map(([group, grouped]) => ({ group, entries: grouped }));
}

/** Short relative time such as "just now", "5 min ago", "3 hr ago", or a date. */
export function describeOpenedAt(openedAt: number, now: number, locale = "en-US"): string {
  const seconds = Math.max(0, Math.round((now - openedAt) / 1000));
  if (seconds < 60) return "just now";
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) return `${minutes} min ago`;
  const hours = Math.round(minutes / 60);
  if (hours < 24) return `${hours} hr ago`;
  return new Date(openedAt).toLocaleDateString(locale, { month: "short", day: "numeric" });
}

export function formatByteSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}
