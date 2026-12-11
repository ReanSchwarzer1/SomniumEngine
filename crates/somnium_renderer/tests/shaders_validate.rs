//! Parse and validate every shader module the renderer builds.
//!
//! wgpu compiles WGSL when the pipeline is created, which is at startup on a
//! machine with a GPU — so a typo, a stale struct mirror or an out-of-order
//! declaration would surface as a first-frame crash and nowhere in CI. naga is
//! wgpu's own front end, so running it over the sources the passes assemble
//! catches that class of error in `cargo test`.
//!
//! This validates the *modules*, not the pipelines: bind-group layout
//! mismatches and vertex-format disagreements still need a device.
//!
//! # What MORROWIND-C changed here, and why it matters
//!
//! Every composed module used to be a `format!` in this file **mirroring** a
//! `format!` in a pass constructor. Two copies of an ordering that had to
//! agree, with nothing enforcing that they did — and `restir_gi.rs`'s own
//! comment said *"`tests/shaders_validate.rs` pins this exact concatenation"*,
//! which is a description of a convention, not a mechanism.
//!
//! Composition now lives in the `.wgsl` files as `//!include` directives, and
//! this file resolves them through the same [`Shaders`] registry the renderer
//! uses. **There is one description of what a shader is made of**, and this
//! test validates it rather than a copy of it. A `//!include` that names a
//! missing file, a cycle, or a typo in a `//!if` fails here.

use naga::valid::{Capabilities, ValidationFlags, Validator};
use somnium_renderer::shaders::{Shaders, define};

// Modules that compose nothing still validate on their own, so their text is
// still read directly. Everything with dependencies goes through `Shaders`.
const SPD: &str = include_str!("../src/shaders/spd.wgsl");
const MOTION_BLUR: &str = include_str!("../src/shaders/motion_blur.wgsl");
const CAS: &str = include_str!("../src/shaders/cas.wgsl");
const PRESENT: &str = include_str!("../src/shaders/present.wgsl");
const WATER: &str = include_str!("../src/shaders/water.wgsl");
const WATER_SPECTRUM: &str = include_str!("../src/shaders/water_spectrum.wgsl");
const UNDERWATER: &str = include_str!("../src/shaders/underwater.wgsl");
const CLOUDS_NOISE: &str = include_str!("../src/shaders/clouds_noise.wgsl");

/// Parse and validate one module, panicking with naga's own diagnostic.
fn check(label: &str, source: &str) {
    let module = match naga::front::wgsl::parse_str(source) {
        Ok(m) => m,
        Err(e) => panic!("{label} failed to parse:\n{}", e.emit_to_string(source)),
    };
    // The renderer's bindless pools need these; without them validation rejects
    // the binding arrays every pass depends on.
    let capabilities = Capabilities::all();
    let mut validator = Validator::new(ValidationFlags::all(), capabilities);
    if let Err(e) = validator.validate(&module) {
        panic!("{label} failed validation:\n{}", e.emit_to_string(source));
    }
}

/// Resolve a composed root through the same registry the renderer uses.
fn composed(name: &str) -> String {
    Shaders::new().source_or_panic(name)
}

/// **Every composed root validates.**
///
/// This is MORROWIND-C's acceptance test and it replaces thirteen hand-written
/// concatenations that mirrored thirteen others. Adding a shader is one line in
/// `shaders.rs` and its `//!include` header; nothing here has to be updated to
/// match, which is the point — the previous arrangement could drift and this
/// one cannot.
#[test]
fn every_composed_root_validates() {
    let shaders = Shaders::new();
    for root in [
        "shading.wgsl",
        "restir_gi.wgsl",
        "lighting_extra.wgsl",
        // 17 Oct 2026: the real-time path tracer and its denoiser.
        "path_tracer.wgsl",
        "path_denoise.wgsl",
        "water_reflection.wgsl",
        "census.wgsl",
        "skin_scatter.wgsl",
        "postprocess.wgsl",
        "game_highlight.wgsl",
        "game_highlight_mask.wgsl",
        "editor_glow.wgsl",
        "classify.wgsl",
        "clipmap_gen.wgsl",
        "volumetric.wgsl",
        "clouds.wgsl",
        "atmosphere_lut.wgsl",
        "ibl_gen.wgsl",
        "dof.wgsl",
        "gtao.wgsl",
        // MORROWIND-AC: three entry points in one module, and the one that
        // matters is `fs_weights` — its two search loops are the shape naga
        // is fussiest about.
        "smaa.wgsl",
        // MORROWIND-AC: `transparent.wgsl` now has two fragment entry points
        // sharing one `shade`, and this is what proves the MRT one composes.
        "transparent.wgsl",
        "oit_composite.wgsl",
        // MORROWIND-U. Composes global_pool.wgsl for `Vertex`, which is the
        // point: the posed vertices it writes have the same layout as every
        // other vertex in the pool, because they are in the same pool.
        "skinning.wgsl",
        // D2: the small forward capture (a pocket mirror's picture).
        "scene_capture.wgsl",
        // The editor's preview studio (a material's turning sphere, an asset's thumbnail).
        "preview_studio.wgsl",
    ] {
        check(root, &shaders.source_or_panic(root));
    }
}

/// Validate the actual shading variant, including DREAMS-B's conditional STF.
#[test]
fn the_dreams_stochastic_filter_variant_validates() {
    let shaders = Shaders::new();
    let source = shaders
        .source("shading.wgsl", define::DREAMS_STF)
        .expect("DREAMS_STF must be a registered variant");
    check("shading.wgsl+DREAMS_STF", &source);
}

/// The shading module, kept as its own test because it is the acceptance case.
///
/// Phase 25A-2 added `terrain_material.wgsl` to the composition, which is also
/// the check that terrain's material functions can see `textures` and
/// `default_sampler` even though those are declared in a different file —
/// module-scope declarations in WGSL are order-independent, and this is what
/// proves it rather than assuming.
#[test]
fn the_shading_module_validates() {
    check("shading", &composed("shading.wgsl"));
}

/// Phase CONTROL-M. The march reuses `sample_transmittance`,
/// `sample_multiscatter` and `ray_hits_ground`, which is what proves the clouds
/// and the sky read the same atmosphere rather than each carrying a copy — now
/// declared by `//!include "atmosphere.wgsl"` at the top of `clouds.wgsl`
/// rather than by the order of two `include_str!` calls in `CloudPass::new`.
#[test]
fn the_cloud_modules_validate() {
    check("clouds_noise", CLOUDS_NOISE);
    check("clouds", &composed("clouds.wgsl"));
    check("clouds_composite", &composed("clouds_composite.wgsl"));
}

