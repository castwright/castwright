// SPDX-License-Identifier: AGPL-3.0-or-later
// What each key shows for an engine state. Every face handles "not online" first, so no key can
// show a live, lit or recording state while the engine isn't vouching for it.

import { type EngineState, type HitEvent, going, nextUp, sceneName, troubled } from "../engine/model.js";
import { C, type Face, clip, db, elapsed } from "./face.js";

/** The face for any key while the engine isn't online. */
export function notOnline(s: EngineState, label?: string): Face {
  const top = label ? clip(label) : "ENGINE";
  switch (s.conn) {
    case "unconfigured":
      return { bg: C.off, fg: C.dim, lines: [top, "SET UP"], border: C.grey };
    case "unauthorized":
      return { bg: C.off, fg: C.amberText, lines: [top, "BAD TOKEN"], border: C.amber };
    case "connecting":
      return { bg: C.off, fg: C.dim, lines: [top, "CONNECTING"] };
    default:
      return { bg: C.off, fg: C.dim, lines: [top, "OFFLINE"], border: C.grey };
  }
}

export interface GoLiveView {
  /** Unix seconds, local clock. */
  now: number;
  /** 0–1 while the key is held. */
  hold?: number;
  /** A request is in flight. */
  pending?: "start" | "end";
  /** A refusal or failure to show for a few seconds. */
  error?: string;
}

export function goLive(s: EngineState, v: GoLiveView): Face {
  if (s.conn !== "online") return notOnline(s, "GO LIVE");
  if (!s.canGoLive) return { bg: C.off, fg: C.dim, lines: ["GO LIVE", "NO OUTPUTS"] };
  if (v.pending === "start") return { bg: C.redDark, fg: C.text, lines: ["GOING", "LIVE…"] };
  if (v.pending === "end") return { bg: C.redDark, fg: C.text, lines: ["ENDING…"] };
  if (s.live) {
    const since = s.liveSince ?? v.now;
    return {
      bg: C.red,
      fg: "#fff",
      lines: ["LIVE", elapsed(v.now - since), v.hold !== undefined ? "HOLD → END" : ""].filter(Boolean),
      bar: v.hold,
      barColor: "#fff",
    };
  }
  const fatal = s.preflight?.problems.filter((p) => p.severity === "fatal") ?? [];
  const warnings = s.preflight?.problems.filter((p) => p.severity === "warning") ?? [];
  if (v.error) {
    return { bg: C.redDark, fg: C.amberText, lines: ["REFUSED", clip(v.error)], border: C.red };
  }
  const blocked = s.preflight !== undefined && !s.preflight.clear;
  if (blocked || fatal.length > 0) {
    return {
      bg: blocked ? C.redDark : C.off,
      fg: C.amberText,
      lines: ["GO LIVE", `⚠ ${fatal.length} FATAL`, clip(fatal[0]?.subject || fatal[0]?.area || "")].filter(Boolean),
      border: blocked ? C.red : C.amber,
      bar: v.hold,
    };
  }
  if (warnings.length > 0) {
    return {
      bg: C.off,
      fg: C.text,
      lines: ["GO LIVE", `${warnings.length} WARNING${warnings.length > 1 ? "S" : ""}`, clip(warnings[0].subject || warnings[0].area)],
      border: C.amber,
      bar: v.hold,
      barColor: C.red,
    };
  }
  return {
    bg: C.off,
    fg: C.text,
    lines: ["GO LIVE", s.preflight ? "READY" : "HOLD"],
    border: s.preflight ? C.green : undefined,
    bar: v.hold,
    barColor: C.red,
  };
}

export function scene(s: EngineState, id: string, label?: string): Face {
  const name = clip(label || (s.conn === "online" ? sceneName(s, id) : id) || "SCENE");
  if (s.conn !== "online") return notOnline(s, name);
  if (!id) return { bg: C.off, fg: C.dim, lines: ["SCENE", "PICK ONE"] };
  if (!s.scenes.some((x) => x.id === id)) return { bg: C.off, fg: C.amberText, lines: [name, "NO SCENE"], border: C.amber };
  if (s.program === id) {
    return { bg: s.live ? C.red : C.blue, fg: "#fff", lines: [name, s.live ? "ON AIR" : "PROGRAM"] };
  }
  return { bg: C.off, fg: C.dim, lines: [name] };
}

