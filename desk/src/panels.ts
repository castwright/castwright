// SPDX-License-Identifier: AGPL-3.0-or-later
// The built-in panels (§2.14): program preview, scenes, mixer, sources, destinations, stats.
// Each one is a dockview content renderer that redraws from the engine's state when the part
// it shows changes.

import type { GroupPanelPartInitParameters, IContentRenderer } from "dockview-core";
import type { Change, Engine, Unit } from "./engine";
import { clock, dbToPct, previewWidth, unitMeta, volDb, type Role } from "./format";
import type { PanelId } from "./layout";
import { SceneEditorPanel } from "./editor/editor";

export const el = <K extends keyof HTMLElementTagNameMap>(tag: K, cls?: string, text?: string): HTMLElementTagNameMap[K] => {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (text !== undefined) e.textContent = text;
  return e;
};

const FADE_MS = 300;
const PREVIEW_FPS = 10;

abstract class Panel implements IContentRenderer {
  readonly element = el("div", "panel");
  private off: (() => void) | null = null;
  constructor(protected engine: Engine, private redrawOn: Change[]) {}

  init(params: GroupPanelPartInitParameters): void {
    this.off = this.engine.on((c) => {
      if (c === "all" || c === "phase" || this.redrawOn.includes(c)) this.render(c);
    });
    this.mount(params);
    this.render("all");
  }

  protected mount(_params: GroupPanelPartInitParameters): void {}
  protected abstract render(c: Change): void;

  dispose(): void {
    this.off?.();
  }
}

// ---- program preview ----

class PreviewPanel extends Panel {
  private img = el("img", "preview-img");
  private note = el("div", "preview-note", "Connecting…");
  private badge = el("div", "preview-badge");
  private visible = true;
  private width = 640;
  private retry: ReturnType<typeof setTimeout> | null = null;
  private observer: ResizeObserver | null = null;

  constructor(engine: Engine) {
    super(engine, ["live"]);
    this.element.classList.add("preview");
    this.img.alt = "Program";
    this.img.onload = () => { this.note.hidden = true; };
    this.img.onerror = () => {
      if (!this.img.getAttribute("src")) return;
      this.note.textContent = "No picture from the engine. Trying again…";
      this.note.hidden = false;
      this.img.removeAttribute("src");
      this.retry = setTimeout(() => { this.retry = null; this.play(); }, 3000);
    };
    this.element.append(this.img, this.badge, this.note);
  }

  protected override mount(params: GroupPanelPartInitParameters): void {
    this.visible = params.api.isVisible;
    params.api.onDidVisibilityChange((e) => {
      this.visible = e.isVisible;
      this.play();
    });
    this.observer = new ResizeObserver(() => {
      const w = previewWidth(this.element.clientWidth, devicePixelRatio || 1);
      if (w !== this.width) {
        this.width = w;
        this.play();
      }
    });
    this.observer.observe(this.element);
  }

  /** (Re)starts the stream at the panel's size, or stops it while hidden or offline: a
   * hidden tab shouldn't cost the engine JPEG encodes. */
  private play(): void {
    if (this.retry) { clearTimeout(this.retry); this.retry = null; }
    const want = this.visible && this.engine.phase === "open"
      ? this.engine.href("/preview", { fps: PREVIEW_FPS, width: this.width })
      : "";
    if (want === (this.img.getAttribute("src") ?? "")) return;
    if (want) this.img.src = want;
    else this.img.removeAttribute("src");
  }

  protected render(c: Change): void {
    if (c === "phase" || c === "all") {
      this.note.textContent = this.engine.phase === "open" ? "Waiting for the program…" : "Not connected";
      this.note.hidden = false;
      this.play();
    }
    const live = !!this.engine.state.live?.live;
    this.badge.textContent = live ? "LIVE" : "PROGRAM";
    this.badge.classList.toggle("on", live);
  }

  override dispose(): void {
    super.dispose();
    this.observer?.disconnect();
    if (this.retry) clearTimeout(this.retry);
    this.img.removeAttribute("src");
  }
}

// ---- scenes ----

