// SPDX-License-Identifier: AGPL-3.0-or-later
// The desk's link to one engine: the native API's WebSocket (`/ws`), its calls and events, and
// the state they keep. The desk is an API client like any other, so it talks to a local engine
// or one across the LAN the same way. Everything goes over the socket (no CORS needed); the
// preview is an <img> on `/preview`.

export interface Connection {
  /** The engine's base URL, e.g. `http://192.168.7.112:4466`. */
  url: string;
  token: string;
}

export interface Named { id: string; name: string }
export interface CatalogUnit extends Named { role: "source" | "output" | "recording" | "encoder" | "core" }
export interface Unit {
  state: string;
  reason?: string;
  fps?: number;
  kbps?: number;
  backlog_ms?: number;
  restarts?: number;
  down_for_ms?: number;
  retry_in_ms?: number;
}
export interface Stats { cpu_percent?: number; vram_used_mib?: number; vram_total_mib?: number; vram_own_mib?: number }
export interface Strip { source: string; volume: number; mute: boolean; offset_ms: number; peak_db: number | null }
export interface Problem { severity: "fatal" | "warning"; area: string; subject: string; message: string }
export interface Live { live: boolean; since_unix?: number | null; recording_since_unix?: number | null; [k: string]: unknown }

export interface State {
  catalog: { scenes: Named[]; units: CatalogUnit[] };
  program: { scenes: string[]; scene: string } | null;
  live: Live | null;
  audio: { strips: Strip[] } | null;
  status: { units: Record<string, Unit>; stats?: Stats } | null;
  meters: Record<string, number | null>;
  preflight: { problems: Problem[]; refuse: boolean } | null;
  /** The active profile's id: the one whose desk layout the engine keeps. */
  profile: string | null;
  /** The profile whose stored layout last changed, from a `profile.layout` event. */
  layoutChanged: string | null;
  /** The active stream type's desk layout (§2.16): shown instead of the profile's while set. */
  streamTypeLayout: string | null;
}

/** What the connection is doing, for the status dot and the connect screen. */
export type Phase = "connecting" | "open" | "reconnecting" | "unauthorized";

/** What changed, so panels only redraw what they show. */
export type Change = "phase" | "all" | "program" | "live" | "preflight" | "audio" | "meters" | "status" | "profile" | "layout" | "edited" | "themes";

/** The bits of a WebSocket the client uses, so tests can hand it a fake. */
export interface SocketLike {
  readonly readyState: number;
  send(data: string): void;
  close(): void;
  onopen: (() => void) | null;
  onmessage: ((m: { data: string }) => void) | null;
  onclose: (() => void) | null;
}

const OPEN = 1;
const CALL_TIMEOUT_MS = 30_000;
const RETRY_MIN_MS = 1000;
const RETRY_MAX_MS = 8000;

export const emptyState = (): State => ({
  catalog: { scenes: [], units: [] },
  program: null, live: null, audio: null, status: null, meters: {}, preflight: null, profile: null, layoutChanged: null,
  streamTypeLayout: null,
});

/** Turns what the user typed or pasted into a connection: a bare `host:port`, a URL, or the
 * link `castwright-engine control-url` prints (`http://host:port/#token=…`). */
