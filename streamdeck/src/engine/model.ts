// SPDX-License-Identifier: AGPL-3.0-or-later
// What the plugin knows about the engine, built only from what the engine said over this
// connection. Losing the connection wipes it: a key never shows a live state it can't vouch for.

export type Conn =
  /** No host or token set yet. */
  | "unconfigured"
  | "connecting"
  | "online"
  /** Unreachable, or silent for too long (a pulled cable doesn't close a socket). */
  | "offline"
  /** The engine answered and refused the token. */
  | "unauthorized";

export type Severity = "fatal" | "warning";

export interface Problem {
  severity: Severity;
  area: string;
  subject: string;
  message: string;
}

export interface Preflight {
  problems: Problem[];
  /** Whether going live refuses while a fatal problem stands. */
  refuse: boolean;
  /** Whether going live may go ahead. */
  clear: boolean;
}

export interface Strip {
  source: string;
  /** Linear gain, 0–2. */
  volume: number;
  mute: boolean;
}

export interface Unit {
  state: string;
  reason?: string;
  down_for_ms?: number;
  kbps?: number;
}

export interface Named {
  id: string;
  name: string;
}

export interface CatalogUnit extends Named {
  role: string;
}

export interface EngineState {
  conn: Conn;
  /** Why the engine is offline or refused us, for people. Never carries the token. */
  reason?: string;
  version?: string;
  scenes: Named[];
  units: CatalogUnit[];
  /** The scene on program; unknown until the engine says. */
  program?: string;
  /** The engine has outputs, so it can go live. */
  canGoLive: boolean;
  live: boolean;
  /** Unix seconds, engine clock. */
  liveSince?: number;
  recording: boolean;
  recordingSince?: number;
  strips: Record<string, Strip>;
  status: Record<string, Unit>;
  preflight?: Preflight;
  /** Rig profiles: the active one's id and every profile. Empty when the config has none. */
  profiles: Profiles;
  /** The open stream session's events (the hit list), oldest first; hidden ones left out. */
  events: HitEvent[];
  /** The open session's id; `undefined` off air, when there's none. */
  session?: number;
  /** The engine's alert queue; `undefined` when the engine has no alert box. */
  alerts?: AlertQueue;
  /** Data channel values the plugin watches (`data.watch`), by key. `null` is a real value
   * (a count with nothing to count, like viewers off air). */
  data: Record<string, unknown>;
  /** Running plugins' actions (`plugins.actions`); `undefined` until the plugin asks. */
  plugins?: PluginInfo[];
  /** The bench's "Will it live?" prediction (`predictions.get`, the `prediction` event);
   * `undefined` until a prediction key asks. */
  predictions?: Predictions;
}

export type Side = "yes" | "no";
export type PredictionState = "open" | "closed" | "resolved" | "cancelled";

/** One prediction, as much of it as a key shows. */
export interface Prediction {
  id: number;
  question: string;
  state: PredictionState;
  outcome?: Side;
  totals: Record<Side, number>;
  bettors: Record<Side, number>;
  pot: number;
}

export interface Predictions {
  /** Points are on, so a prediction can open. */
  available: boolean;
  /** The one going (open or locked), else the last settled one; `undefined` when there's
   * been none. */
  current?: Prediction;
}

/** Open or locked: something to lock, resolve or refund. */
export function going(p: Prediction | undefined): p is Prediction {
  return p?.state === "open" || p?.state === "closed";
}

/** One action a running plugin offers. */
export interface PluginAction {
  id: string;
  name: string;
  description?: string;
  /** Its params' JSON Schema; absent when it takes none. */
  params?: Record<string, unknown>;
}

/** A running plugin and its actions, from `plugins.actions`. */
export interface PluginInfo {
  id: string;
  name: string;
  actions: PluginAction[];
}

/** One stream event, as much of it as a key shows. */
export interface HitEvent {
  id: number;
  kind: string;
  platform: string;
  /** The name to show. */
  user: string;
  amount?: Json;
  /** Ticked off the hit list. */
  ack: boolean;
  /** A gifted sub's or membership's gift, when the gift is known: it folds under the gift. */
  giftOf?: number;
  test: boolean;
}

export interface AlertQueue {
  paused: boolean;
  queued: number;
  /** The alert on screen. */
  current?: { id: number; kind: string; user: string; text: string };
}

