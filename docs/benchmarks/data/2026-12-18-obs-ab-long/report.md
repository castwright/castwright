# OBS vs Castwright A/B: ab-long-20261218-033841


## Long run

Each app ran alone for the whole duration. Frames lost count gaps of 60 ms or more; fault windows run from each fault to 60 s after it ended.

| Metric | obs | castwright |
|---|---|---|
| Hours measured | 0.76 | 0.75 |
| Measured window (ends 5 s before the last scene) | 0:00:00–0:45:18 | 0:00:00–0:45:09 |
| Stream stopped at | 0:45:23 | 0:45:14 |
| Cycles of the scene list | 9 | 9 |
| Destination 1: received fps (avg) | 30.0 | 30.0 |
| Destination 1: received fps (worst 3 s) | 30.0 | 30.0 |
| Destination 1: frames lost, whole run | 0 | 0 |
| Destination 1: frames lost outside fault windows | 0 | 0 |
| Destination 1: longest gap outside fault windows (ms) | 0 | 0 |
| Destination 1: exact repeats, camera scenes (%) | 0.05 | 0.0 |
| Destination 1: connections | 1 | 1 |
| Destination 2: received fps (avg) | 30.0 | 30.0 |
| Destination 2: received fps (worst 3 s) | 30.0 | 30.0 |
| Destination 2: frames lost, whole run | 0 | 0 |
| Destination 2: frames lost outside fault windows | 0 | 0 |
| Destination 2: longest gap outside fault windows (ms) | 0 | 0 |
| Destination 2: exact repeats, camera scenes (%) | 0.17 | 0.0 |
| Destination 2: connections | 1 | 1 |
| Second destination active (cycle checks) | 9/9 | 9/9 |
| App CPU, % of one core (mean) | 135.0 | 134.3 |
| System CPU, % of all cores | 69.4 | 46.5 |
| PSS MiB, start → end | 916.5 → 929.4 | 1078.1 → 1036.2 |
| PSS MiB per hour (slope) | -2.5 | -96.4 |
| VRAM MiB, start → end | 354.4 → 394.0 | 366.8 → 366.8 |
| VRAM MiB per hour (slope) | 40.9 | 0.0 |
| GTT MiB, start → end | 70.0 → 76.2 | 105.4 → 112.8 |
| GTT MiB per hour (slope) | 4.9 | 9.0 |
| Worst 10-minute window | 0:40:00: 0 lost (dest 1), 0 lost (dest 2) | 0:00:00: 0 lost (dest 1), 0 lost (dest 2) |
| Self-reported render skipped | 367 | 0 |
| Self-reported output skipped | 523 | 0 |
| Frames lost in fault windows (all destinations) | 0 | 0 |

### obs: every 10 minutes

Second destination: aitum_multi_output_YouTube Output, active at start: yes, active at 9/9 cycle checks.

| Window | App CPU % of a core | System CPU % | PSS MiB | Lost (dest 1) | Lost (dest 2) | Camera repeats % (dest 1) | Camera repeats % (dest 2) |
|---|---|---|---|---|---|---|---|
| 0:00:00–0:10:00 | 142.5 | 70.1 | 911.2 | 0 | 0 | 0.03 | 0.24 |
| 0:10:00–0:20:00 | 136.0 | 71.6 | 910.7 | 0 | 0 | 0.0 | 0.09 |
| 0:20:00–0:30:00 | 137.7 | 69.1 | 911.4 | 0 | 0 | 0.03 | 0.06 |
| 0:30:00–0:40:00 | 125.8 | 68.0 | 898.3 | 0 | 0 | 0.03 | 0.15 |
| 0:40:00–0:45:18 | 131.6 | 67.5 | 926.5 | 0 | 0 | 0.3 | 0.48 |

### obs: faults

| Fault | At | What | Lost (dest 1) | Lost (dest 2) | Longest gap ms (dest 1) | Longest gap ms (dest 2) | Frames flowing again (s) | Camera picture back (s after unblock) | App noticed |
|---|---|---|---|---|---|---|---|---|---|
| f1 | 0:10:09 | browser (obs-browser-page renderer, 1 of 10) | 0 | 0 | 0 | 0 | 0 / 0 | n/a | renderers 9 at +2.1s; render skipped +21; output skipped +28; 1 log line(s) |
| f2 | 0:30:20 | browser (obs-browser-page renderer, 1 of 9) | 0 | 0 | 0 | 0 | 0 / 0 | n/a | renderers 8 at +2.1s; 1 log line(s) |

### castwright: every 10 minutes

Second destination: A/B loopback, A/B loopback 2, active at start: yes, active at 9/9 cycle checks.

| Window | App CPU % of a core | System CPU % | PSS MiB | Lost (dest 1) | Lost (dest 2) | Camera repeats % (dest 1) | Camera repeats % (dest 2) |
|---|---|---|---|---|---|---|---|
| 0:00:00–0:10:00 | 138.0 | 46.7 | 1092.3 | 0 | 0 | 0.0 | 0.0 |
| 0:10:00–0:20:00 | 135.3 | 46.7 | 1092.2 | 0 | 0 | 0.0 | 0.0 |
| 0:20:00–0:30:00 | 136.3 | 47.0 | 1083.4 | 0 | 0 | 0.0 | 0.0 |
| 0:30:00–0:40:00 | 127.9 | 45.8 | 1035.5 | 0 | 0 | 0.0 | 0.0 |
| 0:40:00–0:45:09 | 133.6 | 45.8 | 1036.5 | 0 | 0 | 0.0 | 0.0 |

### castwright: faults

| Fault | At | What | Lost (dest 1) | Lost (dest 2) | Longest gap ms (dest 1) | Longest gap ms (dest 2) | Frames flowing again (s) | Camera picture back (s after unblock) | App noticed |
|---|---|---|---|---|---|---|---|---|---|
| f1 | 0:10:07 | browser (castwright-browser renderer, 1 of 13) | 0 | 0 | 0 | 0 | 0 / 0 | n/a | renderers 12 at +2.1s |
| f2 | 0:30:13 | browser (castwright-browser renderer, 1 of 12) | 0 | 0 | 0 | 0 | 0 / 0 | n/a | renderers 11 at +2.1s |
