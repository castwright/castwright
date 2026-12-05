// SPDX-License-Identifier: AGPL-3.0-or-later
// The theme dialog: pick a theme (each one previews as it's picked), add one from a file or a
// web address, export one, or open the token editor. Cancel puts back the theme the desk had.

import "./themes.css";
import { invoke } from "@tauri-apps/api/core";
import { inTauri } from "../connection";
import { el } from "../panels";
import { draftFrom, fetchTheme, readThemeFile, type DeskThemes, type Incoming, type Remote, type ThemeListing } from "../themes";
import { openEditor } from "./editor";

/** Saves an exported theme where people look for downloads; says where. */
export async function saveFile(name: string, text: string): Promise<string> {
  if (inTauri()) return `Saved to ${await invoke<string>("theme_export", { fileName: name, text })}`;
  const a = el("a");
  a.href = URL.createObjectURL(new Blob([text], { type: "text/plain" }));
  a.download = name;
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 10_000);
  return `Downloaded ${name}`;
}

const say = (e: unknown) => (e instanceof Error ? e.message : String(e));

/** The dialog's own overlay, made the first time it's asked for. The desk watches it so URL
 * docks (native webviews, drawn over the page) are covered while it's open. */
export function frame(): { overlay: HTMLElement; card: HTMLElement } {
  let overlay = document.getElementById("themes");
  if (!overlay) {
    overlay = el("div", "overlay");
    overlay.id = "themes";
    overlay.hidden = true;
    overlay.append(el("div", "card themes-card"));
    document.body.append(overlay);
  }
  return { overlay, card: overlay.firstElementChild as HTMLElement };
}

