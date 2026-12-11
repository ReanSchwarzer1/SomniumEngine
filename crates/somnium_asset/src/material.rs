//! Native editable material assets.
//!
//! `.sommat` is the authored source of truth. GPU pool indices and texture
//! bindless indices are deliberately absent: those are reconstructed by the
//! renderer from durable [`AssetId`] references.

use std::{fs, io::Cursor, path::Path};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use somnium_ecs::reflect::{ComponentSchema, FieldType, ReflectError, ReflectField, ReflectValue};
use somnium_ecs::{Component, component_schema};

use crate::{
    AlphaMode,
    database::{ASSET_KIND_TEXTURE, AssetId},
};

/// Current on-disk `.sommat` header version.
pub const MATERIAL_ASSET_VERSION: u32 = 1;

/// File metadata kept out of the generated property rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaterialHeader {
    #[serde(default = "current_version")]
    pub version: u32,
    /// A self-contained 64x64 PNG, refreshed when the asset is saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_png_base64: Option<String>,
}

impl Default for MaterialHeader {
    fn default() -> Self {
        Self {
            version: MATERIAL_ASSET_VERSION,
            preview_png_base64: None,
        }
    }
}

const fn current_version() -> u32 {
    MATERIAL_ASSET_VERSION
}

/// Linear RGB explicitly distinguished from arbitrary three-vectors so the
/// schema chooses a colour editor.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LinearColor(pub [f32; 3]);

impl Default for LinearColor {
    fn default() -> Self {
        Self([1.0; 3])
    }
}

impl ReflectField for LinearColor {
    fn field_type() -> FieldType {
        FieldType::Color
    }

    fn to_reflect(&self) -> ReflectValue {
        ReflectValue::Vec3(self.0)
    }

    fn from_reflect(value: &ReflectValue, field: &'static str) -> Result<Self, ReflectError> {
        match value {
            ReflectValue::Vec3(value) => Ok(Self(*value)),
            other => Err(ReflectError::TypeMismatch {
                field,
                expected: "color".into(),
                found: other.kind(),
            }),
        }
    }
}

impl ReflectField for AlphaMode {
    fn field_type() -> FieldType {
        FieldType::Enum(&["Opaque", "Mask", "Blend"])
    }

    fn to_reflect(&self) -> ReflectValue {
        ReflectValue::I64(match self {
            Self::Opaque => 0,
            Self::Mask => 1,
            Self::Blend => 2,
        })
    }

    fn from_reflect(value: &ReflectValue, field: &'static str) -> Result<Self, ReflectError> {
        match value {
            ReflectValue::I64(0) => Ok(Self::Opaque),
            ReflectValue::I64(1) => Ok(Self::Mask),
            ReflectValue::I64(2) => Ok(Self::Blend),
            other => Err(ReflectError::TypeMismatch {
                field,
                expected: "enum".into(),
                found: other.kind(),
            }),
        }
    }
}

/// One editable material. This exact type is serialized, reflected, previewed,
/// and converted to the GPU representation; there is no parallel editor DTO.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MaterialAsset {
    pub header: MaterialHeader,
    pub base_color: LinearColor,
    pub opacity: f32,
    pub metallic: f32,
    pub roughness: f32,
    pub emissive: LinearColor,
    pub emissive_intensity: f32,
    pub transmission: f32,
    /// Phase CONTROL-N: how much water this surface takes up, `0..1`.
    ///
    /// Lagarde's porosity. Zero is sealed — glass, painted metal, a puddle's
    /// own surface — and one is bare concrete. It is the reason rain reads
    /// differently on a pavement and on a car parked on it, and it is a
    /// *material* property rather than a weather one because it does not
    /// change when the rain stops.
    pub porosity: f32,
    pub alpha_mode: AlphaMode,
    pub alpha_cutoff: f32,
    pub double_sided: bool,
    pub foliage: bool,
    /// Flat cut-out cards whose `uv.x` runs across the blade (Phase TSUSHIMA-J).
    ///
    /// Only this turns on the curved-card normal in `shading.wgsl`. See
    /// [`somnium_asset::LoadedMaterial::foliage_card`] for why it is authored
    /// rather than inferred, and what happened while it was inferred.
    pub foliage_card: bool,
    pub albedo_map: AssetId,
    pub normal_map: AssetId,
    pub normal_scale: f32,
    pub metallic_roughness_map: AssetId,
    pub occlusion_map: AssetId,
    pub emissive_map: AssetId,
    /// Parallax-occlusion height (white = high), or `NONE`.
    pub height_map: AssetId,
    /// Relief depth in metres spanned by the height map's full range.
    pub height_depth: f32,
}

