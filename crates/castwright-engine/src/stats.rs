// SPDX-License-Identifier: AGPL-3.0-or-later
//! Process and GPU stats for the health panel: this process's VRAM, CPU and memory, and the
//! card's total VRAM use. Linux reads DRM fdinfo and sysfs (the method measured in Phase 0 R14);
//! elsewhere the fields are `None` until the macOS path lands.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Instant;

use serde::Serialize;

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Stats {
    /// VRAM held by this process's own GPU clients.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vram_own_mib: Option<u64>,
    /// VRAM in use on the card by everything (desktop included).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vram_used_mib: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vram_total_mib: Option<u64>,
    /// This process's CPU since the last sample, in percent of one core.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f32>,
    /// This process's resident memory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u64>,
    /// Heap memory the engine's allocations hold right now (glibc's malloc counters).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heap_in_use_mib: Option<u64>,
    /// Heap memory that's free but still held by the allocator: it counts in `memory_mib`
    /// without anything using it (#518). A leak grows `heap_in_use_mib`; allocator
    /// retention grows this.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heap_free_mib: Option<u64>,
}

/// Samples [`Stats`]; keeps the previous CPU reading to compute a rate.
#[derive(Default)]
pub struct Sampler {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    last_cpu: Option<(Instant, f64)>,
}

