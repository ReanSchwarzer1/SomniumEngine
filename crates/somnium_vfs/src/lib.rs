//! Packed game data. A player's build of a game ships its content in a few pack files instead of thousands of loose
//! files a player can open (TSF's Steam playtest copy, 19 Nov 2026). Mounted packs answer first; a path no pack holds is
//! read from the disk, so a run that mounts nothing (the editor, development, tests) reads exactly as before.
//!
//! A pack is `MAGIC`, then the files' bytes, then an index, then a trailer of the index's offset and length (two u64,
//! little-endian). The index is a u32 count, then per file: a u16 path length, the UTF-8 path, its offset, its length and
//! a stamp of its content (u64 each; the stamp is what `modified` answers with, so a file reads as changed only when
//! its bytes changed, not whenever its pack is rewritten). Paths are relative to the folder the pack is mounted for, with forward slashes; lookups ignore case, as
//! Windows does. Files of `ALIGN` and more start on an `ALIGN` boundary, so SteamPipe, which patches in 1 MiB chunks,
//! finds them unchanged when files before them grow or shrink. `write_pack` here and the game's packager write the same.
//!
//! Each file's bytes, and the index, are scrambled with `KEY` (byte `n` of a file is XORed with `KEY[n % KEY_LEN]`), so
//! a pack doesn't show its pictures, models and file names to a hex viewer or a file-carving tool. That hides them from
//! a look; it is not encryption, since the key ships in the game.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

pub const MAGIC: &[u8; 8] = b"SOMPAK02";
pub const ALIGN: u64 = 1 << 20;
/// The scramble's key length: a prime, so the key never lines up with a format's 4- or 8-byte fields.
pub const KEY_LEN: usize = 251;
/// The scramble's key: `KEY[i] = ((i * 73 + 41) & 0xFF) ^ 0xA5`. The game's packager computes the same.
pub const KEY: [u8; KEY_LEN] = {
    let mut key = [0u8; KEY_LEN];
    let mut i = 0;
    while i < KEY_LEN {
        key[i] = ((i * 73 + 41) & 0xFF) as u8 ^ 0xA5;
        i += 1;
    }
    key
};

/// Scramble or unscramble (the same step) bytes that start `at` bytes into their file.
fn scramble(bytes: &mut [u8], at: u64) {
    let phase = (at % KEY_LEN as u64) as usize;
    for (byte, key) in bytes.iter_mut().zip(KEY.iter().cycle().skip(phase)) {
        *byte ^= key;
    }
}

/// Read and seek, for a file opened in a pack or on the disk.
pub trait ReadSeek: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeek for T {}

#[derive(Clone, Copy)]
struct Entry {
    pack: usize,
    offset: u64,
    len: u64,
    /// A number that changes when the file's bytes do (the packager's hash of them).
    stamp: u64,
}

struct Mount {
    /// The folder the packs are mounted for, normalised (lower case, forward slashes, no trailing slash).
    root: String,
    root_path: PathBuf,
    packs: Vec<Arc<File>>,
    files: HashMap<String, Entry>,
    /// Each file's and folder's path as the pack wrote it, by its lower-case key.
    names: HashMap<String, String>,
    /// Each folder in the packs and the names directly in it, as written (folders included).
    dirs: BTreeMap<String, BTreeSet<String>>,
}

static MOUNTS: RwLock<Vec<Mount>> = RwLock::new(Vec::new());
static MISSES: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// A path as the packs key it: absolute, `\\?\` dropped, `.` and `..` resolved, forward slashes, lower case.
fn normalise(path: &Path) -> String {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map(|dir| dir.join(path)).unwrap_or_else(|_| path.to_path_buf())
    };
    let text = absolute.to_string_lossy();
    let text = text.strip_prefix(r"\\?\UNC\").map(|rest| format!(r"\\{rest}")).unwrap_or_else(|| {
        text.strip_prefix(r"\\?\").unwrap_or(&text).to_string()
    });
    let mut parts: Vec<String> = Vec::new();
    // How many leading parts a `..` cannot remove: the drive or share, since Windows keeps `..` at the root.
    let mut floor = 0;
    for component in Path::new(&text).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if parts.len() > floor {
                    parts.pop();
                }
            }
            Component::Prefix(prefix) => {
                parts.push(prefix.as_os_str().to_string_lossy().into_owned());
                floor = parts.len();
            }
            Component::RootDir => {}
            Component::Normal(name) => parts.push(name.to_string_lossy().into_owned()),
        }
    }
    parts.join("/").to_lowercase()
}