impl Default for MaterialAsset {
    fn default() -> Self {
        Self {
            header: MaterialHeader {
                version: MATERIAL_ASSET_VERSION,
                preview_png_base64: None,
            },
            base_color: LinearColor::default(),
            opacity: 1.0,
            metallic: 0.0,
            roughness: 0.5,
            emissive: LinearColor([0.0; 3]),
            emissive_intensity: 1.0,
            transmission: 0.0,
            // Half-porous by default: most authored surfaces are neither
            // sealed nor bare, and a default of zero would make the whole
            // feature invisible until somebody found the slider.
            porosity: 0.5,
            alpha_mode: AlphaMode::Opaque,
            alpha_cutoff: 0.5,
            double_sided: false,
            foliage: false,
            foliage_card: false,
            albedo_map: AssetId::NONE,
            normal_map: AssetId::NONE,
            normal_scale: 1.0,
            metallic_roughness_map: AssetId::NONE,
            occlusion_map: AssetId::NONE,
            emissive_map: AssetId::NONE,
            height_map: AssetId::NONE,
            height_depth: 0.02,
        }
    }
}

impl Component for MaterialAsset {}

/// The schema used by generated Details and generic reflected undo.
#[must_use]
pub fn material_asset_schema() -> ComponentSchema {
    component_schema! {
        MaterialAsset as "somnium.asset.Material", display "Material", version 1,
        fields {
            base_color { group: "Surface" },
            opacity { min: 0.0, max: 1.0, step: 0.01, group: "Surface" },
            metallic { min: 0.0, max: 1.0, step: 0.01, group: "Surface" },
            roughness { min: 0.0, max: 1.0, step: 0.01, group: "Surface" },
            emissive { group: "Emission" },
            emissive_intensity { min: 0.0, step: 0.1, group: "Emission" },
            porosity { min: 0.0, max: 1.0, step: 0.01, precision: 2, group: "Surface",
                doc: "How much water this surface takes up when it rains." },
            transmission { min: 0.0, max: 1.0, step: 0.01, group: "Transmission" },
            alpha_mode { group: "Raster" },
            alpha_cutoff { min: 0.0, max: 1.0, step: 0.01, group: "Raster" },
            double_sided { group: "Raster" },
            foliage { group: "Raster", advanced: true,
                doc: "Vegetation: two-sided, translucent, and floored away from a wet-metal sheen." },
            foliage_card { group: "Raster", advanced: true,
                doc: "Flat cut-out cards only. Bends normals across the card using uv.x, which is wrong for modelled or atlased plants." },
            albedo_map { group: "Textures", asset_kind_mask: ASSET_KIND_TEXTURE },
            normal_scale { group:"Textures",min:0.0,max:2.0,step:0.05,doc:"Normal-map relief strength. Zero uses the geometric normal; one preserves the source detail." },
            normal_map { group: "Textures", asset_kind_mask: ASSET_KIND_TEXTURE },
            metallic_roughness_map { group: "Textures", asset_kind_mask: ASSET_KIND_TEXTURE },
            occlusion_map { group: "Textures", asset_kind_mask: ASSET_KIND_TEXTURE },
            emissive_map { group: "Textures", asset_kind_mask: ASSET_KIND_TEXTURE },
            height_map { group: "Textures", asset_kind_mask: ASSET_KIND_TEXTURE,
                doc: "Parallax-occlusion height, white high. Leave empty for flat surfaces." },
            height_depth { group: "Textures", min: 0.0, max: 0.2, step: 0.005, precision: 3, unit: "m",
                doc: "Relief depth the height map spans, in metres: about 0.02 for brick, 0.04 for rubble." },
        }
    }
}

