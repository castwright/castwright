// SPDX-License-Identifier: AGPL-3.0-or-later
// A key's look, as plain data, and its SVG. The faces are pure so the tests can check what a
// key shows for a state without Stream Deck.

export interface Face {
  /** Background. */
  bg: string;
  /** Text colour. */
  fg: string;
  /** Up to three lines; the first is drawn largest. */
  lines: string[];
  /** A coloured frame, for tally and warnings. */
  border?: string;
  /** A filled bar along the bottom, 0–1 (hold progress, volume). */
  bar?: number;
  barColor?: string;
  /** A red recording dot in the corner. */
  dot?: boolean;
}

export const C = {
  off: "#1c1c1e",
  dim: "#8e8e93",
  text: "#f2f2f7",
  red: "#d0021b",
  redDark: "#5c0a12",
  amber: "#b26a00",
  amberText: "#ffcc66",
  green: "#1e7a3a",
  blue: "#0a5bd6",
  slate: "#7a4f00",
  grey: "#3a3a3c",
} as const;

const esc = (t: string) =>
  t.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");

/** Fit a line to a key: long subjects are cut, not shrunk to dust. */
export function clip(t: string, max = 14): string {
  return t.length <= max ? t : `${t.slice(0, max - 1)}…`;
}

export function svg(f: Face): string {
  // Shrink long lines to fit the key: bold Helvetica runs about 0.62 em a character.
  const size = (i: number, t: string) => {
    const base = i === 0 ? 30 : 22;
    return Math.max(12, Math.min(base, Math.floor(126 / (0.62 * Math.max(1, t.length)))));
  };
  const n = f.lines.length;
  const ys = n === 1 ? [82] : n === 2 ? [64, 98] : [50, 82, 110];
  const text = f.lines
    .map(
      (t, i) =>
        `<text x="72" y="${ys[i]}" font-family="Helvetica Neue,Helvetica,Arial,sans-serif" font-weight="${i === 0 ? 700 : 500}" font-size="${size(i, t)}" fill="${f.fg}" text-anchor="middle">${esc(t)}</text>`,
    )
    .join("");
  const border = f.border
    ? `<rect x="4" y="4" width="136" height="136" rx="14" fill="none" stroke="${f.border}" stroke-width="8"/>`
    : "";
  const bar =
    f.bar !== undefined
      ? `<rect x="14" y="124" width="116" height="8" rx="4" fill="#000" fill-opacity="0.4"/><rect x="14" y="124" width="${Math.round(116 * Math.min(1, Math.max(0, f.bar)))}" height="8" rx="4" fill="${f.barColor ?? f.fg}"/>`
      : "";
  const dot = f.dot ? `<circle cx="120" cy="24" r="10" fill="${C.red}" stroke="#fff" stroke-width="2"/>` : "";
  return `<svg xmlns="http://www.w3.org/2000/svg" width="144" height="144" viewBox="0 0 144 144"><rect width="144" height="144" fill="${f.bg}"/>${border}${text}${bar}${dot}</svg>`;
}

export function dataUrl(f: Face): string {
  return `data:image/svg+xml;charset=utf8,${encodeURIComponent(svg(f))}`;
}

/** H:MM:SS, or M:SS under an hour. */
export function elapsed(seconds: number): string {
  const t = Math.max(0, Math.floor(seconds));
  const h = Math.floor(t / 3600);
  const m = Math.floor((t % 3600) / 60);
  const s = t % 60;
  const pad = (x: number) => String(x).padStart(2, "0");
  return h > 0 ? `${h}:${pad(m)}:${pad(s)}` : `${m}:${pad(s)}`;
}

/** Linear gain → dB for a label. */
export function db(volume: number): string {
  if (volume <= 0.001) return "−∞ dB";
  const v = Math.round(200 * Math.log10(volume)) / 10;
  return `${v > 0 ? "+" : v < 0 ? "−" : ""}${Math.abs(v).toFixed(1)} dB`;
}

/** Step a linear gain by `stepDb`, clamped to the mixer's 0–2. Stepping down past −60 dB mutes to 0. */
export function stepVolume(volume: number, stepDb: number): number {
  if (volume <= 0.001) return stepDb > 0 ? 10 ** (-60 / 20) : 0;
  const next = volume * 10 ** (stepDb / 20);
  if (next < 10 ** (-60 / 20)) return 0;
  return Math.min(2, Math.round(next * 10000) / 10000);
}