export function openThemes(themes: DeskThemes, engine: Remote | null): void {
  const { overlay, card } = frame();
  let picked = themes.chosen.id;
  let listing: ThemeListing[] = [];
  const close = (keep: boolean) => {
    if (keep) themes.keep(); else themes.revert();
    overlay.hidden = true;
    overlay.onkeydown = null;
  };

  const list = el("div", "theme-list");
  list.setAttribute("role", "radiogroup");
  list.setAttribute("aria-label", "Themes");
  const status = el("div", "theme-status");
  status.setAttribute("role", "status");
  const note = (text: string, bad = false) => {
    status.textContent = text;
    status.classList.toggle("bad", bad);
  };

  const exportBtn = el("button", undefined, "Export…");
  const copyBtn = el("button", undefined, "Edit a copy…");
  const editBtn = el("button", undefined, "Edit…");
  const pickedTheme = () => listing.find((t) => t.id === picked);
  const syncButtons = () => {
    const t = pickedTheme();
    exportBtn.disabled = copyBtn.disabled = !engine || !t?.valid;
    editBtn.disabled = !engine || !t?.valid || t.builtin;
  };

  const row = (id: string, name: string, meta: string, problems: string[] = []) => {
    const b = el("button", "theme-item");
    b.setAttribute("role", "radio");
    b.setAttribute("aria-checked", String(id === picked));
    b.dataset.id = id;
    b.append(el("span", "theme-name", name), el("span", "theme-meta", meta));
    if (problems.length) {
      b.disabled = true;
      b.append(el("span", "theme-why", "Can't be used: " + problems.join("; ")));
    }
    b.onclick = async () => {
      picked = id;
      for (const x of list.querySelectorAll<HTMLElement>(".theme-item")) x.setAttribute("aria-checked", String(x.dataset.id === id));
      syncButtons();
      note("");
      try { await themes.preview(engine!, id); } catch (e) { note(say(e), true); }
    };
    return b;
  };

  const render = () => {
    const rows = [row("", "System", "Light or dark, as your computer is set")];
    for (const t of listing) {
      const meta = [t.builtin ? "Built in" : t.author ? `by ${t.author}` : "", t.base ?? ""].filter(Boolean).join(" · ");
      rows.push(row(t.id, t.name, meta, t.valid ? [] : t.problems));
    }
    list.replaceChildren(...rows);
    syncButtons();
  };

  const reload = async (select?: string) => {
    if (!engine) { listing = []; render(); note("Connect to an engine to see its themes.", true); return; }
    try { listing = await themes.list(engine); } catch (e) { note("Couldn't list themes: " + say(e), true); }
    if (select !== undefined) picked = select;
    render();
  };

  exportBtn.onclick = async () => {
    try {
      const f = await themes.exportFile(engine!, picked);
      note(await saveFile(f.name, f.text));
    } catch (e) { note("Couldn't export: " + say(e), true); }
  };
  const edit = async (copy: boolean) => {
    try {
      const t = await themes.get(engine!, picked);
      openEditor(card, themes, engine!, draftFrom(t, copy), !copy, {
        done: async (id) => { showPicker(); await reload(id); note(`Saved and in use.`); },
        back: () => { themes.revert(); showPicker(); void reload(); },
      });
    } catch (e) { note(say(e), true); }
  };
  copyBtn.onclick = () => void edit(true);
  editBtn.onclick = () => void edit(false);

  // ---- adding a theme ----
  const drop = el("div", "theme-drop");
  const file = el("input");
  file.type = "file";
  file.accept = ".toml";
  file.hidden = true;
  const choose = el("button", undefined, "Choose a file…");
  choose.onclick = () => file.click();
  drop.append(el("span", undefined, "Drop a .cwtheme.toml here, or "), choose, file);
  const url = el("input");
  url.type = "url";
  url.placeholder = "https://…/midnight.cwtheme.toml";
  url.autocomplete = "off";
  const fetchBtn = el("button", undefined, "Fetch");
  const urlRow = el("div", "theme-url");
  urlRow.append(url, fetchBtn);
  const result = el("div", "theme-result");

  const bringIn = async (get: () => Promise<Incoming>) => {
    result.replaceChildren();
    note("");
    if (!engine) { note("Connect to an engine first: it checks and keeps themes.", true); return; }
    let t: Incoming;
    try { t = await get(); } catch (e) { result.append(el("div", "error", say(e))); return; }
    try {
      const r = await themes.check(engine, t);
      if (!r.ok) {
        themes.revert();
        const why = el("ul", "theme-problems");
        why.append(...r.problems.map((p) => el("li", undefined, p)));
        result.append(el("div", "error", `That theme can't be used${r.problems.length > 1 ? `, for ${r.problems.length} reasons` : ""}:`), why);
        return;
      }
      const install = el("button", "primary", r.exists ? `Replace “${t.id}” with ${r.name}` : `Add ${r.name}`);
      install.onclick = async () => {
        try {
          const saved = await themes.install(engine, t, !!r.exists);
          result.replaceChildren();
          await reload(saved.id);
          note(`${saved.name} added and in use.`);
        } catch (e) { result.replaceChildren(el("div", "error", say(e))); }
      };
      result.append(el("div", "theme-ok", `${r.name} looks good. It's showing now; add it to keep it.`), install);
    } catch (e) {
      result.append(el("div", "error", say(e)));
    }
  };
  file.onchange = () => { const f = file.files?.[0]; file.value = ""; if (f) void bringIn(() => readThemeFile(f)); };
  fetchBtn.onclick = () => void bringIn(() => fetchTheme(url.value));
  url.onkeydown = (e) => { if (e.key === "Enter") fetchBtn.click(); };
  card.ondragover = (e) => { if (e.dataTransfer?.types.includes("Files")) { e.preventDefault(); drop.classList.add("over"); } };
  card.ondragleave = () => drop.classList.remove("over");
  card.ondrop = (e) => {
    drop.classList.remove("over");
    const f = e.dataTransfer?.files?.[0];
    if (!f) return;
    e.preventDefault();
    void bringIn(() => readThemeFile(f));
  };

  // ---- the card ----
  const use = el("button", "primary", "Use this theme");
  use.onclick = () => close(true);
  const cancel = el("button", undefined, "Cancel");
  cancel.onclick = () => close(false);

  function showPicker() {
    const tools = el("div", "theme-tools");
    tools.append(exportBtn, copyBtn, editBtn);
    const add = el("section", "theme-add");
    add.append(el("h2", undefined, "Add a theme"), drop, urlRow, result);
    const foot = el("div", "theme-foot");
    foot.append(use, cancel);
    card.replaceChildren(el("h1", undefined, "Theme"), list, tools, status, add, foot);
  }

  overlay.onkeydown = (e) => { if (e.key === "Escape" && !card.querySelector(".theme-editor")) close(false); };
  showPicker();
  overlay.hidden = false;
  void reload().then(() => list.querySelector<HTMLElement>('[aria-checked="true"]')?.focus());
}