/// The mount a path is under and its key in it.
fn find<'a>(mounts: &'a [Mount], path: &Path) -> Option<(&'a Mount, String)> {
    // Nothing mounted (the editor, development, tests): the disk answers, and a check that runs every frame pays for
    // no path work here.
    if mounts.is_empty() {
        return None;
    }
    let full = normalise(path);
    mounts.iter().find_map(|mount| {
        if full == mount.root {
            Some((mount, String::new()))
        } else {
            full.strip_prefix(&mount.root).and_then(|rest| rest.strip_prefix('/')).map(|key| (mount, key.to_string()))
        }
    })
}

/// Mount every `*.pak` in `packs` (by name, in order) for `root`: reads under `root` look in them first. Mounting the
/// same root again replaces its packs. Returns how many files the packs hold.
pub fn mount_dir(root: &Path, packs: &Path) -> io::Result<usize> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(packs)?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("pak")))
        .collect();
    files.sort();
    mount(root, &files)
}

/// Mount these pack files for `root` (a later pack wins over an earlier one for the same path). `canonicalize` answers
/// a packed path under `root` exactly as it is given here, so a game that compares canonical paths mounts its
/// canonical root.
pub fn mount(root: &Path, packs: &[PathBuf]) -> io::Result<usize> {
    let mut mount = Mount {
        root: normalise(root),
        root_path: root.to_path_buf(),
        packs: Vec::new(),
        files: HashMap::new(),
        names: HashMap::new(),
        dirs: BTreeMap::new(),
    };
    for (index, path) in packs.iter().enumerate() {
        let file = File::open(path)?;
        for (name, offset, len, stamp) in read_index(&file).map_err(|error| {
            io::Error::new(error.kind(), format!("{}: {error}", path.display()))
        })? {
            let key = name.to_lowercase();
            // Every folder above the file lists it, and its own folders.
            let mut parent = String::new();
            let mut rest = name.as_str();
            while let Some((head, tail)) = rest.split_once('/') {
                mount.dirs.entry(parent.to_lowercase()).or_default().insert(head.to_string());
                parent = if parent.is_empty() { head.to_string() } else { format!("{parent}/{head}") };
                mount.names.entry(parent.to_lowercase()).or_insert_with(|| parent.clone());
                rest = tail;
            }
            mount.dirs.entry(parent.to_lowercase()).or_default().insert(rest.to_string());
            mount.names.insert(key.clone(), name.clone());
            mount.files.insert(key, Entry { pack: index, offset, len, stamp });
        }
        mount.packs.push(Arc::new(file));
    }
    let count = mount.files.len();
    tracing::info!(root = %root.display(), packs = packs.len(), files = count, "Packed content mounted");
    let mut mounts = MOUNTS.write().unwrap_or_else(std::sync::PoisonError::into_inner);
    mounts.retain(|other| other.root != mount.root);
    mounts.push(mount);
    Ok(count)
}

/// Whether any packs are mounted.
pub fn mounted() -> bool {
    !MOUNTS.read().unwrap_or_else(std::sync::PoisonError::into_inner).is_empty()
}

