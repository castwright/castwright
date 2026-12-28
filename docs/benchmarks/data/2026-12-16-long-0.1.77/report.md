# OBS vs Castwright A/B: ab-long-20261216-130919


## Long run

Each app ran alone for the whole duration. Frames lost count gaps of 60 ms or more; fault windows run from each fault to 60 s after it ended.

| Metric | obs | castwright |
|---|---|---|
| Hours measured | 2.0 | 2.0 |
| Measured window (ends 5 s before the last scene) | 0:00:00–2:00:15 | 0:00:00–2:00:17 |
| Stream stopped at | 2:00:20 | 2:00:22 |
| Cycles of the scene list | 24 | 24 |
| Destination 1: received fps (avg) | 30.0 | 30.0 |
| Destination 1: received fps (worst 3 s) | 30.0 | 30.0 |
| Destination 1: frames lost, whole run | 0 | 0 |
| Destination 1: frames lost outside fault windows | 0 | 0 |
| Destination 1: longest gap outside fault windows (ms) | 0 | 0 |
| Destination 1: exact repeats, camera scenes (%) | 0.09 | 0.0 |
| Destination 1: connections | 1 | 1 |
| Destination 2: received fps (avg) | 30.0 | 30.0 |
| Destination 2: received fps (worst 3 s) | 30.0 | 30.0 |
| Destination 2: frames lost, whole run | 0 | 0 |
| Destination 2: frames lost outside fault windows | 0 | 0 |
| Destination 2: longest gap outside fault windows (ms) | 0 | 0 |
| Destination 2: exact repeats, camera scenes (%) | 0.33 | 0.0 |
| Destination 2: connections | 1 | 1 |
| Second destination active (cycle checks) | 24/24 | 24/24 |
| App CPU, % of one core (mean) | 129.1 | 127.4 |
| System CPU, % of all cores | 66.4 | 44.0 |
| PSS MiB, start → end | 1052.3 → 990.7 | 959.4 → 922.2 |
| PSS MiB per hour (slope) | -30.6 | -42.4 |
| VRAM MiB, start → end | 449.2 → 485.3 | 366.8 → 366.8 |
| VRAM MiB per hour (slope) | 1.1 | 0.0 |
| GTT MiB, start → end | 70.8 → 71.2 | 110.2 → 114.8 |
| GTT MiB per hour (slope) | -0.0 | 1.1 |
| Worst 10-minute window | 0:30:00: 0 lost (dest 1), 0 lost (dest 2) | 0:00:00: 0 lost (dest 1), 0 lost (dest 2) |
| Self-reported render skipped | 866 | 1 |
| Self-reported output skipped | 1221 | 0 |
| Frames lost in fault windows (all destinations) | 0 | 0 |

### obs: every 10 minutes

Second destination: aitum_multi_output_YouTube Output, active at start: yes, active at 24/24 cycle checks.

| Window | App CPU % of a core | System CPU % | PSS MiB | Lost (dest 1) | Lost (dest 2) | Camera repeats % (dest 1) | Camera repeats % (dest 2) |
|---|---|---|---|---|---|---|---|
| 0:00:00–0:10:00 | 136.4 | 68.4 | 1034.7 | 0 | 0 | 0.06 | 0.71 |
| 0:10:00–0:20:00 | 136.5 | 67.6 | 1056.6 | 0 | 0 | 0.03 | 0.15 |
| 0:20:00–0:30:00 | 136.4 | 67.8 | 1049.5 | 0 | 0 | 0.0 | 0.0 |
| 0:30:00–0:40:00 | 125.0 | 67.1 | 1061.8 | 0 | 0 | 0.45 | 1.16 |
| 0:40:00–0:50:00 | 132.3 | 66.8 | 1050.2 | 0 | 0 | 0.03 | 0.0 |
| 0:50:00–1:00:00 | 132.4 | 66.8 | 1068.1 | 0 | 0 | 0.06 | 0.54 |
| 1:00:00–1:10:00 | 114.8 | 65.8 | 1042.4 | 0 | 0 | 0.0 | 0.06 |
| 1:10:00–1:20:00 | 130.7 | 66.1 | 1055.3 | 0 | 0 | 0.24 | 0.74 |
| 1:20:00–1:30:00 | 127.9 | 65.4 | 1061.6 | 0 | 0 | 0.09 | 0.36 |
| 1:30:00–1:40:00 | 122.5 | 65.1 | 994.0 | 0 | 0 | 0.0 | 0.07 |
| 1:40:00–1:50:00 | 127.3 | 65.2 | 970.5 | 0 | 0 | 0.12 | 0.18 |
| 1:50:00–2:00:00 | 127.5 | 65.2 | 1007.2 | 0 | 0 | 0.0 | 0.0 |
| 2:00:00–2:00:15 | 123.1 | 63.0 | 1002.0 | 0 | 0 | 0.0 | 0.0 |

