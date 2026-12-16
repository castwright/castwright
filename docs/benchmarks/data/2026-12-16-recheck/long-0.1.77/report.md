# OBS vs Castwright A/B: ab-quick-20261216-071905


## Long run

Each app ran alone for the whole duration. Frames lost count gaps of 60 ms or more; fault windows run from each fault to 60 s after it ended.

| Metric | castwright-v77 |
|---|---|
| Hours measured | 0.17 |
| Measured window (ends 5 s before the last scene) | 0:00:00–0:09:55 |
| Stream stopped at | 0:10:00 |
| Cycles of the scene list | 2 |
| Destination 1: received fps (avg) | 30.0 |
| Destination 1: received fps (worst 3 s) | 30.0 |
| Destination 1: frames lost, whole run | 0 |
| Destination 1: frames lost outside fault windows | 0 |
| Destination 1: longest gap outside fault windows (ms) | 0 |
| Destination 1: exact repeats, camera scenes (%) | 0.0 |
| Destination 1: connections | 1 |
| Destination 2: received fps (avg) | 30.0 |
| Destination 2: received fps (worst 3 s) | 30.0 |
| Destination 2: frames lost, whole run | 0 |
| Destination 2: frames lost outside fault windows | 0 |
| Destination 2: longest gap outside fault windows (ms) | 0 |
| Destination 2: exact repeats, camera scenes (%) | 0.0 |
| Destination 2: connections | 1 |
| Second destination active (cycle checks) | 2/2 |
| App CPU, % of one core (mean) | 131.0 |
| System CPU, % of all cores | 44.2 |
| PSS MiB, start → end | 990.5 → 1020.0 |
| PSS MiB per hour (slope) | 448.3 |
| VRAM MiB, start → end | 366.8 → 366.8 |
| VRAM MiB per hour (slope) | 0.0 |
| GTT MiB, start → end | 104.9 → 109.7 |
| GTT MiB per hour (slope) | 64.1 |
| Worst 10-minute window | 0:00:00: 0 lost (dest 1), 0 lost (dest 2) |
| Self-reported render skipped | 0 |
| Self-reported output skipped | 0 |
| Frames lost in fault windows (all destinations) | — |

### castwright-v77: every 10 minutes

Second destination: A/B loopback, A/B loopback 2, active at start: yes, active at 2/2 cycle checks.

| Window | App CPU % of a core | System CPU % | PSS MiB | Lost (dest 1) | Lost (dest 2) | Camera repeats % (dest 1) | Camera repeats % (dest 2) |
|---|---|---|---|---|---|---|---|
| 0:00:00–0:09:55 | 131.0 | 44.2 | 1005.1 | 0 | 0 | 0.0 | 0.0 |
