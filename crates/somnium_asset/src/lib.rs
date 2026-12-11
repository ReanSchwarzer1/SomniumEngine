//! glTF 2.0 asset loader for the Somnium Engine.
//!
//! Loads `.gltf` / `.glb` files and converts their content into
//! Somnium-native types (`LoadedScene`) that the renderer can upload
//! without ever seeing `gltf::` crate types directly.

pub mod animated;
mod atomic_write;
pub use atomic_write::write_atomic;
pub mod cook;
pub mod database;
/// MORROWIND-M item 3: what references what, across a whole project.
pub mod depend;
pub mod material;
/// glTF and image files read through the packs layer (`somnium_vfs`).
pub mod packed;
pub mod preview;
pub mod residency;
pub mod scatter;
pub mod scene_file;
/// Logical terrain source-page addresses used by MORROWIND-AD virtual texturing.
pub mod virtual_texture;
/// MORROWIND-T offline HLOD and octahedral-impostor baking.
pub mod world_bake;

use std::collections::{HashMap, HashSet};
use std::path::Path;

use bytemuck::{Pod, Zeroable};
use glam::{Mat4, Vec3};
use tracing::{info, warn};

// ── Vertex (32 bytes) ──────────────────────────────────────────────────────

/// Vertex layout used by the Visibility Buffer pipeline.
/// Must match the WGSL `struct Vertex` in visibility.wgsl / shading.wgsl.
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct Vertex {
    pub position: [f32; 3], // 12 bytes
    pub normal: [f32; 3],   // 12 bytes
    pub uv: [f32; 2],       //  8 bytes
} // = 32 bytes

// ── Loaded types (Somnium-native, no gltf:: types) ────────────────────────

/// Raw RGBA8 image decoded from a glTF texture.
pub struct LoadedTexture {
    pub data: Vec<u8>, // row-major RGBA8 pixels
    pub width: u32,
    pub height: u32,
}

/// How a material's alpha is interpreted (glTF `alphaMode`).
///
/// The renderer routes `Blend` materials to a separate forward pass — the
/// visibility buffer stores one triangle per pixel and structurally cannot
/// represent see-through surfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum AlphaMode {
    /// Alpha ignored; surface is fully opaque.
    #[default]
    Opaque,
    /// Fragments below `alpha_cutoff` are discarded, the rest are opaque.
    Mask,
    /// Alpha-blended against what is already in the frame buffer.
    Blend,
}

/// A number from a glTF material's extras (`somnium_weathering`,
/// `somnium_detile`), clamped to `0..1`; 0 when absent or unreadable.
fn material_extra(mat: &gltf::Material<'_>, key: &str) -> f32 {
    mat.extras()
        .as_ref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw.get()).ok())
        .and_then(|v| v.get(key).and_then(serde_json::Value::as_f64))
        .map_or(0.0, |w| (w as f32).clamp(0.0, 1.0))
}

/// glTF material extras `somnium_interior_depth`: metres of room behind a
/// window whose colour map is that room's back wall. 0 when absent.
fn interior_depth(mat: &gltf::Material<'_>) -> f32 {
    mat.extras()
        .as_ref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw.get()).ok())
        .and_then(|v| v.get("somnium_interior_depth").and_then(serde_json::Value::as_f64))
        .map_or(0.0, |d| (d as f32).clamp(0.0, 8.0))
}

/// PBR metallic-roughness material. Texture indices reference `LoadedScene.textures`.
pub struct LoadedMaterial {
    /// Source material name, used for editable `.sommat` sibling naming.
    pub name: String,
    pub base_color: [f32; 4],
    pub roughness: f32,
    pub metallic: f32,
    pub albedo_map: Option<usize>,
    /// glTF `occlusionTexture` (red channel). Distinct from the
    /// metallic-roughness texture: the spec leaves *its* red channel
    /// undefined, so AO must never be read from it.
    pub occlusion_map: Option<usize>,
    pub normal_map: Option<usize>,
    /// glTF normalTexture.scale; zero preserves the geometric normal.
    pub normal_scale: f32,
    pub metallic_roughness_map: Option<usize>,
    /// glTF `alphaMode`. Dropping this was why blended glass rendered as
    /// opaque grey panels.
    pub alpha_mode: AlphaMode,
    /// Threshold for [`AlphaMode::Mask`].
    pub alpha_cutoff: f32,
    /// How much light passes *through* the surface (Phase 24S).
    ///
    /// 0 is opaque. Leaves and grass blades are thin enough that a large
    /// fraction of the light hitting their far side comes out toward the
    /// viewer, which is why real foliage glows when backlit and looks flat and
    /// dead without it — no amount of correcting the albedo substitutes.
    pub transmission: f32,
    /// Phase 17E: this material is vegetation — thin, translucent, two-sided.
    ///
    /// Inferred from the same `*_alpha_*` sidecar convention that promotes it
    /// to MASK. Kept separate from `transmission` because glass is transmissive
    /// too and must not be treated as a leaf.
    ///
    /// **Not** the same claim as [`Self::foliage_card`], and the two were one
    /// field until the difference cost a phase of grass that looked shattered.
    pub foliage: bool,
    /// How weathered the surface is, `0..1` (glTF material extras
    /// `somnium_weathering`). The shading pass adds world-space staining,
    /// rain streaks, rising damp at the object's foot and grime on ledges in
    /// proportion; 0 leaves the scan exactly as captured.
    pub weathering: f32,
    /// Break up visible tiling (glTF material extras `somnium_detile`): each
    /// map is read at two noise-picked offsets and blended. Only for
    /// stochastic scans (plaster, render, asphalt); an offset brick or board
    /// texture would misalign its courses.
    pub detile: bool,
    /// Foliage wind lean per metre² of height above the plant's base (glTF
    /// material extras `somnium_wind_bend`; the renderer's `wind.rs`). A
    /// trunk and its needles carry the same value so they bend together.
    pub wind_bend: f32,
    /// Foliage wind flutter amplitude in metres (extras
    /// `somnium_wind_flutter`): needles, leaves and blades, never a trunk.
    pub wind_flutter: f32,
    /// How far light travels under the surface, `0..1` (glTF material extras
    /// `somnium_subsurface`): skin. The shading pass wraps direct light round
    /// the shadow edge, red furthest, and lets it through parts thinner than
    /// its reach (an ear, the wing of a nose). The base colour texture's
    /// alpha scales it per texel on an opaque material, which makes no other
    /// use of that channel; 0 is an ordinary surface.
    pub subsurface: f32,
    /// An eyeball (glTF material extras `somnium_eye`): the shading pass
    /// keeps a small wet highlight in it whatever the room's lamps are doing.
    pub eye: bool,
    /// Hair drawn as cards whose texture runs root to tip along `uv.y` (extras
    /// `somnium_hair`): the shading pass adds the highlight that runs across
    /// strands, which a card's own flat normal cannot give.
    pub hair: bool,
    /// This material is painted on **flat cut-out cards whose `uv.x` runs
    /// across the blade**, which is what `shading.wgsl`'s curved-card normal
    /// needs to be true.
    ///
    /// Never inferred, and that is the whole point. It was folded into
    /// [`Self::foliage`], which every scanned plant in the palette sets, and
    /// those are not cards: a Poly Haven grass tuft is seventeen modelled
    /// clusters sharing one *atlas*, so `uv.x` is the blade's address in the
    /// texture rather than the distance across it. Rotating the normal by that
    /// number bends neighbouring blades up to 60 degrees apart from each other
    /// — the field reads as blotches in daylight and a sheet of white sparkles
    /// at night, at every camera distance and under every sky.
    ///
    /// Nothing distinguishes the two cases from geometry alone. A crossed-quad
    /// billboard, which *is* a card, has exactly the normal spread of a modelled
    /// tuft, which is not one. So this is authored, defaults to `false`, and a
    /// card asset turns it on in the material.
    pub foliage_card: bool,
    /// Light the surface emits on its own, linear RGB (Phase 24T).
    ///
    /// Carried in the same photometric scale as everything else since 24A, so
    /// a screen or a lit sign has to be given a real luminance rather than a
    /// number that happened to look right.
    pub emissive: [f32; 3],
    /// Multiplier from `KHR_materials_emissive_strength`.
    pub emissive_intensity: f32,
    /// Texture modulating `emissive`, if the material has one.
    pub emissive_map: Option<usize>,
    /// glTF `doubleSided` — blended geometry is usually thin and needs both faces.
    pub double_sided: bool,
    /// Parallax-occlusion height (white = high), found beside the colour map
    /// as `<stem>_disp_*`. glTF has no slot for it, so like `_arm` and
    /// `_alpha` the filename is the convention that states it.
    pub height_map: Option<usize>,
    /// Relief depth in metres spanned by the height map: `<stem>_disp.json`
    /// `{"depth_m": …}` beside it, else [`DEFAULT_HEIGHT_DEPTH_M`].
    /// Negative: the material is a window onto a room that deep (interior
    /// mapping, glTF extras `somnium_interior_depth`), and no height map.
    pub height_depth: f32,
}

