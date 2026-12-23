// SPDX-License-Identifier: AGPL-3.0-or-later
// The Castwright keys. Each is thin: the look comes from `keys/faces.ts`, the engine from
// `EngineClient`.

import streamDeck, {
  action,
  type DidReceiveSettingsEvent,
  type KeyDownEvent,
  type KeyUpEvent,
  type SendToPluginEvent,
} from "@elgato/streamdeck";

import type { JsonObject, JsonValue } from "../json.js";

import { CallError, type EngineClient } from "../engine/client.js";
import { type EngineState, going, nextUp } from "../engine/model.js";
import type { Face } from "../keys/face.js";
import { stepVolume } from "../keys/face.js";
import * as faces from "../keys/faces.js";
import { Hold } from "../keys/hold.js";
import { EngineAction } from "./base.js";

const nowS = () => Date.now() / 1000;

/** Keys that show a running clock redraw every second while one is visible. */
abstract class Ticking<T extends JsonObject> extends EngineAction<T> {
  private ticker?: ReturnType<typeof setInterval>;
  protected override appeared(_id: string): void {
    this.ticker ??= setInterval(() => this.drawAll(), 1000);
  }
  protected override disappeared(_id: string): void {
    if (this.visible.size === 0) {
      clearInterval(this.ticker);
      this.ticker = undefined;
    }
  }
}

// ---------------------------------------------------------------------------------------------

type GoLiveSettings = { holdMs?: number; endBroadcast?: boolean };
type GoLiveView = { hold?: number; pending?: "start" | "end"; error?: string; errorUntil?: number };
type Empty = { [k: string]: never };

const PREFLIGHT_EVERY_MS = 20_000;
const ERROR_SHOWN_MS = 6_000;

/** Hold to go live, hold to end. Shows the clock on air and preflight problems off air. */
@action({ UUID: "com.castwright.streamdeck.golive" })
export class GoLive extends Ticking<GoLiveSettings> {
  private holds = new Map<string, Hold>();
  private view = new Map<string, GoLiveView>();
  private lastPreflight = 0;
  private wasOnline = false;

  constructor(engine: EngineClient) {
    super(engine);
    engine.onChange((s) => this.maybePreflight(s));
    setInterval(() => this.maybePreflight(engine.state), 5_000);
  }

  /** Keep the off-air key's preflight fresh while one is on a page. */
  private maybePreflight(s: EngineState, force = false): void {
    const online = s.conn === "online";
    const justOnline = online && !this.wasOnline;
    this.wasOnline = online;
    if (!online || s.live || !s.canGoLive || this.visible.size === 0) return;
    if (!force && !justOnline && Date.now() - this.lastPreflight < PREFLIGHT_EVERY_MS) return;
    this.lastPreflight = Date.now();
    // The answer comes back as a `preflight` event too, but only for go-live attempts: fold it in here.
    this.engine
      .call("live.preflight")
      .then((r) => this.engine.inject({ event: "preflight", data: r }))
      .catch(() => {});
  }

  protected override appeared(id: string): void {
    super.appeared(id);
    this.maybePreflight(this.engine.state, true);
    this.view.set(id, {});
  }

  protected override disappeared(id: string): void {
    super.disappeared(id);
    this.holds.get(id)?.cancel();
    this.holds.delete(id);
    this.view.delete(id);
  }

  protected face(s: EngineState, _settings: GoLiveSettings, id: string): Face {
    const v = this.view.get(id) ?? {};
    const error = v.error && (v.errorUntil ?? 0) > Date.now() ? v.error : undefined;
    return faces.goLive(s, { now: nowS(), hold: v.hold, pending: v.pending, error });
  }

  private patch(id: string, p: Partial<GoLiveView>): void {
    this.view.set(id, { ...(this.view.get(id) ?? {}), ...p });
    this.draw(id);
  }

