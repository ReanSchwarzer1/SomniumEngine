//! Explicit project roots and contained file resolution.
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

/// Private project manifest. Paths are relative to the manifest's directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectManifest {
    pub version: u32,
    pub id: String,
    pub name: String,
    pub content: PathBuf,
    pub scenes: PathBuf,
    pub source_assets: PathBuf,
    pub documents: PathBuf,
    pub cooked: PathBuf,
    pub staging: PathBuf,
    pub saves: PathBuf,
    pub logs: PathBuf,
    pub captures: PathBuf,
    pub runtime: PathBuf,
    /// The game's levels in play order, relative to the project. The editor's
    /// File menu lists them ahead of recent files so every level is always one
    /// click away; when empty it lists the scenes folder instead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub levels: Vec<PathBuf>,
}

/// Resolved project with one authority for source and generated paths.
#[derive(Debug, Clone)]
pub struct ProjectPaths {
    pub root: PathBuf,
    pub manifest: ProjectManifest,
}

impl ProjectPaths {
    pub fn open(root: &Path) -> Result<Self, String> {
        let root = root.canonicalize().map_err(|e| e.to_string())?;
        let bytes = std::fs::read(root.join("game.project.json")).map_err(|e| e.to_string())?;
        let manifest: ProjectManifest =
            serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if manifest.version != 1 || manifest.id.is_empty() {
            return Err("unsupported or unnamed project".into());
        }
        let paths = Self { root, manifest };
        for path in paths.declared_paths() {
            paths.resolve(path)?;
        }
        Ok(paths)
    }

    pub fn declared_paths(&self) -> [&Path; 11] {
        let m = &self.manifest;
        [
            &m.content,
            &m.scenes,
            &m.source_assets,
            &m.documents,
            &m.cooked,
            &m.staging,
            &m.saves,
            &m.logs,
            &m.captures,
            &m.runtime,
            Path::new("backups"),
        ]
    }

    /// Resolve an existing or prospective path, rejecting traversal and junction escapes.
    pub fn resolve(&self, relative: &Path) -> Result<PathBuf, String> {
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
        {
            return Err("project path must be a non-empty relative path without traversal".into());
        }
        if relative.components().any(|c| match c {
            Component::Normal(v) => {
                let text = v.to_string_lossy();
                text.contains(':') || text.ends_with('.') || text.ends_with(' ')
            }
            _ => false,
        }) {
            return Err(
                "project paths may not use alternate streams or ambiguous Windows names".into(),
            );
        }
        let candidate = self.root.join(relative);
        // On the disk on purpose: only a folder on the disk can be a junction. A path only a pack holds climbs to
        // the nearest folder the disk has, the project's own at the furthest, and resolves as it would loose.
        let mut ancestor = candidate.as_path();
        while !ancestor.exists() {
            ancestor = ancestor.parent().ok_or("path has no existing ancestor")?;
        }
        let canonical = ancestor.canonicalize().map_err(|e| e.to_string())?;
        if !canonical.starts_with(&self.root) {
            return Err("project path escapes through a junction or symbolic link".into());
        }
        Ok(candidate)
    }

    pub fn create_directories(&self) -> Result<(), String> {
        for path in self.declared_paths() {
            let resolved = self.resolve(path)?;
            // A folder a packed copy keeps in its packs is not made again, empty, beside them.
            if !somnium_vfs::is_dir(&resolved) {
                std::fs::create_dir_all(resolved).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    /// Scenes the editor offers as levels: the declared `levels` in order, or
    /// else every `*.scene.json` directly in the scenes folder by name, minus
    /// `_`-prefixed scratch scenes. Paths that escape the project are dropped.
    pub fn level_scenes(&self) -> Vec<PathBuf> {
        if !self.manifest.levels.is_empty() {
            return self
                .manifest
                .levels
                .iter()
                .filter_map(|level| self.resolve(level).ok())
                .collect();
        }
        let Ok(dir) = self.resolve(&self.manifest.scenes) else {
            return Vec::new();
        };
        let mut scenes: Vec<PathBuf> = somnium_vfs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".scene.json") && !name.starts_with('_'))
            })
            .collect();
        scenes.sort();
        scenes
    }
}

/// A game's editor launcher, separate from portable content paths.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditorLauncher {
    /// Launcher schema version.
    pub version: u32,
    /// Executable relative to the project directory (or absolute).
    pub executable: PathBuf,
    /// Literal arguments; no shell expansion is performed.
    #[serde(default)]
    pub arguments: Vec<String>,
}