/// Relief assumed for a height map with no depth sidecar: brick-joint scale.
pub const DEFAULT_HEIGHT_DEPTH_M: f32 = 0.02;

/// A single mesh primitive (position + normal + UV geometry + triangle indices).
pub struct LoadedMesh {
    pub vertices: Vec<Vertex>,
    pub indices: Vec<u32>,
    /// MORROWIND-U. Per-vertex skin binding, when the primitive has `JOINTS_0`
    /// and `WEIGHTS_0`.
    ///
    /// A **parallel array rather than a wider `Vertex`**, and that is the whole
    /// design decision: `Vertex` is 32 bytes in `GeometryPool`'s shared buffer,
    /// which every pass in the renderer reads and which ray tracing reads
    /// positions straight out of (`geometry.rs:122`). Widening it to carry four
    /// joints and four weights would cost 24 bytes on **every** vertex in the
    /// world — terrain, foliage, props — to serve the handful that are skinned.
    ///
    /// `None` for the overwhelming majority of meshes, which is the point.
    pub skin: Option<somnium_anim::Skin>,
}

/// A scene node flattened to world-space. Mesh/material indices reference
/// the parallel `meshes` and `materials` vecs in `LoadedScene`.
pub struct SceneNode {
    pub name: String,
    pub mesh_index: Option<usize>,
    pub material_index: Option<usize>,
    pub transform: Mat4, // world-space (parent chain already multiplied)
}

/// The result of `load_gltf`. Everything the renderer needs to upload a scene.
#[derive(Default)]
pub struct LoadedScene {
    pub meshes: Vec<LoadedMesh>,
    pub materials: Vec<LoadedMaterial>,
    pub textures: Vec<LoadedTexture>,
    pub nodes: Vec<SceneNode>,
    /// MORROWIND-U. One per glTF `skin`, indexed by `SkeletonId`.
    ///
    /// Joints are **reordered** by `Skeleton::new` so every parent precedes its
    /// children, and every vertex joint index in `LoadedMesh::skin` has already
    /// been remapped to match. A caller never sees the authored order, which is
    /// deliberate: the invariant is worth nothing if it holds in the skeleton
    /// and not in the vertices that index it.
    pub skeletons: Vec<somnium_anim::Skeleton>,
}

// ── Public API ─────────────────────────────────────────────────────────────

/// Load a glTF 2.0 / GLB file and return a `LoadedScene`.
///
/// No `gltf::` types escape this function — callers only see Somnium types.
pub fn load_gltf(path: impl AsRef<Path>) -> Result<LoadedScene, String> {
    load_gltf_for(path, None)
}

/// [`load_gltf`] for a level that draws only `parts` of the file (uploaded-node
/// ordinals, the order of [`LoadedScene::nodes`]): only the images their
/// materials read are decoded. Every other image is a 1×1 magenta stand-in, so
/// indices stay valid and a stand-in that is ever drawn is plain to see.
/// Geometry, materials and nodes are complete either way. `None` decodes all.
///
/// Decoding was most of a level's open: the Town spent ~42 s of 46 decoding
/// every image of every bank, one at a time, including banks it draws five of
/// 172 parts from (dev record `texture_memory_2026-10-12.md`). Images now
/// decode on every core, each by `packed::image_from_source`, which decodes
/// as `gltf::import` does, so formats and errors are as before.
pub fn load_gltf_for(path: impl AsRef<Path>, parts: Option<&HashSet<usize>>) -> Result<LoadedScene, String> {
    load_gltf_parsed(path.as_ref(), parts).map(|(scene, _, _)| scene)
}