  override onKeyDown(ev: KeyDownEvent<GoLiveSettings>): void {
    const id = ev.action.id;
    const s = this.engine.state;
    if (s.conn !== "online" || !s.canGoLive || this.view.get(id)?.pending) {
      void ev.action.showAlert();
      return;
    }
    const ms = Math.min(5000, Math.max(300, Number(ev.payload.settings.holdMs) || 1000));
    let h = this.holds.get(id);
    if (!h) {
      h = new Hold(
        ms,
        () => void this.fire(id),
        (p) => this.patch(id, { hold: p }),
      );
      this.holds.set(id, h);
    }
    h.down();
  }

  override onKeyUp(ev: KeyUpEvent<GoLiveSettings>): void {
    const id = ev.action.id;
    const h = this.holds.get(id);
    this.holds.delete(id);
    if (!h) return;
    if (!h.up() && !this.engine.state.live) {
      // A tap re-checks; a hold goes live.
      this.maybePreflight(this.engine.state, true);
    }
  }

  private async fire(id: string): Promise<void> {
    const s = this.engine.state;
    const settings = this.settingsOf(id) ?? {};
    const goingLive = !s.live;
    this.patch(id, { pending: goingLive ? "start" : "end", error: undefined });
    try {
      await this.engine.call("live.set", goingLive ? { live: true } : { live: false, end_broadcast: settings.endBroadcast !== false });
      streamDeck.logger.info(goingLive ? "went live" : "ended the stream");
      this.patch(id, { pending: undefined });
    } catch (e) {
      const msg = (e as Error).message.replace(/^Not going live:\s*/, "");
      streamDeck.logger.warn(`${goingLive ? "go live" : "end"} failed: ${msg}`);
      this.patch(id, { pending: undefined, error: msg, errorUntil: Date.now() + ERROR_SHOWN_MS });
      void this.visible.get(id)?.action.showAlert();
      setTimeout(() => this.draw(id), ERROR_SHOWN_MS + 50);
    }
  }
}

// ---------------------------------------------------------------------------------------------

type SceneSettings = { scene?: string; label?: string; transition?: "cut" | "fade"; durationMs?: number };

function switchParams(scene: string, s: SceneSettings) {
  return s.transition === "fade"
    ? { scene, transition: "fade", duration_ms: Number(s.durationMs) || 300 }
    : { scene, transition: "cut" };
}

/** Put a scene on program; lit while it's there. */
@action({ UUID: "com.castwright.streamdeck.scene" })
export class Scene extends EngineAction<SceneSettings> {
  protected face(s: EngineState, settings: SceneSettings): Face {
    return faces.scene(s, settings.scene ?? "", settings.label);
  }

  override async onKeyDown(ev: KeyDownEvent<SceneSettings>): Promise<void> {
    const scene = ev.payload.settings.scene;
    if (!scene || this.engine.state.conn !== "online") return void ev.action.showAlert();
    await this.act(ev.action.id, `switch to ${scene}`, () => this.engine.call("program.switch", switchParams(scene, ev.payload.settings)));
  }
}

/** The BRB slate: press to cut to it, press again to go back to the scene it replaced. */
@action({ UUID: "com.castwright.streamdeck.slate" })
export class Slate extends EngineAction<SceneSettings> {
  private back = new Map<string, string>();

  protected face(s: EngineState, settings: SceneSettings): Face {
    return faces.slate(s, settings.scene || "brb", settings.label);
  }

  override async onKeyDown(ev: KeyDownEvent<SceneSettings>): Promise<void> {
    const s = this.engine.state;
    const slate = ev.payload.settings.scene || "brb";
    if (s.conn !== "online") return void ev.action.showAlert();
    const id = ev.action.id;
    if (s.program === slate) {
      const back = this.back.get(id) ?? s.scenes.find((x) => x.id !== slate)?.id;
      if (!back) return void ev.action.showAlert();
      await this.act(id, `return to ${back}`, () => this.engine.call("program.switch", switchParams(back, ev.payload.settings)));
      return;
    }
    if (s.program) this.back.set(id, s.program);
    await this.act(id, `switch to ${slate}`, () => this.engine.call("program.switch", switchParams(slate, ev.payload.settings)));
  }
}

// ---------------------------------------------------------------------------------------------

type StripSettings = { source?: string; label?: string; mode?: faces.VolumeMode; stepDb?: number };

