// SPDX-License-Identifier: AGPL-3.0-or-later
import { describe, expect, it } from "vitest";
import { fits } from "../src/layout";
import { defaultTitle, dockUrl, isUrlDockParams, newDockId, placement, samePlacement, urlDocks } from "../src/urldock";

const layout = (panels: Record<string, unknown>) =>
  ({ grid: { root: {}, height: 1, width: 1, orientation: "HORIZONTAL" }, panels }) as any;

const none = { hidden: false, popped: false, covered: false, dragging: false };

describe("URL dock addresses", () => {
  it("takes web pages and gives a bare host https", () => {
    expect(dockUrl("https://chat.example/room?x=1")).toBe("https://chat.example/room?x=1");
    expect(dockUrl(" http://127.0.0.1:8090 ")).toBe("http://127.0.0.1:8090/");
    expect(dockUrl("streamelements.com/overlay")).toBe("https://streamelements.com/overlay");
  });
  it("refuses anything that isn't one", () => {
    for (const bad of ["", "   ", "file:///etc/passwd", "javascript:alert(1)", "tauri://localhost", "https://"]) {
      expect(dockUrl(bad), bad).toBeNull();
    }
  });
  it("titles a dock by its host", () => {
    expect(defaultTitle("https://chat.example:8443/x")).toBe("chat.example:8443");
    expect(defaultTitle("nonsense")).toBe("nonsense");
  });
  it("makes ids the shell takes as labels", () => {
    const id = newDockId();
    expect(id).toMatch(/^url-[0-9a-z]{8}$/);
    expect(newDockId(() => 0)).toBe("url-00000000");
    expect(newDockId(() => 0.999)).toBe("url-zzzzzzzz");
  });
});

describe("URL docks in a saved layout", () => {
  const saved = layout({
    preview: { contentComponent: "preview", title: "Program" },
    "url-chat0001": { contentComponent: "url", title: "Chat", params: { url: "https://chat.example/" } },
    "url-se000001": { contentComponent: "url", params: { url: "https://streamelements.com/" } },
  });
  it("carries each dock's URL and title", () => {
    expect(urlDocks(saved)).toEqual([
      { id: "url-chat0001", url: "https://chat.example/", title: "Chat" },
      { id: "url-se000001", url: "https://streamelements.com/", title: "streamelements.com" },
    ]);
  });
  it("fits the desk with docks, not with a dock missing its address or an unknown panel", () => {
    expect(fits(saved)).toBe(true);
    expect(fits(layout({ "url-x": { contentComponent: "url", params: {} } }))).toBe(false);
    expect(fits(layout({ "url-x": { contentComponent: "url", params: { url: "file:///x" } } }))).toBe(false);
    expect(fits(layout({ weird: { contentComponent: "weird" } }))).toBe(false);
    expect(isUrlDockParams({ url: "https://a.b" })).toBe(true);
    expect(isUrlDockParams(null)).toBe(false);
  });
});

describe("where a dock's webview goes", () => {
  const r = { left: 10.4, top: 50.6, width: 300.2, height: 200.5 };
  it("covers its slot in whole pixels", () => {
    expect(placement(r, none)).toEqual({ x: 10, y: 51, w: 301, h: 200, show: true });
  });
  it("hides behind a hidden tab, a pop-out, a dialog or a drag, and when there's no slot", () => {
    for (const k of ["hidden", "popped", "covered", "dragging"] as const) {
      expect(placement(r, { ...none, [k]: true }).show, k).toBe(false);
    }
    expect(placement(null, none).show).toBe(false);
    expect(placement({ ...r, width: 0 }, none).show).toBe(false);
  });
  it("only tells the shell about a change", () => {
    const p = placement(r, none);
    expect(samePlacement(null, p)).toBe(false);
    expect(samePlacement(p, { ...p })).toBe(true);
    expect(samePlacement(p, { ...p, x: p.x + 1 })).toBe(false);
    const hidden = placement(r, { ...none, hidden: true });
    expect(samePlacement(hidden, placement(null, none))).toBe(true);
    expect(samePlacement(hidden, p)).toBe(false);
  });
});
