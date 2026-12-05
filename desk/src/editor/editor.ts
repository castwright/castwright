// SPDX-License-Identifier: AGPL-3.0-or-later
// The scene editor panel (§2.15): a canvas of the scene at program resolution with each item as
// a box (drag to move, handles to resize, Alt-drag a handle to crop, snapping to the canvas and
// other items), a layer list (reorder, show/hide, lock, rename) and a transform panel with exact
// numbers. Every change is an engine edit op: it applies to the running engine, saves the
// config, and goes into the engine's shared undo history. The editor reads the config back
// (`edit.config`) after each `scene.edited`, whoever made the change.

import type { GroupPanelPartInitParameters, IContentRenderer } from "dockview-core";
import type { Change, Engine } from "../engine";
import {
  cropDrag, fitToCanvas, HANDLES, isCorner, itemRect, moveRect, nudge, pictureRect, resizeRect, snapLines, snapMove,
  snapResize, sourceSize, transformFor, visibleSize, type Guides, type Handle, type Rect, type Size,
} from "./geometry";
import { ANCHORS, cropOf, hasPicture, isVisible, sourceHasPicture, itemLabel, rotationOf, type EditConfig, type Scene, type SceneItem, type Transform } from "./model";
import {
  addExisting, addNewSource, addScene, duplicateItem, duplicateScene, indexAfterMove, layerToIndex, newSource, NEW_SOURCE_KINDS,
  patchItem, removeItem, reorderLayers, setItem, stepItem, type ItemPatch, type Op, type Step,
} from "./ops";
import {
  addFilter, filterEntries, kindLabel, moveFilter, newFilter, paramValue, removeFilter, setFilterParam, toggleFilter,
  type FilterEntry, type FilterKind, type FilterParam,
} from "./filters";

const el = <K extends keyof HTMLElementTagNameMap>(tag: K, cls?: string, text?: string): HTMLElementTagNameMap[K] => {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (text !== undefined) e.textContent = text;
  return e;
};

const button = (text: string, title: string, onclick: () => void, cls?: string): HTMLButtonElement => {
  const b = el("button", cls, text);
  b.type = "button";
  b.title = title;
  b.onclick = onclick;
  return b;
};

/** Layer-list icons: fixed markup, drawn in the text colour. */
const ICON = {
  eye: '<svg viewBox="0 0 16 16" aria-hidden="true"><path d="M1 8s2.5-5 7-5 7 5 7 5-2.5 5-7 5-7-5-7-5z" fill="none" stroke="currentColor" stroke-width="1.4"/><circle cx="8" cy="8" r="2.2" fill="currentColor"/></svg>',
  eyeOff: '<svg viewBox="0 0 16 16" aria-hidden="true"><path d="M1 8s2.5-5 7-5 7 5 7 5-2.5 5-7 5-7-5-7-5z" fill="none" stroke="currentColor" stroke-width="1.4" opacity=".5"/><path d="M2 14 14 2" stroke="currentColor" stroke-width="1.4"/></svg>',
  lock: '<svg viewBox="0 0 16 16" aria-hidden="true"><rect x="3" y="7" width="10" height="7" rx="1.5" fill="currentColor"/><path d="M5 7V5a3 3 0 0 1 6 0v2" fill="none" stroke="currentColor" stroke-width="1.4"/></svg>',
  unlock: '<svg viewBox="0 0 16 16" aria-hidden="true"><rect x="3" y="7" width="10" height="7" rx="1.5" fill="none" stroke="currentColor" stroke-width="1.4" opacity=".6"/><path d="M5 7V5a3 3 0 0 1 5.8-1" fill="none" stroke="currentColor" stroke-width="1.4" opacity=".6"/></svg>',
};

const iconButton = (icon: string, title: string, pressed: boolean, onclick: () => void): HTMLButtonElement => {
  const b = button("", title, onclick, "ed-icon");
  b.innerHTML = icon;
  b.setAttribute("aria-label", title);
  b.setAttribute("aria-pressed", String(pressed));
  return b;
};

/** How close, in screen pixels, a dragged edge has to come to a line to snap to it. */
const SNAP_PX = 8;
/** Arrow-key nudges commit as one edit once the keys rest this long. */
const NUDGE_COMMIT_MS = 400;
const PREVIEW_FPS = 10;

type DragKind = "move" | "resize" | "crop";
interface Drag {
  kind: DragKind;
  index: number;
  handle: Handle | null;
  pointer: number;
  start: { x: number; y: number };
  startRect: Rect;
  rect: Rect;
  crop: ReturnType<typeof cropOf>;
  size: Size | null;
  moved: boolean;
}

export class SceneEditorPanel implements IContentRenderer {
  readonly element = el("div", "panel ed");
  private cfg: EditConfig | null = null;
  private sceneId: string | null = null;
  private sel: number | null = null;
  /** The filter kinds the engine offers, read once (`filters.list`). */
  private filterKinds: FilterKind[] | null = null;
  private filterKindsAsked = false;
  private drag: Drag | null = null;
  private nudged: { index: number; rect: Rect; timer: ReturnType<typeof setTimeout> } | null = null;
  private reading: Promise<void> | null = null;
  private dirty = false;
  private visible = true;
  private scale = 1;
  private off: (() => void) | null = null;
  private observer: ResizeObserver | null = null;

