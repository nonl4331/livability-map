// WGSL shader for real-geography Suburb and Individual Building polygon fills.
// Receives pre-scored CellScoreVisual values computed on CPU via rayon.
// Crisp 1px outer borders and vector contours are drawn cleanly in screen space on top.

struct OverlayUniforms {
    // Camera center relative to region origin in normalized Web Mercator units.
    cam_rel_origin: vec2<f32>,
    // World pixels divided by viewport half-size: (2 * world_px / vp_w, 2 * world_px / vp_h).
    world_to_ndc_scale: vec2<f32>,
    // (opacity, pass_bar_norm, palette_id, selected_elem_idx_as_f32)
    params: vec4<f32>,
    // (freshness_mode, worst_severity_norm, diff_mode, building_scale)
    mode_params: vec4<f32>,
};

struct CellScoreVisual {
    score: f32,
    failed_mask: u32,
};

@group(0) @binding(0)
var<uniform> u_cam: OverlayUniforms;

@group(0) @binding(1)
var<storage, read> cell_scores: array<CellScoreVisual>;

struct VsIn {
    @location(0) rel_world_pos: vec2<f32>,
    @location(1) elem_idx: u32,
};

struct VsOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) score: f32,
    @location(1) @interpolate(flat) failed_mask: u32,
    @location(2) @interpolate(flat) is_selected: u32,
    @location(3) @interpolate(flat) fade: f32,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    let delta = in.rel_world_pos - u_cam.cam_rel_origin;
    let ndc_x = delta.x * u_cam.world_to_ndc_scale.x;
    let ndc_y = -delta.y * u_cam.world_to_ndc_scale.y;

    // The top bit marks suburbs (render/mod.rs: SUBURB_BIT).
    let is_suburb = (in.elem_idx & 0x80000000u) != 0u;
    let idx = in.elem_idx & 0x7fffffffu;
    let building_scale = u_cam.mode_params.w > 0.5;
    let cell = cell_scores[idx];
    let selected_idx = i32(u_cam.params.w);
    let is_sel = select(0u, 1u, i32(idx) == selected_idx && is_suburb != building_scale);

    var out: VsOut;
    out.clip_pos = vec4<f32>(ndc_x, ndc_y, 0.0, 1.0);
    out.score = cell.score;
    out.failed_mask = cell.failed_mask;
    out.is_selected = is_sel;
    // A whole suburb filled at building zoom covers the screen, so keep the streets readable.
    out.fade = select(1.0, 0.45, is_suburb && building_scale);
    return out;
}

// V1 Default: High-contrast Semantic 5-Band Traffic-Light Ramp on daylight Swiss map
// <50 Red #DC2626 | 50-64 Orange #EA580C | 64-74 Amber #EAB308 | 74-84 Green #16A34A | 85+ Emerald #047857
fn semantic_5band(score_0_1: f32) -> vec3<f32> {
    let s = clamp(score_0_1 * 100.0, 0.0, 100.0);
    let red     = vec3<f32>(0.863, 0.149, 0.149);
    let orange  = vec3<f32>(0.918, 0.345, 0.047);
    let amber   = vec3<f32>(0.918, 0.702, 0.031);
    let green   = vec3<f32>(0.086, 0.639, 0.290);
    let emerald = vec3<f32>(0.016, 0.471, 0.341);

    if s < 50.0 {
        return red;
    } else if s < 64.0 {
        return orange;
    } else if s < 74.0 {
        return amber;
    } else if s < 84.0 {
        return green;
    } else {
        return emerald;
    }
}

// Diverging vs Pass Bar: Terracotta below pass bar, neutral paper at pass bar, deep teal/emerald above.
fn diverging_pass_fail(score: f32, pass_bar: f32) -> vec3<f32> {
    let low_c  = vec3<f32>(0.78, 0.22, 0.18);
    let mid_c  = vec3<f32>(0.92, 0.90, 0.84);
    let high_c = vec3<f32>(0.05, 0.50, 0.38);
    // Saturates 15 points either side of the bar (overlays.rs: DIVERGING_HALF_SPAN).
    let t = clamp((score - pass_bar) / 0.15, -1.0, 1.0);
    if t < 0.0 {
        return mix(mid_c, low_c, -t);
    }
    return mix(mid_c, high_c, t);
}

// Stretch the sequential ramps over 30-90, where real scores live (overlays.rs: SEQUENTIAL_RANGE).
fn sequential_t(score: f32) -> f32 {
    return clamp((score - 0.30) / 0.60, 0.0, 1.0);
}

