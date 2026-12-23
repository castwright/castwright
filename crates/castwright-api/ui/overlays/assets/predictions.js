// SPDX-License-Identifier: AGPL-3.0-or-later
// "Will it live?" (#686): the bench's prediction, paid in viewer points. The question, the
// points on yes and no, how many bet each way, then whether bets are locked, then the result,
// which stays up `hold` seconds and hides. Options (checked by the engine, listed at
// GET /overlays): hold (seconds the result stays up), numbers (points | percent | both),
// bettors (how many bet each way), device (the job's device under the question).
//
// The prediction comes in `hello` (under `predictions`, what `predictions.get` gives) when the
// page connects, and again in each `prediction` event: {"prediction": <p> | null}, <p> =
// {"id", "question", "device"?, "state": "open" | "closed" | "resolved" | "cancelled",
// "settled_ms"?, "outcome"?, "totals": {"yes", "no"}, "bettors": {"yes", "no"}, "pot"}. A
// settled one moves to `recent`, so a page that connects just after still shows the result.
"use strict";

(function () {
  const { option, connect } = window.Castwright;
  const hold = Math.max(0, Math.min(120, option("hold", 15, "int")));
  const numbers = ["points", "percent", "both"].includes(option("numbers", "both"))
    ? option("numbers", "both")
    : "both";
  const showBettors = option("bettors", true, "flag");
  const showDevice = option("device", true, "flag");

  const root = document.querySelector(".cw-pred");
  const question = root.querySelector(".cw-pred-question");
  const stateEl = root.querySelector(".cw-pred-state");
  const device = root.querySelector(".cw-pred-device");
  const list = root.querySelector(".cw-pred-sides");
  const foot = root.querySelector(".cw-pred-foot");

  const SIDES = [
    ["yes", "Yes"],
    ["no", "No"],
  ];
  const STATES = ["open", "closed", "resolved", "cancelled"];
  const fmt = (n) => (n || 0).toLocaleString("en-US");
  let pred = null;
  let timer = null;

  const settled = (p) => p && (p.state === "resolved" || p.state === "cancelled");

  function amountText(n, pot) {
    const pct = pot ? Math.round((n / pot) * 100) : 0;
    if (numbers === "percent") return `${pct}%`;
    if (numbers === "points") return fmt(n);
    return `${fmt(n)} · ${pct}%`;
  }

  // The two rows are built once; each change only fills them in.
  for (const [side, name] of SIDES) {
    const li = document.createElement("li");
    li.className = `cw-pred-side cw-pred-${side}`;
    li.dataset.side = side;
    const row = document.createElement("div");
    row.className = "cw-pred-row";
    const label = document.createElement("span");
    label.className = "cw-pred-label";
    label.textContent = name;
    const amount = document.createElement("span");
    amount.className = "cw-pred-amount";
    row.append(label, amount);
    const track = document.createElement("div");
    track.className = "cw-pred-track";
    const fill = document.createElement("div");
    fill.className = "cw-pred-fill";
    track.append(fill);
    const who = document.createElement("div");
    who.className = "cw-pred-bettors";
    who.hidden = !showBettors;
    li.append(row, track, who);
    list.append(li);
  }

  function hide() {
    root.hidden = true;
    if (timer) clearTimeout(timer);
    timer = null;
  }

  function render() {
    if (timer) clearTimeout(timer);
    timer = null;
    const p = pred;
    if (!p) return hide();
    if (settled(p)) {
      const left = (p.settled_ms || Date.now()) + hold * 1000 - Date.now();
      if (left <= 0) return hide();
      timer = setTimeout(hide, left);
    }
    const totals = p.totals || {};
    const bettors = p.bettors || {};
    const pot = p.pot || 0;
    const top = Math.max(1, totals.yes || 0, totals.no || 0);
    // Nobody on the winning side: every stake went back.
    const refunded = p.state === "cancelled" || (p.state === "resolved" && !(bettors[p.outcome] > 0));

    question.textContent = p.question;
    device.textContent = (showDevice && p.device) || "";
    device.hidden = !device.textContent;
    for (const s of STATES) root.classList.toggle(`cw-pred-is-${s}`, p.state === s);

    for (const li of list.children) {
      const side = li.dataset.side;
      const n = totals[side] || 0;
      const b = bettors[side] || 0;
      li.querySelector(".cw-pred-amount").textContent = amountText(n, pot);
      li.querySelector(".cw-pred-fill").style.transform = `scaleX(${n / top})`;
      li.querySelector(".cw-pred-bettors").textContent = `${fmt(b)} ${b === 1 ? "viewer" : "viewers"}`;
      li.classList.toggle("cw-pred-winner", p.state === "resolved" && p.outcome === side);
    }

    if (p.state === "open") {
      stateEl.textContent = "Bets open";
      foot.textContent = "!bet yes <points> or !bet no <points>";
    } else if (p.state === "closed") {
      stateEl.textContent = "Locked";
      foot.textContent = `Bets are in. Pot: ${fmt(pot)}`;
    } else if (p.state === "resolved") {
      const name = p.outcome === "no" ? "No" : "Yes";
      stateEl.textContent = `${name} wins`;
      foot.textContent = refunded
        ? "Nobody called it: every stake goes back"
        : `${fmt(pot)} points to ${fmt(bettors[p.outcome])} ${bettors[p.outcome] === 1 ? "viewer" : "viewers"}`;
    } else {
      stateEl.textContent = "Cancelled";
      foot.textContent = "Every stake goes back";
    }
    foot.hidden = !foot.textContent;
    root.hidden = false;
  }

  function take(p) {
    pred = p || null;
    render();
  }

  connect({
    hello(d) {
      const r = d.predictions;
      take((r && r.prediction) || (r && r.recent && r.recent[0]) || null);
    },
    prediction(d) {
      take(d.prediction);
    },
  });
})();
