// SPDX-License-Identifier: AGPL-3.0-or-later
// End-of-stream credits (#226): every Patreon patron by tier (#689), then this stream's
// gifters, subs and members, cheerers, Super Chatters, tippers and raiders, grouped by kind,
// both platforms, names only, rolling up the screen for the outro. Options (checked by the engine, listed at GET /overlays): speed,
// kinds, end (stop | loop | clear), start (auto | command), title, badges, made_with, tools.
//
// "Made with" closes the roll: the open-source tools the stream runs on, each with its GitHub
// address as text (a video can't be clicked), and its logo where it has one. Then the
// streamer's own logos, `[credits] logos` in the config, which `hello` lists as
// `credit_logos`. `made_with=off` leaves the whole section out; `tools=` picks which tools and
// in what order: `auto` (the default) is Castwright, Booth and the tools among the enabled
// plugins (`hello`'s `plugins_on`), since the page can't tell what else the stream uses.
//
// The engine works the credits out from the stream's events on disk and sends them in
// `hello` and every `stream.totals`, so a restart keeps them and a removed user leaves with
// the totals that follow. After the stream ends they're that stream's, until the next one.
// Test events (`stream-events.test`) never reach the engine's credits; this page adds them
// itself so the roll can be tried, until it's reloaded.
//
// The desk's cue, `credits.roll` (the `credits` event), starts the roll from the top or stops
// it. With `start=command` the page waits for that cue; with `start=auto` it rolls as soon
// as it has the credits.
//
// A page that was still loading when the cue went out gets it in `hello` (`credits_cue`), and
// each cue counts once, so a reconnect doesn't start the roll over.
//
// A roll the cue started reports back when it's done — at rest (`end=stop`) or rolled off
// (`end=clear`) — with `credits.rested {at_ms}`, the cue's own time. End stream (#878) waits
// on that for a `until = "credits-rest"` step; `end=loop` never rests, and End stream's
// `max_s` covers it.
"use strict";

