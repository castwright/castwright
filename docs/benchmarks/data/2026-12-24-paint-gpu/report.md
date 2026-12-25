# OBS vs Castwright A/B: paint-20261224

Browser pages in each config:

- obs 13: Alerts Twitch Native 800x600, Burnwright Card 400x140, Castwright Alerts 513x432, Castwright Poll 1920x1080, Chat Avatars 1920x300, Chat Overlay 450x700, Emote Effects 1920x1080, HUD Instrument 400x360, HUD Job Card 400x200, HUD Meter 400x200, Intro Screen 1920x1080, Now Playing 600x90, Outro Screen 1920x1080
- castwright 13: burnwright-card 400x140, chat-avatars 1920x300, chat-overlay 450x700, cw-alerts 513x432, cw-poll 1920x1080, emote-effects 1920x1080, hud-job-card 400x200, hud-meter 400x200, hud-power-graph 400x360, intro-screen 1920x1080, now-playing 600x90, outro-screen 1920x1080, twitch-alerts 800x600
- WARNING: nothing answers on 127.0.0.1:3131, so these don't load (OBS: blank, Castwright: an error page): obs: Chat Overlay
- WARNING: nothing answers on 127.0.0.1:4466, so these don't load (OBS: blank, Castwright: an error page): obs: Castwright Alerts, obs: Castwright Poll
- Spritewright's (obs: Chat Avatars, obs: Emote Effects, castwright: emote-effects, castwright: chat-avatars) show spritewright 0.15.0, demo of 20 chatters, fresh each round

Mean over rounds; each round's value in brackets.

| Metric | castwright-avatars | castwright-both | castwright-cpu | castwright-none |
|---|---|---|---|---|
| Received fps (avg) | 30.0 (30.0, 30.0) | 30.0 (30.0, 30.0) | 30.0 (30.0, 30.0) | 30.0 (30.0, 30.0) |
| Received fps (worst 3 s) | 30.0 (30.0, 30.0) | 30.0 (30.0, 30.0) | 30.0 (30.0, 30.0) | 30.0 (30.0, 30.0) |
| Received gaps > 1.5 frames | 0.0 (0, 0) | 0.0 (0, 0) | 0.0 (0, 0) | 0.0 (0, 0) |
| Longest gap (ms) | 34.0 (34.0, 34.0) | 34.0 (34.0, 34.0) | 34.0 (34.0, 34.0) | 34.0 (34.0, 34.0) |
| Exact repeated frames, camera scenes (%) | 0.0 (0.0, 0.0) | 0.0 (0.0, 0.0) | 0.0 (0.0, 0.0) | 0.0 (0.0, 0.0) |
| Exact repeated frames, all scenes (%) | 0.0 (0.0, 0.0) | 0.0 (0.0, 0.0) | 0.0 (0.0, 0.0) | 0.0 (0.0, 0.0) |
| App CPU, % of one core (mean) | 251.4 (247.0, 255.9) | 204.0 (203.0, 205.0) | 257.4 (254.1, 260.6) | 176.2 (177.1, 175.4) |
| App CPU, % of one core (p95) | 359.4 (353.9, 364.8) | 248.4 (247.9, 249.0) | 364.9 (364.9, 364.9) | 201.0 (205.0, 197.0) |
| System CPU, % of all cores | 67.4 (66.5, 68.3) | 60.5 (60.8, 60.2) | 67.4 (66.8, 68.0) | 55.1 (55.9, 54.3) |
| GPU busy % (whole GPU incl. KWin, mean) | 99.0 (99.0, 99.0) | 99.0 (99.0, 99.0) | 99.0 (99.0, 99.0) | 99.0 (99.0, 99.0) |
| GPU busy % (p95) | 99.0 (99, 99) | 99.0 (99, 99) | 99.0 (99, 99) | 99.0 (99, 99) |
| App GFX time, % of wall | 21.1 (20.8, 21.3) | 21.9 (21.8, 21.9) | 20.4 (20.2, 20.7) | 16.0 (16.4, 15.7) |
| App encode time, % of wall | 47.2 (47.2, 47.2) | 47.2 (47.2, 47.2) | 47.2 (47.2, 47.2) | 47.2 (47.2, 47.2) |
| App memory, PSS MiB | 1359.3 (1369.3, 1349.3) | 1292.1 (1290.6, 1293.6) | 1244.7 (1244.4, 1244.9) | 1143.6 (1147.7, 1139.5) |
| App VRAM MiB | 344.4 (346.3, 342.4) | 478.6 (475.8, 481.4) | 252.3 (252.3, 252.3) | 252.3 (252.3, 252.3) |
| App GTT MiB | 113.0 (114.9, 111.0) | 112.3 (111.7, 112.9) | 93.7 (90.5, 96.8) | 96.0 (101.4, 90.5) |
| Processes | 40.5 (40, 41) | 40.5 (41, 40) | 34.0 (34, 34) | 34.0 (34, 34) |
| Self-reported render skipped | 0.5 (0, 1) | 0.0 (0, 0) | 1.0 (0, 2) | 0.0 (0, 0) |
| Self-reported output skipped | 0.0 (0, 0) | 0.0 (0, 0) | 0.0 (0, 0) | 0.0 (0, 0) |
