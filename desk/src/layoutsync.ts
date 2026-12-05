// SPDX-License-Identifier: AGPL-3.0-or-later
// Where the desk's layout lives. The engine keeps one per profile (`profiles.layout.get` and
// `.set`), so any desk on that show opens the same way and switching profile brings its own
// layout along. A stream type (§2.16) can name a layout of its own, kept the same way under
// its key, which wins over the profile's while that type is active. A copy also goes in local storage, for an engine that keeps none and for the
// moment before the engine answers.

import type { SerializedDockview } from "dockview-core";
import { isLayout, loadLayout, saveLayout, type LayoutStore } from "./layout";

/** The bits of the dock the sync touches, so tests can hand it a fake. */
export interface Dock {
  toJSON(): SerializedDockview;
  /** Shows `layout`, or the default when it's null or doesn't fit. */
  show(layout: SerializedDockview | null): void;
}

/** The bits of the engine the sync uses. */
export interface Remote {
  call<T>(method: string, params: Record<string, unknown>): Promise<T>;
  /** The active stream type's layout key, which wins over the profile's. */
  layoutKey?(): string | null;
}

const SAVE_AFTER_MS = 400;
/** Used when the engine names no profile (an older engine). */
const NO_PROFILE = "default";

export class LayoutSync {
  private profile: string | null = null;
  /** Whether the engine stores layouts; until it's asked, assume not. */
  private remote = false;
  /** What's on screen, as last shown or saved, so echoes of our own saves are ignored. */
  private shown = "";
  private timer: ReturnType<typeof setTimeout> | null = null;
  private loading = 0;

  constructor(
    private dock: Dock,
    private engine: Remote,
    private store: LayoutStore,
    private engineUrl: string,
  ) {}

  private localKey(profile: string | null): string {
    return profile ? `${this.engineUrl}#${profile}` : this.engineUrl;
  }

  private show(layout: SerializedDockview | null): void {
    this.dock.show(layout);
    this.shown = JSON.stringify(this.dock.toJSON());
  }

  /** Before the engine answers: whatever this desk had last time. */
  showLocal(): void {
    this.show(loadLayout(this.store, this.localKey(this.profile)) ?? loadLayout(this.store, this.localKey(null)));
  }

  /** On connect, a profile switch or a stream type switch: the stream type's layout if it
   * names one, else the profile's, from the engine, else the local copy. */
  async load(profile: string | null): Promise<void> {
    const p = this.engine.layoutKey?.() ?? profile ?? NO_PROFILE;
    const mine = ++this.loading;
    this.profile = p;
    let layout: SerializedDockview | null = null;
    try {
      const r = await this.engine.call<{ layout: unknown }>("profiles.layout.get", { profile: p });
      this.remote = true;
      if (isLayout(r.layout)) layout = r.layout;
    } catch {
      this.remote = false;
    }
    if (mine !== this.loading) return; // a later switch won
    this.show(layout ?? loadLayout(this.store, this.localKey(p)) ?? loadLayout(this.store, this.localKey(null)));
  }

  /** Another desk changed this profile's layout: follow it, unless it's our own save coming back. */
  async changedElsewhere(profile: string | null): Promise<void> {
    if (!this.remote || profile !== this.profile) return;
    try {
      const r = await this.engine.call<{ layout: unknown }>("profiles.layout.get", { profile });
      if (profile !== this.profile || !isLayout(r.layout) || JSON.stringify(r.layout) === this.shown) return;
      this.show(r.layout);
      saveLayout(this.store, this.localKey(profile), r.layout);
    } catch {
      // Keep what's on screen.
    }
  }

  /** The user moved something: save it, a moment after they stop. */
  changed(): void {
    if (this.timer) clearTimeout(this.timer);
    this.timer = setTimeout(() => {
      this.timer = null;
      void this.save();
    }, SAVE_AFTER_MS);
  }

  async save(): Promise<void> {
    const layout = this.dock.toJSON();
    const text = JSON.stringify(layout);
    if (text === this.shown) return;
    this.shown = text;
    saveLayout(this.store, this.localKey(this.profile), layout);
    if (this.remote && this.profile) {
      await this.engine.call("profiles.layout.set", { profile: this.profile, layout }).catch(() => {});
    }
  }

  /** Back to the default layout, saved as this profile's. */
  async reset(): Promise<void> {
    this.dock.show(null);
    await this.save();
  }

  dispose(): void {
    if (this.timer) clearTimeout(this.timer);
    this.loading++;
  }
}
