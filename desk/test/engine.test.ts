// SPDX-License-Identifier: AGPL-3.0-or-later
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Engine, parseConnection, type Change, type SocketLike } from "../src/engine";

class FakeSocket implements SocketLike {
  readyState = 0;
  sent: any[] = [];
  onopen: (() => void) | null = null;
  onmessage: ((m: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  constructor(readonly url: string) {}
  send(data: string) { this.sent.push(JSON.parse(data)); }
  close() { this.readyState = 3; this.onclose?.(); }
  open() { this.readyState = 1; this.onopen?.(); }
  receive(m: unknown) { this.onmessage?.({ data: JSON.stringify(m) }); }
  drop() { this.readyState = 3; this.onclose?.(); }
}

const conn = { url: "http://bench.local:4455", token: "t0k/en" };

function setup(reachable = false) {
  const sockets: FakeSocket[] = [];
  const e = new Engine(conn, (url) => { const s = new FakeSocket(url); sockets.push(s); return s; }, async () => reachable);
  const changes: Change[] = [];
  e.on((c) => changes.push(c));
  return { e, sockets, changes };
}

beforeEach(() => vi.useFakeTimers());
afterEach(() => vi.useRealTimers());

describe("parseConnection", () => {
  it("takes the control-url link, a bare address, or an address and a token", () => {
    expect(parseConnection("http://192.168.7.112:4455/#token=abc")).toEqual({ url: "http://192.168.7.112:4455", token: "abc" });
    expect(parseConnection("bench.local:4455", " xyz ")).toEqual({ url: "http://bench.local:4455", token: "xyz" });
    expect(parseConnection("https://desk.example/ui/", "")).toEqual({ url: "https://desk.example", token: "" });
    expect(parseConnection("http://h:1/#token=link", "typed")?.token).toBe("typed");
  });
  it("refuses what isn't an engine address", () => {
    expect(parseConnection("")).toBeNull();
    expect(parseConnection("ftp://x")).toBeNull();
    expect(parseConnection("http://")).toBeNull();
  });
});

describe("Engine", () => {
  it("opens /ws with the token and builds token-carrying URLs for <img>", () => {
    const { e, sockets } = setup();
    e.start();
    expect(sockets[0].url).toBe("ws://bench.local:4455/ws?token=t0k%2Fen");
    expect(e.href("/preview", { fps: 10, width: 640 })).toBe("http://bench.local:4455/preview?token=t0k%2Fen&fps=10&width=640");
    expect(Engine.wsUrl({ url: "https://x:9", token: "a" })).toBe("wss://x:9/ws?token=a");
  });

  it("matches replies to calls and rejects errors", async () => {
    const { e, sockets } = setup();
    e.start();
    sockets[0].open();
    const ok = e.call("program.switch", { scene: "brb" });
    const bad = e.call("audio.set", { source: "nope" });
    const [a, b] = sockets[0].sent;
    expect(a).toEqual({ id: 1, method: "program.switch", params: { scene: "brb" } });
    sockets[0].receive({ id: b.id, error: { message: "no strip nope" } });
    sockets[0].receive({ id: a.id, result: { scene: "brb" } });
    await expect(ok).resolves.toEqual({ scene: "brb" });
    await expect(bad).rejects.toThrow("no strip nope");
  });

  it("refuses calls while closed and fails pending ones when the link drops", async () => {
    const { e, sockets } = setup();
    await expect(e.call("live.get")).rejects.toThrow("not connected");
    e.start();
    sockets[0].open();
    const p = e.call("live.get");
    sockets[0].drop();
    await expect(p).rejects.toThrow("connection lost");
  });

  it("times out a call the engine never answers", async () => {
    const { e, sockets } = setup();
    e.start();
    sockets[0].open();
    const p = e.call("live.get");
    vi.advanceTimersByTime(30_000);
    await expect(p).rejects.toThrow("no answer");
  });

  it("keeps state from hello and events, and says what changed", () => {
    const { e, sockets, changes } = setup();
    e.start();
    sockets[0].open();
    sockets[0].receive({ event: "hello", data: {
      catalog: { scenes: [{ id: "scope", name: "Scope Camera" }], units: [{ id: "mic", name: "Mic", role: "source" }] },
      program: { scenes: ["scope", "brb"], scene: "scope" },
      live: { live: false }, audio: { strips: [{ source: "mic", volume: 1, mute: false, offset_ms: 0, peak_db: null }] },
      status: { units: {} },
    } });
    sockets[0].receive({ event: "program.scene", data: { scene: "brb" } });
    sockets[0].receive({ event: "audio.strip", data: { source: "mic", mute: true } });
    sockets[0].receive({ event: "audio.meters", data: { mic: -12 } });
    sockets[0].receive({ event: "nope.unknown", data: {} });
    expect(e.state.program?.scene).toBe("brb");
    expect(e.state.audio?.strips[0]).toMatchObject({ mute: true, volume: 1 });
    expect(e.state.meters).toEqual({ mic: -12 });
    expect(e.sceneName("scope")).toBe("Scope Camera");
    expect(e.unitName("mic")).toBe("Mic");
    expect(e.unitName("other")).toBe("other");
    expect(changes).toEqual(["phase", "all", "program", "audio", "meters"]);
  });

  it("tracks the active profile, layout changes and scene edits", () => {
    const { e, sockets, changes } = setup();
    e.start();
    sockets[0].open();
    sockets[0].receive({ event: "hello", data: { profiles: { active: "repair", profiles: [] } } });
    expect(e.state.profile).toBe("repair");
    sockets[0].receive({ event: "profile.switched", data: { active: "talk", profiles: [] } });
    sockets[0].receive({ event: "profile.layout", data: { profile: "talk" } });
    sockets[0].receive({ event: "scene.edited", data: { change: { seq: 3 }, state: { seq: 3 } } });
    expect(e.state.profile).toBe("talk");
    expect(e.state.layoutChanged).toBe("talk");
    expect(changes).toEqual(["phase", "all", "profile", "layout", "edited"]);
  });

  it("reads the scene list and names again after an edit, so a new scene shows up", async () => {
    const { e, sockets, changes } = setup();
    e.start();
    sockets[0].open();
    sockets[0].receive({ event: "hello", data: {
      program: { scene: "scope", scenes: ["scope"] },
      catalog: { scenes: [{ id: "scope", name: "Scope Camera" }], units: [] },
    } });
    sockets[0].receive({ event: "scene.edited", data: { change: { seq: 4 }, state: { seq: 4 } } });
    const calls = sockets[0].sent.filter((m) => m.method === "program.get" || m.method === "catalog.get");
    expect(calls.map((m) => m.method).sort()).toEqual(["catalog.get", "program.get"]);
    for (const m of calls) {
      sockets[0].receive(m.method === "program.get"
        ? { id: m.id, result: { scene: "scope", scenes: ["scope", "by-hand"] } }
        : { id: m.id, result: { scenes: [{ id: "scope", name: "Scope Camera" }, { id: "by-hand", name: "By hand" }], units: [] } });
    }
    await vi.waitFor(() => expect(changes.at(-1)).toBe("program"));
    expect(e.state.program?.scenes).toEqual(["scope", "by-hand"]);
    expect(e.sceneName("by-hand")).toBe("By hand");
  });

  it("still refreshes the scene list from an engine without catalog.get", async () => {
    const { e, sockets } = setup();
    e.start();
    sockets[0].open();
    sockets[0].receive({ event: "hello", data: { program: { scene: "a", scenes: ["a"] } } });
    sockets[0].receive({ event: "scene.edited", data: {} });
    for (const m of sockets[0].sent.filter((m) => m.method === "program.get" || m.method === "catalog.get")) {
      sockets[0].receive(m.method === "program.get"
        ? { id: m.id, result: { scene: "a", scenes: ["a", "b"] } }
        : { id: m.id, error: { message: "unknown method" } });
    }
    await vi.waitFor(() => expect(e.state.program?.scenes).toEqual(["a", "b"]));
    expect(e.sceneName("b")).toBe("b");
  });

  it("follows the stream type's layout and reloads only when it changes", () => {
    const { e, sockets, changes } = setup();
    e.start();
    sockets[0].open();
    sockets[0].receive({ event: "hello", data: { stream_type: { active: "repair", layout: "repair" } } });
    expect(e.layoutKey()).toBe("repair");
    sockets[0].receive({ event: "stream-type", data: { active: "repair", layout: "repair" } });
    sockets[0].receive({ event: "stream-type", data: { active: "chat", layout: null } });
    expect(e.layoutKey()).toBeNull();
    expect(changes).toEqual(["phase", "all", "profile"]);
  });

  it("reconnects with backoff when the engine goes away", async () => {
    const { e, sockets } = setup(false);
    e.start();
    sockets[0].open();
    sockets[0].drop();
    await vi.advanceTimersByTimeAsync(0);
    expect(e.phase).toBe("reconnecting");
    await vi.advanceTimersByTimeAsync(1000);
    expect(sockets).toHaveLength(2);
    sockets[1].drop(); // never opened, engine unreachable: keep trying, slower
    await vi.advanceTimersByTimeAsync(1999);
    expect(sockets).toHaveLength(2);
    await vi.advanceTimersByTimeAsync(1);
    expect(sockets).toHaveLength(3);
  });

  it("stops and asks for a token when the engine answers but won't let it in", async () => {
    const { e, sockets } = setup(true);
    e.start();
    sockets[0].drop();
    await vi.advanceTimersByTimeAsync(0);
    expect(e.phase).toBe("unauthorized");
    await vi.advanceTimersByTimeAsync(10_000);
    expect(sockets).toHaveLength(1);
  });

  it("stays down once stopped", async () => {
    const { e, sockets } = setup(false);
    e.start();
    sockets[0].open();
    e.stop();
    await vi.advanceTimersByTimeAsync(10_000);
    expect(sockets).toHaveLength(1);
  });
});