/** Mute and unmute a strip (the mic by default). */
@action({ UUID: "com.castwright.streamdeck.mute" })
export class Mute extends EngineAction<StripSettings> {
  protected face(s: EngineState, settings: StripSettings): Face {
    return faces.mute(s, settings.source || "mic", settings.label);
  }

  override async onKeyDown(ev: KeyDownEvent<StripSettings>): Promise<void> {
    const source = ev.payload.settings.source || "mic";
    const st = this.engine.state.strips[source];
    if (!st) return void ev.action.showAlert();
    await this.act(ev.action.id, `mute ${source}`, () => this.engine.call("audio.set", { source, mute: !st.mute }));
  }
}

/** Step a strip's volume up or down (the music by default), or mute it. */
@action({ UUID: "com.castwright.streamdeck.volume" })
export class Volume extends EngineAction<StripSettings> {
  protected face(s: EngineState, settings: StripSettings): Face {
    return faces.volume(s, settings.source || "music", settings.mode ?? "up", settings.label);
  }

  override async onKeyDown(ev: KeyDownEvent<StripSettings>): Promise<void> {
    const { source = "music", mode = "up", stepDb } = ev.payload.settings;
    const st = this.engine.state.strips[source || "music"];
    if (!st) return void ev.action.showAlert();
    const step = Math.min(12, Math.max(0.5, Number(stepDb) || 3));
    const params =
      mode === "mute"
        ? { source: st.source, mute: !st.mute }
        : { source: st.source, volume: stepVolume(st.volume, mode === "down" ? -step : step) };
    await this.act(ev.action.id, `volume ${st.source}`, () => this.engine.call("audio.set", params));
  }
}

// ---------------------------------------------------------------------------------------------

/** Start and stop recording, on air or off. */
@action({ UUID: "com.castwright.streamdeck.record" })
export class Rec extends Ticking<Empty> {
  private pending = false;

  protected face(s: EngineState): Face {
    return faces.record(s, nowS(), this.pending);
  }

  override async onKeyDown(ev: KeyDownEvent<Empty>): Promise<void> {
    const s = this.engine.state;
    if (s.conn !== "online" || !s.canGoLive || this.pending) return void ev.action.showAlert();
    this.pending = true;
    this.drawAll();
    // The WebSocket API has no recording method; HTTP does. The engine announces the change.
    await this.act(ev.action.id, s.recording ? "stop recording" : "start recording", () =>
      this.engine.post("/record", { recording: !s.recording }),
    );
    this.pending = false;
    this.drawAll();
  }
}

// ---------------------------------------------------------------------------------------------

/** Health at a glance; press to step through what's down. */
@action({ UUID: "com.castwright.streamdeck.status" })
export class Status extends EngineAction<Empty> {
  private page = 0;

  protected face(s: EngineState): Face {
    return faces.status(s, this.page);
  }

  override onKeyDown(): void {
    this.page++;
    const s = this.engine.state;
    if (s.conn !== "online") {
      streamDeck.logger.info(`engine ${s.conn}${s.reason ? `: ${s.reason}` : ""}`);
    }
    this.drawAll();
  }
}

type ProfileSettings = { profile?: string; label?: string };

/** Rig profile switch: to the key's profile, or with none set, to the next one. The engine
 * refuses on air, so the key does too. */
@action({ UUID: "com.castwright.streamdeck.profile" })
export class Profile extends EngineAction<ProfileSettings> {
  protected face(s: EngineState, settings: ProfileSettings): Face {
    return faces.profile(s, settings.profile || undefined, settings.label);
  }

  override async onKeyDown(ev: KeyDownEvent<ProfileSettings>): Promise<void> {
    const s = this.engine.state;
    const target = faces.profileTarget(s, ev.payload.settings.profile || undefined);
    if (s.conn !== "online" || !target || s.live || s.recording) return void ev.action.showAlert();
    if (target === s.profiles.active) return;
    await this.act(ev.action.id, `switch profile to ${target}`, () => this.engine.call("profiles.switch", { profile: target }));
  }
}

// ---------------------------------------------------------------------------------------------
// Stream events (#228).

