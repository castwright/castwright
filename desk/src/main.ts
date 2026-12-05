// SPDX-License-Identifier: AGPL-3.0-or-later
// Castwright desk (§2.14): a dockview desk of built-in panels over the engine's API.

import "dockview/dist/styles/dockview.css";
import "./style.css";
import { createDockview, type DockviewApi } from "dockview-core";
import { loadConnection, saveConnection } from "./connection";
import { Engine, parseConnection, type Connection, type Problem } from "./engine";
import { coverDocks, createUrlDock, keepDocks, placeDocks, wireDocks } from "./docks";
import { clock } from "./format";
import { restoreLayout } from "./layout";
import { LayoutSync } from "./layoutsync";
import { createPanel, el } from "./panels";
import { DeskThemes } from "./themes";
import { frame as themesFrame, openThemes } from "./themes/dialog";
import { defaultTitle, dockUrl, newDockId, URL_DOCK } from "./urldock";

const HOLD_MS = 1200;
const PREFLIGHT_EVERY_MS = 30_000;

const $ = <T extends HTMLElement = HTMLElement>(id: string) => document.getElementById(id) as T;

let engine: Engine | null = null;
let dock: DockviewApi | null = null;
let sync: LayoutSync | null = null;
// The remembered theme goes on before anything draws.
const themes = new DeskThemes(localStorage, (css) => {
  let style = document.getElementById("cw-theme");
  if (css === null) { style?.remove(); return; }
  if (!style) { style = el("style"); style.id = "cw-theme"; }
  style.textContent = css;
  document.head.append(style); // last, so it wins over the built-in look
});

// ---- the connect screen ----

function showConnect(message: string, current: Connection | null): void {
  const card = $("connect-card");
  const url = el("input");
  url.placeholder = "http://192.168.7.112:4466, or the link from castwright-engine control-url";
  url.value = current?.url ?? "";
  url.autocomplete = "off";
  const token = el("input");
  token.type = "password";
  token.placeholder = "API token (not needed if the link has one)";
  token.autocomplete = "off";
  const problem = el("div", "error");
  problem.hidden = true;
  const go = el("button", "primary", "Connect");
  go.onclick = async () => {
    const c = parseConnection(url.value, token.value || (url.value.trim() === current?.url ? current.token : ""));
    if (!c) { problem.textContent = "That isn't an engine address."; problem.hidden = false; return; }
    $("connect").hidden = true;
    start(c);
    // Connect even if it can't be kept (a locked keychain, say): it's only asked again next time.
    saveConnection(c).catch((err) => {
      $("live-error").textContent = `Connected, but couldn't save the engine for next time: ${(err as Error).message ?? err}`;
      $("live-error").hidden = false;
    });
  };
  for (const i of [url, token]) i.onkeydown = (e) => { if (e.key === "Enter") go.click(); };
  const help = el("p");
  help.append("On the engine machine, run ", el("code", undefined, "castwright-engine control-url"),
    " and paste the link it prints, or enter the address and the token.");
  card.replaceChildren(el("h1", undefined, message), help, url, token, problem, go);
  if (current) {
    const cancel = el("button", undefined, "Cancel");
    cancel.onclick = () => { $("connect").hidden = true; };
    card.append(cancel);
  }
  $("connect").hidden = false;
  url.focus();
}

// ---- top bar: connection, go live, preflight ----

let holdTimer: ReturnType<typeof setTimeout> | null = null;
let busy = false;

function renderConn(): void {
  const e = engine;
  const dot = $("conn");
  const phase = e?.phase ?? "connecting";
  dot.className = "conn " + (phase === "open" ? "up" : "down");
  $("conn-text").textContent = !e ? "not set up"
    : phase === "open" ? new URL(e.conn.url).host
    : phase === "unauthorized" ? "wrong token"
    : "reconnecting…";
}

