// SPDX-License-Identifier: AGPL-3.0-or-later
// The gifter leaderboard (#222): top gifters across Twitch gifted subs and YouTube gifted
// memberships. Options (checked by the engine, listed at GET /overlays): limit, period
// (session | all), title, badges, footnote.
//
// The engine sends both boards in `hello` and again in every `stream.totals`, so a removed
// user (`stream.removed`) leaves the board with the totals that follow. Test gifts
// (`stream-events.test`) never reach the engine's boards; this page adds them itself so
// they can be tried on air, until it's reloaded.
"use strict";

(function () {
  const { option, connect, flip } = window.Castwright;
  const limit = Math.min(Math.max(option("limit", 5, "int"), 1), 20);
  const period = option("period", "session") === "all" ? "all" : "session";
  const title = option("title", "Top gifters", "text");
  const badges = option("badges", true, "flag");
  const footnote = option("footnote", true, "flag");

  const root = document.querySelector(".cw-leaderboard");
  const heading = root.querySelector(".cw-heading");
  const list = root.querySelector(".cw-rows");
  const note = root.querySelector(".cw-footnote");
  heading.textContent = title;
  heading.hidden = !title;
  root.classList.add(`cw-period-${period}`);

  let boards = { session: [], all: [] };
  /// Test gifts by event id: {platform, display, count}.
  const tests = new Map();
  let shown = null;

  const GIFTS = new Set(["gift", "member_gift"]);
  const count = (e) => (e.amount && typeof e.amount.count === "number" ? e.amount.count : 1);

  function addTest(e) {
    if (!e.test || !GIFTS.has(e.kind) || tests.has(e.id)) return;
    const u = e.user || {};
    tests.set(e.id, {
      platform: e.platform,
      display: u.anonymous ? "Anonymous" : u.display || u.login || "Anonymous",
      count: count(e),
    });
  }

  function takeTotals(d) {
    boards = { session: d.leaderboard || [], all: d.all_time || [] };
  }

  /// The rows to show, each with a key that stays put while its gifter does.
  function rows() {
    const out = [];
    let anon = 0;
    for (const g of boards[period]) {
      const id = g.anonymous ? `anon-${anon++}` : g.user_id || g.display.toLowerCase();
      out.push({ key: `${g.platform}:${id}`, platform: g.platform, display: g.display, count: g.count });
    }
    // Test gifts add up per name, beside the real rows.
    const t = new Map();
    for (const g of tests.values()) {
      const key = `test:${g.platform}:${g.display.toLowerCase()}`;
      const row = t.get(key) || { key, platform: g.platform, display: g.display, count: 0 };
      row.count += g.count;
      t.set(key, row);
    }
    out.push(...t.values());
    // Stable: ties keep the engine's order, then the test rows'.
    out.sort((a, b) => b.count - a.count);
    return out.slice(0, limit);
  }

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

  function render() {
    const want = rows();
    const sig = JSON.stringify(want.map((r) => [r.key, r.display, r.count]));
    // Nothing changed: leave the page alone, so the browser source doesn't repaint.
    if (sig === shown) return;
    shown = sig;

    const done = flip(list);
    const old = new Map([...list.children].map((li) => [li.dataset.key, li]));
    const frag = document.createDocumentFragment();
    want.forEach((r, i) => {
      let li = old.get(r.key);
      if (!li) {
        li = document.createElement("li");
        li.dataset.key = r.key;
        li.className = `cw-row cw-${r.platform}`;
        if (badges && (r.platform === "twitch" || r.platform === "youtube")) li.appendChild(badge(r.platform));
        for (const c of ["cw-rank", "cw-name", "cw-count"]) {
          const s = document.createElement("span");
          s.className = c;
          li.appendChild(s);
        }
      }
      li.querySelector(".cw-rank").textContent = String(i + 1);
      li.querySelector(".cw-name").textContent = r.display;
      li.querySelector(".cw-count").textContent = String(r.count);
      frag.appendChild(li);
    });
    list.replaceChildren(frag);
    done();

    root.hidden = want.length === 0;
    note.hidden = !(footnote && period === "all" && want.some((r) => r.platform === "youtube"));
  }

  connect({
    hello(d) {
      const s = d.stream_events;
      if (!s) return;
      takeTotals(s);
      for (const e of s.events || []) addTest(e);
      render();
    },
    "stream.totals"(d) {
      takeTotals(d);
      render();
    },
    "stream.event"(e) {
      addTest(e);
      if (e.test) render();
    },
    "stream.removed"(d) {
      // The engine's boards follow in `stream.totals`; test rows are ours to drop.
      let changed = false;
      for (const id of d.hidden || []) changed = tests.delete(id) || changed;
      if (changed) render();
    },
  });
})();