export interface Profiles {
  active?: string;
  list: Named[];
}

/** A state with nothing known: what every key draws while the engine isn't online. */
export function disconnected(conn: Exclude<Conn, "online">, reason?: string): EngineState {
  return {
    conn,
    reason,
    scenes: [],
    units: [],
    canGoLive: false,
    live: false,
    recording: false,
    strips: {},
    status: {},
    profiles: { list: [] },
    events: [],
    data: {},
  };
}

export interface EngineEvent {
  event: string;
  data: unknown;
}

type Json = Record<string, unknown>;

const obj = (v: unknown): Json => (v && typeof v === "object" && !Array.isArray(v) ? (v as Json) : {});
const num = (v: unknown): number | undefined => (typeof v === "number" && Number.isFinite(v) ? v : undefined);
const str = (v: unknown): string | undefined => (typeof v === "string" ? v : undefined);

function liveFields(v: unknown): Pick<EngineState, "canGoLive" | "live" | "liveSince" | "recording" | "recordingSince"> {
  if (v === null || v === undefined) {
    return { canGoLive: false, live: false, recording: false };
  }
  const l = obj(v);
  return {
    canGoLive: true,
    live: l.live === true,
    liveSince: l.live === true ? num(l.since_unix) : undefined,
    recording: l.recording === true,
    recordingSince: l.recording === true ? num(l.recording_since_unix) : undefined,
  };
}

function strip(v: unknown): Strip | undefined {
  const s = obj(v);
  const source = str(s.source);
  if (!source) return undefined;
  return { source, volume: num(s.volume) ?? 1, mute: s.mute === true };
}

function strips(v: unknown): Record<string, Strip> {
  const out: Record<string, Strip> = {};
  const list = obj(v).strips;
  if (Array.isArray(list)) {
    for (const s of list.map(strip)) if (s) out[s.source] = s;
  }
  return out;
}

function units(v: unknown): Record<string, Unit> {
  const out: Record<string, Unit> = {};
  for (const [id, u] of Object.entries(obj(obj(v).units))) {
    const o = obj(u);
    out[id] = {
      state: str(o.state) ?? "unknown",
      reason: str(o.reason),
      down_for_ms: num(o.down_for_ms),
      kbps: num(o.kbps),
    };
  }
  return out;
}

export function preflight(v: unknown): Preflight {
  const p = obj(v);
  const problems: Problem[] = Array.isArray(p.problems)
    ? p.problems.map((x) => {
        const o = obj(x);
        return {
          severity: o.severity === "fatal" ? "fatal" : "warning",
          area: str(o.area) ?? "",
          subject: str(o.subject) ?? "",
          message: str(o.message) ?? "",
        } satisfies Problem;
      })
    : [];
  const refuse = p.refuse === true;
  const clear = typeof p.clear === "boolean" ? p.clear : !refuse || !problems.some((x) => x.severity === "fatal");
  return { problems, refuse, clear };
}

function named(v: unknown): Named[] {
  return Array.isArray(v)
    ? v.flatMap((x) => {
        const o = obj(x);
        const id = str(o.id);
        return id ? [{ id, name: str(o.name) ?? id }] : [];
      })
    : [];
}

/** The name the engine would show (`User::shown`). */
function shown(u: unknown): string {
  const o = obj(u);
  if (o.anonymous === true) return "Anonymous";
  return str(o.display) || str(o.login) || "Anonymous";
}

function hitEvent(v: unknown): HitEvent | undefined {
  const o = obj(v);
  const id = num(o.id);
  const kind = str(o.kind);
  if (id === undefined || !kind || o.hidden === true) return undefined;
  return {
    id,
    kind,
    platform: str(o.platform) ?? "external",
    user: shown(o.user),
    amount: o.amount && typeof o.amount === "object" ? obj(o.amount) : undefined,
    ack: o.ack === true,
    giftOf: num(o.gift_of),
    test: o.test === true,
  };
}

/** `stream-events.get`'s reply, or `hello`'s `stream_events`: the whole list, replaced. */
function eventList(v: unknown): Pick<EngineState, "events" | "session"> {
  const d = obj(v);
  const list = Array.isArray(d.events) ? d.events.flatMap((e) => hitEvent(e) ?? []) : [];
  return { events: list.sort((a, b) => a.id - b.id), session: num(d.session) };
}

