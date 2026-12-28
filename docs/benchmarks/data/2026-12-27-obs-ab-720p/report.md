# OBS vs Castwright A/B: ab-720p-20261227

Browser pages in each config:

- obs 13: Alerts Twitch Native 800x600, Burnwright Card 400x140, Castwright Alerts 513x432, Castwright Poll 1920x1080, Chat Avatars 1920x300, Chat Overlay 450x700, Emote Effects 1920x1080, HUD Instrument 400x360, HUD Job Card 400x200, HUD Meter 400x200, Intro Screen 1920x1080, Now Playing 600x90, Outro Screen 1920x1080
- castwright 13: burnwright-card 400x140, chat-avatars 1920x300, chat-overlay 450x700, cw-alerts 513x432, cw-poll 1920x1080, emote-effects 1920x1080, hud-job-card 400x200, hud-meter 400x200, hud-power-graph 400x360, intro-screen 1920x1080, now-playing 600x90, outro-screen 1920x1080, twitch-alerts 800x600
- Spritewright's (obs: Chat Avatars, obs: Emote Effects, castwright: emote-effects, castwright: chat-avatars) show spritewright 0.18.0, demo of 20 chatters, fresh each round

Mean over rounds; each round's value in brackets.

| Metric | obs | castwright |
|---|---|---|
| Received fps (avg) | 30.0 (30.0, 30.0) | 30.0 (30.0, 30.0) |
| Received fps (worst 3 s) | 30.0 (30.0, 30.0) | 30.0 (30.0, 30.0) |
| Received gaps > 1.5 frames | 0.0 (0, 0) | 0.0 (0, 0) |
| Longest gap (ms) | 34.0 (34.0, 34.0) | 34.0 (34.0, 34.0) |
| Exact repeated frames, camera scenes (%) | 19.3 (21.46, 17.2) | 0.0 (0.0, 0.0) |
| Exact repeated frames, all scenes (%) | 22.0 (24.1, 19.9) | 11.8 (11.9, 11.7) |
| App CPU, % of one core (mean) | 125.1 (127.1, 123.1) | 137.9 (140.3, 135.4) |
| App CPU, % of one core (p95) | 157.0 (160.0, 154.0) | 208.5 (225.0, 192.0) |
| System CPU, % of all cores | 82.8 (82.9, 82.6) | 70.4 (72.4, 68.4) |
| GPU busy % (whole GPU incl. KWin, mean) | 99.0 (99.0, 99.0) | 99.0 (99.0, 99.0) |
| GPU busy % (p95) | 99.0 (99, 99) | 99.0 (99, 99) |
| App GFX time, % of wall | 17.9 (17.8, 17.9) | 19.9 (20.2, 19.6) |
| App encode time, % of wall | 18.9 (18.9, 18.9) | 21.8 (21.8, 21.8) |
| App memory, PSS MiB | 884.4 (887.5, 881.3) | 1218.8 (1197.7, 1239.9) |
| App VRAM MiB | 453.1 (448.2, 458.0) | 491.8 (489.1, 494.5) |
| App GTT MiB | 73.5 (73.7, 73.3) | 107.4 (106.9, 107.9) |
| Processes | 21.0 (21, 21) | 39.0 (39, 39) |
| Self-reported render skipped | 145.0 (173, 117) | 1.0 (2, 0) |
| Self-reported output skipped | 1729.5 (2042, 1417) | 0.0 (0, 0) |
