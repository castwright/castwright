// SPDX-License-Identifier: AGPL-3.0-or-later
// Draws the plugin's static icons (action list, default key images) as SVG. The live key faces
// are drawn at runtime by src/keys/face.ts; these show before the engine answers.
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..", "com.castwright.streamdeck.sdPlugin", "imgs");

const glyphs = {
  golive: `<circle cx="72" cy="72" r="30" fill="#d0021b"/><circle cx="72" cy="72" r="44" fill="none" stroke="#d0021b" stroke-width="8"/>`,
  scene: `<rect x="26" y="40" width="92" height="64" rx="8" fill="none" stroke="#f2f2f7" stroke-width="8"/><rect x="40" y="54" width="64" height="36" fill="#0a5bd6"/>`,
  slate: `<rect x="26" y="40" width="92" height="64" rx="8" fill="#7a4f00"/><text x="72" y="84" font-family="Helvetica" font-weight="700" font-size="28" fill="#fff" text-anchor="middle">BRB</text>`,
  mute: `<rect x="58" y="26" width="28" height="56" rx="14" fill="#f2f2f7"/><path d="M42 70a30 30 0 0 0 60 0" fill="none" stroke="#f2f2f7" stroke-width="8"/><line x1="72" y1="100" x2="72" y2="118" stroke="#f2f2f7" stroke-width="8"/><line x1="30" y1="30" x2="114" y2="114" stroke="#d0021b" stroke-width="10"/>`,
  volume: `<path d="M30 58h20l26-22v72L50 86H30z" fill="#f2f2f7"/><path d="M90 52a28 28 0 0 1 0 40M102 40a44 44 0 0 1 0 64" fill="none" stroke="#f2f2f7" stroke-width="8"/>`,
  record: `<circle cx="72" cy="72" r="34" fill="#d0021b"/>`,
  status: `<path d="M20 76h26l12-30 18 56 14-40 8 14h26" fill="none" stroke="#1e7a3a" stroke-width="10" stroke-linejoin="round"/>`,
  hitlist: `<rect x="28" y="34" width="20" height="20" rx="4" fill="none" stroke="#1e7a3a" stroke-width="6"/><path d="M32 44l5 5 9-11" fill="none" stroke="#1e7a3a" stroke-width="5"/><rect x="58" y="38" width="58" height="12" rx="4" fill="#8e8e93"/><rect x="28" y="70" width="20" height="20" rx="4" fill="none" stroke="#f2f2f7" stroke-width="6"/><rect x="58" y="74" width="58" height="12" rx="4" fill="#f2f2f7"/><rect x="28" y="104" width="20" height="20" rx="4" fill="none" stroke="#8e8e93" stroke-width="6"/><rect x="58" y="108" width="58" height="12" rx="4" fill="#8e8e93"/>`,
  alerts: `<path d="M72 26a8 8 0 0 1 8 8v4a30 30 0 0 1 22 29v21l10 12H32l10-12V67a30 30 0 0 1 22-29v-4a8 8 0 0 1 8-8z" fill="#f2f2f7"/><circle cx="72" cy="112" r="10" fill="#f2f2f7"/><rect x="88" y="78" width="8" height="26" fill="#b26a00"/><rect x="102" y="78" width="8" height="26" fill="#b26a00"/>`,
  data: `<text x="72" y="88" font-family="Helvetica" font-weight="700" font-size="44" fill="#f2f2f7" text-anchor="middle">123</text><rect x="30" y="104" width="84" height="8" rx="4" fill="#0a5bd6"/>`,
  "plugin-action": `<path d="M52 30v22h-6a6 6 0 0 0-6 6v24a32 32 0 0 0 64 0V58a6 6 0 0 0-6-6h-6V30M80 30v22" fill="none" stroke="#f2f2f7" stroke-width="8" stroke-linecap="round" stroke-linejoin="round"/><line x1="72" y1="114" x2="72" y2="126" stroke="#0a5bd6" stroke-width="8" stroke-linecap="round"/>`,
  marker: `<path d="M44 24v96" stroke="#f2f2f7" stroke-width="8" stroke-linecap="round"/><path d="M48 28h56l-14 20 14 20H48z" fill="#d0021b"/>`,
  prediction: `<circle cx="72" cy="72" r="44" fill="none" stroke="#f2f2f7" stroke-width="8"/><text x="72" y="90" font-family="Helvetica" font-weight="700" font-size="52" fill="#1e7a3a" text-anchor="middle">?</text>`,
  "prediction-resolve": `<rect x="22" y="40" width="44" height="64" rx="8" fill="#1e7a3a"/><rect x="78" y="40" width="44" height="64" rx="8" fill="#d0021b"/><path d="M33 72l7 8 15-17" fill="none" stroke="#fff" stroke-width="7" stroke-linecap="round" stroke-linejoin="round"/><path d="M90 60l20 24M110 60l-20 24" stroke="#fff" stroke-width="7" stroke-linecap="round"/>`,
  profile: `<rect x="30" y="36" width="84" height="18" rx="4" fill="#f2f2f7"/><rect x="30" y="64" width="84" height="18" rx="4" fill="#8e8e93"/><rect x="30" y="92" width="84" height="18" rx="4" fill="#8e8e93"/>`,
};

const wrap = (inner, size, bg) =>
  `<svg xmlns="http://www.w3.org/2000/svg" width="${size}" height="${size}" viewBox="0 0 144 144">${bg ? `<rect width="144" height="144" fill="${bg}"/>` : ""}${inner}</svg>\n`;

function write(path, text) {
  mkdirSync(dirname(path), { recursive: true });
  writeFileSync(path, text);
}

for (const [name, g] of Object.entries(glyphs)) {
  // Action list icon (monochrome-friendly, no background) and the default key image.
  write(join(root, "actions", name, "icon.svg"), wrap(g, 20));
  write(join(root, "actions", name, "key.svg"), wrap(g, 72, "#1c1c1e"));
}
// The category and profile icons come from the project logo (assets/logos/icon-small.svg): the
// profile's in colour, the category's in white only, as Stream Deck's sidebar wants.
const small = readFileSync(join(dirname(fileURLToPath(import.meta.url)), "..", "..", "assets", "logos", "icon-small.svg"), "utf8");
write(join(root, "profile", "icon.svg"), small.replace(/<!--[\s\S]*?-->\s*/, ""));
const mono = small
  .replace(/<!--[\s\S]*?-->\s*/, "")
  .replace(/<rect width="16" height="16"[^>]*\/>\s*/, "")
  .replace(/#[0-9a-f]{6}/gi, "#ffffff")
  .replace('width="16" height="16"', 'width="28" height="28"');
write(join(root, "plugin", "category.svg"), mono);