/// Phase DOOM-B/C. The census and the classifier share `pixel_class.wgsl`,
/// which is the structural guarantee that a tile is routed by the same test
/// that counted it — and both read `instances`, `materials` and `view` from the
/// same global pool the shading pass does, so a census cannot classify a pixel
/// differently from the pass it is describing.
#[test]
fn the_census_and_classify_modules_validate() {
    check("census", &composed("census.wgsl"));
    check("classify", &composed("classify.wgsl"));
}

#[test]
fn the_clipmap_generate_module_validates() {
    check("clipmap_gen", &composed("clipmap_gen.wgsl"));
}

/// The froxel volume for aerial perspective and fog (24U/25I), which composes
/// the atmosphere so it reuses its density, phase and LUT helpers rather than
/// defining a second atmosphere.
#[test]
fn the_volumetric_module_validates() {
    check("volumetric", &composed("volumetric.wgsl"));
}

/// A negative height depth is a window onto a room: the ray is carried into a
/// box behind the glass (interior mapping) instead of marched through a height
/// field, which smeared a shop's shelves into sliding stripes. The point it
/// meets is projected back through the pinhole the room was rendered from
/// (2 x depth in front of the glass), so no face of the box is painted with an
/// edge colour; the shade still reaches both the albedo and the emissive.
#[test]
fn a_negative_height_depth_maps_a_room_behind_the_glass() {
    let shading = include_str!("../src/shaders/shading.wgsl");
    assert!(shading.contains("if material.height_depth < 0.0 && abs(tbn_det) > 1.0e-12 {"));
    assert!(shading.contains("interior_uv(uv, view_dir_early, geo_normal, dpdu, dpdv, -material.height_depth)"));
    assert!(shading.contains("let pinhole = 2.0 * depth_m;"), "same pinhole as tools/shop_interiors_20261003.py");
    assert!(shading.contains("(hit - vec2<f32>(0.5)) * (pinhole / (pinhole + z))"));
    assert!(shading.contains("} else if material.height_map >= 0 && material.height_depth > 0.0"), "relief only for positive");
    assert!(shading.contains("surface.albedo *= interior_shade;"));
    assert!(shading.contains("emissive *= interior_shade;"));
}

/// Fog under a roof must not glow with the whole sky: the skylight term is
/// scaled by the sun's shadow visibility as far as `fog_sky_occlusion` asks,
/// and the shadow lookup runs for it even with light shafts off.
#[test]
fn fog_skylight_follows_the_sun_shadow_when_asked() {
    let vol = include_str!("../src/shaders/volumetric.wgsl");
    assert!(vol.contains("if vol.shafts_enabled != 0u || vol.fog_sky_occlusion > 0.0 {"), "lookup gate");
    assert!(vol.contains("sky_vis = mix(1.0, shadow_vis, saturate(vol.fog_sky_occlusion));"));
    assert!(vol.contains("+ vec3<f32>(fog) * multiscatter * sky_vis * vol.fog_skylight;"), "fog skylight term");
}

/// Phase 24L. The GI pass binds the same `@group(0)` pool the shading pass
/// does, which is the point: a ray hit and a visibility-buffer hit resolve
/// through one description of the scene, not two that could drift apart.
///
/// `enable wgpu_ray_query;` is hoisted by the resolver, so the old requirement
/// that `restir_gi.wgsl` be concatenated *first* has stopped being a rule
/// somebody has to remember.
#[test]
fn the_restir_gi_module_validates() {
    check("restir_gi", &composed("restir_gi.wgsl"));
}

#[test]
fn practical_shadows_compile_only_for_the_ray_query_variant() {
    let shaders = Shaders::new();
    let flags = somnium_renderer::shaders::define::DREAMS_STF
        .with(somnium_renderer::shaders::define::LOCAL_SHADOWS);
    check("shading+local-shadows", &shaders.source("shading.wgsl", flags).unwrap());
    let portable = shaders.source_or_panic("shading.wgsl");
    assert!(!portable.contains("var local_shadow_accel"));
    assert!(!portable.contains("enable wgpu_ray_query"));
}

#[test]
fn the_lighting_extra_module_validates() {
    check("lighting_extra", &composed("lighting_extra.wgsl"));
}

/// Phase VV. Same modules `WaterReflectionPass::new` builds, now declared in
/// `water_reflection.wgsl` itself.
#[test]
fn the_water_reflection_module_validates() {
    check("water_reflection", &composed("water_reflection.wgsl"));
}

/// The standalone post and utility modules. Each declares its own bindings
/// and pulls in nothing, so each validates alone — and every one of them has
/// already caught something: a reserved keyword in SPD, a reserved parameter
/// name in the GI module, three struct-field mismatches.
#[test]
fn the_standalone_post_modules_validate() {
    check("spd", SPD);
    check("motion_blur", MOTION_BLUR);
    check("cas", CAS);
    check("present", PRESENT);
}

#[test]
fn the_visibility_module_validates() {
    check("visibility", &composed("visibility.wgsl"));
}

#[test]
fn the_shadow_module_validates() {
    check("shadow", &composed("shadow.wgsl"));
}

/// The velocity pass composes the global pool and the wind, so it can follow a
/// swaying leaf as well as the camera.
#[test]
fn the_velocity_module_validates() {
    check("velocity", &composed("velocity.wgsl"));
}

#[test]
fn gi_current_surface_cache_matches_its_32_byte_storage_stride() {
    let source = composed("restir_gi.wgsl");
    let module = naga::front::wgsl::parse_str(&source).expect("GI parses");
    let (_, ty) = module.types.iter()
        .find(|(_, ty)| ty.name.as_deref() == Some("GiCachedSurface"))
        .expect("current surface cache declared");
    let naga::TypeInner::Struct { members, span } = &ty.inner else {
        panic!("surface cache must be a storage-compatible structure");
    };
    assert_eq!(*span, 32);
    assert_eq!(members.iter().map(|m| m.offset).collect::<Vec<_>>(), [0, 16]);
}