/** The BRB slate: a scene key that lights amber, and remembers where to go back to. */
export function slate(s: EngineState, id: string, label?: string): Face {
  const name = clip(label || "BRB");
  if (s.conn !== "online") return notOnline(s, name);
  if (!s.scenes.some((x) => x.id === id)) return { bg: C.off, fg: C.amberText, lines: [name, "NO SCENE"], border: C.amber };
  if (s.program === id) return { bg: C.slate, fg: "#fff", lines: [name, "ON — PRESS", "TO RETURN"], border: s.live ? C.red : undefined };
  return { bg: C.off, fg: C.text, lines: [name, "SLATE"] };
}

export function mute(s: EngineState, source: string, label?: string): Face {
  const name = clip(label || source.toUpperCase());
  if (s.conn !== "online") return notOnline(s, name);
  const st = s.strips[source];
  if (!st) return { bg: C.off, fg: C.amberText, lines: [name, "NO STRIP"], border: C.amber };
  return st.mute
    ? { bg: C.red, fg: "#fff", lines: [name, "MUTED"] }
    : { bg: C.green, fg: "#fff", lines: [name, "LIVE"] };
}

export type VolumeMode = "up" | "down" | "mute";

export function volume(s: EngineState, source: string, mode: VolumeMode, label?: string): Face {
  const name = clip(label || source.toUpperCase());
  if (s.conn !== "online") return notOnline(s, name);
  const st = s.strips[source];
  if (!st) return { bg: C.off, fg: C.amberText, lines: [name, "NO STRIP"], border: C.amber };
  const arrow = mode === "up" ? "▲ " : mode === "down" ? "▼ " : "";
  return {
    bg: st.mute ? C.redDark : C.off,
    fg: C.text,
    lines: [`${arrow}${name}`, st.mute ? "MUTED" : db(st.volume)],
    bar: st.volume / 2,
    barColor: st.mute ? C.dim : C.green,
  };
}

export function record(s: EngineState, now: number, pending = false): Face {
  if (s.conn !== "online") return notOnline(s, "REC");
  if (!s.canGoLive) return { bg: C.off, fg: C.dim, lines: ["REC", "NO OUTPUTS"] };
  if (pending) return { bg: C.redDark, fg: C.text, lines: ["REC", "…"] };
  if (s.recording) {
    return { bg: C.redDark, fg: "#fff", lines: ["REC", elapsed(now - (s.recordingSince ?? now))], dot: true, border: C.red };
  }
  return { bg: C.off, fg: C.dim, lines: ["REC", "OFF"] };
}

/** Health at a glance. `page` picks which troubled unit to name when there are several. */
export function status(s: EngineState, page = 0): Face {
  if (s.conn !== "online") return notOnline(s);
  const bad = troubled(s);
  if (bad.length === 0) {
    const kbps = Object.values(s.status).reduce((a, u) => a + (u.kbps ?? 0), 0);
    return {
      bg: C.green,
      fg: "#fff",
      lines: ["OK", s.live && kbps > 0 ? `${Math.round(kbps)} kbps` : s.version ? `v${s.version}` : "ONLINE"],
    };
  }
  const u = bad[page % bad.length];
  return {
    bg: C.amber,
    fg: "#fff",
    lines: [`${bad.length} DOWN`, clip(u.name), u.state.toUpperCase()],
  };
}

/** The profile a key switches to: its own setting, else the one after the active one. */
export function profileTarget(s: EngineState, id?: string): string | undefined {
  const list = s.profiles.list;
  if (id) return id;
  if (list.length < 2) return undefined;
  const i = list.findIndex((p) => p.id === s.profiles.active);
  return list[(i + 1) % list.length].id;
}

/** A rig profile key: lit while its profile is active; switching waits for off air. */
export function profile(s: EngineState, id?: string, label?: string): Face {
  if (s.conn !== "online") return notOnline(s, "PROFILE");
  const list = s.profiles.list;
  if (list.length === 0) return { bg: C.off, fg: C.dim, lines: ["PROFILE", "NONE"] };
  const target = profileTarget(s, id);
  const p = list.find((x) => x.id === target);
  if (!p) return { bg: C.off, fg: C.amberText, lines: ["PROFILE", clip(target ?? "?"), "UNKNOWN"], border: C.amber };
  const name = clip(label || p.name);
  if (id && p.id === s.profiles.active) return { bg: C.green, fg: "#fff", lines: [name, "ACTIVE"] };
  if (s.live || s.recording) return { bg: C.off, fg: C.dim, lines: [name, "OFF AIR", "FIRST"] };
  return { bg: C.off, fg: C.text, lines: [id ? "PROFILE" : "NEXT", name] };
}

