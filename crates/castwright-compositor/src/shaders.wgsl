// SPDX-License-Identifier: AGPL-3.0-or-later
// Layer pass: one textured quad per layer onto the RGBA canvas, straight (not premultiplied)
// alpha, blended in the canvas's own (gamma) space like the GL compositor.

struct Layer {
    rect: vec4f,     // x, y, width, height in canvas pixels
    crop: vec4f,     // u0, v0, u1, v1 of the source after the crop
    mul: vec4f,      // colour multiply (rgb), brightness (w)
    adj: vec4f,      // contrast, saturation, alpha, unused
    yuv0: vec4f,     // NV12 only: luma offset, luma scale, chroma scale, unused
    yuv1: vec4f,     // NV12 only: Cr→R, Cb→G, Cr→G, Cb→B
    canvas: vec2f,
    rotation: u32,   // clockwise degrees: 0, 90, 180, 270
    _pad: u32,
    key: vec4f,      // chroma key: key Cb, key Cr, similarity, smoothness
    fx: vec4f,       // key spill, sharpen amount, LUT amount, key on (1) / off (0)
};

@group(0) @binding(0) var<uniform> L: Layer;
@group(0) @binding(1) var samp: sampler;
@group(0) @binding(2) var tex_a: texture_2d<f32>; // the RGBA/BGRA layer, or the Y plane
@group(0) @binding(3) var tex_b: texture_2d<f32>; // the UV plane (a 1×1 stand-in otherwise)
@group(0) @binding(4) var mask_t: texture_2d<f32>; // the mask (1×1 opaque white without one)
@group(0) @binding(5) var lut_t: texture_3d<f32>;  // the LUT (1×1×1 without one)

struct VOut {
    @builtin(position) pos: vec4f,
    @location(0) uv: vec2f,
    @location(1) muv: vec2f,
};

@vertex
fn vs_layer(@builtin(vertex_index) i: u32) -> VOut {
    var c = array<vec2f, 6>(
        vec2f(0.0, 0.0), vec2f(1.0, 0.0), vec2f(0.0, 1.0),
        vec2f(0.0, 1.0), vec2f(1.0, 0.0), vec2f(1.0, 1.0),
    );
    let p = c[i];
    let px = L.rect.xy + p * L.rect.zw;
    // Which point of the (cropped) source lands at p, for a clockwise rotation.
    var s = p;
    switch L.rotation {
        case 90u: { s = vec2f(p.y, 1.0 - p.x); }
        case 180u: { s = vec2f(1.0 - p.x, 1.0 - p.y); }
        case 270u: { s = vec2f(1.0 - p.y, p.x); }
        default: {}
    }
    var o: VOut;
    o.pos = vec4f(px.x / L.canvas.x * 2.0 - 1.0, 1.0 - px.y / L.canvas.y * 2.0, 0.0, 1.0);
    o.uv = mix(L.crop.xy, L.crop.zw, s);
    o.muv = p;
    return o;
}

// The same colour adjustment as the GL compositor's shader: multiply, contrast around
// mid-grey, brightness, then saturation against Rec. 709 luma.
fn adjust(rgb: vec3f) -> vec3f {
    var c = rgb * L.mul.rgb;
    c = (c - 0.5) * L.adj.x + 0.5 + L.mul.w;
    let luma = dot(c, vec3f(0.2126, 0.7152, 0.0722));
    c = mix(vec3f(luma), c, L.adj.y);
    return clamp(c, vec3f(0.0), vec3f(1.0));
}

// Half the offset between the four taps a shrunk layer is filtered with, along one screen
// axis. `d` is how far the source coordinate moves per canvas pixel. At 1:1 or larger the
// spread is zero (one plain bilinear sample, so text stays crisp); from 2:1 down the four
// bilinear taps cover the footprint, so a camera shrunk to a corner doesn't shimmer.
fn spread(d: vec2f, size: vec2f) -> vec2f {
    let texels = length(d * size);
    return d * 0.25 * clamp(texels - 1.0, 0.0, 1.0);
}

fn layer_alpha(a: f32, muv: vec2f) -> f32 {
    return a * L.adj.z * textureSampleLevel(mask_t, samp, muv, 0.0).a;
}

// One bilinear tap of each kind of source, as straight RGBA.
fn tap_rgba(uv: vec2f) -> vec4f {
    return textureSampleLevel(tex_a, samp, uv, 0.0);
}

fn tap_nv12(uv: vec2f) -> vec4f {
    let y = (textureSampleLevel(tex_a, samp, uv, 0.0).r - L.yuv0.x) * L.yuv0.y;
    let c = (textureSampleLevel(tex_b, samp, uv, 0.0).rg - vec2f(128.0 / 255.0)) * L.yuv0.z;
    let rgb = vec3f(
        y + L.yuv1.x * c.y,
        y - L.yuv1.y * c.x - L.yuv1.z * c.y,
        y + L.yuv1.w * c.x,
    );
    return vec4f(clamp(rgb, vec3f(0.0), vec3f(1.0)), 1.0);
}