  private sceneSelect = el("select", "ed-scene");
  private undoBtn = button("Undo", "Undo the last change (Ctrl+Z), whoever made it", () => void this.history("edit.undo"));
  private redoBtn = button("Redo", "Redo (Ctrl+Shift+Z)", () => void this.history("edit.redo"));
  private ask = el("div", "ed-ask");
  private message = el("div", "ed-msg");
  private wrap = el("div", "ed-wrap");
  private stage = el("div", "ed-stage");
  private bg = el("img", "ed-bg");
  private boxes = el("div", "ed-boxes");
  private guideX = el("div", "ed-guide x");
  private guideY = el("div", "ed-guide y");
  private layers = el("ol", "ed-layers");
  private layerBar = el("div", "ed-layerbar");
  private props = el("div", "ed-props");

  constructor(private engine: Engine) {
    this.element.tabIndex = 0;
    this.sceneSelect.setAttribute("aria-label", "Scene to edit");
    this.sceneSelect.onchange = () => {
      this.sceneId = this.sceneSelect.value;
      this.sel = null;
      this.render();
    };
    const top = el("div", "ed-top");
    top.append(
      this.sceneSelect,
      button("New", "Add an empty scene", () => this.askFor("New scene", "", (name) => {
        if (this.cfg) void this.apply(addScene(this.cfg.scenes, name), { selectScene: "new" });
      })),
      button("Duplicate", "Copy this scene, items and all", () => {
        if (this.cfg && this.sceneId) void this.apply(duplicateScene(this.cfg.scenes, this.sceneId), { selectScene: "new" });
      }),
      button("Rename", "Rename this scene", () => {
        const s = this.scene();
        if (s) this.askFor("Rename scene", s.name, (name) => void this.apply({ op: "rename-scene", id: s.id, name }));
      }),
      button("Delete", "Remove this scene (Undo brings it back)", () => {
        if (this.sceneId) void this.apply({ op: "remove-scene", id: this.sceneId }, { selectScene: "none" });
      }),
      el("span", "ed-spacer"),
      this.undoBtn,
      this.redoBtn,
    );
    this.ask.hidden = true;
    this.message.hidden = true;
    this.bg.alt = "";
    this.bg.onerror = () => { this.bg.removeAttribute("src"); this.bg.hidden = true; };
    this.guideX.hidden = this.guideY.hidden = true;
    this.stage.append(this.bg, this.boxes, this.guideX, this.guideY);
    this.wrap.append(this.stage);
    const side = el("div", "ed-side");
    side.append(el("h3", undefined, "Layers"), this.layers, this.layerBar, el("h3", undefined, "Transform"), this.props);
    const body = el("div", "ed-body");
    body.append(this.wrap, side);
    this.element.append(top, this.ask, this.message, body);
    this.wireStage();
    this.element.addEventListener("keydown", (e) => this.onKey(e));
  }

  init(params: GroupPanelPartInitParameters): void {
    this.visible = params.api.isVisible;
    params.api.onDidVisibilityChange((e) => {
      this.visible = e.isVisible;
      this.renderBackground();
    });
    this.off = this.engine.on((c: Change) => {
      if (c === "all" || c === "edited" || c === "profile") void this.refresh();
      if (c === "phase" || c === "program") this.render();
    });
    this.observer = new ResizeObserver(() => this.layoutStage());
    this.observer.observe(this.wrap);
    void this.refresh();
  }

  dispose(): void {
    this.off?.();
    this.observer?.disconnect();
    if (this.nudged) clearTimeout(this.nudged.timer);
    this.bg.removeAttribute("src");
  }

  // ---- talking to the engine ----

  /** Reads the config again. Calls that land while a read is out fold into one more read, and
   * every caller waits for that newest one. */
  private refresh(): Promise<void> {
    if (this.engine.phase !== "open") { this.render(); return Promise.resolve(); }
    if (this.reading) { this.dirty = true; return this.reading; }
    this.reading = this.read().finally(() => { this.reading = null; });
    return this.reading;
  }

  private async read(): Promise<void> {
    try {
      do {
        this.dirty = false;
        const cfg = await this.engine.call<EditConfig>("edit.config");
        this.cfg = cfg;
        if (!this.drag && !this.nudged) this.render();
      } while (this.dirty);
    } catch (err) {
      const msg = (err as Error).message;
      this.show(msg.includes("no method") ? "This engine is too old for the scene editor." : `Couldn't read the scenes: ${msg}`);
    }
  }

  /** Sends one op. `local` shows its effect straight away; the engine's answer (or the next
   * read) replaces it. */
  private async apply(op: Op, after: { select?: number | null; selectScene?: "new" | "none"; local?: (s: Scene) => void } = {}): Promise<boolean> {
    const scene = this.scene();
    if (after.local && scene) {
      after.local(scene);
      this.render();
    }
    const beforeIds = new Set(this.cfg?.scenes.map((s) => s.id));
    try {
      const r = await this.engine.call<{ change?: { save_error?: string } }>("edit.apply", op);
      if (after.select !== undefined) this.sel = after.select;
      const saveError = r?.change?.save_error;
      if (saveError) this.show(`Changed on the engine, but not saved to the config: ${saveError}`, "warn");
      else this.show("");
      await this.refresh();
      if (after.selectScene === "new") {
        const added = this.cfg?.scenes.find((s) => !beforeIds.has(s.id));
        if (added) { this.sceneId = added.id; this.sel = null; }
      } else if (after.selectScene === "none") {
        this.sceneId = null;
        this.sel = null;
      }
      this.render();
      return true;
    } catch (err) {
      this.show(`The engine refused that: ${(err as Error).message}`);
      await this.refresh();
      return false;
    }
  }