// ---------------------------------------------------------------------------------------------
// Stream events: the hit list, the alert box and data channel values (#228).

const KINDS: Record<string, string> = {
  follow: "FOLLOW",
  sub: "SUB",
  resub: "RESUB",
  member: "MEMBER",
  member_milestone: "MEMBER",
  gift: "GIFT",
  member_gift: "GIFT",
  cheer: "BITS",
  super_chat: "SUPER CHAT",
  super_sticker: "STICKER",
  donation: "TIP",
  charity: "CHARITY",
  raid: "RAID",
  redemption: "REWARD",
  hype_train: "HYPE TRAIN",
};

/** Money in a currency's own unit, from the engine's millionths. */
function money(micros: number, currency: string): string {
  const v = micros / 1_000_000;
  const sym: Record<string, string> = { USD: "$", CAD: "$", AUD: "$", EUR: "€", GBP: "£", JPY: "¥" };
  const n = Number.isInteger(v) ? String(v) : v.toFixed(2);
  return sym[currency] ? `${sym[currency]}${n}` : `${n} ${currency}`;
}

/** What an event was, short enough for a key: `BITS 100`, `GIFT ×5`, `$5`, `RAID 42`. */
export function what(e: Pick<HitEvent, "kind" | "amount">): string {
  const a = e.amount ?? {};
  const kind = KINDS[e.kind] ?? e.kind.toUpperCase();
  if (typeof a.micros === "number" && typeof a.currency === "string") return money(a.micros, a.currency);
  if (typeof a.bits === "number") return `${kind} ${a.bits}`;
  if (typeof a.viewers === "number") return `${kind} ${a.viewers}`;
  if (typeof a.count === "number" && a.count > 1) return `${kind} ×${a.count}`;
  if (typeof a.level === "number") return `${kind} ${a.level}`;
  return kind;
}

/** "Next on the hit list": the oldest event not ticked off, and how many are left. */
export function hitList(s: EngineState, pending = false): Face {
  if (s.conn !== "online") return notOnline(s, "HIT LIST");
  if (s.session === undefined && s.events.length === 0) return { bg: C.off, fg: C.dim, lines: ["HIT LIST", "OFF AIR"] };
  const { next, left } = nextUp(s);
  if (!next) return { bg: C.off, fg: C.text, lines: ["HIT LIST", "ALL DONE"], border: C.green };
  return {
    bg: pending ? C.grey : C.off,
    fg: C.text,
    lines: [clip(next.user, 12), what(next), `${left} LEFT${next.test ? " · TEST" : ""}`],
    border: next.test ? C.grey : C.amber,
  };
}

export type AlertMode = "pause" | "skip";

/** The alert box: hold and let go of the queue, or skip the alert on screen. */
export function alerts(s: EngineState, mode: AlertMode): Face {
  const top = mode === "skip" ? "SKIP" : "ALERTS";
  if (s.conn !== "online") return notOnline(s, top);
  const q = s.alerts;
  if (!q) return { bg: C.off, fg: C.dim, lines: [top, "NO ALERTS"] };
  const waiting = q.queued > 0 ? `${q.queued} WAITING` : "";
  if (mode === "skip") {
    if (!q.current) return { bg: C.off, fg: C.dim, lines: ["SKIP", "NOTHING ON", waiting].filter(Boolean) };
    return { bg: C.blue, fg: "#fff", lines: ["SKIP", clip(q.current.user || q.current.kind.toUpperCase()), waiting].filter(Boolean) };
  }
  if (q.paused) {
    return { bg: C.slate, fg: "#fff", lines: ["ALERTS", "PAUSED", waiting].filter(Boolean), border: C.amber };
  }
  return { bg: C.off, fg: C.text, lines: ["ALERTS", q.current ? "PLAYING" : "ON", waiting].filter(Boolean) };
}