impl Sampler {
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    pub fn sample(&mut self, now: Instant) -> Stats {
        let mut s = Stats::default();
        #[cfg(target_os = "linux")]
        {
            s.vram_own_mib = Some(own_vram_kib(Path::new("/proc/self/fdinfo")) / 1024);
            if let Some((used, total)) = card_vram_bytes(Path::new("/sys/class/drm")) {
                s.vram_used_mib = Some(used / (1 << 20));
                s.vram_total_mib = Some(total / (1 << 20));
            }
            if let Some(cpu) = proc_cpu_seconds(Path::new("/proc/self/stat")) {
                if let Some((then, prev)) = self.last_cpu {
                    let wall = now.duration_since(then).as_secs_f64();
                    if wall > 0.0 {
                        s.cpu_percent = Some((100.0 * (cpu - prev) / wall) as f32);
                    }
                }
                self.last_cpu = Some((now, cpu));
            }
            s.memory_mib = std::fs::read_to_string("/proc/self/status")
                .ok()
                .and_then(|t| parse_rss_kib(&t))
                .map(|kib| kib / 1024);
            #[cfg(target_env = "gnu")]
            #[allow(unsafe_code)]
            {
                // SAFETY: mallinfo2 takes nothing and only reads the allocator's counters.
                let m = unsafe { libc::mallinfo2() };
                let (used, free) = heap_bytes(m.uordblks, m.hblkhd, m.fordblks);
                s.heap_in_use_mib = Some((used >> 20) as u64);
                s.heap_free_mib = Some((free >> 20) as u64);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = now;
        s
    }
}

/// Sum `drm-memory-vram` over this process's amdgpu clients, counting each client id once
/// (several fds can share one client).
pub fn own_vram_kib(fdinfo_dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(fdinfo_dir) else {
        return 0;
    };
    let texts = entries.filter_map(|e| std::fs::read_to_string(e.ok()?.path()).ok());
    sum_fdinfo_vram_kib(texts)
}

pub fn sum_fdinfo_vram_kib(texts: impl IntoIterator<Item = String>) -> u64 {
    let mut seen = BTreeSet::new();
    let mut total = 0;
    for t in texts {
        let field = |name: &str| {
            t.lines().find_map(|l| {
                l.strip_prefix(name)
                    .map(|v| v.trim_start_matches(':').trim().to_string())
            })
        };
        if field("drm-driver").is_none_or(|d| d != "amdgpu") {
            continue;
        }
        let Some(client) = field("drm-client-id") else {
            continue;
        };
        if !seen.insert(client) {
            continue;
        }
        if let Some(v) = field("drm-memory-vram") {
            total += v
                .split_whitespace()
                .next()
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    total
}

/// `(used, total)` VRAM in bytes for the first card that reports it.
pub fn card_vram_bytes(drm_dir: &Path) -> Option<(u64, u64)> {
    let mut cards: Vec<_> = std::fs::read_dir(drm_dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .collect();
    cards.sort();
    cards.into_iter().find_map(|card| {
        let read = |f: &str| {
            std::fs::read_to_string(card.join("device").join(f))
                .ok()?
                .trim()
                .parse::<u64>()
                .ok()
        };
        Some((read("mem_info_vram_used")?, read("mem_info_vram_total")?))
    })
}

/// utime + stime from `/proc/<pid>/stat`, in seconds (fields 14 and 15, 100 ticks/s).
pub fn proc_cpu_seconds(stat: &Path) -> Option<f64> {
    let text = std::fs::read_to_string(stat).ok()?;
    parse_cpu_seconds(&text)
}

pub fn parse_cpu_seconds(stat: &str) -> Option<f64> {
    // The command name (field 2) is in parentheses and may contain spaces: split after it.
    let rest = &stat[stat.rfind(')')? + 2..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    // `rest` starts at field 3, so utime (14) and stime (15) are at 11 and 12.
    let ticks: u64 = f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?;
    Some(ticks as f64 / 100.0)
}

/// Heap bytes (in use, free but held) from glibc's `mallinfo2`: in use is the arenas'
/// allocated chunks (`uordblks`) plus the mmapped ones (`hblkhd`); free is `fordblks`.
pub fn heap_bytes(uordblks: usize, hblkhd: usize, fordblks: usize) -> (usize, usize) {
    (uordblks.saturating_add(hblkhd), fordblks)
}

/// `VmRSS` from `/proc/<pid>/status`, in KiB.
pub fn parse_rss_kib(status: &str) -> Option<u64> {
    status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rss_reads_from_proc_status() {
        let status =
            "Name:\tcastwright-engi\nVmPeak:\t 2000000 kB\nVmRSS:\t  412340 kB\nThreads:\t40\n";
        assert_eq!(parse_rss_kib(status), Some(412340));
        assert_eq!(parse_rss_kib("Name:\tx\n"), None);
    }

    #[test]
    fn heap_splits_into_in_use_and_free() {
        assert_eq!(
            heap_bytes(30 << 20, 8 << 20, 200 << 20),
            (38 << 20, 200 << 20)
        );
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn heap_stats_are_sampled_on_glibc() {
        let s = Sampler::default().sample(Instant::now());
        assert!(
            s.heap_in_use_mib.is_some() && s.heap_free_mib.is_some(),
            "{s:?}"
        );
    }

    fn fdinfo(client: u32, vram_kib: u64) -> String {
        format!(
            "pos:\t0\nflags:\t02100002\ndrm-driver:\tamdgpu\ndrm-client-id:\t{client}\ndrm-memory-vram:\t{vram_kib} KiB\ndrm-memory-gtt:\t2048 KiB\n"
        )
    }

    #[test]
    fn vram_counts_each_client_once_and_skips_other_drivers() {
        let texts = vec![
            fdinfo(7, 40960),
            fdinfo(7, 40960), // second fd, same client
            fdinfo(9, 1024),
            "drm-driver:\ti915\ndrm-client-id:\t3\ndrm-memory-vram:\t999 KiB\n".to_string(),
            "not a drm fd".to_string(),
        ];
        assert_eq!(sum_fdinfo_vram_kib(texts), 40960 + 1024);
    }

    #[test]
    fn cpu_seconds_survive_spaces_in_the_command_name() {
        let stat = "1234 (castwright engine) S 1 1234 1234 0 -1 4194560 100 0 0 0 250 50 0 0 20 0 9 0 1000 0 0";
        assert_eq!(parse_cpu_seconds(stat), Some(3.0));
    }

    #[test]
    fn card_vram_reads_sysfs_layout() {
        let dir = std::env::temp_dir().join(format!("cw-drm-test-{}", std::process::id()));
        let dev = dir.join("card1").join("device");
        std::fs::create_dir_all(&dev).unwrap();
        std::fs::write(dev.join("mem_info_vram_used"), "2952790016\n").unwrap();
        std::fs::write(dev.join("mem_info_vram_total"), "4294967296\n").unwrap();
        std::fs::create_dir_all(dir.join("renderD128")).unwrap();
        assert_eq!(card_vram_bytes(&dir), Some((2952790016, 4294967296)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stats_serialize_without_missing_fields() {
        let s = Stats {
            vram_used_mib: Some(2816),
            vram_total_mib: Some(4096),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            serde_json::json!({"vram_used_mib": 2816, "vram_total_mib": 4096})
        );
    }
}
