// SPDX-License-Identifier: AGPL-3.0-or-later
//! Keeps glibc's malloc from sitting on freed memory (#530).
//!
//! Live, the engine's heap in use stays flat (~50 MiB) while glibc keeps what it freed in
//! per-thread arenas: `heap_free_mib` grew ~5 MiB/min over an hour on air (#518). Two
//! settings stop that, both on Linux with glibc only:
//! - **an arena cap** (`mallopt(M_ARENA_MAX)`), set before any thread starts — the same as
//!   `MALLOC_ARENA_MAX`, built in;
//! - **a `malloc_trim(0)`** when the heap holds more than a threshold free, checked on a
//!   timer. It hands free pages back to the OS, but holds each arena's lock while it does:
//!   1–22 ms on the bench (#530), so it only runs when there's something worth handing back.
//!
//! `CASTWRIGHT_MALLOC_ARENA_MAX`, `CASTWRIGHT_MALLOC_TRIM_S` and
//! `CASTWRIGHT_MALLOC_TRIM_ABOVE_MIB` override the defaults. `0` turns the cap or the trim
//! off, or (for the threshold) trims every round. A `MALLOC_ARENA_MAX` (or a `glibc.malloc.arena_max` tunable) already in
//! the environment wins over the cap, since glibc read it first. Elsewhere this does nothing:
//! macOS and Windows haven't shown the growth.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

/// The arena cap unless `CASTWRIGHT_MALLOC_ARENA_MAX` says otherwise. 2 is what the bench
/// ran with as a stopgap (`MALLOC_ARENA_MAX=2`), and `heap_free_mib` held at ~25–29 MiB.
pub const DEFAULT_ARENA_MAX: u32 = 2;
/// How often to trim unless `CASTWRIGHT_MALLOC_TRIM_S` says otherwise.
pub const DEFAULT_TRIM_EVERY: Duration = Duration::from_secs(60);
/// Trim only when the heap holds at least this much free, unless
/// `CASTWRIGHT_MALLOC_TRIM_ABOVE_MIB` says otherwise. With 2 arenas the bench sat at ~25–29 MiB
/// free live, so this leaves a steady engine alone and catches growth within a round or two.
pub const DEFAULT_TRIM_ABOVE_MIB: u64 = 32;

/// What to do about the allocator, from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tuning {
    /// The arena cap to set, or `None` to leave glibc's (8 × cores, or the user's own).
    pub arena_max: Option<u32>,
    /// How often to check whether to trim, or `None` for never.
    pub trim_every: Option<Duration>,
    /// Trim only with at least this many MiB free; 0 trims every round.
    pub trim_above_mib: u64,
    /// Why the cap was left alone, for the log.
    pub arena_note: Option<&'static str>,
}

impl Tuning {
    /// Reads the process environment.
    pub fn from_env() -> Self {
        Self::from_vars(|k| std::env::var(k).ok())
    }

    /// Reads the variables through `var`, so tests don't touch the process environment.
    /// A value that isn't a whole number falls back to the default.
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Self {
        let num = |k: &str| var(k).and_then(|v| v.trim().parse::<u64>().ok());
        let user_cap = var("MALLOC_ARENA_MAX").is_some()
            || var("GLIBC_TUNABLES").is_some_and(|t| t.contains("glibc.malloc.arena_max"));
        let (arena_max, arena_note) = if user_cap {
            (None, Some("MALLOC_ARENA_MAX or GLIBC_TUNABLES sets it"))
        } else {
            match num("CASTWRIGHT_MALLOC_ARENA_MAX") {
                Some(0) => (None, Some("CASTWRIGHT_MALLOC_ARENA_MAX=0")),
                Some(n) => (Some(n.min(i32::MAX as u64) as u32), None),
                None => (Some(DEFAULT_ARENA_MAX), None),
            }
        };
        let trim_every = match num("CASTWRIGHT_MALLOC_TRIM_S") {
            Some(0) => None,
            Some(s) => Some(Duration::from_secs(s)),
            None => Some(DEFAULT_TRIM_EVERY),
        };
        Tuning {
            arena_max,
            trim_every,
            trim_above_mib: num("CASTWRIGHT_MALLOC_TRIM_ABOVE_MIB")
                .unwrap_or(DEFAULT_TRIM_ABOVE_MIB),
            arena_note,
        }
    }
}

/// What [`cap_arenas`] did, for `run` to log once tracing is up.
static CAPPED: OnceLock<(Tuning, bool)> = OnceLock::new();

