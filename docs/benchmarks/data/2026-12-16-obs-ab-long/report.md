# OBS vs Castwright A/B: ab-long-20261216-021525


## Long run

Each app ran alone for the whole duration. Frames lost count gaps of 60 ms or more; fault windows run from each fault to 60 s after it ended.

| Metric | obs | castwright |
|---|---|---|
| Hours measured | 2.0 | 2.0 |
| Measured window (ends 5 s before the last scene) | 0:00:00–2:00:16 | 0:00:00–2:00:18 |
| Stream stopped at | 2:00:21 | 2:00:23 |
| Cycles of the scene list | 24 | 24 |
| Destination 1: received fps (avg) | 30.0 | 30.0 |
| Destination 1: received fps (worst 3 s) | 30.0 | 30.0 |
| Destination 1: frames lost, whole run | 0 | 0 |
| Destination 1: frames lost outside fault windows | 0 | 0 |
| Destination 1: longest gap outside fault windows (ms) | 0 | 0 |
| Destination 1: exact repeats, camera scenes (%) | 0.07 | 93.34 |
| Destination 1: connections | 1 | 1 |
| Destination 2: received fps (avg) | 30.0 | 30.0 |
| Destination 2: received fps (worst 3 s) | 30.0 | 30.0 |
| Destination 2: frames lost, whole run | 0 | 0 |
| Destination 2: frames lost outside fault windows | 0 | 0 |
| Destination 2: longest gap outside fault windows (ms) | 0 | 0 |
| Destination 2: exact repeats, camera scenes (%) | 0.48 | 93.34 |
| Destination 2: connections | 1 | 1 |
| Second destination active (cycle checks) | 24/24 | 24/24 |
| App CPU, % of one core (mean) | 129.6 | 129.2 |
| System CPU, % of all cores | 66.0 | 43.3 |
| PSS MiB, start → end | 1057.9 → 996.0 | 986.6 → 970.8 |
| PSS MiB per hour (slope) | -33.7 | -32.8 |
| VRAM MiB, start → end | 453.1 → 482.8 | 366.8 → 366.8 |
| VRAM MiB per hour (slope) | 0.1 | 0.0 |
| GTT MiB, start → end | 72.1 → 72.2 | 110.2 → 112.8 |
| GTT MiB per hour (slope) | -0.2 | 0.5 |
| Worst 10-minute window | 1:10:00: 0 lost (dest 1), 0 lost (dest 2) | 1:50:00: 0 lost (dest 1), 0 lost (dest 2) |
| Self-reported render skipped | 814 | 6 |
| Self-reported output skipped | 1147 | 0 |
| Frames lost in fault windows (all destinations) | 0 | 0 |

### obs: every 10 minutes

Second destination: aitum_multi_output_YouTube Output, active at start: yes, active at 24/24 cycle checks.

| Window | App CPU % of a core | System CPU % | PSS MiB | Lost (dest 1) | Lost (dest 2) | Camera repeats % (dest 1) | Camera repeats % (dest 2) |
|---|---|---|---|---|---|---|---|
| 0:00:00–0:10:00 | 137.5 | 67.5 | 1042.2 | 0 | 0 | 0.0 | 0.24 |
| 0:10:00–0:20:00 | 137.1 | 67.9 | 1049.3 | 0 | 0 | 0.03 | 1.28 |
| 0:20:00–0:30:00 | 137.0 | 67.3 | 1052.8 | 0 | 0 | 0.0 | 0.03 |
| 0:30:00–0:40:00 | 125.4 | 66.1 | 1057.2 | 0 | 0 | 0.12 | 0.3 |
| 0:40:00–0:50:00 | 132.8 | 65.9 | 1065.1 | 0 | 0 | 0.0 | 0.3 |
| 0:50:00–1:00:00 | 133.8 | 66.0 | 1069.2 | 0 | 0 | 0.06 | 0.39 |
| 1:00:00–1:10:00 | 113.6 | 65.1 | 1056.1 | 0 | 0 | 0.0 | 0.42 |
| 1:10:00–1:20:00 | 129.6 | 65.5 | 1053.8 | 0 | 0 | 0.24 | 0.45 |
| 1:20:00–1:30:00 | 129.2 | 65.5 | 1067.4 | 0 | 0 | 0.06 | 0.21 |
| 1:30:00–1:40:00 | 123.2 | 64.9 | 983.9 | 0 | 0 | 0.14 | 1.21 |
| 1:40:00–1:50:00 | 128.5 | 65.0 | 990.0 | 0 | 0 | 0.0 | 0.33 |
| 1:50:00–2:00:00 | 127.9 | 65.0 | 984.2 | 0 | 0 | 0.21 | 0.82 |
| 2:00:00–2:00:16 | 123.8 | 66.8 | 1037.1 | 0 | 0 | 0.0 | 0.0 |

