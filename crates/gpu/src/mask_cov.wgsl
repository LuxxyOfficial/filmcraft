// A masked effect's coverage, rasterized into the single-channel texture the mix pass reads
// (filmcraft_render::mask math; see mask_common.wgsl). Masks are flattened polygons in working-image pixels.

struct Params {
    width: u32,
    height: u32,
    count: u32,
    _pad: u32,
};

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read> masks: array<MaskInfo>;
@group(0) @binding(2) var<storage, read> pts: array<vec2<f32>>;
@group(0) @binding(3) var out_cov: texture_storage_2d<r32float, write>;

@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= params.width || id.y >= params.height) {
        return;
    }
    let p = vec2<f32>(f32(id.x) + 0.5, f32(id.y) + 0.5);
    var acc = mode_start(masks[0].mode);
    for (var i = 0u; i < params.count; i = i + 1u) {
        let m = masks[i];
        acc = clamp(combine(m.mode, acc, mask_value(m, p)), 0.0, 1.0);
    }
    textureStore(out_cov, vec2<i32>(id.xy), vec4<f32>(acc, 0.0, 0.0, 0.0));
}