/// [`load_gltf_for`], with the parsed document and its buffers, for a caller
/// that reads more out of the same file (an animated asset's clips) and must
/// not open and decode it a second time. Files come through the packs layer,
/// so a model only a pack holds loads as a loose one does.
pub(crate) fn load_gltf_parsed(
    path: &Path,
    parts: Option<&HashSet<usize>>,
) -> Result<(LoadedScene, gltf::Document, Vec<gltf::buffer::Data>), String> {
    info!("Loading glTF: {:?}", path);

    let base_dir = path.parent().unwrap_or_else(|| Path::new("./"));
    let gltf::Gltf { document, blob } =
        packed::open_gltf(path).map_err(|e| format!("glTF import failed: {e}"))?;
    let buffers = packed::import_buffers(&document, Some(base_dir), blob)
        .map_err(|e| format!("glTF import failed: {e}"))?;
    let wanted = parts.map(|parts| images_for_parts(&document, parts));

    let mut scene = LoadedScene::default();

    // 1. Textures → RGBA8 -----------------------------------------------
    scene.textures = decode_images(&document, base_dir, &buffers, wanted.as_ref())?;

    // 1b. Sidecar alpha masks -------------------------------------------
    let masked = attach_sidecar_alpha(&document, base_dir, &mut scene.textures, wanted.as_ref());

    // Images whose filename marks them as ARM-packed (AO / Roughness / Metallic).
    let arm_packed: std::collections::HashSet<usize> = document
        .images()
        .filter(|img| match img.source() {
            gltf::image::Source::Uri { uri, .. } => uri.contains("_arm"),
            _ => false,
        })
        .map(|img| img.index())
        .collect();

    // 2. Materials -------------------------------------------------------
    for mat in document.materials() {
        let pbr = mat.pbr_metallic_roughness();
        scene.materials.push(LoadedMaterial {
            name: mat.name().unwrap_or("Material").to_string(),
            base_color: pbr.base_color_factor(),
            roughness: pbr.roughness_factor(),
            metallic: pbr.metallic_factor(),
            alpha_mode: match mat.alpha_mode() {
                gltf::material::AlphaMode::Opaque => AlphaMode::Opaque,
                gltf::material::AlphaMode::Mask => AlphaMode::Mask,
                gltf::material::AlphaMode::Blend => AlphaMode::Blend,
            },
            alpha_cutoff: mat.alpha_cutoff().unwrap_or(0.5),
            transmission: mat.transmission().map_or(0.0, |t| t.transmission_factor()),
            // Set below, where the sidecar cutout mask identifies vegetation.
            foliage: false,
            weathering: material_extra(&mat, "somnium_weathering"),
            detile: material_extra(&mat, "somnium_detile") > 0.5,
            wind_bend: material_extra(&mat, "somnium_wind_bend"),
            wind_flutter: material_extra(&mat, "somnium_wind_flutter"),
            subsurface: material_extra(&mat, "somnium_subsurface"),
            eye: material_extra(&mat, "somnium_eye") > 0.5,
            hair: material_extra(&mat, "somnium_hair") > 0.5,
            // Authored only: see the field's own note on why no import can
            // honestly infer it.
            foliage_card: false,
            emissive: mat.emissive_factor(),
            emissive_intensity: mat.emissive_strength().unwrap_or(1.0),
            emissive_map: mat.emissive_texture().map(|t| t.texture().source().index()),
            double_sided: mat.double_sided(),
            height_map: None,
            height_depth: -interior_depth(&mat),
            albedo_map: pbr
                .base_color_texture()
                .map(|t| t.texture().source().index()),
            occlusion_map: mat
                .occlusion_texture()
                .map(|t| t.texture().source().index()),
            normal_map: mat.normal_texture().map(|t| t.texture().source().index()),
            normal_scale: mat.normal_texture().map_or(1.0, |t| t.scale()),
            metallic_roughness_map: pbr
                .metallic_roughness_texture()
                .map(|t| t.texture().source().index()),
        });
    }
    // ARM-packed textures carry occlusion in red, but glTF has no way to say
    // so: exporters that pack this way (Poly Haven's among them) simply leave
    // `occlusionTexture` unset and the AO channel goes unused. The `_arm`
    // filename is the convention that states the packing, so honour it — and
    // only it, because the spec leaves a plain metallic-roughness map's red
    // channel undefined and reading that would darken models to black.
    for m in &mut scene.materials {
        if m.occlusion_map.is_none()
            && m.metallic_roughness_map
                .is_some_and(|i| arm_packed.contains(&i))
        {
            m.occlusion_map = m.metallic_roughness_map;
        }
    }

    attach_sidecar_height(&document, base_dir, &mut scene, wanted.as_ref());

    // A sidecar mask means the albedo is a cutout atlas, so the material has
    // to be alpha-tested even though the glTF called it opaque.
    for m in &mut scene.materials {
        if m.albedo_map.is_some_and(|i| masked.contains(&i)) && m.alpha_mode == AlphaMode::Opaque {
            m.alpha_mode = AlphaMode::Mask;
            // Foliage masks are near-binary; cutting at the midpoint keeps
            // blade edges crisp without eroding thin tips.
            m.alpha_cutoff = 0.5;
            m.double_sided = true;
            m.foliage = true;
            // A sidecar cutout mask means foliage: thin, and translucent.
            // The glTF carries no transmission factor for these assets, and
            // inferring it from the same convention is better than leaving
            // every leaf opaque.
            if m.transmission <= 0.0 {
                m.transmission = 0.5;
            }
        }
    }

    // Ensure there is always at least a default material at index 0.
    if scene.materials.is_empty() {
        scene.materials.push(LoadedMaterial {
            name: "Material".to_string(),
            base_color: [1.0, 1.0, 1.0, 1.0],
            roughness: 0.5,
            metallic: 0.0,
            albedo_map: None,
            occlusion_map: None,
            normal_map: None,
            normal_scale: 1.0,
            metallic_roughness_map: None,
            alpha_mode: AlphaMode::Opaque,
            alpha_cutoff: 0.5,
            transmission: 0.0,
            foliage: false,
            weathering: 0.0,
            detile: false,
            wind_bend: 0.0,
            wind_flutter: 0.0,
            subsurface: 0.0,
            eye: false,
            hair: false,
            foliage_card: false,
            emissive: [0.0; 3],
            emissive_intensity: 1.0,
            emissive_map: None,
            double_sided: false,
            height_map: None,
            height_depth: 0.0,
        });
    }

    // 2.5. Skins (MORROWIND-U) -------------------------------------------
    //
    // Before meshes, because a primitive's `JOINTS_0` indices refer to the
    // *authored* joint order and `Skeleton::new` reorders. The remap has to
    // exist before a vertex is read, or the invariant holds in the skeleton and
    // not in the thing that indexes it.
    //
    // glTF has no way to say which skin a *primitive* uses — a skin is on a
    // node. Somnium's `LoadedMesh` is per-primitive, so the association is made
    // in the node walk below and a primitive reachable from two nodes with
    // different skins takes the first, which is a case no exporter produces and
    // which would be ambiguous if one did.
    let mut joint_remaps: Vec<Vec<u16>> = Vec::new();
    for skin in document.skins() {
        let reader = skin.reader(|buf| Some(&buffers[buf.index()]));
        let joints: Vec<gltf::Node> = skin.joints().collect();

        // glTF gives a joint's parent implicitly, through the node hierarchy.
        // Invert it: a child's index in `joints` maps back to whichever joint
        // lists it as a child.
        let node_to_joint: HashMap<usize, u16> = joints
            .iter()
            .enumerate()
            .map(|(index, node)| (node.index(), index as u16))
            .collect();
        let mut parents = vec![somnium_anim::NO_PARENT; joints.len()];
        for (index, node) in joints.iter().enumerate() {
            for child in node.children() {
                if let Some(&child_joint) = node_to_joint.get(&child.index()) {
                    parents[child_joint as usize] = index as u16;
                }
            }
        }

        let inverse_bind: Vec<Mat4> = match reader.read_inverse_bind_matrices() {
            Some(matrices) => matrices.map(|m| Mat4::from_cols_array_2d(&m)).collect(),
            // The spec says an absent accessor means identity for every joint,
            // which is a skeleton already at its bind pose.
            None => vec![Mat4::IDENTITY; joints.len()],
        };

        let rest: Vec<somnium_anim::Transform> = joints
            .iter()
            .map(|node| {
                let (translation, rotation, scale) = node.transform().decomposed();
                somnium_anim::Transform {
                    translation: Vec3::from(translation),
                    rotation: glam::Quat::from_array(rotation),
                    scale: Vec3::from(scale),
                }
            })
            .collect();

        let names: Vec<String> = joints
            .iter()
            .enumerate()
            .map(|(index, node)| {
                node.name().unwrap_or("joint").to_string()
                    + &{
                        // Names are not unique in glTF and `Skeleton::find` is by name,
                        // so a duplicate would make lookup silently pick the first.
                        // Suffixing only on collision would be prettier and would also
                        // make the name depend on file order; suffixing never is worse.
                        // This is the compromise: index-suffixed, always, and stated.
                        format!("#{index}")
                    }
            })
            .collect();

        let id = somnium_anim::SkeletonId(scene.skeletons.len() as u32);
        match somnium_anim::Skeleton::new(id, names, parents, inverse_bind, rest) {
            Some((skeleton, remap)) => {
                scene.skeletons.push(skeleton);
                joint_remaps.push(remap);
            }
            None => {
                return Err(format!(
                    "Skin '{}' has a malformed joint hierarchy (a cycle, or a parent out of range)",
                    skin.name().unwrap_or("?")
                ));
            }
        }
    }

    // Which skin each mesh is used with, from the node hierarchy.
    let mut mesh_skin: HashMap<usize, usize> = HashMap::new();
    for node in document.nodes() {
        if let (Some(mesh), Some(skin)) = (node.mesh(), node.skin()) {
            mesh_skin.entry(mesh.index()).or_insert(skin.index());
        }
    }

    // 3. Meshes (one LoadedMesh per glTF primitive) ----------------------
    // Map (mesh_index, prim_index) → index into scene.meshes
    let mut prim_to_loaded: HashMap<(usize, usize), usize> = HashMap::new();

    for mesh in document.meshes() {
        let prim_count = mesh.primitives().count();
        for (prim_idx, primitive) in mesh.primitives().enumerate() {
            let reader = primitive.reader(|buf| Some(&buffers[buf.index()]));

            let positions: Vec<[f32; 3]> = reader
                .read_positions()
                .ok_or_else(|| {
                    format!(
                        "Mesh '{}' primitive {prim_idx}: no POSITION attribute",
                        mesh.name().unwrap_or("?")
                    )
                })?
                .collect();

            let normals: Option<Vec<[f32; 3]>> = reader.read_normals().map(|n| n.collect());
            let uvs: Option<Vec<[f32; 2]>> =
                reader.read_tex_coords(0).map(|u| u.into_f32().collect());

            let mut vertices: Vec<Vertex> = positions
                .iter()
                .enumerate()
                .map(|(i, &pos)| Vertex {
                    position: pos,
                    normal: normals
                        .as_ref()
                        .and_then(|n| n.get(i).copied())
                        .unwrap_or([0.0, 1.0, 0.0]),
                    uv: uvs
                        .as_ref()
                        .and_then(|u| u.get(i).copied())
                        .unwrap_or([0.0, 0.0]),
                })
                .collect();

            let indices: Vec<u32> = reader
                .read_indices()
                .ok_or_else(|| {
                    format!(
                        "Mesh '{}' primitive {prim_idx}: no index buffer",
                        mesh.name().unwrap_or("?")
                    )
                })?
                .into_u32()
                .collect();

            if normals.is_none() {
                generate_flat_normals(&mut vertices, &indices);
            }

            // MORROWIND-U. Skin binding, if this primitive has one *and* the
            // mesh is used by a node with a skin. Both halves are required:
            // JOINTS_0 without a skin is data with nothing to index into.
            let skin = mesh_skin.get(&mesh.index()).and_then(|&skin_index| {
                let remap = joint_remaps.get(skin_index)?;
                let joints: Vec<[u16; 4]> = reader.read_joints(0)?.into_u16().collect();
                let weights: Vec<[f32; 4]> = reader.read_weights(0)?.into_f32().collect();
                let bindings = (0..vertices.len())
                    .map(|i| {
                        let (Some(j), Some(w)) = (joints.get(i), weights.get(i)) else {
                            // A vertex past the end of either accessor. Bound to
                            // the root rather than to nothing, per
                            // `SkinBinding::UNSKINNED`: zero weights put the
                            // vertex at the origin and read as a spike.
                            return somnium_anim::SkinBinding::UNSKINNED;
                        };
                        let influences: Vec<(u16, f32)> = (0..4)
                            .filter_map(|k| {
                                let authored = j[k] as usize;
                                // A joint index past the skeleton is a broken
                                // file; dropping the influence is better than
                                // reading past the palette on the GPU.
                                remap.get(authored).map(|&mapped| (mapped, w[k]))
                            })
                            .collect();
                        somnium_anim::SkinBinding::from_influences(&influences)
                    })
                    .collect();
                Some(somnium_anim::Skin {
                    skeleton: somnium_anim::SkeletonId(skin_index as u32),
                    bindings,
                })
            });

            let loaded_idx = scene.meshes.len();
            prim_to_loaded.insert((mesh.index(), prim_idx), loaded_idx);

            let _ = prim_count; // used above for naming
            scene.meshes.push(LoadedMesh {
                vertices,
                indices,
                skin,
            });
        }
    }

    // 4. Scene graph → flat world-space nodes ----------------------------
    let gltf_scene = document
        .default_scene()
        .or_else(|| document.scenes().next());
    match gltf_scene {
        Some(s) => {
            for root in s.nodes() {
                collect_nodes(&root, Mat4::IDENTITY, &prim_to_loaded, &mut scene.nodes);
            }
        }
        None => warn!("glTF file has no scenes; no nodes spawned"),
    }

    info!(
        "glTF loaded: {} meshes, {} materials, {} textures, {} nodes",
        scene.meshes.len(),
        scene.materials.len(),
        scene.textures.len(),
        scene.nodes.len(),
    );
    Ok((scene, document, buffers))
}

