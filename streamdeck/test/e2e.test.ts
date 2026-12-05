// SPDX-License-Identifier: AGPL-3.0-or-later
// The client against a stand-in engine over a real loopback socket.
import { afterEach, describe, expect, it } from "vitest";

import { startFakeEngine, type FakeEngine } from "../scripts/fake-engine.mjs";
import { EngineClient } from "../src/engine/client.js";
import type { Conn } from "../src/engine/model.js";
import * as faces from "../src/keys/faces.js";

const TOKEN = "throwaway-e2e-token";
let engine: FakeEngine | undefined;
let client: EngineClient | undefined;

afterEach(async () => {
  client?.close();
  await engine?.close();
  client = engine = undefined;
});

function until(c: EngineClient, want: Conn, ms = 4000): Promise<number> {
  const t0 = Date.now();
  return new Promise((resolve, reject) => {
    if (c.state.conn === want) return resolve(0);
    const timer = setTimeout(() => reject(new Error(`still ${c.state.conn} after ${ms} ms, wanted ${want}`)), ms);
    const off = c.onChange((s) => {
      if (s.conn === want) {
        clearTimeout(timer);
        off();
        resolve(Date.now() - t0);
      }
    });
  });
}

async function start(token = TOKEN) {
  engine = await startFakeEngine({ token: TOKEN, statusEveryMs: 100 });
  client = new EngineClient({ staleMs: 600, maxBackoffMs: 300 });
  client.configure({ host: "127.0.0.1", port: engine.port, token });
  return { engine, client };
}

describe("against a stand-in engine", () => {
  it("goes live, switches scenes, mutes, records and ends", async () => {
    const { client: c, engine: e } = await start();
    await until(c, "online");
    expect(c.state.program).toBe("starting-soon");

    await c.call("program.switch", { scene: "scope-camera" });
    expect(c.state.program).toBe("scope-camera");
    expect(faces.scene(c.state, "scope-camera").lines[1]).toBe("PROGRAM");

    await c.call("live.set", { live: true });
    expect(c.state.live).toBe(true);
    expect(c.state.recording).toBe(true);
    expect(faces.scene(c.state, "scope-camera").lines[1]).toBe("ON AIR");

    await c.call("audio.set", { source: "mic", mute: true });
    expect(c.state.strips.mic.mute).toBe(true);

    await c.call("live.set", { live: false, end_broadcast: true });
    expect(c.state.live).toBe(false);
    expect(c.state.recording).toBe(false);

    await c.post("/record", { recording: true });
    await new Promise((r) => setTimeout(r, 50));
    expect(c.state.recording).toBe(true);
    expect(e.state.liveSince).toBeNull();
  });

  it("a refused go-live shows its preflight problems", async () => {
    const { client: c, engine: e } = await start();
    await until(c, "online");
    e.state.problems = [{ severity: "fatal", area: "destination", subject: "twitch", message: "Twitch can't be reached." }];
    await expect(c.call("live.set", { live: true })).rejects.toMatchObject({ code: 409 });
    expect(c.state.live).toBe(false);
    expect(faces.goLive(c.state, { now: 0 }).lines).toEqual(["GO LIVE", "⚠ 1 FATAL", "twitch"]);
  });

  it("pulling the network shows offline, then comes back", async () => {
    const { client: c, engine: e } = await start();
    await until(c, "online");
    await c.call("live.set", { live: true });
    expect(faces.goLive(c.state, { now: Date.now() / 1000 }).lines[0]).toBe("LIVE");

    e.pause(); // sockets stay open; nothing gets through
    const took = await until(c, "offline", 3000);
    expect(took).toBeLessThan(1500);
    expect(c.state.live).toBe(false);
    const f = faces.goLive(c.state, { now: Date.now() / 1000 });
    expect(f.lines).toEqual(["GO LIVE", "OFFLINE"]);
    expect(faces.scene(c.state, "starting-soon").lines[1]).toBe("OFFLINE");

    e.resume();
    await until(c, "online", 4000);
    // Back online, the engine's own word on air status: still live.
    expect(c.state.live).toBe(true);
  });

  it("an engine restart drops the connection and reconnects", async () => {
    const { client: c, engine: e } = await start();
    await until(c, "online");
    e.kick();
    await until(c, "offline", 2000);
    await until(c, "online", 4000);
  });

  it("a wrong token shows as refused, not offline", async () => {
    const { client: c } = await start("wrong-token");
    await until(c, "unauthorized");
    expect(faces.goLive(c.state, { now: 0 }).lines).toContain("BAD TOKEN");
  });
});
