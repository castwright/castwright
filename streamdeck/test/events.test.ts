// SPDX-License-Identifier: AGPL-3.0-or-later
// The stream event keys (#228): the hit list, the alert box and data values, in the model and
// on the key.
import { describe, expect, it } from "vitest";

import { disconnected, hitList, nextUp, reduce, type EngineState } from "../src/engine/model.js";
import { C } from "../src/keys/face.js";
import * as faces from "../src/keys/faces.js";
import { online } from "./helpers.js";

const ev = (id: number, kind: string, display: string, more: Record<string, unknown> = {}) => ({
  id,
  at: "2026-12-07T10:00:00Z",
  platform: "twitch",
  kind,
  user: { display },
  ...more,
});

const withEvents = (events: unknown[], alerts: unknown = { paused: false, queued: 0, current: null }): EngineState =>
  online({ stream_events: { session: 7, totals: {}, events, alerts } });

const apply = (s: EngineState, ...es: [string, unknown][]) => es.reduce((x, [event, data]) => reduce(x, { event, data }), s);

describe("hit list in the model", () => {
  it("comes from hello, oldest first, hidden ones left out", () => {
    const s = withEvents([ev(3, "raid", "Cara", { amount: { viewers: 42 } }), ev(1, "follow", "Ann"), ev(2, "sub", "Bo", { hidden: true })]);
    expect(s.session).toBe(7);
    expect(s.events.map((e) => e.user)).toEqual(["Ann", "Cara"]);
    expect(nextUp(s)).toMatchObject({ next: { id: 1, user: "Ann" }, left: 2 });
  });

  it("follows new events, ticks, removals and links", () => {
    let s = withEvents([ev(1, "follow", "Ann")]);
    s = apply(
      s,
      ["stream.event", ev(2, "gift", "Gus", { amount: { count: 5 } })],
      ["stream.event", ev(3, "sub", "Rae", { gifted: true })],
      ["stream.event", ev(4, "cheer", "Dee", { amount: { bits: 100 } })],
      ["stream.event", ev(4, "cheer", "Dee")], // a repeat
      ["stream.ack", { id: 1, ack: true }],
      ["stream.linked", { gift: 2, recipients: [3] }],
    );
    // Rae's sub folds under Gus's gift, so it's no row of its own.
    expect(hitList(s).map((e) => e.id)).toEqual([1, 2, 4]);
    expect(nextUp(s)).toMatchObject({ next: { id: 2 }, left: 2 });
    s = apply(s, ["stream.removed", { hidden: [2], messages: [] }]);
    // With its gift gone, the recipient is a row again, like on the desk.
    expect(nextUp(s)).toMatchObject({ next: { id: 3, user: "Rae" }, left: 2 });
    s = apply(s, ["stream.ack", { id: 3, ack: true }], ["stream.ack", { id: 4, ack: true }]);
    expect(nextUp(s)).toEqual({ next: undefined, left: 0 });
    s = apply(s, ["stream.ack", { id: 4, ack: false }]);
    expect(nextUp(s).next?.id).toBe(4);
  });

  it("an anonymous gifter is Anonymous", () => {
    const s = withEvents([ev(1, "gift", "", { user: { display: "x", anonymous: true } }), ev(2, "follow", "", { user: { login: "lo" } })]);
    expect(s.events.map((e) => e.user)).toEqual(["Anonymous", "lo"]);
  });

  it("off air, a test event isn't kept (there'd be nothing to tick)", () => {
    const s = apply(online({ stream_events: { session: null, events: [] } }), ["stream.event", ev(1, "follow", "Ann", { test: true })]);
    expect(s.events).toEqual([]);
  });

  it("a fetched list replaces what's there; a session id comes with the totals", () => {
    let s = apply(online(), ["stream.totals", { session: 9 }]);
    expect(s.session).toBe(9);
    s = apply(s, ["stream-events.list", { session: 9, events: [ev(5, "follow", "Eve")] }]);
    expect(s.events.map((e) => e.id)).toEqual([5]);
  });

  it("is wiped offline", () => {
    expect(disconnected("offline").events).toEqual([]);
  });
});

