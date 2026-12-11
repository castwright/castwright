// SPDX-License-Identifier: AGPL-3.0-or-later
//! Pixel tests for each kind of placement. They need a GPU adapter (lavapipe will do); without
//! one they skip, unless `CW_REQUIRE_GPU` is set, as it is in CI.

use castwright_compositor::{
    ChromaKey, Color, Compositor, Draw, Gpu, Pixels, Rect, SourceTexture, YuvMatrix,
};

/// The GPU for one test, held alone: tests take turns, because lavapipe 26.2 has crashed
/// with several devices working at once, and the engine only ever has one.
struct TestGpu {
    gpu: Gpu,
    _turn: std::sync::MutexGuard<'static, ()>,
}

impl std::ops::Deref for TestGpu {
    type Target = Gpu;
    fn deref(&self) -> &Gpu {
        &self.gpu
    }
}

fn gpu() -> Option<TestGpu> {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    match Gpu::new() {
        Ok(gpu) => Some(TestGpu { gpu, _turn: turn }),
        Err(e) if std::env::var_os("CW_REQUIRE_GPU").is_some() => panic!("{e}"),
        Err(e) => {
            eprintln!("skipping: {e}");
            None
        }
    }
}

const W: u32 = 64;
const H: u32 = 32;

/// A `w`×`h` RGBA image filled by `f(x, y)`.
fn image(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
    (0..h)
        .flat_map(|y| (0..w).map(move |x| (x, y)))
        .flat_map(|(x, y)| f(x, y))
        .collect()
}

fn rgba(c: &Compositor, w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 4]) -> SourceTexture {
    let data = image(w, h, f);
    let mut t = None;
    c.upload(
        &mut t,
        w,
        h,
        Pixels::Rgba {
            data: &data,
            stride: w * 4,
        },
    )
    .unwrap();
    t.unwrap()
}

fn solid(c: &Compositor, px: [u8; 4]) -> SourceTexture {
    rgba(c, 8, 8, |_, _| px)
}

