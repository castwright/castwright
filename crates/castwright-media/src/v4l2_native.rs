// SPDX-License-Identifier: AGPL-3.0-or-later
//! A V4L2 camera's controls straight from the kernel: no `v4l2-ctl` to install
//! (castwright/castwright#439).
//!
//! Four ioctls, the same ones `v4l2-ctl --list-ctrls-menus` and `--set-ctrl` use:
//! `VIDIOC_QUERY_EXT_CTRL` walks the controls (and the class headings that group them),
//! `VIDIOC_QUERYMENU` reads a menu's items, `VIDIOC_G_CTRL` and `VIDIOC_S_CTRL` read and set a
//! value. Controls are named as `v4l2-ctl` names them (`White Balance, Automatic` →
//! `white_balance_automatic`), so values saved through either carry over.
//!
//! The workspace denies `unsafe`; this module allows it for the ioctl calls alone, each on a
//! plain `#[repr(C)]` struct laid out as in `<linux/videodev2.h>` and checked by size below.

#![allow(unsafe_code)]

use std::fs::OpenOptions;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

use castwright_core::device_controls::{Control, ControlKind, MenuOption};

use crate::v4l2_controls::Controls;

// <linux/videodev2.h>
const CTRL_FLAG_NEXT_CTRL: u32 = 0x8000_0000;
const CTRL_FLAG_NEXT_COMPOUND: u32 = 0x4000_0000;
const CTRL_FLAG_DISABLED: u32 = 0x0001;
const CTRL_FLAG_READ_ONLY: u32 = 0x0004;
const CTRL_FLAG_INACTIVE: u32 = 0x0010;
const CTRL_FLAG_WRITE_ONLY: u32 = 0x0040;

const CTRL_TYPE_INTEGER: u32 = 1;
const CTRL_TYPE_BOOLEAN: u32 = 2;
const CTRL_TYPE_MENU: u32 = 3;
const CTRL_TYPE_BUTTON: u32 = 4;
const CTRL_TYPE_CTRL_CLASS: u32 = 6;
const CTRL_TYPE_INTEGER_MENU: u32 = 9;

#[repr(C)]
#[derive(Clone, Copy)]
struct QueryExtCtrl {
    id: u32,
    ty: u32,
    name: [u8; 32],
    minimum: i64,
    maximum: i64,
    step: u64,
    default_value: i64,
    flags: u32,
    elem_size: u32,
    elems: u32,
    nr_of_dims: u32,
    dims: [u32; 4],
    reserved: [u32; 32],
}

