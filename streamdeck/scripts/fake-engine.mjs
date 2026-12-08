// SPDX-License-Identifier: AGPL-3.0-or-later
// A stand-in for the engine's API, for the plugin's tests and for trying keys without a rig. It
// follows crates/castwright-api: the `hello` snapshot, the WS methods the keys use, their events,
// `status` every second, `POST /record`, and the bearer token. Loopback only.
//
//   node scripts/fake-engine.mjs            # 127.0.0.1:4466, token from CASTWRIGHT_API_TOKEN
//
// `pause()` stops it answering without closing anything, like a pulled network cable.

import { createServer } from "node:http";
import { WebSocketServer } from "ws";

export function startFakeEngine({ port = 0, token = "test-token", statusEveryMs = 1000, scenes } = {}) {
  const st = {
    scenes: scenes ?? [
      { id: "starting-soon", name: "Starting Soon" },
      { id: "overhead-camera", name: "Overhead Camera" },
      { id: "scope-camera", name: "Scope Camera" },
      { id: "brb", name: "BRB" },
    ],
    program: "starting-soon",
    liveSince: null,
    recordingSince: null,
    recordingByLive: false,
    strips: [
      { source: "mic", volume: 1, mute: false, offset_ms: 0, peak_db: null },
      { source: "music", volume: 0.5, mute: false, offset_ms: 0, peak_db: null },
    ],
    problems: [],
    refuse: true,
    units: { program: { state: "live", restarts: 0, fps: 30 }, mic: { state: "live", restarts: 0 } },
    // Stream events (#215): the open session's events, opened by going live.
    session: null,
    events: [],
    nextId: 1,
    // The alert box (#223): no timers here; an alert stays on until skipped.
    alerts: { paused: false, waiting: [], current: null },
    // The data channel: key → value. `viewers.*` is null off air, like the engine's.
    data: { "viewers.total": null, "viewers.twitch": null, "subs.twitch": 1234 },
  };
  let paused = false;
  const clients = new Set();
  /** Each connection's `data.watch` list. */
  const watches = new Map();

  const live = () => ({
    live: st.liveSince !== null,
    since_unix: st.liveSince,
    recording: st.recordingSince !== null,
    recording_since_unix: st.recordingSince,
  });
  const preflight = () => {
    const fatal = st.problems.some((p) => p.severity === "fatal");
    return { problems: st.problems, refuse: st.refuse, ok: st.problems.length === 0, clear: !st.refuse || !fatal };
  };
  const status = () => ({ units: st.units, stats: {} });
  const hello = () => ({
    version: "0.0.0-fake",
    catalog: { scenes: st.scenes, units: [{ id: "program", name: "Program", role: "core" }, { id: "mic", name: "Mic", role: "source" }] },
    program: { scene: st.program, scenes: st.scenes.map((s) => s.id) },
    live: live(),
    audio: { strips: st.strips },
    status: status(),
    stream_events: streamEvents({}),
  });
  const alertState = () => ({ paused: st.alerts.paused, queued: st.alerts.waiting.length, current: st.alerts.current });
  const streamEvents = ({ limit = 50, since, kinds }) => {
    const list = st.events.filter((e) => !e.hidden && (since === undefined || e.id > since) && (!kinds || kinds.includes(e.kind)));
    return { session: st.session, totals: st.session === null ? null : {}, events: list.slice(-Math.min(limit, 1000)), alerts: alertState() };
  };
  const matches = (pattern, key) => (pattern.endsWith(".*") ? key.startsWith(pattern.slice(0, -1)) : pattern === key);
  const dataValues = (keys) => ({
    values: Object.fromEntries(
      Object.entries(st.data)
        .filter(([k]) => keys.length === 0 || keys.some((p) => matches(p, k)))
        .map(([k, value]) => [k, { value, at_ms: Date.now(), by: "fake", on_air: !k.startsWith("viewers.") }]),
    ),
  });
  function setData(key, value) {
    st.data[key] = value;
    if (paused) return;
    const text = JSON.stringify({ event: "data.changed", data: { key, value, at_ms: Date.now(), by: "fake", on_air: !key.startsWith("viewers.") } });
    for (const c of clients) if ((watches.get(c) ?? []).some((p) => matches(p, key))) c.send(text);
  }
  function alertsChanged() {
    emit("stream.alerts", alertState());
  }
  function streamEvent(p) {
    const e = {
      id: st.nextId++,
      at: new Date().toISOString(),
      platform: p.platform ?? "external",
      kind: p.kind,
      user: { display: p.user ?? "Test viewer" },
      ...(p.amount ? { amount: p.amount } : {}),
      ...(p.message ? { message: p.message } : {}),
      ...(p.gift_of ? { gifted: true, gift_of: p.gift_of } : {}),
      ...(p.test === false ? {} : { test: true }),
    };
    if (st.session !== null) st.events.push(e);
    emit("stream.event", e);
    if (st.session !== null) emit("stream.totals", { session: st.session, totals: {} });
    const a = { seq: e.id, id: e.id, kind: e.kind, platform: e.platform, user: e.user.display, text: `${e.user.display}!`, volume: 1, duration_ms: 5000, replay: false };
    if (!st.alerts.paused && !st.alerts.current) st.alerts.current = { ...a, remaining_ms: 5000 };
    else st.alerts.waiting.push(a);
    alertsChanged();
    return { event: e };
  }
  const emit = (event, data) => {
    if (paused) return;
    const text = JSON.stringify({ event, data });
    for (const c of clients) c.send(text);
  };
  const now = () => Math.floor(Date.now() / 1000);
  class Err extends Error {
    constructor(code, message) {
      super(message);
      this.code = code;
    }
  }

  function setRecording(on) {
    st.recordingSince = on ? (st.recordingSince ?? now()) : null;
    st.recordingByLive = false;
    emit("record", live());
    return live();
  }

  function dispatch(method, p = {}) {
    switch (method) {
      case "status.get":
        return status();
      case "program.get":
        return { scene: st.program, scenes: st.scenes.map((s) => s.id) };
      case "program.switch": {
        if (!st.scenes.some((s) => s.id === p.scene)) throw new Err(404, `no scene \`${p.scene}\``);
        st.program = p.scene;
        emit("program.scene", { scene: st.program });
        return { scene: st.program };
      }
      case "live.get":
        return live();
      case "live.preflight":
        return preflight();
      case "live.set": {
        if (p.live && !p.force && st.liveSince === null) {
          const pf = preflight();
          emit("preflight", pf);
          if (!pf.clear) {
            throw new Err(409, `Not going live: ${st.problems.filter((x) => x.severity === "fatal").map((x) => x.message).join(" ")}`);
          }
        }
        const wasRecording = st.recordingSince !== null;
        if (p.live && st.liveSince === null) {
          st.liveSince = now();
          if (st.session === null) {
            st.session = st.liveSince;
            st.events = [];
          }
          if (!wasRecording) {
            st.recordingSince = now();
            st.recordingByLive = true;
          }
        } else if (!p.live) {
          st.liveSince = null;
          if (p.end_broadcast !== false) st.session = null;
          if (st.recordingByLive) st.recordingSince = null;
          st.recordingByLive = false;
        }
        const data = live();
        emit("live", data);
        if (data.recording !== wasRecording) emit("record", data);
        return data;
      }
      case "audio.get":
        return { strips: st.strips };
      case "audio.set": {
        const s = st.strips.find((x) => x.source === p.source);
        if (!s) throw new Err(404, `no strip \`${p.source}\``);
        if (typeof p.volume === "number") s.volume = Math.min(2, Math.max(0, p.volume));
        if (typeof p.mute === "boolean") s.mute = p.mute;
        emit("audio.strip", s);
        return s;
      }
      case "stream-events.get":
        return streamEvents(p);
      case "stream-events.test":
        return streamEvent({ ...p, test: true });
      case "stream-events.ack": {
        const e = st.session === null ? undefined : st.events.find((x) => x.id === p.id);
        if (!e) throw new Err(404, `no event ${p.id} in this stream`);
        e.ack = p.ack !== false;
        emit("stream.ack", { id: e.id, ack: e.ack });
        return { id: e.id, ack: e.ack };
      }
      case "stream-events.alerts": {
        const q = st.alerts;
        if (p.skip && q.current) q.current = null;
        if (typeof p.pause === "boolean") q.paused = p.pause;
        if (!q.current && !q.paused && q.waiting.length) q.current = { ...q.waiting.shift(), remaining_ms: 5000 };
        alertsChanged();
        return alertState();
      }
      case "data.get":
        return dataValues(p.keys ?? []);
      case "data.set":
        setData(p.key, p.value);
        return { key: p.key, value: p.value };
      default:
        throw new Err(404, `no method \`${method}\``);
    }
  }

  const authed = (req) => {
    const h = req.headers.authorization;
    if (h === `Bearer ${token}`) return true;
    const q = new URL(req.url, "http://x").searchParams.get("token");
    return q === token;
  };

  const server = createServer((req, res) => {
    if (paused && req.url !== "/_fake/resume") return; // hang, like a dead link
    const json = (code, body) => {
      res.writeHead(code, { "content-type": "application/json" });
      res.end(JSON.stringify(body));
    };
    if (req.url === "/health") return json(200, { status: "ok" });
    if (!authed(req)) return json(401, { error: "missing or wrong API token" });
    // Test controls, for driving keys by hand: /_fake/{live,fatal,clear,pause,resume,kick,unit-down,unit-up,event,viewers}.
    if (req.method === "POST" && req.url.startsWith("/_fake/")) {
      const what = req.url.slice(7);
      if (what === "live") dispatch("live.set", { live: st.liveSince === null, force: true });
      else if (what === "fatal") st.problems = [{ severity: "fatal", area: "destination", subject: "twitch", message: "Twitch can't be reached." }];
      else if (what === "clear") st.problems = [];
      else if (what === "unit-down") st.units.mic = { state: "offline", reason: "unplugged", retry_in_ms: 2000, restarts: 1 };
      else if (what === "unit-up") st.units.mic = { state: "live", restarts: 1 };
      else if (what === "event") streamEvent({ kind: "cheer", platform: "twitch", user: `Viewer ${st.nextId}`, amount: { bits: 100 } });
      else if (what === "viewers") setData("viewers.total", Math.floor(Math.random() * 500));
      else if (what === "kick") for (const c of clients) c.terminate();
      else if (what === "pause") {
        json(200, { paused: true });
        paused = true;
        return;
      } else if (what === "resume") paused = false;
      else return json(404, { error: "unknown control" });
      return json(200, { ok: what });
    }
    if (req.method === "POST" && req.url === "/record") {
      let body = "";
      req.on("data", (c) => (body += c));
      req.on("end", () => json(200, setRecording(JSON.parse(body || "{}").recording === true)));
      return;
    }
    json(404, { error: "not found" });
  });
  const wss = new WebSocketServer({ noServer: true });
  server.on("upgrade", (req, socket, head) => {
    if (paused) return;
    if (!authed(req)) {
      socket.end("HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n");
      return;
    }
    wss.handleUpgrade(req, socket, head, (ws) => {
      clients.add(ws);
      ws.on("close", () => {
        clients.delete(ws);
        watches.delete(ws);
      });
      ws.send(JSON.stringify({ event: "hello", data: hello() }));
      ws.on("message", (raw) => {
        if (paused) return;
        let call;
        try {
          call = JSON.parse(String(raw));
        } catch {
          return ws.send(JSON.stringify({ id: null, error: { code: 400, message: "bad JSON" } }));
        }
        if (call.method === "data.watch") watches.set(ws, call.params?.keys ?? []);
        try {
          const method = call.method === "data.watch" ? "data.get" : call.method;
          ws.send(JSON.stringify({ id: call.id, result: dispatch(method, call.params ?? {}) }));
        } catch (e) {
          ws.send(JSON.stringify({ id: call.id, error: { code: e.code ?? 500, message: e.message } }));
        }
      });
    });
  });
  const ticker = setInterval(() => emit("status", status()), statusEveryMs);

  return new Promise((resolve) => {
    server.listen(port, "127.0.0.1", () => {
      resolve({
        port: server.address().port,
        state: st,
        dispatch,
        emit,
        /** Set a data channel value, telling the connections that watch it. */
        setData,
        /** Stop answering without closing sockets, like a pulled network cable. */
        pause: () => (paused = true),
        resume: () => (paused = false),
        /** Drop every connection (the engine restarting). */
        kick: () => {
          for (const c of clients) c.terminate();
        },
        close: () =>
          new Promise((r) => {
            clearInterval(ticker);
            for (const c of clients) c.terminate();
            wss.close();
            server.closeAllConnections?.();
            server.close(() => r());
          }),
      });
    });
  });
}

if (import.meta.url === `file://${process.argv[1]}`) {
  const token = process.env.CASTWRIGHT_API_TOKEN;
  if (!token) {
    console.error("set CASTWRIGHT_API_TOKEN to a throwaway token");
    process.exit(2);
  }
  const port = Number(process.env.PORT) || 4466;
  // BENCH's scene ids, so the default profile's keys all have a scene.
  const names = ["Starting Soon", "Overhead Camera", "Scope Camera", "Logic Analyzer", "Board View", "Chip Programmer", "Browser", "Terminal", "Ending", "Overhead Background", "BRB"];
  const scenes = names.map((name) => ({ id: name.toLowerCase().replace(/ /g, "-"), name }));
  const e = await startFakeEngine({ port, token, scenes });
  console.log(`fake engine on 127.0.0.1:${e.port}; POST /_fake/{live,fatal,clear,pause,resume,kick,unit-down,unit-up,event,viewers} with the token`);
}