/** A value short enough for a key: 1234 stays, 12 345 is 12.3K, 1 234 567 is 1.2M. */
export function shortValue(v: unknown): string {
  if (v === null || v === undefined) return "—";
  if (typeof v === "number") {
    const a = Math.abs(v);
    if (a >= 1_000_000) return `${(v / 1_000_000).toFixed(a >= 10_000_000 ? 0 : 1)}M`;
    if (a >= 10_000) return `${(v / 1000).toFixed(a >= 100_000 ? 0 : 1)}K`;
    return Number.isInteger(v) ? String(v) : v.toFixed(1);
  }
  if (typeof v === "boolean") return v ? "YES" : "NO";
  if (typeof v === "string") return clip(v, 10);
  return "…";
}

/** A data channel value, e.g. `viewers.total`. */
export function dataValue(s: EngineState, key: string, label?: string): Face {
  const name = clip(label || key || "DATA");
  if (s.conn !== "online") return notOnline(s, name);
  if (!key) return { bg: C.off, fg: C.dim, lines: ["DATA", "PICK A KEY"] };
  if (!(key in s.data)) return { bg: C.off, fg: C.dim, lines: [name, "—"] };
  return { bg: C.off, fg: C.text, lines: [shortValue(s.data[key]), name] };
}

export interface PluginActionView {
  /** A call is in flight. */
  pending?: boolean;
  /** A failure to show for a few seconds. */
  error?: string;
}

/** A plugin action key: what it calls, or why it can't. The fault state while the plugin's down. */
export function pluginAction(s: EngineState, plugin: string, action: string, label?: string, v: PluginActionView = {}): Face {
  const p = s.plugins?.find((x) => x.id === plugin);
  const a = p?.actions.find((x) => x.id === action);
  const name = clip(label || a?.name || action || "PLUGIN");
  if (s.conn !== "online") return notOnline(s, name);
  if (!plugin || !action) return { bg: C.off, fg: C.dim, lines: ["PLUGIN", "PICK AN ACTION"], border: C.grey };
  // Not asked yet: say nothing about the plugin rather than guess.
  if (!s.plugins) return { bg: C.off, fg: C.dim, lines: [name, "…"] };
  if (!p) return { bg: C.off, fg: C.amberText, lines: [name, "PLUGIN DOWN", clip(plugin)], border: C.amber };
  if (!a) return { bg: C.off, fg: C.amberText, lines: [name, "NOT OFFERED", clip(p.name)], border: C.amber };
  if (v.pending) return { bg: C.grey, fg: C.text, lines: [name, "…"] };
  if (v.error) return { bg: C.redDark, fg: C.text, lines: [name, clip(v.error)], border: C.red };
  return { bg: C.off, fg: C.text, lines: [name, clip(p.name)], border: C.blue };
}

export interface MarkerView {
  /** A call is in flight. */
  pending?: boolean;
  /** Just dropped: its number in the stream and what Twitch said. */
  done?: { id: number; twitch?: string };
  /** A failure to show for a few seconds. */
  error?: string;
}

/** Twitch's part of a marker, short enough for a key. */
export function twitchWord(state: string | undefined): string {
  switch (state) {
    case undefined:
      return "";
    case "created":
      return "+ TWITCH";
    case "missing_scope":
      return "TWITCH SIGN-IN";
    case "not_live":
      return "TWITCH OFF AIR";
    case "not_signed_in":
    case "off":
      return "NO TWITCH";
    default:
      return "TWITCH FAILED";
  }
}

/** The marker key (#687): drops a marker on air; says so, and whether Twitch got one too. */
export function marker(s: EngineState, label?: string, v: MarkerView = {}): Face {
  const name = clip(label || "MARKER");
  if (s.conn !== "online") return notOnline(s, name);
  if (v.pending) return { bg: C.grey, fg: C.text, lines: [name, "…"] };
  if (v.error) return { bg: C.redDark, fg: C.text, lines: [name, clip(v.error)], border: C.red };
  if (v.done) {
    return { bg: C.green, fg: "#fff", lines: ["MARKED", `#${v.done.id}`, clip(twitchWord(v.done.twitch))].filter(Boolean) };
  }
  if (!s.live) return { bg: C.off, fg: C.dim, lines: [name, "OFF AIR"] };
  return { bg: C.off, fg: C.text, lines: [name, "DROP"], border: C.blue };
}

// ---------------------------------------------------------------------------------------------
// "Will it live?" (#686).

