// SPDX-License-Identifier: AGPL-3.0-or-later
// Desk themes (castwright/castwright#167): pick one with live preview, import one from a file or
// a URL, export one, or make one with the token editor. The engine owns themes: it lists them,
// checks every one with `castwright_core::theme` (no remote URLs, no script, nothing that breaks
// out of a <style>), and turns a good one into a stylesheet of `--cw-*` variables. The desk only
// applies stylesheets the engine made, and checks them once more before it does.
//
// The choice is remembered per desk (localStorage), stylesheet and all, so the desk opens in its
// theme before it has an engine to ask.

import type { LayoutStore } from "./layout";

/** One theme as `themes.list` gives it. */
export interface ThemeListing {
  id: string;
  name: string;
  author?: string;
  version?: string;
  license?: string;
  description?: string;
  base?: string;
  builtin: boolean;
  valid: boolean;
  problems: string[];
}

export interface TokenInfo { table: Table; key: string; var: string }
export type Table = "colors" | "fonts" | "radii" | "spacing";

/** `themes.get`: a theme in full. `vars` and `stylesheet` are only there when it's valid. */
export interface ThemeFull extends ThemeListing {
  source: string | null;
  tokens: TokenInfo[];
  vars?: Record<string, string>;
  own?: Record<string, string>;
  css?: string | null;
  stylesheet?: string;
}

/** `themes.check`. */
export interface CheckResult { ok: boolean; problems: string[]; name?: string; exists?: boolean; stylesheet?: string }

/** The bit of the engine link themes need. */
export interface Remote {
  call<T = unknown>(method: string, params?: Record<string, unknown>): Promise<T>;
}

/** The theme a desk remembers. `id` is empty for "follow the system". */
export interface Chosen { id: string; stylesheet: string | null }

export const STORE_KEY = "castwright-desk-theme";
/** The biggest theme file the engine takes (`castwright_core::theme::MAX_FILE`). */
export const MAX_FILE = 64 * 1024;
export const EXTENSION = ".cwtheme.toml";

// ---- what a stylesheet may hold ----