### obs: faults

| Fault | At | What | Lost (dest 1) | Lost (dest 2) | Longest gap ms (dest 1) | Longest gap ms (dest 2) | Frames flowing again (s) | Camera picture back (s after unblock) | App noticed |
|---|---|---|---|---|---|---|---|---|---|
| f1 | 0:30:15 | browser (obs-browser-page renderer, 1 of 12) | 0 | 0 | 0 | 0 | 0 / 0 | n/a | renderers 11 at +2.1s; 1 log line(s) |
| f2 | 1:00:29 | browser (obs-browser-page renderer, 1 of 11) | 0 | 0 | 0 | 0 | 0 / 0 | n/a | renderers 10 at +2.1s; render skipped +20; output skipped +25; 1 log line(s) |
| f3 | 1:30:13 | browser (obs-browser-page renderer, 1 of 10) | 0 | 0 | 0 | 0 | 0 / 0 | n/a | renderers 9 at +2.1s; 1 log line(s) |

### castwright: every 10 minutes

Second destination: A/B loopback, A/B loopback 2, active at start: yes, active at 24/24 cycle checks.

| Window | App CPU % of a core | System CPU % | PSS MiB | Lost (dest 1) | Lost (dest 2) | Camera repeats % (dest 1) | Camera repeats % (dest 2) |
|---|---|---|---|---|---|---|---|
| 0:00:00–0:10:00 | 134.4 | 43.6 | 1003.4 | 0 | 0 | 93.34 | 93.34 |
| 0:10:00–0:20:00 | 133.6 | 43.7 | 1027.6 | 0 | 0 | 93.34 | 93.34 |
| 0:20:00–0:30:00 | 134.6 | 44.3 | 1030.8 | 0 | 0 | 93.34 | 93.34 |
| 0:30:00–0:40:00 | 126.6 | 43.2 | 987.2 | 0 | 0 | 93.34 | 93.34 |
| 0:40:00–0:50:00 | 132.1 | 43.4 | 990.6 | 0 | 0 | 93.34 | 93.34 |
| 0:50:00–1:00:00 | 133.1 | 43.2 | 992.2 | 0 | 0 | 93.31 | 93.31 |
| 1:00:00–1:10:00 | 117.9 | 42.5 | 967.9 | 0 | 0 | 93.34 | 93.34 |
| 1:10:00–1:20:00 | 130.0 | 42.7 | 967.9 | 0 | 0 | 93.34 | 93.34 |
| 1:20:00–1:30:00 | 131.0 | 43.8 | 970.2 | 0 | 0 | 93.34 | 93.34 |
| 1:30:00–1:40:00 | 115.6 | 42.7 | 953.3 | 0 | 0 | 93.34 | 93.34 |
| 1:40:00–1:50:00 | 130.4 | 42.9 | 968.5 | 0 | 0 | 93.34 | 93.34 |
| 1:50:00–2:00:00 | 130.9 | 43.0 | 971.5 | 0 | 0 | 93.35 | 93.35 |
| 2:00:00–2:00:18 | 126.3 | 41.9 | 972.6 | 0 | 0 | — | — |

### castwright: faults

| Fault | At | What | Lost (dest 1) | Lost (dest 2) | Longest gap ms (dest 1) | Longest gap ms (dest 2) | Frames flowing again (s) | Camera picture back (s after unblock) | App noticed |
|---|---|---|---|---|---|---|---|---|---|
| f1 | 0:30:07 | browser (castwright-browser renderer, 1 of 12) | 0 | 0 | 0 | 0 | 0 / 0 | n/a | renderers 11 at +2.1s |
| f2 | 1:00:14 | browser (castwright-browser renderer, 1 of 11) | 0 | 0 | 0 | 0 | 0 / 0 | n/a | renderers 10 at +2.1s |
| f3 | 1:30:21 | browser (castwright-browser renderer, 1 of 10) | 0 | 0 | 0 | 0 | 0 / 0 | n/a | renderers 9 at +2.1s |
