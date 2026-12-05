// SPDX-License-Identifier: AGPL-3.0-or-later
// URL docks (§2.14, B.2): the pure parts. A URL dock is a dockview panel of component `url`
// whose params carry the page's URL; its title is the panel's title. Both go in the saved
// layout like any other panel, so a profile's layout brings its docks back.

import type { SerializedDockview } from "dockview-core";

/** The dockview component name of a URL dock. */
export const URL_DOCK = "url";

export interface UrlDockParams {
  url: string;
}

/** A dock's URL: http or https only, and a bare host gets `https://`. Null if it isn't one.
 * The shell checks again (`docks::dock_url`). */
export function dockUrl(input: string): string | null {
  const s = input.trim();
  if (!s) return null;
  let u: URL;
  try {
    u = new URL(s);
  } catch {
    if (s.includes("://")) return null;
    try {
      u = new URL("https://" + s);
    } catch {
      return null;
    }
  }
  if ((u.protocol !== "http:" && u.protocol !== "https:") || !u.hostname) return null;
  return u.href;
}

/** A title for a dock whose user gave none: the page's host. */
export function defaultTitle(url: string): string {
  try {
    return new URL(url).host || url;
  } catch {
    return url;
  }
}

/** A new dock's panel id, which is also its webview label in the shell. */
export function newDockId(random: () => number = Math.random): string {
  let s = "";
  for (let i = 0; i < 8; i++) s += Math.floor(random() * 36).toString(36);
  return "url-" + s;
}

export function isUrlDockParams(p: unknown): p is UrlDockParams {
  return !!p && typeof p === "object" && typeof (p as UrlDockParams).url === "string" && dockUrl((p as UrlDockParams).url) !== null;
}

/** The URL docks in a saved layout, by panel id. */
export function urlDocks(layout: SerializedDockview): { id: string; url: string; title: string }[] {
  const out: { id: string; url: string; title: string }[] = [];
  for (const [id, p] of Object.entries(layout.panels)) {
    const panel = p as { contentComponent?: string; params?: unknown; title?: string };
    if (panel.contentComponent === URL_DOCK && isUrlDockParams(panel.params)) {
      out.push({ id, url: panel.params.url, title: panel.title ?? defaultTitle(panel.params.url) });
    }
  }
  return out;
}

export interface Rect {
  left: number;
  top: number;
  width: number;
  height: number;
}

/** What hides a docked dock: anything the native webview would cover or can't follow. */
export interface Hiders {
  /** Its tab isn't the one showing. */
  hidden: boolean;
  /** It's in a window of its own. */
  popped: boolean;
  /** A dialog is open over the desk (a native webview would sit on top of it). */
  covered: boolean;
  /** A tab is being dragged (the webview would swallow the drop). */
  dragging: boolean;
}

export interface Placement {
  x: number;
  y: number;
  w: number;
  h: number;
  show: boolean;
}

/** Where the shell puts the dock's webview: over its slot, in whole pixels, or hidden. */
export function placement(r: Rect | null, h: Hiders): Placement {
  const show = !!r && r.width >= 1 && r.height >= 1 && !h.hidden && !h.popped && !h.covered && !h.dragging;
  if (!show || !r) return { x: 0, y: 0, w: 0, h: 0, show: false };
  const x = Math.round(r.left);
  const y = Math.round(r.top);
  return { x, y, w: Math.round(r.left + r.width) - x, h: Math.round(r.top + r.height) - y, show: true };
}

/** Same placement, so there's no need to tell the shell again. */
export const samePlacement = (a: Placement | null, b: Placement): boolean =>
  !!a && a.show === b.show && (!b.show || (a.x === b.x && a.y === b.y && a.w === b.w && a.h === b.h));
