// SPDX-License-Identifier: AGPL-3.0-or-later
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { Hold } from "../src/keys/hold.js";

describe("long press", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  it("fires once held long enough, while still down", () => {
    const fire = vi.fn();
    const progress: (number | undefined)[] = [];
    const h = new Hold(1000, fire, (p) => progress.push(p));
    h.down();
    vi.advanceTimersByTime(500);
    expect(fire).not.toHaveBeenCalled();
    expect(h.progress()).toBeCloseTo(0.5);
    vi.advanceTimersByTime(500);
    expect(fire).toHaveBeenCalledTimes(1);
    expect(h.up()).toBe(true);
    expect(progress.at(-1)).toBeUndefined();
  });

  it("a short press doesn't fire", () => {
    const fire = vi.fn();
    const h = new Hold(1000, fire, () => {});
    h.down();
    vi.advanceTimersByTime(900);
    expect(h.up()).toBe(false);
    vi.advanceTimersByTime(1000);
    expect(fire).not.toHaveBeenCalled();
  });
});
