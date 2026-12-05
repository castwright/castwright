// SPDX-License-Identifier: AGPL-3.0-or-later
// Against a real engine, read-only: skipped unless CW_ENGINE_HOST/PORT/TOKEN are set.
//   CW_ENGINE_HOST=127.0.0.1 CW_ENGINE_PORT=4466 CW_ENGINE_TOKEN=… npx vitest run test/real-engine.test.ts
// It never goes live or switches anything.
import { describe, expect, it } from "vitest";

import { EngineClient } from "../src/engine/client.js";
import * as faces from "../src/keys/faces.js";

const host = process.env.CW_ENGINE_HOST;
const port = Number(process.env.CW_ENGINE_PORT);
const token = process.env.CW_ENGINE_TOKEN;

function until(c: EngineClient, want: string, ms = 5000): Promise<void> {
  return new Promise((resolve, reject) => {
    if (c.state.conn === want) return resolve();
    const t = setTimeout(() => reject(new Error(`still ${c.state.conn} (${c.state.reason ?? ""}), wanted ${want}`)), ms);
    c.onChange((s) => {
      if (s.conn === want) {
        clearTimeout(t);
        resolve();
      }
    });
  });
}

describe.skipIf(!host || !port || !token)("against a real engine", () => {
  it("connects with the token, gets a snapshot and stays online on status", async () => {
    const c = new EngineClient();
    c.configure({ host, port, token });
    await until(c, "online");
    expect(c.state.version).toBeTruthy();
    // Several status heartbeats pass without the watchdog firing.
    await new Promise((r) => setTimeout(r, 4500));
    expect(c.state.conn).toBe("online");
    const f = faces.status(c.state);
    expect(f.lines[0]).not.toBe("ENGINE");
    console.log(`engine v${c.state.version}: scenes ${c.state.scenes.map((s) => s.id).join(", ") || "(none)"}; can go live: ${c.state.canGoLive}; status key: ${f.lines.join(" / ")}`);
    c.close();
  }, 15000);

  it("refuses a wrong token", async () => {
    const c = new EngineClient();
    c.configure({ host, port, token: `${token}-wrong` });
    await until(c, "unauthorized");
    c.close();
  });
});
