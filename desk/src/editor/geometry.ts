// SPDX-License-Identifier: AGPL-3.0-or-later
// The scene editor's geometry, all in canvas pixels: where an item sits, moving and resizing
// its box, snapping to the canvas and to other items, and cropping by dragging an edge. Pure
// functions, so the canvas UI only turns pointer positions into calls here.

import { cropOf, rotationOf, type Canvas, type Crop, type EditConfig, type SceneItem, type Transform } from "./model";

export interface Rect { x: number; y: number; w: number; h: number }
export type Size = [number, number];

/** A resize handle: the edges it moves. */
export type Handle = "n" | "s" | "e" | "w" | "ne" | "nw" | "se" | "sw";
export const HANDLES: Handle[] = ["nw", "n", "ne", "e", "se", "s", "sw", "w"];

export const right = (r: Rect) => r.x + r.w;
export const bottom = (r: Rect) => r.y + r.h;

/** The smallest box the editor will make, in canvas pixels. */
export const MIN_SIZE = 8;

// ---- where things are ----

/** A source's frame size: measured on the running engine, else what its settings say. A nested
 * scene is the canvas size. `null` when nothing says. */
export function sourceSize(item: SceneItem, cfg: Pick<EditConfig, "sources" | "sizes" | "canvas">): Size | null {
  if (item.scene) return [cfg.canvas.width, cfg.canvas.height];
  if (!item.source) return null;
  const measured = cfg.sizes[item.source];
  if (measured) return measured;
  const src = cfg.sources.find((s) => s.id === item.source);
  if (src && typeof src.width === "number" && typeof src.height === "number") return [src.width, src.height];
  return null;
}

/** The part of the source that's drawn, as [width, height] after the crop and the rotation. */
export function visibleSize(size: Size, crop: Crop, rotation: number): Size {
  const c = { left: crop.left ?? 0, top: crop.top ?? 0, right: crop.right ?? 0, bottom: crop.bottom ?? 0 };
  const w = Math.max(1, size[0] - c.left - c.right);
  const h = Math.max(1, size[1] - c.top - c.bottom);
  return rotation === 90 || rotation === 270 ? [h, w] : [w, h];
}

/** The item's box on the canvas. Without a transform the engine draws it at its own size from
 * the top-left; an item of unknown size is shown filling the canvas. */
export function itemRect(item: SceneItem, cfg: Pick<EditConfig, "sources" | "sizes" | "canvas">): Rect {
  const t = item.transform;
  if (t) return { x: t.x, y: t.y, w: t.width, h: t.height };
  const size = sourceSize(item, cfg);
  if (!size) return { x: 0, y: 0, w: cfg.canvas.width, h: cfg.canvas.height };
  const [w, h] = visibleSize(size, cropOf(item), rotationOf(item));
  return { x: 0, y: 0, w, h };
}

/** Where the picture lands inside its box: the whole box when stretched, else scaled to fit
 * and pinned at the anchor. `aspect` is the visible picture's width / height. */
export function pictureRect(box: Rect, t: Pick<Transform, "fit" | "anchor"> | null | undefined, aspect: number | null): Rect {
  if (!t || (t.fit ?? "stretch") === "stretch" || !aspect || !(aspect > 0)) return { ...box };
  const scale = Math.min(box.w / aspect, box.h);
  const w = scale * aspect, h = scale;
  const [fx, fy] = anchorFractions(t.anchor ?? "center");
  return { x: box.x + (box.w - w) * fx, y: box.y + (box.h - h) * fy, w, h };
}

export function anchorFractions(a: string): [number, number] {
  const fx = a.endsWith("left") ? 0 : a.endsWith("right") ? 1 : 0.5;
  const fy = a.startsWith("top") ? 0 : a.startsWith("bottom") ? 1 : 0.5;
  return [fx, fy];
}

// ---- move and resize ----

export const moveRect = (r: Rect, dx: number, dy: number): Rect => ({ ...r, x: r.x + dx, y: r.y + dy });

export interface ResizeOptions {
  /** Keep the box's width/height ratio (corner handles; edges stretch). */
  keepAspect?: boolean;
  /** Grow and shrink about the box's centre. */
  fromCenter?: boolean;
}

const movesLeft = (h: Handle) => h.includes("w");
const movesRight = (h: Handle) => h.includes("e");
const movesTop = (h: Handle) => h.includes("n");
const movesBottom = (h: Handle) => h.includes("s");
export const isCorner = (h: Handle) => h.length === 2;

/** `r` resized by dragging `handle` by (dx, dy). The opposite edge stays put (the centre does
 * with `fromCenter`), and the box never shrinks below [`MIN_SIZE`] or flips. */
