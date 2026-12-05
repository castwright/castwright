// SPDX-License-Identifier: AGPL-3.0-or-later
// The engine's edit ops (`castwright_core::edit::Op`) as the editor builds them, plus the
// bookkeeping around them: the layer list's top-first order against the config's bottom-first
// indices, fresh ids, and copies of items and scenes. Every op goes to `edit.apply`; the engine
// keeps the undo history, so undo and redo are `edit.undo` and `edit.redo`.

import type { Filter } from "./filters";
import type { Crop, Scene, SceneItem, Source, Transform } from "./model";

export type ItemPatch = {
  name?: string | null;
  transform?: Transform | null;
  crop?: Required<Crop>;
  rotation?: number;
  alpha?: number;
  visible?: boolean;
  locked?: boolean;
  filters?: Filter[];
  filters_off?: Filter[];
};

export type Op =
  | ({ op: "set-item"; scene: string; index: number } & ItemPatch)
  | { op: "move-item"; scene: string; from: number; to: number }
  | { op: "add-item"; scene: string; index: number; item: SceneItem }
  | { op: "remove-item"; scene: string; index: number }
  | { op: "add-scene"; index: number; scene: Scene }
  | { op: "remove-scene"; id: string }
  | { op: "rename-scene"; id: string; name: string }
  | { op: "duplicate-scene"; id: string; new_id: string; name: string }
  | { op: "add-source"; index: number; source: Source }
  | { op: "batch"; ops: Op[] };

export const setItem = (scene: string, index: number, patch: ItemPatch): Op => ({ op: "set-item", scene, index, ...patch });

export const moveItem = (scene: string, from: number, to: number): Op => ({ op: "move-item", scene, from, to });

export const removeItem = (scene: string, index: number): Op => ({ op: "remove-item", scene, index });

/** A new item on top of the scene. */
export const addItemOnTop = (scene: Scene, item: SceneItem): Op => ({ op: "add-item", scene: scene.id, index: scene.items.length, item });

/** How far a duplicate lands from its original, so it doesn't hide exactly behind it. */
export const DUPLICATE_OFFSET = 32;

/** A copy of item `index`, just above it, nudged down and right when it has a box. */
export function duplicateItem(scene: Scene, index: number): Op {
  const item: SceneItem = structuredClone(scene.items[index]);
  if (item.transform) item.transform = { ...item.transform, x: item.transform.x + DUPLICATE_OFFSET, y: item.transform.y + DUPLICATE_OFFSET };
  if (item.name) item.name = `${item.name} copy`;
  delete item.locked;
  return { op: "add-item", scene: scene.id, index: index + 1, item };
}

// ---- layer order ----

/** The layer list shows the top item first; the config counts from the bottom. */
export const layerToIndex = (layer: number, count: number): number => count - 1 - layer;
export const indexToLayer = layerToIndex;

/** Where `index` ends up after moving `from` to `to` (to follow a selection). */
export function indexAfterMove(index: number, from: number, to: number): number {
  if (index === from) return to;
  if (from < index && index <= to) return index - 1;
  if (to <= index && index < from) return index + 1;
  return index;
}

/** The move-item for dragging layer `fromLayer` onto `toLayer` in the top-first list, or null
 * when it stays put. */
export function reorderLayers(scene: Scene, fromLayer: number, toLayer: number): Op | null {
  const n = scene.items.length;
  const from = layerToIndex(fromLayer, n), to = layerToIndex(Math.max(0, Math.min(n - 1, toLayer)), n);
  return from === to ? null : moveItem(scene.id, from, to);
}

export type Step = "up" | "down" | "top" | "bottom";

/** Raising or lowering item `index` in its scene: "up" is towards the top of the stack. */
export function stepItem(scene: Scene, index: number, step: Step): Op | null {
  const last = scene.items.length - 1;
  const to = { up: index + 1, down: index - 1, top: last, bottom: 0 }[step];
  if (to < 0 || to > last || to === index) return null;
  return moveItem(scene.id, index, to);
}

// ---- ids and new things ----

/** A config id from a display name: lower case, words joined by dashes. */
export function slug(name: string): string {
  const s = name.toLowerCase().normalize("NFKD").replace(/[̀-ͯ]/g, "")
    .replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "");
  return s || "item";
}

