// SPDX-License-Identifier: AGPL-3.0-or-later
// The counter strip (#225): viewers per platform and the total, with platform badges, on one
// strip. Options (checked by the engine, listed at GET /overlays): platforms, total, badges,
// labels, title.
//
// The numbers are the data channel's `viewers.twitch`, `viewers.youtube` and `viewers.total`
// (#218, #220), read with `data.watch`. The overlay token only sees keys that may go on air,
// and `viewers.*` doesn't by default: add it to `[data] on_air` to show this strip. A
// platform that isn't live has `null` and drops off the strip; with none, the strip hides.
"use strict";

(function () {
  const { option, connect, badge } = window.Castwright;
  const NAMES = { twitch: "Twitch", youtube: "YouTube" };

  const picked = option("platforms", "twitch,youtube", "text")
    .split(",").map((s) => s.trim()).filter((s) => NAMES[s]);
  const platforms = picked.length ? [...new Set(picked)] : ["twitch", "youtube"];
  const total = option("total", true, "flag");
  const badges = option("badges", true, "flag");
  const labels = option("labels", false, "flag");
  const title = option("title", "", "text");

  const root = document.querySelector(".cw-counters");
  const head = root.querySelector(".cw-counters-title");
  const list = root.querySelector(".cw-counters-list");
  head.textContent = title;
  head.hidden = !title;

  /// The `viewers.*` values, by key.
  const values = new Map();
  let shown = null;

  const count = (key) => {
    const v = values.get(key);
    return typeof v === "number" && Number.isFinite(v) ? v : null;
  };

  /// The rows to show: each live platform asked for, then the total.
  function rows() {
    const out = [];
    for (const p of platforms) {
      const n = count(`viewers.${p}`);
      if (n !== null) out.push({ key: p, n });
    }
    if (total && out.length) {
      // The engine's total covers every live platform; with some left off the strip, add up
      // the ones shown instead, so the strip never disagrees with itself.
      const all = platforms.length === Object.keys(NAMES).length ? count("viewers.total") : null;
      out.push({ key: "total", n: all !== null ? all : out.reduce((a, r) => a + r.n, 0) });
    }
    return out;
  }

  function row(r) {
    const li = document.createElement("li");
    li.className = `cw-counter cw-counter-${r.key}`;
    li.dataset.key = r.key;
    if (r.key !== "total" && badges) li.appendChild(badge(r.key));
    if (r.key === "total" || labels || !badges) {
      const s = document.createElement("span");
      s.className = "cw-counter-name";
      s.textContent = r.key === "total" ? "Total" : NAMES[r.key];
      li.appendChild(s);
    }
    const v = document.createElement("span");
    v.className = "cw-counter-value";
    li.appendChild(v);
    return li;
  }

  function render() {
    const want = rows();
    const sig = JSON.stringify(want);
    // Nothing changed: leave the page alone, so the browser source doesn't repaint.
    if (sig === shown) return;
    shown = sig;
    const old = new Map([...list.children].map((li) => [li.dataset.key, li]));
    const els = want.map((r) => {
      const li = old.get(r.key) || row(r);
      const v = li.querySelector(".cw-counter-value");
      const text = r.n.toLocaleString("en-US");
      if (v.textContent !== text) v.textContent = text;
      return li;
    });
    // Only touch the list itself when rows come or go.
    if (els.length !== list.children.length || els.some((li, i) => list.children[i] !== li)) {
      list.replaceChildren(...els);
    }
    root.hidden = want.length === 0;
  }

  connect({
    "data.changed"(d) {
      if (!d.key || !d.key.startsWith("viewers.")) return;
      values.set(d.key, d.value);
      render();
    },
  }, {
    open(call) {
      call("data.watch", { keys: ["viewers.*"] }).then((r) => {
        values.clear();
        for (const [k, e] of Object.entries((r && r.values) || {})) values.set(k, e.value);
        render();
      }, () => {});
    },
  });
})();
