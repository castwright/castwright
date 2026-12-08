// SPDX-License-Identifier: AGPL-3.0-or-later
// One connection to the engine's `/ws`, shared by every key. The token goes in the
// `Authorization` header, never in a URL, so it can't end up in a log line.
//
// A pulled network cable doesn't close a TCP socket, so the client doesn't wait for one: the
// engine sends `status` every second, and a connection silent for `staleMs` counts as offline.
// A token without `state:read` (an `actions:invoke`-only key) gets no `status`, so a quiet
// connection is pinged; the engine's pong counts as word from it.
// Going offline wipes the state (see `disconnected`), so no key keeps a stale "live".

import WebSocket from "ws";

import { type EngineEvent, type EngineState, disconnected, reduce } from "./model.js";

export interface EngineTarget {
  host: string;
  port: number;
  token: string;
}

/** The parts of a `ws` socket the client uses, so tests can hand it a fake. */
export interface Socket {
  on(event: "open", cb: () => void): void;
  on(event: "message", cb: (data: unknown) => void): void;
  on(event: "close", cb: () => void): void;
  on(event: "error", cb: (err: Error) => void): void;
  on(event: "unexpected-response", cb: (req: unknown, res: { statusCode?: number }) => void): void;
  on(event: "pong", cb: () => void): void;
  send(data: string): void;
  /** A WebSocket ping; the engine answers with a pong. Optional for fakes. */
  ping?(): void;
  terminate(): void;
}

export type SocketFactory = (url: string, headers: Record<string, string>) => Socket;

export interface Log {
  info(msg: string): void;
  warn(msg: string): void;
}

export interface ClientOptions {
  socket?: SocketFactory;
  fetch?: typeof fetch;
  log?: Log;
  /** Silence after which the engine counts as offline. */
  staleMs?: number;
  /** Longest wait between reconnects. */
  maxBackoffMs?: number;
  /** How long a call waits for its answer. */
  callTimeoutMs?: number;
}

export class CallError extends Error {
  constructor(
    message: string,
    readonly code: number,
  ) {
    super(message);
  }
}

const defaultSocket: SocketFactory = (url, headers) =>
  new WebSocket(url, { headers, handshakeTimeout: 4000 }) as unknown as Socket;

const quiet: Log = { info: () => {}, warn: () => {} };

