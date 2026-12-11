// Phase 24A-3: auto-exposure by luminance histogram.
//
// Two compute passes over the HDR target:
//
//   1. `build_histogram` bins every pixel by log2 luminance into 256 buckets.
//   2. `resolve_exposure` reduces those buckets to an average and adapts the
//      stored exposure toward it over time.
//
// A histogram rather than a simple average because a scene's luminance range is
// enormous once lights are in physical units — a sun disc at 10⁵ cd/m² sitting
// in a few pixels would drag a plain mean far off what the frame actually looks
// like. Binning in log space averages log luminance, the scene key of Reinhard,
// Stark, Shirley and Ferwerda, "Photographic Tone Reproduction for Digital
// Images" (SIGGRAPH 2002); the near-black bucket is left out and each pixel is
// weighted (`metering_weight`) so the meter reads the subject, not the extremes.
//
// The metered EV100 places that average at middle grey, and the stored exposure
// is 1 / (1.2 * 2^EV100): saturation-based sensitivity as in Lagarde and de
// Rousiers, "Moving Frostbite to Physically Based Rendering" (SIGGRAPH 2014
// course notes). The exposure follows the metered value exponentially in time,
// 1 - exp(-dt * rate), faster towards light than towards dark, as the eye
// adapts (Pattanaik, Tumblin, Yee and Greenberg, "Time-Dependent Visual
// Adaptation for Fast Realistic Image Display", SIGGRAPH 2000).

struct ExposureParams {
    /// Reciprocal of the log-luminance range, for mapping luminance → bin.
    inv_log_range:   f32,
    /// Lowest log2 luminance the histogram covers.
    min_log_lum:     f32,
    /// Seconds since the last frame, for adaptation.
    delta_time:      f32,
    /// Adaptation rate when the scene gets brighter (eye closes down: fast).
    speed_down:      f32,
    /// Adaptation rate when the scene gets darker (eye opens up: slow).
    speed_up:        f32,
    /// Stops added to the metered result.
    exposure_compensation: f32,
    /// Clamp on the metered EV100, low end.
    min_ev100:       f32,
    /// Clamp on the metered EV100, high end.
    max_ev100:       f32,
    /// Luminance where highlight suppression begins, cd/m².
    highlight_start_nits: f32,
    /// Luminance where a sample's weight bottoms out.
    highlight_end_nits:   f32,
    _pad0: f32,
    _pad1: f32,
}

@group(0) @binding(0) var          hdr_tex:   texture_2d<f32>;
@group(0) @binding(1) var<storage, read_write> histogram: array<atomic<u32>, 256>;
@group(0) @binding(2) var<storage, read_write> exposure:  array<f32, 2>;
@group(0) @binding(3) var<uniform>             params:    ExposureParams;

/// Rec. 709 luminance.
fn luminance(c: vec3<f32>) -> f32 {
    return dot(c, vec3<f32>(0.2126, 0.7152, 0.0722));
}

/// Map a luminance to a histogram bin.
///
/// Bin 0 is reserved for "effectively black" so that large empty regions of sky
/// or shadow do not drag the average down; everything else spreads across the
/// remaining 255 bins in log space.
fn luminance_to_bin(lum: f32) -> u32 {
    if lum < 1e-5 {
        return 0u;
    }
    let log_lum = clamp((log2(lum) - params.min_log_lum) * params.inv_log_range, 0.0, 1.0);
    return u32(log_lum * 254.0 + 1.0);
}

/// How much one pixel counts towards the meter, in [0.0375, 1].
///
/// A flat whole-frame average is what made a shiny object in a mostly dark
/// scene blow out: the dark majority pulled exposure up until the one bright
/// thing clipped. So the meter weights pixels, as a camera's centre-weighted
/// average meter does (the photographic practice, not any engine's code; the
/// shape and the numbers are this engine's own, tuned on the game's scenes):
///
/// - Position. With p the pixel's place mapped to [-1, 1] on both axes and
///   r2 = |p|^2, the weight is a Gaussian bump exp(-1.5 r2) over a floor:
///   0.15 + 0.85 bump, as `mix`. 1 at the centre, about 0.2 in the corners.
/// - Brightness. Above `knee_lo` cd/m² a pixel's say fades (smoothstep) until
///   at `knee_hi` it keeps a quarter, so a glint or a sun disc cannot drag the
///   meter off the subject.
///
/// The product of the two. Kept bit-equal to the weighting it replaced
/// (tests/auto_exposure_weight_matches.rs), so the picture does not change.
fn metering_weight(pixel: vec2<u32>, size: vec2<u32>, lum: f32, knee_lo: f32, knee_hi: f32) -> f32 {
    let p = vec2<f32>(pixel) / vec2<f32>(size) * 2.0 - 1.0;
    let r2 = dot(p, p);
    let by_place = mix(0.15, 1.0, exp(-r2 * 1.5));
    let unclipped = 1.0 - smoothstep(knee_lo, knee_hi, lum);
    let by_brightness = mix(0.25, 1.0, unclipped);
    return by_place * by_brightness;
}