/// Sets the arena cap. Call it before any thread starts: arenas made before it stay.
/// Returns whether glibc took it (always `false` off glibc).
pub fn cap_arenas(t: &Tuning) -> bool {
    let set = t.arena_max.is_some_and(set_arena_max);
    let _ = CAPPED.set((t.clone(), set));
    set
}

/// What [`cap_arenas`] was given and whether it took, if it ran.
pub fn capped() -> Option<&'static (Tuning, bool)> {
    CAPPED.get()
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code)]
fn set_arena_max(n: u32) -> bool {
    // SAFETY: mallopt only sets one of glibc's malloc parameters; M_ARENA_MAX takes any
    // positive int.
    unsafe { libc::mallopt(libc::M_ARENA_MAX, n as libc::c_int) == 1 }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn set_arena_max(_: u32) -> bool {
    false
}

/// Hands free heap pages back to the OS. Returns whether any were.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code)]
pub fn trim() -> bool {
    // SAFETY: malloc_trim takes the arenas' own locks and only releases free memory.
    unsafe { libc::malloc_trim(0) == 1 }
}

/// Nothing to trim off glibc.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn trim() -> bool {
    false
}

/// What the heap holds free right now (glibc's `fordblks`, as `heap_free_mib` reports it).
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code)]
pub fn heap_free_bytes() -> Option<usize> {
    // SAFETY: mallinfo2 takes nothing and only reads the allocator's counters.
    Some(unsafe { libc::mallinfo2() }.fordblks)
}

/// Not known off glibc.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn heap_free_bytes() -> Option<usize> {
    None
}

/// Whether a round should trim: with `free` at or above `above` bytes, or when the free
/// amount isn't known.
pub fn should_trim(free: Option<usize>, above: usize) -> bool {
    free.is_none_or(|f| f >= above)
}

/// Whether this build can cap arenas and trim: Linux with glibc.
pub const SUPPORTED: bool = cfg!(all(target_os = "linux", target_env = "gnu"));

/// Starts the [`Trimmer`] the tuning asks for, where trimming does anything.
pub fn start_trimmer(t: &Tuning) -> Option<Trimmer> {
    if !SUPPORTED {
        return None;
    }
    let above = usize::try_from(t.trim_above_mib << 20).unwrap_or(usize::MAX);
    Trimmer::start(t.trim_every?, above).ok()
}

/// A background thread that checks the heap every interval and calls [`trim`] when it holds
/// enough free, until stopped or dropped.
pub struct Trimmer {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    rounds: Arc<AtomicU64>,
    trims: Arc<AtomicU64>,
}

impl Trimmer {
    /// Starts checking every `every`, trimming when at least `above` bytes are free.
    pub fn start(every: Duration, above: usize) -> std::io::Result<Self> {
        let (stop, stopped) = mpsc::channel::<()>();
        let rounds = Arc::new(AtomicU64::new(0));
        let trims = Arc::new(AtomicU64::new(0));
        let (count, trimmed) = (rounds.clone(), trims.clone());
        let thread = std::thread::Builder::new()
            .name("malloc-trim".into())
            .spawn(move || {
                // Ends on a stop or when the Trimmer is dropped (the sender goes away).
                while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(every) {
                    count.fetch_add(1, Ordering::Relaxed);
                    let free = heap_free_bytes();
                    if !should_trim(free, above) {
                        continue;
                    }
                    let started = std::time::Instant::now();
                    let released = trim();
                    let us = started.elapsed().as_micros() as u64;
                    let free_mib = free.map(|f| f >> 20);
                    tracing::debug!(?free_mib, released, us, "malloc_trim");
                    trimmed.fetch_add(1, Ordering::Relaxed);
                }
            })?;
        Ok(Trimmer {
            stop: Some(stop),
            thread: Some(thread),
            rounds,
            trims,
        })
    }

    /// How many times it has checked the heap.
    pub fn rounds(&self) -> u64 {
        self.rounds.load(Ordering::Relaxed)
    }

    /// How many of those rounds trimmed.
    pub fn trims(&self) -> u64 {
        self.trims.load(Ordering::Relaxed)
    }

    /// Stops the thread and waits for it.
    pub fn stop(mut self) {
        self.shut();
    }

