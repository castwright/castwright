// SPDX-License-Identifier: AGPL-3.0-or-later
import { describe, expect, it } from "vitest";
import type { Scene, Source } from "../src/editor/model";
import { hasPicture, itemLabel, sourceHasPicture } from "../src/editor/model";
import {
  addExisting, addNewSource, addScene, duplicateItem, duplicateScene, freshId, indexAfterMove, layerToIndex, newSource,
  patchItem, reorderLayers, setItem, slug, stepItem,
} from "../src/editor/ops";

const scene = (): Scene => ({
  id: "scope",
  name: "Scope Camera",
  items: [
    { source: "hud", transform: { x: 0, y: 0, width: 1920, height: 1080 } },
    { source: "meter", name: "Meter", transform: { x: 1520, y: 0, width: 400, height: 200 }, locked: true },
    { scene: "overlay" },
  ],
});
const sources: Source[] = [
  { id: "hud", name: "BenchHud", kind: "v4l2" },
  { id: "meter", name: "HUD Meter", kind: "browser", width: 400, height: 200 },
];

describe("item ops", () => {
  it("builds set-item as the engine's flattened patch", () => {
    expect(setItem("scope", 1, { visible: false, name: null })).toEqual({ op: "set-item", scene: "scope", index: 1, visible: false, name: null });
    expect(JSON.stringify(setItem("scope", 0, { transform: null }))).toBe('{"op":"set-item","scene":"scope","index":0,"transform":null}');
  });

  it("duplicates just above, nudged, unlocked and labelled as a copy", () => {
    expect(duplicateItem(scene(), 1)).toEqual({
      op: "add-item", scene: "scope", index: 2,
      item: { source: "meter", name: "Meter copy", transform: { x: 1552, y: 32, width: 400, height: 200 } },
    });
    // A nested scene with no box is copied as it is.
    expect(duplicateItem(scene(), 2)).toEqual({ op: "add-item", scene: "scope", index: 3, item: { scene: "overlay" } });
  });

  it("doesn't touch the original when duplicating", () => {
    const s = scene();
    duplicateItem(s, 1);
    expect(s.items[1].transform!.x).toBe(1520);
    expect(s.items[1].locked).toBe(true);
  });

  it("adds new and existing sources on top, a new one in a single batch", () => {
    const src = newSource("color", "Backdrop", { color: "#112233" }, sources.map((s) => s.id));
    expect(src).toEqual({ id: "backdrop", name: "Backdrop", kind: "color", color: "#112233" });
    expect(addNewSource(scene(), sources, src, { x: 0, y: 0, width: 1920, height: 1080 })).toEqual({
      op: "batch",
      ops: [
        { op: "add-source", index: 2, source: src },
        { op: "add-item", scene: "scope", index: 3, item: { source: "backdrop", transform: { x: 0, y: 0, width: 1920, height: 1080 } } },
      ],
    });
    expect(addExisting(scene(), { scene: "intro" }, null)).toEqual({ op: "add-item", scene: "scope", index: 3, item: { scene: "intro" } });
  });

  it("fills a new source's settings from its form, dropping blanks and bad numbers", () => {
    expect(newSource("text", "Caption", { text: "  hello ", width: "800.4", height: "-3" }, [])).toEqual({
      id: "caption", name: "Caption", kind: "text", text: "hello", width: 800, size: 64,
    });
    expect(newSource("image", "Logo", { path: "" }, [])).toEqual({ id: "logo", name: "Logo", kind: "image" });
    expect(newSource("media", "Music", { path: "/m.wav", loop: false }, [])).toMatchObject({ loop: false });
  });

  it("applies a patch locally, null removing the field", () => {
    const item = scene().items[1];
    expect(patchItem(item, { name: null, visible: false, locked: undefined })).toEqual({
      source: "meter", transform: item.transform, locked: true, visible: false,
    });
  });
});

