// Somnium Engine - PBR BRDF Library
//
// Written for this engine from the published formulas. Sources, by term:
//   GGX distribution: T. S. Trowbridge and K. P. Reitz, "Average irregularity representation of a rough
//     surface for ray reflection", JOSA 65(5), 1975; B. Walter, S. Marschner, H. Li and K. Torrance,
//     "Microfacet Models for Refraction through Rough Surfaces", EGSR 2007.
//   Smith masking-shadowing, height-correlated: E. Heitz, "Understanding the Masking-Shadowing Function
//     in Microfacet-Based BRDFs", JCGT 3(2), 2014.
//   Fresnel: C. Schlick, "An Inexpensive BRDF Model for Physically-based Rendering", Computer Graphics
//     Forum 13(3), 1994.
//   Diffuse, and alpha = roughness squared: B. Burley, "Physically-Based Shading at Disney", SIGGRAPH 2012
//     course notes.
//   Sphere-light widening and the split-sum fit: B. Karis, "Real Shading in Unreal Engine 4", SIGGRAPH 2013
//     course notes, and "Physically Based Shading on Mobile", 2014.
//   The rest is cited at each function.

const PI: f32 = 3.14159265359;
const INV_PI: f32 = 0.31830988618;
const FLT_MIN: f32 = 1.175494351e-38;

struct Surface {
    albedo: vec3<f32>,
    roughness: f32,
    metallic: f32,
    normal: vec3<f32>,
    view_dir: vec3<f32>,
    f0: vec3<f32>,
    /// Baked ambient occlusion (glTF/ARM red channel). 1.0 = fully open sky.
    occlusion: f32,
    /// Average unoccluded direction, world space (Phase 24I). Falls back to the
    /// surface normal where nothing occludes.
    bent_normal: vec3<f32>,
};

struct AngularInfo {
    n_dot_l: f32,
    n_dot_v: f32,
    n_dot_h: f32,
    v_dot_h: f32,
    l_dot_h: f32,
    /// Phase TSUSHIMA-F: Hammon's diffuse needs it, and it is one dot product
    /// on two vectors already in registers.
    l_dot_v: f32,
};

fn get_angular_info(n: vec3<f32>, v: vec3<f32>, l: vec3<f32>) -> AngularInfo {
    let h = normalize(v + l);
    var info: AngularInfo;
    info.n_dot_l = saturate(dot(n, l));
    info.n_dot_v = saturate(dot(n, v));
    info.n_dot_h = saturate(dot(n, h));
    info.v_dot_h = saturate(dot(v, h));
    info.l_dot_h = saturate(dot(l, h));
    info.l_dot_v = dot(l, v);
    return info;
}

// ── Phase TSUSHIMA-F ─────────────────────────────────────────────────────────
//
// Four terms, and the reason they are here rather than in `shading.wgsl` is
// that three of them belong to the BRDF and the fourth needs the split-sum
// pair the BRDF's environment term already computes.
//
// The prompt that started TSUSHIMA asked whether the BRDF could be improved.
// It can, and this is that work — but it is the fifth-largest thing wrong with
// the terrain, not the first, which is why B, C and D came before it.

/// Whether the TSUSHIMA-F energy terms are live this frame.
///
/// A private flag rather than a read of `cluster_params`, because this module
/// is composed into five roots — shading, the two ReSTIR passes, the ray-hit
/// shader and the clipmap — and not all of them bind the cluster grid. A
/// module that reaches for a binding its host may not have is a module that
/// compiles in one root and fails in another, which is the mistake
/// `TERRAIN_PI` was added to avoid in TSUSHIMA-B.
///
/// Defaults to **off**, so a root that never sets it keeps exactly the
/// response it had. `shading.wgsl` turns them on per frame.
///
/// Three flags rather than one, because the three terms pull in different
/// directions and a single switch cannot say which did what. Measured
/// together they moved terrain radiance 39%; measured apart, two of them are
/// small and one is not, and that is a fact worth being able to recover.
var<private> brdf_multiscatter: bool = false;
var<private> brdf_rough_diffuse: bool = false;
var<private> brdf_micro_shadow: bool = false;

