// SPDX-License-Identifier: AGPL-3.0-or-later
// Shared by every Castwright key: track the visible instances, redraw them from the engine
// state, and skip redraws that wouldn't change anything.

import streamDeck, {
  type KeyAction,
  type DialAction,
  type SendToPluginEvent,
  SingletonAction,
  type WillAppearEvent,
  type WillDisappearEvent,
  type DidReceiveSettingsEvent,
} from "@elgato/streamdeck";

import type { JsonObject, JsonValue } from "../json.js";
import type { EngineClient } from "../engine/client.js";
import type { EngineState } from "../engine/model.js";
import { type Face, dataUrl } from "../keys/face.js";

export type AnyAction<T extends JsonObject> = KeyAction<T> | DialAction<T>;

interface Instance<T extends JsonObject> {
  action: AnyAction<T>;
  settings: T;
  lastImage?: string;
}

export abstract class EngineAction<T extends JsonObject = JsonObject> extends SingletonAction<T> {
  protected readonly visible = new Map<string, Instance<T>>();
  private unsubscribe?: () => void;

  constructor(protected readonly engine: EngineClient) {
    super();
  }

  /** What this instance shows now. */
  protected abstract face(s: EngineState, settings: T, id: string): Face;

  override onWillAppear(ev: WillAppearEvent<T>): void {
    this.visible.set(ev.action.id, { action: ev.action, settings: ev.payload.settings });
    if (!this.unsubscribe) this.unsubscribe = this.engine.onChange(() => this.drawAll());
    // Our image carries all the text; a title on top would collide with it.
    if (ev.action.isKey()) void ev.action.setTitle("");
    this.draw(ev.action.id);
    this.appeared(ev.action.id);
  }

  override onWillDisappear(ev: WillDisappearEvent<T>): void {
    this.visible.delete(ev.action.id);
    this.disappeared(ev.action.id);
    if (this.visible.size === 0) {
      this.unsubscribe?.();
      this.unsubscribe = undefined;
    }
  }

  override onDidReceiveSettings(ev: DidReceiveSettingsEvent<T>): void {
    const i = this.visible.get(ev.action.id);
    if (i) i.settings = ev.payload.settings;
    this.draw(ev.action.id);
  }

  /** The property inspector asks for the engine's scenes and strips to fill its menus. */
  override async onSendToPlugin(ev: SendToPluginEvent<JsonValue, T>): Promise<void> {
    const p = ev.payload as { event?: string } | null;
    if (p?.event !== "engine") return;
    const s = this.engine.state;
    await streamDeck.ui.sendToPropertyInspector({
      event: "engine",
      conn: s.conn,
      reason: s.reason ?? null,
      version: s.version ?? null,
      scenes: s.scenes.map((x) => ({ id: x.id, name: x.name })),
      strips: Object.keys(s.strips),
    });
  }

  protected appeared(_id: string): void {}
  protected disappeared(_id: string): void {}

  protected settingsOf(id: string): T | undefined {
    return this.visible.get(id)?.settings;
  }

  protected drawAll(): void {
    for (const id of this.visible.keys()) this.draw(id);
  }

  protected draw(id: string): void {
    const i = this.visible.get(id);
    if (!i) return;
    const image = dataUrl(this.face(this.engine.state, i.settings, id));
    if (image === i.lastImage) return;
    i.lastImage = image;
    void i.action.setImage(image).catch(() => {});
  }

  /** Run an engine call; on failure flash the key's alert and log the reason (never the token). */
  protected async act(id: string, what: string, f: () => Promise<unknown>): Promise<boolean> {
    try {
      await f();
      return true;
    } catch (e) {
      streamDeck.logger.warn(`${what} failed: ${(e as Error).message}`);
      void this.visible.get(id)?.action.showAlert().catch(() => {});
      return false;
    }
  }
}