// ── Internal helpers ───────────────────────────────────────────────────────

fn collect_nodes(
    node: &gltf::Node,
    parent_xform: Mat4,
    prim_to_loaded: &HashMap<(usize, usize), usize>,
    out: &mut Vec<SceneNode>,
) {
    let local = Mat4::from_cols_array_2d(&node.transform().matrix());
    let world = parent_xform * local;
    let node_name = node.name().unwrap_or("Node").to_string();

    if let Some(mesh) = node.mesh() {
        let prim_count = mesh.primitives().count();
        for (prim_idx, primitive) in mesh.primitives().enumerate() {
            let mesh_index = prim_to_loaded.get(&(mesh.index(), prim_idx)).copied();
            let material_index = primitive.material().index();
            let name = if prim_count == 1 {
                node_name.clone()
            } else {
                format!("{node_name}_{prim_idx}")
            };
            out.push(SceneNode {
                name,
                mesh_index,
                material_index,
                transform: world,
            });
        }
    }

    for child in node.children() {
        collect_nodes(&child, world, prim_to_loaded, out);
    }
}

/// Fold sibling `*_alpha_*` masks into their albedo texture's alpha channel.
///
/// Poly Haven (and most scanned-foliage libraries) ship vegetation as cutout
/// cards: the diffuse atlas holds blade or leaf shapes on a black background,
/// and the shape itself lives in a *separate* alpha map. Their glTF export
/// references only diffuse/normal/ARM, so a loader that trusts the glTF renders
/// the black background as if it were the plant — which reads as dark, blue-ish
/// blobs once ambient light is the only thing left to reflect.
///
/// The pairing is by filename: `X_diff_2k.jpg` takes its mask from
/// `X_alpha_2k.png`. That is a convention rather than a standard, so a missing
/// or unreadable sidecar is not an error — the texture is simply left alone.
///
/// Returns the set of texture indices that gained a mask, so callers can switch
/// the corresponding materials to alpha testing.
fn attach_sidecar_alpha(
    document: &gltf::Document,
    base_dir: &Path,
    textures: &mut [LoadedTexture],
    wanted: Option<&HashSet<usize>>,
) -> std::collections::HashSet<usize> {
    let mut masked = std::collections::HashSet::new();

    for image in document.images() {
        if wanted.is_some_and(|wanted| !wanted.contains(&image.index())) {
            continue; // not decoded: its stand-in has no albedo to mask
        }
        let gltf::image::Source::Uri { uri, .. } = image.source() else {
            continue; // embedded texture: no sidecar to find
        };
        let Some(mask_path) = sidecar_alpha_path(base_dir, uri) else {
            continue;
        };
        let Some(tex) = textures.get_mut(image.index()) else {
            continue;
        };

        let mask = match packed::open_image(&mask_path) {
            Ok(m) => m.into_luma8(),
            Err(e) => {
                warn!("Alpha sidecar {mask_path:?} failed to decode: {e}");
                continue;
            }
        };
        if mask.width() != tex.width || mask.height() != tex.height {
            warn!(
                "Alpha sidecar {:?} is {}x{} but its albedo is {}x{}; skipping",
                mask_path,
                mask.width(),
                mask.height(),
                tex.width,
                tex.height,
            );
            continue;
        }

        for (texel, m) in tex.data.chunks_exact_mut(4).zip(mask.pixels()) {
            texel[3] = m.0[0];
        }
        masked.insert(image.index());
        info!(
            "Applied alpha sidecar {:?}",
            mask_path.file_name().unwrap_or_default()
        );
    }

    masked
}

/// Give each material whose colour map is `<stem>_diff_*` the height map
/// `<stem>_disp_*` beside it, decoded as linear grey into the red channel.
fn attach_sidecar_height(document: &gltf::Document, base_dir: &Path, scene: &mut LoadedScene,
    wanted: Option<&HashSet<usize>>)
{
    let mut loaded: HashMap<usize, (usize, f32)> = HashMap::new();
    for m in &mut scene.materials {
        let Some(albedo) = m.albedo_map else { continue };
        if wanted.is_some_and(|wanted| !wanted.contains(&albedo)) {
            continue; // a material no drawn part uses
        }
        if m.height_depth < 0.0 {
            continue; // a window onto a room: its depth is the room's, not a relief
        }
        if let Some(&(index, depth)) = loaded.get(&albedo) {
            m.height_map = Some(index);
            m.height_depth = depth;
            continue;
        }
        let Some(image) = document.images().nth(albedo) else { continue };
        let gltf::image::Source::Uri { uri, .. } = image.source() else { continue };
        let Some((path, depth)) = sidecar_height_path(base_dir, uri) else { continue };
        let grey = match packed::open_image(&path) {
            Ok(img) => img.into_luma8(),
            Err(e) => {
                warn!("Height sidecar {path:?} failed to decode: {e}");
                continue;
            }
        };
        let (width, height) = grey.dimensions();
        let data = grey.pixels().flat_map(|p| [p.0[0], p.0[0], p.0[0], 255]).collect();
        scene.textures.push(LoadedTexture { data, width, height });
        let index = scene.textures.len() - 1;
        loaded.insert(albedo, (index, depth));
        m.height_map = Some(index);
        m.height_depth = depth;
    }
}

/// `<dir>/<stem>_disp_*` beside `<stem>_diff_*`, and its depth in metres.
fn sidecar_height_path(base_dir: &Path, uri: &str) -> Option<(std::path::PathBuf, f32)> {
    let uri = uri.replace("%20", " ");
    let (dir, file) = match uri.rsplit_once('/') {
        Some((d, f)) => (base_dir.join(d), f.to_string()),
        None => (base_dir.to_path_buf(), uri.clone()),
    };
    let (stem, _) = file.split_once("_diff")?;
    let prefix = format!("{stem}_disp_");
    // The first match in NTFS's listing order (names compared in upper case), which is the one the loose folder gave;
    // a folder in a pack lists in another order.
    let path = somnium_vfs::read_dir(&dir)
        .ok()?
        .into_iter()
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&prefix) && (n.ends_with(".png") || n.ends_with(".jpg")))
        })
        .min_by_key(|p| p.file_name().map(|n| n.to_string_lossy().to_uppercase()))?;
    // The depth note is optional, so it is asked for before it is read: a height map without one is not a file the
    // packs left out.
    let note = dir.join(format!("{stem}_disp.json"));
    let depth = somnium_vfs::is_file(&note)
        .then(|| somnium_vfs::read_to_string(&note).ok())
        .flatten()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|v| v.get("depth_m").and_then(serde_json::Value::as_f64))
        .map_or(DEFAULT_HEIGHT_DEPTH_M, |d| d as f32);
    Some((path, depth))
}

/// Resolve `<dir>/<stem-with-_diff_-swapped-for-_alpha_>.png`, if it exists.
///
/// Split on `_diff` rather than the whole `_diff_2k` so the same rule survives
/// other resolutions (`_diff_4k`, `_diff_1k`) and suffixed variants.
fn sidecar_alpha_path(base_dir: &Path, uri: &str) -> Option<std::path::PathBuf> {
    // glTF URIs are percent-encoded and always use forward slashes.
    let uri = uri.replace("%20", " ");
    let (dir, file) = match uri.rsplit_once('/') {
        Some((d, f)) => (base_dir.join(d), f.to_string()),
        None => (base_dir.to_path_buf(), uri.clone()),
    };
    let (before, after) = file.split_once("_diff")?;
    let after = after.rsplit_once('.').map_or("", |(stem, _)| stem);
    let candidate = dir.join(format!("{before}_alpha{after}.png"));
    somnium_vfs::exists(&candidate).then_some(candidate)
}

/// The images the materials of `parts` read. Ordinals count primitives in
/// [`collect_nodes`]' walk (default scene, depth first), which is what
/// `ImportedMesh.node` and [`LoadedScene::nodes`] number.
fn images_for_parts(document: &gltf::Document, parts: &HashSet<usize>) -> HashSet<usize> {
    fn walk(node: &gltf::Node, ordinal: &mut usize, parts: &HashSet<usize>, materials: &mut HashSet<usize>) {
        if let Some(mesh) = node.mesh() {
            for primitive in mesh.primitives() {
                if parts.contains(ordinal) {
                    materials.extend(primitive.material().index());
                }
                *ordinal += 1;
            }
        }
        for child in node.children() {
            walk(&child, ordinal, parts, materials);
        }
    }
    let mut materials = HashSet::new();
    let mut ordinal = 0;
    if let Some(scene) = document.default_scene().or_else(|| document.scenes().next()) {
        for root in scene.nodes() {
            walk(&root, &mut ordinal, parts, &mut materials);
        }
    }
    let mut images = HashSet::new();
    for material in document.materials().filter(|m| m.index().is_some_and(|i| materials.contains(&i))) {
        let pbr = material.pbr_metallic_roughness();
        let textures = [
            pbr.base_color_texture().map(|t| t.texture()),
            pbr.metallic_roughness_texture().map(|t| t.texture()),
            material.normal_texture().map(|t| t.texture()),
            material.occlusion_texture().map(|t| t.texture()),
            material.emissive_texture().map(|t| t.texture()),
        ];
        images.extend(textures.into_iter().flatten().map(|t| t.source().index()));
    }
    images
}