/// The split-sum scale/bias pair — Karis' mobile approximation, via Lazarov.
///
/// Split out from `env_brdf_approx` (which now calls it) because `ab` *itself*
/// is what every multiple-scattering term needs, and the old signature
/// computed it one line before throwing it away.
fn env_brdf_ab(roughness: f32, n_dot_v: f32) -> vec2<f32> {
    let c0 = vec4<f32>(-1.0, -0.0275, -0.572, 0.022);
    let c1 = vec4<f32>(1.0, 0.0425, 1.04, -0.04);
    let r = roughness * c0 + c1;
    let a004 = min(r.x * r.x, exp2(-9.28 * n_dot_v)) * r.x + r.y;
    return vec2<f32>(-1.04, 1.04) * a004 + r.zw;
}

/// Restore the energy single-scatter GGX loses between microfacets.
///
/// The form given in R. Guy and M. Agopian, "Physically Based Rendering in
/// Filament" (design document, 2018), after C. Kulla and A. Conty, "Revisiting
/// Physically Based Shading at Imageworks", SIGGRAPH 2017. At r = 0.2 it is a couple of percent; at the r ≈ 0.85 that
/// is all of this phase's subject it is large, and because the loss is
/// roughness-*dependent* it does not merely darken the ground — it flattens
/// the difference between a rough patch and a smooth one, which is a real part
/// of why terrain reads as clay.
fn energy_compensation(f0: vec3<f32>, ab: vec2<f32>) -> vec3<f32> {
    return vec3<f32>(1.0) + f0 * (1.0 / max(ab.x + ab.y, 1e-4) - 1.0);
}

/// Occlusion applied to *direct* light.
///
/// Ref: W. Brinck and A. Maximov, "The Technical Art of Uncharted 4",
/// talk, 2016: the cone of aperture 2·ao² clips n·l. Written here
/// from that formula; `opacity` fades it in.
///
/// `evaluate_ibl`'s comment is right that AO belongs to indirect light — the
/// sun has shadow maps and multiplying it by AO as well double-darkens. But
/// the consequence of leaving direct light entirely un-occluded is that a
/// crevice lit by the sun reads perfectly flat, because nothing below the
/// pixel's own footprint can shadow it. `aperture` is how wide a cone the
/// surface still sees the light through; subtracting one turns it into a
/// cutoff that vanishes on a surface facing the light and bites hardest at
/// grazing incidence, which is exactly where sub-pixel relief self-shadows.
fn micro_shadow(n_dot_l: f32, ao: f32, opacity: f32) -> f32 {
    let visible = saturate(n_dot_l + 2.0 * ao * ao - 1.0);
    return 1.0 - opacity * (1.0 - visible);
}

/// Hammon's GGX-consistent diffuse.
///
/// Ref: Earl Hammon, Jr., "PBR Diffuse Lighting for GGX+Smith Microsurfaces",
/// GDC 2017, slide 113. The 1.05 is not a fudge — slide 108 derives it as the
/// exact normalisation 21/(20·π) for a Fresnel-symmetric diffuse lobe, and
/// notes it is "just 5% larger than the pure Lambertian BRDF". 0.1159 is the
/// fitted multiple-scattering coefficient.
///
/// What it buys over Burley on this content is **retroreflection**: a rough
/// mineral surface bounces light back toward the source, which is why a dirt
/// track brightens when you stand with the sun behind you and why Burley's
/// ground never does.
///
/// The slide's last line extracts from the PDF as `albedo·single + albedo·multi`,
/// but superscripts do not survive text extraction and the second factor is
/// `albedo²`: a multiple-scattering lobe carries one extra albedo factor per
/// bounce, and EON's independent derivation of the same quantity (JCGT 14(1)
/// Eq. 18) has exactly the same ρ² for exactly that reason.
fn diffuse_hammon(
    albedo: vec3<f32>,
    roughness: f32,
    n_dot_l: f32,
    n_dot_v: f32,
    n_dot_h: f32,
    l_dot_v: f32,
) -> vec3<f32> {
    let alpha = roughness * roughness;
    let facing = 0.5 + 0.5 * l_dot_v;
    // n_dot_h is never below (n_dot_l + n_dot_v) / 2 for a real view/light
    // pair (h = (l + v)/|l + v| and |l + v| <= 2), so this floor changes nothing
    // there. It bites where the shading normal faces away from the camera but
    // toward the light — normal-mapped bark at a trunk's edge, a low-poly LOD —
    // where n_dot_v saturates to 0 and n_dot_h with it, and 0.5/1e-4 returned
    // ~5000x the light: white strips down tree trunks, splotches indoors.
    let nh = max(n_dot_h, max(0.5 * (n_dot_l + n_dot_v), 1e-4));
    let rough = facing * (0.9 - 0.4 * facing) * ((0.5 + nh) / nh);
    let smooth_t = 1.05
        * (1.0 - pow(1.0 - n_dot_l, 5.0))
        * (1.0 - pow(1.0 - n_dot_v, 5.0));
    let single = mix(smooth_t, rough, alpha) * INV_PI;
    let multi = 0.1159 * alpha;
    return albedo * (vec3<f32>(single) + albedo * multi);
}