/** `slug(name)`, or with `-2`, `-3`… when that's taken. */
export function freshId(name: string, taken: Iterable<string>): string {
  const used = new Set(taken);
  const base = slug(name);
  if (!used.has(base)) return base;
  for (let n = 2; ; n++) if (!used.has(`${base}-${n}`)) return `${base}-${n}`;
}

/** A new, empty scene at the end of the list. */
export function addScene(scenes: Scene[], name: string): Op {
  const id = freshId(name, scenes.map((s) => s.id));
  return { op: "add-scene", index: scenes.length, scene: { id, name, items: [] } };
}

export function duplicateScene(scenes: Scene[], id: string): Op {
  const orig = scenes.find((s) => s.id === id);
  const name = `${orig?.name ?? id} copy`;
  return { op: "duplicate-scene", id, new_id: freshId(name, scenes.map((s) => s.id)), name };
}

/** The settings each kind of new source asks for, in the add-source form. */
export interface Field { key: string; label: string; type: "text" | "number" | "color" | "checkbox"; value: string | number | boolean }

export const NEW_SOURCE_KINDS: Record<string, { label: string; fields: Field[] }> = {
  color: { label: "Colour", fields: [{ key: "color", label: "Colour", type: "color", value: "#202020" }] },
  image: { label: "Image", fields: [{ key: "path", label: "File", type: "text", value: "" }] },
  text: {
    label: "Text",
    fields: [
      { key: "text", label: "Text", type: "text", value: "" },
      { key: "width", label: "Width", type: "number", value: 800 },
      { key: "height", label: "Height", type: "number", value: 120 },
      { key: "size", label: "Font size", type: "number", value: 64 },
    ],
  },
  browser: {
    label: "Web page",
    fields: [
      { key: "url", label: "URL", type: "text", value: "" },
      { key: "width", label: "Width", type: "number", value: 1920 },
      { key: "height", label: "Height", type: "number", value: 1080 },
    ],
  },
  media: {
    label: "Media file",
    fields: [
      { key: "path", label: "File", type: "text", value: "" },
      { key: "loop", label: "Loop", type: "checkbox", value: true },
    ],
  },
  "test-pattern": {
    label: "Test pattern",
    fields: [
      { key: "pattern", label: "Pattern", type: "text", value: "smpte" },
      { key: "width", label: "Width", type: "number", value: 1280 },
      { key: "height", label: "Height", type: "number", value: 720 },
    ],
  },
};

/** A new source of `kind` from the form's values; empty text fields are left out so the
 * engine's own checks name what's missing. */
export function newSource(kind: string, name: string, values: Record<string, string | number | boolean>, taken: Iterable<string>): Source {
  const src: Source = { id: freshId(name, taken), name, kind };
  for (const f of NEW_SOURCE_KINDS[kind]?.fields ?? []) {
    const v = values[f.key] ?? f.value;
    if (f.type === "number") {
      const n = Number(v);
      if (Number.isFinite(n) && n > 0) src[f.key] = Math.round(n);
    } else if (f.type === "checkbox") {
      src[f.key] = !!v;
    } else if (String(v).trim()) {
      src[f.key] = String(v).trim();
    }
  }
  return src;
}

/** Puts a new source in the config and on top of `scene`, as one change (one undo). */
export function addNewSource(scene: Scene, sources: Source[], source: Source, transform: Transform | null): Op {
  const item: SceneItem = { source: source.id };
  if (transform) item.transform = transform;
  return {
    op: "batch",
    ops: [
      { op: "add-source", index: sources.length, source },
      addItemOnTop(scene, item),
    ],
  };
}

/** An existing source (or another scene, nested) on top of `scene`. */
export function addExisting(scene: Scene, target: { source?: string; scene?: string }, transform: Transform | null): Op {
  const item: SceneItem = target.scene ? { scene: target.scene } : { source: target.source };
  if (transform) item.transform = transform;
  return addItemOnTop(scene, item);
}

/** Applies a set-item patch to a local copy of the item, so the canvas shows the change before
 * the engine's answer arrives. */
export function patchItem(item: SceneItem, patch: ItemPatch): SceneItem {
  const out: SceneItem = { ...item };
  for (const [k, v] of Object.entries(patch)) {
    if (v === null) delete out[k];
    else if (v !== undefined) out[k] = v;
  }
  return out;
}
