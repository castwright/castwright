# OBS vs Castwright A/B: ab-1080p-20261227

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
| Exact repeated frames, camera scenes (%) | 23.6 (21.59, 25.6) | 0.0 (0.0, 0.0) |
| Exact repeated frames, all scenes (%) | 27.7 (29.1, 26.3) | 0.2 (0.2, 0.1) |
| App CPU, % of one core (mean) | 129.9 (128.0, 131.9) | 139.8 (136.1, 143.4) |
| App CPU, % of one core (p95) | 156.4 (154.0, 158.8) | 192.0 (186.0, 198.0) |
| System CPU, % of all cores | 81.4 (79.8, 83.1) | 67.2 (64.0, 70.4) |
| GPU busy % (whole GPU incl. KWin, mean) | 99.0 (99.0, 99.0) | 99.0 (99.0, 99.0) |
| GPU busy % (p95) | 99.0 (99, 99) | 99.0 (99, 99) |
| App GFX time, % of wall | 18.2 (18.6, 17.8) | 16.6 (16.6, 16.7) |
| App encode time, % of wall | 41.0 (41.1, 40.8) | 47.5 (47.6, 47.4) |
| App memory, PSS MiB | 887.0 (883.3, 890.6) | 1235.9 (1263.9, 1207.9) |
| App VRAM MiB | 439.2 (383.9, 494.6) | 355.8 (254.4, 457.1) |
| App GTT MiB | 138.3 (190.7, 85.9) | 221.3 (333.7, 109.0) |
| Processes | 21.0 (21, 21) | 39.0 (39, 39) |
| Self-reported render skipped | 221.5 (269, 174) | 0.0 (0, 0) |
| Self-reported output skipped | 3316.0 (3900, 2732) | 0.0 (0, 0) |
