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

function profiles(v: unknown): Profiles {
  const p = obj(v);
  return { active: str(p.active), list: named(p.profiles) };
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
    };
  }
  // Nothing an offline engine says is trusted; events only arrive online anyway.
  if (s.conn !== "online") return s;
  switch (e.event) {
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

export function sceneName(s: EngineState, id: string): string {
  return s.scenes.find((x) => x.id === id)?.name ?? id;
}
