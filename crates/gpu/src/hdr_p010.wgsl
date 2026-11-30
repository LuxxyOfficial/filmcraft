// HDR export conversion: the linear float accumulator (working units, 1.0 = 203 cd/m^2, premultiplied,
// BT.2020 primaries) -> PQ / HLG encoded R'G'B' -> limited-range 10-bit Y'CbCr 4:2:0, MSB-aligned
// (P010). Mirrors `OutputTransform::encode` followed by `filmcraft_export::rgbf_to_yuv420_10`, with
// the same rounding (floor(x + 0.5)), NaN -> 0, clamps and 4..1019 code limits.
//
// Two fragment passes (fragment rather than compute so any adapter runs them): `fs_luma` writes the
// Y plane (R16Uint, w x h), `fs_chroma` the interleaved CbCr plane (Rg16Uint, ceil(w/2) x ceil(h/2)).

struct P {
    // kr, kb, kg, unused
    k: vec4<f32>,
    // width, height, mode (0 PQ, 1 HLG), unused
    d: vec4<u32>,
}

@group(0) @binding(0) var accum: texture_2d<f32>;
@group(0) @binding(1) var<uniform> p: P;

@vertex
fn vs_full(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
    let x = f32((vi << 1u) & 2u) * 2.0 - 1.0;
    let y = f32(vi & 2u) * 2.0 - 1.0;
    return vec4(x, y, 0.0, 1.0);
}

fn is_nan(v: f32) -> bool {
    return (bitcast<u32>(v) & 0x7fffffffu) > 0x7f800000u;
}

fn clean(v: f32) -> f32 {
    return select(v, 0.0, is_nan(v));
}

fn pq_inverse_eotf(y: f32) -> f32 {
    let m1 = 0.15930176;
    let m2 = 78.84375;
    let c1 = 0.8359375;
    let c2 = 18.851563;
    let c3 = 18.6875;
    let q = pow(max(y, 0.0), m1);
    return pow((c1 + c2 * q) / (1.0 + c3 * q), m2);
}

fn hlg_oetf(l: f32) -> f32 {
    let a = 0.17883277;
    let b = 0.28466892;
    let c = 0.5599107;
    if l <= 1.0 / 12.0 {
        return sqrt(3.0 * max(l, 0.0));
    }
    return a * log(12.0 * l - b) + c;
}

// Working linear -> encoded signal, clamped to 0..1 (OutputTransform::encode for a working space
// that already is the output space: no gamut matrix, no tone map).
fn encode(c_in: vec3<f32>) -> vec3<f32> {
    let c = vec3(clean(c_in.r), clean(c_in.g), clean(c_in.b));
    if p.d.z == 0u {
        let k = 203.0 / 10000.0;
        return clamp(vec3(pq_inverse_eotf(c.r * k), pq_inverse_eotf(c.g * k), pq_inverse_eotf(c.b * k)), vec3(0.0), vec3(1.0));
    }
    // HLG: inverse OOTF (display light normalised to the 1000 cd/m^2 peak -> scene light). The CPU
    // reference lets a NaN channel poison the luminance (which then floors at 1e-9) and encodes
    // that channel to 0; the same here so garbage in gives the same code out.
    let nan = vec3<bool>(is_nan(c_in.r), is_nan(c_in.g), is_nan(c_in.b));
    let fd = clamp(c * (203.0 / 1000.0), vec3(0.0), vec3(1.0));
    var yd = max(0.2627 * fd.r + 0.678 * fd.g + 0.0593 * fd.b, 1e-9);
    if any(nan) {
        yd = 1e-9;
    }
    let g = pow(yd, (1.0 - 1.2) / 1.2);
    let s = clamp(fd * g, vec3(0.0), vec3(1.0));
    let e = clamp(vec3(hlg_oetf(s.r), hlg_oetf(s.g), hlg_oetf(s.b)), vec3(0.0), vec3(1.0));
    return select(e, vec3(0.0), nan);
}

fn code(x: f32) -> u32 {
    return u32(clamp(floor(x + 0.5), 4.0, 1019.0));
}

fn load_encoded(x: i32, y: i32) -> vec3<f32> {
    return encode(textureLoad(accum, vec2<i32>(x, y), 0).rgb);
}

@fragment
fn fs_luma(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<u32> {
    let e = load_encoded(i32(pos.x), i32(pos.y));
    let yy = p.k.x * e.r + p.k.z * e.g + p.k.y * e.b;
    return vec4(code(64.0 + 876.0 * yy) << 6u, 0u, 0u, 0u);
}

@fragment
fn fs_chroma(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<u32> {
    let cx = i32(pos.x);
    let cy = i32(pos.y);
    let sb = 2.0 * (1.0 - p.k.y);
    let sr = 2.0 * (1.0 - p.k.x);
    var us = 0.0;
    var vs = 0.0;
    var n = 0.0;
    // the 2x2 block in the CPU's order (row by row, left to right); one pixel or pair at an odd edge
    for (var dy = 0; dy < 2; dy++) {
        let y = cy * 2 + dy;
        if y >= i32(p.d.y) {
            continue;
        }
        for (var dx = 0; dx < 2; dx++) {
            let x = cx * 2 + dx;
            if x >= i32(p.d.x) {
                continue;
            }
            let e = load_encoded(x, y);
            let yy = p.k.x * e.r + p.k.z * e.g + p.k.y * e.b;
            us += (e.b - yy) / sb;
            vs += (e.r - yy) / sr;
            n += 1.0;
        }
    }
    n = max(n, 1.0);
    return vec4(code(512.0 + 896.0 * us / n) << 6u, code(512.0 + 896.0 * vs / n) << 6u, 0u, 0u);
}