// Single-hue Swiss Cobalt Ink sequential ramp.
fn single_hue_cobalt(score: f32) -> vec3<f32> {
    let t = sequential_t(score);
    let c0 = vec3<f32>(0.93, 0.95, 0.97);
    let c1 = vec3<f32>(0.48, 0.67, 0.88);
    let c2 = vec3<f32>(0.11, 0.31, 0.72);
    if t < 0.5 {
        return mix(c0, c1, t * 2.0);
    }
    return mix(c1, c2, (t - 0.5) * 2.0);
}

// Perceptually uniform Viridis ramp (colorblind-safe).
fn viridis(score: f32) -> vec3<f32> {
    let t = sequential_t(score);
    let c0 = vec3<f32>(0.267, 0.005, 0.329);
    let c1 = vec3<f32>(0.229, 0.322, 0.545);
    let c2 = vec3<f32>(0.128, 0.566, 0.551);
    let c3 = vec3<f32>(0.369, 0.789, 0.383);
    let c4 = vec3<f32>(0.993, 0.906, 0.144);
    if t < 0.25 {
        return mix(c0, c1, t * 4.0);
    } else if t < 0.50 {
        return mix(c1, c2, (t - 0.25) * 4.0);
    } else if t < 0.75 {
        return mix(c2, c3, (t - 0.50) * 4.0);
    } else {
        return mix(c3, c4, (t - 0.75) * 4.0);
    }
}

// Profile Diff (A - B): 0.0 = strongly favors B (crimson), 0.5 = tie (neutral), 1.0 = favors A (cobalt).
fn profile_diff_ramp(encoded: f32) -> vec3<f32> {
    // Saturates at a 20-point difference (overlays.rs: DIFF_HALF_SPAN).
    let t = clamp(0.5 + (encoded - 0.5) / 0.40, 0.0, 1.0);
    let fav_b = vec3<f32>(0.80, 0.18, 0.18);
    let tie   = vec3<f32>(0.90, 0.90, 0.87);
    let fav_a = vec3<f32>(0.12, 0.35, 0.82);
    if t < 0.5 {
        return mix(fav_b, tie, t * 2.0);
    }
    return mix(tie, fav_a, (t - 0.5) * 2.0);
}

// Diagnostic freshness ramp: green (0) -> amber (0.5) -> crimson (1.0).
fn freshness_ramp(sev: f32) -> vec3<f32> {
    let t = clamp(sev, 0.0, 1.0);
    let fresh = vec3<f32>(0.09, 0.64, 0.29);
    let aging = vec3<f32>(0.92, 0.70, 0.03);
    let stale = vec3<f32>(0.86, 0.15, 0.15);
    if t < 0.5 {
        return mix(fresh, aging, t * 2.0);
    }
    return mix(aging, stale, (t - 0.5) * 2.0);
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    var base_color: vec3<f32>;
    if u_cam.mode_params.x > 0.5 {
        base_color = freshness_ramp(u_cam.mode_params.y);
    } else if u_cam.mode_params.z > 0.5 {
        base_color = profile_diff_ramp(in.score);
    } else {
        let pal = u_cam.params.z;
        if pal < 0.5 {
            base_color = semantic_5band(in.score);
        } else if pal < 1.5 {
            base_color = diverging_pass_fail(in.score, u_cam.params.y);
        } else if pal < 2.5 {
            base_color = single_hue_cobalt(in.score);
        } else {
            base_color = viridis(in.score);
        }
    }

    var alpha = u_cam.params.x * in.fade;

    // NO_DATA (scoring.rs): the figure being shown does not exist here.
    if (in.failed_mask & 0x80000000u) != 0u {
        return vec4<f32>(0.62, 0.62, 0.60, alpha * 0.45);
    }

    // Crisp diagonal charcoal hatching over polygons failing hard dealbreakers / LSIO flood.
    if in.failed_mask != 0u {
        let luma = dot(base_color, vec3<f32>(0.299, 0.587, 0.114));
        // Muted, but still telling a near miss from a bad place.
        let grey = mix(vec3<f32>(luma * 0.60), vec3<f32>(0.42, 0.42, 0.40), 0.45);
        base_color = mix(grey, base_color, 0.55);
        let stripe = fract((in.clip_pos.x + in.clip_pos.y) * 0.11);
        if stripe < 0.20 {
            base_color = vec3<f32>(0.14, 0.14, 0.13);
            alpha = min(alpha + 0.18 * in.fade, 0.85);
        } else {
            alpha = alpha * 0.70;
        }
    }

    if in.is_selected != 0u {
        alpha = min(alpha + 0.16, 0.90);
    }

    return vec4<f32>(base_color, alpha);
}
