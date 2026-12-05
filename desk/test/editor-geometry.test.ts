// SPDX-License-Identifier: AGPL-3.0-or-later
import { describe, expect, it } from "vitest";
import {
  cropDrag, fitToCanvas, itemRect, nudge, pictureRect, resizeRect, snapLines, snapMove, snapResize,
  sourceSide, sourceSize, transformFor, visibleSize, type Rect,
} from "../src/editor/geometry";
import type { EditConfig, SceneItem } from "../src/editor/model";

const canvas = { width: 1920, height: 1080, fps: 30 };
const cfg: Pick<EditConfig, "sources" | "sizes" | "canvas"> = {
  canvas,
  sources: [
    { id: "cam", name: "Camera", kind: "v4l2" },
    { id: "page", name: "Page", kind: "browser", width: 400, height: 200 },
    { id: "unknown", name: "Unknown", kind: "srt" },
  ],
  sizes: { cam: [1280, 720] },
};
const rect = (x: number, y: number, w: number, h: number): Rect => ({ x, y, w, h });

describe("where items sit", () => {
  it("measures sources from the engine, then their settings, and nested scenes as the canvas", () => {
    expect(sourceSize({ source: "cam" }, cfg)).toEqual([1280, 720]);
    expect(sourceSize({ source: "page" }, cfg)).toEqual([400, 200]);
    expect(sourceSize({ source: "unknown" }, cfg)).toBeNull();
    expect(sourceSize({ scene: "other" }, cfg)).toEqual([1920, 1080]);
  });

  it("crops, then rotates, the visible size", () => {
    expect(visibleSize([1280, 720], { left: 80, right: 200, top: 20 }, 0)).toEqual([1000, 700]);
    expect(visibleSize([1280, 720], { left: 80, right: 200, top: 20 }, 90)).toEqual([700, 1000]);
    expect(visibleSize([10, 10], { left: 20 }, 0)).toEqual([1, 10]);
  });

  it("takes the transform as the box, or the source's own size from the top-left", () => {
    expect(itemRect({ source: "cam", transform: { x: 10, y: 20, width: 640, height: 360 } }, cfg)).toEqual(rect(10, 20, 640, 360));
    expect(itemRect({ source: "cam", crop: { right: 280 }, rotation: 270 }, cfg)).toEqual(rect(0, 0, 720, 1000));
    expect(itemRect({ source: "unknown" }, cfg)).toEqual(rect(0, 0, 1920, 1080));
  });

  it("fits a contained picture inside its box at the anchor", () => {
    const box = rect(100, 100, 400, 400);
    expect(pictureRect(box, { fit: "stretch" }, 2)).toEqual(box);
    expect(pictureRect(box, { fit: "contain" }, 2)).toEqual(rect(100, 200, 400, 200));
    expect(pictureRect(box, { fit: "contain", anchor: "top-left" }, 2)).toEqual(rect(100, 100, 400, 200));
    expect(pictureRect(box, { fit: "contain", anchor: "bottom-right" }, 0.5)).toEqual(rect(300, 100, 200, 400));
  });
});

describe("move and resize", () => {
  const r = rect(100, 100, 400, 200);

  it("moves the dragged edges and keeps the opposite ones", () => {
    expect(resizeRect(r, "e", 50, 99)).toEqual(rect(100, 100, 450, 200));
    expect(resizeRect(r, "w", 50, 0)).toEqual(rect(150, 100, 350, 200));
    expect(resizeRect(r, "n", 0, -40)).toEqual(rect(100, 60, 400, 240));
    expect(resizeRect(r, "se", 100, 10)).toEqual(rect(100, 100, 500, 210));
  });

  it("keeps the shape on corners when asked, following the bigger pull", () => {
    expect(resizeRect(r, "se", 100, 10, { keepAspect: true })).toEqual(rect(100, 100, 500, 250));
    expect(resizeRect(r, "nw", -10, -100, { keepAspect: true })).toEqual(rect(-100, 0, 600, 300));
  });

  it("grows about the centre", () => {
    expect(resizeRect(r, "e", 50, 0, { fromCenter: true })).toEqual(rect(50, 100, 500, 200));
  });

  it("never flips or shrinks below the minimum", () => {
    const tiny = resizeRect(r, "e", -1000, 0);
    expect(tiny.x).toBe(100);
    expect(tiny.w).toBe(8);
    const fromLeft = resizeRect(r, "w", 1000, 0);
    expect(fromLeft.w).toBe(8);
    expect(fromLeft.x + fromLeft.w).toBe(500);
  });
});