/// (1 - c)^5, the weight Schlick's approximation puts on grazing light.
fn schlick_weight(c: f32) -> f32 {
    let m = saturate(1.0 - c);
    let m2 = m * m;
    return m2 * m2 * m;
}

/// Fresnel reflectance. Schlick 1994, eq. 24: F = F0 + (1 - F0)(1 - cos)^5,
/// with cos the angle between the light and the half vector.
fn F_Schlick(f0: vec3<f32>, v_dot_h: f32) -> vec3<f32> {
    return mix(f0, vec3<f32>(1.0), schlick_weight(v_dot_h));
}

/// Microfacet normal distribution, GGX. Walter et al. 2007, eq. 33:
/// D = a^2 / (pi cos^4 (a^2 + tan^2)^2). Multiplying cos^4 into the bracket
/// gives (1 + cos^2 (a^2 - 1))^2, which has no tangent to blow up at 90 degrees.
/// `roughness` is Burley's perceptual roughness; a = roughness^2.
fn D_GGX(n_dot_h: f32, roughness: f32) -> f32 {
    let alpha2 = pow2(roughness * roughness);
    let cos2 = n_dot_h * n_dot_h;
    let bracket = 1.0 + cos2 * (alpha2 - 1.0);
    return alpha2 / max(PI * bracket * bracket, FLT_MIN);
}

/// Smith masking-shadowing, height-correlated, folded with the 1/(4 n.l n.v)
/// of the microfacet BRDF. Heitz 2014, eq. 99: G2 = 1 / (1 + L(v) + L(l)),
/// with L(w) = (sqrt(1 + a^2 tan^2 w) - 1) / 2 for GGX (eq. 72). Writing
/// tan^2 = (1 - cos^2) / cos^2 and clearing the cosines turns
/// G2 / (4 n.l n.v) into 0.5 / (n.l s(v) + n.v s(l)), s(w) = sqrt(a^2 + (1 - a^2) cos^2 w),
/// which stays finite at grazing angles.
fn V_SmithGGX(n_dot_v: f32, n_dot_l: f32, roughness: f32) -> f32 {
    let alpha2 = pow2(roughness * roughness);
    let s_v = sqrt(alpha2 + (1.0 - alpha2) * n_dot_v * n_dot_v);
    let s_l = sqrt(alpha2 + (1.0 - alpha2) * n_dot_l * n_dot_l);
    return 0.5 / max(n_dot_l * s_v + n_dot_v * s_l, FLT_MIN);
}

fn pow2(x: f32) -> f32 {
    return x * x;
}