(function () {
  const { option, connect, url } = window.Castwright;
  const GROUPS = ["patrons", "gifts", "subs", "cheers", "super_chats", "tips", "raids"];
  // Headings for groups that only test events have filled; the engine sends its own.
  const HEADINGS = {
    patrons: "Patrons",
    gifts: "Gifted subs & memberships",
    subs: "Subs & members",
    cheers: "Cheers",
    super_chats: "Super Chats",
    tips: "Tips",
    raids: "Raiders",
  };
  // What "Made with" can list, in `tools=` order by default.
  const TOOLS = [
    { id: "castwright", logo: "logo-castwright.svg", name: "Castwright", what: "the streaming engine", repo: "github.com/castwright/castwright" },
    { id: "booth", logo: "logo-castwright.svg", name: "Booth", what: "the control app", repo: "github.com/castwright/booth" },
    { id: "chatwright", logo: "logo-chatwright.svg", name: "Chatwright", what: "two-way chat", repo: "github.com/castwright/chatwright" },
    { id: "spritewright", logo: "logo-spritewright.svg", name: "Spritewright", what: "chat avatars", repo: "github.com/castwright/spritewright" },
    { id: "questwright", logo: "logo-questwright.svg", name: "Questwright", what: "the idle RPG", repo: "github.com/castwright/questwright" },
    { id: "announcewright", logo: "logo-announcewright.svg", name: "Announcewright", what: "go-live posts", repo: "github.com/castwright/announcewright" },
    { id: "burnwright", logo: "logo-burnwright.svg", name: "Burnwright", what: "chip programmer app", repo: "github.com/IamMrCupp/burnwright" },
    { id: "benchhud", logo: "logo-benchhud.svg", name: "Bench HUD", what: "microscope and meter overlay", repo: "github.com/IamMrCupp/benchhud" },
    { id: "benchhud-intake", logo: "logo-benchhud-intake.svg", name: "Bench HUD Intake", what: "repair job intake", repo: "github.com/IamMrCupp/benchhud-intake" },
  ];
  const KIND_GROUP = {
    gift: "gifts", member_gift: "gifts",
    sub: "subs", resub: "subs", member: "subs", member_milestone: "subs",
    cheer: "cheers",
    super_chat: "super_chats", super_sticker: "super_chats",
    donation: "tips", charity: "tips",
    raid: "raids",
  };

  const speed = Math.min(Math.max(option("speed", 60, "int"), 10), 600);
  const kinds = (() => {
    const want = option("kinds", GROUPS.join(","), "text").split(",").map((s) => s.trim());
    const ok = want.filter((k, i) => GROUPS.includes(k) && want.indexOf(k) === i);
    return ok.length ? ok : GROUPS;
  })();
  const end = ["stop", "loop", "clear"].includes(option("end", "stop")) ? option("end", "stop") : "stop";
  const start = option("start", "auto") === "command" ? "command" : "auto";
  const title = option("title", "Thanks for watching", "text");
  const badges = option("badges", true, "flag");
  const madeWithOn = option("made_with", true, "flag");
  const wantTools = option("tools", "auto", "text").split(",").map((s) => s.trim());
  /// Enabled plugins' ids, from `hello`.
  let pluginsOn = [];
  /// The tools to list: `tools=` in order, with `auto` standing for Castwright, Booth and the
  /// enabled plugins among the tools.
  function tools() {
    if (!madeWithOn) return [];
    const ids = TOOLS.map((t) => t.id);
    const auto = ids.filter((id) => id === "castwright" || id === "booth" || pluginsOn.includes(id));
    const out = [];
    for (const w of wantTools) {
      for (const id of w === "auto" ? auto : [w]) {
        if (ids.includes(id) && !out.includes(id)) out.push(id);
      }
    }
    return (out.length ? out : auto).map((id) => TOOLS.find((t) => t.id === id));
  }

  const root = document.querySelector(".cw-credits");
  const roll = root.querySelector(".cw-credits-roll");
  const heading = root.querySelector(".cw-credits-title");
  const groupsEl = root.querySelector(".cw-credits-groups");
  heading.textContent = title;
  heading.hidden = !title;
  root.classList.add(`cw-end-${end}`);

  /// The engine's credits ({session, live, groups}) or null.
  let credits = null;
  /// The streamer's logos from the config: [{name, src}].
  let logos = [];
  /// Test names by event id: {group, platform, display}.
  const tests = new Map();
  let shown = null;

  // The roll: `y` is the roll's top, in px from the frame's top. It starts at the frame's
  // bottom and moves up at `speed` px a second.
  let running = false;
  let y = 0;
  let last = 0;
  // The session the page last rolled for on its own (`start=auto`); unset until the first.
  let rolledFor;
  // The cue (its `at_ms`) the running roll came from, to report when it's done; null for a
  // roll the page started itself.
  let cueAt = null;
  // The last cue acted on, so `hello` can't repeat it.
  let lastCue = null;
  // Sends a request once connected (`call` from overlay.js); null while not.
  let call = null;

  /// The roll is done: tell the engine, once, if a cue started it.
  function rested() {
    if (cueAt === null) return;
    const at = cueAt;
    cueAt = null;
    if (call) call("credits.rested", { at_ms: at }).catch(() => {});
  }

  function addTest(e) {
    const group = KIND_GROUP[e.kind];
    if (!e.test || !group || tests.has(e.id)) return false;
    const u = e.user || {};
    tests.set(e.id, {
      group,
      platform: e.platform,
      display: u.anonymous ? "Anonymous" : u.display || u.login || "Anonymous",
      anonymous: !!u.anonymous || !(u.display || u.login),
    });
    return true;
  }

  /// The groups to show, in the order `kinds` names them, test names after the real ones.
  /// Patrons come as one group per Patreon tier (`tier`), in the engine's order.
  function groups() {
    const by = new Map();
    for (const g of (credits && credits.groups) || []) {
      if (!by.has(g.group)) by.set(g.group, []);
      by.get(g.group).push({ group: g.group, tier: g.tier, heading: g.heading, names: g.names.slice() });
    }
    for (const t of tests.values()) {
      if (!by.has(t.group)) by.set(t.group, []);
      const list = by.get(t.group);
      let g = list.find((x) => !x.tier) || list[0];
      if (!g) {
        g = { group: t.group, heading: HEADINGS[t.group], names: [] };
        list.push(g);
      }
      const same = (n) => n.platform === t.platform && n.display.toLowerCase() === t.display.toLowerCase();
      if (!g.names.some(same)) g.names.push({ platform: t.platform, display: t.display, anonymous: t.anonymous, test: true });
    }
    return kinds.flatMap((k) => by.get(k) || []).filter((g) => g.names.length);
  }

  function badge(platform) {
    const ns = "http://www.w3.org/2000/svg";
    const svg = document.createElementNS(ns, "svg");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("aria-hidden", "true");
    svg.classList.add("cw-badge", `cw-badge-${platform}`);
    const path = document.createElementNS(ns, "path");
    path.setAttribute("d", platform === "youtube"
      ? "M4 5h16a3 3 0 0 1 3 3v8a3 3 0 0 1-3 3H4a3 3 0 0 1-3-3V8a3 3 0 0 1 3-3zm6 4v6l5-3z"
      : "M4 2h17v12l-5 5h-4l-3 3H7v-3H2V5zm6 5v6h2V7zm5 0v6h2V7z");
    path.setAttribute("fill-rule", "evenodd");
    svg.appendChild(path);
    return svg;
  }

  /// The closing section: each tool, what it is, and where its code lives.
  function madeWith(tools) {
    const sec = document.createElement("section");
    sec.className = "cw-credits-group cw-group-made-with";
    const h = document.createElement("h2");
    h.className = "cw-credits-heading";
    h.textContent = "Made with";
    sec.appendChild(h);
    const note = document.createElement("p");
    note.className = "cw-credits-tools-note";
    note.textContent = "Open source, free to use";
    sec.appendChild(note);
    const ul = document.createElement("ul");
    ul.className = "cw-credits-tools";
    for (const t of tools) {
      const li = document.createElement("li");
      li.className = `cw-credits-tool cw-tool-${t.id}`;
      if (t.logo) {
        const img = document.createElement("img");
        img.className = "cw-credits-tool-logo";
        img.src = `assets/${t.logo}`;
        img.alt = "";
        li.appendChild(img);
      }
      const name = document.createElement("span");
      name.className = "cw-credits-tool-name";
      name.textContent = t.name;
      const what = document.createElement("span");
      what.className = "cw-credits-tool-what";
      what.textContent = t.what;
      const repo = document.createElement("span");
      repo.className = "cw-credits-tool-repo";
      repo.textContent = t.repo;
      li.append(name, what, repo);
      ul.appendChild(li);
    }
    if (tools.length) sec.appendChild(ul);
    if (logos.length) {
      const wall = document.createElement("div");
      wall.className = "cw-credits-logos";
      for (const l of logos) {
        const img = document.createElement("img");
        img.className = "cw-credits-logo";
        img.src = url(l.src);
        img.alt = l.name;
        img.title = l.name;
        wall.appendChild(img);
      }
      sec.appendChild(wall);
    }
    return sec;
  }

  function render() {
    const want = groups();
    const sig = JSON.stringify([
      want.map((g) => [g.group, g.tier, g.heading, g.names.map((n) => [n.platform, n.display])]),
      logos.map((l) => l.src),
      pluginsOn,
    ]);
    if (sig === shown) return;
    shown = sig;
    const frag = document.createDocumentFragment();
    for (const g of want) {
      const sec = document.createElement("section");
      sec.className = `cw-credits-group cw-group-${g.group}`;
      const h = document.createElement("h2");
      h.className = "cw-credits-heading";
      h.textContent = g.heading || HEADINGS[g.group] || g.group;
      sec.appendChild(h);
      const ul = document.createElement("ul");
      ul.className = "cw-credits-names";
      for (const n of g.names) {
        const li = document.createElement("li");
        li.className = `cw-credits-name cw-${n.platform}`;
        if (n.anonymous) li.classList.add("cw-anonymous");
        if (n.test) li.classList.add("cw-test");
        if (badges && (n.platform === "twitch" || n.platform === "youtube")) li.appendChild(badge(n.platform));
        const s = document.createElement("span");
        s.textContent = n.display;
        li.appendChild(s);
        ul.appendChild(li);
      }
      sec.appendChild(ul);
      frag.appendChild(sec);
    }
    const list = tools();
    if (madeWithOn && (list.length || logos.length)) frag.appendChild(madeWith(list));
    groupsEl.replaceChildren(frag);
  }

  const frameH = () => root.clientHeight || window.innerHeight;

  /// Where the roll comes to rest for `end=stop`: centred when it fits, else with its last
  /// line a little above the frame's bottom.
  function restAt() {
    const h = frameH();
    const c = roll.offsetHeight;
    return c <= h ? (h - c) / 2 : h - c - h * 0.1;
  }

  function place() {
    roll.style.transform = `translateY(${Math.round(y)}px)`;
  }

  function tick(now) {
    if (!running) return;
    const dt = last ? Math.min((now - last) / 1000, 0.25) : 0;
    last = now;
    y -= speed * dt;
    const c = roll.offsetHeight;
    if (end === "stop" && y <= restAt()) {
      y = restAt();
      running = false;
      rested();
    } else if (y <= -c) {
      if (end === "loop") {
        y = frameH();
      } else {
        running = false;
        root.hidden = true;
        rested();
      }
    }
    place();
    if (running) requestAnimationFrame(tick);
  }

  /// From the top. `at`: the cue's `at_ms`, when a cue started it.
  function rollNow(at) {
    cueAt = typeof at === "number" ? at : null;
    render();
    root.hidden = false;
    y = frameH();
    place();
    last = 0;
    if (!running) {
      running = true;
      requestAnimationFrame(tick);
    }
  }

  function stopNow() {
    cueAt = null;
    running = false;
    root.hidden = true;
  }

  function take(d) {
    credits = d.credits || null;
    render();
    // `start=auto`: roll once per stream as soon as the credits are here. A stream that
    // ended and one that's still on both count; a new stream rolls again when shown.
    const session = credits ? credits.session : null;
    if (start === "auto" && !running && root.hidden && rolledFor !== session) {
      rolledFor = session;
      rollNow();
    }
  }

  function cue(d) {
    lastCue = d.at_ms;
    if (d.action === "stop") stopNow();
    else rollNow(d.at_ms);
  }

  connect({
    hello(d) {
      const s = d.stream_events;
      if (!s) return;
      for (const e of s.events || []) addTest(e);
      logos = Array.isArray(s.credit_logos) ? s.credit_logos : [];
      pluginsOn = Array.isArray(s.plugins_on) ? s.plugins_on : [];
      take(s);
      if (s.credits_cue && s.credits_cue.at_ms !== lastCue) cue(s.credits_cue);
    },
    "stream.totals"(d) {
      take(d);
    },
    "stream.event"(e) {
      if (addTest(e)) render();
    },
    "stream.removed"(d) {
      let changed = false;
      for (const id of d.hidden || []) changed = tests.delete(id) || changed;
      if (changed) render();
    },
    credits: cue,
  }, { open: (c) => { call = c; } });

  // The roll is laid out against the frame: keep the resting place right on a resize.
  window.addEventListener("resize", () => {
    if (!running && !root.hidden && end === "stop") {
      y = restAt();
      place();
    }
  });
})();
