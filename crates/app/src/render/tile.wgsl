// WGSL shader for offline raster basemap tiles.

struct TileUniforms {
    // (offset_x, offset_y, scale_x, scale_y) in NDC space
    rect_ndc: vec4<f32>,
    // x > 0.5: invert lightness (light-only basemaps under the dark theme)
    params: vec4<f32>,
};

@group(0) @binding(0)
var<uniform> u_tile: TileUniforms;

@group(1) @binding(0)
var t_tile: texture_2d<f32>;
@group(1) @binding(1)
var s_tile: sampler;

struct VsOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> VsOut {
    // Two-triangle quad covering [0, 1] x [0, 1].
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0),
    );
    let uv = corners[vid];
    let ndc = vec2<f32>(
        u_tile.rect_ndc.x + uv.x * u_tile.rect_ndc.z,
        u_tile.rect_ndc.y - uv.y * u_tile.rect_ndc.w,
    );
    var out: VsOut;
    out.clip_pos = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = uv;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let c = textureSample(t_tile, s_tile, in.uv);
    if u_tile.params.x > 0.5 {
        // Flip lightness but keep hue (parks stay green), then compress into the dark canvas range.
        let flipped = vec3<f32>(max(c.r, max(c.g, c.b)) + min(c.r, min(c.g, c.b))) - c.rgb;
        let dark = clamp(vec3<f32>(1.0) - flipped, vec3<f32>(0.0), vec3<f32>(1.0));
        return vec4<f32>(dark * 0.72 + vec3<f32>(0.09, 0.095, 0.105), c.a);
    }
    return c;
}