function renderLive(): void {
  const hold = $<HTMLButtonElement>("hold");
  const l = engine?.state.live;
  hold.disabled = !l || engine?.phase !== "open" || busy;
  hold.classList.toggle("on", !!l?.live);
  if (busy) return;
  if (!l) {
    $("hold-label").textContent = "Go live";
    $("hold-hint").textContent = "no outputs";
  } else if (l.live) {
    $("hold-label").textContent = "LIVE " + clock(Date.now() / 1000 - (l.since_unix ?? 0));
    $("hold-hint").textContent = "hold to end";
    $("anyway").hidden = true;
  } else {
    $("hold-label").textContent = "Go live";
    $("hold-hint").textContent = "hold";
  }
  renderPreflight();
}

function renderPreflight(): void {
  const list = $("preflight");
  const problems: Problem[] = engine?.state.live?.live ? [] : (engine?.state.preflight?.problems ?? []);
  list.replaceChildren(...problems.map((p) => el("li", p.severity, p.message)));
  list.hidden = problems.length === 0;
}

async function checkPreflight(): Promise<void> {
  if (!engine || engine.phase !== "open" || engine.state.live?.live) return;
  try {
    engine.state.preflight = await engine.call("live.preflight");
    renderPreflight();
  } catch {
    // The next check tries again.
  }
}

async function setLive(goingLive: boolean, force: boolean): Promise<void> {
  if (!engine) return;
  busy = true;
  $("hold-label").textContent = goingLive ? "Starting…" : "Ending…";
  $("live-error").hidden = true;
  $("anyway").hidden = true;
  try {
    engine.state.live = await engine.call("live.set", { live: goingLive, force });
  } catch (err) {
    const msg = (err as Error).message;
    // A preflight refusal: its problems are listed already, so don't repeat them.
    const refused = msg.startsWith("Not going live");
    $("live-error").textContent = refused ? "Not going live until the problems are fixed."
      : (goingLive ? "Couldn't go live: " : "Couldn't end: ") + msg;
    $("live-error").hidden = false;
    $("anyway").hidden = !refused;
    if (refused) await checkPreflight();
  }
  busy = false;
  renderLive();
}

function wireHold(): void {
  const hold = $<HTMLButtonElement>("hold");
  hold.style.setProperty("--hold-ms", HOLD_MS + "ms");
  const start = (e: Event) => {
    if (hold.disabled || busy || holdTimer) return;
    e.preventDefault();
    hold.classList.add("holding");
    holdTimer = setTimeout(() => {
      holdTimer = null;
      hold.classList.remove("holding");
      void setLive(!engine?.state.live?.live, false);
    }, HOLD_MS);
  };
  const cancel = () => {
    if (!holdTimer) return;
    clearTimeout(holdTimer);
    holdTimer = null;
    hold.classList.remove("holding");
  };
  hold.addEventListener("pointerdown", start);
  for (const t of ["pointerup", "pointerleave", "pointercancel"]) hold.addEventListener(t, cancel);
  hold.addEventListener("contextmenu", (e) => e.preventDefault());
  hold.addEventListener("keydown", (e) => { if ((e.key === " " || e.key === "Enter") && !e.repeat) start(e); });
  hold.addEventListener("keyup", (e) => { if (e.key === " " || e.key === "Enter") cancel(); });
  $("anyway").addEventListener("click", () => { if (!busy) void setLive(true, true); });
  setInterval(() => { if (engine?.state.live?.live && !busy) renderLive(); }, 1000);
  setInterval(() => void checkPreflight(), PREFLIGHT_EVERY_MS);
}

// ---- URL docks ----