/// Diffuse. Burley 2012, the Disney diffuse model: (albedo / pi) (1 + (F_D90 - 1)(1 - cos l)^5)
/// (1 + (F_D90 - 1)(1 - cos v)^5), with F_D90 = 0.5 + 2 roughness cos^2 d and d
/// the angle between the light and the half vector (v.h equals l.h).
fn Diffuse_Burley(albedo: vec3<f32>, roughness: f32, n_dot_v: f32, n_dot_l: f32, v_dot_h: f32) -> vec3<f32> {
    let fd90_minus_one = 2.0 * roughness * v_dot_h * v_dot_h - 0.5;
    let toward_light = 1.0 + fd90_minus_one * schlick_weight(n_dot_l);
    let toward_view = 1.0 + fd90_minus_one * schlick_weight(n_dot_v);
    return albedo * INV_PI * (toward_light * toward_view);
}

/// Bound one light's specular lobe to a physically defensible fraction of the
/// light it is reflecting (Phase TSUSHIMA-H).
///
/// A GGX lobe is a point sample of something that should be integrated over the
/// pixel. Where the lobe is narrower than the pixel — a smooth surface, a
/// grazing sun, a thin blade of grass — neighbouring pixels straddle the peak
/// and one of them returns a value the others do not. That is a firefly, and it
/// is what the shipped maps show: terrain mean 3058, p99.9 8416, and 38 pixels
/// pinned at the shading pass's own 60,000 output clamp.
///
/// Geometric specular antialiasing is the principled fix and it is in place,
/// but it can only widen the lobe by the *normal* variance it can see. It
/// cannot see a lobe that is narrow because the surface is genuinely smooth,
/// and it cannot see sub-pixel geometry at all — which is why grass blades
/// sparkle even where the terrain does not.
///
/// So this is the backstop, and the bound is an energy statement rather than a
/// tuned number: a dielectric cannot return a quarter of the light falling on
/// it as *specular*. Its normal-incidence reflectance is around 4%, rising
/// toward 1 only at grazing where the lobe is also at its widest and least
/// prone to this. A quarter is therefore several times more headroom than any
/// real highlight needs, so ordinary specular passes untouched and only values
/// that could not have been produced by the surface are pulled back.
///
/// Scaled by luminance rather than clamped per channel: clamping channels
/// independently shifts a white highlight toward whichever one did not clip,
/// which is how a firefly becomes a *coloured* firefly.
fn clamp_specular_lobe(specular: vec3<f32>, roughness: f32) -> vec3<f32> {
    // The ceiling **tracks roughness**, which a flat one did not.
    //
    // A dielectric's integrated specular reflectance is 3-5% at the
    // roughnesses ground and leaves actually have. It climbs toward 1 only at
    // grazing incidence — and grazing is where foliage lives: a leaf card seen
    // edge-on has `v_dot_h` near zero, Fresnel goes to 1, and the lobe returns
    // twenty-odd times what the same leaf returns face-on. Sub-pixel leaf
    // geometry then means one pixel catches that and its neighbour does not.
    //
    // A flat quarter-of-incident ceiling was enough for terrain (isolated
    // peaks 25 -> 4) and nowhere near enough for foliage, where a quarter of
    // 100,000 lux is still 25,000 against a scene mean near 3,000. So: about
    // twice the integrated reflectance on a rough surface — a lobe peak may
    // exceed its own integral, but not by much on something this rough —
    // opening to half of incident light as
    // roughness approaches zero where a real mirror legitimately does return
    // most of what hits it.
    let lum = dot(specular, vec3<f32>(0.2126, 0.7152, 0.0722));
    let ceiling = mix(0.08, 0.5, smoothstep(0.45, 0.0, roughness));
    if lum <= ceiling || ceiling <= 0.0 {
        return specular;
    }
    return specular * (ceiling / max(lum, 1e-6));
}

