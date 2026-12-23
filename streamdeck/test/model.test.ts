// SPDX-License-Identifier: AGPL-3.0-or-later
import { describe, expect, it } from "vitest";

import { disconnected, reduce, troubled } from "../src/engine/model.js";
import { online } from "./helpers.js";

describe("engine model", () => {
  it("comes online from a hello snapshot", () => {
    const s = online();
    expect(s.conn).toBe("online");
    expect(s.program).toBe("scope-camera");
    expect(s.scenes.map((x) => x.name)).toEqual(["Scope Camera", "BRB"]);
    expect(s.live).toBe(true);
    expect(s.liveSince).toBe(1000);
    expect(s.recording).toBe(true);
    expect(s.canGoLive).toBe(true);
    expect(s.strips.mic.mute).toBe(false);
    expect(s.units.find((u) => u.id === "pixy")?.role).toBe("source");
    expect(s.preflight).toBeUndefined();
  });

  it("an engine with no outputs can't go live", () => {
    const s = online({ live: null });
    expect(s.canGoLive).toBe(false);
    expect(s.live).toBe(false);
  });

  it("follows events", () => {
    let s = online();
    s = reduce(s, { event: "program.scene", data: { scene: "brb" } });
    expect(s.program).toBe("brb");
    s = reduce(s, { event: "live", data: { live: false, since_unix: null, recording: false, recording_since_unix: null } });
    expect([s.live, s.liveSince, s.recording]).toEqual([false, undefined, false]);
    s = reduce(s, { event: "audio.strip", data: { source: "mic", volume: 0.5, mute: true } });
    expect(s.strips.mic).toEqual({ source: "mic", volume: 0.5, mute: true });
    s = reduce(s, {
      event: "preflight",
      data: {
        problems: [{ severity: "fatal", area: "destination", subject: "twitch", message: "Twitch can't be reached." }],
        refuse: true,
        ok: false,
        clear: false,
      },
    });
    expect(s.preflight?.clear).toBe(false);
    expect(s.preflight?.problems[0].subject).toBe("twitch");
  });

  it("works out `clear` when an older engine leaves it out", () => {
    const s = reduce(online(), {
      event: "preflight",
      data: { problems: [{ severity: "fatal", area: "key", subject: "yt", message: "No key." }], refuse: false },
    });
    expect(s.preflight?.clear).toBe(true);
  });

  it("a disconnected state knows nothing, so nothing is live", () => {
    const s = disconnected("offline", "no word for 3 s");
    expect(s.live).toBe(false);
    expect(s.recording).toBe(false);
    expect(s.program).toBeUndefined();
    expect(s.scenes).toEqual([]);
  });

  it("ignores events unless online", () => {
    const off = disconnected("offline");
    expect(reduce(off, { event: "live", data: { live: true, since_unix: 5 } })).toBe(off);
    expect(reduce(off, { event: "program.scene", data: { scene: "brb" } })).toBe(off);
  });

  it("lists units that are down, by name", () => {
    let s = online();
    expect(troubled(s)).toEqual([]);
    s = reduce(s, {
      event: "status",
      data: { units: { pixy: { state: "offline", reason: "unplugged", retry_in_ms: 1000, restarts: 2 }, twitch: { state: "stopped", restarts: 0 } } },
    });
    expect(troubled(s)).toEqual([{ id: "pixy", name: "PIXY", state: "offline", reason: "unplugged" }]);
  });
});

describe("plugin actions in the model", () => {
  it("are unknown until asked, and kept from plugins.actions", () => {
    let s = online();
    expect(s.plugins).toBeUndefined();
    s = reduce(s, {
      event: "plugins.actions",
      data: {
        plugins: [
          {
            id: "duplexchat",
            name: "duplexchat",
            actions: [{ id: "chat.clear", name: "Clear chat" }, { id: "chat.send", name: "Send to chat", params: { type: "object" } }, { name: "no id" }],
          },
          { name: "no id either" },
        ],
      },
    });
    expect(s.plugins).toEqual([
      {
        id: "duplexchat",
        name: "duplexchat",
        actions: [
          { id: "chat.clear", name: "Clear chat", description: undefined, params: undefined },
          { id: "chat.send", name: "Send to chat", description: undefined, params: { type: "object" } },
        ],
      },
    ]);
    // A reconnect forgets them; so does going offline.
    expect(reduce(s, { event: "hello", data: {} }).plugins).toBeUndefined();
    expect(disconnected("offline").plugins).toBeUndefined();
  });
});

describe("predictions in the model", () => {
  const pred = (state: string, over: Record<string, unknown> = {}) => ({
    id: 7,
    question: "Will it live?",
    state,
    totals: { yes: 300, no: 100 },
    bettors: { yes: 1, no: 1 },
    pot: 400,
    ...over,
  });

  it("is unknown until a key asks, and a new connection forgets it", () => {
    expect(online().predictions).toBeUndefined();
    const s = reduce(online(), { event: "predictions.list", data: { prediction: pred("open"), recent: [], available: true } });
    expect(s.predictions?.current?.state).toBe("open");
    expect(reduce(s, { event: "hello", data: {} }).predictions).toBeUndefined();
  });

  it("takes it from hello when the engine sends it; null there means not set up", () => {
    const s = online({ predictions: { prediction: pred("closed"), recent: [], available: true } });
    expect(s.predictions?.current).toMatchObject({ state: "closed", pot: 400 });
    expect(online({ predictions: null }).predictions).toEqual({ available: false });
    expect(online().predictions).toBeUndefined();
  });

  it("falls back to the newest settled one, and keeps `available`", () => {
    const s = reduce(online(), {
      event: "predictions.list",
      data: { prediction: null, recent: [pred("resolved", { outcome: "yes" }), pred("cancelled", { id: 6 })], available: false },
    });
    expect(s.predictions).toEqual({
      available: false,
      current: { id: 7, question: "Will it live?", state: "resolved", outcome: "yes", totals: { yes: 300, no: 100 }, bettors: { yes: 1, no: 1 }, pot: 400 },
    });
  });

  it("follows the prediction event, and ignores junk", () => {
    let s = reduce(online(), { event: "prediction", data: { prediction: pred("open") } });
    expect(s.predictions).toMatchObject({ available: true, current: { state: "open", pot: 400 } });
    s = reduce(s, { event: "prediction", data: { prediction: pred("closed", { pot: 500 }) } });
    expect(s.predictions?.current).toMatchObject({ state: "closed", pot: 500 });
    expect(reduce(s, { event: "prediction", data: { prediction: { id: 1, state: "maybe" } } })).toBe(s);
    expect(reduce(s, { event: "prediction", data: { prediction: null } })).toBe(s);
  });
});