/// `struct v4l2_querymenu` is packed: the union is a 32-byte name or an s64 value.
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct QueryMenu {
    id: u32,
    index: u32,
    name_or_value: [u8; 32],
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Ctrl {
    id: u32,
    value: i32,
}

const _: () = assert!(std::mem::size_of::<QueryExtCtrl>() == 232);
const _: () = assert!(std::mem::size_of::<QueryMenu>() == 44);
const _: () = assert!(std::mem::size_of::<Ctrl>() == 8);

/// `_IOWR('V', nr, size)`.
const fn iowr(nr: u32, size: usize) -> u32 {
    (3 << 30) | ((size as u32) << 16) | ((b'V' as u32) << 8) | nr
}
const VIDIOC_G_CTRL: u32 = iowr(27, std::mem::size_of::<Ctrl>());
const VIDIOC_S_CTRL: u32 = iowr(28, std::mem::size_of::<Ctrl>());
const VIDIOC_QUERYMENU: u32 = iowr(37, std::mem::size_of::<QueryMenu>());
const VIDIOC_QUERY_EXT_CTRL: u32 = iowr(103, std::mem::size_of::<QueryExtCtrl>());

/// One ioctl on `fd` with `arg`, retried on EINTR.
fn ioctl<T>(fd: RawFd, req: u32, arg: &mut T) -> std::io::Result<()> {
    loop {
        // SAFETY: `arg` is a live, exclusively borrowed `#[repr(C)]` struct of the size `req`
        // encodes (checked by the size asserts above); the kernel reads and writes only it.
        let r = unsafe { libc::ioctl(fd, req as _, std::ptr::from_mut(arg)) };
        if r >= 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn zeroed<T: Copy>() -> T {
    // SAFETY: only used for the plain-integer structs above, for which all-zero is valid.
    unsafe { std::mem::zeroed() }
}

fn c_str(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// `v4l2-ctl`'s name for a control: lowercase letters and digits, each run of anything else
/// one `_`, none at the ends (`White Balance, Automatic` → `white_balance_automatic`).
pub fn v4l2_ctl_name(name: &str) -> String {
    let mut out = String::new();
    let mut gap = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            if gap && !out.is_empty() {
                out.push('_');
            }
            gap = false;
            out.push(c.to_ascii_lowercase());
        } else {
            gap = true;
        }
    }
    out
}

/// The kernel's controls on a device.
pub struct Native;

impl Native {
    fn open(device: &str) -> Result<std::fs::File, String> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(device)
            .map_err(|e| format!("can't open {device}: {e}"))
    }

    fn menu(fd: RawFd, q: &QueryExtCtrl) -> Vec<MenuOption> {
        let mut out = Vec::new();
        for i in q.minimum..=q.maximum.min(q.minimum + 255) {
            let Ok(index) = u32::try_from(i) else {
                continue;
            };
            let mut m = QueryMenu {
                id: q.id,
                index,
                ..zeroed()
            };
            // Not every index in the range is an item (the PIXY's exposure menu skips 0 and 2).
            if ioctl(fd, VIDIOC_QUERYMENU, &mut m).is_err() {
                continue;
            }
            let raw = m.name_or_value;
            let label = if q.ty == CTRL_TYPE_INTEGER_MENU {
                let v = i64::from_ne_bytes(raw[..8].try_into().expect("8 bytes"));
                format!("{v} ({v:#x})")
            } else {
                c_str(&raw)
            };
            out.push(MenuOption {
                value: i64::from(index),
                label,
            });
        }
        out
    }
}

impl Controls for Native {
    fn list(&self, device: &str) -> Result<Vec<Control>, String> {
        let f = Self::open(device)?;
        let fd = f.as_raw_fd();
        let mut out = Vec::new();
        let mut group = String::new();
        let mut id = 0u32;
        loop {
            let mut q = QueryExtCtrl {
                id: id | CTRL_FLAG_NEXT_CTRL | CTRL_FLAG_NEXT_COMPOUND,
                ..zeroed()
            };
            if let Err(e) = ioctl(fd, VIDIOC_QUERY_EXT_CTRL, &mut q) {
                // EINVAL: past the last control.
                if e.raw_os_error() == Some(libc::EINVAL) {
                    break;
                }
                return Err(format!("{device}: reading its controls: {e}"));
            }
            id = q.id;
            let name = c_str(&q.name);
            if q.ty == CTRL_TYPE_CTRL_CLASS {
                group = name;
                continue;
            }
            if q.flags & CTRL_FLAG_DISABLED != 0 {
                continue;
            }
            let kind = match q.ty {
                // Nothing to choose (`zoom_continuous` with min = max = 0): left out, as the
                // v4l2-ctl reader does.
                CTRL_TYPE_INTEGER if q.minimum >= q.maximum => continue,
                CTRL_TYPE_INTEGER => ControlKind::Int {
                    min: q.minimum,
                    max: q.maximum,
                    step: i64::try_from(q.step).unwrap_or(1).max(1),
                },
                CTRL_TYPE_BOOLEAN => ControlKind::Bool,
                CTRL_TYPE_MENU | CTRL_TYPE_INTEGER_MENU => ControlKind::Menu {
                    options: Self::menu(fd, &q),
                },
                CTRL_TYPE_BUTTON => ControlKind::Button,
                // Strings, bitmasks, 64-bit and compound controls: not modelled.
                _ => continue,
            };
            let write_only = q.flags & CTRL_FLAG_WRITE_ONLY != 0;
            let value = if write_only || kind == ControlKind::Button {
                None
            } else {
                let mut c = Ctrl { id: q.id, value: 0 };
                ioctl(fd, VIDIOC_G_CTRL, &mut c)
                    .ok()
                    .map(|()| i64::from(c.value))
            };
            out.push(Control {
                id: v4l2_ctl_name(&name),
                name: castwright_core::device_controls::display_name(&v4l2_ctl_name(&name)),
                group: group.clone(),
                kind,
                default: (q.ty != CTRL_TYPE_BUTTON).then_some(q.default_value),
                value,
                inactive: q.flags & CTRL_FLAG_INACTIVE != 0,
                read_only: q.flags & CTRL_FLAG_READ_ONLY != 0,
                decimals: None,
                unit: None,
            });
        }
        Ok(out)
    }

    fn set(&self, device: &str, values: &[(String, i64)]) -> Result<(), String> {
        if values.is_empty() {
            return Ok(());
        }
        let f = Self::open(device)?;
        let fd = f.as_raw_fd();
        // Names back to ids: one walk of the controls.
        let mut ids = std::collections::HashMap::new();
        let mut id = 0u32;
        loop {
            let mut q = QueryExtCtrl {
                id: id | CTRL_FLAG_NEXT_CTRL | CTRL_FLAG_NEXT_COMPOUND,
                ..zeroed()
            };
            if ioctl(fd, VIDIOC_QUERY_EXT_CTRL, &mut q).is_err() {
                break;
            }
            id = q.id;
            ids.insert(v4l2_ctl_name(&c_str(&q.name)), q.id);
        }
        for (name, v) in values {
            let id = *ids
                .get(name)
                .ok_or_else(|| format!("{device} has no control `{name}`"))?;
            let value = i32::try_from(*v).map_err(|_| format!("{name}: {v} is out of range"))?;
            let mut c = Ctrl { id, value };
            ioctl(fd, VIDIOC_S_CTRL, &mut c)
                .map_err(|e| format!("{device}: setting {name}: {e}"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_v4l2_ctl() {
        // The PIXY's names as the kernel gives them, and as `v4l2-ctl` printed them.
        for (kernel, ctl) in [
            ("Brightness", "brightness"),
            ("White Balance, Automatic", "white_balance_automatic"),
            ("White Balance Temperature", "white_balance_temperature"),
            ("Power Line Frequency", "power_line_frequency"),
            ("Auto Exposure", "auto_exposure"),
            ("Exposure Time, Absolute", "exposure_time_absolute"),
            ("Focus, Automatic Continuous", "focus_automatic_continuous"),
            ("Pan (Absolute)", "pan_absolute"),
            ("  Zoom, Continuous ", "zoom_continuous"),
        ] {
            assert_eq!(v4l2_ctl_name(kernel), ctl);
        }
    }

    #[test]
    fn ioctl_numbers_match_the_header() {
        assert_eq!(VIDIOC_G_CTRL, 0xc008_561b);
        assert_eq!(VIDIOC_S_CTRL, 0xc008_561c);
        assert_eq!(VIDIOC_QUERYMENU, 0xc02c_5625);
        assert_eq!(VIDIOC_QUERY_EXT_CTRL, 0xc0e8_5667);
    }

    #[test]
    fn a_missing_device_says_so() {
        let e = Native.list("/dev/castwright-no-such-camera").unwrap_err();
        assert!(e.contains("can't open"), "{e}");
    }

    /// Against a real camera, beside `v4l2-ctl`: both must list the same controls the same
    /// way. `CASTWRIGHT_TEST_CAMERA=/dev/videoN`; reads only.
    #[test]
    fn lists_what_v4l2_ctl_lists() {
        let Some(dev) = std::env::var_os("CASTWRIGHT_TEST_CAMERA") else {
            return;
        };
        let dev = dev.to_string_lossy();
        let native = Native.list(&dev).unwrap();
        let ctl = crate::v4l2_controls::V4l2Ctl.list(&dev).unwrap();
        assert_eq!(native, ctl);
    }
}