describe("hit list key", () => {
  it("names the oldest unticked event, what it was and how many are left", () => {
    const s = withEvents([ev(1, "cheer", "AVeryLongDisplayName", { amount: { bits: 500 } }), ev(2, "follow", "Bo")]);
    const f = faces.hitList(s);
    expect(f.lines).toEqual(["AVeryLongDi…", "BITS 500", "2 LEFT"]);
    expect(f.border).toBe(C.amber);
  });

  it("says what each kind was", () => {
    expect(faces.what({ kind: "super_chat", amount: { micros: 5_000_000, currency: "USD" } })).toBe("$5");
    expect(faces.what({ kind: "super_chat", amount: { micros: 1_500_000, currency: "SEK" } })).toBe("1.50 SEK");
    expect(faces.what({ kind: "gift", amount: { count: 5 } })).toBe("GIFT ×5");
    expect(faces.what({ kind: "sub", amount: { count: 1 } })).toBe("SUB");
    expect(faces.what({ kind: "raid", amount: { viewers: 42 } })).toBe("RAID 42");
    expect(faces.what({ kind: "follow" })).toBe("FOLLOW");
  });

  it("marks a test event", () => {
    expect(faces.hitList(withEvents([ev(1, "follow", "Ann", { test: true })])).lines[2]).toBe("1 LEFT · TEST");
  });

  it("all done, off air, offline", () => {
    expect(faces.hitList(withEvents([ev(1, "follow", "Ann", { ack: true })])).lines).toEqual(["HIT LIST", "ALL DONE"]);
    expect(faces.hitList(online()).lines).toEqual(["HIT LIST", "OFF AIR"]);
    expect(faces.hitList(disconnected("offline")).lines).toEqual(["HIT LIST", "OFFLINE"]);
  });
});

describe("alert box keys", () => {
  const current = { seq: 1, id: 1, kind: "cheer", user: "Ann", text: "Ann cheered 100!", remaining_ms: 3000 };

  it("pause key: on, playing, paused with a queue", () => {
    expect(faces.alerts(withEvents([]), "pause").lines).toEqual(["ALERTS", "ON"]);
    expect(faces.alerts(withEvents([], { paused: false, queued: 0, current }), "pause").lines).toEqual(["ALERTS", "PLAYING"]);
    const f = faces.alerts(withEvents([], { paused: true, queued: 3, current: null }), "pause");
    expect(f.lines).toEqual(["ALERTS", "PAUSED", "3 WAITING"]);
    expect(f.border).toBe(C.amber);
  });

  it("skip key names the alert on screen", () => {
    expect(faces.alerts(withEvents([], { paused: false, queued: 1, current }), "skip").lines).toEqual(["SKIP", "Ann", "1 WAITING"]);
    expect(faces.alerts(withEvents([]), "skip").lines).toEqual(["SKIP", "NOTHING ON"]);
  });

  it("follows stream.alerts; no alert box says so", () => {
    const s = apply(withEvents([]), ["stream.alerts", { paused: true, queued: 0, current: null }]);
    expect(s.alerts?.paused).toBe(true);
    expect(faces.alerts(online(), "pause").lines).toEqual(["ALERTS", "NO ALERTS"]);
    expect(faces.alerts(disconnected("offline"), "skip").lines).toEqual(["SKIP", "OFFLINE"]);
  });
});

describe("data value key", () => {
  it("shows a watched value and follows data.changed", () => {
    let s = apply(online(), ["data.values", { values: { "viewers.total": { value: 87, on_air: false } } }]);
    expect(faces.dataValue(s, "viewers.total").lines).toEqual(["87", "viewers.total"]);
    s = apply(s, ["data.changed", { key: "viewers.total", value: 12345 }]);
    expect(faces.dataValue(s, "viewers.total", "Viewers").lines).toEqual(["12.3K", "Viewers"]);
    s = apply(s, ["data.changed", { key: "viewers.total", value: null }]);
    expect(faces.dataValue(s, "viewers.total", "Viewers").lines).toEqual(["—", "Viewers"]);
  });

  it("not set yet, no key, offline", () => {
    expect(faces.dataValue(online(), "subs.twitch").lines).toEqual(["subs.twitch", "—"]);
    expect(faces.dataValue(online(), "").lines).toEqual(["DATA", "PICK A KEY"]);
    expect(faces.dataValue(disconnected("offline"), "subs.twitch", "Subs").lines).toEqual(["Subs", "OFFLINE"]);
  });

  it("fits values on a key", () => {
    expect(faces.shortValue(1234)).toBe("1234");
    expect(faces.shortValue(123456)).toBe("123K");
    expect(faces.shortValue(1_234_567)).toBe("1.2M");
    expect(faces.shortValue(3.14159)).toBe("3.1");
    expect(faces.shortValue("RECOVERING")).toBe("RECOVERING");
    expect(faces.shortValue(true)).toBe("YES");
  });
});
