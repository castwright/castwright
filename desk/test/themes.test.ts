// SPDX-License-Identifier: AGPL-3.0-or-later
import { describe, expect, it } from "vitest";
import type { LayoutStore } from "../src/layout";
import {
  DeskThemes, STORE_KEY, draftFrom, draftToToml, fetchTheme, fontList, loadChosen, readThemeFile,
  safeStylesheet, themeId, tomlString, type Remote, type ThemeFull,
} from "../src/themes";
import { wellValue } from "../src/themes/editor";

const memory = (): LayoutStore & { data: Map<string, string> } => {
  const data = new Map<string, string>();
  return { data, getItem: (k) => data.get(k) ?? null, setItem: (k, v) => void data.set(k, v), removeItem: (k) => void data.delete(k) };
};

const DARK = ":root {\n  color-scheme: dark;\n  --cw-bg: #151517;\n}\n";
const LIGHT = ":root {\n  color-scheme: light;\n  --cw-bg: #f1f1f4;\n}\n";
const TOKENS = [
  { table: "colors", key: "bg", var: "--cw-bg" },
  { table: "fonts", key: "ui", var: "--cw-font" },
  { table: "radii", key: "panel", var: "--cw-radius" },
] as const;

const full = (id: string, extra: Partial<ThemeFull> = {}): ThemeFull => ({
  id, name: id[0].toUpperCase() + id.slice(1), builtin: id === "dark" || id === "light", valid: true, problems: [],
  base: "dark", source: `name = "${id}"\n`, tokens: [...TOKENS],
  vars: { "--cw-bg": "#151517", "--cw-font": "\"IBM Plex Sans\", sans-serif", "--cw-radius": "8px" },
  stylesheet: id === "light" ? LIGHT : DARK, ...extra,
});

/** A pretend engine: `themes` by id, and what `themes.check` should answer. */
function fakeEngine(themes: Record<string, ThemeFull>, check?: (id: string, text: string) => any) {
  const calls: [string, any][] = [];
  const e: Remote = {
    call: async <T,>(method: string, p: any = {}): Promise<T> => {
      calls.push([method, p]);
      switch (method) {
        case "themes.list": return { themes: Object.values(themes) } as T;
        case "themes.get":
          if (!themes[p.id]) throw new Error(`no theme \`${p.id}\``);
          return themes[p.id] as T;
        case "themes.check": return check!(p.id, p.text) as T;
        case "themes.install":
          if (themes[p.id] && !p.replace) throw new Error(`There's already a theme called \`${p.id}\``);
          themes[p.id] = full(p.id, { builtin: false, stylesheet: `:root { --cw-bg: ${p.id === "midnight" ? "#0b1020" : "#000"}; }` });
          return themes[p.id] as T;
      }
      throw new Error("no method");
    },
  };
  return { e, calls };
}

function setup(stored?: object) {
  const store = memory();
  if (stored) store.setItem(STORE_KEY, JSON.stringify(stored));
  const applied: (string | null)[] = [];
  const t = new DeskThemes(store, (css) => applied.push(css));
  return { store, applied, t };
}

describe("safeStylesheet", () => {
  it("passes what the engine makes", () => {
    expect(safeStylesheet(DARK)).toBe(true);
    expect(safeStylesheet(".brand { background: url(data:image/png;base64,iVBORw0KGgo=) }")).toBe(true);
  });
  it("refuses anything that fetches, runs or escapes, comments or not", () => {
    for (const bad of [
      "a { background: url(https://tracker.example/p.png) }",
      "a { background: url( 'http://x/y.png') }",
      "a { background: URL(//x/y) }",
      "@import 'https://x/y.css';",
      "@im/**/port 'x';",
      "a { b: url(data:image/svg+xml;utf8,<svg/>) }",
      "a { width: expression(alert(1)) }",
      "</style><script>alert(1)</script>",
      "a { content: '\\75 rl(x)' }",
      "a { background: image-set('x.png' 1x) }",
      "@font-face { src: url(https://x/f.woff2) }",
    ]) expect(safeStylesheet(bad), bad).toBe(false);
  });
});

