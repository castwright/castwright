// SPDX-License-Identifier: AGPL-3.0-or-later
// The scene editor's view of the engine's config, as `edit.config` returns it: the canvas,
// every scene and source as written in the file, and the frame size of each running source.
// Fields the engine leaves out when they hold their default (a zero crop, rotation 0, alpha 1,
// visible) are optional here, with the defaults below.

export type Fit = "stretch" | "contain";
export type Anchor =
  | "top-left" | "top" | "top-right"
  | "left" | "center" | "right"
  | "bottom-left" | "bottom" | "bottom-right";

export const ANCHORS: Anchor[] = [
  "top-left", "top", "top-right",
  "left", "center", "right",
  "bottom-left", "bottom", "bottom-right",
];

export interface Transform {
  x: number;
  y: number;
  width: number;
  height: number;
  fit?: Fit;
  anchor?: Anchor;
}

export interface Crop { left?: number; top?: number; right?: number; bottom?: number }

export interface SceneItem {
  name?: string;
  source?: string;
  scene?: string;
  transform?: Transform | null;
  crop?: Crop;
  rotation?: number;
  alpha?: number;
  visible?: boolean;
  locked?: boolean;
  [k: string]: unknown;
}

export interface Scene {
  id: string;
  name: string;
  items: SceneItem[];
  profiles?: string[];
  [k: string]: unknown;
}

export interface Source {
  id: string;
  name: string;
  kind: string;
  width?: number;
  height?: number;
  [k: string]: unknown;
}

export interface Canvas { width: number; height: number; fps: number }

export interface EditConfig {
  seq: number;
  can_undo: boolean;
  can_redo: boolean;
  canvas: Canvas;
  program_scene?: string | null;
  sources: Source[];
  scenes: Scene[];
  /** Source id → [width, height] of its latest frame, for sources that have one. */
  sizes: Record<string, [number, number]>;
}

export const cropOf = (item: SceneItem): Required<Crop> => ({
  left: item.crop?.left ?? 0,
  top: item.crop?.top ?? 0,
  right: item.crop?.right ?? 0,
  bottom: item.crop?.bottom ?? 0,
});

export const rotationOf = (item: SceneItem): 0 | 90 | 180 | 270 => {
  const r = (((item.rotation ?? 0) % 360) + 360) % 360;
  return (r === 90 || r === 180 || r === 270 ? r : 0);
};

export const isVisible = (item: SceneItem): boolean => item.visible !== false;

/** What the layer list calls an item: its own label, else its source's or scene's name. */
export function itemLabel(item: SceneItem, cfg: Pick<EditConfig, "sources" | "scenes">): string {
  if (item.name) return item.name;
  if (item.source) return cfg.sources.find((s) => s.id === item.source)?.name ?? item.source;
  if (item.scene) return cfg.scenes.find((s) => s.id === item.scene)?.name ?? item.scene;
  return "(nothing)";
}

/** Audio file extensions, as the engine's `SourceKind::has_video` has them. */
const AUDIO_EXTENSIONS = ["wav", "mp3", "flac", "ogg", "oga", "opus", "m4a", "aac"];

/** Whether a source makes a picture. Mics (`pipewire-audio`) and audio files (`media` with an
 * audio extension) are sound only: they sit in a scene for the mix, with no box. Mirrors the
 * engine's `SourceKind::has_video`. */
export function sourceHasPicture(src: Pick<Source, "kind"> & { path?: unknown }): boolean {
  if (src.kind === "pipewire-audio") return false;
  if (src.kind === "media" && typeof src.path === "string") {
    const ext = src.path.split(/[\\/]/).pop()?.split(".");
    if (ext && ext.length > 1 && AUDIO_EXTENSIONS.includes(ext.pop()!.toLowerCase())) return false;
  }
  return true;
}

export const hasPicture = (item: SceneItem, cfg: Pick<EditConfig, "sources">): boolean => {
  if (item.scene) return true;
  const src = cfg.sources.find((s) => s.id === item.source);
  return !src || sourceHasPicture(src);
};
