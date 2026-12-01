# R9 spike — dockview in Tauri

Throwaway. Answers castwright/castwright#12: can dockview pop panels out into real Tauri windows, keep URL panels alive, and round-trip a layout?

```bash
npm install
npx vite --port 1420 &
(cd src-tauri && cargo build)
CW_SELFTEST=1 ./src-tauri/target/debug/castwright-spike-r9   # drives itself, prints [selftest] lines, exits
```

Without `CW_SELFTEST` it opens normally with Pop out / Save / Restore buttons.

The Rust side builds every window itself and answers `window.open` through `on_new_window`, so the pop-out is scriptable — pattern from dockview's MIT-licensed `dockview-tauri-demo`.

## Result (macOS 26, WKWebView, dockview-core 8.11, Tauri 2.11)

| Step | Result |
|---|---|
| Move a URL panel (`renderer: 'always'`) within the window | No reload |
| `addPopoutGroup` | Native Tauri window `popout-0` created; **iframe reloads once** |
| `toJSON` | Popout group serialized |
| `clear()` + `fromJSON` | Popout restored in a new window — **old `popout-0` left orphaned**; iframe reloads again |

Not covered: Linux (WebKitGTK), touch drag on a tablet.
