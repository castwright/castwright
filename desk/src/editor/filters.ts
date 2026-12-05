// SPDX-License-Identifier: AGPL-3.0-or-later
// An item's filters in the scene editor: the kinds the engine offers (`filters.list`), new
// filters from their defaults, and the set-item patches that add, remove, switch off and on,
// reorder and change them. A filter switched off moves to the item's `filters_off`, kept with
// its settings and not drawn, as obs-websocket's SetSourceFilterEnabled does.

import type { SceneItem } from "./model";

/** A filter as the config holds it: its kind in `type`, then its settings. */
export type Filter = { type: string; [setting: string]: unknown };

export interface FilterParam {
  name: string;
  /** `number`, `color` (`#rrggbb`) or `path`. */
  kind: string;
  default?: unknown;
  min?: number;
  max?: number;
}

export interface FilterKind { type: string; about: string; params: FilterParam[] }

/** One row of the filter list: on ones first, in drawing order, then the switched-off ones. */
export interface FilterEntry { filter: Filter; on: boolean; index: number }

export type FilterPatch = { filters?: Filter[]; filters_off?: Filter[] };

const onOf = (item: SceneItem): Filter[] => (Array.isArray(item.filters) ? (item.filters as Filter[]) : []);
const offOf = (item: SceneItem): Filter[] => (Array.isArray(item.filters_off) ? (item.filters_off as Filter[]) : []);

export function filterEntries(item: SceneItem): FilterEntry[] {
  return [
    ...onOf(item).map((filter, index) => ({ filter, on: true, index })),
    ...offOf(item).map((filter, index) => ({ filter, on: false, index })),
  ];
}

/** A new filter of `kind`, with every setting that has a default. Paths start empty, for the
 * user to fill in (the engine refuses a mask or LUT without one). */
export function newFilter(kind: FilterKind, values: Record<string, unknown> = {}): Filter {
  const f: Filter = { type: kind.type };
  for (const p of kind.params) {
    const v = values[p.name] ?? p.default;
    if (v !== undefined && v !== null && v !== "") f[p.name] = v;
  }
  return f;
}

export const addFilter = (item: SceneItem, f: Filter): FilterPatch => ({ filters: [...onOf(item), f] });

export function removeFilter(item: SceneItem, e: FilterEntry): FilterPatch {
  return e.on
    ? { filters: onOf(item).filter((_, i) => i !== e.index) }
    : { filters_off: offOf(item).filter((_, i) => i !== e.index) };
}

/** Switches a filter off (to the end of `filters_off`) or back on (to the end of `filters`). */
export function toggleFilter(item: SceneItem, e: FilterEntry): FilterPatch {
  const on = onOf(item), off = offOf(item);
  return e.on
    ? { filters: on.filter((_, i) => i !== e.index), filters_off: [...off, e.filter] }
    : { filters: [...on, e.filter], filters_off: off.filter((_, i) => i !== e.index) };
}

/** Moves an on filter one place earlier (`-1`) or later (`1`) in drawing order; `null` at an end
 * or for a switched-off one. */
export function moveFilter(item: SceneItem, e: FilterEntry, by: -1 | 1): FilterPatch | null {
  const on = [...onOf(item)];
  const to = e.index + by;
  if (!e.on || to < 0 || to >= on.length) return null;
  [on[e.index], on[to]] = [on[to], on[e.index]];
  return { filters: on };
}

/** Changes one setting. An empty value removes it, so the engine's default applies; a number
 * outside the kind's range is clamped into it. */
export function setFilterParam(item: SceneItem, e: FilterEntry, p: FilterParam, raw: string): FilterPatch | null {
  let value: unknown = raw.trim();
  if (p.kind === "number") {
    if (value === "") value = undefined;
    else {
      const n = Number(value);
      if (!Number.isFinite(n)) return null;
      value = Math.min(p.max ?? Infinity, Math.max(p.min ?? -Infinity, n));
    }
  } else if (value === "") {
    value = undefined;
  }
  const next: Filter = { ...e.filter };
  if (value === undefined) delete next[p.name];
  else next[p.name] = value;
  const list = [...(e.on ? onOf(item) : offOf(item))];
  list[e.index] = next;
  return e.on ? { filters: list } : { filters_off: list };
}

/** A setting's value for its field: what the filter has, else its default, else blank. */
export function paramValue(f: Filter, p: FilterParam): string {
  const v = f[p.name] ?? p.default;
  return v === undefined || v === null ? "" : String(v);
}

/** "image-mask" → "Image mask". */
export const kindLabel = (type: string): string => {
  const s = type.replace(/-/g, " ");
  return s.charAt(0).toUpperCase() + s.slice(1);
};