/** `host` may be given with a scheme or port; keep just the host. */
export function normalizeHost(host: string): string {
  return host
    .trim()
    .replace(/^[a-z]+:\/\//i, "")
    .replace(/\/.*$/, "")
    .replace(/:\d+$/, "");
}

export function configured(t: Partial<EngineTarget> | undefined): t is EngineTarget {
  return !!t && !!t.host && normalizeHost(t.host) !== "" && !!t.token && Number.isInteger(t.port) && t.port! > 0;
}

export class EngineClient {
  private target?: EngineTarget;
  private sock?: Socket;
  private st: EngineState = disconnected("unconfigured");
  private listeners = new Set<(s: EngineState) => void>();
  private eventListeners = new Set<(e: EngineEvent) => void>();
  private nextId = 1;
  private calls = new Map<number, { resolve: (v: unknown) => void; reject: (e: Error) => void; timer: ReturnType<typeof setTimeout> }>();
  private lastHeard = 0;
  private lastPing = 0;
  private watchdog?: ReturnType<typeof setInterval>;
  private retry?: ReturnType<typeof setTimeout>;
  private backoff = 1000;
  /** Bumped on every (re)connect so a dead socket's late events are ignored. */
  private generation = 0;
  private readonly o: Required<ClientOptions>;

  constructor(opts: ClientOptions = {}) {
    this.o = {
      socket: opts.socket ?? defaultSocket,
      fetch: opts.fetch ?? fetch,
      log: opts.log ?? quiet,
      staleMs: opts.staleMs ?? 3500,
      maxBackoffMs: opts.maxBackoffMs ?? 5000,
      callTimeoutMs: opts.callTimeoutMs ?? 10000,
    };
  }

  get state(): EngineState {
    return this.st;
  }

  /** Called with every new state. Returns an unsubscribe. */
  onChange(cb: (s: EngineState) => void): () => void {
    this.listeners.add(cb);
    return () => this.listeners.delete(cb);
  }

  /** Called with every engine event after it's folded into the state. */
  onEvent(cb: (e: EngineEvent) => void): () => void {
    this.eventListeners.add(cb);
    return () => this.eventListeners.delete(cb);
  }

  /** Point the client at an engine (or at nothing). Reconnects only when something changed. */
  configure(t: Partial<EngineTarget> | undefined): void {
    const next = configured(t) ? { host: normalizeHost(t.host), port: t.port, token: t.token } : undefined;
    const same =
      next && this.target && next.host === this.target.host && next.port === this.target.port && next.token === this.target.token;
    if (same || (!next && !this.target && this.st.conn === "unconfigured")) return;
    this.target = next;
    this.drop(next ? disconnected("connecting") : disconnected("unconfigured"));
    if (next) this.connect();
  }

  /** Stop for good (plugin shutting down). */
  close(): void {
    this.target = undefined;
    this.drop(disconnected("unconfigured"));
  }

  private set(s: EngineState): void {
    if (s === this.st) return;
    this.st = s;
    for (const cb of this.listeners) cb(s);
  }

  /** Forget the socket and everything it said. */
  private drop(next: EngineState): void {
    this.generation++;
    clearInterval(this.watchdog);
    clearTimeout(this.retry);
    this.watchdog = undefined;
    this.retry = undefined;
    const sock = this.sock;
    this.sock = undefined;
    try {
      sock?.terminate();
    } catch {
      // already gone
    }
    for (const [, c] of this.calls) {
      clearTimeout(c.timer);
      c.reject(new CallError(next.conn === "unauthorized" ? "bad API token" : "engine offline", 503));
    }
    this.calls.clear();
    this.set(next);
  }

  private where(): string {
    return this.target ? `${this.target.host}:${this.target.port}` : "nowhere";
  }

  private connect(): void {
    const t = this.target;
    if (!t) return;
    const gen = ++this.generation;
    const host = t.host.includes(":") ? `[${t.host}]` : t.host;
    let sock: Socket;
    try {
      sock = this.o.socket(`ws://${host}:${t.port}/ws`, { Authorization: `Bearer ${t.token}` });
    } catch (e) {
      this.lost(gen, `can't connect: ${(e as Error).message}`);
      return;
    }
    this.sock = sock;
    this.lastHeard = Date.now();
    sock.on("open", () => {
      if (gen !== this.generation) return;
      this.lastHeard = Date.now();
    });
    sock.on("message", (data) => {
      if (gen !== this.generation) return;
      this.lastHeard = Date.now();
      this.message(String(data));
    });
    sock.on("unexpected-response", (_req, res) => {
      if (gen !== this.generation) return;
      if (res.statusCode === 401) {
        this.o.log.warn(`engine at ${this.where()} refused the API token`);
        this.drop(disconnected("unauthorized", "the engine refused the API token"));
        // Retry slowly: the token may be fixed on the engine's side.
        this.schedule(this.o.maxBackoffMs * 2);
      } else {
        this.lost(gen, `engine answered HTTP ${res.statusCode ?? "?"}`);
      }
    });
    sock.on("error", (err) => {
      if (gen !== this.generation) return;
      this.lost(gen, err.message);
    });
    sock.on("close", () => {
      if (gen !== this.generation) return;
      this.lost(gen, "connection closed");
    });
    sock.on("pong", () => {
      if (gen !== this.generation) return;
      this.lastHeard = Date.now();
    });
    this.watchdog = setInterval(() => {
      if (gen !== this.generation) return;
      const now = Date.now();
      const quiet = now - this.lastHeard;
      if (quiet > this.o.staleMs) {
        this.lost(gen, `no word from the engine for ${Math.round(this.o.staleMs / 1000)} s`);
        return;
      }
      // Quiet for a while: ask for a pong, at most every third of the stale window.
      if (quiet > this.o.staleMs / 3 && now - this.lastPing > this.o.staleMs / 3) {
        this.lastPing = now;
        try {
          sock.ping?.();
        } catch {
          // not open yet, or closing: the watchdog decides
        }
      }
    }, 250);
  }

  private lost(gen: number, reason: string): void {
    if (gen !== this.generation || !this.target) return;
    if (this.st.conn === "online") this.o.log.warn(`engine at ${this.where()} offline: ${reason}`);
    this.drop(disconnected("offline", reason));
    this.schedule(this.backoff);
    this.backoff = Math.min(this.backoff * 2, this.o.maxBackoffMs);
  }

  private schedule(ms: number): void {
    clearTimeout(this.retry);
    this.retry = setTimeout(() => {
      this.retry = undefined;
      if (!this.target) return;
      if (this.st.conn !== "unauthorized") this.set(disconnected("connecting", this.st.reason));
      this.connect();
    }, ms);
  }

  private message(text: string): void {
    let m: Record<string, unknown>;
    try {
      m = JSON.parse(text);
    } catch {
      return;
    }
    if (typeof m.event === "string") {
      const e: EngineEvent = { event: m.event, data: m.data };
      if (e.event === "hello") {
        if (this.st.conn !== "online") this.o.log.info(`engine at ${this.where()} online`);
        this.backoff = 1000;
      }
      this.set(reduce(this.st, e));
      for (const cb of this.eventListeners) cb(e);
      return;
    }
    const id = typeof m.id === "number" ? m.id : undefined;
    const c = id !== undefined ? this.calls.get(id) : undefined;
    if (!c || id === undefined) return;
    this.calls.delete(id);
    clearTimeout(c.timer);
    const err = m.error as { code?: number; message?: string } | undefined;
    if (err) c.reject(new CallError(err.message ?? "failed", err.code ?? 500));
    else c.resolve(m.result);
  }

  /** Fold in an event the engine answered rather than announced (a preflight a key asked for). */
  inject(e: EngineEvent): void {
    if (this.st.conn !== "online") return;
    this.set(reduce(this.st, e));
  }

  /** Call a WebSocket method. Rejects at once when the engine isn't online. */
  call<T = unknown>(method: string, params?: unknown): Promise<T> {
    const sock = this.sock;
    if (this.st.conn !== "online" || !sock) {
      return Promise.reject(new CallError("engine offline", 503));
    }
    const id = this.nextId++;
    return new Promise<T>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.calls.delete(id);
        reject(new CallError(`${method} timed out`, 504));
      }, this.o.callTimeoutMs);
      this.calls.set(id, { resolve: resolve as (v: unknown) => void, reject, timer });
      try {
        sock.send(JSON.stringify({ id, method, params: params ?? {} }));
      } catch (e) {
        clearTimeout(timer);
        this.calls.delete(id);
        reject(new CallError((e as Error).message, 503));
      }
    });
  }

  /** An HTTP POST, for the few operations the WebSocket API doesn't have (`/record`). */
  async post<T = unknown>(path: string, body: unknown): Promise<T> {
    const t = this.target;
    if (!t || this.st.conn !== "online") throw new CallError("engine offline", 503);
    const host = t.host.includes(":") ? `[${t.host}]` : t.host;
    const res = await this.o.fetch(`http://${host}:${t.port}${path}`, {
      method: "POST",
      headers: { "Content-Type": "application/json", Authorization: `Bearer ${t.token}` },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(this.o.callTimeoutMs),
    });
    const json = (await res.json().catch(() => ({}))) as Record<string, unknown>;
    if (!res.ok) throw new CallError(typeof json.error === "string" ? json.error : `HTTP ${res.status}`, res.status);
    return json as T;
  }
}