/// **Foliage wind is one displacement, applied everywhere geometry is placed.**
///
/// If the raster swayed and the shading reconstruction did not, every leaf
/// would be shaded from a triangle that is not where it was drawn (barycentrics
/// outside the triangle, textures smeared); if the shadow pass did not, shadows
/// would stand still under moving crowns; if velocity did not, TAA would smear
/// the sway into ghosts. Each pass must compose `wind.wgsl` and call it with
/// the material's own response and the view's wind.
#[test]
fn foliage_wind_is_applied_in_every_pass_that_positions_geometry() {
    let wind = include_str!("../src/shaders/wind.wgsl");
    assert!(wind.contains("fn wind_offset("));
    for root in ["visibility.wgsl", "shadow.wgsl", "shading.wgsl", "velocity.wgsl"] {
        let source = composed(root);
        assert_eq!(source.matches("fn wind_offset(").count(), 1, "{root} composes wind.wgsl once");
        let calls = source.matches("wind_offset(").count() - 1;
        assert!(calls >= 1, "{root} never displaces by the wind");
        assert!(source.contains("wind_bend") && source.contains("view.wind"), "{root} reads the material and the view");
    }
    // Shading displaces all three corners of the reconstructed triangle.
    let shading = composed("shading.wgsl");
    for corner in ["p0 += wind_offset(p0", "p1 += wind_offset(p1", "p2 += wind_offset(p2"] {
        assert!(shading.contains(corner), "shading does not sway {corner}");
    }
    // Velocity returns to the rest pose at this frame's clock and advances to
    // last frame's.
    let velocity = composed("velocity.wgsl");
    assert!(velocity.contains("view.wind_time.x") && velocity.contains("view.wind_time.y"));
}

/// Every WGSL mirror of `Material` is the 112-byte `GpuMaterial`, with the wind
/// in its last four words, and the view buffer's wind sits where
/// `renderer.rs` writes it.
#[test]
fn material_mirrors_and_the_view_carry_the_wind_where_rust_puts_it() {
    for root in ["shading.wgsl", "visibility.wgsl", "shadow.wgsl", "transparent.wgsl", "velocity.wgsl"] {
        let source = composed(root);
        let module = naga::front::wgsl::parse_str(&source).expect("parses");
        let span = |name: &str| {
            let (_, ty) = module.types.iter().find(|(_, t)| t.name.as_deref() == Some(name))?;
            let naga::TypeInner::Struct { members, span } = &ty.inner else { return None };
            let off = |m: &str| members.iter().find(|x| x.name.as_deref() == Some(m)).map(|x| x.offset);
            Some((*span, off("wind_bend"), off("wind_flutter"), off("wind"), off("wind_time")))
        };
        let (mat, bend, flutter, _, _) = span("Material").expect("Material declared");
        assert_eq!((mat, bend, flutter), (112, Some(96), Some(100)), "{root} Material");
        if let Some((view, _, _, wind, wind_time)) = span("View") {
            if wind.is_some() {
                assert_eq!((view, wind, wind_time), (256, Some(224), Some(240)), "{root} View");
            }
        }
    }
}

/// The forward transparent pass, which composes nothing.
///
/// This test used to validate `{BRDF}` concatenated with `{TRANSPARENT}` — a
/// pairing `TransparentPass::new` never built. It compiles `transparent.wgsl`
/// alone, and the module calls none of `brdf.wgsl`'s three functions. The test
/// was over-approximating, and MORROWIND-C found it by making the test resolve
/// what the pass actually builds. Two descriptions of one shader will drift;
/// that is the whole argument for having one.
#[test]
fn the_transparent_module_validates() {
    check("transparent", &composed("transparent.wgsl"));
}

/// Glass is lit by the lamps of the room it is in, bends by its normal map
/// and refracts the scene copy; the light grid it reads is the shared one.
#[test]
fn glass_reads_the_light_grid_its_normal_map_and_the_scene_behind_it() {
    let glass = include_str!("../src/shaders/transparent.wgsl");
    let pool = include_str!("../src/shaders/global_pool.wgsl");
    let pass = include_str!("../src/pass/transparent.rs");
    // The same four bindings, at the same slots, as every other pass.
    for binding in [
        "@group(0) @binding(7) var<storage, read> local_lights: array<GpuLocalLight>;",
        "@group(0) @binding(8) var<storage, read> light_index_list: array<u32>;",
        "@group(0) @binding(9) var<storage, read> cluster_offsets: array<ClusterOffset>;",
        "@group(0) @binding(10) var<storage, read> cluster_params: ClusterParams;",
    ] {
        assert!(glass.contains(binding) && pool.contains(binding), "{binding}");
    }
    assert!(glass.contains("@group(1) @binding(3) var scene_color: texture_2d<f32>;"));
    assert!(pass.contains("binding: 3,"));
    assert!(glass.contains("textures[material.normal_map]"));
    assert!(glass.contains("let bent = refract(-v, g.normal, 1.0 / 1.5);"));
    // Flat glass keeps plain blending, so a pane behind a pane still shows.
    assert!(glass.contains("if g.bend <= 0.0 {"));
    // The weighted path cannot refract: it must not read the scene copy.
    let oit = &glass[glass.find("fn fs_oit(").unwrap()..];
    assert!(!oit.contains("scene_color"));
}

#[test]
fn the_phase_iv_water_modules_validate() {
    // Composed since it reads the lamps: it includes spot_cookie.wgsl for a spot lamp's cone (11 Dec 2026).
    check("water", &composed("water.wgsl"));
    check("water_spectrum", WATER_SPECTRUM);
    check("underwater", UNDERWATER);
}

/// The WGSL side of the CPU/GPU struct mirrors, checked against the Rust side.
///
/// `material/pool.rs` asserts `GpuTerrainMaterial`'s `repr(C)` offsets, which
/// only ever proved half of the agreement — the WGSL half was a comment. This
/// closes it: naga computes the same layout the GPU will, so a member whose
/// alignment differs between the two languages fails here instead of silently
/// decoding the wrong words. Phase 25E hit exactly that with a trailing
/// `vec3<u32>` pad, which aligns to 16 in WGSL and to 4 in Rust.
#[test]
fn the_terrain_material_struct_matches_the_rust_layout() {
    let source = composed("shading.wgsl");
    let module = naga::front::wgsl::parse_str(&source).expect("shading module parses");

    let (_, ty) = module
        .types
        .iter()
        .find(|(_, t)| t.name.as_deref() == Some("TerrainMaterial"))
        .expect("TerrainMaterial is declared");

    let naga::TypeInner::Struct { members, span } = &ty.inner else {
        panic!("TerrainMaterial is not a struct");
    };

    assert_eq!(*span, 2080, "WGSL size disagrees with GpuTerrainMaterial");

    // Only the members whose offsets the Rust test also pins. Checking every
    // one would just restate the declaration; these are the ones where a
    // vec2/vec3/array alignment rule could move something.
    let offset = |name: &str| {
        members
            .iter()
            .find(|m| m.name.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("no member {name}"))
            .offset
    };
    assert_eq!(offset("layer_tiling"), 0);
    assert_eq!(offset("brush"), 128);
    assert_eq!(offset("albedo_maps"), 144);
    assert_eq!(offset("surface_maps"), 272);
    assert_eq!(offset("terrain_origin"), 400);
    assert_eq!(offset("inv_world_size"), 408);
    assert_eq!(offset("splat_maps"), 416);
    assert_eq!(offset("hex_tiling"), 452);
    assert_eq!(offset("layer_height_scale"), 464);
    assert_eq!(offset("layer_blend_width"), 592);
    assert_eq!(offset("layer_weight_clamp"), 720);
    assert_eq!(offset("layer_parallax"), 848);
    assert_eq!(offset("macro_mode"), 976);
    assert_eq!(offset("macro_strength"), 980);
    assert_eq!(offset("detail_fade_start"), 984);
    assert_eq!(offset("detail_fade_end"), 988);
    assert_eq!(offset("layer_albedo"), 992);
    assert_eq!(offset("parallax_steps"), 1504);
    assert_eq!(offset("projection_sharpness"), 1512);
    assert_eq!(offset("layer_moisture"), 1520);
    assert_eq!(offset("wetness"), 1648);
    assert_eq!(offset("clipmap_enabled"), 1664);
    assert_eq!(offset("clipmap_albedo"), 1680);
    assert_eq!(offset("clipmap_center"), 1744);
    assert_eq!(offset("clipmap_tpm"), 1872);
    assert_eq!(offset("clipmap_macro_rings"), 2016);
    // TSUSHIMA-G lands in the two words TSUSHIMA-B/C padded, and TSUSHIMA-H's
    // vec4 has to be 16-byte aligned or every `array<vec4<_>>` above it moves.
    assert_eq!(offset("weight_noise_strength"), 2056);
    assert_eq!(offset("macro_octave_strength"), 2064);
}