export function resizeRect(r: Rect, handle: Handle, dx: number, dy: number, o: ResizeOptions = {}): Rect {
  const k = o.fromCenter ? 2 : 1;
  let w = r.w, h = r.h;
  if (movesRight(handle)) w += dx * k;
  if (movesLeft(handle)) w -= dx * k;
  if (movesBottom(handle)) h += dy * k;
  if (movesTop(handle)) h -= dy * k;
  w = Math.max(MIN_SIZE, w);
  h = Math.max(MIN_SIZE, h);
  if (o.keepAspect && isCorner(handle) && r.w > 0 && r.h > 0) {
    const aspect = r.w / r.h;
    // Follow whichever side the pointer moved further, relative to the box.
    if (Math.abs(w / r.w - 1) >= Math.abs(h / r.h - 1)) h = w / aspect;
    else w = h * aspect;
    if (w < MIN_SIZE) { w = MIN_SIZE; h = w / aspect; }
    if (h < MIN_SIZE) { h = MIN_SIZE; w = h * aspect; }
  }
  return place(r, handle, w, h, !!o.fromCenter);
}

/** A box of size w×h that keeps `r`'s fixed edges (or centre) for `handle`. */
function place(r: Rect, handle: Handle, w: number, h: number, fromCenter: boolean): Rect {
  if (fromCenter) return { x: r.x + (r.w - w) / 2, y: r.y + (r.h - h) / 2, w, h };
  const x = movesLeft(handle) ? right(r) - w : movesRight(handle) ? r.x : r.x + (r.w - w) / 2;
  const y = movesTop(handle) ? bottom(r) - h : movesBottom(handle) ? r.y : r.y + (r.h - h) / 2;
  return { x, y, w, h };
}

// ---- snapping ----

/** Lines things snap to: x positions of vertical lines, y positions of horizontal ones. */
export interface SnapLines { xs: number[]; ys: number[] }

/** The canvas's edges and centre lines, and each other box's edges and centre. */
export function snapLines(canvas: Pick<Canvas, "width" | "height">, others: Rect[]): SnapLines {
  const xs = [0, canvas.width / 2, canvas.width];
  const ys = [0, canvas.height / 2, canvas.height];
  for (const o of others) {
    xs.push(o.x, o.x + o.w / 2, right(o));
    ys.push(o.y, o.y + o.h / 2, bottom(o));
  }
  return { xs, ys };
}

/** The guides a snap lined up with, to draw while dragging. */
export interface Guides { x: number | null; y: number | null }

/** The nearest pull within `threshold`: the shift that lines one of `points` up with one of
 * `lines`, and the line it hit. */
function nearest(points: number[], lines: number[], threshold: number): { d: number; at: number } | null {
  let best: { d: number; at: number } | null = null;
  for (const p of points) {
    for (const l of lines) {
      const d = l - p;
      if (Math.abs(d) <= threshold && (!best || Math.abs(d) < Math.abs(best.d))) best = { d, at: l };
    }
  }
  return best;
}

/** A moved box pulled onto the nearest line: its left, centre or right edge in x, and its
 * top, middle or bottom in y, each axis on its own. */
export function snapMove(r: Rect, lines: SnapLines, threshold: number): { rect: Rect; guides: Guides } {
  const sx = nearest([r.x, r.x + r.w / 2, right(r)], lines.xs, threshold);
  const sy = nearest([r.y, r.y + r.h / 2, bottom(r)], lines.ys, threshold);
  return {
    rect: { ...r, x: r.x + (sx?.d ?? 0), y: r.y + (sy?.d ?? 0) },
    guides: { x: sx?.at ?? null, y: sy?.at ?? null },
  };
}

/** A resized box with the edges `handle` moves pulled onto the nearest line. With
 * `keepAspect` on a corner, the side that snapped wins and the other follows the ratio. */
export function snapResize(r: Rect, handle: Handle, lines: SnapLines, threshold: number, keepAspect = false): { rect: Rect; guides: Guides } {
  const sx = movesLeft(handle) ? nearest([r.x], lines.xs, threshold)
    : movesRight(handle) ? nearest([right(r)], lines.xs, threshold) : null;
  const sy = movesTop(handle) ? nearest([r.y], lines.ys, threshold)
    : movesBottom(handle) ? nearest([bottom(r)], lines.ys, threshold) : null;
  let x = r.x, y = r.y, w = r.w, h = r.h;
  if (sx && movesLeft(handle)) { x += sx.d; w -= sx.d; }
  if (sx && movesRight(handle)) w += sx.d;
  if (sy && movesTop(handle)) { y += sy.d; h -= sy.d; }
  if (sy && movesBottom(handle)) h += sy.d;
  const guides: Guides = { x: sx?.at ?? null, y: sy?.at ?? null };
  if (keepAspect && isCorner(handle) && (sx || sy) && w >= MIN_SIZE && h >= MIN_SIZE) {
    const aspect = r.w / r.h;
    const xWins = !!sx && (!sy || Math.abs(sx.d) <= Math.abs(sy.d));
    if (xWins) { h = w / aspect; guides.y = null; } else { w = h * aspect; guides.x = null; }
    return { rect: place({ x: r.x, y: r.y, w: r.w, h: r.h }, handle, w, h, false), guides };
  }
  if (w < MIN_SIZE || h < MIN_SIZE) return { rect: r, guides: { x: null, y: null } };
  return { rect: { x, y, w, h }, guides };
}