/// One uploaded part of a glTF, as the editor names it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GltfPart {
    /// The node's name.
    pub node: String,
    /// The mesh's name.
    pub mesh: String,
    /// The material's name.
    pub material: String,
    /// The image files (or embedded image names) the material reads.
    pub images: Vec<String>,
}

/// What each uploaded part of a glTF is, in `ImportedMesh.node` order. Reads the JSON only (a `.glb`'s first chunk),
/// never geometry or pixels, so asking about a 400 MB bank costs one JSON parse.
///
/// # Errors
/// The file cannot be read or is not glTF.
pub fn describe_gltf_parts(path: &Path) -> Result<Vec<GltfPart>, String> {
    use std::io::Read;
    let fail = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let mut file = somnium_vfs::open(path).map_err(|e| fail(&e))?;
    let mut bytes = Vec::new();
    let mut header = [0u8; 20];
    if file.read_exact(&mut header).is_ok() && &header[..4] == b"glTF" {
        let length = u32::from_le_bytes([header[12], header[13], header[14], header[15]]) as usize;
        bytes.resize(length, 0);
        file.read_exact(&mut bytes).map_err(|e| fail(&e))?;
    } else {
        bytes = somnium_vfs::read(path).map_err(|e| fail(&e))?;
    }
    let gltf::Gltf { document, .. } = gltf::Gltf::from_slice(&bytes).map_err(|e| fail(&e))?;
    fn image(texture: Option<gltf::Texture>) -> Option<String> {
        let source = texture?.source();
        Some(match source.source() {
            gltf::image::Source::Uri { uri, .. } => uri.to_owned(),
            gltf::image::Source::View { .. } => {
                source.name().map_or_else(|| format!("embedded image {}", source.index()), str::to_owned)
            }
        })
    }
    fn walk(node: &gltf::Node, parts: &mut Vec<GltfPart>) {
        if let Some(mesh) = node.mesh() {
            for primitive in mesh.primitives() {
                let material = primitive.material();
                let pbr = material.pbr_metallic_roughness();
                let images = [
                    image(pbr.base_color_texture().map(|t| t.texture())),
                    image(material.normal_texture().map(|t| t.texture())),
                    image(pbr.metallic_roughness_texture().map(|t| t.texture())),
                    image(material.occlusion_texture().map(|t| t.texture())),
                    image(material.emissive_texture().map(|t| t.texture())),
                ];
                let mut seen = Vec::new();
                for name in images.into_iter().flatten() {
                    if !seen.contains(&name) {
                        seen.push(name);
                    }
                }
                parts.push(GltfPart {
                    node: node.name().unwrap_or_default().to_owned(),
                    mesh: mesh.name().unwrap_or_default().to_owned(),
                    material: material.name().unwrap_or("(default material)").to_owned(),
                    images: seen,
                });
            }
        }
        for child in node.children() {
            walk(&child, parts);
        }
    }
    let mut parts = Vec::new();
    if let Some(scene) = document.default_scene().or_else(|| document.scenes().next()) {
        for root in scene.nodes() {
            walk(&root, &mut parts);
        }
    }
    Ok(parts)
}

/// Every image the document holds, decoded on all cores (only `wanted`, if
/// given; the rest are 1×1 magenta stand-ins). The first failure fails the
/// file, as `gltf::import` did.
fn decode_images(
    document: &gltf::Document,
    base_dir: &Path,
    buffers: &[gltf::buffer::Data],
    wanted: Option<&HashSet<usize>>,
) -> Result<Vec<LoadedTexture>, String> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let images: Vec<gltf::Image> = document.images().collect();
    let todo: Vec<usize> = (0..images.len()).filter(|i| wanted.is_none_or(|w| w.contains(i))).collect();
    let next = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get()).min(todo.len()).max(1);
    let decoded: Vec<(usize, Result<LoadedTexture, String>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    while let Some(&index) = todo.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let texture = packed::image_from_source(images[index].source(), Some(base_dir), buffers)
                            .map(|data| decode_to_rgba8(&data))
                            .map_err(|e| format!("glTF import failed: image {index}: {e}"));
                        done.push((index, texture));
                    }
                    done
                })
            })
            .collect();
        handles.into_iter().flat_map(|h| h.join().expect("image decode thread panicked")).collect()
    });
    let mut decoded = decoded;
    decoded.sort_by_key(|(index, _)| *index); // the same first error every time
    let mut textures: Vec<LoadedTexture> = (0..images.len())
        .map(|_| LoadedTexture { data: vec![255, 0, 255, 255], width: 1, height: 1 })
        .collect();
    for (index, texture) in decoded {
        textures[index] = texture?;
    }
    Ok(textures)
}

/// Convert any gltf image format to tightly-packed RGBA8.
fn decode_to_rgba8(data: &gltf::image::Data) -> LoadedTexture {
    use gltf::image::Format;
    let rgba: Vec<u8> = match data.format {
        Format::R8G8B8A8 => data.pixels.clone(),
        Format::R8G8B8 => data
            .pixels
            .chunks_exact(3)
            .flat_map(|rgb| [rgb[0], rgb[1], rgb[2], 255])
            .collect(),
        Format::R8 => data.pixels.iter().flat_map(|&r| [r, r, r, 255]).collect(),
        Format::R8G8 => data
            .pixels
            .chunks_exact(2)
            .flat_map(|rg| [rg[0], rg[1], 0, 255])
            .collect(),
        _ => {
            warn!(
                "Unsupported texture format {:?}; using magenta placeholder",
                data.format
            );
            [255u8, 0, 255, 255]
                .iter()
                .cycle()
                .take((data.width * data.height * 4) as usize)
                .copied()
                .collect()
        }
    };
    LoadedTexture {
        data: rgba,
        width: data.width,
        height: data.height,
    }
}

// ── Phase 11.5D-2: Procedural Mesh Generation ─────────────────────────────

/// Generate a unit cube (1×1×1) centred at the origin with proper normals and UVs.
pub fn generate_cube(size: f32) -> (Vec<Vertex>, Vec<u32>) {
    let h = size * 0.5;
    #[rustfmt::skip]
    let vertices = vec![
        // Front (+Z)
        Vertex { position: [-h, -h,  h], normal: [0.0, 0.0, 1.0], uv: [0.0, 1.0] },
        Vertex { position: [ h, -h,  h], normal: [0.0, 0.0, 1.0], uv: [1.0, 1.0] },
        Vertex { position: [ h,  h,  h], normal: [0.0, 0.0, 1.0], uv: [1.0, 0.0] },
        Vertex { position: [-h,  h,  h], normal: [0.0, 0.0, 1.0], uv: [0.0, 0.0] },
        // Back (−Z)
        Vertex { position: [-h, -h, -h], normal: [0.0, 0.0,-1.0], uv: [1.0, 1.0] },
        Vertex { position: [-h,  h, -h], normal: [0.0, 0.0,-1.0], uv: [1.0, 0.0] },
        Vertex { position: [ h,  h, -h], normal: [0.0, 0.0,-1.0], uv: [0.0, 0.0] },
        Vertex { position: [ h, -h, -h], normal: [0.0, 0.0,-1.0], uv: [0.0, 1.0] },
        // Top (+Y)
        Vertex { position: [-h,  h, -h], normal: [0.0, 1.0, 0.0], uv: [0.0, 1.0] },
        Vertex { position: [-h,  h,  h], normal: [0.0, 1.0, 0.0], uv: [1.0, 1.0] },
        Vertex { position: [ h,  h,  h], normal: [0.0, 1.0, 0.0], uv: [1.0, 0.0] },
        Vertex { position: [ h,  h, -h], normal: [0.0, 1.0, 0.0], uv: [0.0, 0.0] },
        // Bottom (−Y)
        Vertex { position: [-h, -h, -h], normal: [0.0,-1.0, 0.0], uv: [1.0, 1.0] },
        Vertex { position: [ h, -h, -h], normal: [0.0,-1.0, 0.0], uv: [1.0, 0.0] },
        Vertex { position: [ h, -h,  h], normal: [0.0,-1.0, 0.0], uv: [0.0, 0.0] },
        Vertex { position: [-h, -h,  h], normal: [0.0,-1.0, 0.0], uv: [0.0, 1.0] },
        // Right (+X)
        Vertex { position: [ h, -h, -h], normal: [1.0, 0.0, 0.0], uv: [0.0, 1.0] },
        Vertex { position: [ h,  h, -h], normal: [1.0, 0.0, 0.0], uv: [1.0, 1.0] },
        Vertex { position: [ h,  h,  h], normal: [1.0, 0.0, 0.0], uv: [1.0, 0.0] },
        Vertex { position: [ h, -h,  h], normal: [1.0, 0.0, 0.0], uv: [0.0, 0.0] },
        // Left (−X)
        Vertex { position: [-h, -h, -h], normal: [-1.0, 0.0, 0.0], uv: [1.0, 1.0] },
        Vertex { position: [-h, -h,  h], normal: [-1.0, 0.0, 0.0], uv: [1.0, 0.0] },
        Vertex { position: [-h,  h,  h], normal: [-1.0, 0.0, 0.0], uv: [0.0, 0.0] },
        Vertex { position: [-h,  h, -h], normal: [-1.0, 0.0, 0.0], uv: [0.0, 1.0] },
    ];
    let indices = vec![
        0, 1, 2, 2, 3, 0, 4, 5, 6, 6, 7, 4, 8, 9, 10, 10, 11, 8, 12, 13, 14, 14, 15, 12, 16, 17,
        18, 18, 19, 16, 20, 21, 22, 22, 23, 20,
    ];
    (vertices, indices)
}

