// SPDX-License-Identifier: AGPL-3.0-or-later
// The stream recap (#688), read only: followers, subs, gifters, raiders, tips, goals, top
// chatters and the VOD chapters of one stream, from `recaps.get`. Editing the drafts and
// posting the chapters to YouTube are the booth's (admin only); this page never does either.
//
// Options (checked by the engine, listed at GET /overlays): session (a stream's id; 0, the
// default, is the newest), drafts (show the Twitch and Discord text).
//
// It loads when it connects and again on every `recap` event, which the engine sends when a
// recap is saved, edited or posted. Everything is shown as text, never as markup.
"use strict";

(function () {
  const { option, connect } = window.Castwright;
  const want = option("session", 0, "int");
  const showDrafts = option("drafts", false, "flag");

  const $ = (sel) => document.querySelector(sel);
  const when = $(".cw-recap-when");
  const empty = $(".cw-recap-empty");
  const summary = $(".cw-recap-summary");
  const chapters = $(".cw-recap-chapters");
  const drafts = $(".cw-recap-drafts");

  const PLATFORM = { twitch: "Twitch", youtube: "YouTube", external: "Tips" };

  function duration(secs) {
    const h = Math.floor(secs / 3600);
    const m = Math.floor(secs / 60) % 60;
    if (h) return `${h}h ${String(m).padStart(2, "0")}m`;
    return m ? `${m}m` : `${secs}s`;
  }

  function money(map) {
    return Object.entries(map || {})
      .map(([cur, micros]) => `${(micros / 1e6).toFixed(2)} ${cur}`)
      .join(" + ");
  }

  function names(list) {
    return (list || []).map((n) => n.display).join(", ");
  }

  function row(dl, label, text) {
    if (!text) return;
    const dt = document.createElement("dt");
    dt.textContent = label;
    const dd = document.createElement("dd");
    dd.textContent = text;
    dl.append(dt, dd);
  }

  function people(p) {
    if (!p || !p.count) return "";
    const n = names(p.names);
    return n ? `${p.count} — ${n}` : String(p.count);
  }

  function render(r) {
    empty.hidden = true;
    const started = new Date(r.started_ms);
    when.textContent = `${started.toLocaleString()} · ${duration(r.duration_secs)}` +
      (r.live ? " · still live" : "");
    const s = r.summary || {};
    const dl = document.createElement("dl");
    row(dl, "New followers", people(s.followers));
    row(dl, "Subs and members", people(s.subs));
    row(dl, "New patrons", people(s.patrons));
    row(dl, "Gifters", (s.gifters || []).map((g) => `${g.display} (${g.count})`).join(", "));
    row(dl, "Raids", (s.raiders || []).map((x) => `${x.from} (${x.viewers})`).join(", "));
    if (s.cheers && s.cheers.bits) {
      const n = names(s.cheers.names);
      row(dl, "Cheers", `${s.cheers.bits} bits${n ? ` — ${n}` : ""}`);
    }
    for (const t of s.tips || []) {
      const n = names(t.names);
      row(dl, `Tips (${PLATFORM[t.platform] || t.platform})`,
        `${money(t.money) || t.count}${n ? ` — ${n}` : ""}`);
    }
    row(dl, "Top chatters", (s.top_chatters || [])
      .map((c) => `${c.display} (${c.messages})`).join(", "));
    for (const g of s.goals || []) {
      row(dl, `Goal: ${g.label || g.preset}`,
        `${g.progress} / ${g.target}${g.reached ? " — reached" : ""}`);
    }
    if (!dl.children.length) row(dl, "Nothing", "no follows, subs, raids, tips or chat this stream");
    summary.replaceChildren(dl);

    const list = (r.chapters || []).map((c) => {
      const h = Math.floor(c.at_secs / 3600);
      const m = Math.floor(c.at_secs / 60) % 60;
      const sec = String(c.at_secs % 60).padStart(2, "0");
      const t = h ? `${h}:${String(m).padStart(2, "0")}:${sec}` : `${m}:${sec}`;
      return `${t} ${c.title}`;
    });
    chapters.hidden = !list.length && !(r.chapter_notes || []).length;
    $(".cw-recap-chapter-text").textContent = list.join("\n");
    const notes = $(".cw-recap-notes");
    notes.replaceChildren(...(r.chapter_notes || []).map((n) => {
      const li = document.createElement("li");
      li.textContent = n;
      return li;
    }));

    drafts.hidden = !showDrafts;
    $(".cw-recap-twitch").textContent = (r.drafts && r.drafts.twitch) || "";
    $(".cw-recap-discord").textContent = (r.drafts && r.drafts.discord) || "";
  }

  let call = null;
  async function load() {
    if (!call) return;
    try {
      let session = want;
      if (!session) {
        const l = await call("recaps.list");
        if (!l.recaps.length) {
          empty.hidden = false;
          return;
        }
        session = l.recaps[0].session;
      }
      const r = await call("recaps.get", { session });
      render(r.recap);
    } catch (e) {
      empty.hidden = false;
      empty.textContent = (e && e.message) || "Couldn't load the recap.";
    }
  }

  connect({ recap: load }, { open: (c) => { call = c; load(); } });
})();