/// The `enable` directives survive composition and end up first.
///
/// `restir_gi.wgsl` and `lighting_extra.wgsl` both declare
/// `enable wgpu_ray_query;`, and WGSL requires every `enable` to precede every
/// declaration. Before this, the rule was satisfied by concatenating those two
/// files *first* and leaving a comment explaining why — which is a rule
/// somebody has to remember, in two places, forever. The resolver hoists them
/// instead, and this is the check that it does.
#[test]
fn enable_directives_are_hoisted_to_the_top_of_a_composed_module() {
    for root in [
        "restir_gi.wgsl",
        "lighting_extra.wgsl",
        "water_reflection.wgsl",
    ] {
        let source = composed(root);
        let first = source
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default();
        assert!(
            first.trim_start().starts_with("enable "),
            "{root}: expected an `enable` first, found `{first}`"
        );
        assert_eq!(
            source.matches("enable wgpu_ray_query;").count(),
            1,
            "{root}: a duplicated `enable` is a parse error"
        );
    }
}

/// Stochastic terrain filtering must ask the texture how big it is.
///
/// DREAMS-B shipped `max(length(ddx), length(ddy)) * 1024.0` under the comment
/// "authored terrain banks are 1024² today". They are not:
/// `choose_runtime_resolutions` loads hero layers 0-15 at 2048 and only drops
/// them to 1024 when the BC7 budget is exceeded, and the shipped maps log
/// `0-15 at 2048, 16-31 at 1024`. A hardcoded 1024 halves the footprint of
/// every hero layer, which is exactly one mip level too sharp, and a single
/// stochastic tap has no trilinear blend to hide it.
///
/// A source check rather than a render check because the symptom is temporal
/// shimmer at distance, which a still frame cannot show and which a moving
/// capture measures at the same order as its own noise.
#[test]
fn stochastic_terrain_filtering_reads_the_texture_size() {
    let source = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/shaders/terrain_material.wgsl"),
    )
    .expect("terrain_material.wgsl");

    let body = source
        .split_once("fn terrain_stochastic_sample(")
        .expect("terrain_stochastic_sample exists")
        .1;
    let body = &body[..body.find("\n}").unwrap_or(body.len())];

    assert!(
        body.contains("textureDimensions("),
        "the LOD must come from the texture, not from an assumed resolution"
    );
    for assumed in ["1024.0", "2048.0", "512.0"] {
        assert!(
            !body.contains(assumed),
            "`{assumed}` is a hardcoded bank resolution; hero and extra layers \
             differ and the budget can change both"
        );
    }
}

/// Every registered debug view is reachable in the shader.
///
/// `somnium_ui` owns the list of views and `somnium_renderer` owns the shader
/// that branches on their codes, so neither crate could check the two agree.
/// The guard that stood in for it asserted the highest code was 33 -- a
/// hard-coded number that says nothing about whether a branch exists, and that
/// fails on the next view added whether or not the shader was updated.
///
/// A view with no branch renders the ordinary lit image, so the menu entry
/// silently does nothing.
#[test]
fn every_registered_debug_view_has_a_branch_in_the_shader() {
    const SHADING: &str = include_str!("../src/shaders/shading.wgsl");
    let source = SHADING;
    // Branches read `dbg > N.5 && dbg < M.5`; M is the code they select.
    let mut branched: Vec<i32> = Vec::new();
    for (index, _) in source.match_indices("dbg < ") {
        let rest = &source[index + "dbg < ".len()..];
        let end = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(rest.len());
        if let Ok(value) = rest[..end].parse::<f32>() {
            branched.push((value - 0.5).round() as i32);
        }
    }
    let missing: Vec<&str> = somnium_ui::debug::DEBUG_VIEWS
        .iter()
        .filter(|view| view.code > 0.5 && !branched.contains(&(view.code as i32)))
        .map(|view| view.id)
        .collect();
    assert!(
        missing.is_empty(),
        "registered but not branched on in shading.wgsl, so the menu entry          renders the ordinary lit image: {missing:?}"
    );
}

/// The clipmap ships off, and the two places that decide so must agree.
///
/// `somnium_ui` owns the toggle default and `somnium_renderer` owns
/// `TerrainClipmap::env_default_enabled`. They disagreed: the ring constructor
/// said "off until DF-E gates pass" while `debug_toggles` said on, and since
/// `apply_debug_toggles` force-writes the field from the toggle, the toggle
/// won. Anything that reads one and expects the other is wrong about what
/// ships.
#[test]
fn the_clipmap_ships_off_in_both_places() {
    // Cleared here because this process may inherit either variable from a
    // capture run, and the question is what an unset environment does.
    unsafe {
        std::env::remove_var("SOMNIUM_TERRAIN_CLIPMAP");
    }
    assert!(
        !somnium_ui::debug::DebugToggles::from_env().is_on("terrain_clipmap"),
        "the `terrain_clipmap` toggle is on by default again;          `apply_debug_toggles` writes it straight into every ring"
    );
    assert!(
        !somnium_renderer::terrain::clipmap::TerrainClipmap::env_default_enabled(),
        "`env_default_enabled` is on by default again"
    );
}