var<workgroup> local_bins: array<atomic<u32>, 256>;

@compute @workgroup_size(16, 16, 1)
fn build_histogram(
    @builtin(global_invocation_id)   gid: vec3<u32>,
    @builtin(local_invocation_index) lid: u32,
) {
    // Zero this workgroup's private copy first. Accumulating locally and
    // merging once per workgroup keeps 65 536 pixels from contending on 256
    // global atomics.
    atomicStore(&local_bins[lid], 0u);
    workgroupBarrier();

    let dims = textureDimensions(hdr_tex);
    if gid.x < dims.x && gid.y < dims.y {
        let color = textureLoad(hdr_tex, vec2<i32>(gid.xy), 0).rgb;
        let lum = luminance(color);

        let weight = metering_weight(gid.xy, dims, lum,
            params.highlight_start_nits, params.highlight_end_nits);

        // The histogram counts in integers, so the weight is quantised. 64
        // steps is ample, and keeps the per-bin total inside u32 even if every
        // pixel of a 4K frame lands in the same bin.
        atomicAdd(&local_bins[luminance_to_bin(lum)], u32(weight * 64.0));
    }

    workgroupBarrier();
    let count = atomicLoad(&local_bins[lid]);
    if count > 0u {
        atomicAdd(&histogram[lid], count);
    }
}

// f32, not u32. Weighting multiplied the per-bin totals by up to 64, and
// `count * lid` then overflowed a u32 outright — which drove the metered
// exposure to nonsense and washed the whole frame to white.
var<workgroup> bin_totals: array<f32, 256>;
var<workgroup> bin_weights: array<f32, 256>;

@compute @workgroup_size(256, 1, 1)
fn resolve_exposure(@builtin(local_invocation_index) lid: u32) {
    let count = atomicLoad(&histogram[lid]);

    // Two reductions in lockstep: the bin index weighted by its own total,
    // which gives a weighted mean of *log* luminance, and the plain total,
    // which is the denominator that mean needs.
    bin_totals[lid]  = f32(count) * f32(lid);
    bin_weights[lid] = f32(count);
    workgroupBarrier();

    for (var cutoff = 128u; cutoff > 0u; cutoff >>= 1u) {
        if lid < cutoff {
            bin_totals[lid]  += bin_totals[lid + cutoff];
            bin_weights[lid] += bin_weights[lid + cutoff];
        }
        workgroupBarrier();
    }

    // Clearing has to wait until every thread has finished reading. Doing it
    // inside the early-return above raced the reduction: threads wiped their
    // bins while thread 0 was still summing them.
    atomicStore(&histogram[lid], 0u);
    if lid != 0u {
        return;
    }

    // Bins hold summed *weights* now, not pixel counts. Bin 0 is the near-black
    // bucket and is excluded, so subtract it back out of the denominator; it
    // contributes nothing to the numerator either way, being index zero.
    let weighted_sum = bin_totals[0];
    let total_weight = max(bin_weights[0] - f32(count), 1.0);

    // Undo the bin mapping to recover average log2 luminance.
    let mean_bin = weighted_sum / total_weight;
    let avg_log_lum = (mean_bin - 1.0) / 254.0 / params.inv_log_range + params.min_log_lum;
    let avg_luminance = exp2(avg_log_lum);

    // Saturation-based metering (Lagarde & de Rousiers): the EV that places
    // this average luminance at middle grey.
    var target_ev = log2(max(avg_luminance, 1e-5) * 100.0 / 12.5);
    target_ev = clamp(target_ev - params.exposure_compensation,
                      params.min_ev100, params.max_ev100);

    // Exponential adaptation, framed so the rate is per second rather than per
    // frame — otherwise the eye adjusts at a speed that depends on frame rate.
    let previous = exposure[1];
    var adapted = target_ev;
    if previous > -100.0 {
        let speed = select(params.speed_up, params.speed_down, target_ev > previous);
        adapted = previous + (target_ev - previous) * (1.0 - exp(-params.delta_time * speed));
    }

    exposure[1] = adapted;
    // The multiplier the post-process pass actually reads: 1 / (1.2 · 2^EV).
    exposure[0] = 1.0 / (1.2 * exp2(adapted));
}
