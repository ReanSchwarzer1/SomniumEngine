//! A packed copy of a game: its content folders are in pack files, and the project still resolves, lists and
//! starts as the loose copy does. In its own test binary because mounted packs last for the whole process.

use somnium_core::authoring::project::ProjectPaths;
use std::path::Path;

#[test]
fn a_packed_copy_resolves_lists_and_keeps_its_folders_in_the_packs() {
    let dir = std::env::temp_dir().join(format!("somnium-project-packed-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let root = dir.join("copy");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("game.project.json"),
        r#"{"version":1,"id":"t","name":"T","content":"assets","scenes":"scenes",
        "source_assets":"s","documents":"data","cooked":"c","staging":"st","saves":"user/saves",
        "logs":"l","captures":"cp","runtime":"r"}"#,
    )
    .unwrap();
    let loose = dir.join("loose.json");
    std::fs::write(&loose, b"{}").unwrap();
    let pack = dir.join("content.pak");
    somnium_vfs::write_pack(
        &pack,
        &[
            ("assets/Models/tree.gltf".into(), loose.clone()),
            ("scenes/a.scene.json".into(), loose.clone()),
            ("scenes/_scratch.scene.json".into(), loose.clone()),
            ("data/lines.json".into(), loose.clone()),
        ],
    )
    .unwrap();
    let project = ProjectPaths::open(&root).unwrap();
    somnium_vfs::mount(&project.root, &[pack]).unwrap();

    // A path only the packs hold resolves under the canonical root, in whatever case the scene wrote it.
    let model = project.resolve(Path::new("assets/models/Tree.gltf")).unwrap();
    assert!(model.starts_with(&project.root));
    assert!(somnium_vfs::is_file(&model));
    assert!(project.resolve(Path::new("../escape")).is_err());

    project.create_directories().unwrap();
    for packed in ["assets", "scenes", "data"] {
        assert!(!root.join(packed).exists(), "{packed} is in the packs and is not made again on the disk");
    }
    assert!(root.join("user/saves").is_dir(), "the folders for the player's own files are still made");

    assert_eq!(project.level_scenes(), [project.root.join("scenes").join("a.scene.json")]);
    let _ = std::fs::remove_dir_all(&dir);
}
