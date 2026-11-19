//! GPU upload reuse for authored glTF sources within one renderer lifetime.
//! Metadata stamps match the asset watcher's invalidation contract. Only the
//! JSON header is read from GLBs; large embedded buffers are never hashed here.
use somnium_renderer::renderer::UploadedNode;
use std::{
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
    time::SystemTime,
};

const MAX_DEPENDENCIES: usize = 4096;
const MAX_JSON_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    length: u64,
    modified: SystemTime,
}

fn file_stamp(path: &Path) -> Option<Option<FileStamp>> {
    // A packed copy's files have no metadata of their own: the length is the pack's record of the file and the time
    // is the pack's, which moves only with a new build. A run that mounts no packs asks the disk once, as before.
    if somnium_vfs::mounted()
        && let Some(length) = somnium_vfs::len(path)
    {
        return Some(Some(FileStamp {
            length,
            modified: somnium_vfs::modified(path)?,
        }));
    }
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => Some(Some(FileStamp {
            length: meta.len(),
            modified: meta.modified().ok()?,
        })),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(None),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SourceStamp {
    source: PathBuf,
    files: BTreeMap<PathBuf, Option<FileStamp>>,
}

impl SourceStamp {
    /// Unsupported or unreadable sources simply bypass the cache; the importer
    /// retains responsibility for reporting its own useful loading errors.
    pub(super) fn read(source: &Path) -> Option<Self> {
        let source = somnium_vfs::canonicalize(source).ok()?;
        let mut files = BTreeMap::new();
        let stamp = file_stamp(&source)??;
        let mut stream = somnium_vfs::open(&source).ok()?;
        let mut json = Vec::new();
        if source.extension()?.eq_ignore_ascii_case("glb") {
            let mut header = [0_u8; 20];
            stream.read_exact(&mut header).ok()?;
            let word = |offset: usize| {
                u32::from_le_bytes([
                    header[offset],
                    header[offset + 1],
                    header[offset + 2],
                    header[offset + 3],
                ])
            };
            if &header[..4] != b"glTF" || word(4) != 2 || &header[16..20] != b"JSON" {
                return None;
            }
            let length = u64::from(word(12));
            if length > MAX_JSON_BYTES || length + 20 > stamp.length {
                return None;
            }
            stream.take(length).read_to_end(&mut json).ok()?;
        } else if source.extension()?.eq_ignore_ascii_case("gltf") {
            if stamp.length > MAX_JSON_BYTES {
                return None;
            }
            stream.read_to_end(&mut json).ok()?;
        } else {
            return None;
        }
        files.insert(source.clone(), Some(stamp));
        let document: serde_json::Value = serde_json::from_slice(&json).ok()?;
        let parent = source.parent()?;
        for group in ["buffers", "images"] {
            for value in document
                .get(group)
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(uri) = value.get("uri").and_then(serde_json::Value::as_str) else {
                    continue;
                };
                if uri.starts_with("data:") {
                    continue;
                }
                let dependency = parent.join(decode_uri(uri)?);
                let dependency_stamp = file_stamp(&dependency)??;
                files.insert(dependency, Some(dependency_stamp));
                if group == "images" {
                    // Match somnium_asset::sidecar_alpha_path, but retain the
                    // absent candidate too so a newly added mask invalidates.
                    let uri = uri.replace("%20", " ");
                    let image = parent.join(uri);
                    let name = image.file_name()?.to_str()?;
                    if let Some((before, after)) = name.split_once("_diff") {
                        let after = after.rsplit_once('.').map_or("", |(stem, _)| stem);
                        let mask = image.with_file_name(format!("{before}_alpha{after}.png"));
                        let stamp = file_stamp(&mask)?;
                        files.insert(mask, stamp);
                    }
                }
                if files.len() > MAX_DEPENDENCIES {
                    return None;
                }
            }
        }
        let result = Self { source, files };
        result.is_current().then_some(result)
    }

    pub(super) fn is_current(&self) -> bool {
        self.files
            .iter()
            .all(|(path, expected)| file_stamp(path).as_ref() == Some(expected))
    }
}