### obs: faults

| Fault | At | What | Lost (dest 1) | Lost (dest 2) | Longest gap ms (dest 1) | Longest gap ms (dest 2) | Frames flowing again (s) | Camera picture back (s after unblock) | App noticed |
|---|---|---|---|---|---|---|---|---|---|
| f1 | 0:30:14 | browser (obs-browser-page renderer, 1 of 12) | 0 | 0 | 0 | 0 | 0 / 0 | n/a | renderers 11 at +2.1s; 1 log line(s) |
| f2 | 1:00:29 | browser (obs-browser-page renderer, 1 of 11) | 0 | 0 | 0 | 0 | 0 / 0 | n/a | renderers 10 at +2.1s; render skipped +1; output skipped +1; 1 log line(s) |
| f3 | 1:30:13 | browser (obs-browser-page renderer, 1 of 10) | 0 | 0 | 0 | 0 | 0 / 0 | n/a | renderers 9 at +2.1s; 1 log line(s) |

### castwright: every 10 minutes

Second destination: A/B loopback, A/B loopback 2, active at start: yes, active at 24/24 cycle checks.

| Window | App CPU % of a core | System CPU % | PSS MiB | Lost (dest 1) | Lost (dest 2) | Camera repeats % (dest 1) | Camera repeats % (dest 2) |
|---|---|---|---|---|---|---|---|
| 0:00:00–0:10:00 | 133.6 | 45.0 | 974.8 | 0 | 0 | 0.0 | 0.0 |
| 0:10:00–0:20:00 | 133.5 | 45.2 | 984.0 | 0 | 0 | 0.0 | 0.0 |
| 0:20:00–0:30:00 | 131.6 | 44.4 | 993.2 | 0 | 0 | 0.0 | 0.0 |
| 0:30:00–0:40:00 | 124.4 | 44.1 | 956.6 | 0 | 0 | 0.0 | 0.0 |
| 0:40:00–0:50:00 | 130.7 | 43.8 | 952.5 | 0 | 0 | 0.0 | 0.0 |
| 0:50:00–1:00:00 | 130.2 | 44.0 | 947.2 | 0 | 0 | 0.0 | 0.0 |
| 1:00:00–1:10:00 | 116.2 | 43.5 | 924.7 | 0 | 0 | 0.0 | 0.0 |
| 1:10:00–1:20:00 | 129.4 | 43.8 | 924.4 | 0 | 0 | 0.0 | 0.0 |
| 1:20:00–1:30:00 | 129.2 | 43.5 | 922.9 | 0 | 0 | 0.0 | 0.0 |
| 1:30:00–1:40:00 | 113.3 | 43.3 | 904.5 | 0 | 0 | 0.0 | 0.0 |
| 1:40:00–1:50:00 | 129.1 | 43.4 | 919.8 | 0 | 0 | 0.0 | 0.0 |
| 1:50:00–2:00:00 | 128.1 | 43.8 | 921.4 | 0 | 0 | 0.0 | 0.0 |
| 2:00:00–2:00:17 | 123.8 | 45.1 | 933.3 | 0 | 0 | — | — |

### castwright: faults

| Fault | At | What | Lost (dest 1) | Lost (dest 2) | Longest gap ms (dest 1) | Longest gap ms (dest 2) | Frames flowing again (s) | Camera picture back (s after unblock) | App noticed |
|---|---|---|---|---|---|---|---|---|---|
| f1 | 0:30:07 | browser (castwright-browser renderer, 1 of 12) | 0 | 0 | 0 | 0 | 0 / 0 | n/a | renderers 11 at +2.1s |
| f2 | 1:00:14 | browser (castwright-browser renderer, 1 of 11) | 0 | 0 | 0 | 0 | 0 / 0 | n/a | renderers 10 at +2.1s |
| f3 | 1:30:21 | browser (castwright-browser renderer, 1 of 10) | 0 | 0 | 0 | 0 | 0 / 0 | n/a | renderers 9 at +2.1s |