fn rect(x: f32, y: f32, width: f32, height: f32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

fn at(canvas: &[u8], x: u32, y: u32) -> [u8; 4] {
    let i = ((y * W + x) * 4) as usize;
    canvas[i..i + 4].try_into().unwrap()
}

fn near(got: [u8; 4], want: [u8; 4], tol: u8) -> bool {
    got.iter().zip(want).all(|(&g, w)| g.abs_diff(w) <= tol)
}

#[track_caller]
fn assert_px(canvas: &[u8], x: u32, y: u32, want: [u8; 4]) {
    let got = at(canvas, x, y);
    assert!(near(got, want, 3), "({x}, {y}): got {got:?}, want {want:?}");
}

const RED: [u8; 4] = [255, 0, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const BLACK: [u8; 4] = [0, 0, 0, 255];

#[test]
fn a_layer_lands_in_its_rect_on_black() {
    let Some(g) = gpu() else { return };
    let mut c = Compositor::new(&g, W, H).unwrap();
    let red = solid(&c, RED);
    c.render(&[Draw::new(&red, rect(16.0, 8.0, 16.0, 8.0))])
        .unwrap();
    let px = c.read_canvas().unwrap();
    assert_px(&px, 20, 10, RED);
    assert_px(&px, 31, 15, RED);
    assert_px(&px, 15, 10, BLACK);
    assert_px(&px, 32, 10, BLACK);
    assert_px(&px, 20, 16, BLACK);
}

#[test]
fn later_layers_draw_on_top() {
    let Some(g) = gpu() else { return };
    let mut c = Compositor::new(&g, W, H).unwrap();
    let (red, blue) = (solid(&c, RED), solid(&c, BLUE));
    c.render(&[
        Draw::new(&red, rect(0.0, 0.0, 40.0, 32.0)),
        Draw::new(&blue, rect(24.0, 0.0, 40.0, 32.0)),
    ])
    .unwrap();
    let px = c.read_canvas().unwrap();
    assert_px(&px, 10, 10, RED);
    assert_px(&px, 30, 10, BLUE);
}

#[test]
fn crop_trims_the_source_before_it_is_stretched() {
    let Some(g) = gpu() else { return };
    let mut c = Compositor::new(&g, W, H).unwrap();
    // Left half red, right half blue; cropping the right half leaves red across the box.
    let src = rgba(&c, 32, 16, |x, _| if x < 16 { RED } else { BLUE });
    let mut d = Draw::new(&src, rect(0.0, 0.0, 64.0, 32.0));
    d.crop = [0, 0, 16, 0];
    c.render(&[d]).unwrap();
    let px = c.read_canvas().unwrap();
    assert_px(&px, 2, 16, RED);
    assert_px(&px, 61, 16, RED);
}

#[test]
fn rotation_is_clockwise_after_the_crop() {
    let Some(g) = gpu() else { return };
    let mut c = Compositor::new(&g, W, H).unwrap();
    // Top half red, bottom half blue. Turned 90° clockwise, the top ends up on the right.
    let src = rgba(&c, 16, 16, |_, y| if y < 8 { RED } else { BLUE });
    let mut d = Draw::new(&src, rect(0.0, 0.0, 32.0, 32.0));
    d.rotation = 90;
    let mut e = Draw::new(&src, rect(32.0, 0.0, 32.0, 32.0));
    e.rotation = 270;
    c.render(&[d, e]).unwrap();
    let px = c.read_canvas().unwrap();
    assert_px(&px, 4, 16, BLUE);
    assert_px(&px, 28, 16, RED);
    assert_px(&px, 36, 16, RED);
    assert_px(&px, 60, 16, BLUE);

    let mut d = Draw::new(&src, rect(0.0, 0.0, 64.0, 32.0));
    d.rotation = 180;
    c.render(&[d]).unwrap();
    let px = c.read_canvas().unwrap();
    assert_px(&px, 32, 4, BLUE);
    assert_px(&px, 32, 28, RED);
}

#[test]
fn alpha_blends_straight_over_what_is_below() {
    let Some(g) = gpu() else { return };
    let mut c = Compositor::new(&g, W, H).unwrap();
    let white = solid(&c, [255; 4]);
    // A page pixel at half alpha, drawn at full layer alpha.
    let glass = solid(&c, [255, 255, 255, 128]);
    let mut d = Draw::new(&white, rect(0.0, 0.0, 32.0, 32.0));
    d.alpha = 0.5;
    c.render(&[d, Draw::new(&glass, rect(32.0, 0.0, 32.0, 32.0))])
        .unwrap();
    let px = c.read_canvas().unwrap();
    assert_px(&px, 16, 16, [128, 128, 128, 255]);
    assert_px(&px, 48, 16, [128, 128, 128, 255]);
}

#[test]
fn transparent_pixels_show_the_layer_below() {
    let Some(g) = gpu() else { return };
    let mut c = Compositor::new(&g, W, H).unwrap();
    let red = solid(&c, RED);
    let page = rgba(&c, 16, 16, |x, _| if x < 8 { [0, 0, 0, 0] } else { BLUE });
    c.render(&[
        Draw::new(&red, rect(0.0, 0.0, 64.0, 32.0)),
        Draw::new(&page, rect(0.0, 0.0, 64.0, 32.0)),
    ])
    .unwrap();
    let px = c.read_canvas().unwrap();
    assert_px(&px, 8, 16, RED);
    assert_px(&px, 56, 16, BLUE);
}

#[test]
fn a_mask_shapes_the_layer() {
    let Some(g) = gpu() else { return };
    let mut c = Compositor::new(&g, W, H).unwrap();
    let red = solid(&c, RED);
    let mask = rgba(&c, 16, 16, |x, _| {
        if x < 8 { [0, 0, 0, 0] } else { [0, 0, 0, 255] }
    });
    let mut d = Draw::new(&red, rect(0.0, 0.0, 64.0, 32.0));
    d.mask = Some(&mask);
    c.render(&[d]).unwrap();
    let px = c.read_canvas().unwrap();
    assert_px(&px, 8, 16, BLACK);
    assert_px(&px, 56, 16, RED);
}

#[test]
fn colour_adjust_matches_the_gl_shader() {
    let Some(g) = gpu() else { return };
    let mut c = Compositor::new(&g, W, H).unwrap();
    let grey = solid(&c, [200, 200, 200, 255]);
    let mut d = Draw::new(&grey, rect(0.0, 0.0, 32.0, 32.0));
    // The BENCH dim: multiply by 0.5.
    d.color = Color {
        multiply: [0.5; 3],
        ..Color::NEUTRAL
    };
    let red = solid(&c, RED);
    let mut e = Draw::new(&red, rect(32.0, 0.0, 32.0, 32.0));
    e.color = Color {
        saturation: 0.0,
        ..Color::NEUTRAL
    };
    c.render(&[d, e]).unwrap();
    let px = c.read_canvas().unwrap();
    assert_px(&px, 16, 16, [100, 100, 100, 255]);
    // Fully desaturated red is its Rec. 709 luma: 0.2126.
    assert_px(&px, 48, 16, [54, 54, 54, 255]);
}

#[test]
fn bgra_pages_come_out_the_right_colour() {
    let Some(g) = gpu() else { return };
    let mut c = Compositor::new(&g, W, H).unwrap();
    let bgra = [255u8, 0, 0, 255].repeat(64); // blue, in BGRA order
    let mut t = None;
    c.upload(
        &mut t,
        8,
        8,
        Pixels::Bgra {
            data: &bgra,
            stride: 32,
        },
    )
    .unwrap();
    c.render(&[Draw::new(t.as_ref().unwrap(), rect(0.0, 0.0, 64.0, 32.0))])
        .unwrap();
    assert_px(&c.read_canvas().unwrap(), 32, 16, BLUE);
}

#[test]
fn shrunk_layers_are_filtered_and_unscaled_ones_stay_sharp() {
    let Some(g) = gpu() else { return };
    let mut c = Compositor::new(&g, W, H).unwrap();
    // One-pixel black and white stripes shrunk 3:1. A single bilinear tap lands on one stripe
    // per pixel and comes out as full black/white bars. Even an ideal 3-texel box leaves
    // 85/170 bars (three texels can't average evenly); the four taps give 64/191.
    let stripes = rgba(&c, 96, 16, |x, _| {
        if x % 2 == 0 { [0, 0, 0, 255] } else { [255; 4] }
    });
    let sharp = rgba(&c, 32, 16, |x, _| {
        if x % 2 == 0 { [0, 0, 0, 255] } else { [255; 4] }
    });
    c.render(&[
        Draw::new(&stripes, rect(0.0, 0.0, 32.0, 16.0)),
        Draw::new(&sharp, rect(32.0, 0.0, 32.0, 16.0)),
    ])
    .unwrap();
    let px = c.read_canvas().unwrap();
    for x in 2..30 {
        let (v, next) = (at(&px, x, 8)[0], at(&px, x + 1, 8)[0]);
        assert!((40..=215).contains(&v), "shrunk x={x}: {v}");
        assert!(v.abs_diff(next) <= 150, "shrunk x={x}: {v} next to {next}");
    }
    for x in 32..64 {
        let want = if x % 2 == 0 { 0 } else { 255 };
        assert_px(&px, x, 8, [want, want, want, 255]);
    }
}

/// A flat NV12 frame of one colour, with padded strides like a decoder's.
fn nv12(c: &Compositor, y: u8, u: u8, v: u8, matrix: YuvMatrix) -> SourceTexture {
    let (w, h, stride) = (16u32, 16u32, 32u32);
    let yp = vec![y; (stride * h) as usize];
    let uvp = [u, v].repeat((stride / 2 * h / 2) as usize);
    let mut t = None;
    c.upload(
        &mut t,
        w,
        h,
        Pixels::Nv12 {
            y: &yp,
            y_stride: stride,
            uv: &uvp,
            uv_stride: stride,
            matrix,
        },
    )
    .unwrap();
    t.unwrap()
}

#[test]
fn nv12_cameras_convert_with_their_own_matrix() {
    let Some(g) = gpu() else { return };
    let mut c = Compositor::new(&g, W, H).unwrap();
    // BT.709 limited red, and BT.601 full-range (JPEG) red.
    let hd = nv12(&c, 63, 102, 240, YuvMatrix::Bt709Limited);
    let jpeg = nv12(&c, 76, 85, 255, YuvMatrix::Bt601Full);
    let white = nv12(&c, 235, 128, 128, YuvMatrix::Bt709Limited);
    c.render(&[
        Draw::new(&hd, rect(0.0, 0.0, 21.0, 32.0)),
        Draw::new(&jpeg, rect(21.0, 0.0, 21.0, 32.0)),
        Draw::new(&white, rect(42.0, 0.0, 22.0, 32.0)),
    ])
    .unwrap();
    let px = c.read_canvas().unwrap();
    assert!(near(at(&px, 10, 16), RED, 4), "{:?}", at(&px, 10, 16));
    assert!(near(at(&px, 31, 16), RED, 4), "{:?}", at(&px, 31, 16));
    assert_px(&px, 53, 16, [255; 4]);
}

#[test]
fn the_canvas_converts_to_limited_range_nv12_at_each_output_size() {
    let Some(g) = gpu() else { return };
    let mut c = Compositor::new(&g, W, H).unwrap();
    let white = solid(&c, [255; 4]);
    c.render(&[Draw::new(&white, rect(0.0, 0.0, 32.0, 32.0))])
        .unwrap();
    let full = c.nv12_target(W, H).unwrap();
    let half = c.nv12_target(W / 2, H / 2).unwrap();
    c.convert(&[&full, &half]);
    let mut out = Vec::new();
    c.read_nv12(&full, &mut out).unwrap();
    assert_eq!(out.len(), (W * H * 3 / 2) as usize);
    let y = |x: u32, row: u32| out[(row * W + x) as usize];
    assert!(y(8, 8).abs_diff(235) <= 1, "white Y {}", y(8, 8));
    assert!(y(56, 8).abs_diff(16) <= 1, "black Y {}", y(56, 8));
    let uv = &out[(W * H) as usize..];
    assert!(uv[0].abs_diff(128) <= 1 && uv[1].abs_diff(128) <= 1);

    c.read_nv12(&half, &mut out).unwrap();
    assert_eq!(out.len(), (W / 2 * H / 2 * 3 / 2) as usize);
    assert!(out[4 * 32 + 4].abs_diff(235) <= 1);
    assert!(out[4 * 32 + 28].abs_diff(16) <= 1);
}

#[test]
fn reuploading_the_same_size_reuses_the_texture_and_bad_frames_are_refused() {
    let Some(g) = gpu() else { return };
    let mut c = Compositor::new(&g, W, H).unwrap();
    let mut t = None;
    let red = image(8, 8, |_, _| RED);
    let blue = image(8, 8, |_, _| BLUE);
    for data in [&red, &blue] {
        c.upload(&mut t, 8, 8, Pixels::Rgba { data, stride: 32 })
            .unwrap();
    }
    c.render(&[Draw::new(t.as_ref().unwrap(), rect(0.0, 0.0, 64.0, 32.0))])
        .unwrap();
    assert_px(&c.read_canvas().unwrap(), 32, 16, BLUE);
    // Too few bytes for the frame.
    assert!(
        c.upload(
            &mut t,
            8,
            8,
            Pixels::Rgba {
                data: &red[..100],
                stride: 32
            }
        )
        .is_err()
    );
    assert!(c.nv12_target(63, 32).is_err());
    let mut d = Draw::new(t.as_ref().unwrap(), rect(0.0, 0.0, 8.0, 8.0));
    d.rotation = 45;
    assert!(c.render(&[d]).is_err());
}

#[test]
fn an_async_readback_matches_the_blocking_one() {
    let Some(g) = gpu() else { return };
    let mut c = Compositor::new(&g, W, H).unwrap();
    let red = solid(&c, RED);
    let blue = solid(&c, BLUE);
    c.render(&[
        Draw::new(&red, rect(0.0, 0.0, 32.0, 32.0)),
        Draw::new(&blue, rect(32.0, 0.0, 32.0, 32.0)),
    ])
    .unwrap();
    let t = c.nv12_target(W, H).unwrap();
    c.convert(&[&t]);
    let read = c.start_read_nv12(&t);
    let mut got = Vec::new();
    let mut tries = 0;
    while !c.finish_read(&read, &mut got).unwrap() {
        tries += 1;
        assert!(tries < 2000, "the readback never finished");
        c.poll();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let mut want = Vec::new();
    c.read_nv12(&t, &mut want).unwrap();
    assert_eq!(got.len(), (W * H * 3 / 2) as usize);
    assert_eq!(got, want);
    // Collected once: a second finish has nothing to give.
    assert!(!c.finish_read(&read, &mut got).unwrap());
}

#[test]
fn a_chroma_key_cuts_the_screen_colour_and_keeps_the_rest() {
    let Some(g) = gpu() else { return };
    let mut c = Compositor::new(&g, W, H).unwrap();
    let below = solid(&c, BLUE);
    // Left half green screen, right half red.
    let screen = rgba(&c, 16, 8, |x, _| if x < 8 { [0, 255, 0, 255] } else { RED });
    let mut d = Draw::new(&screen, rect(0.0, 0.0, 64.0, 32.0));
    d.key = Some(ChromaKey {
        color: [0.0, 1.0, 0.0],
        similarity: 0.4,
        smoothness: 0.08,
        spill: 0.1,
    });
    c.render(&[Draw::new(&below, rect(0.0, 0.0, 64.0, 32.0)), d])
        .unwrap();
    let px = c.read_canvas().unwrap();
    assert_px(&px, 8, 16, BLUE);
    assert_px(&px, 56, 16, RED);
}

#[test]
fn sharpen_steepens_an_edge_and_leaves_flat_areas_alone() {
    let Some(g) = gpu() else { return };
    let mut c = Compositor::new(&g, W, H).unwrap();
    // A step from dark to light grey drawn 1:1, so each canvas pixel is one source pixel.
    let step = rgba(&c, W, H, |x, _| {
        let v = if x < 32 { 64 } else { 192 };
        [v, v, v, 255]
    });
    let mut d = Draw::new(&step, rect(0.0, 0.0, W as f32, H as f32));
    d.sharpen = 0.5;
    c.render(&[d]).unwrap();
    let px = c.read_canvas().unwrap();
    // Each side of the edge is pushed away from the other: 64 - 0.5 × 128 and
    // 192 + 0.5 × 128, clamped.
    assert_px(&px, 31, 16, BLACK);
    assert_px(&px, 32, 16, [255, 255, 255, 255]);
    assert_px(&px, 4, 16, [64, 64, 64, 255]);
    assert_px(&px, 60, 16, [192, 192, 192, 255]);
}

#[test]
fn a_lut_remaps_colours_and_its_amount_blends_it() {
    let Some(g) = gpu() else { return };
    let mut c = Compositor::new(&g, W, H).unwrap();
    // A 2³ LUT that inverts: entry (r, g, b) holds (1-r, 1-g, 1-b).
    let mut data = Vec::new();
    for b in 0..2u8 {
        for g_ in 0..2u8 {
            for r in 0..2u8 {
                data.extend_from_slice(&[255 * (1 - r), 255 * (1 - g_), 255 * (1 - b), 255]);
            }
        }
    }
    let lut = c.lut(2, &data).unwrap();
    assert!(c.lut(3, &data).is_err(), "a LUT's size must match its data");
    let red = solid(&c, RED);
    let mut full = Draw::new(&red, rect(0.0, 0.0, 32.0, 32.0));
    full.lut = Some((&lut, 1.0));
    let mut half = Draw::new(&red, rect(32.0, 0.0, 32.0, 32.0));
    half.lut = Some((&lut, 0.5));
    c.render(&[full, half]).unwrap();
    let px = c.read_canvas().unwrap();
    assert_px(&px, 16, 16, [0, 255, 255, 255]);
    assert_px(&px, 48, 16, [128, 128, 128, 255]);
}

#[test]
fn the_probe_names_the_adapter_the_gpu_opens() {
    let Some(gpu) = gpu() else { return };
    let (name, _software) = castwright_compositor::probe().unwrap();
    assert_eq!(name, gpu.name());
}

#[test]
fn a_bgra_readback_is_the_canvas_scaled_and_skips_while_in_flight() {
    let Some(g) = gpu() else { return };
    let mut c = Compositor::new(&g, W, H).unwrap();
    let red = solid(&c, RED);
    let blue = solid(&c, BLUE);
    c.render(&[
        Draw::new(&red, rect(0.0, 0.0, 32.0, 32.0)),
        Draw::new(&blue, rect(32.0, 0.0, 32.0, 32.0)),
    ])
    .unwrap();
    // Half size: 32×16, left red, right blue, BGRA and opaque.
    let mut t = c.bgra_target(W / 2, H / 2).unwrap();
    assert!(c.start_read_bgra(&mut t));
    assert!(!c.start_read_bgra(&mut t), "one read in flight at a time");
    let mut got = Vec::new();
    let mut tries = 0;
    while !c
        .finish_read_bgra(&mut t, |data, stride| {
            for row in data.chunks(stride).take((H / 2) as usize) {
                got.extend_from_slice(&row[..(W / 2 * 4) as usize]);
            }
        })
        .unwrap()
    {
        tries += 1;
        assert!(tries < 2000, "the readback never finished");
        c.poll();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(got.len(), (W / 2 * H / 2 * 4) as usize);
    let px = |x: usize, y: usize| &got[(y * (W / 2) as usize + x) * 4..][..4];
    assert_eq!(px(2, 8), [0, 0, 255, 255], "red, as BGRA");
    assert_eq!(px(29, 8), [255, 0, 0, 255], "blue, as BGRA");
    // Collected: the next one can start.
    assert!(c.start_read_bgra(&mut t));
}

/// A frame from someone else's GPU memory (a browser view's DMA-BUF in the engine) is copied
/// into a texture of the compositor's own, which draws like an upload and reads back for
/// stills. The DMA-BUF import itself needs Vulkan on Linux; this covers what follows it.
#[test]
fn a_copied_frame_draws_and_reads_back() {
    let Some(gpu) = gpu() else { return };
    let copier = gpu.frame_copier();
    let bgra: Vec<u8> = image(W, H, |x, _| {
        if x < W / 2 {
            [255, 0, 0, 255]
        } else {
            [0, 0, 255, 255]
        }
    });
    let src = copier.source_from_bgra(W, H, &bgra).unwrap();
    let mut dst = None;
    copier
        .copy_bgra(&src, &mut dst, std::time::Duration::from_secs(5))
        .unwrap();
    let t = dst.clone().unwrap();
    assert_eq!((t.width(), t.height()), (W, H));
    assert_eq!(copier.read_bgra(&t).unwrap(), bgra);
    // The same size again lands in the same texture.
    copier
        .copy_bgra(&src, &mut dst, std::time::Duration::from_secs(5))
        .unwrap();
    assert!(std::sync::Arc::ptr_eq(&t, dst.as_ref().unwrap()));
    // BGRA blue-then-red reads as RGBA blue-then-red on the canvas.
    let mut c = Compositor::new(&gpu, W, H).unwrap();
    c.render(&[Draw::new(
        &t,
        Rect {
            x: 0.0,
            y: 0.0,
            width: W as f32,
            height: H as f32,
        },
    )])
    .unwrap();
    let px = c.read_canvas().unwrap();
    assert_eq!(&px[0..4], &[0, 0, 255, 255]);
    let right = ((W - 1) * 4) as usize;
    assert_eq!(&px[right..right + 4], &[255, 0, 0, 255]);
}

#[test]
fn only_copied_frames_read_back() {
    let Some(gpu) = gpu() else { return };
    let c = Compositor::new(&gpu, W, H).unwrap();
    let t = rgba(&c, 2, 2, |_, _| [1, 2, 3, 255]);
    assert!(gpu.frame_copier().read_bgra(&t).is_err());
}
