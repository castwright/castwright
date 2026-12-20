// SPDX-License-Identifier: AGPL-3.0-or-later
import { describe, expect, it } from "vitest";

import { type Conn, disconnected, reduce } from "../src/engine/model.js";
import { C, dataUrl, db, elapsed, stepVolume, svg } from "../src/keys/face.js";
import * as faces from "../src/keys/faces.js";
import { online } from "./helpers.js";

const offAir = () => online({ live: { live: false, since_unix: null, recording: false, recording_since_unix: null } });
const withPreflight = (problems: unknown[], refuse = true) =>
  reduce(offAir(), { event: "preflight", data: { problems, refuse } });

describe("go-live key", () => {
  it("is red with the on-air clock while live", () => {
    const f = faces.goLive(online(), { now: 1000 + 3725 });
    expect(f.bg).toBe(C.red);
    expect(f.lines).toEqual(["LIVE", "1:02:05"]);
  });

  it("says HOLD → END and fills while held on air", () => {
    const f = faces.goLive(online(), { now: 1010, hold: 0.5 });
    expect(f.lines).toContain("HOLD → END");
    expect(f.bar).toBe(0.5);
  });

  for (const conn of ["offline", "connecting", "unauthorized", "unconfigured"] as Conn[]) {
    it(`never shows live while the engine is ${conn}`, () => {
      const s = disconnected(conn as Exclude<Conn, "online">);
      const f = faces.goLive(s, { now: 2000 });
      expect(f.bg).not.toBe(C.red);
      expect(f.lines).not.toContain("LIVE");
      expect(f.lines[0]).toBe("GO LIVE");
      expect(svg(f)).not.toContain(C.red);
    });
  }

  it("shows OFFLINE after the connection drops mid-show", () => {
    const f = faces.goLive(disconnected("offline", "no word for 3 s"), { now: 2000 });
    expect(f.lines).toEqual(["GO LIVE", "OFFLINE"]);
  });

  it("shows BAD TOKEN when the engine refuses the token", () => {
    expect(faces.goLive(disconnected("unauthorized"), { now: 0 }).lines).toContain("BAD TOKEN");
  });

  it("shows fatal preflight problems with the first subject", () => {
    const f = faces.goLive(
      withPreflight([
        { severity: "fatal", area: "destination", subject: "twitch", message: "Twitch can't be reached." },
        { severity: "fatal", area: "key", subject: "youtube", message: "No stream key." },
        { severity: "warning", area: "source", subject: "mic", message: "Mic offline." },
      ]),
      { now: 0 },
    );
    expect(f.lines).toEqual(["GO LIVE", "⚠ 2 FATAL", "twitch"]);
    expect(f.border).toBe(C.red);
  });

  it("marks fatal problems amber, not blocking, when the engine only warns", () => {
    const f = faces.goLive(
      withPreflight([{ severity: "fatal", area: "disk", subject: "recording", message: "Disk full." }], false),
      { now: 0 },
    );
    expect(f.lines[1]).toBe("⚠ 1 FATAL");
    expect(f.border).toBe(C.amber);
  });

  it("shows warnings without blocking", () => {
    const f = faces.goLive(withPreflight([{ severity: "warning", area: "source", subject: "mic", message: "Mic starting." }]), { now: 0 });
    expect(f.lines).toEqual(["GO LIVE", "1 WARNING", "mic"]);
  });

  it("is READY after a clean preflight, HOLD before one", () => {
    expect(faces.goLive(withPreflight([]), { now: 0 }).lines).toEqual(["GO LIVE", "READY"]);
    expect(faces.goLive(offAir(), { now: 0 }).lines).toEqual(["GO LIVE", "HOLD"]);
  });

  it("shows a refusal for a while", () => {
    const f = faces.goLive(offAir(), { now: 0, error: "Twitch can't be reached." });
    expect(f.lines[0]).toBe("REFUSED");
  });

  it("says when there are no outputs", () => {
    expect(faces.goLive(online({ live: null }), { now: 0 }).lines).toEqual(["GO LIVE", "NO OUTPUTS"]);
  });
});

