// Edge anti-aliasing on the finished picture (the pass the engine calls FXAA).
//
// Written here on 11 December 2026 from the published method, not from anyone's source: Timothy Lottes, "FXAA"
// (NVIDIA white paper, 2009), which describes it in steps. Find the pixels whose neighbourhood has real contrast; tell
// whether the edge through such a pixel runs along the rows or the columns; walk along the edge both ways to find
// where it ends; from how far along the edge the pixel sits, move its sample a part of a pixel towards the neighbour
// across the edge, so a stair-step becomes a ramp. A lone bright or dark pixel is softened by its surroundings too.
//
// Single fullscreen pass over the tone-mapped LDR image. It runs BEFORE the gizmo / outline / UI passes so editor
// overlays and text stay pixel-sharp.
//
// Every tap uses `textureSampleLevel`, not `textureSample`, on purpose: the contrast early-out below is a
// data-dependent branch, which makes the control flow after it non-uniform. Implicit-derivative sampling is illegal
// there in WGSL; explicit-LOD sampling is not. The source has no mips anyway.

struct FxaaParams {
    /// Reciprocal of the render target size, in UV units per pixel.
    inv_size: vec2<f32>,
    /// Relative contrast needed to treat a pixel as an edge.
    edge_threshold: f32,
    /// Absolute darkness floor: below this, skip (avoids chewing on noise).
    edge_threshold_min: f32,
}

@group(0) @binding(0) var src_tex:  texture_2d<f32>;
@group(0) @binding(1) var src_samp: sampler;
@group(0) @binding(2) var<uniform> fx: FxaaParams;

struct VOut {
    @builtin(position) clip: vec4<f32>,
    @location(0)       uv:   vec2<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> VOut {
    var xs = array<f32, 3>(-1.0,  3.0, -1.0);
    var ys = array<f32, 3>(-1.0, -1.0,  3.0);
    let p  = vec2(xs[vid], ys[vid]);
    let uv = vec2((p.x + 1.0) * 0.5, (1.0 - p.y) * 0.5);
    return VOut(vec4(p, 0.0, 1.0), uv);
}

/// Perceptual luminance (Rec. 601 weights).
fn luma(c: vec3<f32>) -> f32 {
    return dot(c, vec3(0.299, 0.587, 0.114));
}

fn tap(uv: vec2<f32>) -> vec3<f32> {
    return textureSampleLevel(src_tex, src_samp, uv, 0.0).rgb;
}

/// How far the walk along an edge looks for its end, in pixels each way.
/// ponytail: one-pixel steps, so a step longer than 16 pixels keeps a little of its stair; lengthen the steps past the
/// first few if a near-level edge ever shows it.
const WALK: i32 = 8;

/// Walk from `start` by `step` a pixel at a time until the luma there leaves the edge's own (`edge_luma`) by `limit`.
/// Returns how many pixels that took and the difference found there (zero when no end was found within `WALK`).
fn edge_end(start: vec2<f32>, step: vec2<f32>, edge_luma: f32, limit: f32) -> vec2<f32> {
    for (var i = 1; i <= WALK; i++) {
        let difference = luma(tap(start + step * f32(i))) - edge_luma;
        if abs(difference) >= limit {
            return vec2(f32(i), difference);
        }
    }
    return vec2(f32(WALK), 0.0);
}

@fragment
fn fs_main(in: VOut) -> @location(0) vec4<f32> {
    let px = fx.inv_size;
    let here = tap(in.uv);
    let m = luma(here);
    let n = luma(tap(in.uv + vec2(0.0, -px.y)));
    let s = luma(tap(in.uv + vec2(0.0, px.y)));
    let w = luma(tap(in.uv + vec2(-px.x, 0.0)));
    let e = luma(tap(in.uv + vec2(px.x, 0.0)));

    // Leave alone what has no edge in it: most of the picture.
    let brightest = max(m, max(max(n, s), max(w, e)));
    let darkest = min(m, min(min(n, s), min(w, e)));
    let contrast = brightest - darkest;
    if contrast < max(fx.edge_threshold_min, brightest * fx.edge_threshold) {
        return vec4(here, 1.0);
    }

    let nw = luma(tap(in.uv + vec2(-px.x, -px.y)));
    let ne = luma(tap(in.uv + vec2(px.x, -px.y)));
    let sw = luma(tap(in.uv + vec2(-px.x, px.y)));
    let se = luma(tap(in.uv + vec2(px.x, px.y)));

    // Which way the edge runs. Luma that bends from one row to the next (a second difference down the columns) means
    // an edge lying along the rows, and the other way about; the middle row and column count double.
    let down_columns = abs(nw - 2.0 * w + sw) + 2.0 * abs(n - 2.0 * m + s) + abs(ne - 2.0 * e + se);
    let along_rows = abs(nw - 2.0 * n + ne) + 2.0 * abs(w - 2.0 * m + e) + abs(sw - 2.0 * s + se);
    let level = down_columns >= along_rows;

    // The two neighbours across the edge, and which of them the edge lies towards: the one that differs more.
    let before = select(w, n, level);
    let after = select(e, s, level);
    let towards_after = abs(after - m) > abs(before - m);
    let other = select(before, after, towards_after);
    let across = select(vec2(px.x, 0.0), vec2(0.0, px.y), level) * select(-1.0, 1.0, towards_after);
    let along = select(vec2(0.0, px.y), vec2(px.x, 0.0), level);

    // Walk the line between this pixel and that neighbour, where one bilinear tap reads the mean of the pair. On the
    // edge that mean stays at the edge's own luma; where the edge ends it swings to one side's.
    let edge_luma = 0.5 * (m + other);
    let limit = 0.25 * abs(other - m);
    let start = in.uv + across * 0.5;
    let back = edge_end(start, -along, edge_luma, limit);
    let ahead = edge_end(start, along, edge_luma, limit);

    // A stair-step is a ramp seen in whole pixels: half a pixel of the neighbour belongs at the step's end, none in the
    // middle of the run. The pixel takes its share only if the edge, at its nearer end, swings to the other side from
    // this pixel (it is then on the inside of the corner).
    let nearer = select(ahead, back, back.x < ahead.x);
    var shift = 0.0;
    if nearer.y != 0.0 && (nearer.y < 0.0) != (m < edge_luma) {
        shift = 0.5 - nearer.x / (back.x + ahead.x);
    }

    // A pixel that stands out from all eight neighbours at once (a speck, a one-pixel line) is eased towards them.
    let around = (2.0 * (n + s + w + e) + nw + ne + sw + se) / 12.0;
    let lone = smoothstep(0.0, 1.0, abs(around - m) / contrast);
    shift = max(shift, lone * lone * 0.75);

    return vec4(tap(in.uv + across * shift), 1.0);
}
