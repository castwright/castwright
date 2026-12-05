// SPDX-License-Identifier: AGPL-3.0-or-later
// Long press: going live or ending fires once the key has been held `ms`, while it's still down,
// so the operator feels it happen. Letting go early cancels.

export interface HoldTimers {
  setTimeout(f: () => void, ms: number): unknown;
  clearTimeout(t: unknown): void;
  setInterval(f: () => void, ms: number): unknown;
  clearInterval(t: unknown): void;
  now(): number;
}

export const realTimers: HoldTimers = {
  setTimeout: (f, ms) => setTimeout(f, ms),
  clearTimeout: (t) => clearTimeout(t as ReturnType<typeof setTimeout>),
  setInterval: (f, ms) => setInterval(f, ms),
  clearInterval: (t) => clearInterval(t as ReturnType<typeof setInterval>),
  now: () => Date.now(),
};

export class Hold {
  private downAt?: number;
  private fireTimer?: unknown;
  private tickTimer?: unknown;
  private fired = false;

  constructor(
    private readonly ms: number,
    private readonly onFire: () => void,
    private readonly onProgress: (p: number | undefined) => void,
    private readonly t: HoldTimers = realTimers,
  ) {}

  /** 0–1 while held, `undefined` otherwise. */
  progress(): number | undefined {
    if (this.downAt === undefined || this.fired) return undefined;
    return Math.min(1, (this.t.now() - this.downAt) / this.ms);
  }

  down(): void {
    this.cancel();
    this.downAt = this.t.now();
    this.fired = false;
    this.onProgress(0);
    this.tickTimer = this.t.setInterval(() => this.onProgress(this.progress()), 100);
    this.fireTimer = this.t.setTimeout(() => {
      this.fired = true;
      this.t.clearInterval(this.tickTimer);
      this.onProgress(undefined);
      this.onFire();
    }, this.ms);
  }

  /** Returns whether the hold fired (false: let go too early). */
  up(): boolean {
    const fired = this.fired;
    this.cancel();
    this.onProgress(undefined);
    return fired;
  }

  cancel(): void {
    this.t.clearTimeout(this.fireTimer);
    this.t.clearInterval(this.tickTimer);
    this.downAt = undefined;
    this.fireTimer = undefined;
    this.tickTimer = undefined;
  }
}