/// Stochastic mip selection ships off.
///
/// It is the one application of stochastic filtering that cannot pay: a
/// fractional `textureSampleLevel` is trilinear in the sampler at no extra
/// cost, so picking one of the two mips trades a filtered tap for an
/// unfiltered one and buys nothing. Measured at 1.99% of pixels moving between
/// consecutive frames on a stationary camera, against 0.43% for trilinear.
#[test]
fn stochastic_mip_selection_ships_off() {
    unsafe {
        std::env::remove_var("SOMNIUM_DREAMS_STF");
    }
    assert!(
        !somnium_ui::debug::DebugToggles::from_env().is_on("dreams_stf"),
        "`dreams_stf` is on by default again; it costs 4.5x the temporal          instability of the hardware trilinear it replaces"
    );
}

/// Specular antialiasing must run after **everything** that writes the shading
/// normal or the roughness.
///
/// It shipped in TSUSHIMA-E above the terrain branch, which then overwrote both
/// outright — so every terrain pixel computed the filter and discarded it, and
/// the relief normal and decals overwrote it again after that. The comment at
/// the call site claimed it ran last; only the comment did.
///
/// A source-order test rather than an image test because the failure is
/// invisible in a still: a discarded roughness widening looks exactly like a
/// surface that did not need one, right up until it aliases in motion.
#[test]
fn specular_aa_runs_after_every_normal_and_roughness_writer() {
    let source = composed("shading.wgsl");
    let aa = source
        .find("if enable_specular_aa {")
        .expect("the specular AA block is still there");

    // Every later writer of `surface.normal` / `surface.roughness` in the
    // fragment path. If a new one is added below the filter, this fails and
    // the fix is to move the filter, not to delete the line from this list.
    for writer in [
        "surface.roughness = terrain.roughness;",
        "surface.normal = terrain.normal;",
        "widen_roughness_toksvig(surface.roughness, relief.w)",
        "apply_decals(&surface, hit_point, decal_froxel);",
        "apply_wetness(&surface, material.porosity);",
    ] {
        let at = source
            .find(writer)
            .unwrap_or_else(|| panic!("writer moved or was renamed: {writer}"));
        assert!(
            at < aa,
            "`{writer}` runs after specular AA, so the filtered roughness is discarded"
        );
    }

    // Mesh wetness adjusts f0 as well as roughness, so f0 must exist before
    // wetness. The AA filter only changes roughness; it follows both and must
    // finish before any lighting/shadow evaluation consumes the surface.
    let f0 = source
        .find("surface.f0       = mix(vec3<f32>(0.04)")
        .expect("f0 derivation is still there");
    let wetness = source
        .find("apply_wetness(&surface, material.porosity);")
        .expect("mesh wetness is still there");
    let shading = source
        .find("let view_pos   = view.view * vec4<f32>(hit_point, 1.0);")
        .expect("the downstream lighting path is still there");
    assert!(f0 < wetness, "wetness needs the material's initial f0");
    assert!(aa < shading, "specular AA must finish before lighting");
}

#[test]
fn the_particle_module_validates() {
    check(
        "particle.wgsl",
        include_str!("../src/shaders/particle.wgsl"),
    );
}

/// A foliage occlusion texture refines the GTAO result; it must not replace it.
///
/// These two fields intentionally carry different meanings downstream:
/// `surface.occlusion` is the composed ambient visibility, while
/// `micro_occlusion` is material-only and feeds the direct-light micro-shadow
/// path for non-foliage. Assigning the texture straight into the former silently
/// discards GTAO on every mapped material.
#[test]
fn material_occlusion_multiplies_gtao_without_polluting_micro_occlusion() {
    let source = composed("shading.wgsl");
    let start = source
        .find("if material.occlusion_map >= 0 {")
        .expect("the material occlusion block is still there");
    let end = source[start..]
        .find("var normal_variance")
        .map(|offset| start + offset)
        .expect("normal setup still follows material occlusion");
    let body = &source[start..end];

    assert!(
        body.contains("let material_occlusion ="),
        "material AO must be sampled separately before it is composed"
    );
    assert!(
        body.contains("surface.occlusion *= material_occlusion;"),
        "material AO replaced GTAO instead of multiplying it"
    );
    assert!(
        body.contains("micro_occlusion = material_occlusion;"),
        "micro-shadowing must retain material-only AO rather than composed GTAO"
    );
    assert!(
        !body.contains("surface.occlusion = textureSample"),
        "sampling directly into surface.occlusion discards GTAO"
    );
}

/// Backside lighting still needs visibility from the receiver to the sun.
///
/// Transmission describes which side of a thin leaf the light exits; it does
/// not make external occluders disappear. The original Phase 24S call added the
/// lobe after the shadowed direct term, making foliage glow through terrain,
/// trunks, and clouds at low sun angles.
#[test]
fn sun_transmission_uses_sun_visibility() {
    let source = composed("shading.wgsl");
    let start = source
        .find("// Transmitted sunlight")
        .expect("the transmitted sunlight block is still there");
    let end = source[start..]
        .find("let gi_texel")
        .map(|offset| start + offset)
        .expect("GI setup still follows transmitted sunlight");
    let compact: String = source[start..end]
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();

    assert!(
        compact.contains(
            "transmitted_light(surface,light_dir,light_color,material.transmission)*shadow_factor"
        ),
        "sun transmission bypasses the sun/cloud shadow visibility"
    );
}

/// Moonlight currently has no directional shadow receiver in the shading pass.
///
/// Reusing the thin-leaf transmission lobe without one makes every isolated
/// back-facing grass texel emit an albedo-green pinprick under night exposure.
/// Keep the ordinary moon BRDF, but do not restore transmitted moonlight until
/// it can be multiplied by visibility traced from the receiver toward the moon.
#[test]
fn night_foliage_does_not_add_unshadowed_moon_transmission() {
    let source = composed("shading.wgsl");
    let start = source
        .find("// Phase 25M-2 (UE5 pattern): Directional Moonlight.")
        .expect("the directional moonlight block is still there");
    let end = source[start..]
        .find("// Direct sunlight + directional moonlight")
        .map(|offset| start + offset)
        .expect("the sun/moon composition still follows moonlight setup");
    let body = &source[start..end];

    assert!(
        body.contains("moonlight ="),
        "ordinary reflected moonlight must remain available at night"
    );
    assert!(
        !body.contains("transmitted_light"),
        "moon transmission has no moon-direction shadow visibility and creates foliage pinpricks"
    );
}

/// Moonlight predates the direct-lobe firefly bound and used to bypass it.
///
/// At night, exposure amplifies that omission precisely where sub-pixel leaf
/// cards can catch a narrow Fresnel peak. The moon has nearly the same apparent
/// angular radius as the sun, so it belongs on the same area-light BRDF path.
#[test]
fn moonlight_uses_the_bounded_area_brdf() {
    let source = composed("shading.wgsl");
    let start = source
        .find("// Phase 25M-2 (UE5 pattern): Directional Moonlight.")
        .expect("the directional moonlight block is still there");
    let end = source[start..]
        .find("// Direct sunlight + directional moonlight")
        .map(|offset| start + offset)
        .expect("the sun/moon composition still follows moonlight setup");
    let compact: String = source[start..end]
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();

    assert!(
        compact.contains(
            "moonlight=evaluate_brdf_area(surface,moon_dir,light.sun_angular_radius)*moon_color"
        ),
        "moonlight bypasses the area BRDF"
    );
}

