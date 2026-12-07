// SPDX-License-Identifier: AGPL-3.0-or-later
// The goal bar (#224): one goal's progress across both platforms. Options (checked by the
// engine, listed at GET /overlays): id, title, numbers (count | percent | both | none).
//
// The engine sends every goal in `hello` and again in each `goals` event. A test event
// (`stream-events.test`) never moves the engine's number; the engine says what it would have
// added (`goals.test`), and this page adds that on top until the goal starts over or the page
// is reloaded. Removals don't move a goal back (the money was real), so there's nothing to
// undo here.
"use strict";

(function () {
  const { option, connect } = window.Castwright;
  const wantId = option("id", "", "text");
  const title = option("title", "", "text");
  const numbers = ["count", "percent", "both", "none"].includes(option("numbers", "count"))
    ? option("numbers", "count")
    : "count";

  const root = document.querySelector(".cw-goal");
  const label = root.querySelector(".cw-goal-label");
  const nums = root.querySelector(".cw-goal-numbers");
  const track = root.querySelector(".cw-goal-track");
  const fill = root.querySelector(".cw-goal-fill");

  let goals = [];
  /// What test events added, per goal id: {started, add}.
  const tests = new Map();
  let shown = null;
  let wasDone = null;

  const pick = () => (wantId ? goals.find((g) => g.id === wantId) : goals[0]) || null;

  function amount(n, unit) {
    if (unit === "usd_cents") {
      const dollars = n / 100;
      return "$" + dollars.toLocaleString("en-US", {
        minimumFractionDigits: n % 100 ? 2 : 0,
        maximumFractionDigits: 2,
      });
    }
    return n.toLocaleString("en-US");
  }

  function render() {
    const g = pick();
    if (!g) {
      root.hidden = true;
      shown = null;
      return;
    }
    const t = tests.get(g.id);
    const extra = t && t.started === g.started_ms ? t.add : 0;
    const progress = g.progress + extra;
    const frac = Math.min(progress / g.target, 1);
    const pct = Math.floor(frac * 100);
    const text = title || g.label || "";
    let n = "";
    if (numbers === "count" || numbers === "both") n = `${amount(progress, g.unit)} / ${amount(g.target, g.unit)}`;
    if (numbers === "percent") n = `${pct}%`;
    if (numbers === "both") n += ` · ${pct}%`;

    const sig = JSON.stringify([text, n, frac]);
    // Nothing changed: leave the page alone, so the browser source doesn't repaint.
    if (sig === shown) return;
    shown = sig;

    label.textContent = text;
    label.hidden = !text;
    nums.textContent = n;
    nums.hidden = !n;
    fill.style.transform = `scaleX(${frac})`;
    track.setAttribute("aria-valuemax", String(g.target));
    track.setAttribute("aria-valuenow", String(Math.min(progress, g.target)));
    const done = progress >= g.target;
    // Glow when it's reached while we watch, not on load.
    if (done && wasDone === false) {
      root.classList.remove("cw-goal-done");
      void root.offsetWidth;
    }
    root.classList.toggle("cw-goal-done", done);
    wasDone = done;
    root.hidden = false;
  }

  function take(d) {
    goals = (d && d.goals) || [];
    // A goal that started over drops what tests added before.
    for (const [id, t] of tests) {
      const g = goals.find((x) => x.id === id);
      if (!g || g.started_ms !== t.started) tests.delete(id);
    }
    render();
  }

  connect({
    hello(d) {
      take(d.goals);
    },
    goals(d) {
      take(d);
    },
    "goals.test"(d) {
      for (const [id, add] of Object.entries(d.add || {})) {
        const g = goals.find((x) => x.id === id);
        if (!g) continue;
        const t = tests.get(id);
        const base = t && t.started === g.started_ms ? t.add : 0;
        tests.set(id, { started: g.started_ms, add: base + add });
      }
      render();
    },
  });
})();
