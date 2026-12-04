// SPDX-License-Identifier: AGPL-3.0-or-later
//! 3D colour lookup tables for the wgpu compositor's LUT filter: `.cube` files, and PNGs in
//! OBS's layout. Both come out as `size`³ RGBA texels, red fastest, then green, then blue.

use std::path::Path;

/// Load a LUT: `.cube` by its extension, anything else as an OBS-layout image.
pub fn load(path: &Path) -> Result<(u32, Vec<u8>), String> {
    let cube = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cube"));
    if cube {
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        parse_cube(&text)
    } else {
        let (w, h, rgba) = crate::wgpu_compositor::decode_image(path, None)?;
        from_obs_png(w, h, &rgba)
    }
}

/// An Adobe/Resolve `.cube` 3D LUT.
pub fn parse_cube(text: &str) -> Result<(u32, Vec<u8>), String> {
    let (mut size, mut min, mut max) = (0usize, [0.0f32; 3], [1.0f32; 3]);
    let mut out = Vec::new();
    let triple = |rest: &[&str]| -> Result<[f32; 3], String> {
        match rest {
            [a, b, c] => Ok([
                a.parse().map_err(|_| format!("bad number {a}"))?,
                b.parse().map_err(|_| format!("bad number {b}"))?,
                c.parse().map_err(|_| format!("bad number {c}"))?,
            ]),
            _ => Err(format!("expected three numbers, got {}", rest.len())),
        }
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        match words[0] {
            "TITLE" => {}
            "LUT_1D_SIZE" => return Err("1D LUTs aren't supported".into()),
            "LUT_3D_SIZE" => {
                size = words
                    .get(1)
                    .and_then(|n| n.parse().ok())
                    .filter(|n| (2..=256).contains(n))
                    .ok_or("LUT_3D_SIZE must be 2–256")?;
                out.reserve(size.pow(3) * 4);
            }
            "DOMAIN_MIN" => min = triple(&words[1..])?,
            "DOMAIN_MAX" => max = triple(&words[1..])?,
            w if w.starts_with(|c: char| c.is_ascii_alphabetic()) => {} // other keywords
            _ => {
                if size == 0 {
                    return Err("data before LUT_3D_SIZE".into());
                }
                let v = triple(&words)?;
                for i in 0..3 {
                    let t = (v[i] - min[i]) / (max[i] - min[i]).max(f32::EPSILON);
                    out.push((t.clamp(0.0, 1.0) * 255.0).round() as u8);
                }
                out.push(255);
            }
        }
    }
    if size == 0 {
        return Err("no LUT_3D_SIZE".into());
    }
    if out.len() != size.pow(3) * 4 {
        return Err(format!("{} entries for a {size}³ LUT", out.len() / 4));
    }
    Ok((size as u32, out))
}

/// OBS's PNG LUT: 512×512, 64 blue slices of 64×64 (red across, green down) in an 8×8 grid.
pub fn from_obs_png(width: u32, height: u32, rgba: &[u8]) -> Result<(u32, Vec<u8>), String> {
    const N: usize = 64;
    if (width, height) != (512, 512) || rgba.len() != 512 * 512 * 4 {
        return Err(format!(
            "a PNG LUT must be 512×512 (OBS's layout), not {width}×{height}"
        ));
    }
    let mut out = Vec::with_capacity(N.pow(3) * 4);
    for b in 0..N {
        let (tx, ty) = ((b % 8) * N, (b / 8) * N);
        for g in 0..N {
            for r in 0..N {
                let i = ((ty + g) * 512 + tx + r) * 4;
                out.extend_from_slice(&[rgba[i], rgba[i + 1], rgba[i + 2], 255]);
            }
        }
    }
    Ok((N as u32, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cube_file_parses_red_fastest_within_its_domain() {
        let text = "# an inverting 2³ LUT\nTITLE \"invert\"\nLUT_3D_SIZE 2\n\
                    DOMAIN_MIN 0 0 0\nDOMAIN_MAX 1 1 1\n\
                    1 1 1\n0 1 1\n1 0 1\n0 0 1\n1 1 0\n0 1 0\n1 0 0\n0 0 0\n";
        let (n, data) = parse_cube(text).unwrap();
        assert_eq!(n, 2);
        assert_eq!(&data[..8], &[255, 255, 255, 255, 0, 255, 255, 255]);
        assert_eq!(&data[28..], &[0, 0, 0, 255]);
    }

    #[test]
    fn broken_cube_files_say_what_is_wrong() {
        assert!(
            parse_cube("0 0 0\n")
                .unwrap_err()
                .contains("before LUT_3D_SIZE")
        );
        assert!(parse_cube("LUT_1D_SIZE 16\n").unwrap_err().contains("1D"));
        assert!(
            parse_cube("LUT_3D_SIZE 2\n0 0 0\n")
                .unwrap_err()
                .contains("1 entries")
        );
        assert!(
            parse_cube("LUT_3D_SIZE 2\n0 x 0\n")
                .unwrap_err()
                .contains("bad number")
        );
    }

    #[test]
    fn an_obs_png_lut_reads_its_slices_in_grid_order() {
        // An identity LUT in OBS's layout.
        let mut png = vec![0u8; 512 * 512 * 4];
        for b in 0..64usize {
            for g in 0..64usize {
                for r in 0..64usize {
                    let i = (((b / 8) * 64 + g) * 512 + (b % 8) * 64 + r) * 4;
                    png[i..i + 4].copy_from_slice(&[
                        (r * 4) as u8,
                        (g * 4) as u8,
                        (b * 4) as u8,
                        255,
                    ]);
                }
            }
        }
        let (n, data) = from_obs_png(512, 512, &png).unwrap();
        assert_eq!(n, 64);
        let at = |r: usize, g: usize, b: usize| {
            let i = ((b * 64 + g) * 64 + r) * 4;
            [data[i], data[i + 1], data[i + 2]]
        };
        assert_eq!(at(1, 2, 3), [4, 8, 12]);
        assert_eq!(at(63, 0, 63), [252, 0, 252]);
        assert!(from_obs_png(256, 256, &png[..256 * 256 * 4]).is_err());
    }
}