/// Generate a UV sphere with `segments` longitudinal slices and `rings` latitudinal bands.
pub fn generate_sphere(radius: f32, segments: u32, rings: u32) -> (Vec<Vertex>, Vec<u32>) {
    let segments = segments.max(3);
    let rings = rings.max(2);
    let mut vertices = Vec::new();
    let mut indices = Vec::new();

    for ring in 0..=rings {
        let phi = std::f32::consts::PI * ring as f32 / rings as f32;
        let sin_phi = phi.sin();
        let cos_phi = phi.cos();
        for seg in 0..=segments {
            let theta = 2.0 * std::f32::consts::PI * seg as f32 / segments as f32;
            let sin_t = theta.sin();
            let cos_t = theta.cos();
            let nx = sin_phi * cos_t;
            let ny = cos_phi;
            let nz = sin_phi * sin_t;
            vertices.push(Vertex {
                position: [nx * radius, ny * radius, nz * radius],
                normal: [nx, ny, nz],
                uv: [seg as f32 / segments as f32, ring as f32 / rings as f32],
            });
        }
    }

    for ring in 0..rings {
        for seg in 0..segments {
            let cur = ring * (segments + 1) + seg;
            let nxt = cur + segments + 1;
            indices.extend_from_slice(&[cur, nxt, cur + 1, cur + 1, nxt, nxt + 1]);
        }
    }
    (vertices, indices)
}

/// Generate a flat XZ plane centred at the origin with optional subdivisions.
pub fn generate_plane(size: f32, subdivisions: u32) -> (Vec<Vertex>, Vec<u32>) {
    let divs = subdivisions.max(1);
    let h = size * 0.5;
    let step = size / divs as f32;
    let mut vertices = Vec::new();
    let mut indices = Vec::new();

    for iz in 0..=divs {
        for ix in 0..=divs {
            let x = -h + ix as f32 * step;
            let z = -h + iz as f32 * step;
            vertices.push(Vertex {
                position: [x, 0.0, z],
                normal: [0.0, 1.0, 0.0],
                uv: [ix as f32 / divs as f32, iz as f32 / divs as f32],
            });
        }
    }

    let row = divs + 1;
    for iz in 0..divs {
        for ix in 0..divs {
            let base = iz * row + ix;
            indices.extend_from_slice(&[
                base,
                base + row,
                base + 1,
                base + 1,
                base + row,
                base + row + 1,
            ]);
        }
    }
    (vertices, indices)
}

/// Generate a capped cylinder with `segments` slices.
pub fn generate_cylinder(radius: f32, height: f32, segments: u32) -> (Vec<Vertex>, Vec<u32>) {
    let segments = segments.max(3);
    let mut vertices = Vec::new();
    let mut indices: Vec<u32> = Vec::new();
    let h = height * 0.5;

    // Side wall
    let side_base = vertices.len() as u32;
    for seg in 0..=segments {
        let theta = 2.0 * std::f32::consts::PI * seg as f32 / segments as f32;
        let c = theta.cos();
        let s = theta.sin();
        let u = seg as f32 / segments as f32;
        vertices.push(Vertex {
            position: [c * radius, -h, s * radius],
            normal: [c, 0.0, s],
            uv: [u, 1.0],
        });
        vertices.push(Vertex {
            position: [c * radius, h, s * radius],
            normal: [c, 0.0, s],
            uv: [u, 0.0],
        });
    }
    for seg in 0..segments {
        let b = side_base + seg * 2;
        indices.extend_from_slice(&[b, b + 1, b + 2, b + 2, b + 1, b + 3]);
    }

    // Top cap
    let top_centre = vertices.len() as u32;
    vertices.push(Vertex {
        position: [0.0, h, 0.0],
        normal: [0.0, 1.0, 0.0],
        uv: [0.5, 0.5],
    });
    let top_ring_start = vertices.len() as u32;
    for seg in 0..segments {
        let theta = 2.0 * std::f32::consts::PI * seg as f32 / segments as f32;
        let c = theta.cos();
        let s = theta.sin();
        vertices.push(Vertex {
            position: [c * radius, h, s * radius],
            normal: [0.0, 1.0, 0.0],
            uv: [c * 0.5 + 0.5, s * 0.5 + 0.5],
        });
    }
    for seg in 0..segments {
        let a = top_ring_start + seg;
        let b = top_ring_start + (seg + 1) % segments;
        indices.extend_from_slice(&[top_centre, b, a]);
    }

    // Bottom cap
    let bot_centre = vertices.len() as u32;
    vertices.push(Vertex {
        position: [0.0, -h, 0.0],
        normal: [0.0, -1.0, 0.0],
        uv: [0.5, 0.5],
    });
    let bot_ring_start = vertices.len() as u32;
    for seg in 0..segments {
        let theta = 2.0 * std::f32::consts::PI * seg as f32 / segments as f32;
        let c = theta.cos();
        let s = theta.sin();
        vertices.push(Vertex {
            position: [c * radius, -h, s * radius],
            normal: [0.0, -1.0, 0.0],
            uv: [c * 0.5 + 0.5, s * 0.5 + 0.5],
        });
    }
    for seg in 0..segments {
        let a = bot_ring_start + seg;
        let b = bot_ring_start + (seg + 1) % segments;
        indices.extend_from_slice(&[bot_centre, a, b]);
    }

    (vertices, indices)
}

/// Generate per-face (flat) normals for a mesh that has no normal attribute.
fn generate_flat_normals(vertices: &mut [Vertex], indices: &[u32]) {
    for tri in indices.chunks_exact(3) {
        let i0 = tri[0] as usize;
        let i1 = tri[1] as usize;
        let i2 = tri[2] as usize;
        let p0 = Vec3::from(vertices[i0].position);
        let p1 = Vec3::from(vertices[i1].position);
        let p2 = Vec3::from(vertices[i2].position);
        let n = (p1 - p0).cross(p2 - p0).normalize_or_zero().to_array();
        vertices[i0].normal = n;
        vertices[i1].normal = n;
        vertices[i2].normal = n;
    }
}

/// A grass/shrub tuft: `blades` tapered three-sided spikes fanning out from a
/// common base (Phase 17A).
///
/// Solid geometry rather than the usual alpha-tested crossed billboards,
/// because the visibility pass culls back faces — a flat quad would vanish from
/// one side — and the engine imports `alphaMode: MASK` without cutting it out
/// in the shader yet. A three-sided prism reads as a blade from every angle and
/// needs no alpha at all.
///
/// Unit-sized: roughly 1 unit tall and 0.6 wide, so instance scale is the only
/// size control.
pub fn generate_foliage_tuft(blades: u32, seed: u32) -> (Vec<Vertex>, Vec<u32>) {
    let blades = blades.clamp(1, 32);
    let mut vertices = Vec::new();
    let mut indices: Vec<u32> = Vec::new();

    // Cheap deterministic jitter so the blades of one tuft differ from each
    // other; the caller varies `seed` only if it wants a second tuft variant.
    let rand = |n: u32| {
        let mut h = n.wrapping_mul(0x9E37_79B9) ^ seed.wrapping_mul(0x85EB_CA6B);
        h ^= h >> 15;
        h = h.wrapping_mul(0x2545_F491);
        h ^= h >> 13;
        (h >> 8) as f32 / 16_777_216.0
    };

    for b in 0..blades {
        // Fan the blades evenly, then jitter so they do not look combed.
        let angle = (b as f32 / blades as f32 + rand(b * 7) * 0.15) * std::f32::consts::TAU;
        let lean = 0.18 + rand(b * 13) * 0.30;
        let height = 0.65 + rand(b * 17) * 0.45;
        let half_w = 0.045 + rand(b * 23) * 0.025;

        let dir = [angle.cos(), angle.sin()];
        // Perpendicular in XZ, so the blade has width across its lean.
        let side = [-dir[1], dir[0]];

        let tip = [dir[0] * lean * height, height, dir[1] * lean * height];
        let base = vertices.len() as u32;

        // Three base corners around the origin, one tip: a tapered spike.
        for k in 0..3 {
            let a = k as f32 / 3.0 * std::f32::consts::TAU;
            // Unit outward direction for this corner, in world XZ.
            let ox = side[0] * a.cos() + dir[0] * a.sin();
            let oz = side[1] * a.cos() + dir[1] * a.sin();
            // Lean the normal outward rather than nearly straight up. With an
            // almost vertical normal every blade catches identical sunlight and
            // the tuft reads as a flat pale smudge; tilting it out gives each
            // face its own shading and the clump some depth.
            let n = [ox, 0.55, oz];
            let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt().max(1e-6);
            vertices.push(Vertex {
                position: [ox * half_w, 0.0, oz * half_w],
                normal: [n[0] / len, n[1] / len, n[2] / len],
                uv: [k as f32 / 3.0, 1.0],
            });
        }
        vertices.push(Vertex {
            position: tip,
            normal: [0.0, 1.0, 0.0],
            uv: [0.5, 0.0],
        });

        // Three side faces, wound counter-clockwise seen from outside so the
        // back-face cull keeps them.
        for k in 0..3u32 {
            let a = base + k;
            let c = base + (k + 1) % 3;
            indices.extend_from_slice(&[a, c, base + 3]);
        }
    }

    (vertices, indices)
}

