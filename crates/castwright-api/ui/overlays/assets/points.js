// SPDX-License-Identifier: AGPL-3.0-or-later
// The points leaderboard (#684): the viewers with the most points, Twitch and YouTube on one
// board. It wears the gifter leaderboard's look (leaderboard.css) and rows. Options (checked
// by the engine, listed at GET /overlays): limit, platform (both | twitch | youtube), title,
// badges, every.
//
// Balances change all stream long (a minute of watch points pays everyone at once), and the
// engine doesn't push them, so the page asks `points.leaderboard` every `every` seconds and
// only touches the page when a row changed. A linked pair (one viewer's Twitch and YouTube
// accounts sharing one wallet) is one row with both badges.
"use strict";

(function () {
  const { option, connect, flip, badge } = window.Castwright;
  const limit = Math.min(Math.max(option("limit", 5, "int"), 1), 20);
  const p = option("platform", "both");
  const platform = p === "twitch" || p === "youtube" ? p : null;
  const title = option("title", "", "text");
  const badges = option("badges", true, "flag");
  const every = Math.min(Math.max(option("every", 5, "int"), 2), 60) * 1000;

  const root = document.querySelector(".cw-leaderboard");
  const heading = root.querySelector(".cw-heading");
  const list = root.querySelector(".cw-rows");
  let shown = null;

  /// The heading: the option, else "Top <what the streamer calls them>".
  function setHeading(unit) {
    heading.textContent = title || `Top ${unit || "points"}`;
  }
  setHeading(null);

  function rows(board) {
    return (board || []).slice(0, limit).map((r) => ({
      key: `${r.platform}:${r.user_id}`,
      platforms: r.linked ? [r.platform, r.linked.platform] : [r.platform],
      display: r.name || r.login || (r.linked && r.linked.name) || "someone",
      balance: r.balance,
    }));
  }

  function render(want) {
    const sig = JSON.stringify(want.map((r) => [r.key, r.display, r.balance, r.platforms]));
    // Nothing changed: leave the page alone, so the browser source doesn't repaint.
    if (sig === shown) return;
    shown = sig;

    const done = flip(list);
    const old = new Map([...list.children].map((li) => [li.dataset.key, li]));
    const frag = document.createDocumentFragment();
    want.forEach((r, i) => {
      let li = old.get(r.key);
      if (!li || li.dataset.platforms !== r.platforms.join(",")) {
        li = document.createElement("li");
        li.dataset.key = r.key;
        li.dataset.platforms = r.platforms.join(",");
        li.className = `cw-row cw-${r.platforms[0]}${r.platforms.length > 1 ? " cw-linked" : ""}`;
        if (badges) for (const pl of r.platforms) li.appendChild(badge(pl));
        for (const c of ["cw-rank", "cw-name", "cw-count"]) {
          const s = document.createElement("span");
          s.className = c;
          li.appendChild(s);
        }
      }
      li.querySelector(".cw-rank").textContent = String(i + 1);
      li.querySelector(".cw-name").textContent = r.display;
      li.querySelector(".cw-count").textContent = r.balance.toLocaleString("en-US");
      frag.appendChild(li);
    });
    list.replaceChildren(frag);
    done();
    root.hidden = want.length === 0;
  }

  // One poll loop for the page's life; each connection swaps in its own `call`.
  let call = null;
  async function poll() {
    if (!call) return;
    const params = { limit };
    if (platform) params.platform = platform;
    try {
      const r = await call("points.leaderboard", params);
      setHeading(r.name);
      render(rows(r.leaderboard));
    } catch (_) {
      // Points off on this engine, or the connection dropped: try again next time.
    }
  }
  setInterval(poll, every);

  connect({}, {
    open(c) {
      call = c;
      poll();
    },
  });
})();
