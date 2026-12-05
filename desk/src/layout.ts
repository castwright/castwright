// SPDX-License-Identifier: AGPL-3.0-or-later
// The dock layout: the default one, and the saved one per engine. Layouts move to the engine,
// per rig profile, once profiles land (§2.20); until then they live on this machine.

import type { DockviewApi, SerializedDockview } from "dockview-core";
import { isUrlDockParams, URL_DOCK } from "./urldock";

/** The built-in panels, by dockview component name. */
export const PANELS = {
  preview: "Program",
  scenes: "Scenes",
  mixer: "Mixer",
  sources: "Sources",
  destinations: "Destinations",
  stats: "Stats",
  editor: "Scene editor",
} as const;
export type PanelId = keyof typeof PANELS;

export interface LayoutStore {
  getItem(k: string): string | null;
  setItem(k: string, v: string): void;
  removeItem(k: string): void;
}

const key = (engineUrl: string) => `castwright-desk-layout:${engineUrl}`;

/** Whether `v` looks like a saved dockview layout. */
export function isLayout(v: unknown): v is SerializedDockview {
  return !!v && typeof v === "object" && "grid" in v && "panels" in v && !!v.grid && !!v.panels;
}

export function loadLayout(store: LayoutStore, engineUrl: string): SerializedDockview | null {
  try {
    const v: unknown = JSON.parse(store.getItem(key(engineUrl)) || "null");
    return isLayout(v) ? v : null;
  } catch {
    return null;
  }
}

export function saveLayout(store: LayoutStore, engineUrl: string, layout: SerializedDockview): void {
  store.setItem(key(engineUrl), JSON.stringify(layout));
}

export function forgetLayout(store: LayoutStore, engineUrl: string): void {
  store.removeItem(key(engineUrl));
}

/** Program and mixer down the left, scenes and health on the right: the OBS shape, sized for
 * the bench's small display. */
export function defaultLayout(api: DockviewApi): void {
  api.clear();
  const add = (id: PanelId, position?: Parameters<DockviewApi["addPanel"]>[0]["position"]) =>
    api.addPanel({ id, component: id, title: PANELS[id], position });
  add("preview");
  add("editor", { referencePanel: "preview", direction: "within" });
  add("scenes", { referencePanel: "preview", direction: "right" });
  add("mixer", { referencePanel: "preview", direction: "below" });
  add("destinations", { referencePanel: "scenes", direction: "below" });
  add("sources", { referencePanel: "destinations", direction: "within" });
  add("stats", { referencePanel: "destinations", direction: "within" });
  api.getPanel("destinations")?.api.setActive();
  api.getPanel("preview")?.api.setActive();
  api.getPanel("preview")?.group.api.setSize({ width: Math.round(api.width * 0.62) });
  api.getPanel("preview")?.group.api.setSize({ height: Math.round(api.height * 0.6) });
}

/** Whether this desk can show every panel in `layout`: built-in ones, and URL docks with a web
 * address. */
export function fits(layout: SerializedDockview): boolean {
  return Object.values(layout.panels).every((p) => {
    const panel = p as { contentComponent?: string; params?: unknown };
    const c = panel.contentComponent ?? "";
    return c === URL_DOCK ? isUrlDockParams(panel.params) : c in PANELS;
  });
}

/** Restores `saved`, or the default when there's none or it doesn't fit these panels (an old
 * layout naming a panel this desk doesn't have). Returns whether the saved one was used. */
export function restoreLayout(api: DockviewApi, saved: SerializedDockview | null): boolean {
  if (saved) {
    if (fits(saved)) {
      try {
        api.fromJSON(saved);
        return true;
      } catch {
        // fall through to the default
      }
    }
  }
  defaultLayout(api);
  return false;
}