/// The (path, offset, length) of every file in an open pack.
fn read_index(file: &File) -> io::Result<Vec<(String, u64, u64, u64)>> {
    let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, format!("not a pack ({what})"));
    let size = file.metadata()?.len();
    if size < 24 {
        return Err(bad("too short"));
    }
    let mut magic = [0u8; 8];
    read_at(file, &mut magic, 0)?;
    if &magic != MAGIC {
        return Err(bad("magic"));
    }
    let mut trailer = [0u8; 16];
    read_at(file, &mut trailer, size - 16)?;
    let offset = u64::from_le_bytes(trailer[..8].try_into().unwrap());
    let len = u64::from_le_bytes(trailer[8..].try_into().unwrap());
    if offset.checked_add(len).is_none_or(|end| end > size - 16) {
        return Err(bad("index out of range"));
    }
    let mut index = vec![0u8; len as usize];
    read_at(file, &mut index, offset)?;
    scramble(&mut index, 0);
    let mut at = 0usize;
    let take = |at: &mut usize, n: usize| -> io::Result<&[u8]> {
        let slice = index.get(*at..*at + n).ok_or_else(|| bad("index truncated"))?;
        *at += n;
        Ok(slice)
    };
    let count = u32::from_le_bytes(take(&mut at, 4)?.try_into().unwrap()) as usize;
    let mut out = Vec::with_capacity(count.min(1 << 20));
    for _ in 0..count {
        let name_len = u16::from_le_bytes(take(&mut at, 2)?.try_into().unwrap()) as usize;
        let name = std::str::from_utf8(take(&mut at, name_len)?).map_err(|_| bad("path not UTF-8"))?.to_string();
        // A path as the packager writes them. An empty, `.` or `..` part would list a folder inside itself, and a walk
        // over it would never end (an empty name, and a leading, trailing or doubled slash, each have an empty part).
        if name.contains('\\') || name.split('/').any(|part| part.is_empty() || part == "." || part == "..") {
            return Err(bad("path"));
        }
        let file_offset = u64::from_le_bytes(take(&mut at, 8)?.try_into().unwrap());
        let file_len = u64::from_le_bytes(take(&mut at, 8)?.try_into().unwrap());
        let stamp = u64::from_le_bytes(take(&mut at, 8)?.try_into().unwrap());
        if file_offset.checked_add(file_len).is_none_or(|end| end > offset) {
            return Err(bad("file out of range"));
        }
        out.push((name, file_offset, file_len, stamp));
    }
    Ok(out)
}

#[cfg(windows)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut done = 0;
    while done < buf.len() {
        let n = file.seek_read(&mut buf[done..], offset + done as u64)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        done += n;
    }
    Ok(())
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

/// A file inside a pack, read and seeked without moving any shared cursor.
struct PackReader {
    file: Arc<File>,
    start: u64,
    len: u64,
    at: u64,
}

impl Read for PackReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(self.len.saturating_sub(self.at) as usize);
        if n == 0 {
            return Ok(0);
        }
        read_at(&self.file, &mut buf[..n], self.start + self.at)?;
        scramble(&mut buf[..n], self.at);
        self.at += n as u64;
        Ok(n)
    }
}

impl Seek for PackReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let next = match to {
            SeekFrom::Start(n) => n as i128,
            SeekFrom::End(n) => self.len as i128 + n as i128,
            SeekFrom::Current(n) => self.at as i128 + n as i128,
        };
        if next < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"));
        }
        self.at = next as u64;
        Ok(self.at)
    }
}

/// A file a pack holds: its pack and range.
fn packed(path: &Path) -> Option<(Arc<File>, Entry)> {
    let mounts = MOUNTS.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (mount, key) = find(&mounts, path)?;
    let entry = *mount.files.get(&key)?;
    Some((Arc::clone(&mount.packs[entry.pack]), entry))
}

/// A path under a mounted root that no pack holds and the disk doesn't have either: logged once, since in a packed copy
/// that is a file the packager left out (5 Nov: the navmesh sidecars).
fn note_miss(path: &Path) {
    note(path, true);
}

/// A read (`read` true) or an existence check that found nothing under a mounted root. Each path is kept once for
/// `misses`; a failed read is also logged. With `SOMNIUM_VFS_MISSES` naming a file, each is appended to it as it happens
/// (`read` or `probe`, a tab, the path), so a check run of a packed copy can be compared with the game's own folder.
fn note(path: &Path, read: bool) {
    let mounts = MOUNTS.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, key)) = find(&mounts, path) {
        let line = format!("{}\t{key}", if read { "read" } else { "probe" });
        let mut misses = MISSES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if misses.get_or_insert_with(HashSet::new).insert(line.clone()) {
            if read {
                tracing::warn!(path = %key, "Not in the packs or on the disk");
            }
            if let Some(report) = std::env::var_os("SOMNIUM_VFS_MISSES")
                && let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(report)
            {
                let _ = writeln!(file, "{line}");
            }
        }
    }
}

/// Every path under a mounted root that a read asked for and found nowhere (for a check run).
pub fn misses() -> Vec<String> {
    let misses = MISSES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut out: Vec<String> =
        misses.iter().flatten().filter_map(|line| line.strip_prefix("read\t")).map(str::to_string).collect();
    out.sort();
    out
}

