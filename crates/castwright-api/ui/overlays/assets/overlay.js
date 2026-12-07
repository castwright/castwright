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
  function connect(on, opts) {
    let wait = 1000;
    const extra = opts && opts.messages ? { messages: "1" } : null;
    const open = () => {
      const scheme = location.protocol === "https:" ? "wss:" : "ws:";
      const ws = new WebSocket(`${scheme}//${location.host}${withToken("/ws", extra)}`);
      ws.addEventListener("open", () => { wait = 1000; });
      ws.addEventListener("message", (m) => {
        let msg;
        try { msg = JSON.parse(m.data); } catch (_) { return; }
        if (msg.event === "themes.active") loadTheme();
        const f = msg.event && on[msg.event];
        if (f) f(msg.data || {});
      });
      ws.addEventListener("close", () => {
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

  window.Castwright = { option, connect, flip, url: (path) => withToken(path) };
  loadTheme();
})();
