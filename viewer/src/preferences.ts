/** Per-browser viewer layout preferences. Storage failures fall back to defaults. */
export const THEMES = ["light", "dark", "solar", "nord"] as const;
export type Theme = (typeof THEMES)[number];
export type Layout = "grid" | "split" | "source";
export type SidePanel = "library" | "outline" | "problems";

export interface ViewerPreferences {
  theme: Theme;
  layout: Layout;
  sidePanel: SidePanel;
  sideOpen: boolean;
  toolbar: boolean;
  /** Source pane width in CSS pixels; `null` uses the responsive default. */
  sourceWidth: number | null;
}

export const DEFAULT_PREFERENCES: ViewerPreferences = {
  theme: "light",
  layout: "split",
  sidePanel: "library",
  sideOpen: true,
  toolbar: true,
  sourceWidth: null,
};

const KEY = "marksheet.viewer.preferences";

export function loadPreferences(storage: Pick<Storage, "getItem"> | undefined = safeStorage()): ViewerPreferences {
  try {
    const raw = storage?.getItem(KEY);
    if (!raw) return { ...DEFAULT_PREFERENCES };
    const parsed = JSON.parse(raw) as Partial<Record<keyof ViewerPreferences, unknown>>;
    return {
      theme: THEMES.includes(parsed.theme as Theme) ? (parsed.theme as Theme) : DEFAULT_PREFERENCES.theme,
      layout: parsed.layout === "grid" || parsed.layout === "split" || parsed.layout === "source"
        ? parsed.layout
        : DEFAULT_PREFERENCES.layout,
      sidePanel: parsed.sidePanel === "library" || parsed.sidePanel === "outline" || parsed.sidePanel === "problems"
        ? parsed.sidePanel
        : DEFAULT_PREFERENCES.sidePanel,
      sideOpen: typeof parsed.sideOpen === "boolean" ? parsed.sideOpen : DEFAULT_PREFERENCES.sideOpen,
      toolbar: typeof parsed.toolbar === "boolean" ? parsed.toolbar : DEFAULT_PREFERENCES.toolbar,
      sourceWidth: typeof parsed.sourceWidth === "number" && Number.isFinite(parsed.sourceWidth) && parsed.sourceWidth > 0
        ? parsed.sourceWidth
        : null,
    };
  } catch {
    return { ...DEFAULT_PREFERENCES };
  }
}

export function savePreferences(
  preferences: ViewerPreferences,
  storage: Pick<Storage, "setItem"> | undefined = safeStorage(),
): void {
  try {
    storage?.setItem(KEY, JSON.stringify(preferences));
  } catch {
    // Private windows and blocked storage keep the in-memory preferences only.
  }
}

function safeStorage(): Storage | undefined {
  try {
    return typeof localStorage === "undefined" ? undefined : localStorage;
  } catch {
    return undefined;
  }
}
