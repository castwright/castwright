// SPDX-License-Identifier: AGPL-3.0-or-later
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { EngineClient, normalizeHost, type Socket } from "../src/engine/client.js";
import { helloData } from "./helpers.js";

type Handler = (...a: any[]) => void;

class FakeSocket implements Socket {
  handlers: Record<string, Handler[]> = {};
  sent: string[] = [];
  terminated = false;
  constructor(
    readonly url: string,
    readonly headers: Record<string, string>,
  ) {}
  on(event: string, cb: Handler): void {
    (this.handlers[event] ??= []).push(cb);
  }
  emit(event: string, ...a: unknown[]) {
    for (const h of this.handlers[event] ?? []) h(...a);
  }
  send(data: string) {
    this.sent.push(data);
  }
  terminate() {
    this.terminated = true;
  }
  pings = 0;
  ping() {
    this.pings++;
  }
  say(event: string, data: unknown) {
    this.emit("message", JSON.stringify({ event, data }));
  }
}

const TOKEN = "s3cret-token-value";

function setup() {
  const sockets: FakeSocket[] = [];
  const logs: string[] = [];
  const client = new EngineClient({
    socket: (url, headers) => {
      const s = new FakeSocket(url, headers);
      sockets.push(s);
      return s;
    },
    log: { info: (m) => logs.push(m), warn: (m) => logs.push(m) },
    staleMs: 3000,
    maxBackoffMs: 4000,
  });
  return { client, sockets, logs, last: () => sockets[sockets.length - 1] };
}

describe("EngineClient", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  it("is unconfigured until it has a host and token", () => {
    const { client, sockets } = setup();
    client.configure({ host: "g11.local", port: 4466 });
    expect(client.state.conn).toBe("unconfigured");
    expect(sockets).toHaveLength(0);
  });

  it("sends the token in a header, never the URL", () => {
    const { client, last } = setup();
    client.configure({ host: "http://g11.local:9999/", port: 4466, token: TOKEN });
    expect(last().url).toBe("ws://g11.local:4466/ws");
    expect(last().url).not.toContain(TOKEN);
    expect(last().headers.Authorization).toBe(`Bearer ${TOKEN}`);
  });

  it("goes online on hello and follows events", () => {
    const { client, last } = setup();
    client.configure({ host: "g11", port: 4466, token: TOKEN });
    expect(client.state.conn).toBe("connecting");
    last().say("hello", helloData());
    expect(client.state.conn).toBe("online");
    expect(client.state.live).toBe(true);
    last().say("program.scene", { scene: "brb" });
    expect(client.state.program).toBe("brb");
  });

  it("goes offline and forgets live when the engine falls silent (pulled cable)", () => {
    const { client, last } = setup();
    client.configure({ host: "g11", port: 4466, token: TOKEN });
    const sock = last();
    sock.say("hello", helloData());
    for (let i = 0; i < 5; i++) {
      vi.advanceTimersByTime(1000);
      sock.say("status", { units: {} });
    }
    expect(client.state.conn).toBe("online");
    // The socket stays "open"; nothing more arrives.
    vi.advanceTimersByTime(3600);
    expect(client.state.conn).toBe("offline");
    expect(client.state.live).toBe(false);
    expect(client.state.recording).toBe(false);
    expect(client.state.program).toBeUndefined();
    expect(sock.terminated).toBe(true);
    // A late message from the dead socket changes nothing.
    sock.say("hello", helloData());
    expect(client.state.conn).not.toBe("online");
  });

  it("reconnects with backoff and comes back online", () => {
    const { client, sockets, last } = setup();
    client.configure({ host: "g11", port: 4466, token: TOKEN });
    last().emit("error", new Error("connect ECONNREFUSED"));
    expect(client.state.conn).toBe("offline");
    expect(client.state.reason).toContain("ECONNREFUSED");
    vi.advanceTimersByTime(1000);
    expect(sockets).toHaveLength(2);
    expect(client.state.conn).toBe("connecting");
    last().emit("close");
    vi.advanceTimersByTime(1999);
    expect(sockets).toHaveLength(2);
    vi.advanceTimersByTime(1);
    expect(sockets).toHaveLength(3);
    last().say("hello", helloData());
    expect(client.state.conn).toBe("online");
  });

  it("says when the token is refused, and keeps the token out of logs", () => {
    const { client, last, logs } = setup();
    client.configure({ host: "g11", port: 4466, token: TOKEN });
    last().emit("unexpected-response", {}, { statusCode: 401 });
    expect(client.state.conn).toBe("unauthorized");
    last().emit("error", new Error("Unexpected server response: 401"));
    expect(client.state.conn).toBe("unauthorized");
    expect(logs.join("\n")).not.toContain(TOKEN);
    expect(logs.join("\n")).toContain("refused the API token");
  });

  it("answers calls and rejects them when offline", async () => {
    const { client, last } = setup();
    await expect(client.call("program.get")).rejects.toThrow("engine offline");
    client.configure({ host: "g11", port: 4466, token: TOKEN });
    last().say("hello", helloData());
    const p = client.call("program.switch", { scene: "brb" });
    const sent = JSON.parse(last().sent[0]);
    expect(sent).toMatchObject({ method: "program.switch", params: { scene: "brb" } });
    last().emit("message", JSON.stringify({ id: sent.id, result: { scene: "brb" } }));
    await expect(p).resolves.toEqual({ scene: "brb" });

    const q = client.call("live.set", { live: true });
    const sent2 = JSON.parse(last().sent[1]);
    last().emit("message", JSON.stringify({ id: sent2.id, error: { code: 409, message: "Not going live: x" } }));
    await expect(q).rejects.toMatchObject({ code: 409 });
  });

  it("fails calls in flight when the connection drops", async () => {
    const { client, last } = setup();
    client.configure({ host: "g11", port: 4466, token: TOKEN });
    last().say("hello", helloData());
    const p = client.call("live.set", { live: false });
    last().emit("close");
    await expect(p).rejects.toThrow("engine offline");
  });

  it("reconnects when settings change and not when they don't", () => {
    const { client, sockets } = setup();
    client.configure({ host: "g11", port: 4466, token: TOKEN });
    client.configure({ host: "g11", port: 4466, token: TOKEN });
    expect(sockets).toHaveLength(1);
    client.configure({ host: "g11", port: 4466, token: "other" });
    expect(sockets).toHaveLength(2);
    expect(sockets[0].terminated).toBe(true);
    client.configure({ host: "", port: 4466, token: "" });
    expect(client.state.conn).toBe("unconfigured");
  });

  it("normalizes hosts", () => {
    expect(normalizeHost(" ws://10.0.0.5:4466/ws ")).toBe("10.0.0.5");
    expect(normalizeHost("g11.local")).toBe("g11.local");
  });

  it("pings a quiet connection and stays online while the engine pongs", () => {
    // An `actions:invoke`-only token gets a hello and then no `status`.
    const { client, last } = setup();
    client.configure({ host: "g11", port: 4466, token: TOKEN });
    last().say("hello", { version: "1.2.3" });
    expect(client.state.conn).toBe("online");
    for (let i = 0; i < 20; i++) {
      vi.advanceTimersByTime(500);
      if (last().pings > 0) last().emit("pong");
    }
    expect(last().pings).toBeGreaterThan(0);
    expect(client.state.conn).toBe("online");
    // No pong: it goes offline like any silent connection.
    const pings = last().pings;
    vi.advanceTimersByTime(3500);
    expect(last().pings).toBeGreaterThan(pings);
    expect(client.state.conn).toBe("offline");
  });
});