describe("snapping", () => {
  const lines = snapLines(canvas, [rect(1000, 500, 300, 200)]);

  it("snaps to the canvas edges and centre", () => {
    expect(snapMove(rect(6, -5, 100, 100), lines, 8)).toEqual({ rect: rect(0, 0, 100, 100), guides: { x: 0, y: 0 } });
    // Centre on centre: 905 + 55 = 960.
    expect(snapMove(rect(905, 300, 110, 100), lines, 8).rect.x).toBe(905);
    expect(snapMove(rect(903, 300, 110, 100), lines, 8)).toMatchObject({ rect: { x: 905 }, guides: { x: 960 } });
    // Right edge on the canvas's right edge.
    expect(snapMove(rect(1815, 300, 100, 100), lines, 8).rect.x).toBe(1820);
  });

  it("snaps to other items' edges and centres, the nearest line winning", () => {
    // Left edge 4 px from the other's right edge (1300); nothing else close.
    expect(snapMove(rect(1304, 20, 100, 50), lines, 8)).toEqual({ rect: rect(1300, 20, 100, 50), guides: { x: 1300, y: null } });
    // Top 3 px below the other's middle (600) and bottom 10 px past its bottom (700): the nearer wins.
    const s = snapMove(rect(200, 603, 100, 107), lines, 8);
    expect(s).toMatchObject({ rect: { y: 600 }, guides: { y: 600 } });
  });

  it("leaves a box alone beyond the threshold", () => {
    expect(snapMove(rect(50, 50, 100, 100), lines, 8)).toEqual({ rect: rect(50, 50, 100, 100), guides: { x: null, y: null } });
  });

  it("snaps only the edges a resize moves", () => {
    const s = snapResize(rect(100, 100, 1815, 200), "e", lines, 8);
    expect(s.rect).toEqual(rect(100, 100, 1820, 200));
    expect(s.guides).toEqual({ x: 1920, y: null });
    // The left edge sits near 0 but isn't being dragged.
    expect(snapResize(rect(4, 100, 200, 200), "e", lines, 8).rect.x).toBe(4);
  });

  it("keeps the shape when a corner snaps", () => {
    const s = snapResize(rect(0, 0, 1916, 1077.75), "se", lines, 8, true);
    expect(s.rect.w).toBe(1920);
    expect(s.rect.h).toBeCloseTo(1077.75 * 1920 / 1916);
  });
});

describe("crop by dragging", () => {
  const cam: SceneItem = { source: "cam", transform: { x: 0, y: 0, width: 640, height: 360 } };

  it("names the source side on each box side after a clockwise turn", () => {
    expect(sourceSide("top", 0)).toBe("top");
    expect(sourceSide("top", 90)).toBe("left");
    expect(sourceSide("right", 90)).toBe("top");
    expect(sourceSide("left", 180)).toBe("right");
    expect(sourceSide("top", 270)).toBe("right");
  });

  it("trims source pixels at the frame's scale and moves the box edge with them", () => {
    // 1280 wide drawn at 640: half scale, so 50 canvas px is 100 source px.
    const { crop, rect: r } = cropDrag(cam, rect(0, 0, 640, 360), [1280, 720], "w", 50, 0);
    expect(crop).toEqual({ left: 100, top: 0, right: 0, bottom: 0 });
    expect(r).toEqual(rect(50, 0, 590, 360));
    const se = cropDrag(cam, rect(0, 0, 640, 360), [1280, 720], "se", -20, -10);
    expect(se.crop).toEqual({ left: 0, top: 0, right: 40, bottom: 20 });
    expect(se.rect).toEqual(rect(0, 0, 620, 350));
  });

  it("gives pixels back when dragged outward, down to no crop", () => {
    const cropped = { ...cam, crop: { left: 100 } };
    expect(cropDrag(cropped, rect(50, 0, 590, 360), [1280, 720], "w", -30, 0).crop.left).toBe(40);
    expect(cropDrag(cropped, rect(50, 0, 590, 360), [1280, 720], "w", -500, 0).crop.left).toBe(0);
  });

  it("always leaves a pixel", () => {
    const { crop } = cropDrag(cam, rect(0, 0, 640, 360), [1280, 720], "e", -5000, 0);
    expect(crop.right).toBe(1279);
  });

  it("crops the source side that shows on the dragged edge of a turned item", () => {
    const turned: SceneItem = { source: "cam", rotation: 90, transform: { x: 0, y: 0, width: 360, height: 640 } };
    // The box's top is the source's left; 640 tall for 1280 source px.
    expect(cropDrag(turned, rect(0, 0, 360, 640), [1280, 720], "n", 0, 25).crop).toEqual({ left: 50, top: 0, right: 0, bottom: 0 });
  });

  it("keeps a contained item's box and refits the picture", () => {
    const fitted: SceneItem = { source: "cam", transform: { x: 0, y: 0, width: 640, height: 640, fit: "contain" } };
    const { crop, rect: r } = cropDrag(fitted, rect(0, 0, 640, 640), [1280, 720], "w", 50, 0);
    expect(crop.left).toBe(100);
    expect(r).toEqual(rect(0, 0, 640, 640));
  });
});

describe("numbers", () => {
  it("rounds to hundredths and keeps fit and anchor", () => {
    expect(transformFor(rect(1.004, 2.555, 3.3333, 4), { x: 0, y: 0, width: 1, height: 1, fit: "contain", anchor: "top" }))
      .toEqual({ x: 1, y: 2.56, width: 3.33, height: 4, fit: "contain", anchor: "top" });
    expect(transformFor(rect(0, 0, 10, 10), { x: 0, y: 0, width: 1, height: 1, fit: "stretch", anchor: "center" }))
      .toEqual({ x: 0, y: 0, width: 10, height: 10 });
  });

  it("fits a picture to the canvas, letterboxed", () => {
    expect(fitToCanvas(canvas, 16 / 9)).toEqual(rect(0, 0, 1920, 1080));
    expect(fitToCanvas(canvas, 1)).toEqual(rect(420, 0, 1080, 1080));
    expect(fitToCanvas(canvas, null)).toEqual(rect(0, 0, 1920, 1080));
  });

  it("nudges with the arrow keys", () => {
    expect(nudge(rect(0, 0, 1, 1), "ArrowRight", 10)).toEqual(rect(10, 0, 1, 1));
    expect(nudge(rect(0, 0, 1, 1), "ArrowUp", 1)).toEqual(rect(0, -1, 1, 1));
    expect(nudge(rect(0, 0, 1, 1), "a", 1)).toBeNull();
  });
});
