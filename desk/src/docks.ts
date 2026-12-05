// SPDX-License-Identifier: AGPL-3.0-or-later
// URL docks (§2.14, B.2): the panel and its native webview. The panel is an empty slot; the
// shell lays a child webview over it (`docks.rs`) and the panel keeps telling it where the slot
// is. Pop-out moves the webview into a window of its own and closing that window brings it back,
// neither reloading the page, which an iframe would (R9).

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { DockviewApi, GroupPanelPartInitParameters, IContentRenderer } from "dockview-core";
import { inTauri } from "./connection";
import { el } from "./panels";
import { isUrlDockParams, placement, samePlacement, URL_DOCK, type Placement } from "./urldock";

/** How often a dock checks where its slot is: moves that change no size fire no event. */
const FOLLOW_MS = 250;

const live = new Map<string, UrlDockPanel>();
let covered = false;
let dragging = false;
let follow: ReturnType<typeof setInterval> | null = null;

const report = (what: string) => (e: unknown) => console.warn(`dock ${what}:`, e);

class UrlDockPanel implements IContentRenderer {
  readonly element = el("div", "panel urldock");
  private bar = el("div", "urldock-bar");
  private address = el("span", "urldock-url");
  private popButton = el("button", undefined, "Pop out");
  private slot = el("div", "urldock-slot");
  private id = "";
  private url = "";
  private visible = true;
  private popped = false;
  private ready = false;
  private last: Placement | null = null;
  private api: GroupPanelPartInitParameters["api"] | null = null;

  constructor() {
    const remove = el("button", undefined, "Remove");
    remove.title = "Take this dock off the desk";
    remove.onclick = () => {
      const panel = this.api && this.containerApi?.getPanel(this.api.id);
      if (panel) this.containerApi!.removePanel(panel);
    };
    this.popButton.onclick = () => this.togglePopped();
    this.bar.append(this.address, this.popButton, remove);
    this.element.append(this.bar, this.slot);
  }

  private containerApi: DockviewApi | null = null;

  init(params: GroupPanelPartInitParameters): void {
    this.api = params.api;
    this.containerApi = params.containerApi;
    this.id = params.api.id;
    const p = params.params;
    if (!isUrlDockParams(p)) {
      this.slot.textContent = "This dock has no web address.";
      return;
    }
    this.url = p.url;
    this.address.textContent = p.url;
    this.address.title = p.url;
    if (!inTauri()) {
      this.slot.textContent = "URL docks open in the desk app.";
      this.popButton.disabled = true;
      return;
    }
    this.visible = params.api.isVisible;
    params.api.onDidVisibilityChange((e) => {
      this.visible = e.isVisible;
      this.place();
    });
    new ResizeObserver(() => this.place()).observe(this.slot);
    live.set(this.id, this);
    startFollowing();
    void this.open();
  }

  private async open(): Promise<void> {
    try {
      await invoke("dock_open", { id: this.id, url: this.url });
      this.setPopped(await invoke<boolean>("dock_popped", { id: this.id }));
      this.ready = true;
      this.place(true);
    } catch (e) {
      this.slot.textContent = `Couldn't open ${this.url}: ${e}`;
    }
  }

  private togglePopped(): void {
    if (!this.ready) return;
    if (this.popped) {
      invoke("dock_redock", { id: this.id }).catch(report("redock"));
    } else {
      invoke("dock_popout", { id: this.id, title: this.api?.title ?? "" }).catch(report("popout"));
    }
  }

  setPopped(popped: boolean): void {
    this.popped = popped;
    this.popButton.textContent = popped ? "Dock back" : "Pop out";
    this.slot.classList.toggle("popped", popped);
    this.slot.textContent = popped ? "In its own window. Close that window, or press Dock back, to put it here again." : "";
    this.place(true);
  }

  /** Tells the shell where the slot is, if that changed. */
  place(force = false): void {
    if (!this.ready) return;
    const r = this.slot.isConnected ? this.slot.getBoundingClientRect() : null;
    const p = placement(r, { hidden: !this.visible, popped: this.popped, covered, dragging });
    if (!force && samePlacement(this.last, p)) return;
    this.last = p;
    invoke("dock_place", { id: this.id, ...p }).catch(report("place"));
  }

  dispose(): void {
    if (live.get(this.id) === this) live.delete(this.id);
    // Hidden, not closed: a layout being shown again makes this panel anew with the same dock,
    // which keeps running. `keepDocks` closes the ones that are really gone.
    if (this.ready && !this.popped) invoke("dock_place", { id: this.id, x: 0, y: 0, w: 0, h: 0, show: false }).catch(report("hide"));
    if (live.size === 0 && follow) {
      clearInterval(follow);
      follow = null;
    }
  }
}

function startFollowing(): void {
  follow ??= setInterval(() => placeDocks(), FOLLOW_MS);
}

/** Puts every dock over its panel again (after a layout change, say). */
export function placeDocks(force = false): void {
  for (const d of live.values()) d.place(force);
}

export function createUrlDock(): IContentRenderer {
  return new UrlDockPanel();
}

/** Hides every docked dock while a dialog is over the desk, and puts them back after. */
export function coverDocks(on: boolean): void {
  if (covered === on) return;
  covered = on;
  placeDocks();
}

/** Closes the shell's docks that `api`'s layout no longer has. */
export function keepDocks(api: DockviewApi): void {
  if (!inTauri()) return;
  const keep = api.panels.filter((p) => p.api.component === URL_DOCK).map((p) => p.id);
  invoke("dock_keep", { keep }).catch(report("keep"));
}

/** Once, at start: follows drags and window resizes, and the shell's pop-outs and re-docks. */
export function wireDocks(): void {
  if (!inTauri()) return;
  document.addEventListener("dragstart", () => { dragging = true; placeDocks(); }, true);
  // A drop that moves the dragged tab takes its element out of the page, so `dragend` may never
  // reach the document: `drop` ends it too, and so does the first move with no button held
  // (WebKitGTK sends moves with the button down as a drag starts).
  const dragDone = (e: Event) => {
    if (!dragging || (e.type === "mousemove" && (e as MouseEvent).buttons !== 0)) return;
    dragging = false;
    setTimeout(() => placeDocks(), 50);
  };
  for (const t of ["dragend", "drop", "mousemove", "pointerdown"]) document.addEventListener(t, dragDone, true);
  window.addEventListener("resize", () => placeDocks());
  void listen<{ id: string; popped: boolean }>("dock-state", (e) => live.get(e.payload.id)?.setPopped(e.payload.popped));
}
