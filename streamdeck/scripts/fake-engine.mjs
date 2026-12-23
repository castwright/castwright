// SPDX-License-Identifier: AGPL-3.0-or-later
// A stand-in for the engine's API, for the plugin's tests and for trying keys without a rig. It
// follows crates/castwright-api: the `hello` snapshot, the WS methods the keys use, their events,
// `status` every second, `POST /record`, and the bearer token. Loopback only.
//
//   node scripts/fake-engine.mjs            # 127.0.0.1:4466, token from CASTWRIGHT_API_TOKEN
//
// `pause()` stops it answering without closing anything, like a pulled network cable.
//
// Plugins (#236): one running plugin, `duplexchat`, with `chat.clear` and `chat.send`, behind
// `plugins.actions` and `plugins.invoke`. `tokens` adds scoped tokens ({secret: [scopes]}): a
// scoped connection gets the engine's scoped `hello`, only the events its scopes cover, and a
// 403 for methods outside them, like crates/castwright-api's.

import { createServer } from "node:http";
import { WebSocketServer } from "ws";

/** The scope each method the fake answers needs; anything else is `admin` here. */
const METHOD_SCOPES = {
  "status.get": "state:read",
  "program.get": "state:read",
  "live.get": "state:read",
  "audio.get": "state:read",
  "data.get": "data:read",
  "data.watch": "data:read",
  "plugins.invoke": "actions:invoke",
  "plugins.actions": "actions:invoke",
  "markers.add": "markers:write",
  "predictions.get": "events:read",
  "predictions.open": "predictions:write",
  "predictions.close": "predictions:write",
  "predictions.resolve": "predictions:write",
  "predictions.cancel": "predictions:write",
};
const STATE_EVENTS = new Set(["status", "program.scene", "live", "record", "audio.strip", "preflight", "marker"]);
const EVENTS_READ = new Set(["prediction"]);

