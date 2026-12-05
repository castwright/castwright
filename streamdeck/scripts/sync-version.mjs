// SPDX-License-Identifier: AGPL-3.0-or-later
// package.json holds the plugin's version (release-please bumps it); Stream Deck wants four parts
// in manifest.json. Writes `X.Y.Z.0` there. `--check` only says whether they match.
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const pkg = JSON.parse(readFileSync(join(root, "package.json"), "utf8"));
const path = join(root, "com.castwright.streamdeck.sdPlugin", "manifest.json");
const text = readFileSync(path, "utf8");
const want = `${pkg.version}.0`;
const have = JSON.parse(text).Version;
if (have === want) process.exit(0);
if (process.argv.includes("--check")) {
  console.error(`manifest.json Version is ${have}, package.json says ${pkg.version}: run \`node scripts/sync-version.mjs\``);
  process.exit(1);
}
writeFileSync(path, text.replace(`"Version": "${have}"`, `"Version": "${want}"`));
console.log(`manifest.json Version ${have} → ${want}`);