#[cfg(test)]
mod foliage_tuft_tests {
    use super::*;

    #[test]
    fn a_tuft_has_one_spike_per_blade() {
        let (v, i) = generate_foliage_tuft(5, 1);
        assert_eq!(v.len(), 5 * 4, "3 base corners + 1 tip per blade");
        assert_eq!(i.len(), 5 * 3 * 3, "3 triangles per blade");
    }

    #[test]
    fn every_index_addresses_a_real_vertex() {
        let (v, i) = generate_foliage_tuft(7, 3);
        assert!(i.iter().all(|&x| (x as usize) < v.len()));
    }

    #[test]
    fn the_tuft_sits_on_the_origin_and_grows_upward() {
        // The scatter places instances at ground height, so a tuft whose base
        // was not at y = 0 would float or sink.
        let (v, _) = generate_foliage_tuft(6, 2);
        let min_y = v.iter().fold(f32::MAX, |m, x| m.min(x.position[1]));
        let max_y = v.iter().fold(f32::MIN, |m, x| m.max(x.position[1]));
        assert!(min_y.abs() < 1e-6, "base at {min_y}");
        assert!((0.6..1.6).contains(&max_y), "height {max_y}");
    }

    #[test]
    fn normals_are_unit_length() {
        let (v, _) = generate_foliage_tuft(6, 2);
        for x in &v {
            let n = x.normal;
            let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
            assert!((len - 1.0).abs() < 1e-4, "normal length {len}");
        }
    }

    #[test]
    fn the_blade_count_is_clamped_rather_than_producing_nothing() {
        assert_eq!(generate_foliage_tuft(0, 1).0.len(), 4);
        assert_eq!(generate_foliage_tuft(1000, 1).0.len(), 32 * 4);
    }

    #[test]
    fn the_same_seed_gives_the_same_tuft() {
        assert_eq!(
            generate_foliage_tuft(6, 9).0.len(),
            generate_foliage_tuft(6, 9).0.len()
        );
        let a = generate_foliage_tuft(6, 9).0;
        let b = generate_foliage_tuft(6, 9).0;
        assert!(a.iter().zip(&b).all(|(x, y)| x.position == y.position));
    }
}

