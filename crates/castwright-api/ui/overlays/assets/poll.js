// SPDX-License-Identifier: AGPL-3.0-or-later
// The poll (#443): one poll on Twitch and YouTube at once, its combined bars, and the result.
// Options (checked by the engine, listed at GET /overlays): split (each platform's count
// under each bar), hold (seconds the result stays up after the poll ends), numbers (count |
// percent | both).
//
// The engine sends the poll in `hello` (under `polls`) and again in each `poll` event. It
// shows while the poll is open, then holds the result for `hold` seconds and hides.
"use strict";

(function () {
  const { option, connect } = window.Castwright;
  const split = option("split", false, "flag");
  const hold = Math.max(0, Math.min(60, option("hold", 10, "int")));
  const numbers = ["count", "percent", "both"].includes(option("numbers", "count"))
    ? option("numbers", "count")
    : "count";

  const root = document.querySelector(".cw-poll");
  const question = root.querySelector(".cw-poll-question");
  const time = root.querySelector(".cw-poll-time");
  const list = root.querySelector(".cw-poll-options");
  const foot = root.querySelector(".cw-poll-foot");

  const NAMES = { twitch: "Twitch", youtube: "YouTube" };
  let poll = null;
  let shownId = null;
  let tick = null;
  let hideAt = 0;

  function countText(n, total) {
    const pct = total ? Math.round((n / total) * 100) : 0;
    if (numbers === "percent") return `${pct}%`;
    if (numbers === "both") return `${n.toLocaleString("en-US")} · ${pct}%`;
    return n.toLocaleString("en-US");
  }

  function clock() {
    if (!poll) return;
    if (poll.state === "open") {
      const left = Math.max(0, Math.ceil((poll.ends_ms - Date.now()) / 1000));
      time.textContent = `${Math.floor(left / 60)}:${String(left % 60).padStart(2, "0")}`;
    } else if (Date.now() >= hideAt) {
      root.hidden = true;
      stop();
    }
  }

  function stop() {
    if (tick) clearInterval(tick);
    tick = null;
  }

  /// Builds the rows when the poll changes, else just moves the bars.
  function render() {
    if (!poll) {
      root.hidden = true;
      stop();
      return;
    }
    const ended = poll.state === "ended";
    if (ended) {
      hideAt = (poll.ended_ms || Date.now()) + hold * 1000;
      if (Date.now() >= hideAt) {
        root.hidden = true;
        stop();
        return;
      }
    }
    if (shownId !== poll.id) {
      shownId = poll.id;
      question.textContent = poll.question;
      list.textContent = "";
      poll.options.forEach((text, i) => {
        const li = document.createElement("li");
        li.className = "cw-poll-option";
        const row = document.createElement("div");
        row.className = "cw-poll-row";
        const num = document.createElement("span");
        num.className = "cw-poll-num";
        num.textContent = String(i + 1);
        const label = document.createElement("span");
        label.className = "cw-poll-label";
        label.textContent = text;
        const count = document.createElement("span");
        count.className = "cw-poll-count";
        row.append(num, label, count);
        const track = document.createElement("div");
        track.className = "cw-poll-track";
        const fill = document.createElement("div");
        fill.className = "cw-poll-fill";
        track.append(fill);
        const per = document.createElement("div");
        per.className = "cw-poll-split";
        per.hidden = !split;
        li.append(row, track, per);
        list.append(li);
      });
    }
    const top = Math.max(1, ...poll.counts);
    const winners = (poll.result && poll.result.winners) || [];
    const running = (poll.platforms || []).filter((p) => p.state !== "missing");
    [...list.children].forEach((li, i) => {
      const n = poll.counts[i] || 0;
      li.querySelector(".cw-poll-count").textContent = countText(n, poll.total);
      li.querySelector(".cw-poll-fill").style.transform = `scaleX(${n / top})`;
      li.classList.toggle("cw-poll-winner", ended && winners.includes(i));
      if (split) {
        li.querySelector(".cw-poll-split").textContent = running
          .map((p) => `${NAMES[p.platform] || p.platform} ${(p.counts[i] || 0).toLocaleString("en-US")}`)
          .join(" · ");
      }
    });
    root.classList.toggle("cw-poll-ended", ended);
    const chat = running.some((p) => p.mode === "chat");
    if (ended) {
      time.textContent = winners.length > 1 ? "Tie" : winners.length ? "Result" : "No votes";
      foot.textContent = "";
    } else {
      foot.textContent = chat ? `Twitch: type 1–${poll.options.length} in chat to vote` : "";
    }
    foot.hidden = !foot.textContent;
    root.hidden = false;
    if (!tick) tick = setInterval(clock, 250);
    clock();
  }

  function take(d) {
    poll = (d && d.poll) || null;
    render();
  }

  connect({
    hello(d) {
      take(d.polls);
    },
    poll(d) {
      take(d);
    },
  });
})();
