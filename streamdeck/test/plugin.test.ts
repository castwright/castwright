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
  hitlist: { action: "hitlist", settings: {} },
  pause: { action: "alerts", settings: { mode: "pause" } },
  skip: { action: "alerts", settings: { mode: "skip" } },
  viewers: { action: "data", settings: { key: "viewers.total", label: "Viewers" } },
  subs: { action: "data", settings: { key: "subs.twitch" } },
  mark: { action: "marker", settings: { note: "cap blew", label: "Mark" } },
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
    expect(face("hitlist")).toBe("HIT LIST / OFF AIR");
    expect(face("pause")).toBe("ALERTS / ON");
    expect(face("skip")).toBe("SKIP / NOTHING ON");
    // viewers.* is null off air; subs.twitch has a value.
    await until(() => face("subs") === "1234 / subs.twitch", 3000, "subs value");
    expect(face("viewers")).toBe("— / Viewers");
    expect(face("mark")).toBe("Mark / OFF AIR");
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

  it("the hit list names the oldest unticked event; a press ticks it off", async () => {
    engine.dispatch("stream-events.test", { kind: "cheer", platform: "twitch", user: "Ann", amount: { bits: 100 } });
    engine.dispatch("stream-events.test", { kind: "follow", platform: "twitch", user: "Bo" });
    await until(() => face("hitlist") === "Ann / BITS 100 / 2 LEFT · TEST", 3000, "Ann next");
    event("keyDown", "hitlist");
    await until(() => face("hitlist") === "Bo / FOLLOW / 1 LEFT · TEST", 3000, "Bo next");
    const events = engine.state.events as { id: number; ack?: boolean }[];
    expect(events.find((e) => e.id === 1)?.ack).toBe(true);
    event("keyDown", "hitlist");
    await until(() => face("hitlist") === "HIT LIST / ALL DONE", 3000, "all done");
    // Nothing left to tick: the key says no.
    const before = alerts.length;
    event("keyDown", "hitlist");
    await until(() => alerts.length > before, 3000, "alert on an empty list");
  });

  it("the alert keys pause, skip and resume the queue", async () => {
    // Ann's alert is on screen, Bo's waits.
    await until(() => face("skip") === "SKIP / Ann / 1 WAITING", 3000, "Ann on screen");
    event("keyDown", "pause");
    await until(() => face("pause") === "ALERTS / PAUSED / 1 WAITING", 3000, "paused");
    expect((engine.state.alerts as { paused: boolean }).paused).toBe(true);
    event("keyDown", "skip");
    await until(() => face("skip") === "SKIP / NOTHING ON / 1 WAITING", 3000, "skipped");
    event("keyDown", "pause");
    await until(() => face("skip") === "SKIP / Bo", 3000, "resumed with Bo");
    expect(face("pause")).toBe("ALERTS / PLAYING");
  });

  it("a data key follows its value", async () => {
    engine.setData("viewers.total", 87);
    await until(() => face("viewers") === "87 / Viewers", 3000, "viewers");
    engine.setData("viewers.total", 12345);
    await until(() => face("viewers") === "12.3K / Viewers", 3000, "viewers 12.3K");
    // Changing a key's setting watches the new key too.
    keys.viewers.settings = { key: "viewers.twitch", label: "Twitch" };
    event("didReceiveSettings", "viewers");
    engine.setData("viewers.twitch", 40);
    await until(() => face("viewers") === "40 / Twitch", 3000, "twitch viewers");
    engine.setData("subs.twitch", 1235);
    await until(() => face("subs") === "1235 / subs.twitch", 3000, "subs still watched");
  });

  it("a marker key drops one on air with its note, and says Twitch got one too", async () => {
    await until(() => face("mark") === "Mark / DROP", 3000, "marker ready");
    event("keyDown", "mark");
    await until(() => face("mark") === "MARKED / #1 / + TWITCH", 3000, "marked");
    const markers = engine.state.markers as { source: string; note?: string }[];
    expect(markers).toEqual([expect.objectContaining({ source: "deck", note: "cap blew" })]);
    // Twitch saying no is on the key, not a failed marker.
    engine.state.twitchMarker = "missing_scope";
    await until(() => face("mark") === "Mark / DROP", 5000, "marker ready again");
    event("keyDown", "mark");
    await until(() => face("mark") === "MARKED / #2 / TWITCH SIGN-IN", 3000, "marked without Twitch");
    engine.state.twitchMarker = "created";
  });

  it("pulling the network shows offline on every key, never a stale live", async () => {
    engine.pause();
    await until(() => face("golive") === "GO LIVE / OFFLINE", 6000, "offline");
    expect(face("scope")).toBe("Scope / OFFLINE");
    expect(face("rec")).toBe("REC / OFFLINE");
    expect(face("status")).toBe("ENGINE / OFFLINE");
    expect(face("hitlist")).toBe("HIT LIST / OFFLINE");
    expect(face("viewers")).toBe("Twitch / OFFLINE");
    engine.resume();
    await until(() => face("golive").startsWith("LIVE / "), 8000, "back live");
    // Back online, the keys come back from the engine's word: the list and the watched values.
    await until(() => face("hitlist") === "HIT LIST / ALL DONE", 3000, "hit list back");
    await until(() => face("viewers") === "40 / Twitch", 3000, "data watched again");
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

// ---------------------------------------------------------------------------------------------
// Plugin action keys (#241), on a deck whose token holds only `actions:invoke`.

const SCOPED = "deck-actions-only-token";

/** A second run of the built plugin, with its own stand-in Stream Deck. */
async function startDeck(globals: Record<string, unknown>) {
  const drawn = new Map<string, string>();
  const shown = { alerts: [] as string[], oks: [] as string[] };
  let log = "";
  let g = globals;
  let ws!: WebSocket;
  const server = new WebSocketServer({ host: "127.0.0.1", port: 0 });
  await new Promise((r) => server.once("listening", r));
  const port = (server.address() as { port: number }).port;
  const toPI: Record<string, unknown>[] = [];
  const registered = new Promise<void>((resolve) => {
    server.on("connection", (s) => {
      ws = s;
      s.on("message", (raw) => {
        const m = JSON.parse(String(raw));
        if (m.event === "registerPlugin") resolve();
        if (m.event === "setImage") drawn.set(m.context, text(m.payload.image));
        if (m.event === "showAlert") shown.alerts.push(m.context);
        if (m.event === "showOk") shown.oks.push(m.context);
        if (m.event === "sendToPropertyInspector") toPI.push(m.payload);
        if (m.event === "getGlobalSettings") s.send(JSON.stringify({ event: "didReceiveGlobalSettings", payload: { settings: g } }));
        if (m.event === "setGlobalSettings") g = m.payload;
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
  const child = spawn(process.execPath, [bundle, "-port", String(port), "-pluginUUID", "def", "-registerEvent", "registerPlugin", "-info", JSON.stringify(info)], {
    cwd: dir,
    stdio: ["ignore", "pipe", "pipe"],
  });
  child.stdout?.on("data", (d) => (log += d));
  child.stderr?.on("data", (d) => (log += d));
  await registered;
  const keyEvent = (ev: string, ctx: string, settings: Record<string, unknown>, payload: Record<string, unknown> = {}, action = "plugin-action") =>
    ws.send(
      JSON.stringify({
        event: ev,
        action: `${PLUGIN}.${action}`,
        context: ctx,
        device: "dev1",
        payload: { settings, coordinates: { column: 0, row: 0 }, controller: "Keypad", isInMultiAction: false, state: 0, ...payload },
      }),
    );
  return {
    face: (ctx: string) => drawn.get(ctx) ?? "",
    drawn,
    shown,
    toPI,
    keyEvent,
    raw: (m: Record<string, unknown>) => ws.send(JSON.stringify(m)),
    output: () => log,
    close: () => {
      child.kill();
      server.close();
    },
  };
}

describe.skipIf(!existsSync(bundle))("plugin action keys with an actions:invoke token", () => {
  let fake: FakeEngine;
  let deck: Awaited<ReturnType<typeof startDeck>>;
  const clear = { plugin: "duplexchat", action: "chat.clear", label: "Clear chat" };
  const brb = { plugin: "duplexchat", action: "chat.send", params: JSON.stringify({ text: "BRB, swapping the board" }), label: "BRB msg" };
  const broken = { plugin: "duplexchat", action: "chat.send", params: "{not json" };

  beforeAll(async () => {
    fake = await startFakeEngine({ token: TOKEN, statusEveryMs: 200, tokens: { [SCOPED]: ["actions:invoke"] } });
    deck = await startDeck({ host: "127.0.0.1", port: fake.port, token: SCOPED });
    deck.keyEvent("willAppear", "clear", clear);
    deck.keyEvent("willAppear", "brb", brb);
    deck.keyEvent("willAppear", "broken", broken);
  }, 15000);

  afterAll(async () => {
    deck?.close();
    await fake?.close();
  });

  const invoked = () => fake.state.invoked as { plugin: string; action: string; params: unknown }[];
  const wait = async (f: () => boolean, ms: number, what: string) => {
    const t0 = Date.now();
    while (!f()) {
      if (Date.now() - t0 > ms) throw new Error(`timed out waiting for ${what}; faces: ${JSON.stringify(Object.fromEntries(deck.drawn))}`);
      await new Promise((r) => setTimeout(r, 25));
    }
  };

  it("finds the running plugin's actions without admin", async () => {
    await wait(() => deck.face("clear") === "Clear chat / duplexchat", 5000, "clear key ready");
    expect(deck.face("brb")).toBe("BRB msg / duplexchat");
  });

  it("stays online on a token that hears no status", async () => {
    // Several stale windows (3.5 s) with nothing but pongs and polls.
    await new Promise((r) => setTimeout(r, 5000));
    expect(deck.face("clear")).toBe("Clear chat / duplexchat");
  }, 10000);

  it("a press calls the action with the key's fixed params", async () => {
    deck.keyEvent("keyDown", "brb", brb);
    await wait(() => invoked().length === 1, 3000, "chat.send reached the plugin");
    expect(invoked()[0]).toEqual({ plugin: "duplexchat", action: "chat.send", params: { text: "BRB, swapping the board" } });
    await wait(() => deck.shown.oks.includes("brb"), 3000, "ok on brb");
    deck.keyEvent("keyDown", "clear", clear);
    await wait(() => invoked().length === 2, 3000, "chat.clear reached the plugin");
    expect(invoked()[1]).toEqual({ plugin: "duplexchat", action: "chat.clear", params: {} });
  });

  it("bad params never leave the deck", async () => {
    deck.keyEvent("keyDown", "broken", broken);
    await wait(() => deck.shown.alerts.includes("broken"), 3000, "alert on broken");
    expect(deck.face("broken")).toBe("Send to chat / BAD PARAMS");
    expect(invoked()).toHaveLength(2);
  });

  it("shows the fault while the plugin is down, and a press says no", async () => {
    fake.setPluginRunning("duplexchat", false);
    await wait(() => deck.face("clear") === "Clear chat / PLUGIN DOWN / duplexchat", 5000, "fault");
    const before = deck.shown.alerts.length;
    deck.keyEvent("keyDown", "clear", clear);
    await wait(() => deck.shown.alerts.length > before, 3000, "alert while down");
    expect(invoked()).toHaveLength(2);
    fake.setPluginRunning("duplexchat", true);
    await wait(() => deck.face("clear") === "Clear chat / duplexchat", 5000, "back up");
  });

  it("tells the property inspector what runs", async () => {
    // The SDK only talks to an inspector that's open.
    deck.raw({ event: "propertyInspectorDidAppear", action: `${PLUGIN}.plugin-action`, context: "clear", device: "dev1" });
    await new Promise((r) => setTimeout(r, 100));
    deck.raw({ event: "sendToPlugin", action: `${PLUGIN}.plugin-action`, context: "clear", payload: { event: "plugins" } });
    await wait(() => deck.toPI.some((m) => m.event === "plugins"), 3000, "plugins to the inspector");
    const m = deck.toPI.find((x) => x.event === "plugins") as { known: boolean; plugins: { id: string; actions: { id: string; params?: unknown }[] }[] };
    expect(m.known).toBe(true);
    expect(m.plugins[0].id).toBe("duplexchat");
    expect(m.plugins[0].actions.map((a) => a.id)).toEqual(["chat.clear", "chat.send"]);
    expect(m.plugins[0].actions[1].params).toMatchObject({ required: ["text"] });
  });

  it("a prediction key with no hello prediction asks, and says the token can't read it", async () => {
    deck.keyEvent("willAppear", "pred", {}, {}, "prediction");
    await wait(() => deck.face("pred") === "PREDICT / NO SCOPE", 5000, "no scope on the prediction key");
  });

  it("never logs the token", () => {
    expect(deck.output()).not.toContain(SCOPED);
  });
}, 60000);

// ---------------------------------------------------------------------------------------------
// "Will it live?" keys (#686), on a deck whose token holds `predictions:write` + `events:read`.

const PREDICT = "deck-predictions-token";
const READ_ONLY = "deck-events-read-token";

describe.skipIf(!existsSync(bundle))("prediction keys with a predictions:write token", () => {
  let fake: FakeEngine;
  let deck: Awaited<ReturnType<typeof startDeck>>;
  const keys = {
    pred: { action: "prediction", settings: {} },
    yes: { action: "prediction-resolve", settings: { outcome: "yes", holdMs: 300 } },
    no: { action: "prediction-resolve", settings: { outcome: "no", holdMs: 300 } },
    refund: { action: "prediction-resolve", settings: { outcome: "refund", holdMs: 300 } },
  } as const;
  const key = (ev: string, ctx: keyof typeof keys) => deck.keyEvent(ev, ctx, keys[ctx].settings, {}, keys[ctx].action);
  const wait = async (f: () => boolean, ms: number, what: string, d = deck) => {
    const t0 = Date.now();
    while (!f()) {
      if (Date.now() - t0 > ms) throw new Error(`timed out waiting for ${what}; faces: ${JSON.stringify(Object.fromEntries(d.drawn))}`);
      await new Promise((r) => setTimeout(r, 25));
    }
  };
  const hold = async (ctx: keyof typeof keys, ms: number) => {
    key("keyDown", ctx);
    await new Promise((r) => setTimeout(r, ms));
    key("keyUp", ctx);
  };
  const settled = () => fake.state.recentPredictions as { state: string; outcome?: string }[];

  beforeAll(async () => {
    fake = await startFakeEngine({
      token: TOKEN,
      statusEveryMs: 200,
      tokens: { [PREDICT]: ["predictions:write", "events:read"], [READ_ONLY]: ["events:read"] },
    });
    deck = await startDeck({ host: "127.0.0.1", port: fake.port, token: PREDICT });
    for (const k of Object.keys(keys) as (keyof typeof keys)[]) key("willAppear", k);
  }, 15000);

  afterAll(async () => {
    deck?.close();
    await fake?.close();
  });

  it("reads the prediction without admin: none yet", async () => {
    await wait(() => deck.face("pred") === "PREDICT / OPEN", 5000, "prediction key ready");
    expect(deck.face("yes")).toBe("YES WINS / NONE");
    expect(deck.face("refund")).toBe("REFUND / NONE");
  });

  it("a hold on a resolve key with nothing going does nothing", async () => {
    const before = deck.shown.alerts.length;
    await hold("yes", 400);
    await wait(() => deck.shown.alerts.length > before, 2000, "alert with none going");
    expect(settled()).toHaveLength(0);
  });

  it("opens, follows the bets, then locks", async () => {
    key("keyDown", "pred");
    await wait(() => deck.face("pred") === "BETS OPEN / 0 PTS / PRESS: LOCK", 3000, "open");
    expect((fake.state.prediction as { state: string }).state).toBe("open");
    expect(fake.bet("a", "yes", 300)).toBe(true);
    expect(fake.bet("b", "no", 100)).toBe(true);
    expect(fake.bet("c", "yes", 1200)).toBe(true);
    await wait(() => deck.face("pred") === "BETS OPEN / 1,600 PTS / PRESS: LOCK", 3000, "bets on the key");
    expect(deck.face("yes")).toBe("YES WINS / 1,500 PTS / HOLD");
    expect(deck.face("no")).toBe("NO WINS / 100 PTS / HOLD");
    expect(deck.face("refund")).toBe("REFUND / 1,600 PTS / HOLD");
    key("keyDown", "pred");
    await wait(() => deck.face("pred") === "LOCKED / 1,600 PTS / RESOLVE", 3000, "locked");
    expect(fake.bet("d", "no", 50)).toBe(false);
    // Locked, the open/lock key has nothing left to do: settling is the resolve keys'.
    const before = deck.shown.alerts.length;
    key("keyDown", "pred");
    await wait(() => deck.shown.alerts.length > before, 2000, "alert while locked");
    expect((fake.state.prediction as { state: string }).state).toBe("closed");
  });

  it("a tap on a resolve key doesn't pay out; a hold does", async () => {
    await hold("yes", 50);
    await new Promise((r) => setTimeout(r, 400));
    expect(settled()).toHaveLength(0);
    expect(deck.face("yes")).toBe("YES WINS / 1,500 PTS / HOLD");
    await hold("yes", 500);
    await wait(() => deck.face("yes") === "PAID 1,600", 3000, "paid");
    expect(settled()[0]).toMatchObject({ state: "resolved", outcome: "yes" });
    expect(deck.shown.oks).toContain("yes");
    await wait(() => deck.face("pred") === "PREDICT / OPEN / LAST: YES", 3000, "ready for the next");
    expect(deck.face("no")).toBe("NO WINS / NONE");
  });

  it("refunds every stake", async () => {
    key("keyDown", "pred");
    await wait(() => deck.face("pred").startsWith("BETS OPEN"), 3000, "open again");
    fake.bet("a", "no", 200);
    await wait(() => deck.face("refund") === "REFUND / 200 PTS / HOLD", 3000, "refund ready");
    await hold("refund", 500);
    await wait(() => deck.face("refund") === "REFUNDED", 3000, "refunded");
    expect(settled()[0]).toMatchObject({ state: "cancelled" });
    await wait(() => deck.face("pred") === "PREDICT / OPEN / LAST: REFUND", 3000, "last refund");
  });

  it("follows a prediction settled elsewhere (the job going fixed, the API)", async () => {
    key("keyDown", "pred");
    await wait(() => deck.face("pred").startsWith("BETS OPEN"), 3000, "open a third");
    fake.bet("a", "no", 300);
    fake.dispatch("predictions.resolve", { outcome: "no" });
    await wait(() => deck.face("pred") === "PREDICT / OPEN / LAST: NO", 3000, "settled elsewhere");
    expect(deck.face("no")).toBe("NO WINS / NONE");
  });

  it("a token without predictions:write reads it and says why a press fails", async () => {
    const ro = await startDeck({ host: "127.0.0.1", port: fake.port, token: READ_ONLY });
    try {
      ro.keyEvent("willAppear", "pred", {}, {}, "prediction");
      await wait(() => ro.face("pred") === "PREDICT / OPEN / LAST: NO", 5000, "read-only deck reads it", ro);
      ro.keyEvent("keyDown", "pred", {}, {}, "prediction");
      await wait(() => ro.face("pred") === "PREDICT / NO SCOPE", 3000, "no scope", ro);
      expect(fake.state.prediction).toBeNull();
    } finally {
      ro.close();
    }
  });

  it("never logs the token", () => {
    expect(deck.output()).not.toContain(PREDICT);
  });
}, 60000);
