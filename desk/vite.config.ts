// SPDX-License-Identifier: AGPL-3.0-or-later
import { defineConfig } from "vitest/config";

// Tauri expects a fixed port, and a build its webviews can run (WebKitGTK on Linux, WKWebView
// on macOS).
export default defineConfig({
  clearScreen: false,
  server: { port: 1420, strictPort: true, host: process.env.TAURI_DEV_HOST || false },
  envPrefix: ["VITE_", "TAURI_ENV_"],
  build: { target: ["es2022", "safari16"], sourcemap: false },
  test: { include: ["test/**/*.test.ts"] },
});