  private async history(method: "edit.undo" | "edit.redo"): Promise<void> {
    try {
      await this.engine.call(method);
      this.show("");
    } catch (err) {
      this.show((err as Error).message);
    }
    await this.refresh();
  }

  private patch(index: number, patch: ItemPatch): void {
    const s = this.scene();
    if (!s) return;
    void this.apply(setItem(s.id, index, patch), { local: (sc) => { sc.items[index] = patchItem(sc.items[index], patch); } });
  }

  // ---- what's shown ----

  private scene(): Scene | null {
    return this.cfg?.scenes.find((s) => s.id === this.sceneId) ?? null;
  }

  private onProgram(): boolean {
    return !!this.sceneId && this.engine.state.program?.scene === this.sceneId;
  }

  private show(text: string, kind: "error" | "warn" | "info" = "error"): void {
    this.message.textContent = text;
    this.message.className = `ed-msg ${kind}`;
    this.message.hidden = !text;
  }

  private render(): void {
    const cfg = this.cfg;
    if (this.engine.phase !== "open" || !cfg) {
      this.sceneSelect.replaceChildren();
      this.boxes.replaceChildren();
      this.layers.replaceChildren(el("li", "empty", this.engine.phase === "open" ? "Reading the scenes…" : "Not connected"));
      this.layerBar.replaceChildren();
      this.props.replaceChildren();
      this.renderBackground();
      return;
    }
    if (!this.scene()) this.sceneId = this.engine.state.program?.scene && cfg.scenes.some((s) => s.id === this.engine.state.program?.scene)
      ? this.engine.state.program.scene : cfg.scenes[0]?.id ?? null;
    const scene = this.scene();
    if (this.sel !== null && (!scene || this.sel >= scene.items.length)) this.sel = null;
    this.undoBtn.disabled = !cfg.can_undo;
    this.redoBtn.disabled = !cfg.can_redo;
    this.renderScenes();
    this.layoutStage();
    this.renderBoxes();
    this.renderLayers();
    this.renderProps();
    this.renderBackground();
  }

  private renderScenes(): void {
    const cfg = this.cfg!;
    const pgm = this.engine.state.program?.scene;
    this.sceneSelect.replaceChildren(...cfg.scenes.map((s) => {
      const o = el("option", undefined, s.id === pgm ? `● ${s.name} (on program)` : s.name);
      o.value = s.id;
      return o;
    }));
    this.sceneSelect.value = this.sceneId ?? "";
  }

  /** Sizes the stage to the canvas's shape inside the space it has. */
  private layoutStage(): void {
    const c = this.cfg?.canvas;
    if (!c) return;
    const w = this.wrap.clientWidth, h = this.wrap.clientHeight;
    if (!w || !h) return;
    const scale = Math.min(w / c.width, h / c.height);
    if (Math.abs(scale - this.scale) > 1e-6 || !this.stage.style.width) {
      this.scale = scale;
      this.stage.style.width = `${c.width * scale}px`;
      this.stage.style.height = `${c.height * scale}px`;
      this.renderBoxes();
      this.renderBackground();
    }
  }

  /** The program picture behind the boxes, while this scene is the one on program. */
  private renderBackground(): void {
    // The stream's width follows the stage's, in steps so a resize doesn't restart it often.
    const px = (this.stage.clientWidth || 640) * (devicePixelRatio || 1);
    const width = Math.max(64, Math.min(1920, Math.round(px / 128) * 128));
    const want = this.visible && this.engine.phase === "open" && this.onProgram()
      ? this.engine.href("/preview", { fps: PREVIEW_FPS, width })
      : "";
    if (want === (this.bg.getAttribute("src") ?? "")) return;
    if (want) this.bg.src = want;
    else this.bg.removeAttribute("src");
    this.bg.hidden = !want;
    this.stage.classList.toggle("live", !!want);
  }

  private place(node: HTMLElement, r: Rect): void {
    const k = this.scale;
    node.style.left = `${r.x * k}px`;
    node.style.top = `${r.y * k}px`;
    node.style.width = `${r.w * k}px`;
    node.style.height = `${r.h * k}px`;
  }

  private renderBoxes(): void {
    const cfg = this.cfg, scene = this.scene();
    if (!cfg || !scene) { this.boxes.replaceChildren(); return; }
    this.boxes.replaceChildren(...scene.items.map((item, i) => {
      const box = el("div", "ed-box");
      box.dataset.index = String(i);
      if (!hasPicture(item, cfg)) box.hidden = true;
      box.classList.toggle("sel", i === this.sel);
      box.classList.toggle("locked", !!item.locked);
      box.classList.toggle("off", !isVisible(item));
      box.classList.toggle("nested", !!item.scene);
      const r = this.drag?.index === i ? this.drag.rect : this.nudged?.index === i ? this.nudged.rect : itemRect(item, cfg);
      this.place(box, r);
      // Where a contained picture actually lands inside its box.
      if (item.transform?.fit === "contain") {
        const size = sourceSize(item, cfg);
        if (size) {
          const [vw, vh] = visibleSize(size, cropOf(item), rotationOf(item));
          const p = pictureRect({ x: 0, y: 0, w: r.w, h: r.h }, item.transform, vw / vh);
          const pic = el("div", "ed-pic");
          this.place(pic, p);
          box.append(pic);
        }
      }
      box.append(el("span", "ed-label", itemLabel(item, cfg)));
      if (i === this.sel && !item.locked) {
        for (const h of HANDLES) {
          const d = el("div", `ed-h ${h}`);
          d.dataset.handle = h;
          box.append(d);
        }
      }
      return box;
    }));
  }