impl ProjectPaths {
    /// Resolve the game-specific editor without replacing its registered schemas.
    /// Executables must remain inside the nearest Cargo workspace/repository.
    pub fn editor_launcher(&self) -> Result<Option<(PathBuf, Vec<String>)>, String> {
        let path = self.root.join("editor.launch.json");
        if !path.exists() {
            return Ok(None);
        }
        let config: EditorLauncher =
            serde_json::from_slice(&std::fs::read(path).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        if config.version != 1 || config.arguments.len() > 32 {
            return Err("unsupported editor launcher".into());
        }
        let executable = self
            .root
            .join(config.executable)
            .canonicalize()
            .map_err(|e| format!("Build the game editor first: {e}"))?;
        let workspace = self
            .root
            .ancestors()
            .find(|p| p.join(".git").exists())
            .or_else(|| {
                self.root
                    .ancestors()
                    .find(|p| p.join("Cargo.toml").is_file())
            })
            .unwrap_or(&self.root);
        if !executable.starts_with(workspace) || !executable.is_file() {
            return Err("editor executable must be a file inside the project workspace".into());
        }
        #[cfg(windows)]
        if !executable
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
        {
            return Err("editor launcher needs a built .exe".into());
        }
        Ok(Some((executable, config.arguments)))
    }

    /// Launch the registered game editor with contained working/content roots.
    pub fn launch_editor(&self) -> Result<u32, String> {
        let (executable, args) = self.editor_launcher()?.ok_or(
            "Project has no editor.launch.json; open it with hello_engine --project <folder>",
        )?;
        let child = std::process::Command::new(executable)
            .args(args)
            .arg("--project")
            .arg(&self.root)
            .current_dir(&self.root)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(child.id())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_parent_absolute_and_junction_escapes() {
        let root =
            std::env::temp_dir().join(format!("somnium-project-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let m = ProjectManifest {
            version: 1,
            id: "test".into(),
            name: "Test".into(),
            content: "assets".into(),
            scenes: "scenes".into(),
            source_assets: "source-assets".into(),
            documents: "data".into(),
            cooked: "cooked".into(),
            staging: "staging".into(),
            saves: "saves".into(),
            logs: "logs".into(),
            captures: "captures".into(),
            runtime: "runtime".into(),
            levels: Vec::new(),
        };
        std::fs::write(
            root.join("game.project.json"),
            serde_json::to_vec(&m).unwrap(),
        )
        .unwrap();
        let project = ProjectPaths::open(&root).unwrap();
        assert!(project.resolve(Path::new("../escape")).is_err());
        assert!(project.resolve(&root).is_err());
        assert!(
            project
                .resolve(Path::new("assets/models/new.glb"))
                .unwrap()
                .starts_with(&project.root)
        );
        std::fs::remove_file(root.join("game.project.json")).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn levels_are_declared_order_or_else_the_scenes_folder() {
        let root = std::env::temp_dir().join(format!("somnium-levels-test-{}", std::process::id()));
        let scenes = root.join("scenes");
        std::fs::create_dir_all(&scenes).unwrap();
        for name in ["b.scene.json", "a.scene.json", "_scratch.scene.json", "notes.txt"] {
            std::fs::write(scenes.join(name), b"{}").unwrap();
        }
        let manifest = |levels: &str| {
            format!(
                r#"{{"version":1,"id":"t","name":"T","content":"assets","scenes":"scenes",
                "source_assets":"s","documents":"d","cooked":"c","staging":"st","saves":"sv",
                "logs":"l","captures":"cp","runtime":"r"{levels}}}"#
            )
        };
        let names = |project: &ProjectPaths| {
            project
                .level_scenes()
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        std::fs::write(root.join("game.project.json"), manifest("")).unwrap();
        let project = ProjectPaths::open(&root).unwrap();
        assert_eq!(names(&project), ["a.scene.json", "b.scene.json"]);
        std::fs::write(
            root.join("game.project.json"),
            manifest(r#","levels":["scenes/b.scene.json","../escape.scene.json","scenes/a.scene.json"]"#),
        )
        .unwrap();
        let project = ProjectPaths::open(&root).unwrap();
        assert_eq!(names(&project), ["b.scene.json", "a.scene.json"], "declared order, escapes dropped");
        let _ = std::fs::remove_dir_all(&root);
    }
}
