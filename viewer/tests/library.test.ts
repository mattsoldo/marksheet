import { describe, expect, it } from "vitest";
import {
  MAX_RECENT_ENTRIES,
  MemoryRecentStore,
  describeOpenedAt,
  formatByteSize,
  groupRecents,
  recordRecent,
  type PersistedFileHandle,
  type RecentEntry,
} from "../src/library";

const bytes = (text: string) => new TextEncoder().encode(text);

function handle(name: string, identity: object): PersistedFileHandle {
  return {
    name,
    getFile: async () => ({ arrayBuffer: async () => new ArrayBuffer(0) }),
    createWritable: async () => ({ write: async () => {}, close: async () => {} }),
    isSameEntry: async (other) => (other as { identity?: object }).identity === identity,
    identity,
  } as PersistedFileHandle & { identity: object };
}

describe("recent workbook library", () => {
  it("replaces the entry for the same handle-less file name and keeps an exact copy", async () => {
    const store = new MemoryRecentStore();
    const source = bytes("first");
    const first = await recordRecent(store, { name: "a.ms", source, sheetCount: 1, now: 10 });
    source[0] = 0;
    const second = await recordRecent(store, { name: "a.ms", source: bytes("second"), sheetCount: 2, now: 20 });
    expect(second.id).toBe(first.id);
    const entries = await store.list();
    expect(entries).toHaveLength(1);
    expect(new TextDecoder().decode(entries[0]!.source)).toBe("second");
    expect(entries[0]).toMatchObject({ sheetCount: 2, openedAt: 20, size: 6 });
    expect(new TextDecoder().decode(first.source)).toBe("first");
  });

  it("distinguishes same-named linked files by handle identity", async () => {
    const store = new MemoryRecentStore();
    const one = {}, two = {};
    await recordRecent(store, { name: "budget.ms", source: bytes("1"), sheetCount: 1, handle: handle("budget.ms", one), now: 1 });
    await recordRecent(store, { name: "budget.ms", source: bytes("2"), sheetCount: 1, handle: handle("budget.ms", two), now: 2 });
    await recordRecent(store, { name: "budget.ms", source: bytes("3"), sheetCount: 1, handle: handle("budget.ms", one), now: 3 });
    const entries = await store.list();
    expect(entries.map((entry) => new TextDecoder().decode(entry.source))).toEqual(["3", "2"]);
  });

  it("keeps a handle-less copy separate from a linked file of the same name", async () => {
    const store = new MemoryRecentStore();
    await recordRecent(store, { name: "x.ms", source: bytes("linked"), sheetCount: 1, handle: handle("x.ms", {}), now: 1 });
    await recordRecent(store, { name: "x.ms", source: bytes("copy"), sheetCount: 1, now: 2 });
    expect(await store.list()).toHaveLength(2);
  });

  it(`trims the library to ${MAX_RECENT_ENTRIES} most recent entries`, async () => {
    const store = new MemoryRecentStore();
    for (let index = 0; index < MAX_RECENT_ENTRIES + 3; index += 1) {
      await recordRecent(store, { name: `f${index}.csv`, source: bytes("a"), sheetCount: 1, now: index });
    }
    const entries = await store.list();
    expect(entries).toHaveLength(MAX_RECENT_ENTRIES);
    expect(entries[0]?.name).toBe(`f${MAX_RECENT_ENTRIES + 2}.csv`);
    expect(entries.some((entry) => entry.name === "f0.csv")).toBe(false);
  });

  it("groups entries by local calendar day", () => {
    const now = new Date(2026, 9, 10, 15, 0).getTime();
    const at = (day: number, hour = 9) => new Date(2026, 9, day, hour).getTime();
    const entry = (name: string, openedAt: number): RecentEntry => ({ id: name, name, openedAt, size: 0, sheetCount: 1, source: bytes("") });
    const groups = groupRecents([
      entry("old", at(1)), entry("today", at(10)), entry("yesterday", at(9, 23)), entry("week", at(5)),
    ], now);
    expect(groups.map((group) => [group.group, group.entries.map((item) => item.name)])).toEqual([
      ["Today", ["today"]],
      ["Yesterday", ["yesterday"]],
      ["Previous 7 days", ["week"]],
      ["Older", ["old"]],
    ]);
  });

  it("describes times and sizes compactly", () => {
    const now = 1_000_000_000;
    expect(describeOpenedAt(now - 5_000, now)).toBe("just now");
    expect(describeOpenedAt(now - 5 * 60_000, now)).toBe("5 min ago");
    expect(describeOpenedAt(now - 3 * 3_600_000, now)).toBe("3 hr ago");
    expect(formatByteSize(512)).toBe("512 B");
    expect(formatByteSize(1126)).toBe("1.1 KB");
    expect(formatByteSize(5 * 1024 * 1024)).toBe("5.0 MB");
  });
});