class ScenesPanel extends Panel {
  private transition: "cut" | "fade" = (localStorage.getItem("castwright-transition") as "cut" | "fade") || "cut";
  private pending: string | null = null;
  private bar = el("div", "seg");
  private list = el("div", "scenes");
  private error = el("div", "error");

  constructor(engine: Engine) {
    super(engine, ["program"]);
    for (const t of ["cut", "fade"] as const) {
      const b = el("button", undefined, t === "cut" ? "Cut" : "Fade");
      b.dataset.t = t;
      b.onclick = () => {
        this.transition = t;
        localStorage.setItem("castwright-transition", t);
        this.render();
      };
      this.bar.append(b);
    }
    this.error.hidden = true;
    this.element.append(this.bar, this.list, this.error);
  }

  protected render(): void {
    for (const b of this.bar.children) (b as HTMLElement).classList.toggle("on", (b as HTMLElement).dataset.t === this.transition);
    const p = this.engine.state.program;
    if (!p) { this.list.replaceChildren(el("div", "empty", "No program running.")); return; }
    this.list.replaceChildren(...p.scenes.map((id) => {
      const b = el("button", "scene");
      b.classList.toggle("pgm", id === p.scene);
      b.classList.toggle("pending", id === this.pending && id !== p.scene);
      b.append(el("span", "tag", "PGM"), el("span", "name", this.engine.sceneName(id)));
      b.onclick = () => this.switchTo(id);
      return b;
    }));
  }

  private async switchTo(id: string): Promise<void> {
    const p = this.engine.state.program;
    if (!p || id === p.scene) return;
    this.pending = id;
    this.error.hidden = true;
    this.render();
    try {
      const params = this.transition === "fade" ? { scene: id, transition: "fade", duration_ms: FADE_MS } : { scene: id };
      const r = await this.engine.call<{ scene: string }>("program.switch", params);
      p.scene = r.scene;
    } catch (err) {
      this.error.textContent = `Couldn't switch: ${(err as Error).message}`;
      this.error.hidden = false;
    }
    this.pending = null;
    this.render();
  }
}

// ---- mixer ----

class MixerPanel extends Panel {
  private timers: Record<string, ReturnType<typeof setTimeout>> = {};

  constructor(engine: Engine) {
    super(engine, ["audio", "meters"]);
    this.element.classList.add("mixer");
  }

  protected render(c: Change): void {
    if (c === "meters") return this.meters();
    const strips = this.engine.state.audio?.strips ?? [];
    if (!strips.length) { this.element.replaceChildren(el("div", "empty", "No audio sources in this show.")); return; }
    // Don't rebuild a strip under a fader being dragged: it would drop the drag.
    if (this.element.querySelector("input:active")) return this.meters();
    this.element.replaceChildren(...strips.map((s) => {
      const row = el("div", "strip");
      row.dataset.source = s.source;
      const name = this.engine.unitName(s.source);
      const mute = el("button", "mute" + (s.mute ? " on" : ""), s.mute ? "Muted" : "Mute");
      mute.setAttribute("aria-pressed", String(s.mute));
      mute.onclick = () => this.engine.call("audio.set", { source: s.source, mute: !s.mute }).catch(() => {});
      const meter = el("div", "meter");
      meter.append(el("div", "lvl"));
      const slider = el("input");
      slider.type = "range"; slider.min = "0"; slider.max = "2"; slider.step = "0.01";
      slider.value = String(s.volume);
      slider.setAttribute("aria-label", `${name} volume`);
      const db = el("span", "db num", volDb(s.volume));
      slider.oninput = () => {
        db.textContent = volDb(+slider.value);
        clearTimeout(this.timers[s.source]);
        this.timers[s.source] = setTimeout(
          () => this.engine.call("audio.set", { source: s.source, volume: +slider.value }).catch(() => {}), 60);
      };
      const vol = el("label", "vol");
      vol.append(slider, db);
      row.append(el("div", "name", name), mute, meter, vol);
      return row;
    }));
    this.meters();
  }

  private meters(): void {
    for (const row of this.element.querySelectorAll<HTMLElement>(".strip")) {
      const lvl = row.querySelector<HTMLElement>(".lvl")!;
      const pct = dbToPct(this.engine.state.meters[row.dataset.source!]);
      lvl.style.width = pct + "%";
      lvl.style.setProperty("--w", pct ? 10000 / pct + "%" : "100%");
    }
  }
}