/// A decal's facing axis is its local +Y taken to world space: the rows of
/// the world-to-decal matrix, not that matrix applied to a direction (which
/// only works for decals turned about the vertical, so wall decals vanished).
#[test]
fn decal_axes_come_from_the_rows_of_the_inverse() {
    let shading = include_str!("../src/shaders/shading.wgsl");
    let start = shading.find("fn apply_decals").expect("apply_decals");
    let body = &shading[start..start + shading[start..].find("
}").expect("end")];
    assert!(body.contains("vec3<f32>(inv[0].y, inv[1].y, inv[2].y)"), "facing axis from row 1");
    assert!(!body.contains("inv_transform * vec4<f32>(0.0, 1.0, 0.0, 0.0)"), "direction through the inverse");
}

/// Hammon's rough-diffuse lobe divides by n_dot_h. It must be floored at the
/// half-vector bound, or a shading normal facing away from the camera but
/// toward the light returns thousands of times the light (white trunk strips).
#[test]
fn hammon_diffuse_floors_n_dot_h_at_the_half_vector_bound() {
    let brdf = include_str!("../src/shaders/brdf.wgsl");
    let start = brdf.find("fn diffuse_hammon").expect("hammon");
    let body = &brdf[start..start + brdf[start..].find("
}").expect("end of fn")];
    assert!(body.contains("max(n_dot_h, max(0.5 * (n_dot_l + n_dot_v)"), "n_dot_h floor");
    assert!(!body.contains("/ max(n_dot_h, 1e-4)"), "the unbounded divide is back");
}

/// The firefly bound lives inside the area lobe, on the specular term alone,
/// so every light type gets it and none of them has its diffuse capped.
#[test]
fn the_specular_bound_covers_every_light_and_spares_diffuse() {
    let brdf = include_str!("../src/shaders/brdf.wgsl");
    let start = brdf.find("fn evaluate_brdf_area_lobe").expect("area lobe");
    let body = &brdf[start..start + brdf[start..].find("
}").expect("end of fn")];
    assert!(body.contains("Fr = clamp_specular_lobe(Fr"), "the lobe bounds its specular term");
    let shading = include_str!("../src/shaders/shading.wgsl");
    assert!(
        !shading.contains("clamp_specular_lobe("),
        "a call site wraps the whole BRDF again, capping diffuse"
    );
}

/// TSUSHIMA-G's perturbation is worth nothing unless it runs before selection.
///
/// A perturbation applied after `terrain_strongest_four` can only wobble an
/// edge the four winners have already drawn. Applied before, it can change
/// *which* four win, which is what turns an oval into an interlocked boundary.
/// Both are one line apart in the source and produce pictures that differ only
/// in ways nobody notices until the terrain is in front of them — which is the
/// exact shape of the specular-AA bug this file also pins.
#[test]
fn weight_noise_is_applied_before_strongest_four() {
    let source = composed("shading.wgsl");

    // Inside the painted unpack, not at the call sites: two call sites means
    // two chances for one to be missed.
    let unpack = source
        .find("fn terrain_unpack_splats_painted(")
        .expect("terrain_unpack_splats_painted is still there");
    let perturb = source
        .find("terrain_perturb_weights(tm, &w, local_xz);")
        .expect("the perturbation call is still inside the painted unpack");
    let unpack_end = source[unpack..]
        .find("\n}")
        .expect("terrain_unpack_splats_painted has a closing brace")
        + unpack;
    assert!(
        perturb > unpack && perturb < unpack_end,
        "the perturbation left the painted unpack, so a call site can now miss it"
    );

    // And every caller unpacks before it selects.
    let mut sites = 0usize;
    for (at, _) in source.match_indices("terrain_unpack_splats_painted(splat_s, tm, local_xz)") {
        let select = source[at..]
            .find("terrain_strongest_four(&weight)")
            .map(|o| o + at)
            .expect("a call site that unpacks but never selects");
        assert!(
            at < select,
            "weights are selected before they are perturbed"
        );
        sites += 1;
    }
    assert_eq!(
        sites, 2,
        "shading.wgsl composes the live and clipmap-generate paths; \
         a third or a missing one means a path changed shape"
    );
}

/// No ray-query pipeline may reach the splat-weight perturbation.
///
/// This is a memory guard, not a correctness one, and it is worth a test
/// because the failure is invisible in source and catastrophic at runtime.
///
/// `terrain_perturb_weights` is a `terrain_scan`-iteration loop holding two
/// value-noise evaluations, and `terrain_scan` is a compile-time `override`.
/// Routing `rt_hit.wgsl` through it took NVIDIA's Vulkan driver to **47 GB of
/// private memory** compiling ReSTIR-GI's `initial_and_temporal`, and the engine
/// never finished starting. Guarding one pipeline only moved the explosion to
/// the next root that composes this file.
///
/// The raster path retains the painted perturbation. Secondary-ray albedo uses
/// the bounded plain weights, accepting a small boundary mismatch rather than
/// making the application unable to start.
#[test]
fn ray_query_terrain_hit_uses_the_bounded_splat_unpack() {
    for root in [
        "restir_gi.wgsl",
        "lighting_extra.wgsl",
        "water_reflection.wgsl",
    ] {
        let source = composed(root);
        assert!(
            !source.contains("fn terrain_perturb_weights("),
            "{root} still composes the full painted terrain material"
        );
        let start = source
            .find("fn rt_terrain_albedo(")
            .unwrap_or_else(|| panic!("{root} no longer composes the shared terrain-hit path"));
        let end = source[start..]
            .find("\n/// Resolve a committed ray-query intersection")
            .map(|offset| start + offset)
            .unwrap_or_else(|| panic!("could not isolate rt_terrain_albedo in {root}"));
        // Code only. This function's own comments name the constructs banned
        // below in order to explain why they are banned, and a substring scan
        // cannot tell an explanation from a call.
        let terrain_hit: String = source[start..end]
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let terrain_hit = terrain_hit.as_str();
        assert!(
            !terrain_hit.contains("terrain_unpack_splats_painted("),
            "{root}'s terrain hit calls the perturbing unpack, recreating the \
             47 GB startup compilation."
        );
        assert!(
            terrain_hit.contains("terrain_unpack_splats(splat_s)"),
            "{root}'s terrain hit no longer uses the bounded plain unpack"
        );
        // Deliberately *not* banning `terrain_strongest_four` here. Removing it
        // was tried and reverted: it cuts ALU but takes the per-hit storage
        // reads from eight to sixty-four, which cost measurable frame rate. The
        // 47 GB compile it was meant to bound turned out to be a driver fault,
        // not a shader one.
    }
}

/// TSUSHIMA-H's octaves compose with the macro blend only in its own space.
///
/// `terrain_macro_blend`'s overlay and linear-light modes are defined against a
/// perceptual operand, and the albedo is squared back to linear immediately
/// after. An octave multiply that landed below the squaring would be a second,
/// independent gain on linear radiance fighting the blend instead of composing
/// with it — and it would look almost right, which is the problem.
#[test]
fn macro_octaves_land_between_the_macro_blend_and_the_squaring() {
    let source = composed("shading.wgsl");
    let mut found = 0usize;
    for (blend, _) in source.match_indices("albedo = terrain_macro_blend(") {
        let rest = &source[blend..];
        let octaves = rest
            .find("terrain_macro_octaves(local_xz, tm.macro_octave_strength.xyz)")
            .expect("the macro blend is no longer followed by the octaves");
        let square = rest
            .find("albedo = albedo * albedo;")
            .expect("the macro blend is no longer followed by the squaring");
        assert!(
            octaves < square,
            "the octaves are applied to linear albedo, not to the perceptual value \
             `terrain_macro_blend` works in"
        );
        found += 1;
    }
    assert_eq!(
        found, 2,
        "the live and clipmap-generate paths each blend a macro map; \
         a terrain shades through whichever the distance picks and they must agree"
    );
}

/// TSUSHIMA-I's cliff parallax must actually reach the sampler.
///
/// The failure this pins has happened twice in this phase already: a filter
/// that is computed into a local and then not used, with a comment above it
/// saying it is. Here it would be an offset added to a `uv_*` that the sample
/// call below does not read, and the picture would be the pre-TSUSHIMA cliff —
/// correct-looking, flat, and indistinguishable from a cliff that was never
/// meant to have parallax.
#[test]
fn cliff_parallax_reaches_the_projected_sampler() {
    let source = composed("shading.wgsl");
    let start = source
        .find("fn terrain_projected_pbr(")
        .expect("terrain_projected_pbr is still there");
    let end = source[start..]
        .find("\n}")
        .expect("terrain_projected_pbr has a closing brace")
        + start;
    let body = &source[start..end];

    // One plane per world axis, each marching in its own coordinate and each
    // sampling the coordinate it marched.
    for plane in ["uv_x", "uv_y", "uv_z"] {
        let offset = body
            .find(&format!("{plane} += terrain_projected_offset("))
            .unwrap_or_else(|| panic!("{plane} no longer takes a parallax offset"));
        let sampled = body
            .find(&format!("tm, terrain_index, layer, {plane},"))
            .unwrap_or_else(|| panic!("{plane} is no longer what the maps are sampled at"));
        assert!(
            offset < sampled,
            "{plane} is sampled before it is displaced, so the march is discarded"
        );
    }

    // And the heightfield march it replaces is still excluded on cliffs — two
    // parallax solutions applied to one pixel would displace it twice.
    assert!(
        source.contains("let allow_pom = cliff_blend < 0.05;"),
        "the UV-space march is no longer excluded on cliffs"
    );
}

/// Vulkan's Naga backend cannot dynamically index an array value without
/// spilling it to Function storage. Reproduce the exact material access shape
/// with the shipped material declaration, then compare the emitted SPIR-V.
/// This establishes a lowering difference, not a driver-level speedup.
#[cfg(target_os = "windows")]
#[test]
fn direct_terrain_storage_access_avoids_the_value_array_spill() {
    use naga::back::spv;
    let core = include_str!("../src/shaders/terrain_splat_core.wgsl");
    let start = core.find("struct TerrainMaterial {").unwrap();
    let end = start + core[start..].find("\n}").unwrap() + 2;
    let material = &core[start..end];
    let compile = |access: &str| {
        let source = format!(
            "{material}\n\
             @group(0) @binding(0) var<storage, read> materials: array<TerrainMaterial, 4>;\n\
             @group(0) @binding(1) var<storage, read_write> result: array<vec4<f32>, 32>;\n\
             @compute @workgroup_size(1) fn main(@builtin(global_invocation_id) id: vec3<u32>) {{\n\
                 let terrain_index = id.y % 4u;\n\
                 let layer = id.x % 32u;\n\
                 {access}\n\
             }}"
        );
        let module = naga::front::wgsl::parse_str(&source).expect("lowering fixture parses");
        let info = Validator::new(ValidationFlags::all(), Capabilities::all())
            .validate(&module)
            .expect("lowering fixture validates");
        spv::write_vec(&module, &info, &spv::Options::default(), Some(&spv::PipelineOptions {
            shader_stage: naga::ShaderStage::Compute,
            entry_point: "main".into(),
        })).expect("lowering fixture emits SPIR-V")
    };
    let function_variables = |words: &[u32]| {
        let mut count = 0;
        let mut offset = 5; // SPIR-V module header.
        while offset < words.len() {
            let length = (words[offset] >> 16) as usize;
            assert!(length > 0 && offset + length <= words.len());
            // OpVariable: result type, result id, storage class. Function=7.
            if words[offset] & 0xffff == 59 && words[offset + 3] == 7 {
                count += 1;
            }
            offset += length;
        }
        count
    };
    let value = compile("let tm = materials[terrain_index]; result[layer] = tm.layer_albedo[layer];");
    let direct = compile("result[layer] = materials[terrain_index].layer_albedo[layer];");
    assert!(function_variables(&value) > 0, "value-index fixture no longer reproduces a spill");
    assert_eq!(function_variables(&direct), 0, "direct storage indexing unexpectedly creates a function temporary");
}

/// Both parallax paths share one march.
///
/// The steep-parallax loop and its single-lookup refinement are the subtle
/// part, and the refinement is the half nobody re-reads. Two copies is two
/// chances for one of them to keep a bug the other lost.
#[test]
fn one_parallax_march_serves_both_frames() {
    let source = composed("shading.wgsl");
    assert_eq!(
        source.matches("fn terrain_parallax_march(").count(),
        1,
        "the march is declared more than once"
    );
    for caller in ["terrain_parallax_offset", "terrain_projected_offset"] {
        let start = source
            .find(&format!("fn {caller}("))
            .unwrap_or_else(|| panic!("{caller} is gone"));
        let end = source[start..].find("\n}").unwrap() + start;
        let body = &source[start..end];
        assert!(
            body.contains("terrain_parallax_march("),
            "{caller} no longer delegates to the shared march"
        );
        assert!(!body.contains("loop {"), "{caller} grew a march of its own");
    }
}

#[test]
fn the_taa_dynamic_coverage_module_validates() {
    check("taa.wgsl", &composed("taa.wgsl"));
}

#[test]
fn close_surface_ao_and_fsr_reactivity_validate() {
    check("gtao.wgsl", &composed("gtao.wgsl"));
    check("fsr_sanitize.wgsl", &composed("fsr_sanitize.wgsl"));
}

/// Water draws after the shading pass has fogged every opaque surface, so it
/// applies the same froxel fetch itself. Without it a pond in mist was a black
/// cutout and anything standing in it read as lit white by contrast.
#[test]
fn the_sky_eye_is_drawn_on_sky_pixels() {
    let shading = include_str!("../src/shaders/shading.wgsl");
    let atmosphere = include_str!("../src/shaders/sky_eye.wgsl");
    let pool = include_str!("../src/shaders/global_pool.wgsl");
    assert!(atmosphere.contains("fn sky_eye("), "the eye is an analytic sky term");
    assert!(shading.contains("(sky + detail) * (1.0 - eye.a) + eye.rgb"), "the eye covers the sky it sits in");
    assert!(pool.contains("eye_shape:"), "the light uniform carries the eye");
    let composite = include_str!("../src/shaders/clouds_composite.wgsl");
    assert!(composite.contains("sky_eye(dir"), "the eye burns through the cloud deck");
}

#[test]
fn water_surfaces_receive_the_volumetric_fog() {
    let water = WATER;
    assert!(water.contains("@group(0) @binding(15) var volumetrics: texture_3d<f32>;"));
    assert!(water.contains("@group(0) @binding(17) var<uniform> volumetric_range: vec4<f32>;"));
    assert!(
        water.contains("min(apply_volumetric_fog(final_color, input.world_position, screen_uv)"),
        "the shaded water colour leaves without the fog"
    );
    check("water.wgsl", &composed("water.wgsl"));
}

/// Vertex paint is layered before decals and `f0`, read through the shading
/// pass's own binding 30, and the header layout matches `vertex_paint.rs`
/// (word 0 instance table, word 1 preview, words 2..5 the brush ring).
#[test]
fn vertex_paint_reaches_the_surface_before_decals_and_f0() {
    let shading = include_str!("../src/shaders/shading.wgsl");
    let pass = include_str!("../src/pass/shading.rs");
    assert!(shading.contains("@group(1) @binding(30) var<storage, read> vertex_paint: array<u32>;"));
    assert!(pass.contains("binding: 30,"));
    assert_eq!(somnium_renderer::vertex_paint::HEADER_WORDS, 12);
    // A baked-light slot (PS2 vertex colours): its masks are the light, 0.5 as painted; then the retro fog from
    // header words 8 to 10, linear with distance.
    assert!(shading.contains("baked = ((vertex_paint[paint_slot + 16u] >> 16u) & 1u) != 0u;"));
    assert!(shading.contains("baked_light = mask.rgb * 2.0;"));
    assert!(shading.contains("result = surface.albedo * baked_light + local_light_contrib + emissive;"));
    assert!(shading.contains("let fog_start = bitcast<f32>(vertex_paint[8]);"));
    assert!(shading.contains("let packed = vertex_paint[10];"));
    // What glows (baked above 1, twice as painted at most) keeps a quarter of itself through the fog: lights in fog.
    assert!(shading.contains("result = mix(result, fog_colour, far * (1.0 - 0.75 * glow));"));
    // Words 6 and 7: the level-wide fade of paint and weathering, and the green of living foliage.
    assert!(shading.contains("* (1.0 - saturate(bitcast<f32>(vertex_paint[6])));"));
    assert!(shading.contains("apply_weathering(&surface, material.weathering * (1.0 - saturate(bitcast<f32>(vertex_paint[6]))),"));
    assert!(shading.contains("let living = saturate(bitcast<f32>(vertex_paint[7]));"));
    assert!(shading.contains("let ring_radius = bitcast<f32>(vertex_paint[5]);"));
    let paint = shading.find("let layered = apply_vertex_layers(&surface, paint_slot, paint_mask, hit_point,").unwrap();
    let decals = shading.find("apply_decals(&surface, hit_point, decal_froxel);").unwrap();
    let f0 = shading.find("surface.f0       = mix(vec3<f32>(0.04), surface.albedo, surface.metallic);").unwrap();
    assert!(paint < decals && decals < f0);
    assert!(shading.contains("unpack4x8unorm(vertex_paint[base + i0]) * bary.x"));
}

/// A paint slot starts with the layer header `PaintLayers::words` writes, and
/// the shader reads it at the same offsets: materials at 0, tilings at 4,
/// packed parameters at 8, noise frequencies at 12, masks after 16. Channels
/// without a material fall through to the built-in weathering.
#[test]
fn paint_layers_read_the_slot_header_the_pool_writes() {
    let shading = include_str!("../src/shaders/shading.wgsl");
    assert_eq!(somnium_renderer::vertex_paint::SLOT_HEADER_WORDS, 20);
    assert!(shading.contains("const PAINT_SLOT_HEADER: u32 = 20u;"));
    // A stain keeps the surface's own normal and relief.
    assert!(shading.contains("unpack4x8unorm(vertex_paint[slot + 16u + c])"));
    assert!(shading.contains("let shape = w * (1.0 - extra.x);"));
    assert!(shading.contains("(*surface).normal = normalize(mix((*surface).normal, layer.normal, shape));"));
    assert_eq!(somnium_renderer::vertex_paint::NO_LAYER, 0xffff_ffff);
    assert!(shading.contains("const PAINT_NO_LAYER: u32 = 0xffffffffu;"));
    for read in [
        "let material_id = vertex_paint[slot + c];",
        "bitcast<f32>(vertex_paint[slot + 4u + c])",
        "unpack4x8unorm(vertex_paint[slot + 8u + c])",
        "bitcast<f32>(vertex_paint[slot + 12u + c])",
        "let base = slot + PAINT_SLOT_HEADER;",
    ] {
        assert!(shading.contains(read), "{read}");
    }
    // The weathering only sees the channels that carried no layer material.
    assert!(shading.contains(
        "apply_vertex_weathering(&surface, paint_mask * (vec4<f32>(1.0) - layered), hit_point);"
    ));
    // Layers are world-projected with explicit gradients: no implicit-LOD
    // read may sit inside the per-channel branches.
    let body = &shading[shading.find("fn paint_layer_plane(").unwrap()..shading.find("fn paint_layer_add(").unwrap()];
    assert!(!body.contains("textureSample("), "paint layers must use textureSampleGrad");
}
