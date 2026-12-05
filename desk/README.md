# Castwright desk

The desktop UI for a Castwright engine: a dock of panels you arrange the way OBS lets you, built with Tauri 2 and [dockview](https://dockview.dev). It's an API client like the control page and the Stream Deck plugin — it talks to an engine on the same machine or across the LAN the same way, over the native API's WebSocket.

## Panels

| Panel | What it does |
|---|---|
| **Program** | Live preview of the program: an MJPEG stream from `/preview`, sized to the panel (320–1280 px wide, 10 fps). It stops while the panel is hidden, so a tab you're not looking at costs the engine nothing. |
| **Scenes** | Puts a scene on program, cut or fade. The one on program is lit. |
| **Mixer** | Every audio strip: mute, fader, peak meter. |
| **Sources** | Each source's health — live, starting, stalled, offline and why, retries. |
| **Destinations** | Each output and recording, plus the encoders while live: bitrate, backlog, reconnects. |
| **Stats** | On-air and recording clocks, program frame rate, CPU, GPU memory. |

**Go live** in the top bar is a hold (1.2 s), the same as the control page. Preflight problems show under the bar before you go; a refusal offers **Go live anyway**.

Drag a tab to rearrange: into another group, or onto an edge to split. With a mouse it's a plain drag; on a touchscreen it's a short press, then move — a long hold is a long-press, not a drag. The layout is saved per engine and comes back on restart; **Reset layout** puts it back to the default.

**Theme…** picks how the desk looks, with each theme previewed as you pick it. It also adds a theme from a file or a web address, exports one, and opens a token editor for colours, fonts, corners and spacing. The engine checks every theme, so none can load anything from the network or run script. The choice is remembered on that desk. See [`themes/README.md`](../themes/README.md#in-the-desk).

## Connecting

The first start asks which engine. Paste the link `castwright-engine control-url` prints on the engine machine, or enter the address (`http://192.168.7.112:4466`) and the token. The engine has to listen on the LAN for a desk on another machine: `CASTWRIGHT_BIND=0.0.0.0:4466`.

The address goes in the desk's config folder. The token goes in the OS keychain — Keychain on macOS, Secret Service on Linux — never a file.

## On the G11

A desk started by a script can skip the keychain. Set `CASTWRIGHT_DESK_URL` to the engine's address and `CASTWRIGHT_DESK_TOKEN_FILE` to a file holding its token, the same way the engine reads `CASTWRIGHT_API_TOKEN_FILE`.

WebKitGTK's GPU compositing costs about 300 MiB of VRAM on the G11's Vega 8 and buys nothing the desk draws, so the desk turns it off on Linux (about 12 MiB instead). `CASTWRIGHT_DESK_GPU=1` turns it back on.

The window remembers where it was. Put it on the small display once and it opens there.

## Developing

```bash
npm install
npm test             # vitest: the engine client, layout storage, formatting
npm run typecheck
npm run tauri dev    # the desk in a Tauri window, Vite on :1420
npm run dev          # or just the page in a browser
```

Linux needs Tauri's prerequisites (`libwebkit2gtk-4.1-dev`, `libxdo-dev`, `libssl-dev`, `librsvg2-dev`) and `libdbus-1-dev` for the keychain.

`src-tauri` is its own Cargo workspace, so building the engine never pulls in WebKitGTK. CI runs the desk as its own job.

## Not here yet

URL docks (chat, overlays) as native child webviews and pop-out windows (castwright/castwright#162), the scene editor (castwright/castwright#95) and layouts per stream type and per rig profile.
