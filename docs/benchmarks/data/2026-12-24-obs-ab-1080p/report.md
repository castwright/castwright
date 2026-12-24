# OBS vs Castwright A/B: ab-1080p-20261224

Browser pages in each config:

- obs 13: Alerts Twitch Native 800x600, Burnwright Card 400x140, Castwright Alerts 513x432, Castwright Poll 1920x1080, Chat Avatars 1920x300, Chat Overlay 450x700, Emote Effects 1920x1080, HUD Instrument 400x360, HUD Job Card 400x200, HUD Meter 400x200, Intro Screen 1920x1080, Now Playing 600x90, Outro Screen 1920x1080
- castwright 13: burnwright-card 400x140, chat-avatars 1920x300, chat-overlay 450x700, cw-alerts 513x432, cw-poll 1920x1080, emote-effects 1920x1080, hud-job-card 400x200, hud-meter 400x200, hud-power-graph 400x360, intro-screen 1920x1080, now-playing 600x90, outro-screen 1920x1080, twitch-alerts 800x600
- Spritewright's (obs: Chat Avatars, obs: Emote Effects, castwright: emote-effects, castwright: chat-avatars) show spritewright 0.15.0, demo of 20 chatters, fresh each round

Mean over rounds; each round's value in brackets.

| Metric | obs | castwright |
|---|---|---|
| Received fps (avg) | 30.0 (30.0, 30.0) | 30.0 (30.0, 30.0) |
| Received fps (worst 3 s) | 30.0 (30.0, 30.0) | 29.8 (30.0, 29.67) |
| Received gaps > 1.5 frames | 0.0 (0, 0) | 0.5 (0, 1) |
| Longest gap (ms) | 34.0 (34.0, 34.0) | 50.0 (34.0, 66.0) |
| Exact repeated frames, camera scenes (%) | 8.0 (15.94, 0.0) | 0.0 (0.0, 0.0) |
| Exact repeated frames, all scenes (%) | 16.3 (20.9, 11.7) | 0.2 (0.3, 0.2) |
| App CPU, % of one core (mean) | 130.2 (132.8, 127.6) | 214.0 (214.7, 213.3) |
| App CPU, % of one core (p95) | 175.0 (168.0, 182.0) | 362.9 (364.9, 360.9) |
| System CPU, % of all cores | 71.0 (77.9, 64.1) | 71.2 (71.2, 71.3) |
| GPU busy % (whole GPU incl. KWin, mean) | 99.0 (99.0, 99.0) | 99.0 (99.0, 99.0) |
| GPU busy % (p95) | 99.0 (99, 99) | 99.0 (99, 99) |
| App GFX time, % of wall | 15.4 (17.2, 13.7) | 15.9 (15.9, 16.0) |
| App encode time, % of wall | 40.7 (40.8, 40.6) | 47.4 (47.4, 47.4) |
| App memory, PSS MiB | 893.3 (891.6, 895.0) | 1202.5 (1208.6, 1196.5) |
| App VRAM MiB | 483.9 (482.0, 485.8) | 252.3 (252.3, 252.3) |
| App GTT MiB | 84.1 (85.1, 83.1) | 91.3 (91.5, 91.1) |
| Processes | 21.0 (21, 21) | 33.0 (33, 33) |
| Self-reported render skipped | 88.0 (176, 0) | 3.5 (3, 4) |
| Self-reported output skipped | 1051.5 (2103, 0) | 0.5 (0, 1) |