// ---- health: sources and destinations ----

function pill(u: Unit | undefined): HTMLElement {
  if (!u) return el("span", "pill", "off air");
  const label: Record<string, string> = { live: "live", starting: "starting", stalled: "stalled", offline: "offline", stopped: "stopped" };
  return el("span", "pill " + u.state, label[u.state] ?? u.state);
}

class HealthPanel extends Panel {
  constructor(engine: Engine, private which: "sources" | "destinations") {
    super(engine, ["status", "live"]);
  }

  protected render(): void {
    const { catalog, status } = this.engine.state;
    const units = status?.units ?? {};
    const of = (role: Role) => catalog.units.filter((u) => u.role === role).map((u) => ({ name: u.name, unit: units[u.id], role }));
    let list = of("source"), empty = "No sources configured.";
    if (this.which === "destinations") {
      list = [...of("output"), ...of("recording")];
      // Encoders only exist while live; show them above the destinations then.
      for (const e of of("encoder")) if (e.unit) list.unshift(e);
      empty = "No destinations configured.";
    }
    if (!list.length) { this.element.replaceChildren(el("div", "empty", empty)); return; }
    this.element.replaceChildren(...list.map(({ name, unit, role }) => {
      const r = el("div", "row");
      r.append(el("div", "name", name), pill(unit), el("div", "meta num", unitMeta(unit, role)));
      if (unit?.reason) r.title = unit.reason;
      return r;
    }));
  }
}

// ---- stats ----

class StatsPanel extends Panel {
  private tick: ReturnType<typeof setInterval>;

  constructor(engine: Engine) {
    super(engine, ["status", "live"]);
    this.element.classList.add("stats");
    this.tick = setInterval(() => this.render(), 1000);
  }

  protected render(): void {
    const { status, live } = this.engine.state;
    const st = status?.stats ?? {};
    const pgm = status?.units?.program;
    const now = Date.now() / 1000;
    const rows: [string, string][] = [
      ["On air", live?.live && live.since_unix ? clock(now - live.since_unix) : "off air"],
      ["Recording", live?.recording_since_unix ? clock(now - live.recording_since_unix) : "not recording"],
      ["Program", pgm?.fps ? `${pgm.fps.toFixed(0)} fps` : "—"],
      ["CPU", st.cpu_percent !== undefined ? `${Math.round(st.cpu_percent)} %` : "—"],
    ];
    const box = el("dl");
    for (const [k, v] of rows) box.append(el("dt", undefined, k), el("dd", "num", v));
    const parts: Node[] = [box];
    if (st.vram_total_mib && st.vram_used_mib !== undefined) {
      const used = st.vram_used_mib / st.vram_total_mib, own = (st.vram_own_mib ?? 0) / st.vram_total_mib;
      const g = el("div", "gauge" + (used > 0.85 ? " hot" : ""));
      const fill = el("div", "fill"), mine = el("div", "own");
      fill.style.width = used * 100 + "%";
      mine.style.width = own * 100 + "%";
      g.append(fill, mine, el("span", "txt", `GPU memory ${(st.vram_used_mib / 1024).toFixed(1)} / ${(st.vram_total_mib / 1024).toFixed(1)} GB`));
      parts.push(g);
    }
    this.element.replaceChildren(...parts);
  }

  override dispose(): void {
    super.dispose();
    clearInterval(this.tick);
  }
}

export function createPanel(name: string, engine: Engine): IContentRenderer {
  switch (name as PanelId) {
    case "preview": return new PreviewPanel(engine);
    case "scenes": return new ScenesPanel(engine);
    case "mixer": return new MixerPanel(engine);
    case "sources": return new HealthPanel(engine, "sources");
    case "destinations": return new HealthPanel(engine, "destinations");
    case "stats": return new StatsPanel(engine);
    case "editor": return new SceneEditorPanel(engine);
  }
  const unknown = el("div", "panel empty", `Unknown panel “${name}”.`);
  return { element: unknown, init() {} };
}