/** "Next on the hit list": shows the oldest event not ticked off; a press ticks it off. Ticks
 * go through `stream-events.ack`, so the desk and the tablet see them too. */
@action({ UUID: "com.castwright.streamdeck.hitlist" })
export class HitList extends EngineAction<Empty> {
  private fetching?: ReturnType<typeof setTimeout>;
  private session?: number;

  constructor(engine: EngineClient) {
    super(engine);
    // `hello` carries only the last 50 events, and a new stream starts a new list: ask for
    // the whole list then. Events in between are folded in as they come.
    engine.onEvent((e) => {
      if (e.event === "hello" || e.event === "live") this.refetch();
    });
    engine.onChange((s) => {
      if (s.session !== this.session) {
        this.session = s.session;
        this.refetch();
      }
    });
  }

  protected override appeared(_id: string): void {
    this.refetch();
  }

  private refetch(): void {
    if (this.visible.size === 0 || this.engine.state.conn !== "online") return;
    clearTimeout(this.fetching);
    this.fetching = setTimeout(() => {
      this.engine
        .call("stream-events.get", { limit: 1000 })
        .then((r) => this.engine.inject({ event: "stream-events.list", data: r }))
        .catch((e) => streamDeck.logger.warn(`hit list: ${(e as Error).message}`));
    }, 100);
  }

  protected face(s: EngineState): Face {
    return faces.hitList(s);
  }

  override async onKeyDown(ev: KeyDownEvent<Empty>): Promise<void> {
    const next = nextUp(this.engine.state).next;
    if (this.engine.state.conn !== "online" || !next) return void ev.action.showAlert();
    // Tick it here at once, so a quick second press goes to the one after.
    this.engine.inject({ event: "stream.ack", data: { id: next.id, ack: true } });
    const ok = await this.act(ev.action.id, `tick off ${next.id}`, () => this.engine.call("stream-events.ack", { id: next.id, ack: true }));
    if (!ok) this.engine.inject({ event: "stream.ack", data: { id: next.id, ack: false } });
  }
}

type AlertSettings = { mode?: faces.AlertMode };

/** The alert box (#223): pause and resume the queue, or skip the alert on screen. */
@action({ UUID: "com.castwright.streamdeck.alerts" })
export class Alerts extends EngineAction<AlertSettings> {
  protected face(s: EngineState, settings: AlertSettings): Face {
    return faces.alerts(s, settings.mode === "skip" ? "skip" : "pause");
  }

  override async onKeyDown(ev: KeyDownEvent<AlertSettings>): Promise<void> {
    const s = this.engine.state;
    const q = s.alerts;
    const skip = ev.payload.settings.mode === "skip";
    if (s.conn !== "online" || !q || (skip && !q.current)) return void ev.action.showAlert();
    const params = skip ? { skip: true } : { pause: !q.paused };
    await this.act(ev.action.id, skip ? "skip alert" : q.paused ? "resume alerts" : "pause alerts", async () => {
      const r = await this.engine.call("stream-events.alerts", params);
      this.engine.inject({ event: "stream.alerts", data: r });
    });
  }
}

type DataSettings = { key?: string; label?: string };

/** A data channel value: `viewers.total`, `subs.twitch`, `session.bits`, a benchhud reading.
 * The plugin's one connection watches every key a visible data key names; a press re-reads. */
@action({ UUID: "com.castwright.streamdeck.data" })
export class DataValue extends EngineAction<DataSettings> {
  private watching = "";

  constructor(engine: EngineClient) {
    super(engine);
    engine.onChange((s) => {
      if (s.conn !== "online") this.watching = "";
      else this.watch();
    });
  }

  protected override appeared(): void {
    this.watch();
  }

  protected override disappeared(): void {
    this.watch();
  }

  override onDidReceiveSettings(ev: DidReceiveSettingsEvent<DataSettings>): void {
    super.onDidReceiveSettings(ev);
    this.watch();
  }

