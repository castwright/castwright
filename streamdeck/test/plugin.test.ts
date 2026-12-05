// SPDX-License-Identifier: AGPL-3.0-or-later
// The built plugin (bin/plugin.js), run the way Stream Deck runs it, against a stand-in Stream
// Deck (its plugin WebSocket protocol) and the stand-in engine. Checks what the keys draw and
// what pressing them does. Needs `npm run build` first; skipped when the bundle is missing.
import { type ChildProcess, spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { join } from "node:path";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { WebSocketServer, type WebSocket } from "ws";

import { startFakeEngine, type FakeEngine } from "../scripts/fake-engine.mjs";

const dir = join(__dirname, "..", "com.castwright.streamdeck.sdPlugin");
const bundle = join(dir, "bin", "plugin.js");
const TOKEN = "plugin-test-token";
const PLUGIN = "com.castwright.streamdeck";

/** What each key last drew, as the text in its SVG. */
const faces = new Map<string, string>();
const alerts: string[] = [];
let engine: FakeEngine;
let sd: WebSocketServer;
let sock: WebSocket;
let proc: ChildProcess;
let output = "";
let globalSettings: Record<string, unknown> = {};

const keys: Record<string, { action: string; settings: Record<string, unknown> }> = {
  golive: { action: "golive", settings: { holdMs: 300 } },
  scope: { action: "scene", settings: { scene: "scope-camera", label: "Scope" } },
  mic: { action: "mute", settings: { source: "mic" } },
  music: { action: "volume", settings: { source: "music", mode: "up", stepDb: 6 } },
  brb: { action: "slate", settings: { scene: "brb" } },
  rec: { action: "record", settings: {} },
  status: { action: "status", settings: {} },
  profile: { action: "profile", settings: {} },
};

function text(svgUrl: string): string {
  const svg = decodeURIComponent(svgUrl.replace(/^data:image\/svg\+xml;charset=utf8,/, ""));
  return [...svg.matchAll(/<text[^>]*>([^<]*)<\/text>/g)].map((m) => m[1].replace(/&amp;/g, "&")).join(" / ");
}

function send(msg: Record<string, unknown>) {
  sock.send(JSON.stringify(msg));
}

function event(event: string, ctx: string, payload: Record<string, unknown> = {}) {
  send({
    event,
    action: `${PLUGIN}.${keys[ctx].action}`,
    context: ctx,
    device: "dev1",
    payload: { settings: keys[ctx].settings, coordinates: { column: 0, row: 0 }, controller: "Keypad", isInMultiAction: false, state: 0, ...payload },
  });
}

async function until(f: () => boolean, ms = 5000, what = "condition") {
  const t0 = Date.now();
  while (!f()) {
    if (Date.now() - t0 > ms) throw new Error(`timed out waiting for ${what}; faces: ${JSON.stringify(Object.fromEntries(faces))}`);
    await new Promise((r) => setTimeout(r, 25));
  }
}

const face = (ctx: string) => faces.get(ctx) ?? "";

describe.skipIf(!existsSync(bundle))("the built plugin", () => {
  beforeAll(async () => {
    engine = await startFakeEngine({ token: TOKEN, statusEveryMs: 200 });
    sd = new WebSocketServer({ host: "127.0.0.1", port: 0 });
    await new Promise((r) => sd.once("listening", r));
    const port = (sd.address() as { port: number }).port;
    const connected = new Promise<void>((resolve) => {
      sd.on("connection", (ws) => {
        sock = ws;
        ws.on("message", (raw) => {
          const m = JSON.parse(String(raw));
          if (m.event === "registerPlugin") resolve();
          if (m.event === "setImage") faces.set(m.context, text(m.payload.image));
          if (m.event === "showAlert") alerts.push(m.context);
          if (m.event === "getGlobalSettings") send({ event: "didReceiveGlobalSettings", payload: { settings: globalSettings } });
          if (m.event === "setGlobalSettings") globalSettings = m.payload;
        });
      });
    });
    const info = {
      application: { font: "", language: "en", platform: "mac", platformVersion: "15.0", version: "7.6.1.23033" },
      colors: {},
      devicePixelRatio: 2,
      devices: [{ id: "dev1", name: "Stream Deck", size: { columns: 5, rows: 3 }, type: 0 }],
      plugin: { uuid: PLUGIN, version: "0.1.0.0" },
    };
    proc = spawn(process.execPath, [bundle, "-port", String(port), "-pluginUUID", "abc", "-registerEvent", "registerPlugin", "-info", JSON.stringify(info)], {
      cwd: dir,
      stdio: ["ignore", "pipe", "pipe"],
    });
    proc.stdout?.on("data", (d) => (output += d));
    proc.stderr?.on("data", (d) => (output += d));
    await connected;
    for (const k of Object.keys(keys)) event("willAppear", k);
  }, 15000);

  afterAll(async () => {
    proc?.kill();
    sd?.close();
    await engine?.close();
  });

  it("draws SET UP until the engine is configured", async () => {
    await until(() => face("golive").includes("SET UP"), 5000, "SET UP");
  });

  it("connects once the token is in the global settings", async () => {
    globalSettings = { host: "127.0.0.1", port: engine.port, token: TOKEN };
    send({ event: "didReceiveGlobalSettings", payload: { settings: globalSettings } });
    await until(() => face("status").startsWith("OK"), 5000, "online");
    expect(face("golive")).toMatch(/^GO LIVE \/ (READY|HOLD)$/);
    expect(face("scope")).toBe("Scope");
    expect(face("mic")).toBe("MIC / LIVE");
    expect(face("music")).toBe("▲ MUSIC / −6.0 dB");
    expect(face("brb")).toBe("BRB / SLATE");
    expect(face("rec")).toBe("REC / OFF");
    expect(face("profile")).toContain("PROFILE");
  });

  it("lights a scene key when pressed", async () => {
    event("keyDown", "scope");
    event("keyUp", "scope");
    await until(() => face("scope") === "Scope / PROGRAM", 3000, "scope lit");
    expect(engine.state.program).toBe("scope-camera");
  });

  it("BRB goes to the slate and back", async () => {
    event("keyDown", "brb");
    await until(() => face("brb").startsWith("BRB / ON"), 3000, "brb on");
    expect(face("scope")).toBe("Scope");
    event("keyDown", "brb");
    await until(() => face("scope") === "Scope / PROGRAM", 3000, "back to scope");
  });

  it("mutes the mic and steps the music", async () => {
    event("keyDown", "mic");
    await until(() => face("mic") === "MIC / MUTED", 3000, "muted");
    event("keyDown", "music");
    await until(() => face("music") === "▲ MUSIC / 0.0 dB", 3000, "music up");
  });

  it("a tap doesn't go live; preflight problems show on the key", async () => {
    engine.state.problems = [{ severity: "fatal", area: "destination", subject: "twitch", message: "Twitch can't be reached." }];
    event("keyDown", "golive");
    event("keyUp", "golive");
    await until(() => face("golive").includes("FATAL"), 3000, "preflight on key");
    expect(face("golive")).toBe("GO LIVE / ⚠ 1 FATAL / twitch");
    expect(engine.state.liveSince).toBeNull();
  });

  it("a hold is refused while preflight fails", async () => {
    event("keyDown", "golive");
    await new Promise((r) => setTimeout(r, 500));
    event("keyUp", "golive");
    await until(() => face("golive").startsWith("REFUSED"), 3000, "refused");
    expect(engine.state.liveSince).toBeNull();
    expect(alerts).toContain("golive");
  });

  it("a hold goes live: red, clock running, scene on air, recording", async () => {
    engine.state.problems = [];
    event("keyDown", "golive");
    await new Promise((r) => setTimeout(r, 500));
    event("keyUp", "golive");
    await until(() => face("golive").startsWith("LIVE / 0:0"), 4000, "live");
    expect(engine.state.liveSince).not.toBeNull();
    expect(face("scope")).toBe("Scope / ON AIR");
    await until(() => face("rec").startsWith("REC / 0:0"), 3000, "recording");
  });

  it("pulling the network shows offline on every key, never a stale live", async () => {
    engine.pause();
    await until(() => face("golive") === "GO LIVE / OFFLINE", 6000, "offline");
    expect(face("scope")).toBe("Scope / OFFLINE");
    expect(face("rec")).toBe("REC / OFFLINE");
    expect(face("status")).toBe("ENGINE / OFFLINE");
    engine.resume();
    await until(() => face("golive").startsWith("LIVE / "), 8000, "back live");
  });

  it("a hold on air ends the stream", async () => {
    event("keyDown", "golive");
    await new Promise((r) => setTimeout(r, 500));
    event("keyUp", "golive");
    await until(() => face("golive").startsWith("GO LIVE"), 4000, "ended");
    expect(engine.state.liveSince).toBeNull();
  });

  it("never logs the token", () => {
    expect(output).not.toContain(TOKEN);
    const logs = join(dir, "logs");
    if (existsSync(logs)) {
      for (const f of require("node:fs").readdirSync(logs)) {
        expect(require("node:fs").readFileSync(join(logs, f), "utf8")).not.toContain(TOKEN);
      }
    }
  });
}, 60000);