describe("scene keys", () => {
  it("light while their scene is on program, red on air", () => {
    expect(faces.scene(online(), "scope-camera").lines).toEqual(["Scope Camera", "ON AIR"]);
    expect(faces.scene(online(), "scope-camera").bg).toBe(C.red);
    expect(faces.scene(offAir(), "scope-camera").bg).toBe(C.blue);
    expect(faces.scene(online(), "brb").bg).toBe(C.off);
  });

  it("go dark while offline, whatever the last program was", () => {
    const f = faces.scene(disconnected("offline"), "scope-camera");
    expect(f.bg).toBe(C.off);
    expect(f.lines[1]).toBe("OFFLINE");
  });

  it("say when the scene doesn't exist", () => {
    expect(faces.scene(online(), "nope").lines).toEqual(["nope", "NO SCENE"]);
  });

  it("use a label when given", () => {
    expect(faces.scene(online(), "scope-camera", "Scope").lines[0]).toBe("Scope");
  });
});

describe("other keys", () => {
  it("slate lights while on, and goes dark offline", () => {
    const on = reduce(online(), { event: "program.scene", data: { scene: "brb" } });
    expect(faces.slate(on, "brb").bg).toBe(C.slate);
    expect(faces.slate(online(), "brb").bg).toBe(C.off);
    expect(faces.slate(disconnected("offline"), "brb").lines[1]).toBe("OFFLINE");
  });

  it("mute shows the strip's state", () => {
    expect(faces.mute(online(), "mic").lines).toEqual(["MIC", "LIVE"]);
    const muted = reduce(online(), { event: "audio.strip", data: { source: "mic", volume: 1, mute: true } });
    expect(faces.mute(muted, "mic").bg).toBe(C.red);
    expect(faces.mute(online(), "music").lines).toEqual(["MUSIC", "NO STRIP"]);
  });

  it("volume shows dB and a bar", () => {
    const s = reduce(online(), { event: "audio.strip", data: { source: "music", volume: 0.5, mute: false } });
    const f = faces.volume(s, "music", "up");
    expect(f.lines).toEqual(["▲ MUSIC", "−6.0 dB"]);
    expect(f.bar).toBe(0.25);
  });

  it("record shows the recording clock", () => {
    const f = faces.record(online(), 990 + 65);
    expect(f.lines).toEqual(["REC", "1:05"]);
    expect(f.dot).toBe(true);
    expect(faces.record(disconnected("offline"), 0).dot).toBeUndefined();
  });

  it("status is OK, names what's down, and says offline", () => {
    expect(faces.status(online()).lines).toEqual(["OK", "6000 kbps"]);
    const s = reduce(online(), { event: "status", data: { units: { pixy: { state: "offline", reason: "gone" }, program: { state: "stalled" } } } });
    expect(faces.status(s).lines[0]).toBe("2 DOWN");
    expect(faces.status(s, 0).lines[1]).toBe("PIXY");
    expect(faces.status(s, 1).lines[1]).toBe("Program");
    expect(faces.status(disconnected("offline")).lines).toEqual(["ENGINE", "OFFLINE"]);
  });

  it("profile keys light the active profile and wait for off air", () => {
    const profiles = { active: "bench", profiles: [{ id: "bench", name: "BENCH" }, { id: "test", name: "Test rig" }] };
    expect(faces.profile(online()).lines).toEqual(["PROFILE", "NONE"]);
    const onAir = online({ profiles });
    expect(faces.profile(onAir, "bench").lines).toEqual(["BENCH", "ACTIVE"]);
    expect(faces.profile(onAir, "test").lines).toEqual(["Test rig", "OFF AIR", "FIRST"]);
    const offAir = online({ profiles, live: { live: false, recording: false } });
    expect(faces.profile(offAir, "test").lines).toEqual(["PROFILE", "Test rig"]);
    expect(faces.profile(offAir).lines).toEqual(["NEXT", "Test rig"]);
    expect(faces.profile(offAir, "dj").lines).toEqual(["PROFILE", "dj", "UNKNOWN"]);
    const switched = reduce(offAir, { event: "profile.switched", data: { ...profiles, active: "test" } });
    expect(faces.profile(switched, "test").lines).toEqual(["Test rig", "ACTIVE"]);
    expect(faces.profileTarget(switched)).toBe("bench");
  });
});