  /** `data.watch` replaces the connection's list, so it always names every key on the deck. */
  private watch(): void {
    if (this.engine.state.conn !== "online") return;
    const keys = [...new Set([...this.visible.values()].map((i) => i.settings.key?.trim()).filter((k): k is string => !!k))].sort();
    const want = keys.join(",");
    if (want === this.watching || keys.length === 0) return;
    this.watching = want;
    this.engine
      .call("data.watch", { keys })
      .then((r) => this.engine.inject({ event: "data.values", data: r }))
      .catch((e) => {
        this.watching = "";
        streamDeck.logger.warn(`data.watch: ${(e as Error).message}`);
      });
  }

  protected face(s: EngineState, settings: DataSettings): Face {
    return faces.dataValue(s, settings.key?.trim() ?? "", settings.label);
  }

  override async onKeyDown(ev: KeyDownEvent<DataSettings>): Promise<void> {
    const key = ev.payload.settings.key?.trim();
    if (!key || this.engine.state.conn !== "online") return void ev.action.showAlert();
    await this.act(ev.action.id, `read ${key}`, async () => {
      const r = await this.engine.call("data.get", { keys: [key] });
      this.engine.inject({ event: "data.values", data: r });
    });
  }
}

type PluginActionSettings = { plugin?: string; action?: string; params?: string; label?: string };

const PLUGINS_EVERY_MS = 3_000;
const PLUGIN_ERROR_SHOWN_MS = 4_000;

/** Parse a key's fixed params: a JSON object, or nothing. */
export function keyParams(text: string | undefined): Record<string, unknown> {
  const t = text?.trim();
  if (!t) return {};
  const v = JSON.parse(t) as unknown;
  if (!v || typeof v !== "object" || Array.isArray(v)) throw new Error("params must be a JSON object");
  return v as Record<string, unknown>;
}

/** A plugin's action (#241): duplexchat's Clear chat, a canned Send to chat. The key calls
 * `plugins.invoke` with the params set in its property inspector, and shows a fault while the
 * plugin is down. It needs only `actions:invoke`: what runs comes from `plugins.actions`, asked
 * every few seconds while a plugin key is on a page. */
@action({ UUID: "com.castwright.streamdeck.plugin-action" })
export class PluginAction extends EngineAction<PluginActionSettings> {
  private view = new Map<string, faces.PluginActionView>();
  private asking = false;
  private poller?: ReturnType<typeof setInterval>;
  private wasOnline = false;

  constructor(engine: EngineClient) {
    super(engine);
    engine.onChange((s) => {
      const online = s.conn === "online";
      if (online && !this.wasOnline) void this.refresh();
      this.wasOnline = online;
    });
  }

  protected override appeared(): void {
    this.poller ??= setInterval(() => void this.refresh(), PLUGINS_EVERY_MS);
    void this.refresh();
  }

  protected override disappeared(id: string): void {
    this.view.delete(id);
    if (this.visible.size === 0) {
      clearInterval(this.poller);
      this.poller = undefined;
    }
  }

  /** Ask which plugins run and what they offer. */
  private async refresh(): Promise<void> {
    if (this.asking || this.engine.state.conn !== "online") return;
    this.asking = true;
    try {
      const r = await this.engine.call("plugins.actions");
      this.engine.inject({ event: "plugins.actions", data: r });
    } catch (e) {
      streamDeck.logger.warn(`plugins.actions: ${(e as Error).message}`);
    } finally {
      this.asking = false;
    }
  }

  protected face(s: EngineState, settings: PluginActionSettings, id: string): Face {
    return faces.pluginAction(s, settings.plugin ?? "", settings.action ?? "", settings.label, this.view.get(id));
  }

  private show(id: string, v: faces.PluginActionView, forMs?: number): void {
    this.view.set(id, v);
    this.draw(id);
    if (forMs) {
      setTimeout(() => {
        if (this.view.get(id) === v) {
          this.view.delete(id);
          this.draw(id);
        }
      }, forMs);
    }
  }