fn disk_or_miss<T>(path: &Path, result: io::Result<T>) -> io::Result<T> {
    if result.as_ref().is_err_and(|error| error.kind() == io::ErrorKind::NotFound) {
        note_miss(path);
    }
    result
}

/// A whole file: from the packs, or the disk.
pub fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    let path = path.as_ref();
    if let Some((file, entry)) = packed(path) {
        let mut bytes = vec![0u8; entry.len as usize];
        read_at(&file, &mut bytes, entry.offset)?;
        scramble(&mut bytes, 0);
        return Ok(bytes);
    }
    disk_or_miss(path, std::fs::read(path))
}

/// A whole file as UTF-8 text.
pub fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    String::from_utf8(read(path)?).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// A file to read and seek in: from the packs, or the disk.
pub fn open(path: impl AsRef<Path>) -> io::Result<Box<dyn ReadSeek>> {
    let path = path.as_ref();
    if let Some((file, entry)) = packed(path) {
        return Ok(Box::new(PackReader { file, start: entry.offset, len: entry.len, at: 0 }));
    }
    disk_or_miss(path, File::open(path)).map(|file| Box::new(file) as Box<dyn ReadSeek>)
}

/// A file's length, from the packs or the disk.
pub fn len(path: impl AsRef<Path>) -> Option<u64> {
    let path = path.as_ref();
    packed(path).map(|(_, entry)| entry.len).or_else(|| std::fs::metadata(path).ok().filter(|m| m.is_file()).map(|m| m.len()))
}

/// Whether a file is in the packs or on the disk.
pub fn is_file(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    let found = packed(path).is_some() || path.is_file();
    if !found {
        note(path, false);
    }
    found
}

/// Whether a folder is in the packs or on the disk.
pub fn is_dir(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    packed_dir(path) || path.is_dir()
}

fn packed_dir(path: &Path) -> bool {
    let mounts = MOUNTS.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    find(&mounts, path).is_some_and(|(mount, key)| mount.dirs.contains_key(&key))
}

/// Whether a file or folder is in the packs or on the disk.
pub fn exists(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    let found = packed(path).is_some() || packed_dir(path) || path.exists();
    if !found {
        note(path, false);
    }
    found
}

/// When a file last changed, for telling whether it has: a loose file's own time. A packed file has no time of its
/// own, so it answers with its content stamp as a time: the same from build to build while its bytes are the same, so
/// a cache keyed on it survives an update that rewrote the pack around it.
pub fn modified(path: impl AsRef<Path>) -> Option<SystemTime> {
    let path = path.as_ref();
    {
        let mounts = MOUNTS.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((mount, key)) = find(&mounts, path)
            && let Some(entry) = mount.files.get(&key)
        {
            // Microseconds since 1970 from the stamp's upper bits: a time only in that it differs when the bytes do.
            return Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_micros(entry.stamp >> 14));
        }
    }
    std::fs::metadata(path).and_then(|meta| meta.modified()).ok()
}

/// `Path::canonicalize` for a path that may be only in a pack. A path on the disk comes back exactly as
/// `std::fs::canonicalize` gives it; a packed file or folder comes back as its mount's root (as the game gave it, so
/// already canonical there) joined with the path as the pack wrote it. Anything else is the disk's error.
pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let path = path.as_ref();
    match std::fs::canonicalize(path) {
        Ok(found) => Ok(found),
        Err(error) => {
            let packed = {
                let mounts = MOUNTS.read().unwrap_or_else(std::sync::PoisonError::into_inner);
                find(&mounts, path).and_then(|(mount, key)| {
                    mount.names.get(&key).map(|name| {
                        let mut out = mount.root_path.clone();
                        out.extend(name.split('/'));
                        out
                    })
                })
            };
            match packed {
                Some(found) => Ok(found),
                None => disk_or_miss(path, Err(error)),
            }
        }
    }
}