  private renderLayers(): void {
    const cfg = this.cfg!, scene = this.scene();
    if (!scene) {
      this.layers.replaceChildren(el("li", "empty", cfg.scenes.length ? "Pick a scene." : "No scenes yet: add one."));
      this.layerBar.replaceChildren();
      return;
    }
    const n = scene.items.length;
    const rows: HTMLElement[] = [];
    for (let layer = 0; layer < n; layer++) {
      const i = layerToIndex(layer, n), item = scene.items[i];
      const li = el("li", "ed-layer");
      li.classList.toggle("sel", i === this.sel);
      li.classList.toggle("off", !isVisible(item));
      li.draggable = true;
      li.dataset.layer = String(layer);
      const shown = isVisible(item);
      const eye = iconButton(shown ? ICON.eye : ICON.eyeOff, shown ? "Shown: click to hide" : "Hidden: click to show", shown,
        () => this.patch(i, { visible: !shown }));
      const lock = iconButton(item.locked ? ICON.lock : ICON.unlock, item.locked ? "Locked: click to unlock" : "Click to lock in place", !!item.locked,
        () => this.patch(i, { locked: !item.locked }));
      const name = el("span", "ed-name", itemLabel(item, cfg));
      name.title = "Double-click to rename";
      name.ondblclick = () => this.renameLayer(li, name, i, item);
      li.append(eye, lock, name);
      if (item.scene) li.append(el("span", "ed-tag", "scene"));
      li.onclick = (e) => {
        if ((e.target as HTMLElement).closest("button, input")) return;
        this.select(i);
      };
      li.ondragstart = (e) => {
        e.dataTransfer?.setData("text/plain", String(layer));
        li.classList.add("dragging");
      };
      li.ondragend = () => li.classList.remove("dragging");
      li.ondragover = (e) => { e.preventDefault(); li.classList.add("over"); };
      li.ondragleave = () => li.classList.remove("over");
      li.ondrop = (e) => {
        e.preventDefault();
        li.classList.remove("over");
        const from = Number(e.dataTransfer?.getData("text/plain"));
        if (!Number.isInteger(from)) return;
        const op = reorderLayers(scene, from, layer);
        if (op && op.op === "move-item") this.moveTo(op.from, op.to);
      };
      rows.push(li);
    }
    this.layers.replaceChildren(...(rows.length ? rows : [el("li", "empty", "This scene is empty.")]));

    const sel = this.sel;
    const step = (s: Step) => () => {
      if (sel === null) return;
      const op = stepItem(scene, sel, s);
      if (op && op.op === "move-item") this.moveTo(op.from, op.to);
    };
    const none = sel === null;
    const bar: HTMLButtonElement[] = [
      button("Add…", "Put a source or another scene in this scene", () => this.showAdd()),
      button("Duplicate", "Copy the selected item", () => {
        if (sel !== null) void this.apply(duplicateItem(scene, sel), { select: sel + 1 });
      }),
      button("Remove", "Take the selected item out of the scene (Delete)", () => this.removeSelected()),
      button("▲", "Raise", step("up")),
      button("▼", "Lower", step("down")),
      button("⤒", "To the top", step("top")),
      button("⤓", "To the bottom", step("bottom")),
    ];
    for (const b of bar.slice(1)) b.disabled = none;
    this.layerBar.replaceChildren(...bar);
  }

  private renameLayer(li: HTMLElement, name: HTMLElement, i: number, item: SceneItem): void {
    const input = el("input", "ed-rename");
    input.value = item.name ?? itemLabel(item, this.cfg!);
    input.setAttribute("aria-label", "Layer name");
    let done = false;
    const finish = (save: boolean) => {
      if (done) return;
      done = true;
      const v = input.value.trim();
      const fallback = itemLabel({ ...item, name: undefined }, this.cfg!);
      // Back to the source's own name clears the label.
      const want = !v || v === fallback ? null : v;
      if (save && want !== (item.name ?? null)) this.patch(i, { name: want });
      else this.render();
    };
    input.onkeydown = (e) => {
      e.stopPropagation();
      if (e.key === "Enter") finish(true);
      if (e.key === "Escape") finish(false);
    };
    input.onblur = () => finish(true);
    li.replaceChild(input, name);
    input.focus();
    input.select();
  }

  private moveTo(from: number, to: number): void {
    const s = this.scene();
    if (!s) return;
    const sel = this.sel === null ? null : indexAfterMove(this.sel, from, to);
    void this.apply({ op: "move-item", scene: s.id, from, to }, {
      select: sel,
      local: (sc) => {
        const [it] = sc.items.splice(from, 1);
        sc.items.splice(to, 0, it);
        this.sel = sel;
      },
    });
  }

  private removeSelected(): void {
    const s = this.scene();
    if (!s || this.sel === null) return;
    const i = this.sel;
    void this.apply(removeItem(s.id, i), { select: null, local: (sc) => { sc.items.splice(i, 1); this.sel = null; } });
  }

  private select(i: number | null): void {
    if (i === this.sel) return;
    this.flushNudge();
    this.sel = i;
    this.render();
  }

  // ---- the transform panel ----

  private renderProps(): void {
    // The panel is rebuilt after every edit: keep the field being typed or tabbed into.
    const focused = (document.activeElement as HTMLElement | null)?.closest<HTMLElement>(".ed-props [data-field]")?.dataset.field;
    this.buildProps();
    if (focused) this.props.querySelector<HTMLElement>(`[data-field="${CSS.escape(focused)}"]`)?.focus();
  }

