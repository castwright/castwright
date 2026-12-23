// SPDX-License-Identifier: AGPL-3.0-or-later
// Shared by every overlay page (#222): options from the URL, the active theme, and a
// read-only connection to the engine's /ws that comes back by itself.
"use strict";

(function () {
  const params = new URLSearchParams(location.search);
  const token = params.get("token") || "";
  const withToken = (path, extra) => {
    const q = new URLSearchParams(extra || {});
    if (token) q.set("token", token);
    const s = q.toString();
    return s ? `${path}?${s}` : path;
  };

  // The active theme goes last, so a theme's own css can restyle the page (hide the
  // footnote, say). `themes.active` swaps it for the new look.
  let themeLink = null;
  let themeRev = 0;
  function loadTheme() {
    const link = document.createElement("link");
    link.rel = "stylesheet";
    link.href = withToken("/themes/active.css", themeRev ? { v: String(themeRev) } : null);
    themeRev += 1;
    const old = themeLink;
    // Drop the old look only once the new one is in, so nothing flashes unstyled.
    link.addEventListener("load", () => old && old.remove());
    link.addEventListener("error", () => old && link.remove());
    document.head.appendChild(link);
    themeLink = link;
  }

  /// An option: its value from the URL, else `def`. `kind` is "int", "flag" or "text".
  function option(name, def, kind) {
    const raw = params.get(name);
    if (raw === null) return def;
    if (kind === "int") {
      const n = parseInt(raw, 10);
      return Number.isFinite(n) ? n : def;
    }
    if (kind === "flag") return !["off", "0", "false"].includes(raw);
    return raw;
  }

  /// Connects to /ws and calls `on[event](data)` for each event, `hello` included. Comes
  /// back after a drop, a second later at first and at most every ten seconds.
  /// `opts.messages`: ask for viewers' message text (the overlay token leaves it out
  /// otherwise).
  /// `opts.open(call)`: runs each time the connection comes up. `call(method, params)` sends a
  /// request and resolves with its `result` (rejects with its `error`); a page uses it for
  /// what `hello` doesn't carry, such as `data.watch`.
  function connect(on, opts) {
    let wait = 1000;
    const extra = opts && opts.messages ? { messages: "1" } : null;
    const open = () => {
      const scheme = location.protocol === "https:" ? "wss:" : "ws:";
      const ws = new WebSocket(`${scheme}//${location.host}${withToken("/ws", extra)}`);
      const pending = new Map();
      let nextId = 1;
      const call = (method, params) => new Promise((resolve, reject) => {
        const id = nextId++;
        pending.set(id, { resolve, reject });
        ws.send(JSON.stringify({ id, method, params: params || {} }));
      });
      ws.addEventListener("open", () => {
        wait = 1000;
        if (opts && opts.open) opts.open(call);
      });
      ws.addEventListener("message", (m) => {
        let msg;
        try { msg = JSON.parse(m.data); } catch (_) { return; }
        if (msg.id !== undefined && pending.has(msg.id)) {
          const p = pending.get(msg.id);
          pending.delete(msg.id);
          if (msg.error) p.reject(msg.error); else p.resolve(msg.result);
          return;
        }
        if (msg.event === "themes.active") loadTheme();
        const f = msg.event && on[msg.event];
        if (f) f(msg.data || {});
      });
      ws.addEventListener("close", () => {
        for (const p of pending.values()) p.reject({ message: "connection closed" });
        pending.clear();
        setTimeout(open, wait);
        wait = Math.min(wait * 2, 10000);
      });
    };
    open();
  }

  /// Moves `el`'s children to their new places smoothly (FLIP): call `flip(el)` before the
  /// DOM changes and the function it returns after.
  function flip(el) {
    const before = new Map();
    for (const c of el.children) before.set(c.dataset.key, c.getBoundingClientRect().top);
    return () => {
      for (const c of el.children) {
        const was = before.get(c.dataset.key);
        if (was === undefined) {
          c.classList.add("cw-enter");
          c.addEventListener("animationend", () => c.classList.remove("cw-enter"), { once: true });
          continue;
        }
        const dy = was - c.getBoundingClientRect().top;
        if (!dy) continue;
        c.style.transition = "none";
        c.style.transform = `translateY(${dy}px)`;
        // Read layout so the jump lands before the slide starts.
        void c.offsetHeight;
        c.style.transition = "";
        c.style.transform = "";
      }
    };
  }

  /// A small Twitch or YouTube badge (svg), coloured by `.cw-badge-<platform>`.
  function badge(platform) {
    const ns = "http://www.w3.org/2000/svg";
    const svg = document.createElementNS(ns, "svg");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("aria-hidden", "true");
    svg.classList.add("cw-badge", `cw-badge-${platform}`);
    const path = document.createElementNS(ns, "path");
    path.setAttribute("d", platform === "youtube"
      // A rounded screen with a play mark.
      ? "M4 5h16a3 3 0 0 1 3 3v8a3 3 0 0 1-3 3H4a3 3 0 0 1-3-3V8a3 3 0 0 1 3-3zm6 4v6l5-3z"
      // A speech bubble with two bars.
      : "M4 2h17v12l-5 5h-4l-3 3H7v-3H2V5zm6 5v6h2V7zm5 0v6h2V7z");
    path.setAttribute("fill-rule", "evenodd");
    svg.appendChild(path);
    return svg;
  }

  window.Castwright = { option, connect, flip, badge, url: (path, extra) => withToken(path, extra) };
  loadTheme();
})();