describe("remembering", () => {
  it("puts the remembered theme on at once, before any engine answers", () => {
    const { applied, t } = setup({ id: "midnight", stylesheet: DARK });
    expect(applied).toEqual([DARK]);
    expect(t.chosen.id).toBe("midnight");
  });
  it("follows the system with nothing remembered, or with something broken or unsafe", () => {
    expect(setup().applied).toEqual([null]);
    const store = memory();
    store.setItem(STORE_KEY, "{not json");
    expect(loadChosen(store)).toEqual({ id: "", stylesheet: null });
    const bad = setup({ id: "x", stylesheet: "a { background: url(https://x/y) }" });
    expect(bad.applied).toEqual([]);
  });
});

describe("picking with live preview", () => {
  it("previews a theme, then keeps it or puts the old one back", async () => {
    const { e } = fakeEngine({ dark: full("dark"), light: full("light") });
    const { store, applied, t } = setup({ id: "dark", stylesheet: DARK });
    await t.preview(e, "light");
    expect(applied.at(-1)).toBe(LIGHT);
    t.revert();
    expect(applied.at(-1)).toBe(DARK);
    expect(JSON.parse(store.getItem(STORE_KEY)!).id).toBe("dark");
    await t.preview(e, "light");
    t.keep();
    expect(JSON.parse(store.getItem(STORE_KEY)!)).toEqual({ id: "light", stylesheet: LIGHT });
    await t.preview(e, "");
    t.keep();
    expect(applied.at(-1)).toBeNull();
    expect(store.getItem(STORE_KEY)).toBeNull();
  });
  it("won't preview a theme the engine lists as broken, and says why", async () => {
    const { e } = fakeEngine({ sneaky: full("sneaky", { valid: false, problems: ["`css`: `url(` may only hold a data:image"], stylesheet: undefined }) });
    const { t } = setup();
    await expect(t.preview(e, "sneaky")).rejects.toThrow("Sneaky can't be used: `css`: `url(` may only hold");
  });
  it("picks up a newer version of the kept theme, and keeps the old one if this engine lacks it", async () => {
    const { e } = fakeEngine({ midnight: full("midnight", { stylesheet: ":root { --cw-bg: #222; }" }) });
    const { store, applied, t } = setup({ id: "midnight", stylesheet: DARK });
    await t.refresh(e);
    expect(applied.at(-1)).toBe(":root { --cw-bg: #222; }");
    expect(JSON.parse(store.getItem(STORE_KEY)!).stylesheet).toBe(":root { --cw-bg: #222; }");
    const other = setup({ id: "elsewhere", stylesheet: DARK });
    await other.t.refresh(e);
    expect(other.applied).toEqual([DARK]);
  });
});

describe("importing", () => {
  it("previews a good theme after the engine's check, then installs and keeps it", async () => {
    const { e, calls } = fakeEngine({}, () => ({ ok: true, problems: [], name: "Midnight", exists: false, stylesheet: ":root{--cw-bg:#0b1020}" }));
    const { store, applied, t } = setup();
    const r = await t.check(e, { id: "midnight", text: "name = …" });
    expect(r.ok).toBe(true);
    expect(applied.at(-1)).toBe(":root{--cw-bg:#0b1020}");
    expect(store.getItem(STORE_KEY)).toBeNull(); // not kept until it's added
    await t.install(e, { id: "midnight", text: "name = …" }, false);
    expect(calls.at(-1)).toEqual(["themes.install", { id: "midnight", text: "name = …", replace: false }]);
    expect(JSON.parse(store.getItem(STORE_KEY)!).id).toBe("midnight");
  });
  it("hands back the engine's reasons for a bad theme and shows nothing", async () => {
    const why = ["`css`: `url(` may only hold a data:image/png, jpeg, gif or webp", "`colors.bg`: `nope` isn't a colour: use #hex, rgb(), hsl() or transparent"];
    const { e } = fakeEngine({}, () => ({ ok: false, problems: why }));
    const { applied, t } = setup();
    const r = await t.check(e, { id: "sneaky", text: "…" });
    expect(r).toEqual({ ok: false, problems: why });
    expect(applied).toEqual([null]);
  });
  it("won't apply a stylesheet that fails the desk's own look, whatever the engine says", async () => {
    const { e } = fakeEngine({}, () => ({ ok: true, problems: [], name: "X", stylesheet: "@import 'https://x/y.css';" }));
    const { applied, t } = setup();
    await expect(t.check(e, { id: "x", text: "…" })).rejects.toThrow("isn't safe");
    expect(applied).toEqual([null]);
  });
  it("reads a dropped file only if it's a theme-sized .toml", async () => {
    const f = (name: string, size: number) => ({ name, size, text: async () => "name = 'x'" });
    expect(await readThemeFile(f("Midnight Blue.cwtheme.toml", 100))).toEqual({ id: "midnight-blue", text: "name = 'x'" });
    await expect(readThemeFile(f("evil.js", 10))).rejects.toThrow("isn't a theme");
    await expect(readThemeFile(f("big.cwtheme.toml", 70_000))).rejects.toThrow("bigger than 64 KiB");
  });
  it("fetches only http(s), only theme-sized, and says what went wrong", async () => {
    const ok = (body: string, headers: Record<string, string> = {}) =>
      (async () => new Response(body, { status: 200, headers })) as unknown as typeof fetch;
    expect(await fetchTheme("https://raw.example/t/midnight.cwtheme.toml", ok("x"))).toEqual({ id: "midnight", text: "x" });
    await expect(fetchTheme("file:///etc/passwd", ok("x"))).rejects.toThrow("start with https://");
    await expect(fetchTheme("not a url", ok("x"))).rejects.toThrow("isn't a web address");
    await expect(fetchTheme("https://x.example/a.cwtheme.toml", ok("x", { "content-length": "999999" }))).rejects.toThrow("too big");
    await expect(fetchTheme("https://x.example/a.cwtheme.toml", ok("x".repeat(70_000)))).rejects.toThrow("too big");
    const missing = (async () => new Response("", { status: 404 })) as unknown as typeof fetch;
    await expect(fetchTheme("https://x.example/a.cwtheme.toml", missing)).rejects.toThrow("answered 404");
    const down = (async () => { throw new TypeError("Load failed"); }) as unknown as typeof fetch;
    await expect(fetchTheme("https://x.example/a.cwtheme.toml", down)).rejects.toThrow("Couldn't fetch x.example");
  });
});

