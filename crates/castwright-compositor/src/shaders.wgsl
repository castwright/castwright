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
};

@group(0) @binding(0) var<uniform> L: Layer;
@group(0) @binding(1) var samp: sampler;
@group(0) @binding(2) var tex_a: texture_2d<f32>; // the RGBA/BGRA layer, or the Y plane
@group(0) @binding(3) var tex_b: texture_2d<f32>; // the UV plane (a 1×1 stand-in otherwise)
@group(0) @binding(4) var mask_t: texture_2d<f32>; // the mask (1×1 opaque white without one)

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
    return a * L.adj.z * textureSample(mask_t, samp, muv).a;
}

@fragment
fn fs_rgba(v: VOut) -> @location(0) vec4f {
    let size = vec2f(textureDimensions(tex_a));
    let ox = spread(dpdx(v.uv), size);
    let oy = spread(dpdy(v.uv), size);
    let c = 0.25 * (textureSample(tex_a, samp, v.uv - ox - oy) + textureSample(tex_a, samp, v.uv + ox - oy)
        + textureSample(tex_a, samp, v.uv - ox + oy) + textureSample(tex_a, samp, v.uv + ox + oy));
    return vec4f(adjust(c.rgb), layer_alpha(c.a, v.muv));
}

@fragment
fn fs_nv12(v: VOut) -> @location(0) vec4f {
    let size = vec2f(textureDimensions(tex_a));
    let ox = spread(dpdx(v.uv), size);
    let oy = spread(dpdy(v.uv), size);
    let a = v.uv - ox - oy;
    let b = v.uv + ox - oy;
    let e = v.uv - ox + oy;
    let f = v.uv + ox + oy;
    let ys = 0.25 * (textureSample(tex_a, samp, a).r + textureSample(tex_a, samp, b).r
        + textureSample(tex_a, samp, e).r + textureSample(tex_a, samp, f).r);
    let cs = 0.25 * (textureSample(tex_b, samp, a).rg + textureSample(tex_b, samp, b).rg
        + textureSample(tex_b, samp, e).rg + textureSample(tex_b, samp, f).rg);
    let y = (ys - L.yuv0.x) * L.yuv0.y;
    let c = (cs - vec2f(128.0 / 255.0)) * L.yuv0.z;
    let rgb = vec3f(
        y + L.yuv1.x * c.y,
        y - L.yuv1.y * c.x - L.yuv1.z * c.y,
        y + L.yuv1.w * c.x,
    );
    return vec4f(adjust(clamp(rgb, vec3f(0.0), vec3f(1.0))), layer_alpha(1.0, v.muv));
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