/// What a folder holds, from the packs and the disk together: full paths, files and folders, sorted, each once.
pub fn read_dir(path: impl AsRef<Path>) -> io::Result<Vec<PathBuf>> {
    let path = path.as_ref();
    let mut names: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut found = false;
    {
        let mounts = MOUNTS.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((mount, key)) = find(&mounts, path)
            && let Some(children) = mount.dirs.get(&key)
        {
            found = true;
            for name in children {
                names.insert(name.to_lowercase(), path.join(name));
            }
        }
    }
    match std::fs::read_dir(path) {
        Ok(entries) => {
            for entry in entries.flatten() {
                names.entry(entry.file_name().to_string_lossy().to_lowercase()).or_insert_with(|| entry.path());
            }
        }
        Err(error) if !found => return disk_or_miss(path, Err(error)),
        Err(_) => {}
    }
    Ok(names.into_values().collect())
}

/// Every file under a folder, from the packs and the disk, as full paths (sorted).
pub fn walk_files(path: impl AsRef<Path>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![path.as_ref().to_path_buf()];
    while let Some(dir) = stack.pop() {
        for child in read_dir(&dir).unwrap_or_default() {
            if is_dir(&child) {
                stack.push(child);
            } else {
                out.push(child);
            }
        }
    }
    out.sort();
    out
}

/// A path as one key whether it is in a pack or on the disk: absolute, `\?\` dropped, `.` and `..` resolved, forward
/// slashes, lower case. In place of `canonicalize`, which fails for a file only a pack holds.
pub fn normalised(path: impl AsRef<Path>) -> String {
    normalise(path.as_ref())
}

/// The roots packs are mounted for (for a log or a check).
pub fn roots() -> Vec<PathBuf> {
    MOUNTS.read().unwrap_or_else(std::sync::PoisonError::into_inner).iter().map(|m| m.root_path.clone()).collect()
}