  private buildProps(): void {
    const cfg = this.cfg!, scene = this.scene();
    const item = scene && this.sel !== null ? scene.items[this.sel] : null;
    if (!scene || !item || this.sel === null) {
      this.props.replaceChildren(el("p", "empty", "Select an item on the canvas or in the layers."));
      return;
    }
    const i = this.sel;
    if (!hasPicture(item, cfg)) {
      // Sound only: nothing to place. A box left over from before (or from a TOML edit) can go.
      const parts: HTMLElement[] = [el("p", "ed-info", `${itemLabel(item, cfg)} · sound only, no picture: it's in this scene for the mix.`)];
      if (item.transform) {
        const actions = el("div", "ed-actions");
        actions.append(button("Remove box", "It draws nothing; take its position and size out of the scene", () => this.patch(i, { transform: null })));
        parts.push(actions);
      }
      this.props.replaceChildren(...parts);
      return;
    }
    const r = itemRect(item, cfg);
    const size = sourceSize(item, cfg);
    const crop = cropOf(item);
    const rot = rotationOf(item);
    const t = item.transform;
    const setRect = (k: keyof Rect) => (v: number) => {
      if (k === "w" || k === "h") v = Math.max(1, v);
      this.patch(i, { transform: transformFor({ ...r, [k]: v }, t) });
    };
    const grid = el("div", "ed-grid");
    grid.append(
      num("X", r.x, setRect("x")), num("Y", r.y, setRect("y")),
      num("Width", r.w, setRect("w")), num("Height", r.h, setRect("h")),
    );
    const cropGrid = el("div", "ed-grid");
    for (const side of ["left", "top", "right", "bottom"] as const) {
      cropGrid.append(num(`Crop ${side}`, crop[side], (v) => {
        const next = { ...crop, [side]: Math.max(0, Math.round(v)) };
        if (size && (next.left + next.right >= size[0] || next.top + next.bottom >= size[1])) {
          this.show("That crop leaves nothing of the picture.");
          this.render();
          return;
        }
        this.patch(i, { crop: next });
      }, 1));
    }
    const rotation = choice("Rotation", ["0", "90", "180", "270"], String(rot), (v) => this.patch(i, { rotation: Number(v) }), (v) => `${v}°`);
    const fit = choice("Fit", ["stretch", "contain"], t?.fit ?? "stretch", (v) => {
      this.patch(i, { transform: { ...transformFor(r, t), fit: v as Transform["fit"] } });
    }, (v) => (v === "stretch" ? "Stretch to the box" : "Fit inside the box"));
    const anchor = choice("Anchor", ANCHORS, t?.anchor ?? "center", (v) => {
      this.patch(i, { transform: { ...transformFor(r, t), anchor: v as Transform["anchor"] } });
    }, (v) => v.replace("-", " "));
    anchor.querySelector("select")!.disabled = (t?.fit ?? "stretch") !== "contain";
    const opacity = num("Opacity %", Math.round((item.alpha ?? 1) * 100), (v) => this.patch(i, { alpha: Math.min(1, Math.max(0, v / 100)) }), 1);
    const aspect = size ? (() => { const [vw, vh] = visibleSize(size, crop, rot); return vw / vh; })() : null;
    const actions = el("div", "ed-actions");
    actions.append(
      button("Fit to canvas", "Biggest box of the picture's shape, centred", () => {
        this.patch(i, { transform: transformFor(fitToCanvas(cfg.canvas, aspect), t) });
      }),
      button("Fill canvas", "The whole canvas", () => {
        this.patch(i, { transform: transformFor({ x: 0, y: 0, w: cfg.canvas.width, h: cfg.canvas.height }, t) });
      }),
      button("Source size", "The picture's own size, where it is now", () => {
        if (!size) { this.show("The engine hasn't seen a frame from this source yet, so its size isn't known."); return; }
        const [vw, vh] = visibleSize(size, crop, rot);
        this.patch(i, { transform: transformFor({ x: r.x, y: r.y, w: vw, h: vh }, t) });
      }),
      button("Reset crop", "Show the whole picture", () => this.patch(i, { crop: { left: 0, top: 0, right: 0, bottom: 0 } })),
    );
    const info = el("p", "ed-info",
      `${itemLabel(item, cfg)}${item.scene ? " (nested scene)" : ""} · ${size ? `picture ${size[0]}×${size[1]}` : "picture size not known yet"}${item.locked ? " · locked on the canvas" : ""}`);
    this.props.replaceChildren(info, grid, rotation, fit, anchor, opacity, el("h4", undefined, "Crop"), cropGrid, actions,
      el("h4", undefined, "Filters"), this.buildFilters(i, item));
  }

  // ---- the item's filters ----

  private loadFilterKinds(): void {
    if (this.filterKindsAsked) return;
    this.filterKindsAsked = true;
    this.engine.call<{ filters: FilterKind[] }>("filters.list").then((r) => {
      this.filterKinds = r.filters ?? [];
      if (this.sel !== null) this.renderProps();
    }, (err) => {
      this.filterKindsAsked = false;
      this.show(`Couldn't read the filter kinds: ${(err as Error).message}`);
    });
  }