fn decode_uri(uri: &str) -> Option<String> {
    // Remote/file URI schemes use importer-specific resolution; do not guess.
    if uri.contains(':') {
        return None;
    }
    let bytes = uri.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let high = (*bytes.get(i + 1)? as char).to_digit(16)?;
            let low = (*bytes.get(i + 2)? as char).to_digit(16)?;
            decoded.push((high * 16 + low) as u8);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

struct Entry {
    stamp: SourceStamp,
    nodes: Vec<UploadedNode>,
    /// The parts (uploaded-node ordinals) whose materials have their textures;
    /// `None` is every part. A level uploads textures only for what it uses.
    textured: Option<std::collections::HashSet<usize>>,
}

/// Uploads are owned by the open scene: an entry lives until a scene switch
/// that no longer references its source hands it back
/// ([`ImportedUploadCache::retain_sources`]). There is deliberately no size
/// cap — forgetting an entry used to be the only "eviction", and that leaked
/// its geometry and textures for the rest of the session.
#[derive(Default)]
pub(super) struct ImportedUploadCache {
    sources: BTreeMap<PathBuf, Entry>,
}

impl ImportedUploadCache {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(super) fn get(&mut self, stamp: &SourceStamp) -> Option<Vec<UploadedNode>> {
        let entry = self.sources.get(&stamp.source)?;
        (entry.stamp == *stamp).then(|| entry.nodes.clone())
    }

    pub(super) fn insert(
        &mut self,
        stamp: SourceStamp,
        nodes: &[UploadedNode],
        textured: Option<std::collections::HashSet<usize>>,
    ) {
        if nodes.is_empty() || !stamp.is_current() {
            return;
        }
        self.sources.insert(
            stamp.source.clone(),
            Entry {
                stamp,
                nodes: nodes.to_vec(),
                textured,
            },
        );
    }

    /// Of `parts`, those whose textures were not uploaded with this source.
    pub(super) fn untextured(
        &self,
        stamp: &SourceStamp,
        parts: &std::collections::HashSet<usize>,
    ) -> std::collections::HashSet<usize> {
        match self.sources.get(&stamp.source) {
            Some(Entry { stamp: current, textured: Some(done), .. }) if current == stamp => {
                parts.difference(done).copied().collect()
            }
            _ => Default::default(),
        }
    }

    /// Record that `parts` now have their textures.
    pub(super) fn mark_textured(&mut self, stamp: &SourceStamp, parts: &std::collections::HashSet<usize>) {
        if let Some(Entry { stamp: current, textured: Some(done), .. }) = self.sources.get_mut(&stamp.source)
            && current == stamp
        {
            done.extend(parts.iter().copied());
        }
    }

    /// Drop every entry whose canonical source is not in `keep` or whose files
    /// changed on disk, returning the dropped uploads for the caller to release.
    pub(super) fn retain_sources(
        &mut self,
        keep: &std::collections::HashSet<PathBuf>,
    ) -> Vec<UploadedNode> {
        let mut released = Vec::new();
        self.sources.retain(|source, entry| {
            let kept = keep.contains(source) && entry.stamp.is_current();
            if !kept {
                released.append(&mut entry.nodes);
            }
            kept
        });
        released
    }

    /// Forget one canonical source, returning its uploads for the caller to release (streamed meshes no cell uses).
    pub(super) fn remove(&mut self, source: &std::path::Path) -> Option<Vec<UploadedNode>> {
        self.sources.remove(source).map(|entry| entry.nodes)
    }

    /// The canonical sources uploaded now (a streaming reader skips decoding these).
    pub(super) fn source_paths(&self) -> std::collections::HashSet<PathBuf> {
        self.sources.keys().cloned().collect()
    }

    /// Vertex offsets still owned by retained entries.
    pub(super) fn vertex_offsets(&self) -> std::collections::HashSet<u32> {
        self.sources
            .values()
            .flat_map(|entry| entry.nodes.iter().map(|node| node.vertex_offset))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "somnium-import-cache-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("leaf_diff.png"), b"image").unwrap();
            std::fs::write(path.join("mesh.bin"), b"geometry").unwrap();
            std::fs::write(path.join("mesh.gltf"), br#"{"asset":{"version":"2.0"},"buffers":[{"uri":"mesh.bin"}],"images":[{"uri":"leaf_diff.png"}]}"#).unwrap();
            Self(path)
        }
        fn stamp(&self) -> SourceStamp {
            SourceStamp::read(&self.0.join("mesh.gltf")).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            // Only this fixture's known leaves, never a recursive delete.
            for name in ["mesh.gltf", "mesh.bin", "leaf_diff.png", "leaf_alpha.png"] {
                let _ = std::fs::remove_file(self.0.join(name));
            }
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    #[test]
    fn source_buffer_texture_and_new_alpha_invalidate_uploads() {
        let fixture = Fixture::new();
        let first = fixture.stamp();
        assert_eq!(first, fixture.stamp());
        for (name, bytes) in [
            ("mesh.bin", b"changed geometry".as_slice()),
            ("leaf_diff.png", b"changed image"),
            ("leaf_alpha.png", b"new mask"),
        ] {
            let before = fixture.stamp();
            std::fs::write(fixture.0.join(name), bytes).unwrap();
            assert!(!before.is_current());
            assert_ne!(before, fixture.stamp());
        }
        let before = fixture.stamp();
        let path = fixture.0.join("mesh.gltf");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.push(b' ');
        std::fs::write(path, bytes).unwrap();
        assert!(!before.is_current());
    }

    #[test]
    fn a_source_only_a_pack_holds_has_a_stamp_that_stays_current() {
        let fixture = Fixture::new();
        let pack = fixture.0.join("content.pak");
        let files = ["mesh.gltf", "mesh.bin", "leaf_diff.png"].map(|name| (name.to_string(), fixture.0.join(name)));
        somnium_vfs::write_pack(&pack, &files).unwrap();
        // The copy as shipped: a folder with nothing loose in it, and the pack mounted for it.
        let copy = fixture.0.join("copy");
        std::fs::create_dir_all(&copy).unwrap();
        somnium_vfs::mount(&copy, &[pack.clone()]).unwrap();
        let stamp = SourceStamp::read(&copy.join("MESH.gltf")).expect("a packed source has a stamp");
        assert_eq!(stamp.source, copy.join("mesh.gltf"), "keyed as the pack wrote it, however the scene spelt it");
        assert_eq!(stamp.files.len(), 4, "the source, its buffer, its image and the mask it does not have");
        assert!(stamp.is_current());
        assert_eq!(stamp, SourceStamp::read(&copy.join("mesh.gltf")).unwrap());
        let _ = std::fs::remove_file(pack);
        let _ = std::fs::remove_dir(copy);
    }

    #[test]
    fn warm_upload_reuses_nodes_and_renderer_reset_discards_them() {
        let fixture = Fixture::new();
        let stamp = fixture.stamp();
        let node = UploadedNode {
            entity_name: "tree".into(),
            vertex_offset: 71,
            index_offset: 93,
            index_count: 24,
            material_id: 8,
            material_index: 0,
            transform: glam::Mat4::IDENTITY,
        };
        let mut cache = ImportedUploadCache::default();
        cache.insert(stamp.clone(), &[node], None);
        let hit = cache.get(&fixture.stamp()).unwrap();
        assert_eq!(
            (
                hit[0].vertex_offset,
                hit[0].index_offset,
                hit[0].material_id
            ),
            (71, 93, 8)
        );
        cache.clear();
        assert!(cache.get(&stamp).is_none());
    }

    #[test]
    fn a_source_uploaded_for_some_parts_names_the_parts_still_without_textures() {
        let fixture = Fixture::new();
        let stamp = fixture.stamp();
        let node = UploadedNode {
            entity_name: "bank part".into(),
            vertex_offset: 1,
            index_offset: 2,
            index_count: 3,
            material_id: 4,
            material_index: 0,
            transform: glam::Mat4::IDENTITY,
        };
        let set = |parts: &[usize]| parts.iter().copied().collect::<std::collections::HashSet<_>>();
        let mut cache = ImportedUploadCache::default();
        cache.insert(stamp.clone(), &[node.clone(), node.clone(), node.clone()], Some(set(&[0])));
        assert_eq!(cache.untextured(&stamp, &set(&[0, 2])), set(&[2]));
        cache.mark_textured(&stamp, &set(&[2]));
        assert!(cache.untextured(&stamp, &set(&[0, 2])).is_empty());
        cache.insert(stamp.clone(), &[node], None);
        assert!(cache.untextured(&stamp, &set(&[0, 1, 2])).is_empty(), "uploaded whole, every part has its textures");
    }

    #[test]
    fn a_scene_switch_hands_back_only_sources_the_next_scene_does_not_use() {
        let fixture = Fixture::new();
        let stamp = fixture.stamp();
        let node = |vertex_offset| UploadedNode {
            entity_name: "rock".into(),
            vertex_offset,
            index_offset: 0,
            index_count: 3,
            material_id: 4,
            material_index: 0,
            transform: glam::Mat4::IDENTITY,
        };
        let mut cache = ImportedUploadCache::default();
        cache.insert(stamp.clone(), &[node(10), node(20)], None);

        let keep: std::collections::HashSet<_> = [stamp.source.clone()].into();
        assert!(cache.retain_sources(&keep).is_empty(), "shared source stays resident");
        assert_eq!(cache.vertex_offsets(), [10, 20].into());

        let released = cache.retain_sources(&Default::default());
        assert_eq!(released.iter().map(|n| n.vertex_offset).collect::<Vec<_>>(), [10, 20]);
        assert!(cache.get(&stamp).is_none() && cache.vertex_offsets().is_empty());

        cache.insert(stamp.clone(), &[node(30)], None);
        std::fs::write(fixture.0.join("mesh.bin"), b"edited on disk").unwrap();
        assert_eq!(cache.retain_sources(&keep).len(), 1, "a stale upload is released too");
    }
}