export function parseConnection(text: string, token = ""): Connection | null {
  let raw = text.trim();
  if (!raw) return null;
  if (!/^[a-z]+:\/\//i.test(raw)) raw = "http://" + raw;
  let u: URL;
  try { u = new URL(raw); } catch { return null; }
  if (u.protocol !== "http:" && u.protocol !== "https:") return null;
  const fromLink = new URLSearchParams(u.hash.slice(1)).get("token");
  return { url: `${u.protocol}//${u.host}`, token: (token.trim() || fromLink || "").trim() };
}

export class Engine {
  state: State = emptyState();
  phase: Phase = "connecting";
  private ws: SocketLike | null = null;
  private nextId = 1;
  private pending = new Map<number, { resolve: (v: unknown) => void; reject: (e: Error) => void; timer: ReturnType<typeof setTimeout> }>();
  private listeners = new Set<(c: Change) => void>();
  private retry = RETRY_MIN_MS;
  private retryTimer: ReturnType<typeof setTimeout> | null = null;
  private stopped = true;

  /** The layout key the desk should show: the active stream type's, if it names one. */
  layoutKey(): string | null {
    return this.state.streamTypeLayout;
  }

  constructor(
    readonly conn: Connection,
    private openSocket: (url: string) => SocketLike = (url) => new WebSocket(url) as unknown as SocketLike,
    /** Whether the engine answers at all, to tell a wrong token from an engine that's down. */
    private reachable: (url: string) => Promise<boolean> = (url) =>
      fetch(`${url}/health`, { mode: "no-cors", cache: "no-store" }).then(() => true, () => false),
  ) {}

  /** `/ws` on the engine, with the token as a query (browsers can't set WebSocket headers). */
  static wsUrl(c: Connection): string {
    const u = new URL(c.url);
    u.protocol = u.protocol === "https:" ? "wss:" : "ws:";
    u.pathname = "/ws";
    u.search = `?token=${encodeURIComponent(c.token)}`;
    u.hash = "";
    return u.toString();
  }

  /** An engine URL for things loaded by the browser itself (`<img>`), token included. */
  href(path: string, params: Record<string, string | number> = {}): string {
    const u = new URL(path, this.conn.url);
    u.searchParams.set("token", this.conn.token);
    for (const [k, v] of Object.entries(params)) u.searchParams.set(k, String(v));
    return u.toString();
  }

  on(fn: (c: Change) => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  start(): void {
    if (!this.stopped) return;
    this.stopped = false;
    this.connect();
  }

  stop(): void {
    this.stopped = true;
    if (this.retryTimer) clearTimeout(this.retryTimer);
    this.retryTimer = null;
    const ws = this.ws;
    this.ws = null;
    ws?.close();
    this.failPending("disconnected");
  }

  call<T = unknown>(method: string, params: Record<string, unknown> = {}): Promise<T> {
    return new Promise<T>((resolve, reject) => {
      const ws = this.ws;
      if (!ws || ws.readyState !== OPEN) return reject(new Error("not connected"));
      const id = this.nextId++;
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error("no answer from the engine"));
      }, CALL_TIMEOUT_MS);
      this.pending.set(id, { resolve: resolve as (v: unknown) => void, reject, timer });
      ws.send(JSON.stringify({ id, method, params }));
    });
  }

  private emit(c: Change): void {
    for (const fn of this.listeners) fn(c);
  }

  private setPhase(p: Phase): void {
    if (this.phase === p) return;
    this.phase = p;
    this.emit("phase");
  }

  private failPending(why: string): void {
    for (const [, p] of this.pending) {
      clearTimeout(p.timer);
      p.reject(new Error(why));
    }
    this.pending.clear();
  }

  private connect(): void {
    let opened = false;
    const ws = this.openSocket(Engine.wsUrl(this.conn));
    this.ws = ws;
    ws.onopen = () => {
      opened = true;
      this.retry = RETRY_MIN_MS;
      this.setPhase("open");
    };
    ws.onmessage = (m) => {
      try {
        this.onMessage(JSON.parse(m.data));
      } catch {
        // Not JSON: ignore it rather than drop the connection.
      }
    };
    ws.onclose = async () => {
      if (this.ws !== ws) return; // replaced or stopped
      this.ws = null;
      this.failPending("connection lost");
      if (this.stopped) return;
      // Never got in, but the engine answers: it's the token. Don't hammer it; ask.
      if (!opened && (await this.reachable(this.conn.url))) {
        if (!this.stopped) this.setPhase("unauthorized");
        return;
      }
      this.setPhase("reconnecting");
      this.retryTimer = setTimeout(() => {
        this.retryTimer = null;
        if (!this.stopped) this.connect();
      }, this.retry);
      this.retry = Math.min(this.retry * 2, RETRY_MAX_MS);
    };
  }

  /** Applies a reply or an event. Public for tests. */
  onMessage(m: { id?: number | null; result?: unknown; error?: { message: string }; event?: string; data?: any }): void {
    if (m.id !== undefined && m.id !== null) {
      const p = this.pending.get(m.id);
      if (!p) return;
      this.pending.delete(m.id);
      clearTimeout(p.timer);
      if (m.error) p.reject(new Error(m.error.message));
      else p.resolve(m.result);
      return;
    }
    const s = this.state, d = m.data;
    switch (m.event) {
      case "hello":
        s.catalog = d.catalog ?? s.catalog;
        s.program = d.program ?? null;
        s.live = d.live ?? null;
        s.audio = d.audio ?? null;
        s.status = d.status ?? null;
        s.profile = d.profiles?.active ?? null;
        s.streamTypeLayout = d.stream_type?.layout ?? null;
        this.emit("all");
        break;
      case "program.scene":
        if (s.program) s.program.scene = d.scene;
        this.emit("program");
        break;
      case "live":
        s.live = d;
        this.emit("live");
        break;
      case "preflight":
        s.preflight = d;
        this.emit("preflight");
        break;
      case "audio.strip": {
        const strip = s.audio?.strips.find((x) => x.source === d.source);
        if (strip) Object.assign(strip, d);
        this.emit("audio");
        break;
      }
      case "audio.meters":
        s.meters = d;
        this.emit("meters");
        break;
      case "status":
        s.status = d;
        this.emit("status");
        break;
      case "profile.switched":
        s.profile = d.active ?? null;
        this.emit("profile");
        // The new profile has its own scenes; the event only names the one on air.
        this.call<State["program"]>("program.get").then((p) => {
          s.program = p;
          this.emit("program");
        }, () => {});
        break;
      case "stream-type": {
        // A new stream type can bring its own layout; the desk reloads it like a profile switch.
        const layout = d.layout ?? null;
        if (layout === s.streamTypeLayout) break;
        s.streamTypeLayout = layout;
        this.emit("profile");
        break;
      }
      case "themes.changed":
        this.emit("themes");
        break;
      case "profile.layout":
        s.layoutChanged = d.profile ?? null;
        this.emit("layout");
        break;
      case "scene.edited":
        // Someone (this desk or another client) changed the config: the editor reads it again,
        // and the scene list and names may have changed (a scene added, renamed or removed).
        this.emit("edited");
        void this.refreshScenes();
        break;
    }
  }

  /** Reads the program's scenes and the names again, after an edit. An engine without
   * `catalog.get` still gets its scene list refreshed. */
  private async refreshScenes(): Promise<void> {
    const s = this.state;
    const [program, catalog] = await Promise.allSettled([
      this.call<State["program"]>("program.get"),
      this.call<State["catalog"]>("catalog.get"),
    ]);
    let changed = false;
    if (program.status === "fulfilled" && program.value) { s.program = program.value; changed = true; }
    if (catalog.status === "fulfilled" && catalog.value) { s.catalog = catalog.value; changed = true; }
    if (changed) this.emit("program");
  }

  // ---- names ----

  unitName(id: string): string {
    return this.state.catalog.units.find((u) => u.id === id)?.name ?? id;
  }

  sceneName(id: string): string {
    return this.state.catalog.scenes.find((s) => s.id === id)?.name ?? id;
  }
}