  private buildFilters(i: number, item: SceneItem): HTMLElement {
    this.loadFilterKinds();
    const box = el("div", "ed-filters");
    if (item.scene) {
      box.append(el("p", "ed-info", "A nested scene has no filters of its own; put them on its items."));
      return box;
    }
    const kinds = this.filterKinds ?? [];
    const kindOf = (type: string) => kinds.find((k) => k.type === type);
    const entries = filterEntries(item);
    if (!entries.length) box.append(el("p", "ed-info", "No filters."));
    const ons = entries.filter((e) => e.on).length;
    for (const e of entries) {
      const key = `filter-${e.on ? "on" : "off"}-${e.index}`;
      const row = el("div", "ed-filter" + (e.on ? "" : " off"));
      const head = el("div", "ed-filter-head");
      const on = el("input");
      on.type = "checkbox";
      on.checked = e.on;
      on.title = e.on ? "Switch this filter off (kept, not drawn)" : "Switch this filter on";
      on.setAttribute("aria-label", `${kindLabel(e.filter.type)} on`);
      on.dataset.field = `${key}-on`;
      on.onchange = () => this.patch(i, toggleFilter(item, e));
      const up = button("↑", "Earlier: drawn before the filters below it", () => {
        const p = moveFilter(item, e, -1);
        if (p) this.patch(i, p);
      }, "ed-icon");
      up.disabled = !e.on || e.index === 0;
      const down = button("↓", "Later: drawn after the filters above it", () => {
        const p = moveFilter(item, e, 1);
        if (p) this.patch(i, p);
      }, "ed-icon");
      down.disabled = !e.on || e.index === ons - 1;
      const remove = button("✕", "Remove this filter", () => this.patch(i, removeFilter(item, e)), "ed-icon");
      head.append(on, el("span", "ed-name", kindLabel(e.filter.type)), up, down, remove);
      row.append(head);
      const kind = kindOf(e.filter.type);
      if (kind?.about) row.title = kind.about;
      const fields = el("div", "ed-grid");
      for (const p of kind?.params ?? []) fields.append(this.filterField(i, item, e, p, key));
      if (fields.childElementCount) row.append(fields);
      box.append(row);
    }
    // Adding one.
    const add = el("div", "ed-row");
    const pick = el("select");
    pick.setAttribute("aria-label", "Kind of filter");
    for (const k of kinds) {
      const o = el("option", undefined, kindLabel(k.type));
      o.value = k.type;
      o.title = k.about;
      pick.append(o);
    }
    pick.dataset.field = "filter-add-kind";
    pick.disabled = !kinds.length;
    const addBtn = button("Add filter", "Add it after the item's other filters", () => {
      const kind = kindOf(pick.value);
      if (!kind) return;
      // A mask or LUT needs its file before the engine will take it.
      const need = kind.params.find((p) => p.kind === "path" && (p.default === undefined || p.default === null || p.default === ""));
      if (need) {
        this.askFor(`${kindLabel(kind.type)}: ${need.name} on the engine's machine`, "", (v) => {
          this.patch(i, addFilter(item, newFilter(kind, { [need.name]: v })));
        });
        return;
      }
      this.patch(i, addFilter(item, newFilter(kind)));
    });
    addBtn.disabled = !kinds.length;
    add.append(pick, addBtn);
    box.append(add);
    return box;
  }

  private filterField(i: number, item: SceneItem, e: FilterEntry, p: FilterParam, key: string): HTMLLabelElement {
    const l = el("label", "ed-field" + (p.kind === "path" ? " wide" : ""));
    const input = el("input");
    const range = p.kind === "number" && p.min !== undefined && p.max !== undefined ? ` (${p.min} to ${p.max})` : "";
    if (p.kind === "number") {
      input.type = "number";
      input.step = "any";
      if (p.min !== undefined) input.min = String(p.min);
      if (p.max !== undefined) input.max = String(p.max);
    } else {
      input.type = "text";
      if (p.kind === "color") input.placeholder = "#rrggbb";
    }
    input.value = paramValue(e.filter, p);
    input.title = `${p.name}${range}${p.default !== undefined ? `, default ${String(p.default)}` : ""}`;
    input.onchange = () => {
      const patch = setFilterParam(item, e, p, input.value);
      if (patch) this.patch(i, patch);
      else { this.show(`${p.name} wants a number${range}.`); this.renderProps(); }
    };
    input.onkeydown = (ev) => ev.stopPropagation();
    input.dataset.field = `${key}-${p.name}`;
    l.append(el("span", undefined, p.name), input);
    return l;
  }

  // ---- adding things ----

  private askFor(label: string, value: string, done: (v: string) => void): void {
    const input = el("input");
    input.value = value;
    input.setAttribute("aria-label", label);
    const ok = button("OK", "", () => {
      const v = input.value.trim();
      if (!v) return;
      this.ask.hidden = true;
      done(v);
    }, "primary");
    const cancel = button("Cancel", "", () => { this.ask.hidden = true; });
    input.onkeydown = (e) => {
      e.stopPropagation();
      if (e.key === "Enter") ok.click();
      if (e.key === "Escape") cancel.click();
    };
    this.ask.replaceChildren(el("span", undefined, label), input, ok, cancel);
    this.ask.hidden = false;
    input.focus();
    input.select();
  }

  /** Where a new item goes: at its own size, centred, when it fits; else fitted to the canvas. */
  private placeNew(size: Size | null): Transform {
    const c = this.cfg!.canvas;
    if (size && size[0] <= c.width && size[1] <= c.height) {
      return transformFor({ x: (c.width - size[0]) / 2, y: (c.height - size[1]) / 2, w: size[0], h: size[1] }, null);
    }
    return transformFor(fitToCanvas(c, size ? size[0] / size[1] : null), null);
  }