impl MaterialAsset {
    /// Decode the header thumbnail, if present and valid.
    #[must_use]
    pub fn preview_png(&self) -> Option<Vec<u8>> {
        STANDARD
            .decode(self.header.preview_png_base64.as_deref()?)
            .ok()
    }

    /// Replace the header thumbnail with a PNG encoded from a 64x64 RGBA cell.
    pub fn set_preview_rgba(&mut self, rgba: &[u8]) -> Result<(), String> {
        let image = image::RgbaImage::from_raw(64, 64, rgba.to_vec())
            .ok_or_else(|| "material preview must be a 64x64 RGBA cell".to_string())?;
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .map_err(|error| error.to_string())?;
        self.header.version = MATERIAL_ASSET_VERSION;
        self.header.preview_png_base64 = Some(STANDARD.encode(png));
        Ok(())
    }
}

/// A starting point for a material: how a common kind of surface answers light.
///
/// The editor applies one as ordinary field edits, one undo step for the lot. Texture slots, relief, cut-out and
/// foliage settings are never touched: a preset is the surface's response, not its pictures. With a base-colour
/// texture assigned the base colour is left alone too, because it would tint the texture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MaterialPreset {
    /// What the button says.
    pub name: &'static str,
    /// What its tooltip says.
    pub description: &'static str,
    pub base_color: [f32; 3],
    pub opacity: f32,
    pub metallic: f32,
    pub roughness: f32,
    pub emissive: [f32; 3],
    pub emissive_intensity: f32,
    pub porosity: f32,
    pub alpha_mode: AlphaMode,
    pub double_sided: bool,
}

/// The editor's presets, in the order the Material panel shows them. Colours are linear.
pub const MATERIAL_PRESETS: &[MaterialPreset] = &[
    MaterialPreset {
        name: "Metal",
        description: "Bare steel: fully metallic, a soft polish, sheds water.",
        base_color: [0.56, 0.57, 0.58],
        opacity: 1.0,
        metallic: 1.0,
        roughness: 0.35,
        emissive: [0.0; 3],
        emissive_intensity: 1.0,
        porosity: 0.0,
        alpha_mode: AlphaMode::Opaque,
        double_sided: false,
    },
    MaterialPreset {
        name: "Painted wood",
        description: "Old off-white paint over wood: satin, slightly porous.",
        base_color: [0.55, 0.5, 0.4],
        opacity: 1.0,
        metallic: 0.0,
        roughness: 0.6,
        emissive: [0.0; 3],
        emissive_intensity: 1.0,
        porosity: 0.3,
        alpha_mode: AlphaMode::Opaque,
        double_sided: false,
    },
    MaterialPreset {
        name: "Plaster",
        description: "Pale wall plaster: matte and thirsty, darkens a lot when wet.",
        base_color: [0.68, 0.64, 0.58],
        opacity: 1.0,
        metallic: 0.0,
        roughness: 0.9,
        emissive: [0.0; 3],
        emissive_intensity: 1.0,
        porosity: 0.85,
        alpha_mode: AlphaMode::Opaque,
        double_sided: false,
    },
    MaterialPreset {
        name: "Glass",
        description: "Clear window glass: blended, two-sided, mirror-smooth, faintly green.",
        base_color: [0.85, 0.92, 0.92],
        opacity: 0.1,
        metallic: 0.0,
        roughness: 0.04,
        emissive: [0.0; 3],
        emissive_intensity: 1.0,
        porosity: 0.0,
        alpha_mode: AlphaMode::Blend,
        double_sided: true,
    },
    MaterialPreset {
        name: "Fabric",
        description: "Heavy wine-red cloth: fully rough, soaks up rain.",
        base_color: [0.155, 0.045, 0.045],
        opacity: 1.0,
        metallic: 0.0,
        roughness: 0.95,
        emissive: [0.0; 3],
        emissive_intensity: 1.0,
        porosity: 0.9,
        alpha_mode: AlphaMode::Opaque,
        double_sided: false,
    },
    MaterialPreset {
        name: "Glow",
        description: "A lit panel: warm light of its own, for signs, screens and bulbs.",
        base_color: [0.8, 0.8, 0.8],
        opacity: 1.0,
        metallic: 0.0,
        roughness: 0.4,
        emissive: [1.0, 0.8, 0.55],
        emissive_intensity: 6.0,
        porosity: 0.0,
        alpha_mode: AlphaMode::Opaque,
        double_sided: false,
    },
];