// Final BRDF Evaluation (Simplified for Isotropic)
/// BRDF for an area light of angular radius `angular_radius` (Phase 24E).
///
/// The sun subtends 0.53°, so its highlight has area. Widening the specular
/// lobe's roughness by the source's angular size spreads the highlight to match
/// (Karis' sphere-light approximation), and the energy factor keeps the lobe's
/// total reflected light constant so spreading it does not also brighten it.
///
/// The correction applies to the **specular term only**. Diffuse reflection
/// does not care how large the source is, only how much light arrives, so
/// scaling it here would darken every lit surface as a side effect.
fn evaluate_brdf_area_lobe(surface: Surface, l: vec3<f32>, angular_radius: f32) -> vec3<f32> {
    let angular = get_angular_info(surface.normal, surface.view_dir, l);

    let alpha = surface.roughness * surface.roughness;
    let widened = clamp(alpha + angular_radius * 0.5, alpha, 1.0);
    let energy = alpha / max(widened, 1e-4);
    let spec_roughness = sqrt(widened);

    let D = D_GGX(angular.n_dot_h, spec_roughness);
    let V = V_SmithGGX(angular.n_dot_v, angular.n_dot_l, spec_roughness);
    let F = F_Schlick(surface.f0, angular.v_dot_h);
    var Fr = D * V * F * energy;

    let kS = F;
    let kD = (vec3<f32>(1.0) - kS) * (1.0 - surface.metallic);
    var Fd = Diffuse_Burley(
        surface.albedo, surface.roughness,
        angular.n_dot_v, angular.n_dot_l, angular.v_dot_h,
    );

    // Phase TSUSHIMA-F. One test, two terms, applied to the sun and every
    // local light alike — the sun is not a special case for how a surface
    // reflects, only for how it is shadowed.
    if brdf_multiscatter {
        Fr = Fr * energy_compensation(
            surface.f0, env_brdf_ab(spec_roughness, angular.n_dot_v));
    }
    if brdf_rough_diffuse {
        Fd = diffuse_hammon(
            surface.albedo, surface.roughness,
            angular.n_dot_l, angular.n_dot_v, angular.n_dot_h, angular.l_dot_v,
        );
    }

    // The firefly bound, on the specular lobe alone and for every light that
    // comes through here. It used to wrap the whole BRDF at the sun and
    // point/spot call sites, which capped *diffuse* too: a white wall
    // (albedo/pi ~ 0.25) under a lamp was held to 0.08, a third of its light.
    // Rect, disc and tube lights had no bound at all, so a crease seen edge-on
    // (n_dot_v -> 0) returned hundreds of times the incident light and bloom
    // spread each such pixel into a white blob.
    let n_dot_l = max(angular.n_dot_l, 1e-4);
    Fr = clamp_specular_lobe(Fr * n_dot_l, surface.roughness) / n_dot_l;

    return kD * Fd + Fr;
}

// Directional/point sources still need the receiver cosine. Finite emitter
// integrals already include it and use evaluate_brdf_area_lobe directly.
fn evaluate_brdf_area(surface: Surface, l: vec3<f32>, angular_radius: f32) -> vec3<f32> {
    return evaluate_brdf_area_lobe(surface, l, angular_radius) * saturate(dot(surface.normal, l));
}

fn evaluate_brdf(surface: Surface, l: vec3<f32>) -> vec3<f32> {
    let angular = get_angular_info(surface.normal, surface.view_dir, l);

    // Specular BRDF
    let D = D_GGX(angular.n_dot_h, surface.roughness);
    let V = V_SmithGGX(angular.n_dot_v, angular.n_dot_l, surface.roughness);
    let F = F_Schlick(surface.f0, angular.v_dot_h);
    var Fr = D * V * F;

    // Diffuse BRDF (Energy Conserving)
    let kS = F;
    let kD = (vec3<f32>(1.0) - kS) * (1.0 - surface.metallic);
    var Fd = Diffuse_Burley(surface.albedo, surface.roughness, angular.n_dot_v, angular.n_dot_l, angular.v_dot_h);

    // Phase TSUSHIMA-F, kept in step with `evaluate_brdf_area` above. The
    // moonlight path is this function's only caller and it would otherwise be
    // the one surface response in the renderer still losing energy.
    if brdf_multiscatter {
        Fr = Fr * energy_compensation(
            surface.f0, env_brdf_ab(surface.roughness, angular.n_dot_v));
    }
    if brdf_rough_diffuse {
        Fd = diffuse_hammon(
            surface.albedo, surface.roughness,
            angular.n_dot_l, angular.n_dot_v, angular.n_dot_h, angular.l_dot_v,
        );
    }

    return (kD * Fd + Fr) * angular.n_dot_l;
}
