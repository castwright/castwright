// SPDX-License-Identifier: AGPL-3.0-or-later
import { describe, expect, it, vi } from "vitest";
import type { LayoutStore } from "../src/layout";
import { LayoutSync, type Dock, type Remote } from "../src/layoutsync";

const memory = (): LayoutStore & { data: Map<string, string> } => {
  const data = new Map<string, string>();
  return { data, getItem: (k) => data.get(k) ?? null, setItem: (k, v) => void data.set(k, v), removeItem: (k) => void data.delete(k) };
};
const layout = (name: string) => ({ grid: { root: {}, height: 1, width: 1, orientation: "HORIZONTAL" }, panels: { [name]: {} } }) as any;
const DEFAULT = layout("default");

function fakeDock(): Dock & { current: any } {
  const d = { current: null as any, toJSON: () => d.current, show: (l: any) => { d.current = l ?? DEFAULT; } };
  return d;
}

function fakeEngine(stored: Record<string, any> | null) {
  const calls: [string, any][] = [];
  const e: Remote = {
    call: async <T,>(method: string, params: any): Promise<T> => {
      calls.push([method, params]);
      if (!stored) throw new Error("this engine keeps no layouts");
      if (method === "profiles.layout.get") return { profile: params.profile, layout: stored[params.profile] ?? null } as T;
      stored[params.profile] = params.layout;
      return {} as T;
    },
  };
  return { e, calls, stored };
}

describe("layout sync", () => {
  it("shows the profile's layout from the engine", async () => {
    const dock = fakeDock();
    const { e } = fakeEngine({ show: layout("a") });
    const s = new LayoutSync(dock, e, memory(), "http://x:1");
    await s.load("show");
    expect(dock.current).toEqual(layout("a"));
  });

  it("falls back to the local copy, then the default", async () => {
    const dock = fakeDock(), store = memory();
    store.setItem("castwright-desk-layout:http://x:1#show", JSON.stringify(layout("local")));
    const s = new LayoutSync(dock, fakeEngine({}).e, store, "http://x:1");
    await s.load("show");
    expect(dock.current).toEqual(layout("local"));
    await s.load("other");
    expect(dock.current).toEqual(DEFAULT);
  });

  it("saves to the engine and locally, but not what it just showed", async () => {
    const dock = fakeDock(), store = memory();
    const { e, calls, stored } = fakeEngine({ show: layout("a") });
    const s = new LayoutSync(dock, e, store, "http://x:1");
    await s.load("show");
    await s.save();
    expect(calls.filter(([m]) => m === "profiles.layout.set")).toHaveLength(0);
    dock.current = layout("moved");
    await s.save();
    expect(stored!.show).toEqual(layout("moved"));
    expect(JSON.parse(store.getItem("castwright-desk-layout:http://x:1#show")!)).toEqual(layout("moved"));
  });

  it("keeps working locally when the engine stores no layouts", async () => {
    const dock = fakeDock(), store = memory();
    const { e, calls } = fakeEngine(null);
    const s = new LayoutSync(dock, e, store, "http://x:1");
    await s.load(null);
    dock.current = layout("moved");
    await s.save();
    expect(calls.map(([m]) => m)).toEqual(["profiles.layout.get"]);
    expect(store.getItem("castwright-desk-layout:http://x:1#default")).toContain("moved");
  });

  it("follows another desk's change but ignores its own", async () => {
    const dock = fakeDock();
    const eng = fakeEngine({ show: layout("a") });
    const s = new LayoutSync(dock, eng.e, memory(), "http://x:1");
    await s.load("show");
    dock.current = layout("mine");
    await s.save();
    const show = vi.spyOn(dock, "show");
    await s.changedElsewhere("show");
    expect(show).not.toHaveBeenCalled();
    eng.stored!.show = layout("theirs");
    await s.changedElsewhere("show");
    expect(dock.current).toEqual(layout("theirs"));
    await s.changedElsewhere("other");
    expect(dock.current).toEqual(layout("theirs"));
  });

  it("lets the last profile switch win", async () => {
    const dock = fakeDock();
    let release!: () => void;
    const slow = new Promise<void>((r) => { release = r; });
    const e: Remote = {
      call: async <T,>(_m: string, p: any): Promise<T> => {
        if (p.profile === "first") await slow;
        return { layout: layout(p.profile) } as T;
      },
    };
    const s = new LayoutSync(dock, e, memory(), "http://x:1");
    const first = s.load("first");
    await s.load("second");
    release();
    await first;
    expect(dock.current).toEqual(layout("second"));
  });

  it("resets to the default and saves it", async () => {
    const dock = fakeDock();
    const eng = fakeEngine({ show: layout("a") });
    const s = new LayoutSync(dock, eng.e, memory(), "http://x:1");
    await s.load("show");
    await s.reset();
    expect(dock.current).toEqual(DEFAULT);
    expect(eng.stored!.show).toEqual(DEFAULT);
  });
});

describe("stream type layouts", () => {
  it("shows the stream type's layout over the profile's, and saves to it", async () => {
    const dock = fakeDock();
    const { e, stored } = fakeEngine({ show: layout("profile"), repair: layout("repair") });
    let key: string | null = "repair";
    const s = new LayoutSync(dock, { ...e, layoutKey: () => key }, memory(), "http://x:1");
    await s.load("show");
    expect(dock.current).toEqual(layout("repair"));
    dock.current = layout("moved");
    await s.save();
    expect(stored!.repair).toEqual(layout("moved"));
    expect(stored!.show).toEqual(layout("profile"));
    // The type is cleared: back to the profile's.
    key = null;
    await s.load("show");
    expect(dock.current).toEqual(layout("profile"));
  });
});
