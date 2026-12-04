// Layer pass: one textured quad per layer onto the RGBA canvas.

struct Layer {
    rect: vec4f,    // x, y, w, h in canvas pixels
    crop: vec4f,    // u0, v0, u1, v1
    canvas: vec2f,  // canvas width, height
    alpha: f32,
    mask: f32,      // > 0.5: multiply by the mask texture's alpha
};

@group(0) @binding(0) var<uniform> L: Layer;
@group(0) @binding(1) var samp: sampler;
@group(0) @binding(2) var tex_a: texture_2d<f32>; // Y plane, or the RGBA layer
@group(0) @binding(3) var tex_b: texture_2d<f32>; // UV plane (unused for RGBA)
@group(0) @binding(4) var mask_t: texture_2d<f32>;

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
    var o: VOut;
    o.pos = vec4f(px.x / L.canvas.x * 2.0 - 1.0, 1.0 - px.y / L.canvas.y * 2.0, 0.0, 1.0);
    o.uv = mix(L.crop.xy, L.crop.zw, p);
    o.muv = p;
    return o;
}

fn layer_alpha(muv: vec2f) -> f32 {
    var a = L.alpha;
    if (L.mask > 0.5) {
        a = a * textureSample(mask_t, samp, muv).a;
    }
    return a;
}

// BT.709 limited range.
@fragment
fn fs_nv12(v: VOut) -> @location(0) vec4f {
    let y = textureSample(tex_a, samp, v.uv).r;
    let c = textureSample(tex_b, samp, v.uv).rg;
    let yy = (y - 16.0 / 255.0) * 1.164383;
    let cb = c.r - 128.0 / 255.0;
    let cr = c.g - 128.0 / 255.0;
    let rgb = vec3f(
        yy + 1.792741 * cr,
        yy - 0.213249 * cb - 0.532909 * cr,
        yy + 2.112402 * cb,
    );
    return vec4f(clamp(rgb, vec3f(0.0), vec3f(1.0)), layer_alpha(v.muv));
}

@fragment
fn fs_rgba(v: VOut) -> @location(0) vec4f {
    let c = textureSample(tex_a, samp, v.uv);
    return vec4f(c.rgb, c.a * layer_alpha(v.muv));
}

// Output pass: canvas → NV12 planes (BT.709 limited), at any output size.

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
