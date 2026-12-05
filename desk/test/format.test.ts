// SPDX-License-Identifier: AGPL-3.0-or-later
import { describe, expect, it } from "vitest";
import { clock, dbToPct, previewWidth, unitMeta, volDb } from "../src/format";

describe("format", () => {
  it("clock", () => {
    expect(clock(0)).toBe("0:00:00");
    expect(clock(3725.9)).toBe("1:02:05");
    expect(clock(-5)).toBe("0:00:00");
  });
  it("meters and faders", () => {
    expect(dbToPct(null)).toBe(0);
    expect(dbToPct(-60)).toBe(0);
    expect(dbToPct(-30)).toBe(50);
    expect(dbToPct(0)).toBe(100);
    expect(dbToPct(6)).toBe(100);
    expect(volDb(0)).toBe("−∞ dB");
    expect(volDb(1)).toBe("0.0 dB");
    expect(volDb(2)).toBe("6.0 dB");
  });
  it("health lines", () => {
    expect(unitMeta(undefined, "source")).toBe("");
    expect(unitMeta({ state: "offline", reason: "Device busy (gst debug…)", retry_in_ms: 1500, restarts: 1 }, "source"))
      .toBe("Device busy · retry in 2 s · 1 restart");
    expect(unitMeta({ state: "live", kbps: 6012.4, backlog_ms: 120, restarts: 2, fps: 30 }, "output"))
      .toBe("6,012 kbps · 120 ms queued · 2 reconnects");
    expect(unitMeta({ state: "live", fps: 29.97 }, "source")).toBe("30 fps");
  });
  it("preview width follows the panel in steps", () => {
    expect(previewWidth(100, 1)).toBe(320);
    expect(previewWidth(700, 1)).toBe(800);
    expect(previewWidth(700, 1.25)).toBe(960);
    expect(previewWidth(3000, 2)).toBe(1280);
  });
});