  override async onKeyDown(ev: KeyDownEvent<PluginActionSettings>): Promise<void> {
    const id = ev.action.id;
    const { plugin, action: act } = ev.payload.settings;
    const s = this.engine.state;
    if (!plugin || !act || s.conn !== "online") return void ev.action.showAlert();
    if (this.view.get(id)?.pending) return;
    let params: Record<string, unknown>;
    try {
      params = keyParams(ev.payload.settings.params);
    } catch (e) {
      streamDeck.logger.warn(`${plugin}/${act}: bad params: ${(e as Error).message}`);
      this.show(id, { error: "BAD PARAMS" }, PLUGIN_ERROR_SHOWN_MS);
      return void ev.action.showAlert();
    }
    this.show(id, { pending: true });
    try {
      await this.engine.call("plugins.invoke", { plugin, action: act, params });
      this.view.delete(id);
      this.draw(id);
      void ev.action.showOk().catch(() => {});
    } catch (e) {
      const code = e instanceof CallError ? e.code : 500;
      streamDeck.logger.warn(`${plugin}/${act} failed (${code}): ${(e as Error).message}`);
      const why = code === 503 ? "PLUGIN DOWN" : code === 504 ? "NO ANSWER" : code === 400 ? "BAD PARAMS" : code === 404 ? "NOT OFFERED" : `FAILED ${code}`;
      this.show(id, { error: why }, PLUGIN_ERROR_SHOWN_MS);
      void ev.action.showAlert().catch(() => {});
      // The plugin may have gone or come back: look again.
      if (code === 503 || code === 404) void this.refresh();
    }
  }

  /** The property inspector asks for the engine (as every key's does) and the running plugins. */
  override async onSendToPlugin(ev: SendToPluginEvent<JsonValue, PluginActionSettings>): Promise<void> {
    const p = ev.payload as { event?: string } | null;
    if (p?.event === "engine") await super.onSendToPlugin(ev);
    if (p?.event !== "engine" && p?.event !== "plugins") return;
    if (p.event === "plugins") await this.refresh();
    const s = this.engine.state;
    await streamDeck.ui.sendToPropertyInspector({
      event: "plugins",
      known: s.conn === "online" && s.plugins !== undefined,
      plugins: (s.plugins ?? []).map((x) => ({
        id: x.id,
        name: x.name,
        actions: x.actions.map((a) => ({
          id: a.id,
          name: a.name,
          ...(a.description ? { description: a.description } : {}),
          ...(a.params ? { params: a.params as JsonObject } : {}),
        })),
      })),
    });
  }
}

type MarkerSettings = { note?: string; label?: string };

const MARKER_SHOWN_MS = 3_000;

/** A stream marker (#687): a moment to find later, for clips and VOD chapters. The engine keeps
 * it with the stream and asks Twitch for one too; the key says whether Twitch did. On air only.
 * Needs `markers:write`. */
@action({ UUID: "com.castwright.streamdeck.marker" })
export class Marker extends EngineAction<MarkerSettings> {
  private view = new Map<string, faces.MarkerView>();

  protected face(s: EngineState, settings: MarkerSettings, id: string): Face {
    return faces.marker(s, settings.label, this.view.get(id));
  }

  protected override disappeared(id: string): void {
    this.view.delete(id);
  }

  private show(id: string, v: faces.MarkerView, forMs?: number): void {
    this.view.set(id, v);
    this.draw(id);
    if (forMs) {
      setTimeout(() => {
        if (this.view.get(id) === v) {
          this.view.delete(id);
          this.draw(id);
        }
      }, forMs);
    }
  }

  override async onKeyDown(ev: KeyDownEvent<MarkerSettings>): Promise<void> {
    const id = ev.action.id;
    const s = this.engine.state;
    if (s.conn !== "online" || !s.live) return void ev.action.showAlert();
    if (this.view.get(id)?.pending) return;
    const note = ev.payload.settings.note?.trim();
    this.show(id, { pending: true });
    try {
      const r = (await this.engine.call("markers.add", { source: "deck", ...(note ? { note } : {}) })) as {
        marker?: { id?: number; twitch?: { state?: string } };
      };
      this.show(id, { done: { id: r.marker?.id ?? 0, twitch: r.marker?.twitch?.state } }, MARKER_SHOWN_MS);
      void ev.action.showOk().catch(() => {});
    } catch (e) {
      const code = e instanceof CallError ? e.code : 500;
      streamDeck.logger.warn(`marker failed (${code}): ${(e as Error).message}`);
      const why = code === 409 ? "OFF AIR" : code === 400 ? "NOTE TOO LONG" : code === 403 ? "NO SCOPE" : code === 404 ? "NO MARKERS" : `FAILED ${code}`;
      this.show(id, { error: why }, MARKER_SHOWN_MS);
      void ev.action.showAlert().catch(() => {});
    }
  }
}