/// Write a pack of `files` ((path in the pack, source on the disk), any order): sorted by path, files of `ALIGN` and
/// more on `ALIGN` boundaries. The game's packager writes the same format; this one serves tests and tools.
pub fn write_pack(out: &Path, files: &[(String, PathBuf)]) -> io::Result<()> {
    let mut sorted: Vec<&(String, PathBuf)> = files.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut pack = io::BufWriter::new(File::create(out)?);
    pack.write_all(MAGIC)?;
    let mut at = MAGIC.len() as u64;
    let mut index = Vec::new();
    index.extend_from_slice(&(sorted.len() as u32).to_le_bytes());
    for (name, source) in sorted {
        let mut bytes = std::fs::read(source)?;
        // FNV-1a of the bytes (the game's packager uses the start of their SHA-256; any hash of the content serves).
        let stamp = bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3));
        scramble(&mut bytes, 0);
        if bytes.len() as u64 >= ALIGN && at % ALIGN != 0 {
            let pad = ALIGN - at % ALIGN;
            pack.write_all(&vec![0u8; pad as usize])?;
            at += pad;
        }
        pack.write_all(&bytes)?;
        let name = name.replace('\\', "/");
        index.extend_from_slice(&(name.len() as u16).to_le_bytes());
        index.extend_from_slice(name.as_bytes());
        index.extend_from_slice(&at.to_le_bytes());
        index.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        index.extend_from_slice(&stamp.to_le_bytes());
        at += bytes.len() as u64;
    }
    scramble(&mut index, 0);
    pack.write_all(&index)?;
    pack.write_all(&at.to_le_bytes())?;
    pack.write_all(&(index.len() as u64).to_le_bytes())?;
    pack.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packed_file_reads_like_the_loose_one_and_the_disk_answers_the_rest() {
        let dir = std::env::temp_dir().join(format!("somnium-vfs-{}", std::process::id()));
        let loose = dir.join("game");
        std::fs::create_dir_all(loose.join("assets/ui")).unwrap();
        std::fs::create_dir_all(loose.join("scenes")).unwrap();
        std::fs::write(loose.join("assets/ui/Mark.png"), b"mark").unwrap();
        std::fs::write(loose.join("scenes/town.scene.json.nav.bin"), vec![7u8; 3_000_000]).unwrap();
        let pack = dir.join("content.pak");
        write_pack(&pack, &[
            ("assets/ui/Mark.png".into(), loose.join("assets/ui/Mark.png")),
            ("scenes/town.scene.json.nav.bin".into(), loose.join("scenes/town.scene.json.nav.bin")),
        ])
        .unwrap();
        // The copy as shipped: the packs and nothing loose but what stays on the disk.
        let copy = dir.join("copy");
        std::fs::create_dir_all(copy.join("saves")).unwrap();
        std::fs::write(copy.join("saves/options.json"), b"{}").unwrap();
        assert_eq!(mount(&copy, &[pack.clone()]).unwrap(), 2);
        assert_eq!(read(copy.join("assets/ui/Mark.png")).unwrap(), b"mark");
        assert_eq!(read(copy.join("ASSETS\\ui\\mark.png")).unwrap(), b"mark", "case and slashes as Windows takes them");
        assert_eq!(read(copy.join("scenes/./../scenes/town.scene.json.nav.bin")).unwrap().len(), 3_000_000);
        #[cfg(windows)]
        assert_eq!(normalise(Path::new("C:/game/../../game/x")), "c:/game/x", "`..` stops at the drive, as Windows does");
        assert_eq!(normalise(&copy.join("a/b/../../c")), normalise(&copy.join("c")));
        assert_eq!(len(copy.join("scenes/town.scene.json.nav.bin")), Some(3_000_000));
        let mut reader = open(copy.join("scenes/town.scene.json.nav.bin")).unwrap();
        reader.seek(SeekFrom::End(-2)).unwrap();
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, vec![7u8, 7]);
        // In the pack itself neither the bytes nor the names are readable.
        let raw = std::fs::read(&pack).unwrap();
        assert!(!raw.windows(4).any(|w| w == b"mark") && !raw.windows(8).any(|w| w == b"Mark.png"));
        assert!(!raw.windows(64).any(|w| w == [7u8; 64]));
        assert!(is_dir(copy.join("assets")) && is_file(copy.join("assets/ui/Mark.png")) && !is_file(copy.join("assets")));
        assert_eq!(read(copy.join("saves/options.json")).unwrap(), b"{}", "what stays loose comes from the disk");
        let listed: Vec<String> = read_dir(&copy).unwrap().iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(listed, vec!["assets", "saves", "scenes"]);
        assert_eq!(walk_files(copy.join("assets")).len(), 1);
        assert_eq!(canonicalize(copy.join("ASSETS/ui/../ui/mark.png")).unwrap(), copy.join("assets").join("ui").join("Mark.png"));
        assert_eq!(canonicalize(copy.join("assets")).unwrap(), copy.join("assets"), "a packed folder too");
        assert_eq!(
            canonicalize(copy.join("saves/options.json")).unwrap(),
            std::fs::canonicalize(copy.join("saves/options.json")).unwrap()
        );
        assert!(canonicalize(copy.join("assets/ui/none.png")).is_err());
        assert!(modified(copy.join("assets/ui/Mark.png")).is_some() && modified(copy.join("saves/options.json")).is_some());
        assert!(exists(copy.join("scenes")) && !exists(copy.join("scenes/none.json")));
        assert!(read(copy.join("assets/ui/gone.png")).is_err());
        assert!(misses().contains(&"assets/ui/gone.png".to_string()), "a file nothing holds is noted");
        // A big file starts on a 1 MiB boundary.
        let index = read_index(&File::open(&pack).unwrap()).unwrap();
        let nav = index.iter().find(|(name, _, _, _)| name.ends_with(".nav.bin")).unwrap();
        assert_eq!(nav.1 % ALIGN, 0);
        MOUNTS.write().unwrap().clear();
        assert!(!is_file(copy.join("assets/ui/Mark.png")), "with nothing mounted only the disk answers");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_pack_whose_index_holds_a_path_with_an_empty_or_dot_part_is_refused() {
        let dir = std::env::temp_dir().join(format!("somnium-vfs-paths-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        let pack = dir.join("bad.pak");
        // `write_pack` writes any name it is given; only a damaged or hand-made pack holds one of these.
        for name in ["assets//a.txt", "assets/sub/", "/assets/a.txt", "", "assets/./a.txt", "assets/../a.txt"] {
            write_pack(&pack, &[(name.to_string(), dir.join("a.txt"))]).unwrap();
            let error = mount(&dir.join("copy"), &[pack.clone()]).expect_err(name);
            assert!(error.to_string().contains("not a pack (path)"), "{name:?}: {error}");
        }
        write_pack(&pack, &[("assets/a.txt".into(), dir.join("a.txt"))]).unwrap();
        assert_eq!(read_index(&File::open(&pack).unwrap()).unwrap().len(), 1, "a normal path still reads");
        let _ = std::fs::remove_dir_all(dir);
    }
}
