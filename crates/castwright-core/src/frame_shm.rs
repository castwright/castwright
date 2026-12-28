// SPDX-License-Identifier: AGPL-3.0-or-later
//! Shared-memory frames between the browser helper process and the engine.
//!
//! One file per view (in `/dev/shm` on Linux): a header, then two BGRA frame slots. The writer
//! fills the slot the *next* sequence number points at, then publishes that number; the reader
//! copies the slot the current number points at and re-checks the number afterwards (a seqlock),
//! so it never keeps a frame the writer was halfway through. The writer also bumps a heartbeat
//! twice a second, so a page that never repaints (a static overlay) still reads as alive.
//! A page that didn't load leaves its error in the header's spare bytes, with an empty frame.
#![allow(unsafe_code)] // mmap and atomics over shared memory; every block says why it's sound

use std::fs::OpenOptions;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use memmap2::{Mmap, MmapMut};

const MAGIC: u32 = u32::from_le_bytes(*b"CWBF");
const VERSION: u32 = 1;
/// magic, version, width, height (4 × u32) + seq, heartbeat (2 × u64), padded to 64 bytes.
const HEADER: usize = 64;
const SEQ_AT: usize = 16;
const BEAT_AT: usize = 24;
/// Why the page didn't load: a nonzero net error code (u64, an i32's bits), then its name in
/// the rest of the header, zero-padded. In bytes that were always zero, so either end can be
/// older than the other.
const ERROR_AT: usize = 32;
const ERROR_NAME_AT: usize = 40;

