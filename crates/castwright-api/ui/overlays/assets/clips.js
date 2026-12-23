// SPDX-License-Identifier: AGPL-3.0-or-later
// The clip review page (#687): each marker's clip, as recorded and vertical, with keep, trim
// (new in and out points) and drop. Decisions are saved beside the clips; nothing uploads.
// A saved trim renders into its own files in the background (queued, rendering with a
// progress bar, ready, or failed), and the trimmed versions play here once they're ready.
//
// Options (checked by the engine, listed at GET /overlays): stream (a stream's id; 0, the
// default, is the newest with clips). Reading works with the overlay token; deciding and
// cutting need a token with `admin`, and the page says so when the token can't.
//
// It loads when it connects and again on every `clips` event, except a render's progress,
// which only moves its bar. Everything is shown as text, never as markup.
"use strict";

(function () {
  const { option, connect, url } = window.Castwright;
  let stream = option("stream", 0, "int") || null;

  const $ = (sel, el) => (el || document).querySelector(sel);
  const list = $(".cw-clips-list");
  const empty = $(".cw-clips-empty");
  const status = $(".cw-clips-status");
  const picker = $(".cw-clips-stream");
  const template = $(".cw-clip-template");

  const ACTION = { keep: "Keep", trim: "Trim", drop: "Drop" };
  let live = false;

  function clock(ms) {
    const s = Math.floor(ms / 1000);
    const h = Math.floor(s / 3600);
    const m = Math.floor(s / 60) % 60;
    const sec = String(s % 60).padStart(2, "0");
    return h ? `${h}:${String(m).padStart(2, "0")}:${sec}` : `${m}:${sec}`;
  }

  const secs = (ms) => (ms / 1000).toFixed(1);

  function say(text) {
    status.textContent = text || "";
  }

  let call = null;
  async function act(method, params) {
    if (!call) return null;
    try {
      return await call(method, params);
    } catch (e) {
      say((e && e.message) || `${method} failed`);
      return null;
    }
  }

  function decisionText(d) {
    if (!d) return "Not reviewed";
    if (d.action === "trim") return `Trim ${secs(d.in_ms)}–${secs(d.out_ms)} s`;
    return ACTION[d.action] || d.action;
  }

  // What a trim's render says, and its progress (0–100) when it's rendering.
  function renderText(r, progress) {
    switch (r.state) {
      case "queued":
        return live ? "Trimmed file: queued — renders after the stream." : "Trimmed file: queued.";
      case "rendering":
        return `Trimmed file: rendering${progress == null ? "…" : ` ${progress}%`}`;
      case "ready": {
        const from = r.from === "clip"
          ? " (from the clip: the recording isn't there any more)" : "";
        return `Trimmed file: ready${from}.${r.error ? ` ${r.error}` : ""}`;
      }
      case "failed":
        return `Trimmed file failed: ${r.error || "no reason given"}. Save the trim again to retry.`;
      default:
        return "";
    }
  }

  function showRender(li, r, progress) {
    const box = $(".cw-clip-render", li);
    box.hidden = !r;
    if (!r) return;
    box.dataset.state = r.state;
    $(".cw-clip-render-text", box).textContent = renderText(r, progress);
    const bar = $(".cw-clip-render-bar", box);
    bar.hidden = r.state !== "rendering";
    if (progress == null) bar.removeAttribute("value");
    else bar.value = progress;
  }

  function render(s, c, progress) {
    const li = template.content.firstElementChild.cloneNode(true);
    li.dataset.key = String(c.marker);
    if (c.decision) li.dataset.action = c.decision.action;
    $(".cw-clip-name", li).textContent = `Marker ${c.marker}${c.note ? ` — ${c.note}` : ""}`;
    $(".cw-clip-decision", li).textContent = decisionText(c.decision);
    const meta = [`${clock(c.offset_ms)} into the stream`, `by ${c.by}`];
    if (c.scene) meta.push(`scene ${c.scene}`);
    if (c.duration_ms) meta.push(`${secs(c.duration_ms)} s`);
    if (c.clamped) meta.push("shorter than asked: the recording didn't hold all of it");
    $(".cw-clip-meta", li).textContent = meta.join(" · ");
    const err = $(".cw-clip-error", li);
    err.hidden = !c.error;
    err.textContent = c.error || "";

    const flat = $(".cw-clip-flat", li);
    const vert = $(".cw-clip-vertical", li);
    const flatVideo = $("video", flat);
    const vertVideo = $("video", vert);
    if (c.file) {
      flat.hidden = false;
      flatVideo.src = url(`/clips/${s}/${encodeURIComponent(c.file)}`);
    }
    if (c.vertical) {
      vert.hidden = false;
      vertVideo.src = url(`/clips/${s}/${encodeURIComponent(c.vertical)}`);
    }
    // A trim's own files, once rendered. A new trim keeps the names, so `v` keeps a cached
    // copy of the old one from playing.
    const r = c.render;
    showRender(li, r, progress);
    const ready = r && r.state === "ready";
    for (const [sel, file] of [[".cw-clip-trimmed", ready && r.file],
      [".cw-clip-trimmed-vertical", ready && r.vertical]]) {
      const fig = $(sel, li);
      fig.hidden = !file;
      if (file) {
        $("video", fig).src = url(`/clips/${s}/${encodeURIComponent(file)}`, { v: String(r.at_ms) });
      }
    }
    // The trim points act on whichever video played last.
    let current = flatVideo;
    for (const v of [flatVideo, vertVideo]) v.addEventListener("play", () => { current = v; });

    const inBox = $(".cw-clip-in", li);
    const outBox = $(".cw-clip-out", li);
    const d = c.decision;
    inBox.value = secs(d && d.action === "trim" ? d.in_ms : 0);
    outBox.value = secs(d && d.action === "trim" ? d.out_ms : c.duration_ms);
    inBox.max = outBox.max = secs(c.duration_ms);
    $(".cw-clip-in-here", li).addEventListener("click", () => {
      inBox.value = current.currentTime.toFixed(1);
    });
    $(".cw-clip-out-here", li).addEventListener("click", () => {
      outBox.value = current.currentTime.toFixed(1);
    });
    let stopAt = null;
    for (const v of [flatVideo, vertVideo]) {
      v.addEventListener("timeupdate", () => {
        if (stopAt !== null && v === current && v.currentTime >= stopAt) {
          v.pause();
          stopAt = null;
        }
      });
    }
    $(".cw-clip-play-trim", li).addEventListener("click", () => {
      current.currentTime = Number(inBox.value) || 0;
      stopAt = Number(outBox.value) || null;
      current.play();
    });

    const decide = (action, extra) => act("clips.decide",
      Object.assign({ stream: s, marker: c.marker, action }, extra || {}));
    $(".cw-clip-keep", li).addEventListener("click", () => decide("keep"));
    $(".cw-clip-drop", li).addEventListener("click", () => decide("drop"));
    $(".cw-clip-save-trim", li).addEventListener("click", () => decide("trim", {
      in_ms: Math.round(Number(inBox.value) * 1000),
      out_ms: Math.round(Number(outBox.value) * 1000),
    }));
    for (const b of [".cw-clip-keep", ".cw-clip-drop", ".cw-clip-trim button"]) {
      for (const el of li.querySelectorAll(b)) el.disabled = !c.file;
    }
    $(".cw-clip-recut", li).addEventListener("click", async () => {
      if (await act("clips.cut", { stream: s, marker: c.marker })) say(`Cutting marker ${c.marker}…`);
    });
    return li;
  }

  async function load() {
    const r = await act("clips.list", stream ? { stream } : {});
    if (!r) return;
    stream = r.stream;
    live = !!r.live;
    const now = r.rendering && r.rendering.stream === r.stream ? r.rendering : null;
    picker.replaceChildren(...r.streams.slice().reverse().map((id) => {
      const o = document.createElement("option");
      o.value = String(id);
      o.textContent = new Date(id).toLocaleString();
      o.selected = id === r.stream;
      return o;
    }));
    picker.disabled = !r.streams.length;
    empty.hidden = r.clips.length > 0;
    if (r.cutting) say(`Cutting stream ${new Date(r.cutting).toLocaleString()}…`);
    else if (r.live) say("Live: clips are cut after the stream.");
    // Keep a playing video playing: only replace clips that changed.
    const old = new Map([...list.children].map((li) => [li.dataset.key, li]));
    const next = r.clips.map((c) => {
      const key = String(c.marker);
      const was = old.get(key);
      const sig = JSON.stringify(c) + (live ? " live" : "");
      const progress = now && now.marker === c.marker ? now.progress : null;
      if (was && was.dataset.sig === sig) {
        if (c.render && c.render.state === "rendering") showRender(was, c.render, progress);
        return was;
      }
      const li = render(r.stream, c, progress);
      li.dataset.sig = sig;
      return li;
    });
    list.replaceChildren(...next);
  }

  picker.addEventListener("change", () => {
    stream = Number(picker.value) || null;
    list.replaceChildren();
    load();
  });
  $(".cw-clips-cut-all").addEventListener("click", async () => {
    const r = await act("clips.cut", stream ? { stream } : {});
    if (r) say(`Cutting ${r.markers} clip${r.markers === 1 ? "" : "s"}…`);
  });

  // A rendering trim's progress: just its bar, nothing reloads.
  function progressed(data) {
    if (data.stream !== stream) return;
    const li = list.querySelector(`.cw-clip[data-key="${Number(data.marker)}"]`);
    if (!li) return;
    showRender(li, { state: "rendering" }, data.progress);
  }

  let pending = null;
  function changed(data) {
    if (data && typeof data.progress === "number") {
      progressed(data);
      return;
    }
    if (data && data.paused && data.marker != null) {
      say(`Trim of marker ${data.marker} paused for the stream; it renders after.`);
    } else if (data && data.done) {
      say(data.error ? `The cut stopped: ${data.error}`
        : `Cut ${data.count} clip${data.count === 1 ? "" : "s"}.`);
    }
    clearTimeout(pending);
    pending = setTimeout(load, 150);
  }

  connect({ clips: changed }, { open: (c) => { call = c; load(); } });
})();