  private showAdd(): void {
    const cfg = this.cfg, scene = this.scene();
    if (!cfg || !scene) return;
    const form = el("div", "ed-add");
    // An existing source, or another scene shown inside this one.
    const existing = el("select");
    existing.setAttribute("aria-label", "Existing source or scene");
    const srcGroup = el("optgroup");
    srcGroup.label = "Sources";
    for (const s of cfg.sources) {
      const o = el("option", undefined, s.name);
      o.value = `source:${s.id}`;
      srcGroup.append(o);
    }
    const sceneGroup = el("optgroup");
    sceneGroup.label = "Scenes";
    for (const s of cfg.scenes) {
      if (s.id === scene.id) continue;
      const o = el("option", undefined, s.name);
      o.value = `scene:${s.id}`;
      sceneGroup.append(o);
    }
    existing.append(srcGroup, sceneGroup);
    const addExistingBtn = button("Add", "Put it on top of this scene", () => {
      const [what, id] = existing.value.split(/:(.*)/s);
      if (!id) return;
      const item: SceneItem = what === "scene" ? { scene: id } : { source: id };
      // A mic or an audio file has no picture: it goes in without a box.
      const t = hasPicture(item, cfg) ? this.placeNew(sourceSize(item, cfg)) : null;
      this.ask.hidden = true;
      void this.apply(addExisting(scene, what === "scene" ? { scene: id } : { source: id }, t), { select: scene.items.length });
    }, "primary");
    const row1 = el("div", "ed-row");
    row1.append(el("span", undefined, "Existing"), existing, addExistingBtn);

    // A new source.
    const kind = el("select");
    kind.setAttribute("aria-label", "Kind of source");
    for (const [k, v] of Object.entries(NEW_SOURCE_KINDS)) {
      const o = el("option", undefined, v.label);
      o.value = k;
      kind.append(o);
    }
    const name = el("input");
    name.placeholder = "Name";
    name.setAttribute("aria-label", "New source's name");
    const fields = el("div", "ed-fields");
    const inputs: Record<string, HTMLInputElement> = {};
    const drawFields = () => {
      fields.replaceChildren();
      for (const f of NEW_SOURCE_KINDS[kind.value].fields) {
        const input = el("input");
        input.type = f.type;
        if (f.type === "checkbox") input.checked = !!f.value;
        else input.value = String(f.value);
        const label = el("label", undefined, f.label + " ");
        label.append(input);
        fields.append(label);
        inputs[f.key] = input;
      }
    };
    kind.onchange = drawFields;
    drawFields();
    const create = button("Create", "Make the source and put it on top of this scene", () => {
      const n = name.value.trim() || NEW_SOURCE_KINDS[kind.value].label;
      const values: Record<string, string | number | boolean> = {};
      for (const [k, input] of Object.entries(inputs)) values[k] = input.type === "checkbox" ? input.checked : input.value;
      const src = newSource(kind.value, n, values, cfg.sources.map((s) => s.id));
      const size: Size | null = typeof src.width === "number" && typeof src.height === "number" ? [src.width, src.height] : null;
      this.ask.hidden = true;
      void this.apply(addNewSource(scene, cfg.sources, src, sourceHasPicture(src) ? this.placeNew(size) : null), { select: scene.items.length });
    }, "primary");
    const row2 = el("div", "ed-row");
    row2.append(el("span", undefined, "New"), kind, name, create);
    const cancel = button("Cancel", "", () => { this.ask.hidden = true; });
    form.append(row1, row2, fields, cancel);
    form.onkeydown = (e) => {
      e.stopPropagation();
      if (e.key === "Escape") cancel.click();
    };
    this.ask.replaceChildren(form);
    this.ask.hidden = false;
    existing.focus();
  }

  // ---- the canvas: pointer and keys ----

  /** A pointer position in canvas pixels. */
  private at(e: PointerEvent): { x: number; y: number } {
    const b = this.stage.getBoundingClientRect();
    return { x: (e.clientX - b.left) / this.scale, y: (e.clientY - b.top) / this.scale };
  }