function alertQueue(v: unknown): AlertQueue | undefined {
  if (!v || typeof v !== "object") return undefined;
  const d = obj(v);
  const c = d.current ? obj(d.current) : undefined;
  return {
    paused: d.paused === true,
    queued: num(d.queued) ?? 0,
    current: c
      ? { id: num(c.id) ?? 0, kind: str(c.kind) ?? "", user: str(c.user) ?? "", text: str(c.text) ?? "" }
      : undefined,
  };
}

function ids(v: unknown): Set<number> {
  return new Set(Array.isArray(v) ? v.filter((x): x is number => typeof x === "number") : []);
}

/** The data channel values in a `data.get`/`data.watch` reply. */
function dataValues(v: unknown): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const [k, e] of Object.entries(obj(obj(v).values))) out[k] = obj(e).value ?? null;
  return out;
}

function profiles(v: unknown): Profiles {
  const p = obj(v);
  return { active: str(p.active), list: named(p.profiles) };
}

const STATES: PredictionState[] = ["open", "closed", "resolved", "cancelled"];

function sides(v: unknown): Record<Side, number> {
  const o = obj(v);
  return { yes: num(o.yes) ?? 0, no: num(o.no) ?? 0 };
}

/** A `<p>` from crates/castwright-api's predictions; `undefined` for null or malformed. */
function prediction(v: unknown): Prediction | undefined {
  const o = obj(v);
  const id = num(o.id);
  const state = STATES.find((x) => x === o.state);
  if (id === undefined || !state) return undefined;
  const outcome = o.outcome === "yes" || o.outcome === "no" ? o.outcome : undefined;
  return {
    id,
    question: str(o.question) ?? "",
    state,
    outcome,
    totals: sides(o.totals),
    bettors: sides(o.bettors),
    pot: num(o.pot) ?? 0,
  };
}

/** `predictions.get`'s reply: the one going, else the newest settled one. */
function predictionsReply(v: unknown): Predictions {
  const d = obj(v);
  const recent = Array.isArray(d.recent) ? d.recent : [];
  return { available: d.available !== false, current: prediction(d.prediction) ?? prediction(recent[0]) };
}

