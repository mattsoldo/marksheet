import { describe, expect, it } from "vitest";
import { DEFAULT_PREFERENCES, loadPreferences, savePreferences } from "../src/preferences";

function memoryStorage(initial?: string) {
  const values = new Map<string, string>();
  if (initial !== undefined) values.set("marksheet.viewer.preferences", initial);
  return {
    getItem: (key: string) => values.get(key) ?? null,
    setItem: (key: string, value: string) => void values.set(key, value),
  };
}

describe("viewer preferences", () => {
  it("defaults to the light theme with split layout, library, and toolbar visible", () => {
    expect(loadPreferences(memoryStorage())).toEqual(DEFAULT_PREFERENCES);
    expect(DEFAULT_PREFERENCES).toMatchObject({ theme: "light", layout: "split", sidePanel: "library", sideOpen: true, toolbar: true });
  });

  it("round-trips saved preferences", () => {
    const storage = memoryStorage();
    const preferences = { theme: "nord", layout: "grid", sidePanel: "problems", sideOpen: false, toolbar: false, sourceWidth: 420 } as const;
    savePreferences(preferences, storage);
    expect(loadPreferences(storage)).toEqual(preferences);
  });

  it("ignores corrupt or unknown values field by field", () => {
    expect(loadPreferences(memoryStorage("{not json"))).toEqual(DEFAULT_PREFERENCES);
    expect(loadPreferences(memoryStorage(JSON.stringify({ theme: "neon", layout: "split", toolbar: false, sourceWidth: -4 }))))
      .toEqual({ ...DEFAULT_PREFERENCES, toolbar: false });
  });

  it("survives storage that throws", () => {
    const throwing = { getItem: () => { throw new Error("blocked"); }, setItem: () => { throw new Error("blocked"); } };
    expect(loadPreferences(throwing)).toEqual(DEFAULT_PREFERENCES);
    expect(() => savePreferences(DEFAULT_PREFERENCES, throwing)).not.toThrow();
  });
});