    fn shut(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Trimmer {
    fn drop(&mut self) {
        self.shut();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::time::Instant;

    fn tuning(vars: &[(&str, &str)]) -> Tuning {
        let m: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Tuning::from_vars(|k| m.get(k).cloned())
    }

    #[test]
    fn defaults_cap_at_two_and_trim_every_minute() {
        let t = tuning(&[]);
        assert_eq!(t.arena_max, Some(2));
        assert_eq!(t.trim_every, Some(Duration::from_secs(60)));
        assert_eq!(t.trim_above_mib, 32);
        assert_eq!(t.arena_note, None);
    }

    #[test]
    fn castwright_variables_override_and_zero_turns_off() {
        let t = tuning(&[
            ("CASTWRIGHT_MALLOC_ARENA_MAX", "4"),
            ("CASTWRIGHT_MALLOC_TRIM_S", "30"),
            ("CASTWRIGHT_MALLOC_TRIM_ABOVE_MIB", "0"),
        ]);
        assert_eq!(t.arena_max, Some(4));
        assert_eq!(t.trim_every, Some(Duration::from_secs(30)));
        assert_eq!(t.trim_above_mib, 0);

        let off = tuning(&[
            ("CASTWRIGHT_MALLOC_ARENA_MAX", "0"),
            ("CASTWRIGHT_MALLOC_TRIM_S", "0"),
        ]);
        assert_eq!(off.arena_max, None);
        assert_eq!(off.trim_every, None);
        assert!(off.arena_note.is_some());
    }

    #[test]
    fn bad_values_fall_back_to_the_defaults() {
        let t = tuning(&[
            ("CASTWRIGHT_MALLOC_ARENA_MAX", "two"),
            ("CASTWRIGHT_MALLOC_TRIM_S", "-5"),
            ("CASTWRIGHT_MALLOC_TRIM_ABOVE_MIB", "lots"),
        ]);
        assert_eq!(t.trim_above_mib, DEFAULT_TRIM_ABOVE_MIB);
        assert_eq!(t.arena_max, Some(DEFAULT_ARENA_MAX));
        assert_eq!(t.trim_every, Some(DEFAULT_TRIM_EVERY));
    }

    #[test]
    fn the_users_own_cap_wins() {
        for vars in [
            &[
                ("MALLOC_ARENA_MAX", "8"),
                ("CASTWRIGHT_MALLOC_ARENA_MAX", "2"),
            ][..],
            &[("GLIBC_TUNABLES", "glibc.malloc.arena_max=3")][..],
        ] {
            let t = tuning(vars);
            assert_eq!(t.arena_max, None, "{vars:?}");
            assert!(t.arena_note.is_some());
            // The trimmer still runs: it works with any cap.
            assert_eq!(t.trim_every, Some(DEFAULT_TRIM_EVERY));
        }
        // Other tunables leave the cap to us.
        let t = tuning(&[("GLIBC_TUNABLES", "glibc.malloc.tcache_count=0")]);
        assert_eq!(t.arena_max, Some(DEFAULT_ARENA_MAX));
    }

    #[test]
    fn trims_only_above_the_threshold() {
        assert!(!should_trim(Some(10 << 20), 32 << 20));
        assert!(should_trim(Some(32 << 20), 32 << 20));
        assert!(should_trim(Some(400 << 20), 32 << 20));
        // Threshold 0: every round. Unknown free (off glibc): trim, which does nothing there.
        assert!(should_trim(Some(0), 0));
        assert!(should_trim(None, 32 << 20));
    }

    #[test]
    fn trimmer_starts_trims_and_stops() {
        let t = Trimmer::start(Duration::from_millis(5), 0).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while t.trims() < 3 {
            assert!(Instant::now() < deadline, "trimmer never ran");
            std::thread::sleep(Duration::from_millis(5));
        }
        let rounds = t.rounds.clone();
        t.stop();
        let after = rounds.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(
            rounds.load(Ordering::Relaxed),
            after,
            "still trimming after stop"
        );
    }

    #[test]
    fn dropping_the_trimmer_stops_it() {
        let t = Trimmer::start(Duration::from_secs(3600), 0).unwrap();
        let started = Instant::now();
        drop(t);
        // The thread wakes on the drop, not at the end of the hour.
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn trimmer_skips_rounds_below_the_threshold() {
        // Nothing holds anywhere near usize::MAX free, so on glibc no round trims.
        let t = Trimmer::start(Duration::from_millis(5), usize::MAX).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while t.rounds() < 3 {
            assert!(Instant::now() < deadline, "trimmer never ran");
            std::thread::sleep(Duration::from_millis(5));
        }
        if SUPPORTED {
            assert_eq!(t.trims(), 0);
        }
        t.stop();
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn glibc_takes_the_cap_and_reports_free() {
        assert!(set_arena_max(DEFAULT_ARENA_MAX));
        assert!(heap_free_bytes().is_some());
    }
}