// ---------------------------------------------------------------------------------------------
// "Will it live?" (#686): the bench's prediction, paid in viewer points.

const PREDICTION_SHOWN_MS = 3_000;

/** Why a prediction call failed, short enough for a key. */
function predictionWhy(e: unknown): string {
  const code = e instanceof CallError ? e.code : 500;
  return code === 409 ? "NOT NOW" : code === 403 ? "NO SCOPE" : code === 404 ? "NO POINTS" : code === 503 ? "OFFLINE" : `FAILED ${code}`;
}

/** Shared by the prediction keys: the prediction comes in `hello` and then the `prediction`
 * event. When `hello` doesn't carry it (an older engine, or a token without `events:read`), the
 * keys ask `predictions.get`, which says why. Running one needs `predictions:write` (or the API
 * token). */
abstract class PredictionKey<T extends JsonObject, V extends { error?: string }> extends EngineAction<T> {
  protected view = new Map<string, V>();
  /** Why the plugin can't read the prediction (a token without `events:read`), till it can. */
  protected unreadable?: string;
  private fetching?: ReturnType<typeof setTimeout>;

  constructor(engine: EngineClient) {
    super(engine);
    engine.onEvent((e) => {
      if (e.event === "hello") this.refetch();
    });
  }

  protected override appeared(_id: string): void {
    this.refetch();
  }

  protected override disappeared(id: string): void {
    this.view.delete(id);
  }

  /** Ask `predictions.get`, unless `hello` already said. `force`: ask anyway. */
  protected refetch(force = false): void {
    if (this.visible.size === 0 || this.engine.state.conn !== "online") return;
    if (!force && this.engine.state.predictions !== undefined) return;
    clearTimeout(this.fetching);
    this.fetching = setTimeout(() => {
      this.engine
        .call("predictions.get")
        .then((r) => {
          this.unreadable = undefined;
          this.engine.inject({ event: "predictions.list", data: r });
        })
        .catch((e) => {
          const code = e instanceof CallError ? e.code : 500;
          // No points on this engine: nothing to open, and the key says so.
          if (code === 404) {
            this.unreadable = undefined;
            this.engine.inject({ event: "predictions.list", data: { available: false, prediction: null } });
            return;
          }
          this.unreadable = code === 403 ? "NO SCOPE" : undefined;
          this.drawAll();
          streamDeck.logger.warn(`predictions.get: ${(e as Error).message}`);
        });
    }, 100);
  }

  /** The view to draw: a read problem shows like an error, until the read works. */
  protected viewOf(id: string): V {
    const v = this.view.get(id) ?? ({} as V);
    return this.unreadable && !v.error ? { ...v, error: this.unreadable } : v;
  }

  protected show(id: string, v: V, forMs?: number): void {
    this.view.set(id, v);
    this.draw(id);
    if (forMs) {
      setTimeout(() => {
        if (this.view.get(id) === v) {
          this.view.delete(id);
          this.draw(id);
        }
      }, forMs);
    }
  }
}

type PredictionSettings = { label?: string };

/** The prediction key: a press opens the bench's prediction (the `[bench.prediction]`
 * question, on the job on the bench); the next press locks it, so no more bets go in. Locked,
 * it waits for a resolve key or the job's own fixed / dead. */
@action({ UUID: "com.castwright.streamdeck.prediction" })
export class PredictionAction extends PredictionKey<PredictionSettings, faces.PredictionView> {
  protected face(s: EngineState, settings: PredictionSettings, id: string): Face {
    return faces.prediction(s, settings.label, this.viewOf(id));
  }