export function startFakeEngine({ port = 0, token = "test-token", statusEveryMs = 1000, scenes, tokens = {} } = {}) {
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
    // Stream markers (#687): this stream's, and what the fake Twitch says about each.
    markers: [],
    twitchMarker: "created",
    // "Will it live?" (#686): the one going, the settled ones (newest first), and whether
    // points are on. Bets come from `bet()`, standing in for `!bet` in chat.
    prediction: null,
    recentPredictions: [],
    pointsOn: true,
    // The alert box (#223): no timers here; an alert stays on until skipped.
    alerts: { paused: false, waiting: [], current: null },
    // The data channel: key → value. `viewers.*` is null off air, like the engine's.
    data: { "viewers.total": null, "viewers.twitch": null, "subs.twitch": 1234 },
    // Plugins (#236): what runs, and every action call that reached a plugin.
    plugins: [
      {
        id: "duplexchat",
        name: "duplexchat",
        running: true,
        actions: [
          { id: "chat.clear", name: "Clear chat" },
          {
            id: "chat.send",
            name: "Send to chat",
            params: { type: "object", required: ["text"], properties: { text: { type: "string", maxLength: 500 } } },
          },
        ],
      },
    ],
    invoked: [],
  };
  let paused = false;
  const clients = new Set();
  /** Each connection's scopes. */
  const scopesOf = new Map();
  const may = (scopes, need) => scopes.includes("admin") || scopes.includes(need);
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
  const predictionsNow = () =>
    st.pointsOn
      ? { prediction: predJson(st.prediction), recent: st.recentPredictions.map(predJson), available: true, limits: { min_bet: 10, max_bet: 10000, question: "Will it live?" } }
      : null;
  // Like the engine's: the state with `state:read`, the prediction (and polls, goals…) with
  // `events:read`.
  const scopedHello = (scopes) => {
    const h = may(scopes, "state:read") ? hello() : { version: "0.0.0-fake" };
    if (!may(scopes, "events:read")) delete h.predictions;
    else h.predictions = predictionsNow();
    return h;
  };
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
    const need = STATE_EVENTS.has(event) ? "state:read" : EVENTS_READ.has(event) ? "events:read" : "admin";
    for (const c of clients) if (may(scopesOf.get(c) ?? [], need)) c.send(text);
  };
  /** Just enough JSON Schema for the fake's actions: required keys, string types, maxLength. */
  function fits(schema, params) {
    if (!schema) return true;
    if (!params || typeof params !== "object" || Array.isArray(params)) return false;
    for (const k of schema.required ?? []) if (!(k in params)) return false;
    for (const [k, p] of Object.entries(schema.properties ?? {})) {
      if (!(k in params)) continue;
      if (p.type === "string" && typeof params[k] !== "string") return false;
      if (p.maxLength !== undefined && String(params[k]).length > p.maxLength) return false;
    }
    return true;
  }
  const pluginActions = () => ({
    plugins: st.plugins
      .filter((p) => p.running && p.actions.length)
      .map((p) => ({ id: p.id, name: p.name, actions: p.actions })),
  });
  const now = () => Math.floor(Date.now() / 1000);
  /** A prediction as crates/castwright-api sends it: totals, not every bet. */
  const predJson = (p) => {
    if (!p) return null;
    const sum = (side) => p.bets.filter((b) => b.side === side).reduce((n, b) => n + b.amount, 0);
    const count = (side) => p.bets.filter((b) => b.side === side).length;
    const { bets: _bets, ...rest } = p;
    return { ...rest, totals: { yes: sum("yes"), no: sum("no") }, bettors: { yes: count("yes"), no: count("no") }, pot: sum("yes") + sum("no") };
  };
  const predictionChanged = () => {
    const data = { prediction: predJson(st.prediction) };
    emit("prediction", data);
    return data;
  };
  function settle(state, outcome) {
    const p = st.prediction;
    if (!p) throw new Err(409, "no prediction is going");
    p.state = state;
    p.settled_ms = Date.now();
    if (outcome) p.outcome = outcome;
    p.settled_by = "deck";
    const data = predictionChanged();
    st.recentPredictions.unshift(p);
    st.prediction = null;
    return data;
  }
  /** A viewer's `!bet`. */
  function bet(user, side, amount) {
    const p = st.prediction;
    if (!p || p.state !== "open") return false;
    p.bets.push({ user, side, amount });
    predictionChanged();
    return true;
  }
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
            st.markers = [];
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
      case "plugins.actions":
        return pluginActions();
      case "plugins.invoke": {
        const plugin = st.plugins.find((x) => x.id === p.plugin);
        if (!plugin) throw new Err(404, `no plugin \`${p.plugin}\``);
        if (!plugin.running) throw new Err(503, `\`${p.plugin}\` isn't running`);
        const a = plugin.actions.find((x) => x.id === p.action);
        if (!a) throw new Err(404, `\`${p.plugin}\` doesn't offer \`${p.action}\` right now`);
        const params = p.params ?? {};
        if (!fits(a.params, params)) throw new Err(400, `params don't fit \`${p.action}\``);
        st.invoked.push({ plugin: p.plugin, action: p.action, params });
        return { result: a.id === "chat.send" ? { sent: 2 } : {} };
      }
      case "markers.add": {
        if (st.session === null) throw new Err(409, "not live: markers belong to a stream");
        if (typeof p.note === "string" && p.note.trim().length > 140) throw new Err(400, "a marker's note is at most 140 characters");
        const at = Date.now();
        const m = {
          id: st.markers.length + 1,
          stream: st.session * 1000,
          offset_ms: at - st.session * 1000,
          at_ms: at,
          by: p.source === "deck" ? "deck" : "api",
          source: p.source ?? "api",
          ...(p.note?.trim() ? { note: p.note.trim() } : {}),
        };
        st.markers.push(m);
        emit("marker", { marker: m });
        m.twitch = st.twitchMarker === "created" ? { state: "created", id: `tw-${m.id}` } : { state: st.twitchMarker, message: "fake Twitch says no" };
        emit("marker", { marker: m });
        return { marker: m };
      }
      case "predictions.get":
        if (!st.pointsOn) throw new Err(404, "predictions aren't set up on this engine: they need viewer points");
        return predictionsNow();
      case "predictions.open":
        if (!st.pointsOn) throw new Err(404, "predictions aren't set up on this engine: they need viewer points");
        if (st.prediction) throw new Err(409, "a prediction is already going");
        st.prediction = { id: Date.now(), question: p.question ?? "Will it live?", device: "iPhone 12", state: "open", bets: [] };
        return predictionChanged();
      case "predictions.close":
        if (st.prediction?.state !== "open") throw new Err(409, "no prediction is open");
        st.prediction.state = "closed";
        st.prediction.closed_ms = Date.now();
        return predictionChanged();
      case "predictions.resolve":
        if (p.outcome !== "yes" && p.outcome !== "no") throw new Err(400, "outcome is yes or no");
        return settle("resolved", p.outcome);
      case "predictions.cancel":
        return settle("cancelled");
      case "data.get":
        return dataValues(p.keys ?? []);
      case "data.set":
        setData(p.key, p.value);
        return { key: p.key, value: p.value };
      default:
        throw new Err(404, `no method \`${method}\``);
    }
  }

  /** The request's scopes, or `null` for no good token. */
  const authed = (req) => {
    const h = req.headers.authorization;
    const secret = h?.startsWith("Bearer ") ? h.slice(7) : new URL(req.url, "http://x").searchParams.get("token");
    if (secret === token) return ["admin"];
    return tokens[secret] ?? null;
  };

  const server = createServer((req, res) => {
    if (paused && req.url !== "/_fake/resume") return; // hang, like a dead link
    const json = (code, body) => {
      res.writeHead(code, { "content-type": "application/json" });
      res.end(JSON.stringify(body));
    };
    if (req.url === "/health") return json(200, { status: "ok" });
    if (!authed(req)) return json(401, { error: "missing or wrong API token" });
    // Test controls, for driving keys by hand: /_fake/{live,fatal,clear,pause,resume,kick,unit-down,unit-up,event,viewers,plugin-down,plugin-up}.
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
      else if (what === "plugin-down") st.plugins[0].running = false;
      else if (what === "plugin-up") st.plugins[0].running = true;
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
  // Pongs by hand, so a paused engine stops answering pings too.
  const wss = new WebSocketServer({ noServer: true, autoPong: false });
  server.on("upgrade", (req, socket, head) => {
    if (paused) return;
    const scopes = authed(req);
    if (!scopes) {
      socket.end("HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n");
      return;
    }
    wss.handleUpgrade(req, socket, head, (ws) => {
      clients.add(ws);
      scopesOf.set(ws, scopes);
      ws.on("close", () => {
        clients.delete(ws);
        watches.delete(ws);
        scopesOf.delete(ws);
      });
      ws.on("ping", (d) => {
        if (!paused) ws.pong(d);
      });
      ws.send(JSON.stringify({ event: "hello", data: scopedHello(scopes) }));
      ws.on("message", (raw) => {
        if (paused) return;
        let call;
        try {
          call = JSON.parse(String(raw));
        } catch {
          return ws.send(JSON.stringify({ id: null, error: { code: 400, message: "bad JSON" } }));
        }
        if (!may(scopes, METHOD_SCOPES[call.method] ?? "admin")) {
          return ws.send(JSON.stringify({ id: call.id, error: { code: 403, message: `\`${call.method}\` needs a scope this token doesn't hold` } }));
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
  const setPluginRunning = (id, running) => {
    const p = st.plugins.find((x) => x.id === id);
    if (p) p.running = running;
  };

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
        /** Start or stop a plugin. */
        setPluginRunning,
        /** A viewer's `!bet` on the open prediction; false when none is open. */
        bet,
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
  console.log(`fake engine on 127.0.0.1:${e.port}; POST /_fake/{live,fatal,clear,pause,resume,kick,unit-down,unit-up,event,viewers,plugin-down,plugin-up} with the token`);
}
