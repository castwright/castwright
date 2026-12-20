// SPDX-License-Identifier: AGPL-3.0-or-later
// The job on the bench (#686): device, the bench's one-line fault, and where it's at
// (diagnosing, waiting on parts, fixed, dead). Options (checked by the engine, listed at
// GET /overlays): title (the heading; empty hides it), fault (show the fault line), board
// (show the board number).
//
// The card comes from `bench.job` when the page connects and again in each `bench.job`
// event: {"job": {"device", "fault"?, "board_id"?, "status", "status_label"?} | null}. It's
// built from on-air keys only, so it never has more than the whitelist lets out.
"use strict";

(function () {
  const { option, connect } = window.Castwright;
  const heading = option("title", "On the bench");
  const showFault = option("fault", true, "flag");
  const showBoard = option("board", false, "flag");

  const root = document.querySelector(".cw-job");
  const title = root.querySelector(".cw-job-title");
  const status = root.querySelector(".cw-job-status");
  const device = root.querySelector(".cw-job-device");
  const board = root.querySelector(".cw-job-board");
  const fault = root.querySelector(".cw-job-fault");
  const STATUSES = ["diagnosing", "waiting_on_parts", "fixed", "dead"];

  title.textContent = heading;
  title.hidden = !heading;

  function take(d) {
    const job = d && d.job;
    if (!job) {
      root.hidden = true;
      return;
    }
    device.textContent = job.device;
    status.textContent = job.status_label || "";
    status.hidden = !status.textContent;
    for (const s of STATUSES) root.classList.toggle(`cw-job-${s}`, job.status === s);
    fault.textContent = (showFault && job.fault) || "";
    fault.hidden = !fault.textContent;
    board.textContent = (showBoard && job.board_id) || "";
    board.hidden = !board.textContent;
    root.hidden = false;
  }

  connect(
    {
      "bench.job"(d) {
        take(d);
      },
    },
    {
      open(call) {
        call("bench.job").then(take, () => take(null));
      },
    },
  );
})();