  override async onKeyDown(ev: KeyDownEvent<PredictionSettings>): Promise<void> {
    const id = ev.action.id;
    if (this.view.get(id)?.pending) return;
    const next = faces.predictionNext(this.engine.state);
    if (!next) {
      // Locked, unknown, or no points: nothing for this key to do.
      if (this.engine.state.conn === "online" && !this.engine.state.predictions) this.refetch();
      return void ev.action.showAlert();
    }
    this.show(id, { pending: true });
    try {
      const r = await this.engine.call(next === "open" ? "predictions.open" : "predictions.close");
      // The `prediction` event says the same; this keeps a key on a slow event honest.
      this.engine.inject({ event: "prediction", data: r });
      this.view.delete(id);
      this.draw(id);
      void ev.action.showOk().catch(() => {});
    } catch (e) {
      streamDeck.logger.warn(`${next} prediction failed: ${(e as Error).message}`);
      this.show(id, { error: predictionWhy(e) }, PREDICTION_SHOWN_MS);
      void ev.action.showAlert().catch(() => {});
      this.refetch(true);
    }
  }
}

type ResolveSettings = { outcome?: faces.ResolveMode; label?: string; holdMs?: number };

const resolveMode = (s: ResolveSettings): faces.ResolveMode => (s.outcome === "no" || s.outcome === "refund" ? s.outcome : "yes");

/** A resolve key: hold to settle the going prediction (open or locked) as yes or no, paying
 * the winners, or to refund every stake. A hold, not a tap: paying out can't be taken back. */
@action({ UUID: "com.castwright.streamdeck.prediction-resolve" })
export class PredictionResolve extends PredictionKey<ResolveSettings, faces.ResolveView> {
  private holds = new Map<string, Hold>();

  protected face(s: EngineState, settings: ResolveSettings, id: string): Face {
    return faces.resolve(s, resolveMode(settings), settings.label, this.viewOf(id));
  }

  protected override disappeared(id: string): void {
    super.disappeared(id);
    this.holds.get(id)?.cancel();
    this.holds.delete(id);
  }

  override onKeyDown(ev: KeyDownEvent<ResolveSettings>): void {
    const id = ev.action.id;
    const s = this.engine.state;
    const v = this.view.get(id);
    // Nothing going (none, or already settled): nothing to settle.
    if (s.conn !== "online" || v?.pending || !going(s.predictions?.current)) return void ev.action.showAlert();
    const ms = Math.min(5000, Math.max(300, Number(ev.payload.settings.holdMs) || 1000));
    const h = new Hold(
      ms,
      () => void this.fire(id),
      (p) => {
        const cur = this.view.get(id);
        if (cur?.pending) return;
        this.view.set(id, p === undefined ? {} : { hold: p });
        this.draw(id);
      },
    );
    this.holds.get(id)?.cancel();
    this.holds.set(id, h);
    h.down();
  }

  override onKeyUp(ev: KeyUpEvent<ResolveSettings>): void {
    const id = ev.action.id;
    const h = this.holds.get(id);
    this.holds.delete(id);
    h?.up();
  }

  private async fire(id: string): Promise<void> {
    const mode = resolveMode(this.settingsOf(id) ?? {});
    this.show(id, { pending: true });
    try {
      const r = (await (mode === "refund"
        ? this.engine.call("predictions.cancel")
        : this.engine.call("predictions.resolve", { outcome: mode }))) as { prediction?: { pot?: number } };
      this.engine.inject({ event: "prediction", data: r });
      const pot = r.prediction?.pot ?? 0;
      const c = this.engine.state.predictions?.current;
      const refunded = mode === "refund" || !(c?.outcome && c.bettors[c.outcome] > 0);
      this.show(id, { done: refunded ? "REFUNDED" : `PAID ${faces.pts(pot)}` }, PREDICTION_SHOWN_MS);
      const key = this.visible.get(id)?.action;
      if (key?.isKey()) void key.showOk().catch(() => {});
    } catch (e) {
      streamDeck.logger.warn(`${mode === "refund" ? "refund" : `resolve ${mode}`} failed: ${(e as Error).message}`);
      this.show(id, { error: predictionWhy(e) }, PREDICTION_SHOWN_MS);
      void this.visible.get(id)?.action.showAlert().catch(() => {});
      this.refetch(true);
    }
  }
}
