// SPDX-License-Identifier: AGPL-3.0-or-later
import { disconnected, reduce, type EngineState } from "../src/engine/model.js";

export const helloData = (over: Record<string, unknown> = {}) => ({
  version: "1.2.3",
  catalog: {
    scenes: [
      { id: "scope-camera", name: "Scope Camera" },
      { id: "brb", name: "BRB" },
    ],
    units: [
      { id: "program", name: "Program", role: "core" },
      { id: "pixy", name: "PIXY", role: "source" },
      { id: "twitch", name: "Twitch", role: "output" },
    ],
  },
  program: { scene: "scope-camera", scenes: ["scope-camera", "brb"] },
  live: { live: true, since_unix: 1000, recording: true, recording_since_unix: 990 },
  audio: { strips: [{ source: "mic", volume: 1, mute: false, offset_ms: 0, peak_db: null }] },
  status: { units: { program: { state: "live", restarts: 0, fps: 30 }, twitch: { state: "live", restarts: 0, kbps: 6000 } } },
  ...over,
});

export const online = (over: Record<string, unknown> = {}): EngineState =>
  reduce(disconnected("connecting"), { event: "hello", data: helloData(over) });
