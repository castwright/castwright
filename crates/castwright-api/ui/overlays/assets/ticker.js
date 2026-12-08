// SPDX-License-Identifier: AGPL-3.0-or-later
// The ticker (#225): one line of "latest follower / sub / gifter / cheer / Super Chat / raid"
// across both platforms, rotating one at a time or scrolling. Options (checked by the engine,
// listed at GET /overlays): kinds, mode (rotate | scroll), every, speed, labels, badges.
//
// On connecting, the page asks the engine for the newest event of each slot
// (`stream-events.get` {kinds, limit}), so a reload or a raid long ago still shows. After
// that each `stream.event` moves its slot, test events (`stream-events.test`) included, so the
// ticker can be tried on air. A moderator's removal (`stream.removed`) that takes a slot's
// event asks the engine again for that slot.
"use strict";

(function () {
  const { option, connect, badge } = window.Castwright;

  /// Each slot: its `?kinds=` name, the event kinds that fill it, and its label.
  const SLOTS = {
    follow: { kinds: ["follow"], label: "Latest follower" },
    sub: { kinds: ["sub", "resub", "member", "member_milestone"], label: "Latest sub" },
    gift: { kinds: ["gift", "member_gift"], label: "Latest gifter" },
    cheer: { kinds: ["cheer"], label: "Latest cheer" },
    super_chat: { kinds: ["super_chat", "super_sticker"], label: "Latest Super Chat" },
    raid: { kinds: ["raid"], label: "Latest raid" },
    tip: { kinds: ["donation", "charity"], label: "Latest tip" },
  };
  const DEFAULT_KINDS = "follow,sub,gift,cheer,super_chat,raid";

  const picked = option("kinds", DEFAULT_KINDS, "text")
    .split(",").map((s) => s.trim()).filter((s) => SLOTS[s]);
  const slots = picked.length ? [...new Set(picked)] : DEFAULT_KINDS.split(",");
  const mode = option("mode", "rotate") === "scroll" ? "scroll" : "rotate";
  const every = Math.min(Math.max(option("every", 6, "int"), 2), 60);
  const speed = Math.min(Math.max(option("speed", 80, "int"), 10), 600);
  const labels = option("labels", true, "flag");
  const badges = option("badges", true, "flag");

  const root = document.querySelector(".cw-ticker");
  const track = root.querySelector(".cw-ticker-track");
  root.classList.add(`cw-ticker-${mode}`);

  /// The newest event per slot.
  const latest = new Map();
  let shown = null;
  let at = 0;
  let timer = null;

  // A gifted sub is a gift's recipient: the gifter has the gift slot, so the sub slot skips it.
  // A refund or a cancelled membership (#244) is a note for the hit list, never a ticker slot.
  const fits = (e, slot) =>
    SLOTS[slot].kinds.includes(e.kind) && !e.refund && !(slot === "sub" && e.gifted);

  function name(u) {
    u = u || {};
    if (u.anonymous) return "Anonymous";
    return u.display || u.login || "Anonymous";
  }

  function money(a) {
    const n = a.micros / 1e6;
    try {
      return new Intl.NumberFormat("en-US", { style: "currency", currency: a.currency }).format(n);
    } catch (_) {
      return `${n.toLocaleString("en-US")} ${a.currency}`;
    }
  }

  /// What follows the name: "× 5", "100 bits", "$5.00", "42 viewers".
  function detail(e) {
    const a = e.amount || {};
    if (typeof a.bits === "number") return `${a.bits.toLocaleString("en-US")} bits`;
    if (typeof a.micros === "number") return money(a);
    if (typeof a.viewers === "number") {
      return `${a.viewers.toLocaleString("en-US")} viewer${a.viewers === 1 ? "" : "s"}`;
    }
    if (typeof a.count === "number" && (e.kind === "gift" || e.kind === "member_gift")) {
      return `× ${a.count}`;
    }
    if (e.kind === "member_milestone" || e.kind === "resub") {
      return typeof a.count === "number" && a.count > 1 ? `${a.count} months` : "";
    }
    return "";
  }

  /// The items to show, in the order `kinds` named them.
  function items() {
    const out = [];
    for (const s of slots) {
      const e = latest.get(s);
      if (!e) continue;
      out.push({ slot: s, platform: e.platform, name: name(e.user), detail: detail(e) });
    }
    return out;
  }

  function item(it, copy) {
    const el = document.createElement("span");
    el.className = `cw-ticker-item cw-slot-${it.slot} cw-${it.platform}`;
    el.dataset.slot = it.slot;
    if (copy) el.setAttribute("aria-hidden", "true");
    if (badges && (it.platform === "twitch" || it.platform === "youtube")) el.appendChild(badge(it.platform));
    const parts = [["cw-ticker-label", labels ? SLOTS[it.slot].label : ""],
      ["cw-ticker-name", it.name], ["cw-ticker-detail", it.detail]];
    for (const [cls, text] of parts) {
      if (!text) continue;
      const s = document.createElement("span");
      s.className = cls;
      s.textContent = text;
      el.appendChild(s);
    }
    return el;
  }

  function showAt(i) {
    const els = track.children;
    if (!els.length) return;
    at = ((i % els.length) + els.length) % els.length;
    for (let k = 0; k < els.length; k++) els[k].classList.toggle("cw-on", k === at);
  }

  function rotate(restart) {
    if (timer && !restart) return;
    clearInterval(timer);
    timer = null;
    if (track.children.length > 1) timer = setInterval(() => showAt(at + 1), every * 1000);
  }

  /// Draws the line. `jump`: a slot that just changed, to show it now.
  function render(jump) {
    const want = items();
    const sig = JSON.stringify(want);
    // Nothing changed: leave the page alone, so the browser source doesn't repaint. A repeat
    // (the same viewer cheering the same again) still comes to the front.
    if (sig === shown) {
      if (jump && mode === "rotate") {
        const go = want.findIndex((it) => it.slot === jump);
        if (go >= 0 && go !== at) showAt(go);
        if (go >= 0) rotate(true);
      }
      return;
    }
    shown = sig;
    root.hidden = want.length === 0;

    if (mode === "rotate") {
      const was = track.children[at] && track.children[at].dataset.slot;
      track.replaceChildren(...want.map((it) => item(it)));
      const go = want.findIndex((it) => it.slot === (jump || was));
      showAt(go < 0 ? 0 : go);
      rotate(Boolean(jump));
      return;
    }

    // Scroll: the line twice, moved left by one copy's width and round again, so it never
    // jumps. Only a change rebuilds it; otherwise the browser just slides the same layer.
    const run = document.createElement("span");
    run.className = "cw-ticker-run";
    want.forEach((it) => run.appendChild(item(it)));
    const again = run.cloneNode(true);
    again.setAttribute("aria-hidden", "true");
    track.replaceChildren(run, again);
    const width = run.getBoundingClientRect().width;
    track.style.animationDuration = `${Math.max(width / speed, 1)}s`;
    track.classList.remove("cw-ticker-moving");
    void track.offsetWidth;
    track.classList.add("cw-ticker-moving");
  }

  function take(e) {
    if (!e || !e.kind) return null;
    const slot = slots.find((s) => fits(e, s));
    if (!slot) return null;
    const had = latest.get(slot);
    // Only newer events move a slot (a test event off air has an id too).
    if (had && had.id > e.id && !e.test) return null;
    latest.set(slot, e);
    return slot;
  }

  /// Asks the engine for `slot`'s newest event.
  function fetchSlot(call, slot) {
    // A few, so a run of gifted subs still leaves the newest real one in reach.
    const limit = slot === "sub" ? 50 : 1;
    return call("stream-events.get", { kinds: SLOTS[slot].kinds, limit }).then((r) => {
      const evs = ((r && r.events) || []).filter((e) => fits(e, slot));
      const e = evs[evs.length - 1];
      const had = latest.get(slot);
      // Keep a test event shown off air: the engine never keeps those.
      if (e && !(had && had.test && had.id > e.id)) latest.set(slot, e);
      else if (!e && !(had && had.test)) latest.delete(slot);
    }, () => {});
  }

  let call = null;
  function refresh(which) {
    if (!call) return;
    Promise.all(which.map((s) => fetchSlot(call, s))).then(() => render());
  }

  connect({
    "stream.event"(e) {
      const slot = take(e);
      if (slot) render(slot);
    },
    "stream.removed"(d) {
      const gone = new Set(d.hidden || []);
      const again = [];
      for (const [slot, e] of latest) {
        if (gone.has(e.id)) {
          latest.delete(slot);
          again.push(slot);
        }
      }
      if (again.length) {
        render();
        refresh(again);
      }
    },
  }, {
    open(c) {
      call = c;
      refresh(slots);
    },
  });

})();
