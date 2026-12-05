// SPDX-License-Identifier: AGPL-3.0-or-later
import { describe, expect, it } from "vitest";
import { forgetLayout, loadLayout, saveLayout, type LayoutStore } from "../src/layout";

const memory = (): LayoutStore & { data: Map<string, string> } => {
  const data = new Map<string, string>();
  return { data, getItem: (k) => data.get(k) ?? null, setItem: (k, v) => void data.set(k, v), removeItem: (k) => void data.delete(k) };
};

describe("layout storage", () => {
  it("keeps one layout per engine", () => {
    const s = memory();
    const a = { grid: { root: {}, height: 1, width: 1, orientation: "HORIZONTAL" }, panels: { scenes: {} } } as any;
    saveLayout(s, "http://a:1", a);
    expect(loadLayout(s, "http://a:1")).toEqual(a);
    expect(loadLayout(s, "http://b:1")).toBeNull();
    forgetLayout(s, "http://a:1");
    expect(loadLayout(s, "http://a:1")).toBeNull();
  });
  it("ignores junk", () => {
    const s = memory();
    s.setItem("castwright-desk-layout:http://a:1", "{not json");
    expect(loadLayout(s, "http://a:1")).toBeNull();
    s.setItem("castwright-desk-layout:http://a:1", JSON.stringify({ hello: 1 }));
    expect(loadLayout(s, "http://a:1")).toBeNull();
  });
});
