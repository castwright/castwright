// SPDX-License-Identifier: AGPL-3.0-or-later
// The Castwright Stream Deck plugin: one engine connection, shared by every key. The engine's
// address and API token live in the plugin's global settings (set from any key's property
// inspector), never in the repo or the profile.

import streamDeck from "@elgato/streamdeck";

import {
  Alerts,
  DataValue,
  GoLive,
  HitList,
  Marker,
  Mute,
  PluginAction,
  PredictionAction,
  PredictionResolve,
  Profile,
  Rec,
  Scene,
  Slate,
  Status,
  Volume,
} from "./actions/keys.js";
import { EngineClient, type EngineTarget } from "./engine/client.js";

type GlobalSettings = { host?: string; port?: number | string; token?: string };

streamDeck.logger.setLevel("info");
const log = streamDeck.logger.createScope("engine");

const engine = new EngineClient({ log: { info: (m) => log.info(m), warn: (m) => log.warn(m) } });

function apply(g: GlobalSettings): void {
  const target: Partial<EngineTarget> = {
    host: g.host?.trim(),
    port: Number(g.port) || 4466,
    token: g.token?.trim(),
  };
  engine.configure(target);
}

for (const a of [GoLive, Scene, Slate, Mute, Volume, Rec, Status, Profile, HitList, Alerts, DataValue, PluginAction, Marker, PredictionAction, PredictionResolve]) {
  streamDeck.actions.registerAction(new a(engine));
}

streamDeck.settings.onDidReceiveGlobalSettings<GlobalSettings>((ev) => apply(ev.settings));

await streamDeck.connect();
apply(await streamDeck.settings.getGlobalSettings<GlobalSettings>());
