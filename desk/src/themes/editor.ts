// SPDX-License-Identifier: AGPL-3.0-or-later
// The token editor: colours, fonts, radii and spacing, previewed live as they change and saved
// on the engine as a user theme. Every preview goes through the engine's checker first, so what
// the editor shows is exactly what the theme file will do, and a value the checker refuses is
// explained rather than applied.

import { el } from "../panels";
import { draftToToml, themeId, type DeskThemes, type Draft, type Remote, type Table } from "../themes";

const PREVIEW_DELAY_MS = 250;
const HEX6 = /^#[0-9a-f]{6}$/i;
const HEX3 = /^#[0-9a-f]{3}$/i;

/** `#abc` → `#aabbcc`, for the colour well; anything else has no well value. */
export function wellValue(v: string): string | null {
  const s = v.trim();
  if (HEX6.test(s)) return s.toLowerCase();
  if (HEX3.test(s)) return ("#" + [...s.slice(1)].map((c) => c + c).join("")).toLowerCase();
  return null;
}

const TABLES: { table: Table; title: string; hint: string }[] = [
  { table: "colors", title: "Colours", hint: "#hex, rgb(), hsl() or transparent" },
  { table: "fonts", title: "Fonts", hint: "Installed fonts, comma-separated, ending in a generic one such as sans-serif" },
  { table: "radii", title: "Corners", hint: "px up to 64, or rem / em up to 4" },
  { table: "spacing", title: "Spacing", hint: "px up to 64, or rem / em up to 4" },
];

export interface EditorDone {
  done(id: string): void | Promise<void>;
  back(): void;
}

export function openEditor(card: HTMLElement, themes: DeskThemes, engine: Remote, draft: Draft, inPlace: boolean, on: EditorDone): void {
  let idTouched = inPlace;
  let timer: ReturnType<typeof setTimeout> | null = null;
  let seq = 0;
  const problems = el("div", "theme-problems-box");
  problems.setAttribute("role", "status");

  const field = (label: string, input: HTMLElement) => {
    const l = el("label", "theme-field");
    l.append(el("span", undefined, label), input);
    return l;
  };
  const text = (value: string, onInput: (v: string) => void, placeholder = "") => {
    const i = el("input");
    i.value = value;
    i.placeholder = placeholder;
    i.autocomplete = "off";
    i.spellcheck = false;
    i.oninput = () => { onInput(i.value); changed(); };
    return i;
  };

  const name = text(draft.name, (v) => {
    draft.name = v;
    if (!idTouched) { draft.id = themeId(v); id.value = draft.id; }
  });
  const id = text(draft.id, (v) => { draft.id = v.trim(); idTouched = true; });
  id.readOnly = inPlace;
  const base = el("select");
  for (const b of ["dark", "light"]) {
    const o = el("option", undefined, b === "dark" ? "Dark" : "Light");
    o.value = b;
    base.append(o);
  }
  base.value = draft.base;
  base.onchange = () => { draft.base = base.value as Draft["base"]; changed(); };
  const meta = el("div", "theme-grid");
  meta.append(
    field("Name", name),
    field("File name", id),
    field("Author", text(draft.author, (v) => { draft.author = v; }, "Your name")),
    field("Version", text(draft.version, (v) => { draft.version = v; })),
    field("Licence", text(draft.license, (v) => { draft.license = v; }, "CC-BY-4.0")),
    field("Page controls", base),
    field("Description", text(draft.description, (v) => { draft.description = v; }, "Optional")),
  );

  const sections = TABLES.map(({ table, title, hint }) => {
    const s = el("section", "theme-tokens");
    s.append(el("h2", undefined, title), el("p", "theme-hint", hint));
    const grid = el("div", "theme-grid");
    for (const [key, value] of Object.entries(draft.tokens[table])) {
      const input = text(value, (v) => {
        draft.tokens[table][key] = v;
        if (well) { const w = wellValue(v); if (w) well.value = w; }
      });
      let well: HTMLInputElement | null = null;
      const wrap = el("div", "theme-value");
      if (table === "colors") {
        well = el("input");
        well.type = "color";
        well.value = wellValue(value) ?? "#000000";
        well.title = `Pick ${key}`;
        const w = well;
        w.oninput = () => { input.value = w.value; draft.tokens[table][key] = w.value; changed(); };
        wrap.append(w);
      }
      wrap.append(input);
      grid.append(field(key, wrap));
    }
    s.append(grid);
    return s;
  });

  const css = el("textarea");
  css.value = draft.css;
  css.rows = 5;
  css.spellcheck = false;
  css.oninput = () => { draft.css = css.value; changed(); };
  const extra = el("details", "theme-tokens");
  extra.append(el("summary", undefined, "Extra CSS (optional)"),
    el("p", "theme-hint", "Styling only: no @import, no web addresses, images only as data:image/…"), css);

  const save = el("button", "primary", inPlace ? "Save" : "Save as a new theme");
  const back = el("button", undefined, "Back");
  back.onclick = () => { if (timer) clearTimeout(timer); on.back(); };
  const foot = el("div", "theme-foot");
  foot.append(save, back);

  const install = async (replace: boolean) => {
    if (timer) clearTimeout(timer);
    save.disabled = true;
    try {
      await themes.install(engine, { id: draft.id, text: draftToToml(draft) }, replace);
      await on.done(draft.id);
    } catch (e) {
      const msg = e instanceof Error ? e.message : String(e);
      problems.replaceChildren(el("div", "error", msg));
      if (msg.startsWith("There's already a theme")) {
        const again = el("button", undefined, `Replace “${draft.id}”`);
        again.onclick = () => void install(true);
        problems.append(again);
      }
    } finally {
      save.disabled = false;
    }
  };
  save.onclick = () => void install(inPlace);

  async function preview() {
    const mine = ++seq;
    try {
      const r = await themes.check(engine, { id: draft.id, text: draftToToml(draft) });
      if (mine !== seq) return;
      if (r.ok) problems.replaceChildren();
      else {
        const ul = el("ul", "theme-problems");
        ul.append(...r.problems.map((p) => el("li", undefined, p)));
        problems.replaceChildren(el("div", "error", "Not previewed until this is fixed:"), ul);
      }
      save.disabled = !r.ok;
    } catch (e) {
      if (mine === seq) problems.replaceChildren(el("div", "error", e instanceof Error ? e.message : String(e)));
    }
  }
  function changed() {
    if (timer) clearTimeout(timer);
    timer = setTimeout(() => { timer = null; void preview(); }, PREVIEW_DELAY_MS);
  }

  const body = el("div", "theme-editor");
  body.append(meta, ...sections, extra);
  card.replaceChildren(el("h1", undefined, inPlace ? `Edit ${draft.name}` : "New theme"), body, problems, foot);
  name.focus();
  void preview();
}