// ---- crop ----

type Side = "left" | "top" | "right" | "bottom";
const SIDES: Side[] = ["top", "right", "bottom", "left"];

/** Which side of the source shows on `boxSide` of the box after a clockwise `rotation`. A
 * quarter turn clockwise brings the source's left edge to the top. */
export function sourceSide(boxSide: Side, rotation: number): Side {
  const turns = ((rotation / 90) % 4 + 4) % 4;
  return SIDES[(SIDES.indexOf(boxSide) - turns + 4) % 4];
}

/** Dragging `handle` with crop on: the dragged edges trim (or give back) source pixels and the
 * box edge follows, so the rest of the picture stays where it is on the canvas. A contained
 * picture keeps its box and refits. Crop is whole source pixels, never negative, and always
 * leaves at least one pixel. */
export function cropDrag(
  item: SceneItem, box: Rect, size: Size, handle: Handle, dx: number, dy: number,
): { crop: Required<Crop>; rect: Rect } {
  const rot = rotationOf(item);
  const crop = cropOf(item);
  const [vw, vh] = visibleSize(size, crop, rot);
  const contain = (item.transform?.fit ?? "stretch") === "contain";
  const fitScale = Math.min(box.w / vw, box.h / vh);
  const sx = contain ? fitScale : box.w / vw;
  const sy = contain ? fitScale : box.h / vh;
  const next = { ...crop };
  const rect = { ...box };
  // Box sides the drag moves, with how far inward (canvas pixels) each moved.
  const moves: [Side, number, number][] = [];
  if (movesLeft(handle)) moves.push(["left", dx, sx]);
  if (movesRight(handle)) moves.push(["right", -dx, sx]);
  if (movesTop(handle)) moves.push(["top", dy, sy]);
  if (movesBottom(handle)) moves.push(["bottom", -dy, sy]);
  for (const [side, inward, scale] of moves) {
    const s = sourceSide(side, rot);
    const horizontalInSource = s === "left" || s === "right";
    const total = horizontalInSource ? size[0] : size[1];
    const opposite = { left: "right", right: "left", top: "bottom", bottom: "top" }[s] as Side;
    const max = total - next[opposite] - 1;
    const want = Math.round(crop[s] + inward / scale);
    next[s] = Math.min(max, Math.max(0, want));
    if (contain) continue;
    const moved = (next[s] - crop[s]) * scale;
    if (side === "left") { rect.x += moved; rect.w -= moved; }
    if (side === "right") rect.w -= moved;
    if (side === "top") { rect.y += moved; rect.h -= moved; }
    if (side === "bottom") rect.h -= moved;
  }
  return { crop: next, rect };
}

// ---- tidy numbers ----

/** Canvas coordinates as the editor stores them: to a hundredth of a pixel. */
export const tidy = (v: number): number => Math.round(v * 100) / 100;

export const tidyRect = (r: Rect): Rect => ({ x: tidy(r.x), y: tidy(r.y), w: tidy(r.w), h: tidy(r.h) });

/** A transform for `r`, keeping the item's fit and anchor. */
export function transformFor(r: Rect, old: Transform | null | undefined): Transform {
  const t: Transform = { x: tidy(r.x), y: tidy(r.y), width: tidy(r.w), height: tidy(r.h) };
  if (old?.fit && old.fit !== "stretch") t.fit = old.fit;
  if (old?.anchor && old.anchor !== "center") t.anchor = old.anchor;
  return t;
}

/** The whole canvas, or the biggest box of the picture's shape centred on it. */
export function fitToCanvas(canvas: Pick<Canvas, "width" | "height">, aspect: number | null): Rect {
  if (!aspect || !(aspect > 0)) return { x: 0, y: 0, w: canvas.width, h: canvas.height };
  const w = Math.min(canvas.width, canvas.height * aspect);
  const h = w / aspect;
  return { x: (canvas.width - w) / 2, y: (canvas.height - h) / 2, w, h };
}

/** `r` moved `step` pixels by an arrow key; `null` for any other key. */
export function nudge(r: Rect, key: string, step: number): Rect | null {
  switch (key) {
    case "ArrowLeft": return moveRect(r, -step, 0);
    case "ArrowRight": return moveRect(r, step, 0);
    case "ArrowUp": return moveRect(r, 0, -step);
    case "ArrowDown": return moveRect(r, 0, step);
  }
  return null;
}