// Unsharp mask against the four neighbouring source pixels.
fn sharpened(c: vec4f, n: vec4f) -> vec4f {
    let rgb = c.rgb + L.fx.y * (4.0 * c.rgb - n.rgb);
    return vec4f(clamp(rgb, vec3f(0.0), vec3f(1.0)), c.a);
}

// The filters after sampling: chroma key, LUT, colour adjust, then alpha and the mask.
// OBS's chroma key v2 maths, on BT.709 chroma.
fn finish(src: vec4f, muv: vec2f) -> vec4f {
    var rgb = src.rgb;
    var a = src.a;
    if L.fx.w > 0.5 {
        let cbcr = vec2f(
            dot(rgb, vec3f(-0.100644, -0.338572, 0.439216)),
            dot(rgb, vec3f(0.439216, -0.398942, -0.040274)),
        );
        let base = distance(cbcr, L.key.xy) - L.key.z;
        a *= pow(clamp(base / L.key.w, 0.0, 1.0), 1.5);
        let keep = pow(clamp(base / L.fx.x, 0.0, 1.0), 1.5);
        rgb = mix(vec3f(dot(rgb, vec3f(0.2126, 0.7152, 0.0722))), rgb, keep);
    }
    if L.fx.z > 0.0 {
        let n = f32(textureDimensions(lut_t).x);
        let at = rgb * ((n - 1.0) / n) + 0.5 / n;
        rgb = mix(rgb, textureSampleLevel(lut_t, samp, at, 0.0).rgb, L.fx.z);
    }
    return vec4f(adjust(rgb), layer_alpha(a, muv));
}

@fragment
fn fs_rgba(v: VOut) -> @location(0) vec4f {
    let size = vec2f(textureDimensions(tex_a));
    let ox = spread(dpdx(v.uv), size);
    let oy = spread(dpdy(v.uv), size);
    var c = 0.25 * (tap_rgba(v.uv - ox - oy) + tap_rgba(v.uv + ox - oy)
        + tap_rgba(v.uv - ox + oy) + tap_rgba(v.uv + ox + oy));
    if L.fx.y > 0.0 {
        let t = 1.0 / size;
        c = sharpened(c, tap_rgba(v.uv + vec2f(t.x, 0.0)) + tap_rgba(v.uv - vec2f(t.x, 0.0))
            + tap_rgba(v.uv + vec2f(0.0, t.y)) + tap_rgba(v.uv - vec2f(0.0, t.y)));
    }
    return finish(c, v.muv);
}

@fragment
fn fs_nv12(v: VOut) -> @location(0) vec4f {
    let size = vec2f(textureDimensions(tex_a));
    let ox = spread(dpdx(v.uv), size);
    let oy = spread(dpdy(v.uv), size);
    var c = 0.25 * (tap_nv12(v.uv - ox - oy) + tap_nv12(v.uv + ox - oy)
        + tap_nv12(v.uv - ox + oy) + tap_nv12(v.uv + ox + oy));
    if L.fx.y > 0.0 {
        let t = 1.0 / size;
        c = sharpened(c, tap_nv12(v.uv + vec2f(t.x, 0.0)) + tap_nv12(v.uv - vec2f(t.x, 0.0))
            + tap_nv12(v.uv + vec2f(0.0, t.y)) + tap_nv12(v.uv - vec2f(0.0, t.y)));
    }
    return finish(c, v.muv);
}

// Output pass: canvas → NV12 planes (BT.709, limited range), at any output size.

@group(0) @binding(0) var csamp: sampler;
@group(0) @binding(1) var canvas_t: texture_2d<f32>;

struct FOut {
    @builtin(position) pos: vec4f,
    @location(0) uv: vec2f,
};

@vertex
fn vs_full(@builtin(vertex_index) i: u32) -> FOut {
    let p = vec2f(f32((i << 1u) & 2u), f32(i & 2u));
    var o: FOut;
    o.pos = vec4f(p * 2.0 - 1.0, 0.0, 1.0);
    o.uv = vec2f(p.x, 1.0 - p.y);
    return o;
}

@fragment
fn fs_y(v: FOut) -> @location(0) f32 {
    let c = textureSample(canvas_t, csamp, v.uv).rgb;
    return 16.0 / 255.0 + dot(c, vec3f(0.182586, 0.614231, 0.062007));
}

@fragment
fn fs_uv(v: FOut) -> @location(0) vec2f {
    let c = textureSample(canvas_t, csamp, v.uv).rgb;
    let cb = 128.0 / 255.0 + dot(c, vec3f(-0.100644, -0.338572, 0.439216));
    let cr = 128.0 / 255.0 + dot(c, vec3f(0.439216, -0.398942, -0.040274));
    return vec2f(cb, cr);
}

// The canvas scaled for a BGRA preview target (the GPU stores it as BGRA), opaque.
@fragment
fn fs_copy(v: FOut) -> @location(0) vec4f {
    return vec4f(textureSample(canvas_t, csamp, v.uv).rgb, 1.0);
}
