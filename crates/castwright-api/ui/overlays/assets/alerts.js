// SPDX-License-Identifier: AGPL-3.0-or-later
// The alert box (#223). The queue is the engine's: this page only shows what the engine says
// is on screen (`stream.alerts`, and `alerts` in hello), so pause, skip and the queue are the
// same in every copy of it.
"use strict";

(function () {
  const C = window.Castwright;
  const text = C.option("text", false, "flag");
  const sound = C.option("sound", true, "flag");
  const position = C.option("position", "center", "text");
  document.body.classList.add(`cw-pos-${position}`);

  const box = document.querySelector(".cw-alert");
  const kindEl = box.querySelector(".cw-alert-kind");
  const textEl = box.querySelector(".cw-alert-text");
  const msgEl = box.querySelector(".cw-alert-message");
  const bar = box.querySelector(".cw-alert-bar");

  const KINDS = {
    follow: "New follower", sub: "New sub", resub: "Resub", gift: "Gift subs",
    cheer: "Cheer", super_chat: "Super Chat", super_sticker: "Super Sticker",
    member: "New member", member_milestone: "Member milestone",
    member_gift: "Gifted memberships", raid: "Raid", redemption: "Redemption",
    hype_train: "Hype train", charity: "Charity", donation: "Tip",
  };

  let shown = 0;
  let audio = null;
  let hideTimer = null;

  function stopSound() {
    if (audio) { audio.pause(); audio = null; }
  }

  function hide() {
    clearTimeout(hideTimer);
    stopSound();
    if (box.hidden || box.classList.contains("cw-leave")) return;
    box.classList.add("cw-leave");
    box.addEventListener("animationend", () => {
      if (box.classList.contains("cw-leave")) {
        box.hidden = true;
        box.classList.remove("cw-leave");
      }
    }, { once: true });
  }

  function show(state) {
    const a = state && state.current;
    if (!a) { shown = 0; hide(); return; }
    if (a.seq === shown) return;
    shown = a.seq;
    clearTimeout(hideTimer);
    stopSound();

    box.className = `cw-alert cw-${a.platform} cw-kind-${a.kind}`;
    if (a.test) box.classList.add("cw-test");
    if (a.replay) box.classList.add("cw-replay");
    // YouTube calls a follow a subscribe.
    kindEl.textContent = a.kind === "follow" && a.platform === "youtube"
      ? "New subscriber" : KINDS[a.kind] || a.kind;
    textEl.textContent = a.text;
    const msg = text && a.message ? a.message : "";
    msgEl.textContent = msg;
    msgEl.hidden = !msg;

    // Restart the entrance and the time bar from where the engine says it is.
    const left = Math.max(0, a.remaining_ms == null ? a.duration_ms : a.remaining_ms);
    bar.style.setProperty("--cw-from", String(a.duration_ms ? left / a.duration_ms : 1));
    bar.style.animation = "none";
    box.hidden = false;
    void box.offsetHeight;
    bar.style.animation = `cw-alert-bar ${left}ms linear forwards`;

    // A sound only for an alert that's starting, not one joined halfway (a page reload).
    if (sound && a.sound && left > a.duration_ms - 1500) {
      audio = new Audio(C.url(a.sound));
      audio.volume = a.volume == null ? 1 : a.volume;
      audio.play().catch(() => {});
    }
    // The engine says when it ends; this only covers a dropped connection.
    hideTimer = setTimeout(hide, left + 2000);
  }

  C.connect({
    hello: (d) => show(d.stream_events && d.stream_events.alerts),
    "stream.alerts": show,
  }, { messages: text });
})();