/** Points, short enough for a key: 950, 1,700, 12.3K, 1.2M. */
export function pts(n: number): string {
  if (n < 10_000) return n.toLocaleString("en-US");
  if (n < 1_000_000) return `${(n / 1000).toFixed(n < 100_000 ? 1 : 0).replace(/\.0$/, "")}K`;
  return `${(n / 1_000_000).toFixed(1).replace(/\.0$/, "")}M`;
}

export interface PredictionView {
  /** A call is in flight. */
  pending?: boolean;
  /** A failure to show for a few seconds. */
  error?: string;
}

/** What the open/lock key does next, from the engine's word: open one, lock the open one, or
 * nothing (locked: settling is the resolve keys'). */
export function predictionNext(s: EngineState): "open" | "lock" | undefined {
  const p = s.predictions;
  if (s.conn !== "online" || !p || !p.available) return undefined;
  if (p.current?.state === "open") return "lock";
  if (p.current?.state === "closed") return undefined;
  return "open";
}

/** The last settled prediction, in a few letters. */
function lastWord(p: EngineState["predictions"]): string {
  const c = p?.current;
  if (!c || c.state === "open" || c.state === "closed") return "";
  if (c.state === "cancelled" || !(c.outcome && c.bettors[c.outcome] > 0)) return "LAST: REFUND";
  return `LAST: ${c.outcome === "no" ? "NO" : "YES"}`;
}

/** The prediction key: opens the bench's prediction, then locks it. Green while bets are open,
 * amber once locked, waiting on a resolve key. */
export function prediction(s: EngineState, label?: string, v: PredictionView = {}): Face {
  const name = clip(label || "PREDICT");
  if (s.conn !== "online") return notOnline(s, name);
  if (v.pending) return { bg: C.grey, fg: C.text, lines: [name, "…"] };
  if (v.error) return { bg: C.redDark, fg: C.text, lines: [name, clip(v.error)], border: C.red };
  const p = s.predictions;
  if (!p) return { bg: C.off, fg: C.dim, lines: [name, "—"] };
  if (!p.available) return { bg: C.off, fg: C.dim, lines: [name, "NO POINTS"] };
  const c = p.current;
  if (c?.state === "open") return { bg: C.green, fg: "#fff", lines: ["BETS OPEN", `${pts(c.pot)} PTS`, "PRESS: LOCK"] };
  if (c?.state === "closed") return { bg: C.slate, fg: "#fff", lines: ["LOCKED", `${pts(c.pot)} PTS`, "RESOLVE"], border: C.amber };
  return { bg: C.off, fg: C.text, lines: [name, "OPEN", lastWord(p)].filter(Boolean), border: C.blue };
}

export type ResolveMode = "yes" | "no" | "refund";

export interface ResolveView {
  /** 0–1 while the key is held. */
  hold?: number;
  pending?: boolean;
  /** Just settled: what it did. */
  done?: string;
  error?: string;
}

const RESOLVE_NAMES: Record<ResolveMode, string> = { yes: "YES WINS", no: "NO WINS", refund: "REFUND" };

/** A resolve key: hold to settle the going prediction as yes, as no, or refund every stake. */
export function resolve(s: EngineState, mode: ResolveMode, label?: string, v: ResolveView = {}): Face {
  const name = clip(label || RESOLVE_NAMES[mode]);
  if (s.conn !== "online") return notOnline(s, name);
  if (v.pending) return { bg: C.grey, fg: C.text, lines: [name, "…"] };
  if (v.error) return { bg: C.redDark, fg: C.text, lines: [name, clip(v.error)], border: C.red };
  if (v.done) return { bg: C.green, fg: "#fff", lines: [clip(v.done)] };
  const p = s.predictions;
  if (!p) return { bg: C.off, fg: C.dim, lines: [name, "—"] };
  if (!p.available) return { bg: C.off, fg: C.dim, lines: [name, "NO POINTS"] };
  const c = p.current;
  if (!going(c)) return { bg: C.off, fg: C.dim, lines: [name, "NONE"] };
  const amount = mode === "refund" ? c.pot : c.totals[mode];
  return {
    bg: C.off,
    fg: C.text,
    lines: [name, `${pts(amount)} PTS`, v.hold !== undefined ? "HOLD…" : "HOLD"],
    border: mode === "yes" ? C.green : mode === "no" ? C.red : C.amber,
    bar: v.hold,
    barColor: mode === "yes" ? C.green : mode === "no" ? C.red : C.amber,
  };
}