impl MaterialPreset {
    /// `material` with this preset's response; everything else, textures first, stays as it was.
    #[must_use]
    pub fn applied_to(&self, material: &MaterialAsset) -> MaterialAsset {
        let mut out = material.clone();
        if material.albedo_map == AssetId::NONE {
            out.base_color = LinearColor(self.base_color);
        }
        out.opacity = self.opacity;
        out.metallic = self.metallic;
        out.roughness = self.roughness;
        out.emissive = LinearColor(self.emissive);
        out.emissive_intensity = self.emissive_intensity;
        // The thin-leaf light lobe: no preset is a leaf.
        out.transmission = 0.0;
        out.porosity = self.porosity;
        out.alpha_mode = self.alpha_mode;
        out.double_sided = self.double_sided;
        out
    }

    /// The preset on a plain material, for its swatch.
    #[must_use]
    pub fn sample(&self) -> MaterialAsset {
        self.applied_to(&MaterialAsset::default())
    }
}

/// Read and validate a `.sommat` document. It comes through the packs layer,
/// so a material a packed copy keeps in a pack file loads as a loose one does.
pub fn load_material(path: impl AsRef<Path>) -> Result<MaterialAsset, String> {
    let path = path.as_ref();
    let text = somnium_vfs::read_to_string(path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let asset: MaterialAsset = serde_json::from_str(&text)
        .map_err(|error| format!("{}: invalid material: {error}", path.display()))?;
    if asset.header.version != MATERIAL_ASSET_VERSION {
        return Err(format!(
            "{}: unsupported material version {} (current {})",
            path.display(),
            asset.header.version,
            MATERIAL_ASSET_VERSION
        ));
    }
    Ok(asset)
}

/// Save a document, refreshing its self-contained preview first.
pub fn save_material(
    path: impl AsRef<Path>,
    asset: &mut MaterialAsset,
    preview_rgba: &[u8],
) -> Result<(), String> {
    let path = path.as_ref();
    asset.set_preview_rgba(preview_rgba)?;
    let text = serde_json::to_string_pretty(asset).map_err(|error| error.to_string())?;
    // Written whole (a new file renamed over the old): a material hard-linked into another game folder or test copy
    // is replaced here only.
    crate::write_atomic(path, format!("{text}\n").as_bytes()).map_err(|error| format!("{}: {error}", path.display()))
}

/// Create a new material without ever overwriting an existing asset.
pub fn create_material(path: impl AsRef<Path>) -> Result<MaterialAsset, String> {
    let path = path.as_ref();
    if path.exists() {
        return Err(format!("{} already exists", path.display()));
    }
    let mut asset = MaterialAsset::default();
    let preview = crate::preview::render_material_sphere(&asset);
    save_material(path, &mut asset, &preview)?;
    Ok(asset)
}

fn safe_stem(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('_');
    if cleaned.is_empty() {
        "Material".to_string()
    } else {
        cleaned.to_string()
    }
}

/// Choose a numeric sibling without overwriting. Used by import, duplicate,
/// and Make Unique so all three flows share the same naming rule.
#[must_use]
pub fn unique_sibling(path: impl AsRef<Path>) -> std::path::PathBuf {
    let path = path.as_ref();
    if !path.exists() {
        return path.to_path_buf();
    }
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("Asset");
    let extension = path.extension().and_then(|s| s.to_str());
    for suffix in 1_u32.. {
        let mut candidate = path.with_file_name(format!("{stem}_{suffix}"));
        if let Some(extension) = extension {
            candidate.set_extension(extension);
        }
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!()
}

/// Materialize glTF textures and editable `.sommat` siblings on the import
/// worker. Returns one material AssetId per `LoadedScene.materials` entry.
pub fn materialize_gltf_assets(
    scene: &crate::LoadedScene,
    source: impl AsRef<Path>,
    content_root: impl AsRef<Path>,
) -> Result<Vec<AssetId>, String> {
    let source = source.as_ref();
    let content_root = content_root.as_ref();
    let source_stem = safe_stem(
        source
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or("Imported"),
    );
    let output = if source.starts_with(content_root) {
        source.parent().unwrap_or(content_root).to_path_buf()
    } else {
        content_root.join("Imported").join(&source_stem)
    };
    fs::create_dir_all(&output).map_err(|error| format!("{}: {error}", output.display()))?;

    let mut texture_ids = Vec::with_capacity(scene.textures.len());
    for (index, texture) in scene.textures.iter().enumerate() {
        let path = unique_sibling(output.join(format!("{source_stem}_Texture_{index}.png")));
        image::save_buffer(
            &path,
            &texture.data,
            texture.width,
            texture.height,
            image::ColorType::Rgba8,
        )
        .map_err(|error| format!("{}: {error}", path.display()))?;
        let relative = path.strip_prefix(content_root).unwrap_or(&path);
        texture_ids.push(AssetId::from_relative_path(relative));
    }

    let texture = |index: Option<usize>| {
        index
            .and_then(|index| texture_ids.get(index).copied())
            .unwrap_or(AssetId::NONE)
    };
    let mut material_ids = Vec::with_capacity(scene.materials.len());
    for (index, source_material) in scene.materials.iter().enumerate() {
        let name = safe_stem(&source_material.name);
        let path = unique_sibling(output.join(format!("{source_stem}_{index}_{name}.sommat")));
        let mut asset = MaterialAsset {
            base_color: LinearColor([
                source_material.base_color[0],
                source_material.base_color[1],
                source_material.base_color[2],
            ]),
            opacity: source_material.base_color[3],
            metallic: source_material.metallic,
            roughness: source_material.roughness,
            emissive: LinearColor(source_material.emissive),
            emissive_intensity: source_material.emissive_intensity,
            transmission: source_material.transmission,
            alpha_mode: source_material.alpha_mode,
            alpha_cutoff: source_material.alpha_cutoff,
            double_sided: source_material.double_sided,
            foliage: source_material.foliage,
            foliage_card: source_material.foliage_card,
            albedo_map: texture(source_material.albedo_map),
            normal_map: texture(source_material.normal_map),
            normal_scale: source_material.normal_scale,
            metallic_roughness_map: texture(source_material.metallic_roughness_map),
            occlusion_map: texture(source_material.occlusion_map),
            emissive_map: texture(source_material.emissive_map),
            ..Default::default()
        };
        let preview = crate::preview::render_material_sphere(&asset);
        save_material(&path, &mut asset, &preview)?;
        let relative = path.strip_prefix(content_root).unwrap_or(&path);
        material_ids.push(AssetId::from_relative_path(relative));
    }
    Ok(material_ids)
}

/// Worker-side texture decode for a material slot. The picture comes through
/// the packs layer, decoded as `image::open` decodes it.
pub fn load_material_texture(path: impl AsRef<Path>) -> Result<crate::LoadedTexture, String> {
    let path = path.as_ref();
    let image = crate::packed::open_image(path)
        .map_err(|error| format!("{}: {error}", path.display()))?
        .into_rgba8();
    Ok(crate::LoadedTexture {
        width: image.width(),
        height: image.height(),
        data: image.into_raw(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use somnium_ecs::reflect::ReflectValue;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(1);

    fn temp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "somnium-material-{}-{name}.sommat",
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn every_gpu_semantic_and_five_texture_slots_round_trip() {
        let path = temp("roundtrip");
        let mut material = MaterialAsset {
            base_color: LinearColor([0.3, 0.4, 0.5]),
            opacity: 0.75,
            metallic: 1.0,
            roughness: 0.2,
            emissive: LinearColor([0.1, 0.2, 0.3]),
            emissive_intensity: 12.0,
            transmission: 0.4,
            alpha_mode: AlphaMode::Mask,
            alpha_cutoff: 0.35,
            double_sided: true,
            foliage: true,
            foliage_card: true,
            albedo_map: AssetId::from_raw(1),
            normal_map: AssetId::from_raw(2),
            normal_scale: 0.2,
            metallic_roughness_map: AssetId::from_raw(3),
            occlusion_map: AssetId::from_raw(4),
            emissive_map: AssetId::from_raw(5),
            ..Default::default()
        };
        let preview = crate::preview::render_material_sphere(&material);
        save_material(&path, &mut material, &preview).unwrap();
        assert_eq!(load_material(&path).unwrap(), material);
        assert!(
            material
                .preview_png()
                .is_some_and(|png| png.starts_with(b"\x89PNG"))
        );
        let _ = fs::remove_file(path);
    }

    #[test]
    fn older_materials_keep_full_normal_strength() {
        let mut encoded = serde_json::to_value(MaterialAsset::default()).unwrap();
        encoded.as_object_mut().unwrap().remove("normal_scale");
        let material: MaterialAsset = serde_json::from_value(encoded).unwrap();
        assert_eq!(material.normal_scale, 1.0);
    }

    #[test]
    fn schema_is_complete_and_texture_slots_reject_non_textures() {
        let schema = material_asset_schema();
        // 19 plus the parallax height map and its depth.
        assert_eq!(schema.fields.len(), 21);
        let texture_fields: Vec<_> = schema
            .fields
            .iter()
            .filter(|field| field.ty == FieldType::Asset)
            .collect();
        assert_eq!(texture_fields.len(), 6);
        assert!(
            texture_fields
                .iter()
                .all(|field| field.asset_kind_mask == ASSET_KIND_TEXTURE)
        );
        assert_eq!(
            schema.field_by_name("base_color").unwrap().ty,
            FieldType::Color
        );
    }

    #[test]
    fn reflected_roughness_and_metallic_make_a_polished_material() {
        let schema = material_asset_schema();
        let mut world = somnium_ecs::World::new();
        let entity = world.spawn((MaterialAsset::default(),));
        let mut patch = somnium_ecs::reflect::ReflectObject::new();
        patch.insert(
            schema.field_by_name("roughness").unwrap().id,
            ReflectValue::F64(0.2),
        );
        patch.insert(
            schema.field_by_name("metallic").unwrap().id,
            ReflectValue::F64(1.0),
        );
        (schema.apply)(&mut world, entity, &patch).unwrap();
        let material = world.get::<MaterialAsset>(entity).unwrap();
        assert_eq!((material.roughness, material.metallic), (0.2, 1.0));
    }

    /// Every preset is a value the schema accepts field by field, so the editor's ordinary field writes can apply it.
    #[test]
    fn every_preset_is_valid_through_the_schema() {
        let schema = material_asset_schema();
        let mut world = somnium_ecs::World::new();
        for preset in MATERIAL_PRESETS {
            let entity = world.spawn((preset.sample(),));
            let values = (schema.snapshot)(&world, entity).unwrap();
            for field in &schema.fields {
                field.validate(&values[&field.id]).unwrap_or_else(|error| panic!("{}.{}: {error}", preset.name, field.name));
            }
        }
    }

    #[test]
    fn a_preset_keeps_textures_and_a_textured_base_colour() {
        let textured = MaterialAsset {
            base_color: LinearColor([0.9, 0.1, 0.1]),
            albedo_map: AssetId::from_raw(7),
            normal_map: AssetId::from_raw(8),
            height_map: AssetId::from_raw(9),
            transmission: 0.6,
            alpha_cutoff: 0.3,
            foliage: true,
            ..Default::default()
        };
        let glass = MATERIAL_PRESETS.iter().find(|p| p.name == "Glass").unwrap();
        let out = glass.applied_to(&textured);
        assert_eq!(out.base_color, textured.base_color, "a base-colour texture keeps its tint");
        assert_eq!((out.albedo_map, out.normal_map, out.height_map), (textured.albedo_map, textured.normal_map, textured.height_map));
        assert_eq!((out.alpha_cutoff, out.foliage), (0.3, true), "cut-out and foliage settings are not the preset's");
        assert_eq!((out.alpha_mode, out.opacity, out.double_sided, out.transmission), (AlphaMode::Blend, 0.1, true, 0.0));
        // Untextured, the preset's colour comes through; a later preset undoes an earlier one's blending.
        let metal = MATERIAL_PRESETS.iter().find(|p| p.name == "Metal").unwrap();
        let plain = metal.applied_to(&glass.sample());
        assert_eq!(plain.base_color, LinearColor(metal.base_color));
        assert_eq!((plain.alpha_mode, plain.opacity, plain.double_sided), (AlphaMode::Opaque, 1.0, false));
    }

    #[test]
    fn presets_are_distinct_and_named() {
        let mut names: Vec<_> = MATERIAL_PRESETS.iter().map(|p| p.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), MATERIAL_PRESETS.len());
        for (i, a) in MATERIAL_PRESETS.iter().enumerate() {
            assert!(!a.description.is_empty());
            for b in &MATERIAL_PRESETS[i + 1..] {
                assert_ne!(a.sample(), b.sample(), "{} and {} would look the same", a.name, b.name);
            }
        }
    }

    #[test]
    fn create_refuses_to_overwrite() {
        let path = temp("no-overwrite");
        fs::write(&path, "mine").unwrap();
        assert!(create_material(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "mine");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn gltf_import_writes_editable_material_and_embedded_texture_siblings() {
        let root = std::env::temp_dir().join(format!(
            "somnium-gltf-materials-{}",
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        let scene = crate::LoadedScene {
            textures: vec![crate::LoadedTexture {
                data: vec![255, 0, 0, 255],
                width: 1,
                height: 1,
            }],
            materials: vec![crate::LoadedMaterial {
                name: "Polished Steel".into(),
                base_color: [0.7, 0.75, 0.8, 1.0],
                roughness: 0.2,
                metallic: 1.0,
                albedo_map: Some(0),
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
            }],
            ..Default::default()
        };
        let ids = materialize_gltf_assets(&scene, "C:/outside/model.glb", &root).unwrap();
        assert_eq!(ids.len(), 1);
        let sommat = fs::read_dir(root.join("Imported/model"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|e| e == "sommat"))
            .unwrap();
        let material = load_material(sommat).unwrap();
        assert_eq!((material.roughness, material.metallic), (0.2, 1.0));
        assert_ne!(material.albedo_map, AssetId::NONE);
        assert_eq!(
            fs::read_dir(root.join("Imported/model"))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().is_some_and(|e| e == "png"))
                .count(),
            1
        );
        let _ = fs::remove_dir_all(root);
    }
}