const IMAGE_DATA = /^\s*["']?data:image\/(png|jpeg|jpg|gif|webp)[;,]/;
const BANNED = ["@import", "expression(", "javascript:", "vbscript:", "behavior:", "-moz-binding", "image-set(", "src("];

/** A second look at a stylesheet before the desk applies it: the same rules the engine's checker
 * enforces, so a stylesheet from anywhere else (an old cache, a confused engine) still can't
 * fetch from the network, run anything or close its <style>. */
export function safeStylesheet(css: string): boolean {
  if (css.length > 128 * 1024 || css.includes("<") || css.includes("\\")) return false;
  const lower = css.toLowerCase();
  for (const text of [lower, lower.replace(/\/\*[\s\S]*?(\*\/|$)/g, "")]) {
    if (BANNED.some((b) => text.includes(b))) return false;
    let at = text.indexOf("url(");
    while (at >= 0) {
      if (!IMAGE_DATA.test(text.slice(at + 4))) return false;
      at = text.indexOf("url(", at + 4);
    }
  }
  return true;
}

// ---- remembering the choice ----

export function loadChosen(store: LayoutStore): Chosen {
  try {
    const c = JSON.parse(store.getItem(STORE_KEY) || "null");
    if (c && typeof c.id === "string" && (c.stylesheet === null || typeof c.stylesheet === "string")) return c;
  } catch {
    // Not JSON: start over.
  }
  return { id: "", stylesheet: null };
}

export function saveChosen(store: LayoutStore, c: Chosen): void {
  if (!c.id) store.removeItem(STORE_KEY);
  else store.setItem(STORE_KEY, JSON.stringify(c));
}

// ---- ids and file names ----

/** A theme id the engine accepts (lowercase letters, digits, `-`, up to 40), from a file name,
 * a URL or a theme's name. */
export function themeId(from: string): string {
  let s = from.trim();
  try {
    if (/^[a-z]+:\/\//i.test(s)) s = decodeURIComponent(new URL(s).pathname.split("/").pop() ?? "");
  } catch {
    // Not a URL after all.
  }
  s = s.replace(/\.cwtheme\.toml$/i, "").replace(/\.toml$/i, "");
  return s.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "").slice(0, 40).replace(/-+$/, "");
}

// ---- bringing a theme in ----

export interface Incoming { id: string; text: string }

/** A dropped or chosen file, read as text if it's small enough to be a theme. */
export async function readThemeFile(file: { name: string; size: number; text(): Promise<string> }): Promise<Incoming> {
  if (!/\.toml$/i.test(file.name)) throw new Error(`${file.name} isn't a theme: theme files end in ${EXTENSION}`);
  if (file.size > MAX_FILE) throw new Error(`${file.name} is bigger than ${MAX_FILE / 1024} KiB, too big for a theme`);
  return { id: themeId(file.name), text: await file.text() };
}

/** A theme from the web. Only http(s), only as much as a theme can be; the engine checks it. */
export async function fetchTheme(url: string, get: typeof fetch = fetch): Promise<Incoming> {
  let u: URL;
  try { u = new URL(url.trim()); } catch { throw new Error("That isn't a web address."); }
  if (u.protocol !== "https:" && u.protocol !== "http:") throw new Error("Theme addresses start with https://.");
  let res: Response;
  try {
    res = await get(u.toString(), { credentials: "omit", redirect: "follow", cache: "no-store", referrerPolicy: "no-referrer" });
  } catch {
    throw new Error(`Couldn't fetch ${u.host}: it may be down, or not allow downloads from apps.`);
  }
  if (!res.ok) throw new Error(`${u.host} answered ${res.status}: no theme there.`);
  const size = Number(res.headers.get("content-length") ?? 0);
  if (size > MAX_FILE) throw new Error(`That file is bigger than ${MAX_FILE / 1024} KiB, too big for a theme.`);
  const text = await res.text();
  if (text.length > MAX_FILE) throw new Error(`That file is bigger than ${MAX_FILE / 1024} KiB, too big for a theme.`);
  return { id: themeId(u.toString()), text };
}

// ---- the editor's file ----

export interface Draft {
  id: string;
  name: string;
  author: string;
  version: string;
  license: string;
  description: string;
  base: "dark" | "light";
  css: string;
  /** Token values by table and key. Fonts as a comma-separated list. */
  tokens: Record<Table, Record<string, string>>;
}

/** A TOML basic string. */
export function tomlString(s: string): string {
  return '"' + s.replace(/[\\"\u0000-\u001f\u007f]/g, (c) => {
    if (c === "\\") return "\\\\";
    if (c === '"') return '\\"';
    if (c === "\n") return "\\n";
    if (c === "\t") return "\\t";
    return "\\u" + c.charCodeAt(0).toString(16).padStart(4, "0");
  }) + '"';
}

/** `"IBM Plex Sans", sans-serif` → `["IBM Plex Sans", "sans-serif"]`. */
export function fontList(stack: string): string[] {
  return stack.split(",").map((f) => f.trim().replace(/^["']|["']$/g, "").trim()).filter(Boolean);
}

/** The draft as a `.cwtheme.toml`. Empty token values are left out (the base supplies them). */
export function draftToToml(d: Draft): string {
  const lines = [
    `name = ${tomlString(d.name)}`,
    `author = ${tomlString(d.author)}`,
    `version = ${tomlString(d.version)}`,
    `license = ${tomlString(d.license)}`,
  ];
  if (d.description.trim()) lines.push(`description = ${tomlString(d.description)}`);
  lines.push(`base = ${tomlString(d.base)}`);
  if (d.css.trim()) lines.push(`css = ${tomlString(d.css.trim())}`);
  for (const table of ["colors", "fonts", "radii", "spacing"] as Table[]) {
    const entries = Object.entries(d.tokens[table] ?? {}).filter(([, v]) => v.trim());
    if (!entries.length) continue;
    lines.push("", `[${table}]`);
    for (const [k, v] of entries) {
      const value = table === "fonts" ? `[${fontList(v).map(tomlString).join(", ")}]` : tomlString(v.trim());
      lines.push(`${k} = ${value}`);
    }
  }
  return lines.join("\n") + "\n";
}

/** A draft to start the editor from: a theme's every value, under a new name unless it's a user
 * theme being edited in place. */
export function draftFrom(t: ThemeFull, copy: boolean): Draft {
  const tokens: Draft["tokens"] = { colors: {}, fonts: {}, radii: {}, spacing: {} };
  for (const k of t.tokens) {
    const v = t.vars?.[k.var] ?? "";
    tokens[k.table][k.key] = k.table === "fonts" ? fontList(v).join(", ") : v;
  }
  const name = copy ? `${t.name} copy` : t.name;
  return {
    id: copy ? themeId(name) : t.id,
    name,
    author: copy ? "" : t.author ?? "",
    version: copy ? "1.0.0" : t.version ?? "1.0.0",
    license: copy ? "CC-BY-4.0" : t.license ?? "CC-BY-4.0",
    description: copy ? "" : t.description ?? "",
    base: t.base === "light" ? "light" : "dark",
    css: t.css ?? "",
    tokens,
  };
}

// ---- the controller ----

/** Picks, previews and remembers the desk's theme. The page (`applyCss`) and storage are handed
 * in so tests can stand in for them. */
export class DeskThemes {
  chosen: Chosen;
  /** What's showing: the chosen theme, or one being previewed. */
  showing: Chosen;

  constructor(private store: LayoutStore, private applyCss: (css: string | null) => void) {
    this.chosen = loadChosen(store);
    this.showing = this.chosen;
    this.show(this.chosen);
  }

  private show(c: Chosen): boolean {
    if (c.stylesheet !== null && !safeStylesheet(c.stylesheet)) return false;
    this.showing = c;
    this.applyCss(c.stylesheet);
    return true;
  }

  async list(engine: Remote): Promise<ThemeListing[]> {
    return (await engine.call<{ themes: ThemeListing[] }>("themes.list")).themes;
  }

  async get(engine: Remote, id: string): Promise<ThemeFull> {
    return engine.call<ThemeFull>("themes.get", { id });
  }

  /** Show a theme without keeping it. `""` follows the system. */
  async preview(engine: Remote, id: string): Promise<void> {
    if (!id) { this.show({ id: "", stylesheet: null }); return; }
    const t = await this.get(engine, id);
    if (!t.valid || !t.stylesheet) throw new Error(`${t.name} can't be used: ${t.problems.join("; ")}`);
    this.previewStylesheet(id, t.stylesheet);
  }

  previewStylesheet(id: string, stylesheet: string): void {
    if (!this.show({ id, stylesheet })) throw new Error("That theme's stylesheet isn't safe to use.");
  }

  /** Keep what's showing. */
  keep(): void {
    this.chosen = this.showing;
    saveChosen(this.store, this.chosen);
  }

  /** Go back to the kept theme. */
  revert(): void {
    this.show(this.chosen);
  }

  /** On connecting, or when the engine says themes changed: pick up the kept theme's latest
   * version. If this engine doesn't have it, the remembered stylesheet stays. */
  async refresh(engine: Remote): Promise<void> {
    const id = this.chosen.id;
    if (!id) return;
    let t: ThemeFull;
    try { t = await this.get(engine, id); } catch { return; }
    if (!t.valid || !t.stylesheet || t.stylesheet === this.chosen.stylesheet) return;
    const next = { id, stylesheet: t.stylesheet };
    if (this.showing.id === id && this.showing.stylesheet === this.chosen.stylesheet) this.show(next);
    this.chosen = next;
    saveChosen(this.store, next);
  }

  /** Check a theme someone brought in, and preview it if it's good. The answer has the reasons
   * when it isn't. */
  async check(engine: Remote, t: Incoming): Promise<CheckResult> {
    if (!t.id) return { ok: false, problems: ["the theme needs a file name of letters and digits"] };
    const r = await engine.call<CheckResult>("themes.check", { id: t.id, text: t.text });
    if (r.ok && r.stylesheet) this.previewStylesheet(t.id, r.stylesheet);
    return r;
  }

  /** Save a checked theme on the engine and make it the desk's theme. */
  async install(engine: Remote, t: Incoming, replace: boolean): Promise<ThemeFull> {
    const saved = await engine.call<ThemeFull>("themes.install", { id: t.id, text: t.text, replace });
    if (saved.stylesheet) {
      this.previewStylesheet(saved.id, saved.stylesheet);
      this.keep();
    }
    return saved;
  }

  /** The file to export for a theme: its name and the text as written. */
  async exportFile(engine: Remote, id: string): Promise<{ name: string; text: string }> {
    const t = await this.get(engine, id);
    if (t.source === null) throw new Error(`${t.name} can't be read from the engine.`);
    return { name: `${t.id}${EXTENSION}`, text: t.source };
  }
}
