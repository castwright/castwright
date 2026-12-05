// SPDX-License-Identifier: AGPL-3.0-or-later
// Small pure helpers the panels share: clocks, meter scales, health lines.

import type { Unit } from "./engine";

/** `h:mm:ss`. */
export function clock(secs: number): string {
  const s = Math.max(0, Math.floor(secs));
  const h = Math.floor(s / 3600), m = Math.floor(s / 60) % 60;
  return `${h}:${String(m).padStart(2, "0")}:${String(s % 60).padStart(2, "0")}`;
}

/** Where the meters bottom out. */
export const DB_FLOOR = -60;

/** A peak in dBFS as a meter width, 0–100. Silence (`null`) and anything under the floor is 0. */
export function dbToPct(db: number | null | undefined): number {
  if (db === null || db === undefined || db <= DB_FLOOR) return 0;
  return Math.min(100, (1 - db / DB_FLOOR) * 100);
}

/** A strip's linear volume (0–2) in dB, as the fader shows it. */
export function volDb(v: number): string {
  return v <= 0 ? "−∞ dB" : `${(20 * Math.log10(v)).toFixed(1)} dB`;
}

export type Role = "source" | "output" | "recording" | "encoder" | "core";

/** One health line for a unit: why it's down, how fast it's going, how often it restarted. */
export function unitMeta(u: Unit | undefined, role: Role): string {
  if (!u) return "";
  const bits: string[] = [];
  // GStreamer errors trail a long debug suffix; the first sentence is the useful part.
  if (u.state === "offline" && u.reason) bits.push(u.reason.split(" (")[0]);
  if (u.state === "offline" && u.retry_in_ms) bits.push(`retry in ${Math.ceil(u.retry_in_ms / 1000)} s`);
  if (role === "output" && u.kbps !== undefined) bits.push(`${Math.round(u.kbps).toLocaleString("en-US")} kbps`);
  if (role === "output" && u.backlog_ms) bits.push(`${Math.round(u.backlog_ms)} ms queued`);
  // Encoders and recordings count audio and video packets together; that's not a frame rate.
  if ((role === "source" || role === "core") && u.fps) bits.push(`${u.fps.toFixed(0)} fps`);
  if (u.restarts) {
    const word = role === "output" ? "reconnect" : "restart";
    bits.push(`${u.restarts} ${word}${u.restarts === 1 ? "" : "s"}`);
  }
  if (u.down_for_ms) bits.push(`down ${Math.round(u.down_for_ms / 1000)} s`);
  return bits.join(" · ");
}

/** The preview's width for a panel: its device pixels, in 160-px steps (so a drag doesn't
 * restart the stream every pixel), between 320 and 1280. */
export function previewWidth(cssWidth: number, dpr: number): number {
  const px = Math.round(cssWidth * dpr);
  return Math.min(1280, Math.max(320, Math.ceil(px / 160) * 160));
}