#[cfg(test)]
mod normal_scale_tests {
    #[test]
    fn gltf_normal_strength_preserves_zero_fractional_and_default_values() {
        let root =
            std::env::temp_dir().join(format!("somnium-normal-scale-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        image::RgbaImage::from_pixel(1, 1, image::Rgba([128, 128, 255, 255]))
            .save(root.join("normal.png"))
            .unwrap();
        let document = serde_json::json!({
            "asset":{"version":"2.0"},
            "images":[{"uri":"normal.png"}], "textures":[{"source":0}],
            "materials":[
                {"normalTexture":{"index":0,"scale":0.0}},
                {"normalTexture":{"index":0,"scale":0.25}},
                {"normalTexture":{"index":0}}, {}]
        });
        let path = root.join("strength.gltf");
        std::fs::write(&path, document.to_string()).unwrap();
        let loaded = super::load_gltf(&path).unwrap();
        let strengths: Vec<_> = loaded.materials.iter().map(|m| m.normal_scale).collect();
        assert_eq!(&strengths[..4], &[0.0, 0.25, 1.0, 1.0]);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(root.join("normal.png")).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn a_partial_load_decodes_only_the_images_its_parts_read_and_they_match_a_full_load() {
        use std::collections::HashSet;
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/foliage/fir_sapling/fir_sapling_2k.gltf");
        let images = serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(&path).unwrap()).unwrap()["images"]
            .as_array().unwrap().len();
        let full = super::load_gltf(&path).unwrap();
        let material = &full.materials[full.nodes[0].material_index.unwrap()];
        let reads: HashSet<usize> = [material.albedo_map, material.normal_map, material.metallic_roughness_map,
            material.occlusion_map, material.emissive_map].into_iter().flatten().collect();
        assert!(!reads.is_empty() && reads.len() < images, "the fixture has images part 0 does not read");
        let part = super::load_gltf_for(&path, Some(&HashSet::from([0]))).unwrap();
        assert_eq!((part.nodes.len(), part.meshes.len(), part.materials.len()),
                   (full.nodes.len(), full.meshes.len(), full.materials.len()));
        for index in 0..images {
            let (a, b) = (&full.textures[index], &part.textures[index]);
            if reads.contains(&index) {
                assert_eq!((a.width, a.height, &a.data), (b.width, b.height, &b.data), "image {index} as a full load has it");
            } else {
                assert_eq!((b.width, b.height), (1, 1), "image {index} is not read by part 0 and is not decoded");
            }
        }
        let used = full.nodes[0].material_index.unwrap();
        assert_eq!((part.materials[used].alpha_mode, part.materials[used].foliage),
                   (full.materials[used].alpha_mode, full.materials[used].foliage), "the drawn material keeps its cutout");
    }

    #[test]
    fn material_extras_carry_weathering_and_detile() {
        let root = std::env::temp_dir().join(format!("somnium-extras-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let document = serde_json::json!({
            "asset":{"version":"2.0"},
            "materials":[
                {"extras":{"somnium_weathering":0.6,"somnium_detile":1}},
                {"extras":{"somnium_weathering":3.0}}, {}]
        });
        let path = root.join("extras.gltf");
        std::fs::write(&path, document.to_string()).unwrap();
        let loaded = super::load_gltf(&path).unwrap();
        let got: Vec<_> = loaded.materials.iter().map(|m| (m.weathering, m.detile)).collect();
        assert_eq!(&got[..3], &[(0.6, true), (1.0, false), (0.0, false)]);
        assert_eq!(loaded.materials[0].wind_bend, 0.0, "no extras, no sway");
        std::fs::remove_file(&path).unwrap();
        let document = serde_json::json!({
            "asset":{"version":"2.0"},
            "materials":[{"extras":{"somnium_wind_bend":0.00035,"somnium_wind_flutter":0.02}},
                         {"extras":{"somnium_subsurface":0.7}},
                         {"extras":{"somnium_eye":1}}, {"extras":{"somnium_hair":1}}]
        });
        std::fs::write(&path, document.to_string()).unwrap();
        let loaded = super::load_gltf(&path).unwrap();
        assert_eq!((loaded.materials[0].wind_bend, loaded.materials[0].wind_flutter), (0.00035, 0.02));
        assert_eq!(loaded.materials[0].subsurface, 0.0, "no extras, no scattering");
        assert_eq!(loaded.materials[1].subsurface, 0.7, "skin");
        assert_eq!(loaded.materials.iter().map(|m| (m.eye, m.hair)).collect::<Vec<_>>(),
            [(false, false), (false, false), (true, false), (false, true)]);
        assert_eq!(loaded.materials[0].height_depth, 0.0, "no extras, no room");
        std::fs::remove_file(&path).unwrap();
        // A window onto a room carries the room's depth as a negative height depth.
        let document = serde_json::json!({
            "asset":{"version":"2.0"},
            "materials":[{"extras":{"somnium_interior_depth":1.2}}]
        });
        std::fs::write(&path, document.to_string()).unwrap();
        let loaded = super::load_gltf(&path).unwrap();
        assert_eq!(loaded.materials[0].height_depth, -1.2);
        assert!(loaded.materials[0].height_map.is_none());
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}

#[cfg(test)]
mod height_sidecar_tests {
    use super::*;

    #[test]
    fn a_disp_map_beside_the_colour_map_is_found_with_its_depth_note() {
        let root = std::env::temp_dir().join(format!("somnium-height-sidecar-{}", std::process::id()));
        let dir = root.join("textures");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("brick_disp_1k.png"), b"png").unwrap();
        let (path, depth) = sidecar_height_path(&root, "textures/brick_diff_2k.jpg").expect("found");
        assert!(path.ends_with("brick_disp_1k.png"));
        assert_eq!(depth, DEFAULT_HEIGHT_DEPTH_M, "no note: the default depth");
        std::fs::write(dir.join("brick_disp.json"), br#"{"depth_m": 0.035}"#).unwrap();
        let (_, depth) = sidecar_height_path(&root, "textures/brick_diff_2k.jpg").expect("found");
        assert!((depth - 0.035).abs() < 1e-6, "the note sets the depth");
        assert!(sidecar_height_path(&root, "textures/stone_diff_2k.jpg").is_none(), "no map, no parallax");
        assert!(sidecar_height_path(&root, "textures/brick.png").is_none(), "only _diff colour maps qualify");
        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(test)]
mod describe_parts_tests {
    use super::*;

    /// Two parts in walk order, each named with its material and the images it reads; the geometry is never read.
    #[test]
    fn parts_are_named_in_import_order_with_their_material_and_images() {
        let root = std::env::temp_dir().join(format!("somnium-describe-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("bench.gltf");
        let json = r#"{
          "asset": {"version": "2.0"},
          "scene": 0,
          "scenes": [{"nodes": [0]}],
          "nodes": [{"name": "Bench", "mesh": 0, "children": [1]}, {"name": "Cushion", "mesh": 1}],
          "meshes": [
            {"name": "bench_mesh", "primitives": [{"attributes": {"POSITION": 0}, "material": 0}]},
            {"name": "cushion_mesh", "primitives": [{"attributes": {"POSITION": 0}, "material": 1}]}
          ],
          "materials": [
            {"name": "oak", "pbrMetallicRoughness": {"baseColorTexture": {"index": 0}}, "normalTexture": {"index": 1}},
            {"name": "velvet"}
          ],
          "textures": [{"source": 0}, {"source": 1}],
          "images": [{"uri": "textures/oak_diff.png"}, {"uri": "textures/oak_nor.png"}],
          "buffers": [{"byteLength": 36, "uri": "missing.bin"}],
          "bufferViews": [{"buffer": 0, "byteLength": 36}],
          "accessors": [{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
                         "min": [0, 0, 0], "max": [1, 1, 1]}]
        }"#;
        std::fs::write(&path, json).unwrap();
        let parts = describe_gltf_parts(&path).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].node, "Bench");
        assert_eq!(parts[0].material, "oak");
        assert_eq!(parts[0].images, vec!["textures/oak_diff.png", "textures/oak_nor.png"]);
        assert_eq!(parts[1].node, "Cushion");
        assert_eq!(parts[1].material, "velvet");
        assert!(parts[1].images.is_empty());
        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(test)]
mod packed_load_tests {
    use super::*;

    /// A model whose `.bin`, colour map and sidecars (cut-out mask, height map, depth note) are only in a mounted pack
    /// loads to the same scene as the loose files it was packed from.
    #[test]
    fn a_model_only_a_pack_holds_loads_as_the_loose_one_does() {
        let root = std::env::temp_dir().join(format!("somnium-packed-load-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let loose = root.join("loose/models");
        std::fs::create_dir_all(loose.join("textures")).unwrap();
        // One triangle: three positions, then three u16 indices.
        let mut bin: Vec<u8> = [0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0].iter().flat_map(|v| v.to_le_bytes()).collect();
        bin.extend([0u16, 1, 2].iter().flat_map(|i| i.to_le_bytes()));
        bin.extend([0u8; 2]);
        let colour = image::RgbImage::from_fn(2, 2, |x, y| image::Rgb([40 * x as u8 + 10, 90 * y as u8 + 5, 200]));
        let mask = image::GrayImage::from_fn(2, 2, |x, y| image::Luma([if x == y { 255 } else { 0 }]));
        let height = image::GrayImage::from_fn(2, 2, |x, y| image::Luma([60 * (x + y) as u8]));
        let files = [
            "leaf.gltf",
            "leaf.bin",
            "textures/oak leaf_diff_1k.png",
            "textures/oak leaf_alpha_1k.png",
            "textures/oak leaf_disp_1k.png",
            "textures/oak leaf_disp.json",
        ];
        std::fs::write(loose.join(files[1]), &bin).unwrap();
        colour.save(loose.join(files[2])).unwrap();
        mask.save(loose.join(files[3])).unwrap();
        height.save(loose.join(files[4])).unwrap();
        std::fs::write(loose.join(files[5]), br#"{"depth_m": 0.02}"#).unwrap();
        let document = serde_json::json!({
            "asset": {"version": "2.0"},
            "scene": 0,
            "scenes": [{"nodes": [0]}],
            "nodes": [{"name": "Leaf", "mesh": 0}],
            "meshes": [{"primitives": [{"attributes": {"POSITION": 0}, "indices": 1, "material": 0}]}],
            "materials": [{"pbrMetallicRoughness": {"baseColorTexture": {"index": 0}}}],
            "textures": [{"source": 0}],
            "images": [{"uri": "textures/oak%20leaf_diff_1k.png"}],
            "buffers": [{"uri": "leaf.bin", "byteLength": 44}],
            "bufferViews": [{"buffer": 0, "byteLength": 36}, {"buffer": 0, "byteOffset": 36, "byteLength": 6}],
            "accessors": [
                {"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0, 0, 0], "max": [1, 1, 0]},
                {"bufferView": 1, "componentType": 5123, "count": 3, "type": "SCALAR"}
            ]
        });
        std::fs::write(loose.join(files[0]), document.to_string()).unwrap();

        let pack = root.join("content.pak");
        let packed_files: Vec<_> = files.iter().map(|name| (format!("assets/models/{name}"), loose.join(name))).collect();
        somnium_vfs::write_pack(&pack, &packed_files).unwrap();
        // The copy's folder is not on the disk at all: every read below is answered by the pack.
        let copy = root.join("copy");
        assert_eq!(somnium_vfs::mount(&copy, &[pack]).unwrap(), files.len());
        assert!(!copy.exists());

        let from_disk = load_gltf(loose.join("leaf.gltf")).unwrap();
        let from_pack = load_gltf(copy.join("assets/models/leaf.gltf")).unwrap();
        assert_eq!(from_disk.textures.len(), 2, "the colour map and its height map");
        assert_eq!(from_disk.textures[0].data[3], 255, "the cut-out mask is in the colour map's alpha");
        assert_eq!(from_disk.textures[0].data[7], 0);
        assert_eq!(from_pack.textures.len(), from_disk.textures.len());
        for (a, b) in from_disk.textures.iter().zip(&from_pack.textures) {
            assert_eq!((a.width, a.height, &a.data), (b.width, b.height, &b.data));
        }
        let (a, b) = (&from_disk.materials[0], &from_pack.materials[0]);
        assert_eq!((a.alpha_mode, a.foliage, a.height_map, a.height_depth), (AlphaMode::Mask, true, Some(1), 0.02));
        assert_eq!((b.alpha_mode, b.foliage, b.height_map, b.height_depth), (a.alpha_mode, a.foliage, a.height_map, a.height_depth));
        assert_eq!(from_pack.meshes.len(), 1);
        assert_eq!(
            bytemuck::cast_slice::<Vertex, u8>(&from_disk.meshes[0].vertices),
            bytemuck::cast_slice::<Vertex, u8>(&from_pack.meshes[0].vertices)
        );
        assert_eq!(from_disk.meshes[0].indices, from_pack.meshes[0].indices);
        assert_eq!(from_pack.nodes.len(), from_disk.nodes.len());
        let parts = describe_gltf_parts(&copy.join("assets/models/leaf.gltf")).unwrap();
        assert_eq!(parts[0].images, vec!["textures/oak%20leaf_diff_1k.png"]);
        assert!(load_gltf(copy.join("assets/models/none.gltf")).is_err(), "a model no pack holds is still an error");
        let _ = std::fs::remove_dir_all(root);
    }

    /// Of two height maps for one colour map, the one NTFS lists first is taken, however the folder listing is sorted.
    #[test]
    fn the_height_map_ntfs_lists_first_is_the_one_taken() {
        let root = std::env::temp_dir().join(format!("somnium-height-order-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        // Upper case puts `b` before `_`; lower case puts `_` first.
        for name in ["wall_disp_a_1k.png", "wall_disp_ab.png"] {
            std::fs::write(root.join(name), b"png").unwrap();
        }
        let (path, _) = sidecar_height_path(&root, "wall_diff_2k.jpg").expect("found");
        assert!(path.ends_with("wall_disp_ab.png"));
        let _ = std::fs::remove_dir_all(root);
    }
}