function showAddDock(): void {
  const api = dock;
  if (!api) return;
  const card = $("add-dock-card");
  const title = el("input");
  title.placeholder = "Title, like Chat (the page's host if left empty)";
  title.autocomplete = "off";
  const url = el("input");
  url.placeholder = "https://… (a chat, an alerts page, the benchhud controls)";
  url.autocomplete = "off";
  url.inputMode = "url";
  const problem = el("div", "error");
  problem.hidden = true;
  const add = el("button", "primary", "Add dock");
  add.onclick = () => {
    const u = dockUrl(url.value);
    if (!u) { problem.textContent = "That isn't a web address (http or https)."; problem.hidden = false; return; }
    $("add-dock").hidden = true;
    api.addPanel({ id: newDockId(), component: URL_DOCK, title: title.value.trim() || defaultTitle(u), params: { url: u }, position: { direction: "right" } });
  };
  const cancel = el("button", undefined, "Cancel");
  cancel.onclick = () => { $("add-dock").hidden = true; };
  for (const i of [title, url]) i.onkeydown = (e) => { if (e.key === "Enter") add.click(); if (e.key === "Escape") cancel.click(); };
  const help = el("p", undefined, "A web page in a panel of its own. It keeps running when you move it, pop it out or dock it back, and it's saved with this profile's layout.");
  const buttons = el("div", "buttons");
  buttons.append(add, cancel);
  card.replaceChildren(el("h1", undefined, "Add a URL dock"), help, title, url, problem, buttons);
  $("add-dock").hidden = false;
  url.focus();
}

/** Docks are native webviews drawn over the page, so they'd sit on top of any dialog: hide them
 * while one is open. */
function watchDialogs(): void {
  const dialogs = [$("connect"), $("add-dock"), themesFrame().overlay];
  const check = () => coverDocks(dialogs.some((d) => !d.hidden));
  const watcher = new MutationObserver(check);
  for (const d of dialogs) watcher.observe(d, { attributes: true, attributeFilter: ["hidden"] });
  check();
}

// ---- the dock ----

function buildDock(e: Engine): void {
  const host = $("dock");
  dock?.dispose();
  host.replaceChildren();
  const api = createDockview(host, {
    createComponent: (o) => (o.name === URL_DOCK ? createUrlDock() : createPanel(o.name, e)),
    className: "dockview-theme-castwright",
  });
  dock = api;
  sync?.dispose();
  // A shown layout may have dropped docks (a profile switch, another desk's change): close them
  // once the new panels are made, so the ones that stayed keep running.
  let keep: ReturnType<typeof setTimeout> | null = null;
  const keepSoon = () => { keep ??= setTimeout(() => { keep = null; if (dock === api) keepDocks(api); }, 0); };
  const s = new LayoutSync({ toJSON: () => api.toJSON(), show: (l) => { restoreLayout(api, l); keepSoon(); } }, e, localStorage, e.conn.url);
  sync = s;
  s.showLocal();
  api.onDidRemovePanel(() => keepSoon());
  api.onDidLayoutChange(() => { s.changed(); placeDocks(); });
  e.on((c) => {
    if (c === "all" || c === "profile") void s.load(e.state.profile);
    if (c === "layout") void s.changedElsewhere(e.state.layoutChanged);
  });
}

function start(c: Connection): void {
  engine?.stop();
  const e = new Engine(c);
  engine = e;
  e.on((change) => {
    if (change === "phase") {
      renderConn();
      if (e.phase === "unauthorized") showConnect("That token didn't work", e.conn);
    }
    if (change === "all") void checkPreflight();
    if (change === "all" || change === "themes") void themes.refresh(e);
    if (change === "all" || change === "live" || change === "phase") renderLive();
    if (change === "preflight") renderPreflight();
  });
  buildDock(e);
  renderConn();
  renderLive();
  e.start();
}

async function boot(): Promise<void> {
  wireHold();
  wireDocks();
  watchDialogs();
  $("add-dock-button").onclick = () => showAddDock();
  $("settings").onclick = () => showConnect("Engine", engine?.conn ?? null);
  $("theme").onclick = () => openThemes(themes, engine?.phase === "open" ? engine : null);
  $("reset").onclick = () => void sync?.reset();
  renderConn();
  renderLive();
  const c = await loadConnection().catch(() => null);
  if (c) start(c);
  else showConnect("Connect to an engine", null);
}

void boot();
