// SPDX-License-Identifier: AGPL-3.0-or-later
import { describe, expect, it } from "vitest";
import {
  addFilter, filterEntries, kindLabel, moveFilter, newFilter, paramValue, removeFilter, setFilterParam, toggleFilter,
  type FilterKind,
} from "../src/editor/filters";
import type { SceneItem } from "../src/editor/model";

// As `filters.list` describes them.
const mask: FilterKind = { type: "image-mask", about: "", params: [{ name: "path", kind: "path" }] };
const color: FilterKind = {
  type: "color", about: "",
  params: [
    { name: "multiply", kind: "color" },
    { name: "brightness", kind: "number", default: 0, min: -1, max: 1 },
    { name: "opacity", kind: "number", default: 1, min: 0, max: 1 },
  ],
};

const item = (): SceneItem => ({
  source: "pixy",
  filters: [{ type: "image-mask", path: "/m.png" }, { type: "sharpen", amount: 0.2 }],
  filters_off: [{ type: "lut", path: "/l.cube" }],
});

describe("filters", () => {
  it("lists the on filters in order, then the switched-off ones", () => {
    expect(filterEntries(item()).map((e) => [e.filter.type, e.on, e.index])).toEqual([
      ["image-mask", true, 0], ["sharpen", true, 1], ["lut", false, 0],
    ]);
    expect(filterEntries({ source: "x" })).toEqual([]);
  });

  it("makes a new filter from the kind's defaults and the form's values", () => {
    expect(newFilter(color)).toEqual({ type: "color", brightness: 0, opacity: 1 });
    expect(newFilter(mask, { path: "/srv/round.png" })).toEqual({ type: "image-mask", path: "/srv/round.png" });
    expect(newFilter(mask, { path: "" })).toEqual({ type: "image-mask" });
  });

  it("adds at the end and removes from the right list", () => {
    expect(addFilter({ source: "x" }, { type: "sharpen" })).toEqual({ filters: [{ type: "sharpen" }] });
    const [, sharpen, lut] = filterEntries(item());
    expect(removeFilter(item(), sharpen)).toEqual({ filters: [{ type: "image-mask", path: "/m.png" }] });
    expect(removeFilter(item(), lut)).toEqual({ filters_off: [] });
  });

  it("switches a filter off and back on, keeping its settings", () => {
    const [maskEntry, , lut] = filterEntries(item());
    expect(toggleFilter(item(), maskEntry)).toEqual({
      filters: [{ type: "sharpen", amount: 0.2 }],
      filters_off: [{ type: "lut", path: "/l.cube" }, { type: "image-mask", path: "/m.png" }],
    });
    expect(toggleFilter(item(), lut)).toEqual({
      filters: [{ type: "image-mask", path: "/m.png" }, { type: "sharpen", amount: 0.2 }, { type: "lut", path: "/l.cube" }],
      filters_off: [],
    });
  });

  it("reorders on filters, not past the ends and not switched-off ones", () => {
    const [first, second, off] = filterEntries(item());
    expect(moveFilter(item(), first, 1)).toEqual({ filters: [{ type: "sharpen", amount: 0.2 }, { type: "image-mask", path: "/m.png" }] });
    expect(moveFilter(item(), first, -1)).toBeNull();
    expect(moveFilter(item(), second, 1)).toBeNull();
    expect(moveFilter(item(), off, -1)).toBeNull();
  });

  it("changes a setting, clamping numbers and dropping blanks", () => {
    const it: SceneItem = { source: "x", filters: [{ type: "color", brightness: 0.1 }] };
    const [e] = filterEntries(it);
    const brightness = color.params[1], multiply = color.params[0];
    expect(setFilterParam(it, e, brightness, "5")).toEqual({ filters: [{ type: "color", brightness: 1 }] });
    expect(setFilterParam(it, e, brightness, "")).toEqual({ filters: [{ type: "color" }] });
    expect(setFilterParam(it, e, brightness, "lots")).toBeNull();
    expect(setFilterParam(it, e, multiply, " #999999 ")).toEqual({ filters: [{ type: "color", brightness: 0.1, multiply: "#999999" }] });
    // A switched-off filter's setting changes in filters_off.
    const [, , lut] = filterEntries(item());
    expect(setFilterParam(item(), lut, { name: "path", kind: "path" }, "/other.cube")).toEqual({ filters_off: [{ type: "lut", path: "/other.cube" }] });
  });

  it("shows a setting's value or default, and names kinds", () => {
    expect(paramValue({ type: "color" }, color.params[2])).toBe("1");
    expect(paramValue({ type: "color" }, color.params[0])).toBe("");
    expect(kindLabel("image-mask")).toBe("Image mask");
  });
});