describe("drawing helpers", () => {
  it("formats the clock", () => {
    expect(elapsed(0)).toBe("0:00");
    expect(elapsed(59.9)).toBe("0:59");
    expect(elapsed(3600)).toBe("1:00:00");
    expect(elapsed(-5)).toBe("0:00");
  });

  it("steps volume in dB and clamps", () => {
    expect(stepVolume(1, -6)).toBeCloseTo(0.5012, 3);
    expect(stepVolume(2, 3)).toBe(2);
    expect(stepVolume(0, 3)).toBeCloseTo(0.001, 4);
    expect(stepVolume(0.0011, -3)).toBe(0);
    expect(db(0)).toBe("−∞ dB");
    expect(db(1)).toBe("0.0 dB");
    expect(db(0.99999)).toBe("0.0 dB");
    expect(db(2)).toBe("+6.0 dB");
  });

  it("shrinks long labels to fit the key", () => {
    const big = svg({ bg: "#000", fg: "#fff", lines: ["GO LIVE"] });
    const long = svg({ bg: "#000", fg: "#fff", lines: ["Programmer"] });
    const sizeOf = (x: string) => Number(/font-size="(\d+)"/.exec(x)?.[1]);
    expect(sizeOf(big)).toBe(29);
    expect(sizeOf(long) * 0.62 * 10).toBeLessThanOrEqual(126);
  });

  it("escapes text in the SVG", () => {
    const url = dataUrl({ bg: "#000", fg: "#fff", lines: ["<b>&"] });
    expect(decodeURIComponent(url)).toContain("&lt;b&gt;&amp;");
  });
});

describe("plugin action keys", () => {
  const running = (over = {}) =>
    reduce(online(), {
      event: "plugins.actions",
      data: { plugins: [{ id: "duplexchat", name: "duplexchat", actions: [{ id: "chat.clear", name: "Clear chat" }] }], ...over },
    });

  it("name the action and the plugin while it runs", () => {
    const f = faces.pluginAction(running(), "duplexchat", "chat.clear");
    expect(f.lines).toEqual(["Clear chat", "duplexchat"]);
    expect(f.border).toBe(C.blue);
    expect(faces.pluginAction(running(), "duplexchat", "chat.clear", "CLEAR").lines[0]).toBe("CLEAR");
  });

  it("show a fault while the plugin is down or doesn't offer the action", () => {
    const down = faces.pluginAction(running({ plugins: [] }), "duplexchat", "chat.clear", "Clear");
    expect(down.lines).toEqual(["Clear", "PLUGIN DOWN", "duplexchat"]);
    expect(down.border).toBe(C.amber);
    expect(faces.pluginAction(running(), "duplexchat", "chat.send").lines.slice(0, 2)).toEqual(["chat.send", "NOT OFFERED"]);
  });

  it("say nothing about the plugin before it's asked, or while the engine's away", () => {
    expect(faces.pluginAction(online(), "duplexchat", "chat.clear").lines).toEqual(["chat.clear", "…"]);
    expect(faces.pluginAction(disconnected("offline"), "duplexchat", "chat.clear", "Clear").lines).toEqual(["Clear", "OFFLINE"]);
    expect(faces.pluginAction(running(), "", "").lines).toEqual(["PLUGIN", "PICK AN ACTION"]);
  });

  it("show a call in flight and a failure", () => {
    expect(faces.pluginAction(running(), "duplexchat", "chat.clear", undefined, { pending: true }).lines[1]).toBe("…");
    const f = faces.pluginAction(running(), "duplexchat", "chat.clear", undefined, { error: "NO ANSWER" });
    expect(f.lines[1]).toBe("NO ANSWER");
    expect(f.bg).toBe(C.redDark);
  });
});

describe("marker key", () => {
  it("is ready on air and says no off air", () => {
    expect(faces.marker(online(), "Mark").lines).toEqual(["Mark", "DROP"]);
    expect(faces.marker(online()).border).toBe(C.blue);
    expect(faces.marker(offAir()).lines).toEqual(["MARKER", "OFF AIR"]);
    expect(faces.marker(disconnected("offline"), "Mark").lines).toEqual(["Mark", "OFFLINE"]);
  });

  it("shows the marker it dropped and what Twitch said", () => {
    const f = faces.marker(online(), undefined, { done: { id: 3, twitch: "created" } });
    expect(f.lines).toEqual(["MARKED", "#3", "+ TWITCH"]);
    expect(f.bg).toBe(C.green);
    expect(faces.marker(online(), undefined, { done: { id: 4, twitch: "missing_scope" } }).lines[2]).toBe("TWITCH SIGN-IN");
    expect(faces.marker(online(), undefined, { done: { id: 5 } }).lines).toEqual(["MARKED", "#5"]);
    expect(faces.twitchWord("not_live")).toBe("TWITCH OFF AIR");
    expect(faces.twitchWord("failed")).toBe("TWITCH FAILED");
  });

  it("shows a call in flight and a failure", () => {
    expect(faces.marker(online(), "Mark", { pending: true }).lines).toEqual(["Mark", "…"]);
    const f = faces.marker(online(), "Mark", { error: "OFF AIR" });
    expect(f.lines).toEqual(["Mark", "OFF AIR"]);
    expect(f.bg).toBe(C.redDark);
  });
});