  private wireStage(): void {
    this.stage.addEventListener("pointerdown", (e) => {
      if (e.button !== 0 || !this.cfg) return;
      const target = e.target as HTMLElement;
      const box = target.closest<HTMLElement>(".ed-box");
      if (!box) { this.select(null); return; }
      const i = Number(box.dataset.index);
      const item = this.scene()?.items[i];
      if (!item) return;
      this.element.focus({ preventScroll: true });
      this.select(i);
      if (item.locked) return;
      const handle = (target.dataset.handle as Handle | undefined) ?? null;
      const size = sourceSize(item, this.cfg);
      let kind: DragKind = handle ? (e.altKey ? "crop" : "resize") : "move";
      if (kind === "crop" && !size) {
        this.show("The engine hasn't seen a frame from this source yet, so it can't be cropped by dragging. Use the crop numbers.", "info");
        kind = "resize";
      }
      const rect = itemRect(item, this.cfg);
      this.drag = { kind, index: i, handle, pointer: e.pointerId, start: this.at(e), startRect: rect, rect, crop: cropOf(item), size, moved: false };
      this.stage.setPointerCapture(e.pointerId);
      e.preventDefault();
    });
    this.stage.addEventListener("pointermove", (e) => {
      const d = this.drag;
      if (!d || e.pointerId !== d.pointer || !this.cfg) return;
      const p = this.at(e);
      const dx = p.x - d.start.x, dy = p.y - d.start.y;
      if (!d.moved && Math.hypot(dx, dy) * this.scale < 2) return;
      d.moved = true;
      const scene = this.scene()!;
      const others = scene.items.flatMap((it, j) => (j !== d.index && isVisible(it) && hasPicture(it, this.cfg!) ? [itemRect(it, this.cfg!)] : []));
      const lines = snapLines(this.cfg.canvas, others);
      const snap = !(e.ctrlKey || e.metaKey);
      const threshold = SNAP_PX / this.scale;
      let guides: Guides = { x: null, y: null };
      if (d.kind === "move") {
        const r = moveRect(d.startRect, dx, dy);
        ({ rect: d.rect, guides } = snap ? snapMove(r, lines, threshold) : { rect: r, guides });
      } else if (d.kind === "resize") {
        const keepAspect = isCorner(d.handle!) && !e.shiftKey;
        const r = resizeRect(d.startRect, d.handle!, dx, dy, { keepAspect });
        ({ rect: d.rect, guides } = snap ? snapResize(r, d.handle!, lines, threshold, keepAspect) : { rect: r, guides });
      } else {
        const item = scene.items[d.index];
        const c = cropDrag(item, d.startRect, d.size!, d.handle!, dx, dy);
        d.rect = c.rect;
        d.crop = c.crop;
      }
      const box = this.boxes.querySelector<HTMLElement>(`.ed-box[data-index="${d.index}"]`);
      if (box) this.place(box, d.rect);
      this.showGuides(guides);
    });
    const end = (e: PointerEvent) => {
      const d = this.drag;
      if (!d || e.pointerId !== d.pointer) return;
      this.drag = null;
      this.showGuides({ x: null, y: null });
      if (!d.moved) return this.render();
      const item = this.scene()?.items[d.index];
      if (!item) return this.render();
      const patch: ItemPatch = { transform: transformFor(d.rect, item.transform) };
      if (d.kind === "crop") patch.crop = d.crop;
      this.patch(d.index, patch);
    };
    this.stage.addEventListener("pointerup", end);
    this.stage.addEventListener("pointercancel", (e) => {
      if (this.drag && e.pointerId === this.drag.pointer) {
        this.drag = null;
        this.showGuides({ x: null, y: null });
        this.render();
      }
    });
  }

  private showGuides(g: Guides): void {
    const k = this.scale;
    this.guideX.hidden = g.x === null;
    this.guideY.hidden = g.y === null;
    if (g.x !== null) this.guideX.style.left = `${g.x * k}px`;
    if (g.y !== null) this.guideY.style.top = `${g.y * k}px`;
  }

  private onKey(e: KeyboardEvent): void {
    const typing = (e.target as HTMLElement).closest("input, select, textarea");
    const mod = e.ctrlKey || e.metaKey;
    if (mod && e.key.toLowerCase() === "z") {
      if (typing) return;
      e.preventDefault();
      void this.history(e.shiftKey ? "edit.redo" : "edit.undo");
      return;
    }
    if (mod && e.key.toLowerCase() === "y") {
      if (typing) return;
      e.preventDefault();
      void this.history("edit.redo");
      return;
    }
    if (typing || this.sel === null || !this.cfg) return;
    if (e.key === "Delete" || e.key === "Backspace") {
      e.preventDefault();
      this.removeSelected();
      return;
    }
    if (e.key === "Escape") { this.select(null); return; }
    const item = this.scene()?.items[this.sel];
    if (!item || item.locked) return;
    const from = this.nudged?.index === this.sel ? this.nudged.rect : itemRect(item, this.cfg);
    const r = nudge(from, e.key, e.shiftKey ? 10 : 1);
    if (!r) return;
    e.preventDefault();
    if (this.nudged) clearTimeout(this.nudged.timer);
    this.nudged = { index: this.sel, rect: r, timer: setTimeout(() => this.flushNudge(), NUDGE_COMMIT_MS) };
    const box = this.boxes.querySelector<HTMLElement>(`.ed-box[data-index="${this.sel}"]`);
    if (box) this.place(box, r);
  }

  /** Sends arrow-key moves as one edit. */
  private flushNudge(): void {
    const n = this.nudged;
    if (!n) return;
    clearTimeout(n.timer);
    this.nudged = null;
    const item = this.scene()?.items[n.index];
    if (item) this.patch(n.index, { transform: transformFor(n.rect, item.transform) });
  }
}

// ---- small form pieces ----

function num(label: string, value: number, onChange: (v: number) => void, step = 0.01): HTMLLabelElement {
  const l = el("label", "ed-field");
  const input = el("input");
  input.type = "number";
  input.step = String(step);
  input.value = String(Math.round(value * 100) / 100);
  input.onchange = () => {
    const v = Number(input.value);
    if (input.value.trim() !== "" && Number.isFinite(v)) onChange(v);
  };
  input.onkeydown = (e) => e.stopPropagation();
  input.dataset.field = label;
  l.append(el("span", undefined, label), input);
  return l;
}

function choice(label: string, values: readonly string[], value: string, onChange: (v: string) => void, text: (v: string) => string = (v) => v): HTMLLabelElement {
  const l = el("label", "ed-field");
  const select = el("select");
  for (const v of values) {
    const o = el("option", undefined, text(v));
    o.value = v;
    select.append(o);
  }
  select.value = value;
  select.onchange = () => onChange(select.value);
  select.dataset.field = label;
  l.append(el("span", undefined, label), select);
  return l;
}
