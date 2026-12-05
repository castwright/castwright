// SPDX-License-Identifier: AGPL-3.0-or-later
// Builds the default MK.2 profile (`Castwright MK.2.streamDeckProfile`) from profiles/mk2.json.
// The profile is a zip of one `.sdProfile` folder in Stream Deck's own (version 3) layout: a
// profile manifest naming its pages, and one manifest per page with its keys.
import { createHash } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { deflateRawSync } from "node:zlib";

const here = dirname(fileURLToPath(import.meta.url));
const root = join(here, "..");
const layout = JSON.parse(readFileSync(join(root, "profiles", "mk2.json"), "utf8"));
const plugin = JSON.parse(readFileSync(join(root, "com.castwright.streamdeck.sdPlugin", "manifest.json"), "utf8"));

/** A stable UUID from a name, so rebuilding the profile doesn't churn it. */
function uuid(name) {
  const h = createHash("sha256").update(`castwright-deck:${name}`).digest("hex");
  return `${h.slice(0, 8)}-${h.slice(8, 12)}-4${h.slice(13, 16)}-a${h.slice(17, 20)}-${h.slice(20, 32)}`;
}

function action(pos, k, page) {
  const id = uuid(`${page}:${pos}`);
  if (k.builtin) {
    return {
      ActionID: id,
      LinkedTitle: true,
      Name: k.name,
      Plugin: { Name: "Pages", UUID: "com.elgato.streamdeck.page", Version: "1.0" },
      Settings: {},
      State: 0,
      States: [{}],
      UUID: k.builtin,
    };
  }
  return {
    ActionID: id,
    LinkedTitle: true,
    Name: k.name,
    Plugin: { Name: plugin.Name, UUID: plugin.UUID, Version: plugin.Version },
    Settings: k.settings ?? {},
    State: 0,
    States: [{ ShowTitle: false, Title: "" }],
    UUID: `${plugin.UUID}.${k.action}`,
  };
}

const profileId = uuid("profile").toUpperCase();
const pageIds = layout.pages.map((_, i) => uuid(`page-${i}`));
const defaultPage = uuid("page-default");
const base = `${profileId}.sdProfile`;
const files = [];
const json = (path, v) => files.push([path, Buffer.from(JSON.stringify(v))]);

json(`${base}/manifest.json`, {
  Device: { Model: layout.model, UUID: "" },
  Name: layout.name,
  Pages: { Current: pageIds[0], Default: defaultPage, Pages: pageIds },
  Version: "3.0",
});
layout.pages.forEach((keys, i) => {
  const Actions = Object.fromEntries(Object.entries(keys).map(([pos, k]) => [pos, action(pos, k, i)]));
  json(`${base}/Profiles/${pageIds[i].toUpperCase()}/manifest.json`, {
    Controllers: [{ Actions, Type: "Keypad" }],
    Icon: "",
    Name: i === 0 ? "Show" : `Page ${i + 1}`,
  });
});
json(`${base}/Profiles/${defaultPage.toUpperCase()}/manifest.json`, {
  Controllers: [{ Actions: null, Type: "Keypad" }],
  Icon: "",
  Name: "",
});

// A minimal zip writer (deflate, no extras), so building needs nothing beyond Node.
function crc32(buf) {
  let c = ~0;
  for (const b of buf) {
    c ^= b;
    for (let k = 0; k < 8; k++) c = c & 1 ? (c >>> 1) ^ 0xedb88320 : c >>> 1;
  }
  return ~c >>> 0;
}
function zip(entries) {
  const locals = [];
  const centrals = [];
  let offset = 0;
  for (const [name, data] of entries) {
    const n = Buffer.from(name);
    const z = deflateRawSync(data);
    const crc = crc32(data);
    const head = Buffer.alloc(30);
    head.writeUInt32LE(0x04034b50, 0);
    head.writeUInt16LE(20, 4);
    head.writeUInt16LE(0x0800, 6); // UTF-8 names
    head.writeUInt16LE(8, 8);
    head.writeUInt32LE(0x00210000, 10); // 1980-01-01 00:00
    head.writeUInt32LE(crc, 14);
    head.writeUInt32LE(z.length, 18);
    head.writeUInt32LE(data.length, 22);
    head.writeUInt16LE(n.length, 26);
    locals.push(head, n, z);
    const cen = Buffer.alloc(46);
    cen.writeUInt32LE(0x02014b50, 0);
    cen.writeUInt16LE(20, 4);
    cen.writeUInt16LE(20, 6);
    cen.writeUInt16LE(0x0800, 8);
    cen.writeUInt16LE(8, 10);
    cen.writeUInt32LE(0x00210000, 12);
    cen.writeUInt32LE(crc, 16);
    cen.writeUInt32LE(z.length, 20);
    cen.writeUInt32LE(data.length, 24);
    cen.writeUInt16LE(n.length, 28);
    cen.writeUInt32LE(offset, 42);
    centrals.push(cen, n);
    offset += 30 + n.length + z.length;
  }
  const cd = Buffer.concat(centrals);
  const end = Buffer.alloc(22);
  end.writeUInt32LE(0x06054b50, 0);
  end.writeUInt16LE(entries.length, 8);
  end.writeUInt16LE(entries.length, 10);
  end.writeUInt32LE(cd.length, 12);
  end.writeUInt32LE(offset, 16);
  return Buffer.concat([...locals, cd, end]);
}

const out = join(root, "com.castwright.streamdeck.sdPlugin", `${layout.name}.streamDeckProfile`);
writeFileSync(out, zip(files));
console.log(`wrote ${out}`);
