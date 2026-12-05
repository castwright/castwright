# R9 spike — dockview in Tauri

Throwaway. Answers castwright/castwright#12: can dockview pop panels out into real Tauri windows, keep URL panels alive, and round-trip a layout?

```bash
npm install
npx vite --port 1420 &
(cd src-tauri && cargo build)
CW_SELFTEST=1 ./src-tauri/target/debug/castwright-spike-r9   # drives itself, prints [selftest] lines, exits
```

Without `CW_SELFTEST` it opens normally with Pop out / Save / Restore buttons.

`CW_CHILD=1` runs the B.2 variant: the chat panel is an empty slot, and the Rust side lays a native child webview (`public/child.html`) over it. Pop out reparents that webview into its own window; closing the window reparents it back. Needs Tauri's `unstable` feature.

The Rust side builds every window itself and answers `window.open` through `on_new_window`, so the pop-out is scriptable — pattern from dockview's MIT-licensed `dockview-tauri-demo`.

## Result (macOS 26, WKWebView, dockview-core 8.11, Tauri 2.11)

| Step | Result |
|---|---|
| Move a URL panel (`renderer: 'always'`) within the window | No reload |
| `addPopoutGroup` | Native Tauri window `popout-0` created; **iframe reloads once** |
| `toJSON` | Popout group serialized |
| `clear()` + `fromJSON` | Popout restored in a new window — **old `popout-0` left orphaned**; iframe reloads again |

## Result (G11, Ubuntu 26.04, KDE Plasma Wayland, WebKitGTK 2.52.6, Tauri 2.13)

| Step | Result |
|---|---|
| Render and split | Works. The stylesheet now comes from the `dockview` package; `dockview-core` 8.11 doesn't ship it |
| Drag a tab by mouse into another group, or to an edge to split | Works, including moving the iframe panel; no reload |
| `addPopoutGroup` | Needs a user gesture (refused from script); from a click, a native window opens. **Iframe reloads**, and again on re-dock |
| Close the pop-out | Re-docks cleanly; no orphan window |
| `CW_CHILD=1`: child webview over the panel | Follows the panel through resizes and splits. Hidden while an HTML5 drag runs, so drops over it reach the page |
| `CW_CHILD=1`: pop out and re-dock by reparenting | **No reload either way**; the page's JS state carries on |
| VRAM | About 12 MiB with `WEBKIT_DISABLE_COMPOSITING_MODE=1`, 250–345 MiB with GPU compositing |

WebKitGTK paints nothing while the monitor is off (DPMS), so wake it before checking anything visual.

Not covered: touch drag on a tablet.