describe("exporting", () => {
  it("exports the theme file as written, named by its id", async () => {
    const { e } = fakeEngine({ midnight: full("midnight") });
    const { t } = setup();
    expect(await t.exportFile(e, "midnight")).toEqual({ name: "midnight.cwtheme.toml", text: 'name = "midnight"\n' });
  });
});

describe("the editor's file", () => {
  it("makes ids the engine takes", () => {
    expect(themeId("Midnight Blue!")).toBe("midnight-blue");
    expect(themeId("https://x.example/themes/Neon%20Night.cwtheme.toml?raw=1")).toBe("neon-night");
    expect(themeId("--Ünïcode--")).toBe("n-code");
    expect(themeId("a".repeat(60))).toHaveLength(40);
  });
  it("writes TOML strings that can't break out", () => {
    expect(tomlString('say "hi"\\\n\u0001')).toBe('"say \\"hi\\"\\\\\\n\\u0001"');
  });
  it("turns font stacks into lists and back", () => {
    expect(fontList('"IBM Plex Sans", sans-serif')).toEqual(["IBM Plex Sans", "sans-serif"]);
    expect(fontList("Inter,, Arial ")).toEqual(["Inter", "Arial"]);
  });
  it("starts a copy from every value of a theme, and writes a .cwtheme.toml", () => {
    const d = draftFrom(full("dark", { css: ".brand { letter-spacing: .1em; }" }), true);
    expect(d.id).toBe("dark-copy");
    expect(d.tokens.fonts.ui).toBe("IBM Plex Sans, sans-serif");
    d.author = "Me";
    d.tokens.colors.bg = "#0b1020";
    d.tokens.radii.panel = "";
    expect(draftToToml(d)).toBe([
      'name = "Dark copy"', 'author = "Me"', 'version = "1.0.0"', 'license = "CC-BY-4.0"', 'base = "dark"',
      'css = ".brand { letter-spacing: .1em; }"',
      "", "[colors]", 'bg = "#0b1020"',
      "", "[fonts]", 'ui = ["IBM Plex Sans", "sans-serif"]',
      "",
    ].join("\n"));
  });
  it("edits a user theme in place under its own id", () => {
    const d = draftFrom(full("midnight", { author: "Someone", version: "2.0.0", license: "MIT" }), false);
    expect([d.id, d.name, d.author, d.version, d.license]).toEqual(["midnight", "Midnight", "Someone", "2.0.0", "MIT"]);
  });
  it("gives the colour well a value only for hex", () => {
    expect(wellValue("#ABC")).toBe("#aabbcc");
    expect(wellValue(" #0b1020 ")).toBe("#0b1020");
    expect(wellValue("rgb(1, 2, 3)")).toBeNull();
  });
});