fn slot_len(width: u32, height: u32) -> usize {
    width as usize * height as usize * 4
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The helper's end.
pub struct FrameWriter {
    map: MmapMut,
    width: u32,
    height: u32,
}

impl FrameWriter {
    /// Create (or truncate) the file and size it for `width × height` BGRA frames.
    pub fn create(path: &Path, width: u32, height: u32) -> std::io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        file.set_len((HEADER + 2 * slot_len(width, height)) as u64)?;
        // SAFETY: we just created and sized this file; nothing else truncates it while mapped.
        let mut map = unsafe { MmapMut::map_mut(&file)? };
        map[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        map[4..8].copy_from_slice(&VERSION.to_le_bytes());
        map[8..12].copy_from_slice(&width.to_le_bytes());
        map[12..16].copy_from_slice(&height.to_le_bytes());
        let w = Self { map, width, height };
        w.atomic(SEQ_AT).store(0, Ordering::Release);
        w.beat();
        Ok(w)
    }

    fn atomic(&self, at: usize) -> &AtomicU64 {
        // SAFETY: `at` is 16, 24 or 32 — 8-byte aligned inside a page-aligned mapping that lives as
        // long as `self`. All cross-process access to these words goes through atomics.
        unsafe { &*(self.map.as_ptr().add(at) as *const AtomicU64) }
    }

    /// Publish a frame. `bgra` is `stride × height` bytes with rows at least `width × 4` long;
    /// a frame of a different size than the file was made for is ignored (the view resizes by
    /// recreating the file).
    pub fn write(&mut self, bgra: &[u8], width: u32, height: u32, stride: usize) {
        if width != self.width || height != self.height || bgra.len() < stride * height as usize {
            return;
        }
        let next = self.atomic(SEQ_AT).load(Ordering::Relaxed) + 1;
        let len = slot_len(width, height);
        let start = HEADER + (next as usize % 2) * len;
        let row = width as usize * 4;
        for y in 0..height as usize {
            self.map[start + y * row..start + (y + 1) * row]
                .copy_from_slice(&bgra[y * stride..y * stride + row]);
        }
        self.atomic(SEQ_AT).store(next, Ordering::Release);
        self.beat();
    }

    /// How many frames have been written.
    pub fn seq(&self) -> u64 {
        self.atomic(SEQ_AT).load(Ordering::Relaxed)
    }

    /// The page didn't load: publish an empty frame, so nothing of it (or of what the view
    /// showed before) stays up, and say why. `code` is Chromium's net error, never 0.
    pub fn fail(&mut self, code: i32, name: &str) {
        // The empty frame first: a reader that sees the error already gets it as the latest
        // frame, never the old page.
        let empty = vec![0; slot_len(self.width, self.height)];
        self.write(&empty, self.width, self.height, self.width as usize * 4);
        let name = &name.as_bytes()[..name.len().min(HEADER - ERROR_NAME_AT)];
        self.map[ERROR_NAME_AT..HEADER].fill(0);
        self.map[ERROR_NAME_AT..ERROR_NAME_AT + name.len()].copy_from_slice(name);
        // The code last: a reader that sees it sees the name and the empty frame too.
        self.atomic(ERROR_AT)
            .store(u64::from(code as u32), Ordering::Release);
    }

    /// Say "still alive" without a new frame.
    pub fn beat(&self) {
        self.atomic(BEAT_AT).store(now_ms(), Ordering::Release);
    }
}

/// The engine's end.
pub struct FrameReader {
    map: Mmap,
    pub width: u32,
    pub height: u32,
}

impl FrameReader {
    pub fn open(path: &Path) -> std::io::Result<Self> {
        let file = std::fs::File::open(path)?;
        // SAFETY: read-only mapping; the writer never shrinks the file while the view exists.
        let map = unsafe { Mmap::map(&file)? };
        let bad = || {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "not a Castwright frame file",
            )
        };
        if map.len() < HEADER {
            return Err(bad());
        }
        let u32_at = |i: usize| u32::from_le_bytes(map[i..i + 4].try_into().unwrap());
        if u32_at(0) != MAGIC || u32_at(4) != VERSION {
            return Err(bad());
        }
        let (width, height) = (u32_at(8), u32_at(12));
        if map.len() < HEADER + 2 * slot_len(width, height) {
            return Err(bad());
        }
        Ok(Self { map, width, height })
    }

    fn atomic(&self, at: usize) -> &AtomicU64 {
        // SAFETY: as in `FrameWriter::atomic`; we only load.
        unsafe { &*(self.map.as_ptr().add(at) as *const AtomicU64) }
    }

    /// How many frames have been published (0 = none yet).
    pub fn seq(&self) -> u64 {
        self.atomic(SEQ_AT).load(Ordering::Acquire)
    }

    /// Why the page didn't load, if it didn't.
    pub fn error(&self) -> Option<String> {
        let code = self.atomic(ERROR_AT).load(Ordering::Acquire) as u32 as i32;
        if code == 0 {
            return None;
        }
        let name = String::from_utf8_lossy(&self.map[ERROR_NAME_AT..HEADER]);
        let name = name.trim_end_matches('\0');
        Some(if name.is_empty() {
            format!("net error {code}")
        } else {
            name.to_string()
        })
    }

    /// Milliseconds since the writer last said it was alive.
    pub fn heartbeat_age_ms(&self) -> u64 {
        now_ms().saturating_sub(self.atomic(BEAT_AT).load(Ordering::Acquire))
    }

    /// Copy the latest complete frame into `out` (resized to fit). Returns its sequence number,
    /// or `None` if there's no frame yet or the writer lapped us mid-copy (try again).
    pub fn read(&self, out: &mut Vec<u8>) -> Option<u64> {
        let seq = self.seq();
        if seq == 0 {
            return None;
        }
        let len = slot_len(self.width, self.height);
        let start = HEADER + (seq as usize % 2) * len;
        out.resize(len, 0);
        out.copy_from_slice(&self.map[start..start + len]);
        // If the writer published twice while we copied, it overwrote the slot we were reading.
        (self.seq() <= seq + 1).then_some(seq)
    }

    /// Hand the latest complete frame to `f` where it lies in the mapping, with no copy, and
    /// return its sequence number with what `f` returned. `None` if there's no frame yet, or
    /// if the writer lapped us while `f` ran: whatever `f` made of the frame may be torn, so
    /// throw it away or redo it (the writer is a whole frame period ahead, so `f` would have to
    /// take one to be lapped).
    pub fn with_latest<R>(&self, f: impl FnOnce(&[u8]) -> R) -> Option<(u64, R)> {
        let seq = self.seq();
        if seq == 0 {
            return None;
        }
        let len = slot_len(self.width, self.height);
        let start = HEADER + (seq as usize % 2) * len;
        let made = f(&self.map[start..start + len]);
        (self.seq() <= seq + 1).then_some((seq, made))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("cw-shm-{name}-{}", std::process::id()))
    }

    #[test]
    fn frames_round_trip_through_the_file() {
        let path = tmp("rt");
        let mut w = FrameWriter::create(&path, 4, 2).unwrap();
        let r = FrameReader::open(&path).unwrap();
        assert_eq!((r.width, r.height, r.seq()), (4, 2, 0));
        let mut out = vec![];
        assert_eq!(r.read(&mut out), None, "no frame yet");

        let frame: Vec<u8> = (0..32).collect();
        w.write(&frame, 4, 2, 16);
        assert_eq!(r.read(&mut out), Some(1));
        assert_eq!(out, frame);

        let frame2: Vec<u8> = (100..132).collect();
        w.write(&frame2, 4, 2, 16);
        assert_eq!(r.read(&mut out), Some(2));
        assert_eq!(out, frame2);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn the_latest_frame_is_lent_in_place() {
        let path = tmp("lend");
        let mut w = FrameWriter::create(&path, 4, 2).unwrap();
        let r = FrameReader::open(&path).unwrap();
        assert_eq!(r.with_latest(|b| b.to_vec()), None, "no frame yet");
        let frame: Vec<u8> = (0..32).collect();
        w.write(&frame, 4, 2, 16);
        assert_eq!(r.with_latest(|b| b.to_vec()), Some((1, frame)));
        // Lapped while lending: two frames published during `f`.
        let got = r.with_latest(|_| {
            w.write(&[1; 32], 4, 2, 16);
            w.write(&[2; 32], 4, 2, 16);
        });
        assert_eq!(
            got, None,
            "a frame read while the writer lapped it is refused"
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn padded_rows_are_packed() {
        let path = tmp("stride");
        let mut w = FrameWriter::create(&path, 2, 2).unwrap();
        // 2 px × 4 bytes = 8 bytes per row, sent with a 12-byte stride.
        let mut src = vec![0u8; 24];
        src[0..8].copy_from_slice(&[1; 8]);
        src[12..20].copy_from_slice(&[2; 8]);
        w.write(&src, 2, 2, 12);
        let mut out = vec![];
        FrameReader::open(&path).unwrap().read(&mut out).unwrap();
        assert_eq!(out, [[1u8; 8], [2u8; 8]].concat());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn wrong_sized_frames_are_ignored_and_heartbeat_is_fresh() {
        let path = tmp("size");
        let mut w = FrameWriter::create(&path, 4, 4).unwrap();
        w.write(&[0; 16], 2, 2, 8);
        let r = FrameReader::open(&path).unwrap();
        assert_eq!(r.seq(), 0);
        assert!(r.heartbeat_age_ms() < 1000);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_failed_page_says_why_over_an_empty_frame() {
        let path = tmp("failed");
        let mut w = FrameWriter::create(&path, 2, 2).unwrap();
        w.write(&[255; 16], 2, 2, 8);
        let r = FrameReader::open(&path).unwrap();
        assert_eq!(r.error(), None);
        w.fail(-102, "ERR_CONNECTION_REFUSED");
        assert_eq!(r.error().as_deref(), Some("ERR_CONNECTION_REFUSED"));
        let mut out = vec![];
        assert_eq!(r.read(&mut out), Some(2));
        assert_eq!(out, [0; 16], "nothing of the page stays up");
        // A name too long for the header is cut, not written over the frames.
        w.fail(
            -200,
            "ERR_A_NAME_THAT_IS_LONGER_THAN_THE_HEADER_HAS_ROOM_FOR",
        );
        assert_eq!(r.error().unwrap().len(), HEADER - ERROR_NAME_AT);
        w.fail(-2, "");
        assert_eq!(r.error().as_deref(), Some("net error -2"));
        // Opening the view again starts clean, on a new file as the engine does it (Windows
        // won't truncate one that's still mapped).
        drop((w, r));
        std::fs::remove_file(&path).unwrap();
        let _w = FrameWriter::create(&path, 2, 2).unwrap();
        assert_eq!(FrameReader::open(&path).unwrap().error(), None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn garbage_files_are_rejected() {
        let path = tmp("junk");
        std::fs::write(
            &path,
            b"definitely not a frame file, but longer than the 64-byte header..",
        )
        .unwrap();
        assert!(FrameReader::open(&path).is_err());
        std::fs::remove_file(&path).unwrap();
    }
}
