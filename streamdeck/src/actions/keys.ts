// SPDX-License-Identifier: AGPL-3.0-or-later
// The Castwright keys. Each is thin: the look comes from `keys/faces.ts`, the engine from
// `EngineClient`.

import streamDeck, { action, type KeyDownEvent, type KeyUpEvent } from "@elgato/streamdeck";

import type { JsonObject } from "../json.js";

import type { EngineClient } from "../engine/client.js";
import type { EngineState } from "../engine/model.js";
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