/** Fold one engine event into the state. Only `hello` brings a connection online. */
export function reduce(s: EngineState, e: EngineEvent): EngineState {
  const d = obj(e.data);
  if (e.event === "hello") {
    const catalog = obj(d.catalog);
    const program = d.program ? obj(d.program) : undefined;
    let scenes = named(catalog.scenes);
    if (scenes.length === 0 && program && Array.isArray(program.scenes)) {
      scenes = program.scenes.filter((x): x is string => typeof x === "string").map((id) => ({ id, name: id }));
    }
    return {
      conn: "online",
      version: str(d.version),
      scenes,
      units: named(catalog.units).map((u, i) => ({
        ...u,
        role: str(obj((catalog.units as unknown[])[i]).role) ?? "",
      })),
      program: program ? str(program.scene) : undefined,
      ...liveFields(d.live),
      strips: d.audio ? strips(d.audio) : {},
      status: units(d.status),
      // A fresh connection hasn't seen a preflight; the go-live key asks for one.
      preflight: undefined,
      profiles: profiles(d.profiles),
      ...eventList(d.stream_events),
      alerts: alertQueue(obj(d.stream_events).alerts),
      // A fresh connection watches nothing yet; the data key asks (`data.watch`).
      data: {},
      // Nor has it asked what plugins run; the plugin action key does.
      plugins: undefined,
      // The prediction, when the engine sends it (newer engines, with `events:read`); `null`
      // there means predictions aren't set up. Without it, the prediction keys ask.
      predictions: !("predictions" in d) ? undefined : d.predictions === null ? { available: false } : predictionsReply(d.predictions),
    };
  }
  // Nothing an offline engine says is trusted; events only arrive online anyway.
  if (s.conn !== "online") return s;
  switch (e.event) {
    case "plugins.actions":
      return { ...s, plugins: pluginList(d.plugins) };
    case "program.scene":
      return { ...s, program: str(d.scene) ?? s.program };
    case "live":
    case "record":
      return { ...s, ...liveFields(e.data), canGoLive: true };
    case "audio.strip": {
      const st = strip(e.data);
      return st ? { ...s, strips: { ...s.strips, [st.source]: st } } : s;
    }
    case "preflight":
      return { ...s, preflight: preflight(e.data) };
    case "status":
      return { ...s, status: units(e.data) };
    case "profile.switched":
      return { ...s, profiles: profiles(e.data) };
    // Not engine events: replies a key asked for, folded in with `EngineClient.inject`.
    case "stream-events.list":
      return { ...s, ...eventList(e.data) };
    case "data.values":
      return { ...s, data: { ...s.data, ...dataValues(e.data) } };
    case "predictions.list":
      return { ...s, predictions: predictionsReply(e.data) };
    case "prediction": {
      const p = prediction(d.prediction);
      if (!p) return s;
      return { ...s, predictions: { available: s.predictions?.available ?? true, current: p } };
    }
    case "stream.event": {
      const ev = hitEvent(e.data);
      // Off air a test event isn't kept, so there'd be nothing to tick: leave it off.
      if (!ev || s.session === undefined || s.events.some((x) => x.id === ev.id)) return s;
      return { ...s, events: [...s.events, ev] };
    }
    case "stream.ack": {
      const id = num(d.id);
      if (id === undefined) return s;
      return { ...s, events: s.events.map((x) => (x.id === id ? { ...x, ack: d.ack !== false } : x)) };
    }
    case "stream.removed": {
      const hidden = ids(d.hidden);
      return hidden.size ? { ...s, events: s.events.filter((x) => !hidden.has(x.id)) } : s;
    }
    case "stream.linked": {
      const gift = num(d.gift);
      const rs = ids(d.recipients);
      if (gift === undefined || rs.size === 0) return s;
      return { ...s, events: s.events.map((x) => (rs.has(x.id) ? { ...x, giftOf: gift } : x)) };
    }
    case "stream.totals": {
      const session = num(d.session);
      return session === s.session ? s : { ...s, session };
    }
    case "stream.alerts":
      return { ...s, alerts: alertQueue(e.data) };
    case "data.changed": {
      const key = str(d.key);
      return key ? { ...s, data: { ...s.data, [key]: d.value ?? null } } : s;
    }
    default:
      return s;
  }
}

/** Units that aren't producing: offline or stalled. Stopped units (an output off air) don't count. */
export function troubled(s: EngineState): { id: string; name: string; state: string; reason?: string }[] {
  if (s.conn !== "online") return [];
  return Object.entries(s.status)
    .filter(([, u]) => u.state === "offline" || u.state === "stalled")
    .map(([id, u]) => ({
      id,
      name: s.units.find((x) => x.id === id)?.name ?? id,
      state: u.state,
      reason: u.reason,
    }));
}

/** The hit list as the desk shows it: a gift's recipients fold under the gift, so they aren't
 * rows of their own. Oldest first. */
export function hitList(s: EngineState): HitEvent[] {
  const present = new Set(s.events.map((e) => e.id));
  return s.events.filter((e) => e.giftOf === undefined || !present.has(e.giftOf));
}

/** The oldest event not ticked off yet, and how many are left. */
export function nextUp(s: EngineState): { next?: HitEvent; left: number } {
  const open = hitList(s).filter((e) => !e.ack);
  return { next: open[0], left: open.length };
}

export function sceneName(s: EngineState, id: string): string {
  return s.scenes.find((x) => x.id === id)?.name ?? id;
}

/** `plugins.actions`' `plugins`, dropping anything malformed. */
export function pluginList(v: unknown): PluginInfo[] {
  if (!Array.isArray(v)) return [];
  const out: PluginInfo[] = [];
  for (const p of v) {
    const o = obj(p);
    const id = str(o.id);
    if (!id) continue;
    const actions: PluginAction[] = [];
    for (const a of Array.isArray(o.actions) ? o.actions : []) {
      const ao = obj(a);
      const aid = str(ao.id);
      if (!aid) continue;
      const params = ao.params && typeof ao.params === "object" && !Array.isArray(ao.params) ? (ao.params as Json) : undefined;
      actions.push({ id: aid, name: str(ao.name) ?? aid, description: str(ao.description), params });
    }
    out.push({ id, name: str(o.name) ?? id, actions });
  }
  return out;
}