describe("layer order", () => {
  it("maps the top-first list to bottom-first indices", () => {
    expect(layerToIndex(0, 3)).toBe(2);
    expect(layerToIndex(2, 3)).toBe(0);
  });

  it("reorders by layer, or not at all", () => {
    // Dragging the top layer (index 2) to the bottom of the list (index 0).
    expect(reorderLayers(scene(), 0, 2)).toEqual({ op: "move-item", scene: "scope", from: 2, to: 0 });
    expect(reorderLayers(scene(), 1, 1)).toBeNull();
    expect(reorderLayers(scene(), 2, 99)).toBeNull();
  });

  it("steps an item up, down, to the top and the bottom", () => {
    expect(stepItem(scene(), 0, "up")).toEqual({ op: "move-item", scene: "scope", from: 0, to: 1 });
    expect(stepItem(scene(), 0, "down")).toBeNull();
    expect(stepItem(scene(), 0, "top")).toEqual({ op: "move-item", scene: "scope", from: 0, to: 2 });
    expect(stepItem(scene(), 2, "up")).toBeNull();
    expect(stepItem(scene(), 2, "bottom")).toEqual({ op: "move-item", scene: "scope", from: 2, to: 0 });
  });

  it("follows the selection through a move", () => {
    expect(indexAfterMove(2, 2, 0)).toBe(0);
    expect(indexAfterMove(0, 2, 0)).toBe(1);
    expect(indexAfterMove(1, 0, 2)).toBe(0);
    expect(indexAfterMove(3, 0, 2)).toBe(3);
  });
});

describe("scenes and ids", () => {
  it("makes ids from names, numbering clashes", () => {
    expect(slug("Scope Camera (wide)!")).toBe("scope-camera-wide");
    expect(slug("Café")).toBe("cafe");
    expect(slug("***")).toBe("item");
    expect(freshId("Scope", ["scope", "scope-2"])).toBe("scope-3");
  });

  it("adds and duplicates scenes with fresh ids", () => {
    const scenes = [scene()];
    expect(addScene(scenes, "Scope Camera")).toEqual({ op: "add-scene", index: 1, scene: { id: "scope-camera", name: "Scope Camera", items: [] } });
    expect(duplicateScene(scenes, "scope")).toEqual({ op: "duplicate-scene", id: "scope", new_id: "scope-camera-copy", name: "Scope Camera copy" });
  });

  it("labels layers by their own name, else the source's or the scene's", () => {
    const cfg = { sources, scenes: [scene(), { id: "overlay", name: "Overlay", items: [] }] };
    expect(scene().items.map((i) => itemLabel(i, cfg))).toEqual(["BenchHud", "Meter", "Overlay"]);
  });
});

describe("sound-only items", () => {
  it("knows mics and audio files have no picture, as the engine does", () => {
    expect(sourceHasPicture({ kind: "pipewire-audio" })).toBe(false);
    expect(sourceHasPicture({ kind: "media", path: "/home/x/Music/chillsong.WAV" })).toBe(false);
    expect(sourceHasPicture({ kind: "media", path: "/srv/a.b/intro.mp4" })).toBe(true);
    expect(sourceHasPicture({ kind: "media", path: "C:\\clips\\theme.flac" })).toBe(false);
    expect(sourceHasPicture({ kind: "media", path: "/srv/noext" })).toBe(true);
    expect(sourceHasPicture({ kind: "v4l2" })).toBe(true);
    const cfg = { sources: [{ id: "mic", name: "DJI Mic", kind: "pipewire-audio" }, { id: "cam", name: "Cam", kind: "v4l2" }] };
    expect(hasPicture({ source: "mic" }, cfg)).toBe(false);
    expect(hasPicture({ source: "cam" }, cfg)).toBe(true);
    expect(hasPicture({ scene: "other" }, cfg)).toBe(true);
  });

  it("adds a sound-only item without a box, and a box can be cleared", () => {
    const op = addExisting(scene(), { source: "mic" }, null) as { op: string; item: Record<string, unknown> };
    expect(op.item).toEqual({ source: "mic" });
    expect(setItem("scope", 0, { transform: null })).toMatchObject({ op: "set-item", transform: null });
    expect(patchItem({ source: "mic", transform: { x: 0, y: 0, width: 1920, height: 1080 } }, { transform: null })).toEqual({ source: "mic" });
  });
});
