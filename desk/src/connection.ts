// SPDX-License-Identifier: AGPL-3.0-or-later
// Where the desk keeps the engine it talks to. In the Tauri shell the address goes in the app's
// config folder and the token in the OS keychain (Keychain on macOS, Secret Service on Linux).
// In a plain browser (development, or a tablet on the LAN) both go in localStorage.

import { invoke } from "@tauri-apps/api/core";
import type { Connection } from "./engine";

const KEY = "castwright-desk-connection";

export const inTauri = (): boolean => "__TAURI_INTERNALS__" in globalThis;

export async function loadConnection(): Promise<Connection | null> {
  if (inTauri()) return invoke<Connection | null>("connection_load");
  try {
    const c = JSON.parse(localStorage.getItem(KEY) || "null");
    return c && typeof c.url === "string" && typeof c.token === "string" ? c : null;
  } catch {
    return null;
  }
}

export async function saveConnection(c: Connection): Promise<void> {
  if (inTauri()) return invoke("connection_save", { connection: c });
  localStorage.setItem(KEY, JSON.stringify(c));
}
