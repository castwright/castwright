// SPDX-License-Identifier: AGPL-3.0-or-later
// Tell the Castwright engine which app just got focus. Wayland doesn't show other apps'
// windows to the engine; KWin sees them. The engine's [auto_switch] decides what, if
// anything, to switch to; this only reports.
//
// Only app windows and their dialogs count: panels, popups, the desktop and KRunner come
// and go without being a change of what you're working in. If the engine isn't running
// (or has no [auto_switch]) the call fails and nothing happens.

function report(w) {
    if (!w || !(w.normalWindow || w.dialog)) {
        return;
    }
    callDBus("io.github.castwright.AutoSwitch", "/AutoSwitch", "io.github.castwright.AutoSwitch",
             "Focus", String(w.resourceClass || ""), String(w.desktopFileName || ""));
}

workspace.windowActivated.connect(report);
