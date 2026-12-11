//! Application lifecycle and editor/runtime orchestration.

use std::sync::Arc;

use tracing::{debug, error, info, warn};

use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop};
#[cfg(target_os = "windows")]
use winit::platform::windows::WindowAttributesExtWindows;
use winit::window::{Window, WindowAttributes, WindowId};

use somnium_audio::engine::AudioEngine;
use somnium_physics::body::{BodyId, MotionType, RigidBodyDescriptor};
use somnium_physics::shape::ColliderShape;
use somnium_physics::{config::PhysicsConfig, world::PhysicsWorld};
use somnium_renderer::{GizmoAxis, GizmoMode, RenderContext, SomniumRenderer, gizmo_hit_test};
use somnium_ui::{EditorEvent, GestureId, TerrainInspectorState, UiManager};

use crate::config::EngineConfig;
use crate::context::{EngineContext, SimulationClock, SimulationState};
use crate::editor_commands::{
    AssignMaterialCmd, CommandGroup, CreateEntityCmd, CreateLandscapeCmd, EditorCommand, EntitySnapshot,
    FieldUndoSnapshot, SetEditorFlagsCmd, SetFieldCmd, SetTransformCmd, TerrainEditCmd, TerrainRestoreOp,
    TerrainRestoreQueue, UndoStack,
};
use crate::editor_gizmo::{
    GizmoFollower, apply_followers, capture_followers, entity_world_matrix, invert_affine,
    parent_world_matrix, world_to_local_translation,
};
use crate::error::EngineError;
use crate::event::{EngineEvent, translate_window_event};
use crate::jobs::{JobHandle, JobPriority, JobSystem};
use crate::time::TimeState;
use crate::{
    AudioEmitterComponent, CameraSettingsComponent, EditorFlags, FoliageComponent, LightComponent,
    LightType, MaterialComponent, MeshComponent, MeshKind, Name, Parent, PostProcessComponent,
    TerrainComponent, Transform, UiCanvasComponent, VoxelTerrainComponent, WaterComponent,
    WorldPartitionComponent, WorldTransform, look_rotation_neg_z,
};
use somnium_ecs::{Entity, World};
use somnium_renderer::terrain::brush::{BrushMode, TerrainBrush, apply_paint, apply_sculpt};

/// Maintain the scene-wide post-process component as an actual singleton.
///
/// Legacy/imported scenes can contain duplicates and New Scene used to contain
/// none. Prefer the selected component so an inspector edit is never discarded;
/// otherwise keep the oldest ECS entity and remove the extras.
fn normalize_post_process_singleton(
    world: &mut World,
    selected_entity: &mut Option<somnium_ecs::Entity>,
) {
    let entities: Vec<_> = world
        .entities_with::<PostProcessComponent>()
        .filter(|entity| world.get::<PostProcessComponent>(*entity).is_some())
        .collect();
    if entities.is_empty() {
        world.spawn((
            Transform::from_translation(glam::Vec3::ZERO),
            Name::new("Post Processing"),
            WorldTransform::identity(),
            PostProcessComponent::default(),
        ));
        return;
    }
    let keeper = selected_entity
        .filter(|selected| entities.contains(selected))
        .unwrap_or(entities[0]);
    for entity in entities {
        if entity != keeper {
            world.despawn(entity);
        }
    }
}

/// An offline path trace can only converge while the scene is stationary.
/// Preserve the user's transport state, hold fixed-step simulation for as long
/// as the path tracer is active, then restore that state on exit.
fn synchronize_path_trace_pause(
    active: bool,
    clock: &mut SimulationClock,
    accumulator: &mut f32,
    previous_state: &mut Option<SimulationState>,
) {
    if active {
        if previous_state.is_none() {
            *previous_state = Some(clock.state);
        }
        clock.state = SimulationState::Paused;
        *accumulator = 0.0;
    } else if let Some(previous) = previous_state.take() {
        clock.state = previous;
        *accumulator = 0.0;
    }
}

/// Some editor shortcuts reuse keys that remain meaningful to the viewport.
///
/// The command is still consumed by the editor, but its physical key transition
/// must also reach the game input state. Otherwise Ctrl+S followed by RMB leaves
/// the fly camera unaware that `S` is held until the user releases and presses it
/// again.
/// The editor action a key press should run, if any.
///
/// Extracted so the rule is testable without a window. The engine's dispatcher
/// runs **before** the UI is consulted and every arm of it returns, so a key it
/// claims never reaches the game — which is why `game_owns_keyboard` has to be
/// part of the decision rather than a check somewhere downstream.
fn shortcut_action_for(
    code: winit::keyboard::KeyCode,
    modifiers: somnium_ui::message::Modifiers,
    game_owns_keyboard: bool,
) -> Option<somnium_ui::commands::CommandAction> {
    use somnium_ui::{commands::CommandAction as A, editor_event::LevelTool as L};
    let chord = somnium_ui::commands::Chord::from_winit(
        code,
        modifiers.command(),
        modifiers.shift,
        modifiers.alt,
        false,
    )?;
    let action = somnium_ui::commands::registry().binding(chord)?.action;
    // While the game owns the keyboard — flying the viewport, or in a play
    // session — an unmodified shortcut stands down and the key falls through.
    // Modified chords are unaffected: `Ctrl+S` is unambiguous and should still
    // save mid-flight and mid-play. The level tools are edit-mode tools,
    // modified or not (Shift+F mid-play is a sprinting player's key), except
    // Select What You Look At (F4), which is made for Play.
    if game_owns_keyboard && !matches!(action, A::LevelTool(L::SelectLookedAt)) {
        if !chord.has_modifier() || matches!(action, A::LevelTool(_)) {
            return None;
        }
    }
    Some(action)
}

/// The same decision with the UI's keyboard focus in it: while a text box (a search box, the command palette, a
/// Details field) has the focus it gets every key. A bare `S`, `R` or `T` is a letter there, not the Scale, Rotate
/// or Terrain tool, Delete takes a character and not the selection, and Ctrl+D is not Duplicate. Only Ctrl+S still
/// saves. The UI's own dispatcher keeps the same rule (`has_text_focus`); this one runs first and every arm of it
/// returns, so a key it claimed never reached the box: typing "sunscar" in the palette gave "unca" (20 Nov report).
fn shortcut_action_with_focus(
    code: winit::keyboard::KeyCode,
    modifiers: somnium_ui::message::Modifiers,
    game_owns_keyboard: bool,
    text_focus: bool,
) -> Option<somnium_ui::commands::CommandAction> {
    shortcut_action_for(code, modifiers, game_owns_keyboard)
        .filter(|&action| !text_focus || matches!(action, somnium_ui::commands::CommandAction::SaveScene))
}

/// The key a typed character comes from on a US layout, for the editor script's `type=` step: letters and digits
/// (a capital is judged as its bare key), space; anything else has no shortcut and is simply typed.
fn key_code_for_char(c: char) -> Option<winit::keyboard::KeyCode> {
    use winit::keyboard::KeyCode as K;
    const LETTERS: [K; 26] = [
        K::KeyA, K::KeyB, K::KeyC, K::KeyD, K::KeyE, K::KeyF, K::KeyG, K::KeyH, K::KeyI, K::KeyJ, K::KeyK, K::KeyL,
        K::KeyM, K::KeyN, K::KeyO, K::KeyP, K::KeyQ, K::KeyR, K::KeyS, K::KeyT, K::KeyU, K::KeyV, K::KeyW, K::KeyX,
        K::KeyY, K::KeyZ,
    ];
    const DIGITS: [K; 10] = [
        K::Digit0, K::Digit1, K::Digit2, K::Digit3, K::Digit4, K::Digit5, K::Digit6, K::Digit7, K::Digit8, K::Digit9,
    ];
    match c {
        'a'..='z' => Some(LETTERS[c as usize - 'a' as usize]),
        'A'..='Z' => Some(LETTERS[c as usize - 'A' as usize]),
        '0'..='9' => Some(DIGITS[c as usize - '0' as usize]),
        ' ' => Some(K::Space),
        _ => None,
    }
}

fn shortcut_preserves_game_key(action: somnium_ui::commands::CommandAction) -> bool {
    matches!(action, somnium_ui::commands::CommandAction::SaveScene)
}

/// Take out of `textures` (authored materials' textures, by texture asset) every one `keep` does not name, returning
/// the bindless slots they held for the caller to free.
fn unused_material_textures(
    textures: &mut std::collections::HashMap<somnium_asset::database::AssetId, i32>,
    keep: &std::collections::HashSet<somnium_asset::database::AssetId>,
) -> Vec<i32> {
    let mut released = Vec::new();
    textures.retain(|texture, slot| {
        let kept = keep.contains(texture);
        if !kept {
            released.push(*slot);
        }
        kept
    });
    released
}

/// The authored materials a world draws with: each entity's own, and each vertex paint layer's (`sync_vertex_paint`
/// resolves those without a `MaterialComponent`, so a scene's paint textures would otherwise be freed and loaded again).
fn scene_material_assets(world: &World) -> std::collections::HashSet<somnium_asset::database::AssetId> {
    let mut assets: std::collections::HashSet<_> = world
        .entities_with::<MaterialComponent>()
        .filter_map(|entity| world.get::<MaterialComponent>(entity).map(|material| material.asset))
        .collect();
    assets.extend(crate::vertex_paint::layer_assets(world));
    assets
}

#[cfg(test)]
mod material_texture_release_tests {
    use somnium_asset::database::AssetId;

    #[test]
    fn the_scene_keeps_its_vertex_paint_layer_materials() {
        let mut world = somnium_ecs::World::new();
        world.spawn((crate::MaterialComponent { asset: AssetId::from_raw(1), runtime_id: 0 },));
        world.spawn((crate::vertex_paint::VertexPaintComponent {
            data: "z1:eJxjYGBgAAAABAAB".into(),
            layer_g: AssetId::from_raw(2),
            ..Default::default()
        },));
        let assets = super::scene_material_assets(&world);
        assert!(assets.contains(&AssetId::from_raw(1)), "an entity's own material");
        assert!(assets.contains(&AssetId::from_raw(2)), "a paint layer's material");
    }

    #[test]
    fn a_scene_change_frees_only_the_textures_the_next_scene_does_not_name() {
        let mut textures: std::collections::HashMap<AssetId, i32> =
            [(AssetId::from_raw(1), 10), (AssetId::from_raw(2), 11), (AssetId::from_raw(3), 12)].into();
        let keep = [AssetId::from_raw(2), AssetId::from_raw(9)].into();
        let mut released = super::unused_material_textures(&mut textures, &keep);
        released.sort();
        assert_eq!(released, [10, 12]);
        assert_eq!(textures, [(AssetId::from_raw(2), 11)].into(), "kept one stays, under its own slot");
        assert!(super::unused_material_textures(&mut textures, &keep).is_empty(), "nothing is freed twice");
    }
}

#[cfg(test)]
mod shortcut_input_tests {
    use super::{shortcut_action_for, shortcut_preserves_game_key};
    use somnium_ui::commands::CommandAction;
    use somnium_ui::message::Modifiers;
    use winit::keyboard::KeyCode;

    #[test]
    fn save_keeps_the_physical_s_transition_for_viewport_flight() {
        assert!(shortcut_preserves_game_key(CommandAction::SaveScene));
        assert!(!shortcut_preserves_game_key(CommandAction::Undo));
        assert!(!shortcut_preserves_game_key(CommandAction::Redo));
    }

    /// The reported bug, as a test.
    ///
    /// `S` is bound to the Scale tool *and* is the fly-cam's "move backward".
    /// This dispatcher runs before the UI and returns, so when it claimed the
    /// key the camera never saw it — and the two-or-three-second delay before
    /// movement started was OS auto-repeat slipping past the `!repeat` guard,
    /// not a stall.
    #[test]
    fn an_unmodified_shortcut_stands_down_while_the_viewport_is_flying() {
        let none = Modifiers::default();

        // Grounded: `S` is the Scale tool, which is what makes this a conflict
        // at all. If this assertion ever fails the binding moved and the rest
        // of the test is measuring nothing.
        assert_eq!(
            shortcut_action_for(KeyCode::KeyS, none, false),
            Some(CommandAction::SetGizmoMode(2)),
        );

        // Flying: nothing is claimed, so the key reaches the camera.
        assert_eq!(shortcut_action_for(KeyCode::KeyS, none, true), None);
    }

    /// The rule is "unmodified", not "all". A modified chord is unambiguous and
    /// must keep working mid-flight, or flying would silently disable Save.
    #[test]
    fn a_modified_shortcut_still_fires_while_flying() {
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        assert_eq!(
            shortcut_action_for(KeyCode::KeyS, ctrl, true),
            Some(CommandAction::SaveScene),
        );
    }

    /// The level tools never take a key from the game: Shift is a sprint, and Shift+F mid-play is the player's.
    #[test]
    fn level_tools_stand_down_while_the_game_owns_the_keyboard() {
        use somnium_ui::editor_event::LevelTool;
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        assert_eq!(
            shortcut_action_for(KeyCode::KeyF, shift, false),
            Some(CommandAction::LevelTool(LevelTool::FindInOutliner))
        );
        assert_eq!(shortcut_action_for(KeyCode::KeyF, shift, true), None);
        assert_eq!(
            shortcut_action_for(KeyCode::End, Modifiers::default(), false),
            Some(CommandAction::LevelTool(LevelTool::DropToGround))
        );
        assert_eq!(shortcut_action_for(KeyCode::End, Modifiers::default(), true), None);
        assert_eq!(
            shortcut_action_for(KeyCode::F4, Modifiers::default(), true),
            Some(CommandAction::LevelTool(LevelTool::SelectLookedAt)),
            "F4 is made for Play: what you see, stopped and selected"
        );
    }

    /// The same rule, reached the other way: a play session.
    ///
    /// Reported after the fly-cam fix landed — walking a character backwards
    /// with `S` had the identical two-or-three-second delay, because the
    /// character is not flying the viewport and the latch was never set. Both
    /// contexts end at this dispatcher, so both belong in the same predicate.
    #[test]
    fn an_unmodified_shortcut_stands_down_during_a_play_session() {
        let none = Modifiers::default();
        assert_eq!(
            shortcut_action_for(KeyCode::KeyS, none, false),
            Some(CommandAction::SetGizmoMode(2))
        );
        assert_eq!(shortcut_action_for(KeyCode::KeyS, none, true), None);
    }

    /// Stopping a play session must not depend on a suppressed key.
    ///
    /// Play, Pause and Stop are declared with no chord at all — they are
    /// toolbar commands — so suppressing unmodified keys during a session
    /// cannot trap anybody in one. If somebody ever binds a bare key to Stop,
    /// this fails and says why.
    #[test]
    fn the_transport_is_not_reachable_by_an_unmodified_key() {
        for command in somnium_ui::commands::registry().commands() {
            if matches!(
                command.action,
                CommandAction::Play | CommandAction::Pause | CommandAction::Stop
            ) {
                assert!(
                    command
                        .default_binding
                        .is_none_or(somnium_ui::commands::Chord::has_modifier),
                    "{} has an unmodified binding, which play-session suppression would eat",
                    command.id
                );
            }
        }
    }

    /// Every fly-cam key must be free of an unmodified binding while the game
    /// owns the keyboard — `S` was the one that showed, but the rule has to
    /// hold for all of them or the next report is `Q`.
    #[test]
    fn no_fly_cam_key_is_claimed_while_flying() {
        let none = Modifiers::default();
        for key in [
            KeyCode::KeyW,
            KeyCode::KeyA,
            KeyCode::KeyS,
            KeyCode::KeyD,
            KeyCode::KeyQ,
            KeyCode::KeyE,
        ] {
            assert_eq!(
                shortcut_action_for(key, none, true),
                None,
                "{key:?} is a fly-cam key and must fall through while flying"
            );
        }
    }

    /// The developer's report of 20 Nov, as a test: Ctrl+P's place search (and most search boxes) missed key
    /// presses. The keys a bare shortcut owns never reached a focused box. With the focus in a text box, every key
    /// is the box's; only Ctrl+S still saves.
    #[test]
    fn a_focused_text_box_keeps_every_key_but_save() {
        use super::{key_code_for_char, shortcut_action_with_focus};
        let none = Modifiers::default();
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        // Grounded: without the focus these keys are shortcuts, or the test measures nothing.
        assert_eq!(
            shortcut_action_with_focus(KeyCode::KeyS, none, false, false),
            Some(CommandAction::SetGizmoMode(2))
        );
        assert_eq!(
            shortcut_action_with_focus(KeyCode::KeyD, ctrl, false, false),
            Some(CommandAction::DuplicateSelected)
        );
        // Typing "sunscar": no letter is taken, and neither is Delete or Ctrl+D.
        for c in "sunscar trees 0123456789".chars() {
            let key = key_code_for_char(c).expect("a letter, digit or space has a key");
            assert_eq!(
                shortcut_action_with_focus(key, none, false, true),
                None,
                "{c:?} must reach the focused box"
            );
        }
        for key in [KeyCode::Delete, KeyCode::Backspace, KeyCode::End, KeyCode::Home] {
            assert_eq!(shortcut_action_with_focus(key, none, false, true), None, "{key:?} is the box's");
        }
        assert_eq!(shortcut_action_with_focus(KeyCode::KeyD, ctrl, false, true), None);
        assert_eq!(
            shortcut_action_with_focus(KeyCode::KeyS, ctrl, false, true),
            Some(CommandAction::SaveScene)
        );
    }
}

#[cfg(test)]
mod content_target_tests {
    use super::resolve_content_target;
    use std::path::Path;

    fn root() -> &'static Path {
        Path::new("/project/assets")
    }

    #[test]
    fn a_name_lands_in_the_folder_that_was_right_clicked() {
        let path = resolve_content_target(root(), "scripts", "Enemy", Some("luau")).unwrap();
        assert!(path.ends_with("Enemy.luau"), "{path:?}");
        assert!(path.to_string_lossy().contains("scripts"), "{path:?}");

        let at_root = resolve_content_target(root(), "", "Shared", None).unwrap();
        assert!(at_root.ends_with("Shared"), "{at_root:?}");
    }

    #[test]
    fn the_script_extension_is_added_but_never_doubled() {
        for typed in ["Enemy", "Enemy.luau", "Enemy.LUAU"] {
            let path = resolve_content_target(root(), "", typed, Some("luau")).unwrap();
            assert!(
                path.extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("luau")),
                "{typed} produced {path:?}"
            );
            assert!(
                !path
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .contains(".luau.luau"),
                "{typed} produced {path:?}"
            );
        }
    }

    #[test]
    fn a_name_cannot_escape_the_content_root() {
        // The whole reason this function exists: a modal takes a free
        // string, and the drawer has no undo.
        for attempt in ["../secrets", "..\\secrets", "..", ".", "a/b", "a\\b"] {
            assert!(
                resolve_content_target(root(), "", attempt, None).is_err(),
                "`{attempt}` should have been refused"
            );
        }
    }

    #[test]
    fn an_empty_or_blank_name_is_refused() {
        assert!(resolve_content_target(root(), "", "", None).is_err());
        assert!(resolve_content_target(root(), "", "   ", None).is_err());
    }

    #[test]
    fn surrounding_whitespace_is_trimmed_rather_than_kept() {
        let path = resolve_content_target(root(), "", "  Enemy  ", Some("luau")).unwrap();
        assert!(path.ends_with("Enemy.luau"), "{path:?}");
    }

    #[test]
    fn a_windows_reserved_name_is_refused_whatever_the_extension() {
        // These are created happily and then cannot be opened again.
        for reserved in ["con", "NUL", "Aux.luau", "com1"] {
            assert!(
                resolve_content_target(root(), "", reserved, Some("luau")).is_err(),
                "`{reserved}` should have been refused"
            );
        }
        assert!(
            resolve_content_target(root(), "", "console", Some("luau")).is_ok(),
            "a name that merely starts with a reserved word is fine"
        );
    }
    #[test]
    fn a_duplicate_takes_the_first_free_copy_name_and_brings_a_folder_whole() {
        let dir = std::env::temp_dir().join(format!("somnium-duplicate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Rocks")).unwrap();
        std::fs::write(dir.join("Rock.sommat"), "a").unwrap();
        std::fs::write(dir.join("Rocks").join("Big.sommat"), "b").unwrap();

        let first = super::duplicate_name(&dir.join("Rock.sommat"));
        assert!(first.ends_with("Rock copy.sommat"), "{first:?}");
        super::copy_content(&dir.join("Rock.sommat"), &first).unwrap();
        let second = super::duplicate_name(&dir.join("Rock.sommat"));
        assert!(second.ends_with("Rock copy 2.sommat"), "{second:?}");

        let folder = super::duplicate_name(&dir.join("Rocks"));
        assert!(folder.ends_with("Rocks copy"), "{folder:?}");
        super::copy_content(&dir.join("Rocks"), &folder).unwrap();
        assert_eq!(std::fs::read_to_string(folder.join("Big.sommat")).unwrap(), "b");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod post_process_singleton_tests {
    use super::*;

    fn count(world: &World) -> usize {
        world
            .entities()
            .filter(|entity| world.get::<PostProcessComponent>(*entity).is_some())
            .count()
    }

    #[test]
    fn missing_post_process_is_created() {
        let mut world = World::new();
        normalize_post_process_singleton(&mut world, &mut None);
        assert_eq!(count(&world), 1);
    }

    #[test]
    fn selected_duplicate_is_the_one_preserved() {
        let mut world = World::new();
        let first = world.spawn((PostProcessComponent::default(),));
        let mut selected_settings = PostProcessComponent::default();
        selected_settings.bloom_intensity = 0.73;
        let selected = world.spawn((selected_settings,));
        let mut selection = Some(selected);
        normalize_post_process_singleton(&mut world, &mut selection);
        assert_eq!(count(&world), 1);
        assert!(!world.is_alive(first));
        assert_eq!(
            world
                .get::<PostProcessComponent>(selected)
                .unwrap()
                .bloom_intensity,
            0.73
        );
    }

    #[test]
    fn path_trace_pause_preserves_and_restores_transport_state() {
        let mut clock = SimulationClock {
            state: SimulationState::Playing,
            ..SimulationClock::default()
        };
        let mut accumulator = 0.5;
        let mut previous = None;

        synchronize_path_trace_pause(true, &mut clock, &mut accumulator, &mut previous);
        assert_eq!(clock.state, SimulationState::Paused);
        assert_eq!(previous, Some(SimulationState::Playing));
        assert_eq!(accumulator, 0.0);

        synchronize_path_trace_pause(false, &mut clock, &mut accumulator, &mut previous);
        assert_eq!(clock.state, SimulationState::Playing);
        assert_eq!(previous, None);

        clock.state = SimulationState::Paused;
        synchronize_path_trace_pause(true, &mut clock, &mut accumulator, &mut previous);
        assert_eq!(previous, Some(SimulationState::Paused));
        synchronize_path_trace_pause(false, &mut clock, &mut accumulator, &mut previous);
        assert_eq!(clock.state, SimulationState::Paused);
    }
}

/// State captured when the user begins dragging a gizmo axis handle.
#[derive(Clone)]
struct GizmoDragState {
    axis: GizmoAxis,
    mode: GizmoMode,
    entity_index: u32,
    start_transform: Transform,
    /// Scalar along the drag axis from gizmo origin at drag start (translate/scale).
    start_axis_param: f32,
    /// Angle in the ring plane at drag start, in radians (rotate).
    start_angle: f32,
    /// Ring-plane tangent vector (rotate).
    ring_tangent: glam::Vec3,
    /// Ring-plane bitangent vector (rotate).
    ring_bitangent: glam::Vec3,
    /// Gizmo world position at drag start.
    gizmo_pos: glam::Vec3,
    /// Parent model transform at drag start. Identity for a root entity.
    ///
    /// The gizmo solves its gesture in world space; authored `Transform` is
    /// local. Keeping both directions here is what lets the seam convert once
    /// instead of making every drag caller understand hierarchy algebra.
    parent_world: glam::Mat4,
    parent_world_inverse: glam::Mat4,
    /// The selected entity's world rotation at drag start, for local axes.
    start_world_rotation: glam::Quat,
    /// The rest of the selection, with the transform each started at.
    ///
    /// CONTROL-F made the selection a set; a gizmo that still moved one thing
    /// would have made multi-select a lie the moment anyone dragged. The
    /// *deltas* are applied to these, not the primary's final value, so twelve
    /// objects keep their relative positions.
    followers: Vec<GizmoFollower>,
    /// Whether the drag axes follow the object's own rotation.
    local_space: bool,
}

/// State captured while a terrain brush stroke is in progress (Phase 14D).
///
/// On stroke start, the full heightmap (or splatmap) is snapshotted; the
/// affected region accumulates as the stroke moves. On release, the old/new
/// data of just that region is pushed as a [`TerrainEditCmd`].
struct TerrainStroke {
    terrain_id: u32,
    is_paint: bool,
    start_heights: Vec<f32>,
    start_texels: Vec<somnium_renderer::terrain::textures::SplatTexel>,
    /// Union of all touched (vertex or texel) regions, inclusive.
    region: Option<(u32, u32, u32, u32)>,
}

/// Trait to be implemented by the user's game.
pub trait GameApp {
    /// Read-only game diagnostics for the authoring host. Game-specific state
    /// stays in the private game; the engine transports the returned document.
    fn authoring_state(&self) -> serde_json::Value {
        serde_json::Value::Null
    }

    /// Register game components, documents and presets before engine initialization.
    fn register_authoring(&mut self, _registration: &mut crate::authoring::GameRegistration) {}

    /// Called once when the engine starts.
    fn on_init(&mut self, _ctx: &mut EngineContext) {}

    /// A scene has successfully replaced the authored world. Games can update
    /// checkpoint identity and discard their previous scene's runtime state.
    fn on_scene_loaded(&mut self, _ctx: &mut EngineContext, _path: &std::path::Path) {}

    /// Called for every window event.
    fn on_event(&mut self, _ctx: &mut EngineContext, _event: &EngineEvent) {}

    /// Called every frame for game logic.
    fn on_update(&mut self, _ctx: &mut EngineContext) {}

    /// Called once per deterministic fixed simulation step, immediately before
    /// Jolt advances. Buoyancy and other forces belong here rather than in the
    /// variable-rate editor update.
    fn on_fixed_update(&mut self, _ctx: &mut EngineContext) {}

    /// Called every frame for UI and debug rendering.
    ///
    /// This is where a game **builds** its widget trees, because it is the last
    /// callback that carries the whole [`EngineContext`]. Drawing them is
    /// [`Self::on_render_ui`], which runs later in the frame with the GPU open.
    fn on_render(&mut self, _ctx: &mut EngineContext) {}

    /// Called inside the frame, after the world and before the editor shell,
    /// with the encoder open. **Draw here; build in [`Self::on_render`].**
    ///
    /// MORROWIND-E2, and the sub-phase exists because this method did not:
    /// MORROWIND-D through -G built a paint layer, canvases, anchors,
    /// directional navigation and styled text, and a `GameApp` had no way to
    /// put any of it on screen. `examples/vvardenfell` printed its HUD layout
    /// to stdout for want of these six lines.
    ///
    /// ```ignore
    /// fn on_render_ui(&mut self, frame: &mut GameUiFrame) {
    ///     frame.draw(&mut self.hud);
    ///     frame.draw(&mut self.name_plate);
    /// }
    /// ```
    ///
    /// Deliberately carries no world, no physics and no time. A game that finds
    /// it needs one of those here has found that it is building rather than
    /// drawing, and the build belongs one callback earlier.
    fn on_render_ui(&mut self, _frame: &mut somnium_ui::GameUiFrame) {}

    /// Called for every raw OS window event the editor shell did not consume.
    /// Return `true` to consume it before the editor's own viewport handling.
    ///
    /// MORROWIND-E2's other half. [`EngineEvent`](crate::EngineEvent) is a
    /// translated, engine-shaped event and stays the thing most games want;
    /// this is the untranslated one, because
    /// [`UiCanvas::process_os_event`](somnium_ui::UiCanvas::process_os_event)
    /// takes a `winit::event::WindowEvent` and a translation layer in front of
    /// it would be a second event vocabulary for the runtime UI to disagree
    /// with the editor UI in.
    ///
    /// **Ordering is the editor's, and that is a temporary answer.** The editor
    /// shell gets first refusal today, which is right while the game is a thing
    /// inside a viewport and wrong once there is a play mode with input focus
    /// of its own. That is MORROWIND-N's call and it is named here so N does
    /// not have to rediscover it.
    fn on_os_event(
        &mut self,
        _ctx: &mut EngineContext,
        _event: &winit::event::WindowEvent,
    ) -> bool {
        false
    }

    /// Called just before the engine shuts down.
    fn on_shutdown(&mut self) {}

    /// Called after a version-2 map factory finishes (drawer double-click or tests).
    fn on_map_loaded(&mut self, _ctx: &mut EngineContext, _result: &crate::MapLoadResult) {}

    /// The game's authored `.somui` documents, for `ctx:setUiProperty`.
    ///
    /// MORROWIND-M2. Defaulted to `None` so no existing game changes; a game
    /// that returns `None` and whose scripts write UI gets one rejection line
    /// naming this method, rather than a HUD that quietly never updates.
    ///
    /// The engine does not own these because a HUD is part of the game: how
    /// many documents there are and what they are called is not something an
    /// engine can decide for it.
    fn ui_documents(&mut self) -> Option<&mut dyn crate::script_host::UiDocumentSink> {
        None
    }
}

/// Joins a boxed [`GameApp`] to the renderer's [`somnium_ui::GameUi`] seam.
///
/// MORROWIND-E2. `somnium_renderer` cannot name a `GameApp` — `somnium_core`
/// depends on the renderer and not the other way round — so the renderer takes
/// a trait object it *can* name and this is the six lines that satisfy it.
struct GameUiAdapter<'g, G: GameApp + ?Sized> {
    game: &'g mut G,
}

impl<G: GameApp + ?Sized> somnium_ui::GameUi for GameUiAdapter<'_, G> {
    fn draw_ui(&mut self, frame: &mut somnium_ui::GameUiFrame) {
        self.game.on_render_ui(frame);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LifecycleState {
    Uninitialized,
    Running,
    Suspended,
    ShuttingDown,
}

/// One palette entry: a mesh, and how the brush should behave when it is
/// selected.
///
/// The brush hints live here rather than in `FoliageBrush::default` because
/// they are properties of the *thing*, not of the tool: a tree is placed one at
/// a time because it is a tree, and a pebble leans because it is a pebble.
/// Phase 17F expressed the first of those as `single = kind >= 2` at the
/// selection site, which was true of a four-entry palette and stopped being
/// true the moment TSUSHIMA-I added a fifth.
#[derive(Clone, Copy)]
pub struct FoliageEntry {
    /// Label in the foliage palette.
    pub name: &'static str,
    /// Source mesh path relative to project content.
    pub path: &'static str,
    /// One instance per click, at the cursor, ignoring density.
    pub single: bool,
    /// Instances per square metre for a spread brush.
    pub density: f32,
    /// Terrain layer this entry wants underneath it. `min_layer_weight` of 0
    /// means the entry does not care and the test is skipped entirely.
    pub layer: u8,
    /// Minimum terrain-layer contribution required for placement.
    pub min_layer_weight: f32,
    /// Largest lean from vertical, degrees. Zero for anything that grew.
    pub max_tilt_deg: f32,
    /// Steepest ground this entry may be placed on, degrees. A cliff face is
    /// the whole reason this is per-entry: the brush's 40° default is right for
    /// grass and refuses to put a rock wall anywhere a rock wall belongs.
    pub max_slope_deg: f32,
    /// Lower uniform scale bound for deterministic placement.
    pub scale_min: f32,
    /// Upper uniform scale bound for deterministic placement.
    pub scale_max: f32,
}

impl FoliageEntry {
    /// Ground cover: a spread brush, upright, on any ground that is not a
    /// cliff. Grass grew toward the light, so it does not lean.
    const fn cover(name: &'static str, path: &'static str, density: f32, lo: f32, hi: f32) -> Self {
        Self {
            name,
            path,
            single: false,
            density,
            layer: 0,
            min_layer_weight: 0.0,
            max_tilt_deg: 0.0,
            max_slope_deg: 40.0,
            scale_min: lo,
            scale_max: hi,
        }
    }

    /// Ground cover that only belongs on one material — moss on mossy rock,
    /// nettles on mud. Same shape as [`Self::cover`] with the layer test on.
    const fn cover_on(
        name: &'static str,
        path: &'static str,
        density: f32,
        layer: u8,
        min_weight: f32,
        lo: f32,
        hi: f32,
    ) -> Self {
        Self {
            layer,
            min_layer_weight: min_weight,
            ..Self::cover(name, path, density, lo, hi)
        }
    }

    /// A prop placed one at a time where the cursor is: trees, boulders, cliff
    /// faces. Density is meaningless for these and `single` is why.
    const fn prop(
        name: &'static str,
        path: &'static str,
        layer: u8,
        min_weight: f32,
        max_slope_deg: f32,
        lo: f32,
        hi: f32,
    ) -> Self {
        Self {
            single: true,
            layer,
            min_layer_weight: min_weight,
            max_slope_deg,
            ..Self::cover(name, path, 1.0, lo, hi)
        }
    }

    /// Debris: a spread brush that leans, and that refuses ground made of
    /// something else. The lean is the whole difference between a scatter that
    /// reads as fallen and one that reads as placed.
    const fn debris(
        name: &'static str,
        path: &'static str,
        density: f32,
        layer: u8,
        min_weight: f32,
        max_tilt_deg: f32,
        lo: f32,
        hi: f32,
    ) -> Self {
        Self {
            layer,
            min_layer_weight: min_weight,
            max_tilt_deg,
            // Debris settles on ground a plant would refuse — scree is steep by
            // definition.
            max_slope_deg: 55.0,
            ..Self::cover(name, path, density, lo, hi)
        }
    }
}

/// The foliage palette: what the brush can paint (Phase 17F, extended by
/// TSUSHIMA-I).
///
/// Legacy built-in kinds retain their saved indices. A project's
/// `foliage.palette.json` extends the picker with explicit stable IDs 128..255
/// and authored source/primitive selections; see `foliage_palette` for its schema.
///
/// All CC0 from Poly Haven — see ATTRIBUTION.md. `tools/fetch_foliage.sh`
/// downloads every one of them and verifies it against the publisher's MD5;
/// until it has run, an entry whose file is missing warns once and places
/// nothing, which is what `ensure_palette_mesh` already does.
///
/// Layer indices are `terrain::textures::LAYER_NAMES`: 0 Grass, 1 Forest Floor,
/// 2 Rock, 5 Mud, 7 Gravel, 13 Mossy Rock, 14 Cliff, 15 Talus, 26 Gray Talus.
pub const FOLIAGE_PALETTE: [FoliageEntry; 25] = [
    // ── Grass, flowers and ground cover ─────────────────────────────────────
    FoliageEntry::cover(
        "Grass Medium",
        "assets/foliage/grass_medium_01/grass_medium_01_2k.gltf",
        2.0,
        0.8,
        1.3,
    ),
    FoliageEntry::cover(
        "Grass Bermuda",
        "assets/foliage/grass_bermuda_01/grass_bermuda_01_2k.gltf",
        2.5,
        0.8,
        1.3,
    ),
    FoliageEntry::cover(
        "Grass Tall",
        "assets/foliage/grass_medium_02/grass_medium_02_2k.gltf",
        1.8,
        0.8,
        1.4,
    ),
    FoliageEntry::cover(
        "Dandelions",
        "assets/foliage/dandelion_01/dandelion_01_2k.gltf",
        1.5,
        0.8,
        1.2,
    ),
    FoliageEntry::cover(
        "Shrub Low",
        "assets/foliage/shrub_03/shrub_03_2k.gltf",
        0.5,
        0.8,
        1.4,
    ),
    FoliageEntry::cover(
        "Shrub Broadleaf",
        "assets/foliage/shrub_02/shrub_02_2k.gltf",
        0.35,
        0.8,
        1.5,
    ),
    // Moss wants the layer it is named after; a moss patch on open sand is the
    // artifact the layer test exists to prevent.
    FoliageEntry::cover_on(
        "Moss",
        "assets/foliage/moss_01/moss_01_2k.gltf",
        3.0,
        13,
        0.25,
        0.7,
        1.4,
    ),
    FoliageEntry::cover_on(
        "Fern",
        "assets/foliage/fern_02/fern_02_2k.gltf",
        0.8,
        1,
        0.2,
        0.7,
        1.3,
    ),
    FoliageEntry::cover_on(
        "Nettles",
        "assets/foliage/nettle_plant/nettle_plant_2k.gltf",
        1.2,
        5,
        0.15,
        0.8,
        1.2,
    ),
    // ── Trees ───────────────────────────────────────────────────────────────
    FoliageEntry::prop(
        "Fir Sapling",
        "assets/foliage/fir_sapling/fir_sapling_2k.gltf",
        0,
        0.0,
        35.0,
        0.8,
        1.3,
    ),
    FoliageEntry::prop(
        "Island Tree",
        "assets/foliage/island_tree_02/island_tree_02_2k.gltf",
        0,
        0.0,
        30.0,
        0.8,
        1.3,
    ),
    FoliageEntry::prop(
        "Quiver Tree",
        "assets/foliage/quiver_tree_01/quiver_tree_01_2k.gltf",
        0,
        0.0,
        30.0,
        0.8,
        1.3,
    ),
    // ── Deadwood ────────────────────────────────────────────────────────────
    FoliageEntry::prop(
        "Tree Stump",
        "assets/foliage/tree_stump_01/tree_stump_01_2k.gltf",
        1,
        0.15,
        35.0,
        0.7,
        1.3,
    ),
    FoliageEntry::prop(
        "Fallen Trunk",
        "assets/foliage/dead_tree_trunk/dead_tree_trunk_2k.gltf",
        1,
        0.15,
        35.0,
        0.8,
        1.4,
    ),
    FoliageEntry::debris(
        "Dry Branches",
        "assets/foliage/dry_branches_medium_01/dry_branches_medium_01_2k.gltf",
        0.6,
        1,
        0.1,
        25.0,
        0.6,
        1.2,
    ),
    // ── Debris and rocks, pebble scale upward ───────────────────────────────
    //
    // TSUSHIMA-I, the contact scale: between the texture underfoot and the tree
    // on the ridge this world had nothing at all, and ground with nothing on it
    // reads as a surface rather than as a place.
    FoliageEntry::debris(
        // Denser than grass and much smaller. Pebbles read as a *field*; a
        // sparse scatter of them reads as litter someone dropped.
        "Pebbles",
        "assets/foliage/namaqualand_stones_01/namaqualand_stones_01_2k.gltf",
        6.0,
        7,
        // Half the texel has to be gravel. Lower and the fringe wanders out
        // into whatever is painted beside it; higher and a boundary that is
        // genuinely half gravel gets nothing at all.
        0.5,
        35.0,
        0.35,
        0.9,
    ),
    FoliageEntry::debris(
        "Scree Rocks",
        "assets/foliage/rock_moss_set_01/rock_moss_set_01_2k.gltf",
        0.4,
        15,
        0.35,
        // Less lean than the pebbles: a rock this size has usually settled onto
        // a face rather than come to rest propped against something.
        18.0,
        0.6,
        1.6,
    ),
    FoliageEntry::debris(
        "Mossy Rocks",
        "assets/foliage/rock_moss_set_02/rock_moss_set_02_2k.gltf",
        0.35,
        13,
        0.3,
        15.0,
        0.6,
        1.6,
    ),
    FoliageEntry::debris(
        "Rock Small",
        "assets/foliage/rock_07/rock_07_2k.gltf",
        0.5,
        2,
        0.25,
        22.0,
        0.5,
        1.2,
    ),
    FoliageEntry::debris(
        "Rock Medium",
        "assets/foliage/rock_09/rock_09_2k.gltf",
        0.25,
        2,
        0.25,
        15.0,
        0.7,
        1.5,
    ),
    FoliageEntry::debris(
        "Stone",
        "assets/foliage/stone_01/stone_01_2k.gltf",
        0.3,
        26,
        0.25,
        20.0,
        0.6,
        1.4,
    ),
    FoliageEntry::prop(
        "Boulder",
        "assets/foliage/namaqualand_boulder_03/namaqualand_boulder_03_2k.gltf",
        2,
        0.2,
        50.0,
        0.7,
        2.0,
    ),
    // ── Cliff faces ─────────────────────────────────────────────────────────
    //
    // No layer requirement and a slope limit that admits a wall. These are
    // placed against terrain, not on it — an author drops one where the
    // heightfield's own silhouette needs help, and refusing steep ground would
    // refuse every place one belongs.
    FoliageEntry::prop(
        "Cliff Face",
        "assets/foliage/rock_face_01/rock_face_01_2k.gltf",
        14,
        0.0,
        90.0,
        0.8,
        2.5,
    ),
    FoliageEntry::prop(
        "Cliff Face Tall",
        "assets/foliage/rock_face_02/rock_face_02_2k.gltf",
        14,
        0.0,
        90.0,
        0.8,
        2.5,
    ),
    FoliageEntry::prop(
        "Desert Cliff",
        "assets/foliage/namaqualand_cliff_01/namaqualand_cliff_01_2k.gltf",
        14,
        0.0,
        90.0,
        0.8,
        2.5,
    ),
];

/// One drawable piece of a palette entry.
///
/// A single foliage model is rarely one primitive: a sapling is a trunk plus a
/// separate twig mesh, a tree is trunk, branches and leaves. `local` is the
/// piece's transform within the model, composed under the instance transform.
#[derive(Clone, Copy)]
struct FoliagePart {
    vertex_offset: u32,
    index_offset: u32,
    index_count: u32,
    material_id: u32,
    local: glam::Mat4,
    /// Cutout / foliage material — the part LOD should drop first (leaves,
    /// twigs). Bark stays until the impostor band, then we keep only this
    /// being false. Index-count is the fallback when the glTF did not mark
    /// any part this way.
    is_leaf: bool,
}

#[derive(Clone)]
struct MaterialDocument {
    path: std::path::PathBuf,
    asset: somnium_asset::material::MaterialAsset,
    dirty: bool,
}

/// The central engine controller that manages the lifecycle and orchestration of all subsystems.
/// TOWN-PERF: longest the outliner rows may lag a rename or reparent.
const OUTLINER_REFRESH: std::time::Duration = std::time::Duration::from_millis(250);

pub struct Engine<G: GameApp> {
    game: Box<G>,
    config: EngineConfig,
    time: TimeState,
    world: World,
    /// Phase 16-A: the engine's one reflected description of its
    /// components. Built once at startup and shared by scene
    /// serialization, the script boundary, and (when it exists) the
    /// reflection inspector — the whole point being that there is exactly
    /// one of these.
    type_registry: somnium_ecs::reflect::TypeRegistry,
    authoring: Option<authoring_host::AuthoringHost>,
    authoring_frame_timings: [f64; 6],
    /// Logs when the CPU, not the GPU, is holding the frame rate down.
    cpu_watchdog: crate::cpu_watchdog::CpuWatchdog,
    physics: Option<PhysicsWorld>,
    audio: Option<AudioEngine>,
    audio_scene: crate::audio_scene::AudioScene,
    window: Option<Arc<Window>>,
    render_ctx: Option<RenderContext>,
    renderer: Option<SomniumRenderer>,
    /// Uploaded source nodes survive scene changes, never renderer recreation.
    imported_uploads: import_cache::ImportedUploadCache,
    ui_manager: Option<UiManager>,
    /// MORROWIND-I. The platform screen-reader adapter, attached to the window
    /// before it is shown. `None` in a headless run.
    a11y: Option<crate::a11y_bridge::A11yBridge>,
    /// Shared bounded workers for imports, inventory scans, bakes and previews.
    jobs: JobSystem,
    navigation_editor: crate::ai::NavigationEditor,
    animation_authoring: crate::animation_authoring::AnimationAuthoringSystem,
    designer_saves: crate::save_game::editor::DesignerSaves,
    animation_event_owner: Option<somnium_ecs::Entity>,
    /// MORROWIND-S production coordinator driven by the reflected component
    /// attached to a terrain entity.
    world_partition: Option<crate::world_partition::WorldPartition>,
    world_partition_cell_size: f64,
    world_partition_pin: Option<crate::world_partition::CellCoord>,
    /// Read-only cells streamed around the view (`somnium.CellStreaming`).
    cell_streamer: crate::cell_streaming::CellStreamer,
    /// Grass and flowers generated round the camera for `ground_cover` foliage kinds.
    ground_cover: crate::ground_cover::GroundCover,
    /// The inventory and the reference graph travel together, because they
    /// are two readings of the same disk and a panel showing one against the
    /// other's assets is worse than no panel (MORROWIND-M item 3).
    asset_scan: Option<
        JobHandle<(
            somnium_asset::database::AssetDbSnapshot,
            somnium_asset::depend::DependencyIndex,
        )>,
    >,
    asset_gate: somnium_asset::database::DebouncedAssetDb,
    /// The project's string tables, as loaded. The editor holds the *table*;
    /// this is the catalogue it was projected from, kept because a save needs
    /// the display names and font lists a table cannot carry.
    locale_catalog: Option<somnium_i18n::Catalog>,
    /// Float requests waiting for an `ActiveEventLoop`.
    ///
    /// `handle_editor_event` has no event loop and a window cannot be created
    /// without one, so the request is parked here and serviced a few lines
    /// later in `about_to_wait` — the nearest point that has both.
    pending_float: Vec<(somnium_ui::floating::FloatingKind, Option<(f32, f32)>)>,
    /// Panels the user has pulled out into their own OS windows.
    ///
    /// A `Vec` rather than a map keyed by `WindowId`: there are at most a
    /// handful, they are iterated far more often than they are looked up, and a
    /// linear scan of four is not the thing to optimise.
    floating: Vec<FloatingWindow>,
    floating_layout: somnium_ui::floating_layout::FloatingLayout,
    next_asset_scan: std::time::Instant,
    /// When shader files were last polled for hot reload (MORROWIND-C).
    last_shader_poll: std::time::Instant,
    /// This frame's background-work telemetry, folded by job name.
    ///
    /// MORROWIND-B. Refreshed by `pump_jobs` once per frame and read by the
    /// profiler panel; `phase_MORROWIND.md` §8 makes job visibility a
    /// requirement rather than a nicety, because a job system without it turns
    /// one mystery (a stall) into a harder one (a stall inside a thread pool).
    job_profile: Vec<crate::jobs::JobProfileRow>,
    /// Zones the telemetry ring had to drop for capacity since the last frame.
    job_zones_dropped: usize,
    /// Preview requests made before the asset scan published (ALYX-E): held, not failed, so a material opened
    /// at startup still gets its picture once the scan knows it.
    deferred_previews: Vec<somnium_ui::thumbnail::ThumbnailRequest>,
    preview_jobs: std::collections::HashMap<
        std::path::PathBuf,
        JobHandle<Option<somnium_asset::preview::PreparedPreview>>,
    >,
    preview_ready: std::collections::VecDeque<(std::path::PathBuf, Vec<u8>)>,
    /// Loaded authored material documents, keyed by durable content identity.
    material_asset_target: Option<(somnium_asset::database::AssetId, somnium_ecs::Entity)>,
    /// The Material panel's live preview and presets (`app_material_studio.rs`).
    material_studio: material_studio_host::MaterialStudio,
    material_documents:
        std::collections::HashMap<somnium_asset::database::AssetId, MaterialDocument>,
    /// Runtime pool slots reconstructed from material asset ids.
    material_runtime: std::collections::HashMap<somnium_asset::database::AssetId, u32>,
    material_textures: std::collections::HashMap<somnium_asset::database::AssetId, i32>,
    material_texture_jobs: std::collections::HashMap<
        somnium_asset::database::AssetId,
        JobHandle<somnium_asset::LoadedTexture>,
    >,
    /// Avoid retrying a broken sprite every frame; changed sources retry immediately.
    material_texture_failures:
        std::collections::HashMap<somnium_asset::database::AssetId, (u64, u64, std::time::Instant)>,
    /// Entity edit sessions and their last observed reflected value. The actual
    /// editable value is the `MaterialAsset` component temporarily attached to
    /// the entity and therefore uses the normal generated Details undo path.
    material_sessions: std::collections::HashMap<
        somnium_ecs::Entity,
        (
            somnium_asset::database::AssetId,
            somnium_asset::material::MaterialAsset,
        ),
    >,
    import_job: Option<
        JobHandle<(
            String,
            somnium_asset::LoadedScene,
            Vec<somnium_asset::database::AssetId>,
            Option<import_cache::SourceStamp>,
        )>,
    >,
    import_spawn_at: [f32; 3],
    external_import_job: Option<JobHandle<Vec<(std::path::PathBuf, std::path::PathBuf)>>>,
    /// CONTROL-F: an ordered selection with a primary. Single-selection
    /// call sites read and write `selection.primary`; everything that means
    /// "all of them" reads `selection.as_slice()`.
    selection: crate::selection::Selection,
    /// The Outliner's flattened row order, refreshed each frame. `Shift`-range
    /// selection means "the rows between these two", so the range has to be
    /// resolved against the order the user can actually see.
    outliner_order: Vec<somnium_ecs::entity::Entity>,
    outliner_hierarchy: crate::outliner_hierarchy::OutlinerHierarchy,
    /// The open scene's edit layer, the selection card and the level tools (`app_editing.rs`).
    editing: editing_host::EditingState,
    /// TOWN-PERF: when the outliner rows were last gathered, and the entity
    /// count and primary selection they were gathered for. See `OUTLINER_REFRESH`.
    outliner_refreshed: Option<std::time::Instant>,
    outliner_seen: (usize, Option<u32>),
    /// Seam 4: preferences, project settings, and which of them the
    /// environment has taken out of the author's hands.
    settings: crate::settings::SettingsStore,
    /// Camera poses stored in slots 1..=9: `(position, yaw, pitch)`.
    ///
    /// Stored here rather than in the game so a bookmark survives whatever the
    /// camera implementation is; the recall is a focus request like `F`.
    camera_bookmarks: [Option<(glam::Vec3, f32, f32)>; 9],
    /// Orbit the camera around the selection rather than around itself.
    orbit_selection: bool,
    /// A pending exact camera pose: `(position, yaw degrees, pitch degrees)`.
    /// Distinct from `camera_focus_request`, which asks the game to frame
    /// something and leaves the heading to it.
    camera_pose_request: Option<(glam::Vec3, f32, f32)>,
    /// Entities under the cursor, newest piercing menu first.
    piercing_candidates: Vec<somnium_ecs::entity::Entity>,
    /// Phase ALYX-J: what a click would select right now, picked when the pointer has moved, at most every 50 ms.
    hovered_entity: Option<Entity>,
    hover_pick_due: bool,
    hover_picked_at: std::time::Instant,
    /// When the next interval autosave is due.
    autosave: crate::autosave::AutosaveClock,
    /// A recoverable autosave found at launch, until the person answers.
    pending_recovery: Option<crate::autosave::Recovery>,
    /// Most-recently-opened scenes, newest first.
    recent_scenes: Vec<std::path::PathBuf>,
    /// The project's levels (`ProjectPaths::level_scenes`), listed in the File
    /// menu ahead of recents so no level depends on having been opened lately.
    level_scenes: Vec<std::path::PathBuf>,
    /// The entity clipboard. Values, never handles — see `clipboard.rs`.
    entity_clipboard: crate::clipboard::EntityClipboard,
    /// Pending "frame this" request for the game-owned editor camera:
    /// world-space centre and the radius that should fit the view.
    camera_focus_request: Option<(glam::Vec3, f32)>,
    state: LifecycleState,
    /// Bounded command history for editor undo/redo (128-command capacity).
    undo_stack: UndoStack,
    /// Gesture baselines captured before the first live reflected write.
    ///
    /// Keyed per `(gesture, entity)` since CONTROL-F: one drag of one slider
    /// can now be editing twelve entities, and each needs its own baseline for
    /// the single undo entry to restore all twelve.
    field_gestures:
        std::collections::HashMap<(GestureId, somnium_ecs::entity::Entity), FieldUndoSnapshot>,
    /// Current cursor position in physical pixels.
    cursor_pos: (f32, f32),
    /// Current window dimensions in physical pixels (updated on resize).
    viewport_size_hint: (f32, f32),
    /// Active gizmo drag state (Some while LMB is held on a gizmo axis).
    gizmo_drag: Option<GizmoDragState>,
    /// Viewport rubber-band, live only while the left button is down over
    /// empty space with no gizmo axis under the pointer.
    marquee: Option<crate::selection::Marquee>,

    /// State at the start of an inspector drag-scrub, so the whole gesture
    /// collapses into one undo entry instead of one per pixel of travel.
    /// `(entity index, value before the drag)`.
    /// Uploaded geometry per palette entry, filled in the first time each one
    /// is painted — loading four scanned models up front would add seconds to
    /// startup for meshes the user may never place.
    foliage_meshes: [Option<Vec<FoliagePart>>; 256],
    foliage_lod_meshes: [Option<Vec<FoliagePart>>; 256],
    /// Palette entries whose import failed, so we stop retrying them.
    foliage_failed: [bool; 256],
    project_foliage: std::collections::BTreeMap<u8, crate::foliage_palette::ProjectEntry>,
    project_foliage_sources: std::collections::HashMap<std::path::PathBuf, Vec<FoliagePart>>,
    /// Phase 17F: the foliage brush.
    foliage_brush: somnium_renderer::terrain::foliage_paint::FoliageBrush,
    /// When true, dragging in the viewport paints foliage instead of sculpting.
    pub foliage_paint_active: bool,
    /// Erase instead of add.
    pub foliage_erase: bool,
    /// Scratch list for this frame's visible foliage, reused so a field of
    /// instances does not allocate a fresh vector every frame.
    foliage_batch: Vec<(FoliagePart, glam::Mat4, bool)>,
    /// Each terrain's painted foliage binned by ground cell (`foliage_grid`), and this frame's visit list.
    foliage_grids: std::collections::HashMap<u32, crate::foliage_grid::FoliageGrid>,
    foliage_visit: Vec<usize>,
    /// Advances per dab so a held brush keeps generating fresh candidates
    /// rather than retrying the same rejected points.
    foliage_stroke_seed: u32,
    /// True while the left button is held during a foliage stroke.
    foliage_painting: bool,
    /// Whether this stroke has already explained why it is placing nothing.
    ///
    /// One message per stroke. A brush dabs on every mouse-move, so a refusal
    /// reported per dab would bury the log the moment anyone dragged.
    foliage_refusal_reported: bool,
    /// Vertex Paint mode: dragging on the selected mesh paints its masks.
    pub vertex_paint_active: bool,
    vertex_paint_brush: crate::vertex_paint::VertexPaintBrush,
    /// Mask preview: 0 off, 1 all channels, 2..=5 one channel.
    vertex_paint_preview: u32,
    vertex_paint_sync: crate::vertex_paint::VertexPaintSync,
    /// The painted entity's mesh, read back from the GPU when painting starts
    /// on it, plus its world positions under the model they were taken at.
    vertex_paint_mesh: Option<crate::vertex_paint::PaintMesh>,
    vertex_paint_world: (glam::Mat4, Vec<glam::Vec3>),
    /// The paint before the stroke in progress: one undo step per stroke.
    vertex_paint_stroke: Option<(
        somnium_ecs::Entity,
        Option<crate::vertex_paint::VertexPaintComponent>,
    )>,
    vertex_paint_clipboard: Option<Vec<u32>>,
    /// Phase 17B: static heightfield body per terrain, with the terrain
    /// revision it was built from so it is only rebuilt after a real edit.
    terrain_colliders: std::collections::HashMap<u32, (u64, BodyId)>,

    /// Phase 11.5M: receiver for captured tracing events forwarded to the output log.
    log_rx: Option<std::sync::mpsc::Receiver<crate::log_capture::LogEntry>>,
    /// Exact modifier snapshot for registry-backed global shortcuts.
    shortcut_modifiers: somnium_ui::message::Modifiers,
    /// Cached default material ID for editor-created mesh entities.
    default_material_id: Option<u32>,
    /// Phase 14F: terrain edit mode (F6 or terrain tool button activates).
    terrain_edit_active: bool,
    /// Phase 14D: current terrain brush settings.
    terrain_brush: TerrainBrush,
    /// Inspector debug view (same codes as `SOMNIUM_SHADOW_DEBUG`; 0 = env).
    terrain_debug_view: f32,
    /// Active brush stroke (Some while LMB is held in terrain edit mode).
    terrain_stroke: Option<TerrainStroke>,
    /// Restore ops produced by `TerrainEditCmd` undo/redo, applied before render.
    terrain_restore_queue: TerrainRestoreQueue,
    /// Phase 20B: editor camera speed as a normalized 0..1 slider position.
    /// Game code reads the mapped speed via `EngineContext::camera_speed`.
    camera_speed_norm: f32,
    /// Viewport toolbar 3D resolution preset. 0 = Native (window pixels).
    viewport_resolution: usize,
    /// UE-style editor transport state and deterministic gameplay time.
    simulation_clock: SimulationClock,
    /// Transport state temporarily held while the offline path tracer
    /// accumulates a stationary scene.
    path_trace_previous_simulation_state: Option<SimulationState>,
    /// True from Play until Stop, including while a play session is paused.
    /// Editor-only overlays and authoring tools stay disabled for the session.
    play_session_active: bool,
    play_cursor: play_input::PlayCursor,
    /// The editor's Display preferences last applied (vsync, frame cap, frame generation, graphics tier). They
    /// apply at start and when changed, so a game's own request in between keeps winning.
    display_applied: Option<(bool, u32, bool, u32)>,
    /// The Camera Speed at Start preference last applied (ALYX-D), so the slider is not pinned to it.
    camera_speed_applied: Option<f32>,
    /// Carries fractional wall-clock time between 60 Hz physics steps.
    simulation_accumulator: f32,
    /// True after a mutating editor action until Save or New.
    scene_dirty: bool,
    /// CONTROL-L: this frame's day-cycle result, or `None` when no cycle is
    /// enabled. Recomputed every frame and never persisted — it is a cache of
    /// one evaluation, not state.
    day_state: Option<crate::time_of_day::DayState>,
    /// Fingerprint of the content root at the last inventory scan. `None`
    /// forces one, which is what every explicit invalidation point sets.
    asset_scan_stamp: Option<(u64, u64)>,
    /// CONTROL-N: the live weather. Unlike [`Self::day_state`] this genuinely
    /// *is* state — the two wetness scalars integrate over time — but it is
    /// still never saved: a scene reloads dry and wets again, which is the
    /// only honest answer when the file records causes rather than history.
    weather_state: crate::weather::WeatherState,
    /// The entity carrying the rain emitter, spawned on demand and despawned
    /// when the weather stops.
    precipitation_entity: Option<somnium_ecs::Entity>,
    /// Title-bar close requested a shutdown.
    ui_wants_exit: bool,
    /// The author answered "Save changes?" on the way out, so closing no longer asks.
    quit_confirmed: bool,
    /// Map load completed this frame; game code seeds fly-cam / boat after ECS reset.
    pending_map_load: Option<crate::MapLoadResult>,
    // ── Phase 16-C: scripting ────────────────────────────────────────────
    /// Live scripts: the lifecycle, the scheduler and the command applier.
    ///
    /// Public so game code can load assets and install the entity-to-body
    /// mapping `applyForce` needs; the engine drives the phases.
    pub scripts: crate::script_host::ScriptHost,
    /// Held keys and buttons as scripts see them. Separate from the
    /// editor's own input handling because a script's view is a *sampled*
    /// snapshot per fixed step, not an event stream.
    script_input: crate::script_input::ScriptInputTracker,
    /// Hardware-independent action maps shared by game code and scripts.
    input: somnium_input::InputSystem,
    /// The authored world as it was when Play was pressed. Stop restores
    /// it, which is what stops a script dirtying the edit-time scene.
    play_checkpoint: Option<crate::script_input::WorldCheckpoint>,
    /// Fixed steps elapsed in this play session. Part of the deterministic
    /// clock a script sees, and reset by Stop.
    script_step: u64,
    /// MORROWIND-N: fixed steps owed to a paused simulation.
    ///
    /// A counter rather than a flag so holding the Step control queues steps
    /// instead of dropping every one that arrives inside a single frame — at
    /// 60 Hz a key repeat is faster than the frame that would consume it.
    pending_steps: u32,
    /// Whether *this frame* is a hand-driven step.
    ///
    /// Separate from `pending_steps` because the counter is spent before the
    /// step it pays for actually runs: deriving the flag from it made
    /// `stepping` false during the very step it describes.
    stepping_now: bool,
}

/// One floating window's swapchain image, acquired before the frame that fills
/// it.
///
/// MORROWIND-J step 2. The viewport's window is the only one that needs this.
/// Its picture is recorded by the renderer, in the editor's own encoder, so the
/// surface has to be acquired before that encoder is built — and then carried
/// past the whole frame to the UI pass that draws the context bar over it and
/// the present that ends it.
struct AcquiredFrame {
    output: somnium_ui::wgpu::SurfaceTexture,
    view: somnium_ui::wgpu::TextureView,
    /// That surface's size, which the renderer's upscale target has to match.
    size: (u32, u32),
}

/// The engine's mark as a window icon, at the size the system asked for.
///
/// `None` on a build where the vendored source failed to rasterise, which
/// leaves the window with the system default rather than refusing to open.
fn brand_icon(size: u32) -> Option<winit::window::Icon> {
    let image = somnium_ui::brand::accent_mark(size)?;
    winit::window::Icon::from_rgba(image.rgba, image.size, image.size).ok()
}

/// Give a window the engine's mark in every place the system shows one.
///
/// Two icons, not one. Windows keeps `ICON_SMALL` for the title bar and the
/// window list and `ICON_BIG` for the taskbar button and alt-tab, and setting
/// only the small one leaves a blurred upscale in the place people actually
/// look. Every other platform takes the one icon and picks.
fn apply_brand_icon(attrs: WindowAttributes) -> WindowAttributes {
    #[allow(unused_mut)]
    let mut attrs = attrs.with_window_icon(brand_icon(somnium_ui::brand::SMALL));
    #[cfg(target_os = "windows")]
    {
        use winit::platform::windows::WindowAttributesExtWindows;
        attrs = attrs.with_taskbar_icon(brand_icon(somnium_ui::brand::LARGE));
    }
    attrs
}

/// A game's own icon on its main window, as [`apply_brand_icon`] sets the engine's; the mark if a file will not load.
fn apply_game_icon(attrs: WindowAttributes, small: &std::path::Path, large: &std::path::Path) -> WindowAttributes {
    let icon = |path: &std::path::Path| {
        let image = somnium_asset::material::load_material_texture(path).ok()?;
        winit::window::Icon::from_rgba(image.data, image.width, image.height).ok()
    };
    let Some(small) = icon(small) else { return apply_brand_icon(attrs) };
    info!("window icon: the game's own");
    #[allow(unused_mut)]
    let mut attrs = attrs.with_window_icon(Some(small));
    #[cfg(target_os = "windows")]
    {
        use winit::platform::windows::WindowAttributesExtWindows;
        attrs = attrs.with_taskbar_icon(icon(large));
    }
    #[cfg(not(target_os = "windows"))]
    let _ = large;
    attrs
}

/// Make a window belong to the editor's, where the platform has the notion.
///
/// MORROWIND-J step 2. Without this a floating panel is an unrelated top-level
/// window: clicking the editor raises the editor *over* it, so every panel
/// pulled out vanishes the moment it is used, which is the moment it is wanted.
/// An owned window is always above its owner in the z-order and is hidden and
/// restored with it, which is what a tool window is.
#[cfg(target_os = "windows")]
fn own_window(attrs: WindowAttributes, owner: &Window) -> WindowAttributes {
    use winit::platform::windows::WindowAttributesExtWindows;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = owner.window_handle() else {
        return attrs;
    };
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => attrs.with_owner_window(win32.hwnd.get()),
        // Not a Win32 window, which on this platform means something has gone
        // wrong elsewhere; an unowned window is still a usable one.
        _ => attrs,
    }
}

#[cfg(not(target_os = "windows"))]
fn own_window(attrs: WindowAttributes, _owner: &Window) -> WindowAttributes {
    attrs
}

/// A background window (`somnium_ui::background_window`) after it is shown: a tool window that is never activated,
/// so it has no taskbar button, is not in Alt+Tab and a click can't bring it forward. winit has neither style for a
/// main window, and rewrites the extended style when its own flags change, hence after `set_visible`.
#[cfg(target_os = "windows")]
fn keep_off_the_desktop(window: &Window) {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
        fn SetWindowLongPtrW(hwnd: isize, index: i32, value: isize) -> isize;
    }
    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
    const WS_EX_NOACTIVATE: isize = 0x0800_0000;
    if let Ok(handle) = window.window_handle()
        && let RawWindowHandle::Win32(win32) = handle.as_raw()
    {
        let hwnd = win32.hwnd.get();
        // SAFETY: the handle is this live window's own; only its extended style changes.
        unsafe {
            let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE);
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn keep_off_the_desktop(_window: &Window) {}

/// Whether a point on the desktop falls inside a window's client area.
///
/// Client rather than outer: a title bar belongs to the system, and a panel let
/// go over one has not been let go over the panel.
fn window_contains_screen_point(window: &Window, point: (f64, f64)) -> bool {
    let Ok(origin) = window.inner_position() else {
        return false;
    };
    let size = window.inner_size();
    let (x, y) = point;
    let (left, top) = (f64::from(origin.x), f64::from(origin.y));
    x >= left && y >= top && x < left + f64::from(size.width) && y < top + f64::from(size.height)
}

/// Where a window event belongs, once a second window exists.
///
/// MORROWIND-J step 2. The interesting arm is the third one. A floating
/// Outliner is finished the moment its widgets have seen the event; a floating
/// viewport is not, because flying the camera, dragging a gizmo and picking an
/// entity are not widget behaviour — they are the editor's, and the editor's
/// input path has to run for that window too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FloatingRoute {
    /// Not a floating window's event.
    Main,
    /// A floating window's, and dealt with.
    Handled,
    /// The floating viewport's: the widgets have had it and declined, and the
    /// editor's viewport tools still have to see it.
    Viewport,
}

/// A panel in its own OS window: the parts `somnium_ui` deliberately does not
/// own.
///
/// MORROWIND-J step 2. The widgets are not here and are not a copy of anything:
/// they are the panel's own nodes, detached from the dock and laid out against
/// this window instead (see [`somnium_ui::floating`]). Neither is the pass,
/// which the editor owns and every window shares. What this owns is the
/// platform: a window, a surface, and its configuration.
struct FloatingWindow {
    kind: somnium_ui::floating::FloatingKind,
    window: std::sync::Arc<Window>,
    surface: somnium_ui::wgpu::Surface<'static>,
    config: somnium_ui::wgpu::SurfaceConfiguration,
    /// Device pixels per layout unit on *this* window's display.
    ///
    /// Not the editor's. A floating panel can be dragged to a second monitor at
    /// a different scale factor, and sizing it by the editor's would make it
    /// the wrong apparent size there — the exact defect the shell fixed for its
    /// own window in Phase 27 and would have reintroduced for every panel
    /// pulled out of it.
    scale: f32,
    /// The last pointer position this window reported, in its device pixels.
    ///
    /// A panel carried out of this window by its header is let go somewhere,
    /// and "somewhere" has to be turned into a screen position to be compared
    /// with the editor's rectangle. Only this window knows the first half.
    cursor: winit::dpi::PhysicalPosition<f64>,
    /// How many frames this window has drawn, for `SOMNIUM_FLOAT_PNG`.
    frames: u64,
    captured: bool,
    /// Whether this window has yet reported what it drew.
    ///
    /// One line, once, naming the rectangle and the instance count. A floating
    /// window cannot be captured the way the editor's own frame can — the
    /// capture path reads the editor's swapchain — so without this the only
    /// evidence that a detached panel drew anything is somebody looking at it.
    reported: bool,
}

impl FloatingWindow {
    /// The window's size in the units the widget tree lays out in.
    ///
    /// Its own display's scale. The manager is told the same number in
    /// `resize_floating`, so the layout this produces and the pointer positions
    /// it converts agree — which is the half that matters, because a window
    /// laid out at one factor and clicked at another responds a fraction of the
    /// way from where it was touched, and the error grows across the panel.
    fn logical(&self) -> (f32, f32) {
        let scale = if self.scale > 0.0 { self.scale } else { 1.0 };
        (
            self.config.width as f32 / scale,
            self.config.height as f32 / scale,
        )
    }

    /// Reconfigure for a new physical size.
    ///
    /// A zero-sized surface is a validation error rather than a small one, and
    /// minimising a window is exactly how it happens.
    fn resize(
        &mut self,
        device: &somnium_ui::wgpu::Device,
        ui: &mut somnium_ui::UiManager,
        width: u32,
        height: u32,
    ) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(device, &self.config);
        ui.resize_floating(self.kind, self.logical(), self.scale);
    }

    /// Draw this window's panel into this window's swapchain.
    ///
    /// The panel is drawn from the editor's own interface, after the editor's
    /// frame has been recorded *and submitted*: one drawing context and one
    /// `UiPass` serve both windows, because both are one interface.
    ///
    /// `frame` is present for the viewport and nothing else. That window's
    /// surface was acquired before the editor's frame began, because the scene
    /// was recorded straight into it — so what arrives here is a swapchain
    /// image that already holds the picture, and the UI pass loads over it
    /// rather than clearing, exactly as it does in the editor's own window.
    fn render(
        &mut self,
        ui: &mut somnium_ui::UiManager,
        ctx: &RenderContext,
        frame: Option<AcquiredFrame>,
    ) {
        use somnium_ui::wgpu;
        if !ui.is_panel_floating(self.kind) {
            // Nothing of this panel is in this window, so there is nothing to
            // draw. Acquiring a frame to leave it blank would make the window
            // flicker on its way back to the dock.
            return;
        }
        let (output, view) = match frame {
            Some(frame) => (frame.output, frame.view),
            None => {
                let output = match self.surface.get_current_texture() {
                    wgpu::CurrentSurfaceTexture::Success(tex)
                    | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
                    // A window being resized or occluded fails to acquire, and
                    // skipping the frame is the whole of the correct response.
                    _ => return,
                };
                let view = output
                    .texture
                    .create_view(&wgpu::TextureViewDescriptor::default());
                (output, view)
            }
        };
        let physical = (self.config.width, self.config.height);
        let mut encoder = ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Floating Window Encoder"),
            });
        if let Some(cursor) = ui.floating_cursor(self.kind) {
            self.window.set_cursor(cursor.to_winit());
        }
        let surface = somnium_ui::pass::UiSurface::new(self.logical(), physical);
        let instances = ui.render_floating(
            self.kind,
            &ctx.device,
            &ctx.queue,
            &mut encoder,
            &view,
            surface,
        );
        ctx.queue.submit(std::iter::once(encoder.finish()));
        self.frames += 1;
        // Before `present`, because presenting hands the image back to the
        // swapchain and the texture is no longer ours to read.
        // At or past, and once: this window opens a frame or two after the
        // editor and would otherwise miss an exact target the editor quits on.
        if !self.captured && self.frames >= Self::capture_frame() {
            self.captured = true;
            if let Ok(path) = std::env::var("SOMNIUM_FLOAT_PNG") {
                // Named per panel, because a run can open four of them and four
                // windows writing one path leaves whichever finished last.
                let named = match path.rsplit_once('.') {
                    Some((stem, ext)) => format!("{stem}-{}.{ext}", self.kind.slug()),
                    None => format!("{path}-{}", self.kind.slug()),
                };
                somnium_renderer::capture::write_surface_png(
                    &ctx.device,
                    &ctx.queue,
                    &output.texture,
                    self.config.format,
                    &named,
                );
            }
        }
        ctx.queue.present(output);
        if !self.reported {
            self.reported = true;
            let bounds = ui.panel_bounds(self.kind);
            info!(
                kind = ?self.kind,
                window = ?physical,
                panel = ?(bounds.w, bounds.h),
                instances,
                "floating window drew its panel"
            );
        }
    }

    /// Which of this window's frames `SOMNIUM_FLOAT_PNG` writes.
    ///
    /// Shares `SOMNIUM_CAPTURE_FRAME` with the editor's own capture, so one
    /// run can write both and they are the same moment.
    fn capture_frame() -> u64 {
        std::env::var("SOMNIUM_CAPTURE_FRAME")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(240)
    }
}

impl<G: GameApp + 'static> Engine<G> {
    /// Start the engine loop. This will take control of the current thread.
    pub fn run(mut config: EngineConfig, mut game: G) -> Result<(), EngineError> {
        // Phase 11.5M: install both the fmt layer and the log-capture layer.
        let (capture_layer, log_rx) = crate::log_capture::make_log_capture();
        {
            use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};
            tracing_subscriber::registry()
                .with(tracing_subscriber::fmt::layer())
                .with(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                )
                .with(capture_layer)
                .try_init()
                .ok();
        }

        if config.content_root.is_relative() {
            config.content_root = std::env::current_dir()
                .unwrap_or_default()
                .join(&config.content_root);
        }
        info!(
            title = %config.window_title,
            size = ?config.window_size,
            target_fps = ?config.target_fps,
            vsync = config.vsync,
            "Somnium Engine starting"
        );

        let event_loop = EventLoop::new().map_err(|e| EngineError::EventLoop(e.to_string()))?;

        let initial_vp = (config.window_size.0 as f32, config.window_size.1 as f32);
        // Seam 4 resolves before the engine exists, because the content root
        // it produces is what the asset scan and the window title read.
        let settings_store = crate::settings::SettingsStore::load(
            crate::settings::default_global_path(),
            config_project_path(&config),
        );
        let autosave_interval = settings_store.project().autosave_interval_s;
        let resolved_root = std::path::PathBuf::from(&settings_store.project().content_root);
        if resolved_root.as_os_str().is_empty() {
            // An empty root would silently point the drawer at the working
            // directory; the declared default is the honest fallback.
            config.content_root = std::path::PathBuf::from("assets");
        } else {
            config.content_root = resolved_root;
        }
        let mut level_scenes = Vec::new();
        if let Some(root) = &config.project_root {
            let project =
                crate::authoring::project::ProjectPaths::open(root).map_err(EngineError::Config)?;
            project.create_directories().map_err(EngineError::Config)?;
            config.content_root = project
                .resolve(&project.manifest.content)
                .map_err(EngineError::Config)?;
            level_scenes = project.level_scenes();
            config.project_root = Some(project.root);
        }
        let mut registration = crate::authoring::GameRegistration::default();
        let project_foliage = crate::foliage_palette::load(&config).map_err(EngineError::Config)?;
        game.register_authoring(&mut registration);
        crate::authoring::registration::install(registration).map_err(EngineError::Config)?;
        if config.player_mode && config.startup_scene.is_none() {
            return Err(EngineError::Config(
                "Player mode requires a startup scene".into(),
            ));
        }
        if let Some(path) = &config.startup_scene {
            // Reject incomplete schema content before opening a game window.
            let (_, document) = crate::scene_file::read(path)
                .map_err(|e| EngineError::Config(format!("Startup scene: {e}")))?;
            let mut staging = World::new();
            let report = crate::scene_schema::scene_from_json(
                &mut staging,
                &crate::reflect_registry::component_registry(),
                &document,
            )
            .map_err(|e| EngineError::Config(format!("Startup scene: {e}")))?;
            if !report.warnings.is_empty() {
                return Err(EngineError::Config(format!(
                    "Startup scene has {} unresolved component(s)",
                    report.warnings.len(),
                )));
            }
        }
        let mut engine = Self {
            game: Box::new(game),
            time: TimeState::new(config.target_fps),
            config,
            world: World::new(),
            type_registry: crate::reflect_registry::component_registry(),
            authoring: None,
            authoring_frame_timings: [0.0; 6],
            cpu_watchdog: crate::cpu_watchdog::CpuWatchdog::default(),
            physics: None,
            audio: None,
            audio_scene: crate::audio_scene::AudioScene::default(),
            window: None,
            render_ctx: None,
            renderer: None,
            imported_uploads: import_cache::ImportedUploadCache::default(),
            ui_manager: None,
            a11y: None,
            jobs: JobSystem::default(),
            navigation_editor: crate::ai::NavigationEditor::default(),
            animation_authoring: crate::animation_authoring::AnimationAuthoringSystem::default(),
            designer_saves: crate::save_game::editor::DesignerSaves::default(),
            animation_event_owner: None,
            world_partition: None,
            world_partition_cell_size: 0.0,
            world_partition_pin: None,
            cell_streamer: crate::cell_streaming::CellStreamer::default(),
            ground_cover: crate::ground_cover::GroundCover::default(),
            asset_scan: None,
            asset_gate: somnium_asset::database::DebouncedAssetDb::default(),
            locale_catalog: None,
            pending_float: Vec::new(),
            floating: Vec::new(),
            floating_layout: somnium_ui::floating_layout::FloatingLayout::load(),
            next_asset_scan: std::time::Instant::now(),
            last_shader_poll: std::time::Instant::now(),
            job_profile: Vec::new(),
            job_zones_dropped: 0,
            deferred_previews: Vec::new(),
            preview_jobs: std::collections::HashMap::new(),
            preview_ready: std::collections::VecDeque::new(),
            material_asset_target: None,
            material_studio: Default::default(),
            material_documents: std::collections::HashMap::new(),
            material_runtime: std::collections::HashMap::new(),
            material_textures: std::collections::HashMap::new(),
            material_texture_jobs: std::collections::HashMap::new(),
            material_texture_failures: std::collections::HashMap::new(),
            material_sessions: std::collections::HashMap::new(),
            import_job: None,
            import_spawn_at: [0.0; 3],
            external_import_job: None,
            selection: crate::selection::Selection::default(),
            outliner_order: Vec::new(),
            outliner_hierarchy: crate::outliner_hierarchy::OutlinerHierarchy::default(),
            editing: editing_host::EditingState::default(),
            outliner_refreshed: None,
            outliner_seen: (0, None),
            settings: settings_store,
            camera_bookmarks: [None; 9],
            orbit_selection: false,
            camera_pose_request: None,
            piercing_candidates: Vec::new(),
            hovered_entity: None,
            hover_pick_due: false,
            hover_picked_at: std::time::Instant::now(),
            autosave: crate::autosave::AutosaveClock::new(autosave_interval),
            pending_recovery: None,
            recent_scenes: crate::settings::load_recent_scenes(),
            level_scenes,
            entity_clipboard: crate::clipboard::EntityClipboard::default(),
            camera_focus_request: None,
            state: LifecycleState::Uninitialized,
            undo_stack: UndoStack::new(128),
            field_gestures: std::collections::HashMap::new(),
            cursor_pos: (0.0, 0.0),
            viewport_size_hint: initial_vp,
            gizmo_drag: None,
            marquee: None,
            foliage_meshes: std::array::from_fn(|_| None),
            foliage_lod_meshes: std::array::from_fn(|_| None),
            foliage_failed: [false; 256],
            project_foliage,
            project_foliage_sources: std::collections::HashMap::new(),
            foliage_brush: somnium_renderer::terrain::foliage_paint::FoliageBrush::default(),
            foliage_paint_active: false,
            foliage_erase: false,
            foliage_batch: Vec::new(),
            foliage_grids: std::collections::HashMap::new(),
            foliage_visit: Vec::new(),
            foliage_stroke_seed: 0,
            foliage_painting: false,
            foliage_refusal_reported: false,
            vertex_paint_active: false,
            vertex_paint_brush: crate::vertex_paint::VertexPaintBrush::default(),
            vertex_paint_preview: 0,
            vertex_paint_sync: crate::vertex_paint::VertexPaintSync::default(),
            vertex_paint_mesh: None,
            vertex_paint_world: (glam::Mat4::ZERO, Vec::new()),
            vertex_paint_stroke: None,
            vertex_paint_clipboard: None,
            terrain_colliders: std::collections::HashMap::new(),
            log_rx: Some(log_rx),
            shortcut_modifiers: somnium_ui::message::Modifiers::default(),
            default_material_id: None,
            terrain_edit_active: false,
            terrain_brush: TerrainBrush::default(),
            terrain_debug_view: 0.0,
            terrain_stroke: None,
            terrain_restore_queue: TerrainRestoreQueue::default(),
            camera_speed_norm: crate::DEFAULT_CAMERA_SPEED_NORM,
            viewport_resolution: std::env::var("SOMNIUM_VIEWPORT_RES")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0)
                .min(4),
            simulation_clock: SimulationClock::default(),
            path_trace_previous_simulation_state: None,
            play_session_active: false,
            play_cursor: play_input::PlayCursor::default(),
            display_applied: None,
            camera_speed_applied: None,
            simulation_accumulator: 0.0,
            scene_dirty: false,
            day_state: None,
            asset_scan_stamp: None,
            weather_state: crate::weather::WeatherState::default(),
            precipitation_entity: None,
            ui_wants_exit: false,
            quit_confirmed: false,
            pending_map_load: None,
            scripts: crate::script_host::ScriptHost::default(),
            script_input: crate::script_input::ScriptInputTracker::new(),
            input: somnium_input::InputSystem::with_default_maps(),
            play_checkpoint: None,
            pending_steps: 0,
            stepping_now: false,
            script_step: 0,
        };

        engine.foliage_erase = crate::authoring_settings::BrushPreferences::load()
            .apply(&mut engine.terrain_brush, &mut engine.foliage_brush);
        event_loop
            .run_app(&mut engine)
            .map_err(|e| EngineError::EventLoop(e.to_string()))?;

        info!("Somnium Engine shut down cleanly");
        Ok(())
    }
}

impl<G: GameApp> Engine<G> {
    /// Drive the production partition from the terrain attachment and the
    /// scene camera. This is intentionally engine-owned: it needs both the ECS
    /// and the one shared job system, neither of which a UI panel should own.
    fn update_world_partition(&mut self) {
        use crate::world_partition::{
            CellCoord, CellLoadState, PartitionStore, StreamingSource, StreamingSourceKind,
            WorldPartition,
        };

        let owner = self
            .world
            .entities_with::<WorldPartitionComponent>()
            .find(|entity| {
                self.world.get::<TerrainComponent>(*entity).is_some()
                    && self.world.get::<WorldPartitionComponent>(*entity).is_some()
            });
        let Some(owner) = owner else {
            // Deleting/reloading the terrain must not strand streamed actors
            // in the ECS. Drain the coordinator before dropping it; empty
            // partitions disappear immediately.
            if let Some(partition) = self.world_partition.as_mut() {
                partition.remove_source(1);
                if let Some(pin) = self.world_partition_pin.take() {
                    partition.unpin(pin);
                }
                let _ = partition.update(
                    &mut self.world,
                    &mut self.jobs,
                    std::time::Instant::now() + std::time::Duration::from_millis(100),
                );
                let drained = partition.diagnostics().iter().all(|cell| {
                    cell.actor_count == 0
                        && !matches!(
                            cell.state,
                            CellLoadState::Loading | CellLoadState::Unloading
                        )
                });
                if drained {
                    self.world_partition = None;
                }
            }
            return;
        };
        let settings = self
            .world
            .get::<WorldPartitionComponent>(owner)
            .cloned()
            .expect("owner query required component");
        let requested_cell_size = f64::from(settings.cell_size);
        if !requested_cell_size.is_finite() || requested_cell_size <= 0.0 {
            if let Some(component) = self.world.get_mut::<WorldPartitionComponent>(owner) {
                component.status = "Cell size must be finite and positive".into();
            }
            return;
        }

        let can_rebuild = self.world_partition.as_ref().is_none_or(|partition| {
            partition
                .diagnostics()
                .iter()
                .all(|cell| cell.actor_count == 0)
        });
        if (self.world_partition.is_none()
            || (self.world_partition_cell_size - requested_cell_size).abs() > f64::EPSILON)
            && can_rebuild
        {
            self.world_partition = Some(WorldPartition::new(
                PartitionStore::new(self.config.content_root.join("world_partition")),
                requested_cell_size,
            ));
            self.world_partition_cell_size = requested_cell_size;
            self.world_partition_pin = None;
        }
        let Some(partition) = self.world_partition.as_mut() else {
            return;
        };
        let cell_size_change_pending =
            (self.world_partition_cell_size - requested_cell_size).abs() > f64::EPSILON;

        // A cell-size edit changes every coordinate. Drain the old grid before
        // rebuilding it, otherwise an enabled source keeps the old actors
        // resident forever and the Details control appears to do nothing.
        let desired_pin = (!cell_size_change_pending && settings.pin_cell).then_some(CellCoord {
            x: settings.pin_x,
            y: settings.pin_y,
            z: settings.pin_z,
        });
        if self.world_partition_pin != desired_pin {
            if let Some(old) = self.world_partition_pin.take() {
                partition.unpin(old);
            }
            if let Some(coord) = desired_pin {
                partition.pin(coord);
                self.world_partition_pin = Some(coord);
            }
        }

        // The view is game-owned. In Hello Engine the Camera entity is an
        // authored settings object and its Transform is not the moving editor
        // camera (and during Play it is not the player camera either). The
        // renderer is the one production handoff shared by all games: after
        // `GameApp::on_render` its camera is the exact view this frame draws.
        let camera_position = self
            .renderer
            .as_ref()
            .map(|renderer| renderer.camera_pos.as_dvec3().to_array());
        if settings.enabled && !cell_size_change_pending {
            if let Some(position) = camera_position {
                partition.set_source(StreamingSource {
                    id: 1,
                    position,
                    radius: f64::from(settings.load_radius.max(0.0)),
                    priority: settings.source_priority.min(u32::from(u8::MAX)) as u8,
                    kind: StreamingSourceKind::Camera,
                });
            }
        } else {
            partition.remove_source(1);
        }

        let update_error = partition
            .update(
                &mut self.world,
                &mut self.jobs,
                std::time::Instant::now() + std::time::Duration::from_millis(100),
            )
            .err();
        let diagnostics = partition.diagnostics();
        let loaded = diagnostics
            .iter()
            .filter(|cell| cell.state == CellLoadState::Loaded)
            .count();
        let pending = diagnostics
            .iter()
            .filter(|cell| {
                matches!(
                    cell.state,
                    CellLoadState::Loading | CellLoadState::Unloading
                )
            })
            .count();
        let wanted = diagnostics
            .iter()
            .filter(|cell| cell.priority.is_some())
            .count();
        let actors = diagnostics
            .iter()
            .map(|cell| cell.actor_count)
            .sum::<usize>();
        if let Some(component) = self.world.get_mut::<WorldPartitionComponent>(owner) {
            component.wanted_cells = u32::try_from(wanted).unwrap_or(u32::MAX);
            component.loaded_cells = u32::try_from(loaded).unwrap_or(u32::MAX);
            component.pending_cells = u32::try_from(pending).unwrap_or(u32::MAX);
            component.resident_actors = u32::try_from(actors).unwrap_or(u32::MAX);
            component.status = update_error.map_or_else(
                || {
                    if cell_size_change_pending {
                        format!(
                            "Changing cell size to {requested_cell_size:.1} m; unloading old grid"
                        )
                    } else if !settings.enabled && settings.pin_cell {
                        "Camera streaming disabled; manual pin remains active".into()
                    } else if !settings.enabled {
                        "Camera streaming disabled; unloading cells".into()
                    } else if camera_position.is_none() {
                        "Waiting for the active renderer camera".into()
                    } else {
                        format!("{loaded} loaded, {pending} pending, {wanted} wanted")
                    }
                },
                |error| format!("Streaming job rejected: {error:?}"),
            );
        }
    }

    fn load_material_document(&mut self, asset_id: somnium_asset::database::AssetId) -> bool {
        if self.material_documents.contains_key(&asset_id) {
            return true;
        }
        let record = self
            .asset_gate
            .published()
            .and_then(|snapshot| snapshot.get(asset_id))
            .cloned();
        let Some(record) = record else {
            return false;
        };
        match somnium_asset::material::load_material(&record.absolute_path) {
            Ok(asset) => {
                self.material_documents.insert(
                    asset_id,
                    MaterialDocument {
                        path: record.absolute_path,
                        asset,
                        dirty: false,
                    },
                );
                true
            }
            Err(error) => {
                warn!(%error, "material asset could not be opened");
                false
            }
        }
    }

    /// Reconstruct every authored material reference after scene load, without
    /// requiring the entity to be selected first.
    ///
    /// Runs every frame, so it walks the world once: each asset resolves once
    /// however many entities share it, and only stale bindings are written.
    /// Resolving per referencing entity, each walking the whole world, cost
    /// 70 ms a frame on Town (323 decals x 10,167 entities).
    fn sync_authored_material_components(&mut self) {
        let bound: Vec<_> = self
            .world
            .entities_with::<MaterialComponent>()
            .filter_map(|entity| Some((entity, *self.world.get::<MaterialComponent>(entity)?)))
            .filter(|(_, material)| material.asset != somnium_asset::database::AssetId::NONE)
            .collect();
        let mut runtime = std::collections::HashMap::new();
        for (_, material) in &bound {
            if runtime.contains_key(&material.asset) {
                continue;
            }
            let id = if self.load_material_document(material.asset) {
                self.queue_material_textures(material.asset);
                self.resolve_material_runtime(material.asset)
            } else {
                None
            };
            runtime.insert(material.asset, id);
        }
        for (entity, material) in bound {
            if let Some(Some(id)) = runtime.get(&material.asset).copied()
                && id != material.runtime_id
                && let Some(component) = self.world.get_mut::<MaterialComponent>(entity)
            {
                component.runtime_id = id;
            }
        }
    }

    // ── Phase 16-C: driving scripts from the frame loop ──────────────────

    /// The clock a script sees. Fixed-step callbacks are handed
    /// `fixed_delta` and simulation time and nothing else, because those
    /// are the only two values that are the same on a replay.
    fn script_time(&self, fixed_dt: f32, dt: f32) -> somnium_script::snapshot::TimeSnapshot {
        somnium_script::snapshot::TimeSnapshot {
            fixed_delta: fixed_dt,
            delta: dt,
            simulation_time: f64::from(self.simulation_clock.elapsed_seconds),
            step: self.script_step,
            // MORROWIND-N. True only on a frame the step control drove; while
            // Playing it is always false, which is what makes the flag mean
            // "held" rather than "in the editor".
            stepping: self.stepping_now,
        }
    }

    fn sync_scripts(&mut self, dt: f32) {
        let phase = somnium_script::runtime::PhaseInput {
            time: self.script_time(self.simulation_clock.fixed_delta_seconds, dt),
            input: self.script_input.snapshot(),
        };
        let mut services = crate::script_host::HostServices {
            physics: self.physics.as_mut(),
            audio: self.audio.as_mut(),
            ui: self.game.ui_documents(),
        };
        let report = self.scripts.sync(&mut self.world, &phase, &mut services);
        if report.hit_cap {
            warn!("script initialisation hit its cycle cap; see the Output Log");
        }
    }

    fn script_fixed_update(&mut self, fixed_dt: f32, dt: f32) {
        let time = self.script_time(fixed_dt, dt);
        let input = self.script_input.snapshot();
        let mut services = crate::script_host::HostServices {
            physics: self.physics.as_mut(),
            audio: self.audio.as_mut(),
            ui: self.game.ui_documents(),
        };
        self.scripts
            .fixed_update(&mut self.world, time, &input, &mut services);
    }

    fn script_update(&mut self, dt: f32) {
        let time = self.script_time(self.simulation_clock.fixed_delta_seconds, dt);
        let input = self.script_input.snapshot();
        let mut services = crate::script_host::HostServices {
            physics: self.physics.as_mut(),
            audio: self.audio.as_mut(),
            ui: self.game.ui_documents(),
        };
        self.scripts
            .update(&mut self.world, time, &input, &mut services);
    }

    fn script_behavior_update(&mut self, dt: f32) {
        let time = self.script_time(self.simulation_clock.fixed_delta_seconds, dt);
        let input = self.script_input.snapshot();
        let mut services = crate::script_host::HostServices {
            physics: self.physics.as_mut(),
            audio: self.audio.as_mut(),
            ui: self.game.ui_documents(),
        };
        self.scripts
            .tick_behaviors(&mut self.world, time, &input, &mut services);
    }

    /// Phase 16-E: recompile scripts whose file changed and settled.
    ///
    /// A quarter of a second is long enough to cover an editor that
    /// writes a file in several chunks and short enough that the reload
    /// feels immediate. Nothing here can break a running session: a file
    /// that no longer compiles keeps its live instances and publishes
    /// diagnostics.
    fn poll_script_reloads(&mut self) {
        const SETTLE: std::time::Duration = std::time::Duration::from_millis(250);
        let (reloaded, failed) = self.scripts.reload_changed(SETTLE);
        if reloaded == 0 && failed == 0 {
            return;
        }
        if let Some(ui) = self.ui_manager.as_mut() {
            if failed == 0 {
                ui.clear_script_errors();
                ui.push_toast(&format!("Reloaded {reloaded} script(s)"));
            } else {
                ui.push_toast(&format!(
                    "{failed} script(s) still failing — see the Output Log"
                ));
            }
        }
    }

    /// Move everything scripts produced into the editor's Output Log.
    ///
    /// Always drained, even while stopped, so a compile error raised by an
    /// import is not stuck in a buffer until the next Play.
    fn drain_script_output(&mut self) {
        let logs = self.scripts.take_logs();
        let diagnostics = self.scripts.take_diagnostics();
        let rejections = self.scripts.take_rejections();
        if logs.is_empty() && diagnostics.is_empty() && rejections.is_empty() {
            return;
        }
        let errors = diagnostics
            .iter()
            .filter(|d| d.severity == somnium_script::backend::Severity::Error)
            .count();
        if let Some(ui) = self.ui_manager.as_mut() {
            for line in logs {
                ui.append_log(&line.to_string());
            }
            for diagnostic in &diagnostics {
                ui.append_log(&format!("[script] {diagnostic}"));
            }
            for rejection in rejections {
                ui.append_log(&format!("[script rejected] {rejection}"));
            }
            if errors > 0 {
                ui.set_script_error_count(errors);
            }
        }
    }

    // ── Phase 16-D: the editor's scripting actions ───────────────────────

    /// Finish a rubber-band: everything whose origin projects inside it is
    /// selected, and `command()` adds to the selection rather than replacing
    /// it — the same modifier that adds a single row in the Outliner.
    fn apply_marquee(&mut self, band: crate::selection::Marquee) {
        let Some(renderer) = self.renderer.as_ref() else {
            return;
        };
        let view_proj = renderer.picking_view_proj();
        let viewport = self.viewport_size();
        let caught: Vec<_> = self
            .world
            .entities()
            .filter(|entity| {
                let flags = self
                    .world
                    .get::<EditorFlags>(*entity)
                    .copied()
                    .unwrap_or_default();
                !flags.locked && !flags.hidden
            })
            .filter_map(|entity| {
                let position = self
                    .world
                    .get::<WorldTransform>(entity)
                    .map(|world| world.0.to_scale_rotation_translation().2)
                    .or_else(|| {
                        self.world
                            .get::<Transform>(entity)
                            .map(|transform| transform.translation)
                    })?;
                let clip = view_proj * position.extend(1.0);
                let ndc = glam::Vec3::new(clip.x, clip.y, clip.z) / clip.w;
                band.contains_ndc(ndc, clip.w, viewport).then_some(entity)
            })
            .collect();

        let additive = self
            .ui_manager
            .as_ref()
            .is_some_and(somnium_ui::UiManager::command_modifier_held);
        if additive {
            for entity in caught {
                if !self.selection.contains(entity) {
                    self.selection.toggle(entity);
                }
            }
        } else if caught.is_empty() {
            self.selection.clear();
        } else {
            self.selection.set_many(caught);
        }
        self.after_selection_change();
    }

    /// The generated Preferences panels and the overrides in force.
    fn settings_panels(
        &self,
    ) -> (
        Vec<somnium_ui::editor::inspector_gen::GeneratedComponentPanel>,
        Vec<(
            somnium_ecs::reflect::StableId,
            somnium_ecs::reflect::FieldId,
            String,
        )>,
    ) {
        let editors = somnium_ui::editor::property_editors::PropertyEditorRegistry::standard();
        let rules = somnium_ui::editor::editing_rules::EditingRulesRegistry::default();
        let (world, entity) = self.settings.world();
        let panels = crate::settings::SettingsStore::schemas()
            .into_iter()
            .filter_map(|schema| {
                let values = (schema.snapshot)(world, entity)?;
                Some(somnium_ui::editor::inspector_gen::generate_component_panel(
                    &schema, &values, &editors, &rules,
                ))
            })
            .collect();
        let overrides = self
            .settings
            .overrides()
            .into_iter()
            .map(|(component, field, name)| (component, field, format!("overridden by {name}")))
            .collect();
        (panels, overrides)
    }

    /// Write an autosave, without disturbing the scene's dirty state.
    ///
    /// An autosave is a copy, not a save: it must not mark the scene clean,
    /// because the person has not saved anything and the title bar would be
    /// lying to them.
    fn write_autosave(&mut self, reason: crate::autosave::AutosaveReason) {
        if self.config.player_mode {
            return;
        }
        let path = crate::autosave::autosave_path(&self.config.content_root, reason);
        if let Some(parent) = path.parent()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            warn!(%error, "could not create the autosave folder");
            return;
        }
        match crate::scene_schema::save_scene_schema(
            &mut self.world,
            &self.type_registry,
            &path.to_string_lossy(),
        ) {
            Ok(()) => info!(?reason, "autosaved"),
            Err(error) => warn!(%error, "autosave failed"),
        }
    }

    /// Per-frame autosave tick, and the interval setting tracking its control.
    /// CPU profiler zones for the frame stages that had none, so a timing
    /// run attributes the whole frame instead of leaving a remainder.
    fn zone_begin(&mut self, name: &'static str) {
        if let Some(r) = self.renderer.as_mut() {
            r.profiler.cpu_begin(name);
        }
    }

    fn zone_end(&mut self) {
        if let Some(r) = self.renderer.as_mut() {
            r.profiler.cpu_end();
        }
    }

    /// `SOMNIUM_MOVIE_DIR` (17 Oct 2026, trailer captures): while a Play session runs and `<dir>/REC` holds
    /// `{"take": "name", "look": [[seconds, dx, dy], ...]}`, every frame's finished picture (before the HUD and the
    /// editor) is written to `<dir>/<take>/NNNNNN.ppm`, and the view turns by the look rate (mouse counts a second)
    /// eased linearly between the keys. With `time::movie_step` each frame is one fixed slice of game time.
    fn movie_frame(&mut self) {
        static DIR: std::sync::LazyLock<Option<std::path::PathBuf>> =
            std::sync::LazyLock::new(|| std::env::var_os("SOMNIUM_MOVIE_DIR").map(std::path::PathBuf::from));
        static TAKE: std::sync::Mutex<Option<(String, u32)>> = std::sync::Mutex::new(None);
        let (Some(dir), Some(step)) = (DIR.as_ref(), crate::time::movie_step()) else { return };
        let Ok(mut take) = TAKE.lock() else { return };
        let playing = self.play_session_active && self.simulation_clock.state == SimulationState::Playing;
        let order = std::fs::read_to_string(dir.join("REC")).ok().filter(|_| playing)
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
        let Some(name) = order.as_ref().and_then(|o| o["take"].as_str())
            .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        else {
            *take = None;
            return;
        };
        let frame = match take.as_ref() {
            Some((current, n)) if current == name => *n,
            _ => 0,
        };
        let folder = dir.join(name);
        let _ = std::fs::create_dir_all(&folder);
        let Some(renderer) = self.renderer.as_mut() else { return };
        if renderer.request_authoring_capture(&folder.join(format!("{frame:06}.ppm")), false).is_err() {
            return;
        }
        *take = Some((name.to_owned(), frame + 1));
        let t = frame as f32 * step.as_secs_f32();
        let keys: Vec<[f32; 3]> = order.as_ref().and_then(|o| serde_json::from_value(o["look"].clone()).ok()).unwrap_or_default();
        let rate = match keys.iter().position(|k| k[0] > t) {
            None => keys.last().map_or([0.0; 2], |k| [k[1], k[2]]),
            Some(0) => [keys[0][1], keys[0][2]],
            Some(i) => {
                let (a, b) = (keys[i - 1], keys[i]);
                let u = ((t - a[0]) / (b[0] - a[0]).max(1e-4)).clamp(0.0, 1.0);
                [a[1] + (b[1] - a[1]) * u, a[2] + (b[2] - a[2]) * u]
            }
        };
        if rate != [0.0; 2] {
            let dt = step.as_secs_f32();
            let event = EngineEvent::MouseMotion { delta_x: rate[0] * dt, delta_y: rate[1] * dt };
            let (Some(physics), Some(audio), Some(ui)) = (self.physics.as_mut(), self.audio.as_mut(), self.ui_manager.as_mut()) else { return };
            let mut ctx = EngineContext::new(&self.time, &self.config, &mut self.world, physics, audio, &mut self.jobs,
                &mut self.navigation_editor, self.render_ctx.as_ref(), self.renderer.as_mut(), &mut self.selection.primary, ui,
                crate::camera_speed_from_normalized(self.camera_speed_norm), self.simulation_clock, &mut self.scripts);
            self.game.on_event(&mut ctx, &event);
        }
    }

    fn tick_autosave(&mut self, dt: f32) {
        self.autosave
            .set_interval(self.settings.project().autosave_interval_s);
        if self.autosave.tick(dt, self.scene_dirty) {
            self.write_autosave(crate::autosave::AutosaveReason::Interval);
        }
    }

    /// Offer a recoverable autosave, once, at launch.
    ///
    /// Offered rather than applied: silently replacing the scene somebody
    /// opened with a file they have never seen is a worse failure than losing
    /// the autosave, and they are the only one who knows which they want.
    fn check_crash_recovery(&mut self) {
        if self.config.player_mode {
            return;
        }
        let scene = std::path::PathBuf::from("scene.somnium");
        self.pending_recovery = crate::autosave::find_recovery(&self.config.content_root, &scene);
        if let Some(recovery) = &self.pending_recovery {
            let reason = match recovery.reason {
                crate::autosave::AutosaveReason::BeforePlay => "before Play",
                crate::autosave::AutosaveReason::Interval => "autosave",
            };
            let message = format!("Unsaved work was recovered ({reason}) — File > Open it");
            if let Some(ui) = self.ui_manager.as_mut() {
                ui.append_log(&format!(
                    "[scene] recovered {} ({reason})",
                    recovery.path.display()
                ));
                ui.push_toast(&message);
            }
        }
    }

    /// Open a `.somnium` file, routing on what it actually is.
    ///
    /// CONTROL-J's first bullet, and the `NEXT:` line at the top of
    /// `context.md`. Until now every `LoadScene` went to `map::load_map`,
    /// which only accepts version-2 map recipes — so a scene the editor had
    /// just saved could not be opened by the editor that saved it.
    ///
    /// Three formats, three routes, chosen by name rather than by a number:
    /// a map recipe rebuilds through the map factory, a schema scene rebuilds
    /// through the registry plus GPU reconstruction, and anything else is
    /// refused with a reason rather than half-read.
    fn load_scene_file(&mut self, path: &str) {
        use crate::scene_file::SceneKind;

        let (header, document) = match crate::scene_file::read(std::path::Path::new(path)) {
            Ok(parts) => parts,
            Err(error) => {
                warn!(%error, "could not read scene");
                if let Some(ui) = self.ui_manager.as_mut() {
                    ui.push_toast("Could not read that scene");
                }
                return;
            }
        };
        let kind = SceneKind::of(&document);
        let _ = header;
        self.animation_authoring
            .clear(&mut self.world, self.physics.as_mut());
        self.navigation_editor.clear(&mut self.world);
        self.animation_event_owner = None;

        // The renderer's scene-side state is torn down once, for every route,
        // so a half-loaded scene cannot inherit the previous one's colliders.
        for (_, (_, body)) in self.terrain_colliders.drain() {
            if let Some(p) = self.physics.as_mut() {
                p.destroy_body(body);
            }
        }

        match kind {
            SceneKind::MapRecipe | SceneKind::LegacyDump => {
                self.reset_editing(None);
                let Some((renderer, render_ctx)) =
                    self.renderer.as_mut().zip(self.render_ctx.as_ref())
                else {
                    return;
                };
                match crate::load_map(&mut self.world, renderer, render_ctx, path) {
                    Ok(result) => {
                        info!("Loaded map {path} ({:?})", result.kind);
                        self.after_scene_load(path);
                        self.pending_map_load = Some(result);
                    }
                    Err(error) => {
                        warn!("LoadScene failed: {error}");
                        if let Some(ui) = self.ui_manager.as_mut() {
                            ui.push_toast("Scene failed to load");
                        }
                    }
                }
            }
            SceneKind::Schema => self.load_schema_scene(path, &document),
            SceneKind::Unsupported(version) => {
                warn!(version, "scene version this build does not read");
                if let Some(ui) = self.ui_manager.as_mut() {
                    ui.push_toast(&format!("Scene version {version} is not supported"));
                }
            }
        }
    }

    /// Rebuild the world from a version-3 schema scene, then rebuild the GPU
    /// state the file deliberately does not contain.
    ///
    /// A scene stores *authored* facts. Vertex offsets, renderer material
    /// slots and terrain GPU buffers are session state — CONTROL-D was
    /// explicit that runtime pool ids must never reach disk — so loading one
    /// means reconstructing all three from what the file does say.
    fn load_schema_scene(&mut self, path: &str, document: &serde_json::Value) {
        if let Some((renderer, render_ctx)) = self.renderer.as_mut().zip(self.render_ctx.as_ref()) {
            renderer.wait_gpu(render_ctx);
            renderer.reset_scene_gpu(render_ctx);
        }
        self.release_outgoing_scene_gpu(document);
        for entity in self.world.entities().collect::<Vec<_>>() {
            self.world.despawn(entity);
        }

        // The edit layer beside the scene: the author's own changes, applied before anything spawns.
        let edited = self.edits_before_scene_spawn(path, document);
        let document = edited.as_ref().unwrap_or(document);
        let report = match crate::scene_schema::scene_from_json(
            &mut self.world,
            &self.type_registry,
            document,
        ) {
            Ok(report) => report,
            Err(error) => {
                warn!(%error, "scene failed to load");
                if let Some(ui) = self.ui_manager.as_mut() {
                    ui.push_toast("Scene failed to load");
                }
                return;
            }
        };
        for warning in &report.warnings {
            if let Some(ui) = self.ui_manager.as_mut() {
                ui.append_log(&format!("[scene] {} — {}", warning.entity, warning.message));
            }
        }

        self.release_unused_material_textures();
        self.reconstruct_scene_gpu(path);
        crate::propagate_transforms(&mut self.world);
        info!(
            "Loaded scene {path} ({} entities, {} warnings)",
            report.entities.len(),
            report.warnings.len()
        );
        self.after_scene_load(path);
        self.edits_after_scene_spawn();
    }

    /// Where an `ImportedMesh.source` lives on disk, contained by the project.
    fn imported_source_path(&self, source: &str) -> Result<std::path::PathBuf, String> {
        let source_path = std::path::Path::new(source);
        match self.config.project_root.as_ref() {
            Some(root) => crate::authoring::project::ProjectPaths::open(root)
                .and_then(|project| project.resolve(source_path)),
            None => Ok(source_path.to_path_buf()),
        }
    }

    /// Hand the outgoing scene's GPU uploads back before `incoming` arrives.
    ///
    /// Nothing used to be released: every level opened in a session stayed in
    /// the geometry pool, the bindless table and BLAS memory. Gardens then
    /// Road filled the 256 MB vertex pool, so interiors opened next lost every
    /// mesh ("Mesh skipped" — populated outliner, empty viewport), and Town's
    /// ~880 images after any other level exhausted the texture table (panic).
    ///
    /// Imported sources the incoming scene also uses stay resident and are
    /// reused; the rest, the old entities' own uploads (primitives, blockouts)
    /// and the foliage palette are released. Foliage re-uploads lazily for the
    /// kinds the next terrain actually paints. Runs with the GPU idle.
    fn release_outgoing_scene_gpu(&mut self, incoming: &serde_json::Value) {
        let keep: std::collections::HashSet<std::path::PathBuf> = incoming
            .get("entities")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|entity| {
                entity
                    .pointer("/components/somnium.ImportedMesh/fields/source")?
                    .as_str()
            })
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .filter_map(|source| somnium_vfs::canonicalize(self.imported_source_path(source).ok()?).ok())
            .collect();
        let released = self.imported_uploads.retain_sources(&keep);
        let retained = self.imported_uploads.vertex_offsets();

        // A skipped upload reports offset 0 with no indices; offset 0 is a
        // real mesh, so only allocations that drew something are released.
        let mut meshes: std::collections::BTreeSet<u32> = released
            .iter()
            .filter(|node| node.index_count > 0)
            .map(|node| node.vertex_offset)
            .collect();
        let mut materials: std::collections::BTreeSet<u32> =
            released.iter().map(|node| node.material_id).collect();
        for entity in self.world.entities() {
            if let Some(mesh) = self.world.get::<MeshComponent>(entity)
                && mesh.index_count > 0
                && !retained.contains(&mesh.vertex_offset)
            {
                meshes.insert(mesh.vertex_offset);
            }
        }
        let foliage = self
            .project_foliage_sources
            .drain()
            .flat_map(|(_, parts)| parts)
            .chain(self.foliage_meshes.iter_mut().filter_map(Option::take).flatten())
            .chain(self.foliage_lod_meshes.iter_mut().filter_map(Option::take).flatten())
            .collect::<Vec<_>>();
        self.foliage_failed = [false; 256];
        self.ground_cover.clear();
        for part in foliage {
            if part.index_count > 0 && !retained.contains(&part.vertex_offset) {
                meshes.insert(part.vertex_offset);
            }
            materials.insert(part.material_id);
        }

        let Some((renderer, ctx)) = self.renderer.as_mut().zip(self.render_ctx.as_ref()) else {
            return;
        };
        let (meshes, textures) = renderer.release_uploads(ctx, meshes, materials);
        let (vertex_bytes, index_bytes) = renderer.geometry.live_bytes();
        info!(
            meshes,
            textures,
            kept_sources = keep.len(),
            live_textures = renderer.texture_pool.live_count(),
            vertex_mib = vertex_bytes / 1_048_576,
            index_mib = index_bytes / 1_048_576,
            "Released outgoing scene uploads"
        );
    }

    /// Hand back the authored materials' textures (`material_textures`) the scene just spawned does not use.
    ///
    /// They were kept for the rest of the session: every level's decals and lamp glass stayed on the card (RGBA8, no
    /// mips) after it was left, 451 MB of the title's in every level and 170 MB more for each level visited (release101
    /// MEMORY.md). Runs inside the scene load after the new entities spawn and before anything is submitted, so the GPU
    /// is still idle from `wait_gpu`. Textures the scene does use stay; the rest load again, as at first, when a scene
    /// names them (`sync_authored_material_components`, the particles).
    fn release_unused_material_textures(&mut self) {
        let mut keep = std::collections::HashSet::new();
        for material in scene_material_assets(&self.world) {
            if let Some(document) = self.material_documents.get(&material) {
                let asset = &document.asset;
                keep.extend([
                    asset.albedo_map,
                    asset.normal_map,
                    asset.metallic_roughness_map,
                    asset.occlusion_map,
                    asset.emissive_map,
                    asset.height_map,
                ]);
            }
        }
        for entity in self.world.entities_with::<crate::ParticleEmitter>() {
            if let Some(emitter) = self.world.get::<crate::ParticleEmitter>(entity) {
                keep.insert(emitter.texture);
            }
        }
        let released = unused_material_textures(&mut self.material_textures, &keep);
        if released.is_empty() {
            return;
        }
        let Some((renderer, ctx)) = self.renderer.as_mut().zip(self.render_ctx.as_ref()) else {
            return;
        };
        for &slot in &released {
            if slot >= 0 && renderer.texture_pool.release(slot as u32) {
                renderer.global_pool.clear_slot(slot as usize);
            }
        }
        renderer.global_pool.update_textures(&ctx.device);
        // A material still naming a freed slot would sample whatever image takes it next: each one is written again
        // from the map, so a freed map reads as none until its texture is back.
        let assets: Vec<_> = self.material_runtime.keys().copied().collect();
        for asset in assets {
            self.refresh_material_gpu(asset);
        }
        info!(
            released = released.len(),
            kept = self.material_textures.len(),
            "Released material textures the scene does not use"
        );
    }

    /// Re-upload the GPU state a schema scene does not carry.
    fn reconstruct_scene_gpu(&mut self, path: &str) {
        let all: Vec<Entity> = self.world.entities().collect();
        self.restore_entity_gpu(&all);
        self.restore_terrain_gpu(path);
    }

    /// Re-upload primitives and imported meshes for `entities`: a scene open passes every entity, a streamed cell
    /// its own.
    fn restore_entity_gpu(&mut self, entities: &[Entity]) {
        // ── primitives ──────────────────────────────────────────────────────
        // A `MeshKind` says what the geometry *is*; the `MeshComponent` beside
        // it holds offsets into a buffer that no longer exists. Regenerating
        // and overwriting in place keeps the entity's identity, its parent and
        // its authored material — which is why this is not the game layer's
        // despawn-and-respawn auto-attach.
        let primitives: Vec<_> = entities
            .iter()
            .copied()
            .filter_map(|entity| Some((entity, *self.world.get::<MeshKind>(entity)?)))
            .collect();
        if !primitives.is_empty()
            && let Some((renderer, render_ctx)) =
                self.renderer.as_mut().zip(self.render_ctx.as_ref())
        {
            for (entity, kind) in primitives {
                let (vertices, indices) = match kind {
                    MeshKind::Cube => somnium_asset::generate_cube(1.0),
                    MeshKind::Plane => somnium_asset::generate_plane(1.0, 1),
                    MeshKind::Sphere => somnium_asset::generate_sphere(0.5, 16, 16),
                    MeshKind::Cylinder => somnium_asset::generate_cylinder(0.5, 1.0, 16),
                };
                let binding = self.world.get::<MaterialComponent>(entity).copied();
                let material = match binding {
                    Some(material)
                        if material.runtime_id != 0
                            || material.asset != somnium_asset::database::AssetId::NONE =>
                    {
                        material.runtime_id
                    }
                    _ => *self.default_material_id.get_or_insert_with(|| {
                        renderer.materials_pool.add_material(
                            &render_ctx.queue,
                            somnium_renderer::material::pool::GpuMaterial::from_asset(
                                &somnium_asset::material::MaterialAsset::default(),
                                |_| -1,
                            ),
                        )
                    }),
                };
                let _ = self.world.insert_component(
                    entity,
                    MaterialComponent {
                        asset: binding.map_or(somnium_asset::database::AssetId::NONE, |m| m.asset),
                        runtime_id: material,
                    },
                );
                let alloc =
                    renderer
                        .geometry
                        .upload_mesh(&render_ctx.queue, &vertices, &indices, material);
                let mesh = MeshComponent {
                    vertex_offset: alloc.vertex_offset,
                    index_offset: alloc.index_offset,
                    index_count: alloc.index_count,
                };
                if let Some(existing) = self.world.get_mut::<MeshComponent>(entity) {
                    *existing = mesh;
                } else {
                    let _ = self.world.insert_component(entity, mesh);
                }
            }
        }

        // Imported nodes retain a durable source instead of saving GPU offsets.
        let imported_started = std::time::Instant::now();
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.texture_upload_stats = Default::default();
        }
        let mut imported = std::collections::BTreeMap::<String, Vec<(Entity, u32)>>::new();
        for &entity in entities {
            if let Some(source) = self.world.get::<crate::ImportedMesh>(entity) {
                imported
                    .entry(source.source.clone())
                    .or_default()
                    .push((entity, source.node));
            }
        }
        // What each bank needs, decided first: nothing (uploaded before, every
        // part textured), textures for parts uploaded before without them, or
        // a first upload. Only the parts this level uses get their materials'
        // textures: a bank of 172 parts of which a level draws five no longer
        // uploads, or decodes, all 172 parts' maps.
        let drawing = self.renderer.is_some() && self.render_ctx.is_some();
        let mut restores = Vec::new();
        for (source, entities) in imported {
            let resolved = match self.imported_source_path(&source) {
                Ok(path) => path,
                Err(error) => {
                    warn!(%error,%source,"Imported mesh path rejected");
                    continue;
                }
            };
            let stamp = import_cache::SourceStamp::read(&resolved);
            let cached = stamp
                .as_ref()
                .and_then(|stamp| self.imported_uploads.get(stamp));
            let parts: std::collections::HashSet<usize> =
                entities.iter().map(|(_, ordinal)| *ordinal as usize).collect();
            let load = match (&cached, &stamp) {
                (Some(_), Some(stamp)) => {
                    let missing = self.imported_uploads.untextured(stamp, &parts);
                    (!missing.is_empty()).then_some(missing)
                }
                (Some(_), None) => None,
                (None, _) => Some(parts.clone()),
            };
            let load = load.filter(|_| drawing).map(|parts| (resolved, parts));
            restores.push((source, entities, stamp, cached, load, parts));
        }
        // Each bank is read and decoded on a loader thread (its images on
        // every core, `load_gltf_for`) while this one uploads the bank before
        // it, in the same order. Two loaders take every other bank: a bank of
        // one or two images leaves most cores idle while it decodes, so the
        // next one decodes beside it (TSF Town, 17 Oct 2026). Each holds at
        // most one decoded bank waiting, so memory holds four banks' images,
        // not a level's.
        const LOADERS: usize = 2;
        let jobs: Vec<_> = restores.iter().filter_map(|r| r.4.clone()).collect();
        // Where the open goes: waiting for the loader (decode-bound) or uploading (this thread).
        let (mut decode_wait, mut upload_time) = (std::time::Duration::ZERO, std::time::Duration::ZERO);
        std::thread::scope(|scope| {
            let receivers: Vec<_> = (0..LOADERS)
                .map(|k| {
                    let (send, receive) = std::sync::mpsc::sync_channel(1);
                    let mine: Vec<_> = jobs.iter().skip(k).step_by(LOADERS).cloned().collect();
                    scope.spawn(move || {
                        for (path, parts) in mine {
                            if send.send(somnium_asset::load_gltf_for(&path, Some(&parts))).is_err() {
                                break;
                            }
                        }
                    });
                    receive
                })
                .collect();
            let mut next = 0;
            for (source, entities, stamp, cached, load, parts) in restores {
                let waited = std::time::Instant::now();
                let loaded = load.as_ref().map(|_| {
                    next += 1;
                    receivers[(next - 1) % LOADERS].recv().unwrap_or_else(|_| Err("glTF loader thread stopped".into()))
                });
                decode_wait += waited.elapsed();
                let uploading = std::time::Instant::now();
                let Some((renderer, ctx)) = self.renderer.as_mut().zip(self.render_ctx.as_ref()) else {
                    continue;
                };
                let uploaded = if let Some(nodes) = cached {
                    // Uploaded earlier for other parts: give the new ones theirs.
                    if let Some(((_, missing), loaded)) = load.as_ref().zip(loaded) {
                        match loaded {
                            Ok(scene) => {
                                renderer.texture_scene_nodes(ctx, &scene, &nodes, missing);
                                if let Some(stamp) = stamp.as_ref() {
                                    self.imported_uploads.mark_textured(stamp, missing);
                                }
                            }
                            Err(error) => warn!(%error,%source,"Imported mesh textures could not be added"),
                        }
                    }
                    nodes
                } else {
                    let scene = match loaded {
                        Some(Ok(scene)) => scene,
                        Some(Err(error)) => {
                            warn!(%error,%source,"Imported mesh could not be restored");
                            continue;
                        }
                        None => continue,
                    };
                    let nodes = renderer.upload_scene_for(ctx, &scene, Some(&parts));
                    if let Some(stamp) = stamp {
                        self.imported_uploads.insert(stamp, &nodes, Some(parts));
                    }
                    nodes
                };
                for (entity, ordinal) in entities {
                    if let Some(node) = uploaded.get(ordinal as usize) {
                        let _ = self.world.insert_component(
                            entity,
                            MeshComponent {
                                vertex_offset: node.vertex_offset,
                                index_offset: node.index_offset,
                                index_count: node.index_count,
                            },
                        );
                        if let Some(material) = self.world.get_mut::<MaterialComponent>(entity) {
                            material.runtime_id = node.material_id;
                        }
                    } else {
                        warn!(%source,ordinal,"Imported mesh node no longer exists");
                    }
                }
                upload_time += uploading.elapsed();
            }
        });

        if let Some(renderer) = self.renderer.as_ref() {
            // One line per load, so a slow open says whether textures were
            // encoded (a level not warmed into the BC7 cache) or not.
            let stats = renderer.texture_upload_stats;
            info!(
                seconds = format!("{:.1}", imported_started.elapsed().as_secs_f64()),
                textures_cached = stats.cached,
                textures_encoded = stats.encoded,
                encode_seconds = format!("{:.1}", stats.encode_ms / 1000.0),
                textures_rgba8 = stats.uncompressed,
                texture_upload_seconds = format!("{:.1}", stats.upload_ms / 1000.0),
                waited_for_decode_seconds = format!("{:.1}", decode_wait.as_secs_f64()),
                upload_seconds = format!("{:.1}", upload_time.as_secs_f64()),
                key_seconds = format!("{:.1}", stats.key_ms / 1000.0),
                mesh_seconds = format!("{:.1}", stats.mesh_ms / 1000.0),
                "Imported meshes restored"
            );
        }

    }

    /// Terrain sidecars, terrain-linked water and authored materials, after a scene open.
    fn restore_terrain_gpu(&mut self, path: &str) {
        // ── terrain sidecars ────────────────────────────────────────────────
        // Heightmaps and splatmaps are megabytes of painted data and live
        // beside the scene rather than inside it. Each is named after the
        // scene, so moving a scene moves its terrain with it.
        let mut terrains: Vec<_> = self
            .world
            .entities()
            .filter_map(|entity| {
                self.world
                    .get::<TerrainComponent>(entity)
                    .copied()
                    .map(|component| (entity, component))
            })
            .collect();
        // Serialized ids name sidecars; fresh renderer ids depend on allocation
        // order. Remap both terrain entities and terrain-linked water.
        terrains.sort_by_key(|(_, component)| component.terrain_id);
        let mut terrain_ids = std::collections::HashMap::new();
        let asset_dir = self.config.content_root.join("terrain");
        for (entity, component) in terrains {
            let Some((renderer, ctx)) = self.renderer.as_mut().zip(self.render_ctx.as_ref()) else {
                break;
            };
            let runtime_id = if let Some(&id) = terrain_ids.get(&component.terrain_id) {
                id
            } else {
                let desc = somnium_renderer::terrain::TerrainDescriptor {
                    chunk_cells: component.chunk_cells,
                    grid_size: [component.grid_x, component.grid_z],
                    cell_size: component.cell_size,
                    height_scale: component.height_scale,
                    virtual_texturing: component.virtual_texturing,
                    ..Default::default()
                };
                let valid_axis = |chunks: u32| {
                    chunks > 0
                        && chunks
                            .checked_mul(desc.chunk_cells)
                            .and_then(|cells| cells.checked_add(1))
                            .is_some()
                };
                if !desc.chunk_cells.is_power_of_two()
                    || desc.chunk_cells < (1 << somnium_renderer::terrain::mesh::MAX_TERRAIN_LOD)
                    || !valid_axis(component.grid_x)
                    || !valid_axis(component.grid_z)
                    || !desc.cell_size.is_finite()
                    || desc.cell_size <= 0.0
                    || !desc.height_scale.is_finite()
                    || desc.height_scale <= 0.0
                    || desc
                        .total_vertices_x()
                        .checked_mul(desc.total_vertices_z())
                        .is_none()
                {
                    warn!(
                        terrain_id = component.terrain_id,
                        "invalid saved terrain descriptor"
                    );
                    continue;
                }
                // Prefab reconstruction also calls this method without resetting
                // the scene. Its existing terrain must retain sculpted data.
                let existed = renderer.terrain(component.terrain_id).is_some();
                let streamed = self
                    .world
                    .get::<crate::cell_streaming::TerrainStreamingComponent>(entity)
                    .map(|s| s.geometry_distance)
                    .filter(|d| *d > 0.0);
                let id = if existed {
                    component.terrain_id
                } else if let Some(distance) = streamed {
                    renderer.create_streamed_terrain_with_asset_dir(ctx, desc, &asset_dir, distance)
                } else {
                    renderer.create_terrain_with_asset_dir(ctx, desc, &asset_dir)
                };
                let sidecar = format!("{path}.terrain{}.bin", component.terrain_id);
                if (!existed || somnium_vfs::is_file(&sidecar))
                    && let Some(terrain) = renderer.terrain_mut(id)
                {
                    match terrain.load_binary(&sidecar) {
                        Ok(()) => info!(
                            "Terrain {} restored as {id} from {sidecar}",
                            component.terrain_id
                        ),
                        Err(error) => {
                            warn!(%error, "terrain sidecar failed to load; flat terrain retained")
                        }
                    }
                }
                terrain_ids.insert(component.terrain_id, id);
                id
            };
            if let Some(saved) = self.world.get_mut::<TerrainComponent>(entity) {
                saved.terrain_id = runtime_id;
                saved.virtual_texture_resident_pages = 0;
                saved.virtual_texture_pending_pages = 0;
                saved.virtual_texture_hits = 0;
                saved.virtual_texture_misses = 0;
                saved.virtual_texture_evictions = 0;
            }
        }
        for entity in self.world.entities().collect::<Vec<_>>() {
            if let Some(water) = self.world.get_mut::<WaterComponent>(entity)
                && let Some(&id) = terrain_ids.get(&water.terrain_id)
            {
                water.terrain_id = id;
            }
        }

        // ── materials ───────────────────────────────────────────────────────
        // Authored `AssetId`s resolve back to renderer pool slots by the same
        // path an ordinary edit uses, so there is one implementation of
        // "what does this material mean right now".
        self.sync_authored_material_components();
    }

    /// The state every route resets after a scene arrives.
    ///
    /// One function because "undo is cleared" and "the scene is not dirty" are
    /// facts about *having loaded*, not about which format was loaded, and
    /// three copies of them would eventually disagree.
    fn after_scene_load(&mut self, path: &str) {
        self.remember_recent_scene(std::path::Path::new(path));
        let name = std::path::Path::new(path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        if let Some(ui) = self.ui_manager.as_mut() {
            ui.set_scene_name(name);
        }
        self.selection.clear();
        self.material_sessions.clear();
        // Scene load is not undoable: the stack describes a world that no
        // longer exists. CONTROL-J states this rather than leaving entries
        // that would corrupt the new scene if replayed.
        self.undo_stack = UndoStack::new(128);
        self.scene_dirty = false;
        self.terrain_edit_active = false;
        self.terrain_stroke = None;
        self.after_selection_change();
        if let (Some(physics), Some(audio), Some(ui)) = (
            self.physics.as_mut(),
            self.audio.as_mut(),
            self.ui_manager.as_mut(),
        ) {
            let mut ctx = EngineContext::new(
                &self.time,
                &self.config,
                &mut self.world,
                physics,
                audio,
                &mut self.jobs,
                &mut self.navigation_editor,
                self.render_ctx.as_ref(),
                self.renderer.as_mut(),
                &mut self.selection.primary,
                ui,
                crate::camera_speed_from_normalized(self.camera_speed_norm),
                self.simulation_clock,
                &mut self.scripts,
            );
            self.game
                .on_scene_loaded(&mut ctx, std::path::Path::new(path));
        }
    }

    /// Show a file in the OS file browser.
    ///
    /// The fallback when no external editor is configured. It cannot open at
    /// the line — no file browser can — which is exactly why the setting
    /// exists and why the Preferences row for it says so.
    fn reveal_in_file_browser(&mut self, file: &str) {
        let path = std::path::Path::new(file);
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.config.content_root.join(path)
        };
        let target = if path.exists() {
            path
        } else {
            let Some(parent) = path.parent().map(std::path::Path::to_path_buf) else {
                return;
            };
            parent
        };
        let launched = if cfg!(target_os = "windows") {
            std::process::Command::new("explorer").arg(&target).spawn()
        } else if cfg!(target_os = "macos") {
            std::process::Command::new("open").arg(&target).spawn()
        } else {
            std::process::Command::new("xdg-open").arg(&target).spawn()
        };
        if let Err(error) = launched {
            warn!(%error, "could not reveal the file");
            if let Some(ui) = self.ui_manager.as_mut() {
                ui.push_toast("Could not reveal the file");
            }
        }
    }

    /// Resolve a settings field by name. `None` for a stale address, so a
    /// renamed setting makes a control inert rather than panicking.
    fn settings_field_id(
        &self,
        component: somnium_ecs::reflect::StableId,
        field_name: &str,
    ) -> Option<somnium_ecs::reflect::FieldId> {
        self.settings
            .registry()
            .by_stable_id(component)?
            .fields
            .iter()
            .find(|field| field.name == field_name)
            .map(|field| field.id)
    }

    /// Record a scene in the recent list, newest first, without duplicates.
    fn remember_recent_scene(&mut self, path: &std::path::Path) {
        let path = path.to_path_buf();
        self.recent_scenes.retain(|existing| existing != &path);
        self.recent_scenes.insert(0, path);
        self.recent_scenes
            .truncate(crate::settings::RECENT_SCENE_LIMIT);
        crate::settings::save_recent_scenes(&self.recent_scenes);
    }

    /// Push the resolved settings into the systems that consume them.
    ///
    /// Called after every write, so the effect of a preference is immediate
    /// rather than waiting for a restart. Snapping, the gizmo pivot and the
    /// select-only mode all read the store directly each frame; what needs
    /// pushing is the state that lives somewhere else.
    fn apply_settings(&mut self) {
        let root = std::path::PathBuf::from(&self.settings.project().content_root);
        if root != self.config.content_root {
            self.config.content_root = root;
            self.next_asset_scan = std::time::Instant::now();
            self.asset_scan_stamp = None;
        }
        if let Some(ui) = self.ui_manager.as_mut() {
            ui.set_tooltip_delay_ms(self.settings.editor().tooltip_delay_ms);
        }
    }

    /// Ground height under a world position, if any terrain is beneath it.
    ///
    /// A downward ray from well above rather than a heightfield lookup,
    /// because the terrain the editor draws is the terrain the renderer holds
    /// and its raycast is the one function that already accounts for the
    /// terrain's own model matrix.
    fn surface_height_at(&mut self, position: glam::Vec3) -> Option<f32> {
        let terrains: Vec<_> = self
            .world
            .entities()
            .filter_map(|entity| {
                let component = self.world.get::<TerrainComponent>(entity)?;
                let model = self
                    .world
                    .get::<Transform>(entity)
                    .map_or(glam::Mat4::IDENTITY, Transform::to_matrix);
                Some((component.terrain_id, model))
            })
            .collect();
        let renderer = self.renderer.as_mut()?;
        let origin = glam::Vec3::new(position.x, position.y + 10_000.0, position.z);
        let mut best: Option<f32> = None;
        for (id, model) in terrains {
            let Some(terrain) = renderer.terrain_mut(id) else {
                continue;
            };
            terrain.model = model;
            if let Some(hit) = terrain.raycast(origin, glam::Vec3::NEG_Y) {
                best = Some(best.map_or(hit.y, |current: f32| current.max(hit.y)));
            }
        }
        best
    }

    /// Every pickable entity under the cursor, nearest first.
    ///
    /// The same ray and the same AABB test the drag-and-drop probe uses, kept
    /// as one function so the piercing menu can never disagree with what a
    /// plain click would have hit.
    fn entities_under_cursor(&self) -> Vec<somnium_ecs::entity::Entity> {
        let Some((origin, direction)) = self.cursor_ray() else {
            return Vec::new();
        };
        let Some(renderer) = self.renderer.as_ref() else {
            return Vec::new();
        };
        let mut hits: Vec<_> = self
            .world
            .entities()
            .filter(|entity| {
                let flags = self
                    .world
                    .get::<EditorFlags>(*entity)
                    .copied()
                    .unwrap_or_default();
                !flags.locked && !flags.hidden
            })
            .filter_map(|entity| {
                entity_ray_hit_distance(&self.world, renderer, entity, origin, direction)
                    .map(|distance| (distance, entity))
            })
            .collect();
        hits.sort_by(|a, b| a.0.total_cmp(&b.0));
        hits.into_iter().map(|(_, entity)| entity).collect()
    }

    /// The centre and radius the camera should frame: the selection when
    /// there is one, and nothing otherwise.
    fn focus_target(&self) -> Option<(glam::Vec3, f32)> {
        let points: Vec<glam::Vec3> = self
            .selection
            .as_slice()
            .iter()
            .flat_map(|entity| designer::designer_focus_points(&self.world, *entity))
            .collect();
        let first = points.first().copied()?;
        let mut min = first;
        let mut max = first;
        for point in &points {
            min = min.min(*point);
            max = max.max(*point);
        }
        Some(((min + max) * 0.5, ((max - min).length() * 0.5).max(2.0)))
    }

    /// Frame the selection with the editor camera.
    ///
    /// The pivot is the centroid of the selected transforms, and the distance
    /// comes from how far apart they are, so `F` on one object and `F` on
    /// twelve both end up looking at the thing the user meant.
    fn focus_camera_on_selection(&mut self) {
        // The minimum radius inside `focus_target` keeps a single point from
        // putting the camera inside the object it was asked to look at.
        let Some((centre, radius)) = self.focus_target() else {
            return;
        };
        // The editor camera belongs to the game layer, so this is a request
        // rather than a write — the same shape `camera_speed_request` already
        // uses. CONTROL-G builds bookmarks, orbit and view presets on this
        // channel rather than opening a second one.
        self.camera_focus_request = Some((centre, radius));
    }

    /// Everything that must follow a selection change, whatever caused it.
    ///
    /// Extracted in CONTROL-F because there are now four callers — plain
    /// click, modifier click, marquee/paste and the legacy single-selection
    /// event — and a gizmo left on a deselected entity is exactly the class of
    /// bug that only shows up on the fourth one.
    fn after_selection_change(&mut self) {
        self.material_asset_target = None;
        // A new selection means the old baselines describe values that are no
        // longer on screen.
        if let Some(ui) = &mut self.ui_manager {
            ui.reset_inspector_baseline();
        }
        // Leaving the terrain entity exits terrain edit mode.
        if self.terrain_edit_active && self.selected_terrain().is_none() {
            self.terrain_edit_active = false;
            self.terrain_stroke = None;
        }
        self.refresh_gizmo_anchor();
        self.touch_selection();
    }

    /// Put the transform gizmo where the primary selection actually is.
    ///
    /// Called once per frame as well as on selection change, and that is the
    /// point. The anchor used to be pushed to the renderer only when the
    /// selection changed, which quietly meant the gizmo tracked *selection
    /// events* rather than the selected entity:
    ///
    /// * `Create` sets `selection.primary` through the undo stack without
    ///   raising a selection event, so a newly created Audio Emitter — or
    ///   light, or particle emitter — arrived with the gizmo still parked on
    ///   whatever was selected before it, or with no gizmo at all. The
    ///   Details panel edited it perfectly; the viewport had no handle on it.
    ///   That is the bug this function exists for.
    /// * Undo, Redo and a typed Details translation all move an entity
    ///   without changing the selection, and all left the gizmo behind.
    ///
    /// A value recomputed from the world every frame cannot drift out of
    /// step with it, which is why this replaced the push rather than gaining
    /// another caller.
    fn refresh_gizmo_anchor(&mut self) {
        // Terrain sculpting, foliage painting and Play each own the viewport
        // and have already cleared the gizmo; re-placing it here would undo
        // that every frame.
        if self.play_session_active
            || self.terrain_edit_active
            || self.foliage_paint_active
            || self.vertex_paint_active
        {
            return;
        }
        let anchor = gizmo_anchor(&self.world, self.selection.primary);
        if let Some(renderer) = self.renderer.as_mut() {
            match anchor {
                Some(pos) => {
                    let rotation = if self.settings.editor().gizmo_local_space {
                        self.selection
                            .primary
                            .and_then(|entity| self.world.get::<WorldTransform>(entity))
                            .map_or(glam::Quat::IDENTITY, |world| {
                                world.0.to_scale_rotation_translation().1
                            })
                    } else {
                        glam::Quat::IDENTITY
                    };
                    renderer.set_gizmo_world_transform(pos, rotation);
                }
                None => renderer.clear_gizmo(),
            }
        }
    }

    /// How many attachments the selection carries, if it carries a
    /// `ScriptSet` at all.
    fn selected_script_count(&self) -> Option<usize> {
        let entity = self.selection.primary?;
        self.world
            .get::<somnium_script::attachment::ScriptSet>(entity)
            .map(somnium_script::attachment::ScriptSet::len)
    }

    /// Run one script `EditorCommand` against the selection.
    ///
    /// Every scripting edit goes through the undo stack, so Ctrl+Z covers
    /// attaching a behaviour the same way it covers moving an object.
    fn push_script_command(
        &mut self,
        build: impl FnOnce(u32) -> Box<dyn crate::editor_commands::EditorCommand>,
    ) {
        let Some(entity) = self.selection.primary else {
            return;
        };
        let command = build(entity.index());
        self.undo_stack
            .push(command, &mut self.world, &mut self.selection.primary);
        self.scene_dirty = true;
    }

    /// Import a `.luau` file and attach it to the selection.
    fn attach_script(&mut self, path: &std::path::Path) {
        match self.scripts.import_script_file(path) {
            Ok(asset) => {
                if self.selection.primary.is_none() {
                    if let Some(ui) = &mut self.ui_manager {
                        ui.push_toast("Select an entity first, then click the script");
                    }
                    return;
                }
                self.push_script_command(|entity| {
                    Box::new(crate::editor_commands::AttachScriptCmd::new(entity, asset))
                });
                if let Some(ui) = &mut self.ui_manager {
                    ui.push_toast(&format!(
                        "Attached {}",
                        path.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    ));
                }
            }
            Err(diagnostics) => {
                let errors = diagnostics.messages.len();
                if let Some(ui) = &mut self.ui_manager {
                    for message in &diagnostics.messages {
                        ui.append_log(&format!("[script] {message}"));
                    }
                    ui.set_script_error_count(errors);
                    ui.push_toast("Script failed to compile — see the Output Log");
                }
            }
        }
        self.drain_script_output();
    }

    // ── Content Drawer authoring ─────────────────────────────────────────

    /// Resolve a name typed in the drawer to a path that is safe to write.
    ///
    /// Returns `None` — having already told the author why — when the name
    /// would escape the content root, is empty, or names something that
    /// already exists. **Nothing here overwrites.** Losing someone's file
    /// to a mistyped name in a modal is not a recoverable mistake, and the
    /// drawer has no undo.
    fn content_target(
        &mut self,
        parent: &str,
        name: &str,
        force_extension: Option<&str>,
    ) -> Option<std::path::PathBuf> {
        let root = self.config.content_root.clone();
        match resolve_content_target(&root, parent, name, force_extension) {
            Ok(path) if path.exists() => {
                self.report_content_error(&path, "something with that name is already here");
                None
            }
            Ok(path) => Some(path),
            Err(reason) => {
                self.report_content_error(std::path::Path::new(name), reason);
                None
            }
        }
    }

    /// Refresh the drawer and say what happened.
    fn after_content_change(&mut self, message: &str) {
        if let Some(ui) = self.ui_manager.as_mut() {
            ui.refresh_content();
            ui.push_toast(message);
        }
    }

    /// Report a content operation that could not be done.
    fn report_content_error(&mut self, path: &std::path::Path, reason: &str) {
        let text = format!("{}: {reason}", path.display());
        error!("{text}");
        if let Some(ui) = self.ui_manager.as_mut() {
            ui.append_log(&format!("[content] {text}"));
            ui.push_toast(reason);
        }
    }

    /// Where the project keeps its string tables.
    ///
    /// A directory rather than a file, one table per locale, because that is
    /// what a translator is handed and what a git diff is readable in.
    fn locale_dir(&self) -> std::path::PathBuf {
        self.config.content_root.join("locale")
    }

    /// Load the project's catalogue and hand the editor the table for it.
    ///
    /// MORROWIND-M item 2. The projection happens here, in the one crate that
    /// knows both `somnium_i18n` and `somnium_ui` — the editor is given a
    /// `DataTable` and never learns what a catalogue is.
    fn load_localisation(&mut self) {
        let dir = self.locale_dir();
        if !somnium_vfs::is_dir(&dir) {
            // A project with no translations is the ordinary case, not an
            // error. The panel opens empty and says nothing alarming.
            return;
        }
        match crate::i18n::load_catalog(&dir, "en") {
            Ok(catalog) => {
                let table = crate::i18n::catalog_to_table(&catalog);
                if let Some(ui) = self.ui_manager.as_mut() {
                    ui.set_localisation_table(table);
                }
                self.locale_catalog = Some(catalog);
            }
            Err(error) => {
                error!("{error}");
                if let Some(ui) = self.ui_manager.as_mut() {
                    ui.append_log(&format!("[locale] {error}"));
                }
            }
        }
    }

    /// Write the edited table back, one file per locale.
    fn save_localisation(&mut self) {
        let result = self.save_localisation_result();
        if let Some(ui) = self.ui_manager.as_mut() {
            ui.push_toast(
                &result
                    .map(|_| "Localisation saved".to_owned())
                    .unwrap_or_else(|e| e),
            );
        }
    }

    /// Hand the table to a translator as one CSV.
    fn export_localisation_csv(&mut self) {
        let result = self.export_localisation_result();
        if let Some(ui) = self.ui_manager.as_mut() {
            ui.push_toast(
                &result
                    .map(|_| "Exported localisation.csv".to_owned())
                    .unwrap_or_else(|e| e),
            );
        }
    }

    /// Write a new `.luau` file from the template and attach it.
    ///
    /// Never overwrites: a name that exists gets a numeric suffix. Losing
    /// someone's script to a menu click is not a recoverable mistake.
    fn create_script(&mut self) {
        let folder = self.config.content_root.join("scripts");
        if let Err(error) = std::fs::create_dir_all(&folder) {
            error!("cannot create {}: {error}", folder.display());
            return;
        }
        let mut path = folder.join("NewScript.luau");
        let mut suffix = 1;
        while path.exists() {
            path = folder.join(format!("NewScript{suffix}.luau"));
            suffix += 1;
        }
        if let Err(error) = std::fs::write(&path, crate::script_host::NEW_SCRIPT_TEMPLATE) {
            error!("cannot write {}: {error}", path.display());
            return;
        }
        info!("Created {}", path.display());
        self.attach_script(&path);
        if let Some(ui) = &mut self.ui_manager {
            ui.refresh_content();
        }
    }

    /// Apply one property edit, recording it only when the gesture ends.
    fn set_script_property(
        &mut self,
        index: usize,
        field: String,
        value: somnium_script::value::ScriptValue,
        live: bool,
    ) {
        let Some(entity) = self.selection.primary else {
            return;
        };
        if live {
            // Mid-drag: apply it, do not record it. The gesture's final
            // value arrives once with `live == false` and becomes the one
            // undo step — the same convention property scrubs use.
            if let Some(set) = self
                .world
                .get_mut::<somnium_script::attachment::ScriptSet>(entity)
            {
                if let Some(attachment) = set.attachments.get_mut(index) {
                    attachment.properties.insert(field, value);
                }
            }
            self.scene_dirty = true;
            return;
        }
        self.push_script_command(|entity_index| {
            Box::new(crate::editor_commands::SetScriptPropertyCmd::new(
                entity_index,
                index,
                field,
                value,
            ))
        });
    }

    /// Describe the selection's attachments for the Details panel.
    ///
    /// Every row here comes from the script's own declaration. Nothing in
    /// this function names a property, and adding one to a `.luau` file
    /// changes nothing in Rust.
    fn script_inspector_state(&self) -> Option<somnium_ui::ScriptInspectorState> {
        let entity = self.selection.primary?;
        let set = self
            .world
            .get::<somnium_script::attachment::ScriptSet>(entity)?;

        let mut attachments = Vec::with_capacity(set.attachments.len());
        for attachment in &set.attachments {
            let schema = self.scripts.runtime().asset_schema(attachment.asset);
            let asset_name = self
                .scripts
                .script_path(attachment.asset)
                .and_then(|path| path.file_name())
                .map_or_else(
                    || attachment.asset.to_string(),
                    |name| name.to_string_lossy().into_owned(),
                );

            let quarantined = self.scripts.runtime().is_quarantined(attachment.instance);
            let status = match self.scripts.state_of(attachment.instance) {
                Some(state) if quarantined => {
                    format!("{} — quarantined after repeated errors", state.name())
                }
                Some(state) => state.name().to_string(),
                None if schema.is_none() => "asset not imported".to_string(),
                None => "not running (press Play)".to_string(),
            };

            let fields = schema.map_or_else(Vec::new, |schema| {
                schema
                    .fields
                    .iter()
                    .map(|field| {
                        let authored = attachment.properties.get(&field.name);
                        let value = authored.unwrap_or(&field.default);
                        somnium_ui::ScriptFieldRow {
                            name: field.name.clone(),
                            kind: script_field_kind(value, field),
                            description: field.description.clone(),
                        }
                    })
                    .collect()
            });

            attachments.push(somnium_ui::ScriptAttachmentRow {
                asset_name,
                status,
                enabled: attachment.enabled,
                quarantined,
                fields,
            });
        }
        Some(somnium_ui::ScriptInspectorState { attachments })
    }

    /// Capture the authored world so Stop can put it back, and start the
    /// script clock from zero.
    fn begin_play_session(&mut self) {
        // A snapshot before the risky operation. `WorldCheckpoint` restores
        // the ECS but explicitly not the renderer's terrain and map state, so
        // a file on disk is the only thing that survives a play session that
        // ends badly enough to need it.
        self.write_autosave(crate::autosave::AutosaveReason::BeforePlay);
        self.audio_scene.stop_all();
        self.play_checkpoint = Some(crate::script_input::WorldCheckpoint::capture(
            &mut self.world,
            &self.type_registry,
        ));
        self.designer_saves
            .begin(&mut self.world, &self.type_registry);
        self.script_step = 0;
        self.scripts.runtime_mut().set_world_seed(SCRIPT_WORLD_SEED);
    }

    /// Tear every script down and restore the world exactly as it was.
    fn end_play_session(&mut self) {
        self.animation_authoring
            .clear(&mut self.world, self.physics.as_mut());
        crate::ai::reset_editor_runtime(&mut self.world);
        self.audio_scene.stop_all();
        let mut services = crate::script_host::HostServices {
            physics: self.physics.as_mut(),
            audio: self.audio.as_mut(),
            ui: self.game.ui_documents(),
        };
        self.scripts.shutdown(&mut self.world, &mut services);
        if let Some(checkpoint) = self.play_checkpoint.take() {
            checkpoint.restore(&mut self.world, &self.type_registry);
        }
        self.designer_saves.end();
        self.script_step = 0;
        self.drain_script_output();
    }
}

/// How one declared property is drawn.
///
/// Numbers and booleans are editable; everything else is shown read-only
/// rather than hidden, because an absent row looks like the script forgot
/// to declare the property and a visible one says "not authorable yet".
fn script_field_kind(
    value: &somnium_script::value::ScriptValue,
    field: &somnium_script::backend::ScriptFieldSchema,
) -> somnium_ui::ScriptFieldKind {
    use somnium_script::value::ScriptValue as V;
    match value {
        #[allow(clippy::cast_possible_truncation)]
        V::F64(v) => somnium_ui::ScriptFieldKind::Number {
            value: *v as f32,
            min: field.min.map(|m| m as f32),
            max: field.max.map(|m| m as f32),
        },
        #[allow(clippy::cast_precision_loss)]
        V::I64(v) => somnium_ui::ScriptFieldKind::Number {
            value: *v as f32,
            min: field.min.map(|m| m as f32),
            max: field.max.map(|m| m as f32),
        },
        V::Bool(v) => somnium_ui::ScriptFieldKind::Bool(*v),
        V::Str(v) => somnium_ui::ScriptFieldKind::Text(v.clone()),
        V::Nil => somnium_ui::ScriptFieldKind::Text("unset".into()),
        other => somnium_ui::ScriptFieldKind::Text(other.kind().to_string()),
    }
}

/// Turn a name typed in the Content Drawer into a path inside the content
/// root, or say why it cannot be one.
///
/// Separated from the engine so the rules are testable without a window.
/// They are worth testing: this is the only place in the editor where a
/// string an author typed becomes a filesystem path, and the drawer has
/// no undo.
///
/// # Errors
///
/// A message fit to show in a toast.
fn resolve_content_target(
    root: &std::path::Path,
    parent: &str,
    name: &str,
    force_extension: Option<&str>,
) -> Result<std::path::PathBuf, &'static str> {
    let leaf = name.trim();
    if leaf.is_empty() {
        return Err("a name cannot be empty");
    }
    // A separator would let `../..` walk out of the content root, and
    // creating into a nested folder is not what the menu offers anyway.
    if leaf.contains(['/', '\\']) || leaf == "." || leaf == ".." {
        return Err("a name cannot contain a path separator");
    }
    // Windows reserves these whatever the extension, and a file named
    // after one is created and then unopenable.
    const RESERVED: &[&str] = &[
        "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "lpt1", "lpt2", "lpt3",
    ];
    let stem = leaf.split('.').next().unwrap_or(leaf).to_ascii_lowercase();
    if RESERVED.contains(&stem.as_str()) {
        return Err("that name is reserved by the operating system");
    }

    let mut path = if parent.is_empty() {
        root.to_path_buf()
    } else {
        root.join(parent)
    }
    .join(leaf);

    if let Some(extension) = force_extension {
        if path
            .extension()
            .is_none_or(|e| !e.eq_ignore_ascii_case(extension))
        {
            // `set_extension` replaces rather than appends, which is what
            // turns `Player.controller` into `Player.luau` rather than
            // `Player.controller.luau`.
            path.set_extension(extension);
        }
    }

    // Belt and braces on the separator check: whatever the name was, the
    // result has to still be under the content root.
    if !path.starts_with(root) {
        return Err("that would land outside the content folder");
    }
    Ok(path)
}

/// Open the OS file browser at `path`, selecting it where the platform
/// supports that.
///
/// Deliberately *reveal*, not *open*. Opening a `.luau` means launching
/// whatever the OS has associated with the extension, which on a fresh
/// machine is nothing, and on a developer's machine is a coin toss.
/// Choosing an editor is its own sub-phase; showing someone where the
/// file is costs nothing and is never wrong.
///
/// # Errors
///
/// A message naming what the platform said.
/// "Rock.sommat" becomes "Rock copy.sommat", then "Rock copy 2.sommat" and on, whichever is free first.
fn duplicate_name(from: &std::path::Path) -> std::path::PathBuf {
    let stem = from.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let ext = from
        .extension()
        .filter(|_| from.is_file())
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    (1..)
        .map(|n| match n {
            1 => from.with_file_name(format!("{stem} copy{ext}")),
            n => from.with_file_name(format!("{stem} copy {n}{ext}")),
        })
        .find(|candidate| !candidate.exists())
        .expect("an unbounded range always finds a free name")
}

/// A file, or a folder and everything in it.
fn copy_content(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    if from.is_dir() {
        std::fs::create_dir(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_content(&entry.path(), &to.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        std::fs::copy(from, to).map(|_| ())
    }
}

/// Send a file or folder to the Recycle Bin through the shell, so it can be restored. The bin refuses what is
/// larger than its share of the drive, and the shell then erases it for good: with FOF_NOCONFIRMATION alone it
/// did so without a word (a 56 GB tree was lost that way on this machine). FOF_WANTNUKEWARNING makes the shell
/// ask first; No keeps the file, and this reports that the bin did not take it.
#[cfg(target_os = "windows")]
fn move_to_recycle_bin(path: &std::path::Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    // SHFILEOPSTRUCTW, natural alignment on 64-bit Windows.
    #[repr(C)]
    struct FileOp {
        hwnd: *mut std::ffi::c_void,
        func: u32,
        from: *const u16,
        to: *const u16,
        flags: u16,
        aborted: i32,
        mappings: *mut std::ffi::c_void,
        title: *const u16,
    }
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHFileOperationW(op: *mut FileOp) -> i32;
    }
    const FO_DELETE: u32 = 3;
    const FOF_SILENT: u16 = 0x0004;
    const FOF_NOCONFIRMATION: u16 = 0x0010;
    const FOF_ALLOWUNDO: u16 = 0x0040;
    const FOF_NOERRORUI: u16 = 0x0400;
    const FOF_WANTNUKEWARNING: u16 = 0x4000;
    if !path.exists() {
        return Err("that file is no longer there".to_string());
    }
    // A list of paths, each NUL-ended, the list ended by a second NUL.
    let mut from: Vec<u16> = path.as_os_str().encode_wide().collect();
    from.extend([0, 0]);
    let mut op = FileOp {
        hwnd: std::ptr::null_mut(),
        func: FO_DELETE,
        from: from.as_ptr(),
        to: std::ptr::null(),
        flags: FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING | FOF_SILENT | FOF_NOERRORUI,
        aborted: 0,
        mappings: std::ptr::null_mut(),
        title: std::ptr::null(),
    };
    // SAFETY: `op` is a SHFILEOPSTRUCTW with a double-NUL-terminated `from` that outlives the call.
    let code = unsafe { SHFileOperationW(&mut op) };
    if code != 0 || op.aborted != 0 || path.exists() {
        return Err(format!("the Recycle Bin did not take it (shell error {code:#x})"));
    }
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn move_to_recycle_bin(_path: &std::path::Path) -> Result<(), String> {
    Err("there is no Recycle Bin here; delete it from the file browser".to_string())
}

fn reveal_in_file_browser(path: &std::path::Path) -> Result<(), String> {
    if !path.exists() {
        return Err("that file is no longer there".to_string());
    }
    #[cfg(target_os = "windows")]
    let result = std::process::Command::new("explorer")
        .arg("/select,")
        .arg(path)
        .spawn();
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open")
        .arg("-R")
        .arg(path)
        .spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let result = std::process::Command::new("xdg-open")
        // No "select the file" on the freedesktop side, so open the
        // folder it is in rather than the file itself — which would hand
        // it to whatever `.luau` is associated with, if anything.
        .arg(path.parent().unwrap_or(path))
        .spawn();

    // `explorer` returns a non-zero exit code even when it succeeds, so
    // the spawn is what is checked and the status deliberately is not.
    result.map(|_| ()).map_err(|error| error.to_string())
}

fn edit_content_asset(path: &std::path::Path) -> Result<(), String> {
    if !path.is_file() {
        return Err("that asset is no longer there".to_string());
    }
    #[cfg(target_os = "windows")]
    let result = std::process::Command::new("cmd")
        .args(["/C", "start", ""])
        .arg(path)
        .spawn();
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(path).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let result = std::process::Command::new("xdg-open").arg(path).spawn();
    result.map(|_| ()).map_err(|error| error.to_string())
}

/// The seed every play session's script random streams derive from.
///
/// Fixed rather than clock-derived: Phase 16 promises that the same build
/// on the same platform replays identically, and a wall-clock seed would
/// break that on the first frame.
const SCRIPT_WORLD_SEED: u64 = 0x536F_6D6E_6975_6D01;

impl<G: GameApp> ApplicationHandler for Engine<G> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        // Phase 16-F: keep the generated `.d.luau` current.
        //
        // Rewritten only when it differs from what is on disk, so an
        // ordinary run does not dirty the working tree — and so a
        // component added to the registry updates it without anyone
        // having to remember to regenerate.
        if !self.config.player_mode {
            // A separately opened project must never overwrite the launcher's
            // declarations. Shipped players do not generate authoring files.
            let path = self.config.content_root.join("scripts/somnium.d.luau");
            let generated = crate::script_decls::generate_declarations(&self.type_registry);
            let current = std::fs::read_to_string(&path).is_ok_and(|on_disk| on_disk == generated);
            if !current {
                match std::fs::create_dir_all(path.parent().unwrap_or(&path))
                    .and_then(|()| std::fs::write(&path, &generated))
                {
                    Ok(()) => info!("Wrote script declarations to {}", path.display()),
                    Err(error) => warn!("could not write {}: {error}", path.display()),
                }
            }
        }

        if self.physics.is_none() {
            self.physics = Some(PhysicsWorld::new(PhysicsConfig::default()));
        }

        // SOMNIUM_NO_AUDIO=1 runs silent on purpose: capture runs, and the proof that a machine with no sound device
        // still runs.
        let no_audio = std::env::var("SOMNIUM_NO_AUDIO").is_ok_and(|v| !matches!(v.trim(), "" | "0" | "false" | "off"));
        if self.audio.is_none() && no_audio {
            info!("SOMNIUM_NO_AUDIO: running without sound");
            self.audio = Some(AudioEngine::silent());
        }
        if self.audio.is_none() {
            match AudioEngine::new() {
                Ok(engine) => self.audio = Some(engine),
                Err(e) => {
                    // No device (off, missing, or held by another program): run silent rather than
                    // panic at the first frame, which unwraps the engine in a dozen places.
                    tracing::error!("Failed to initialize audio: {e}; running without sound");
                    self.audio = Some(AudioEngine::silent());
                }
            }
        }

        if self.state == LifecycleState::Running {
            debug!("Engine resumed from suspend");
            let mut ctx = EngineContext::new(
                &self.time,
                &self.config,
                &mut self.world,
                self.physics.as_mut().unwrap(),
                self.audio.as_mut().unwrap(),
                &mut self.jobs,
                &mut self.navigation_editor,
                self.render_ctx.as_ref(),
                self.renderer.as_mut(),
                &mut self.selection.primary,
                self.ui_manager.as_mut().unwrap(),
                crate::camera_speed_from_normalized(self.camera_speed_norm),
                self.simulation_clock,
                &mut self.scripts,
            );
            self.game.on_event(&mut ctx, &EngineEvent::Resumed);
            return;
        }

        info!("Creating window");

        let size = LogicalSize::new(self.config.window_size.0, self.config.window_size.1);
        let mut attrs = WindowAttributes::default()
            // A player's build is the game: its own name from the first frame (release audit X1, 11 Dec 2026).
            .with_title(if self.config.player_mode { self.config.window_title.as_str() } else { "Somnium Engine" })
            .with_inner_size(size)
            .with_resizable(self.config.resizable)
            // MORROWIND-I. Created invisible and shown at the end of this
            // block. `accesskit_winit` *panics* if its adapter is attached to a
            // window that has already been shown, so the accessibility adapter
            // has to be built in the gap. It is a better startup regardless:
            // the window appears painted rather than appearing and then
            // painting.
            .with_visible(false)
            .with_decorations(false);
        attrs = match &self.config.window_icon {
            Some((small, large)) => apply_game_icon(attrs, small, large),
            None => apply_brand_icon(attrs),
        };
        #[cfg(target_os = "windows")]
        {
            attrs = attrs.with_undecorated_shadow(true);
        }
        // A background window (`somnium_ui::background_window`): off every screen, shown without being activated,
        // off the taskbar, at the size asked for. Nothing on the desktop changes and the pointer stays where it is.
        if let Some([w, h]) = somnium_ui::background_window() {
            attrs = attrs
                .with_inner_size(winit::dpi::PhysicalSize::new(w, h))
                .with_position(winit::dpi::PhysicalPosition::new(-30000, -30000))
                .with_resizable(false)
                .with_active(false);
            #[cfg(target_os = "windows")]
            {
                use winit::platform::windows::WindowAttributesExtWindows;
                attrs = attrs.with_skip_taskbar(true);
            }
            info!(width = w, height = h, "background window (SOMNIUM_BACKGROUND_WINDOW): off screen, never focused");
        }

        match event_loop.create_window(attrs) {
            Ok(window) => {
                // MORROWIND-I, in the gap before the window is shown.
                self.a11y = Some(crate::a11y_bridge::A11yBridge::new(event_loop, &window));

                let window = Arc::new(window);
                if std::env::var("SOMNIUM_MAXIMIZE").as_deref() == Ok("1") && somnium_ui::background_window().is_none() {
                    window.set_maximized(true);
                    info!("Window maximized (SOMNIUM_MAXIMIZE=1)");
                }
                self.window = Some(Arc::clone(&window));

                info!("Initializing rendering subsystems...");
                // A GPU error stops the game, with the GPU named for its crash report; the editor logs it and stays
                // up, so a bad shader edit can be saved around and fixed.
                somnium_renderer::context::set_gpu_errors_fatal(self.config.player_mode);
                let render_ctx = pollster::block_on(RenderContext::new(Arc::clone(&window)));
                let started = std::time::Instant::now();
                let renderer = SomniumRenderer::new(&render_ctx);
                info!(ms = started.elapsed().as_millis() as u64, "renderer built (every startup pipeline)");

                // Phase ALYX-D: the Theme and Density preferences, chosen before any widget takes its colours.
                // `SOMNIUM_UI_THEME` / `SOMNIUM_UI_DENSITY` win (UiManager::new reads them next).
                if std::env::var_os("SOMNIUM_UI_THEME").is_none() {
                    somnium_ui::theme::set_active(if self.settings.editor().ui_theme == 1 {
                        somnium_ui::theme::ThemeId::Dawn
                    } else {
                        somnium_ui::theme::ThemeId::Nocturne
                    });
                }
                if std::env::var_os("SOMNIUM_UI_DENSITY").is_none() {
                    somnium_ui::theme::set_density(if self.settings.editor().ui_density == 1 {
                        somnium_ui::theme::DensityId::Comfortable
                    } else {
                        somnium_ui::theme::DensityId::Compact
                    });
                }

                let mut ui_manager = UiManager::new(
                    &render_ctx.device,
                    render_ctx.config.format,
                    1,
                    &render_ctx.queue,
                    Arc::clone(&window),
                );
                ui_manager.set_render_toggles(renderer.debug_toggles.clone());
                ui_manager.set_component_catalogue(self.addable_components());
                ui_manager.set_foliage_palette(&self.foliage_palette_labels());
                self.render_ctx = Some(render_ctx);
                self.imported_uploads.clear();
                self.project_foliage_sources.clear();
                self.foliage_meshes = std::array::from_fn(|_| None);
                self.foliage_lod_meshes = std::array::from_fn(|_| None);
                self.foliage_failed = [false; 256];
                self.renderer = Some(renderer);
                self.ui_manager = Some(ui_manager);
                if self.config.player_mode {
                    if let Some(ui) = &mut self.ui_manager {
                        ui.set_game_title(&self.config.window_title);
                    }
                }

                // MORROWIND-M item 2. Read once at startup rather than on the
                // asset inventory's job: a catalogue is a handful of files, and
                // rebuilding the table under a translator every time anything
                // in the project changed would throw away their scroll
                // position and their in-flight edit.
                self.load_localisation();

                // MORROWIND-J step 2, opened from the environment so a
                // headless run can exercise the second surface.
                for kind in somnium_ui::floating::FloatingKind::from_env() {
                    self.pending_float.push((kind, None));
                    if let Some(ui) = self.ui_manager.as_mut() {
                        ui.set_panel_floating(kind, true);
                    }
                }

                // MORROWIND-I. Everything is initialised; show the window.
                window.set_visible(true);
                if somnium_ui::background_window().is_some() {
                    keep_off_the_desktop(&window);
                }

                self.state = LifecycleState::Running;
                // Craft defect C11's other half: work that survived a crash is
                // offered on the next launch, once, rather than sitting in a
                // folder nobody looks in.
                self.check_crash_recovery();

                // Phase ALYX-J: the editor's splash goes up before the game's content loads, which blocks, so the
                // window shows the mark and what is happening rather than nothing.
                if !self.config.player_mode
                    && let (Some(ui), Some(renderer), Some(render_ctx)) =
                        (self.ui_manager.as_mut(), self.renderer.as_mut(), self.render_ctx.as_ref())
                {
                    ui.begin_splash(&format!("Opening {}", self.config.window_title));
                    renderer.render(render_ctx, ui, &window);
                }

                let mut ctx = EngineContext::new(
                    &self.time,
                    &self.config,
                    &mut self.world,
                    self.physics.as_mut().unwrap(),
                    self.audio.as_mut().unwrap(),
                    &mut self.jobs,
                    &mut self.navigation_editor,
                    self.render_ctx.as_ref(),
                    self.renderer.as_mut(),
                    &mut self.selection.primary,
                    self.ui_manager.as_mut().unwrap(),
                    crate::camera_speed_from_normalized(self.camera_speed_norm),
                    self.simulation_clock,
                    &mut self.scripts,
                );
                self.game.on_init(&mut ctx);

                if ctx.should_exit {
                    self.initiate_shutdown(event_loop);
                    return;
                }
                if let Some(path) = self.config.startup_scene.clone() {
                    self.load_scene_file(&path.to_string_lossy());
                }
                if self.config.player_mode {
                    if let Some(ui) = &mut self.ui_manager {
                        ui.set_immersive(true);
                    }
                    self.handle_editor_event(EditorEvent::PlaySimulation);
                } else {
                    // Recent Projects gains this project, or, with none open, the welcome screen shows.
                    self.welcome_at_startup();
                }
                if let Some(ui) = self.ui_manager.as_mut() {
                    ui.finish_splash();
                }
            }
            Err(err) => {
                error!(%err, "Failed to create window");
                event_loop.exit();
            }
        }
    }

    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        if self.state == LifecycleState::Running {
            debug!("Engine suspended");
            self.state = LifecycleState::Suspended;
            let mut ctx = EngineContext::new(
                &self.time,
                &self.config,
                &mut self.world,
                self.physics.as_mut().unwrap(),
                self.audio.as_mut().unwrap(),
                &mut self.jobs,
                &mut self.navigation_editor,
                self.render_ctx.as_ref(),
                self.renderer.as_mut(),
                &mut self.selection.primary,
                self.ui_manager.as_mut().unwrap(),
                crate::camera_speed_from_normalized(self.camera_speed_norm),
                self.simulation_clock,
                &mut self.scripts,
            );
            self.game.on_event(&mut ctx, &EngineEvent::Suspended);
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self.state != LifecycleState::Running {
            return;
        }

        if self.route_play_input(event_loop, window_id, &event) {
            return;
        }

        // MORROWIND-J step 2. The id was ignored while there was one window,
        // and that is precisely the assumption a second window breaks. Without
        // this line the floating log's `Resized` reaches the main render
        // context, which then scissors the editor's 1920x1032 frame against a
        // 900x420 target — a validation error rather than a wrong picture, and
        // the first thing that happened when this was tried.
        let route = self.floating_window_event(window_id, &event);
        if route == FloatingRoute::Handled {
            return;
        }
        // The floating viewport's widgets have already declined this event, so
        // feeding it to the main window's tree as well would hover and click
        // whatever the editor happens to have at the same coordinates.
        let from_viewport_window = route == FloatingRoute::Viewport;

        // Always track cursor position (needed for gizmo picking every frame).
        if let WindowEvent::CursorMoved { position, .. } = &event {
            self.cursor_pos = (position.x as f32, position.y as f32);
            self.hover_pick_due = true;
            if let Some(band) = self.marquee.as_mut() {
                band.current = self.cursor_pos;
            }
        }

        // Track the exact modifier state for registry-backed shortcuts.  Extra
        // modifiers must not accidentally match a destructive command.
        if let WindowEvent::ModifiersChanged(m) = &event {
            let state = m.state();
            self.shortcut_modifiers = somnium_ui::message::Modifiers {
                ctrl: state.control_key(),
                shift: state.shift_key(),
                alt: state.alt_key(),
                logo: state.super_key(),
            };
        }

        // Moved to a display with a different DPI.
        //
        // Windows follows this with a `Resized` carrying the new physical size,
        // and the shell lays out in physical pixels, so the layout does follow
        // the window across monitors. What it does *not* do is change apparent
        // size: 13 px of text is 13 device pixels on both displays, so the
        // editor reads smaller on the denser one. Fixing that means moving
        // layout to logical units, which `FontAtlas::render_scale` names as its
        // own piece of work rather than a constant to flip here.
        if let WindowEvent::ScaleFactorChanged { scale_factor, .. } = &event {
            info!(scale_factor, "display scale changed");
            if let (Some(ui), Some(window)) = (&mut self.ui_manager, &self.window) {
                ui.reposition_panels(window);
            }
        }

        // Handle Resizing
        if let WindowEvent::Resized(size) = &event {
            self.viewport_size_hint = (size.width as f32, size.height as f32);
            if let Some(r_ctx) = &mut self.render_ctx {
                r_ctx.resize(size.width, size.height);
            }
            self.resize_scene_targets();
            if let (Some(ui), Some(window)) = (&mut self.ui_manager, &self.window) {
                ui.reposition_panels(window);
            }
        }

        // ── 1. Registered editor shortcuts FIRST (never array-position dispatch) ──
        //
        // **This dispatcher runs before the UI is consulted**, and every arm
        // below `return`s — so a key it claims never reaches the game at all.
        // That is what made bare `S` unusable for viewport flight: `S` is bound
        // to the Scale tool, `SetGizmoMode` returned, and `move_backward` never
        // latched. It appeared to work a couple of seconds later only because
        // the `!key_ev.repeat` guard lets OS auto-repeat through, so the camera
        // started moving exactly when the keyboard began repeating.
        //
        // While the fly-cam is driving, an *unmodified* shortcut stands down
        // and the key falls through. Modified chords are unaffected: `Ctrl+S`
        // is unambiguous and should still save mid-flight, which is also why
        // `shortcut_preserves_game_key` continues to forward its key
        // transition.
        // Two ways the game owns the keyboard: the fly-cam is driving, or a
        // play session is running. Both were reported as the same symptom —
        // `S` moving backward only after two or three seconds — because both
        // end at the same place: this dispatcher claims the key and returns.
        //
        // `play_session_active` is read from the engine's own flag rather than
        // the UI's, so the rule still holds in a headless or UI-less run.
        // The whole decision, the text box's focus in it, is `editor_shortcut_for_key` (the editor script's `type=`
        // step asks the same one).
        let text_focus = self.ui_manager.as_ref().is_some_and(somnium_ui::UiManager::has_text_focus);
        if let WindowEvent::KeyboardInput { event: key_ev, .. } = &event {
            if key_ev.state == winit::event::ElementState::Pressed && !key_ev.repeat {
                use winit::keyboard::PhysicalKey;
                if let PhysicalKey::Code(code) = key_ev.physical_key {
                    if code == winit::keyboard::KeyCode::Escape && self.terrain_stroke.is_some() {
                        self.cancel_persona_stroke();
                        return;
                    }
                    let action = self.editor_shortcut_for_key(code);
                    use somnium_ui::commands::CommandAction as A;
                    match action {
                        Some(A::NewScene) => {
                            if let Some(ui) = &mut self.ui_manager {
                                ui.set_scene_dirty(self.scene_dirty);
                                ui.prompt_unsaved_new();
                            } else {
                                self.handle_editor_event(EditorEvent::NewScene);
                            }
                            return;
                        }
                        Some(A::SaveScene) => {
                            self.handle_editor_event(EditorEvent::SaveScene);
                            if shortcut_preserves_game_key(A::SaveScene) {
                                if let Some(engine_event) = translate_window_event(&event) {
                                    self.forward_engine_event(event_loop, engine_event);
                                }
                            }
                            return;
                        }
                        Some(A::Undo) => {
                            self.handle_editor_event(EditorEvent::Undo);
                            return;
                        }
                        Some(A::Redo) => {
                            self.handle_editor_event(EditorEvent::Redo);
                            return;
                        }
                        Some(A::DeleteSelected) => {
                            self.handle_editor_event(EditorEvent::DeleteSelected);
                            return;
                        }
                        Some(A::DuplicateSelected) => {
                            self.handle_editor_event(EditorEvent::DuplicateSelected);
                            return;
                        }
                        Some(A::SetGizmoMode(mode)) => {
                            self.handle_editor_event(EditorEvent::SetGizmoMode(mode));
                            return;
                        }
                        Some(A::ToggleTerrainEdit) => {
                            self.handle_editor_event(EditorEvent::ToggleTerrainEdit);
                            return;
                        }
                        Some(A::ToggleFoliagePaint) => {
                            self.handle_editor_event(EditorEvent::ToggleFoliagePaint);
                            return;
                        }
                        Some(A::ReloadScripts) => {
                            self.handle_editor_event(EditorEvent::ReloadScripts);
                            return;
                        }
                        _ => {}
                    }
                }
            }
        }

        // ── 2. Other shortcuts (non-Ctrl) ──────────────────────────────────────
        // A text box with the focus keeps these too: `[`, `-` or `1` is a character there, not the terrain brush.
        if let WindowEvent::KeyboardInput { event: key_ev, .. } = &event {
            if key_ev.state == winit::event::ElementState::Pressed && !key_ev.repeat && !text_focus {
                use winit::keyboard::{KeyCode as WKC, PhysicalKey};
                if let PhysicalKey::Code(code) = key_ev.physical_key {
                    match code {
                        WKC::BracketLeft if self.terrain_edit_active => {
                            self.terrain_brush.radius = (self.terrain_brush.radius / 1.25).max(0.5);
                            self.announce_brush();
                        }
                        WKC::BracketRight if self.terrain_edit_active => {
                            self.terrain_brush.radius =
                                (self.terrain_brush.radius * 1.25).min(128.0);
                            self.announce_brush();
                        }
                        WKC::Minus if self.terrain_edit_active => {
                            self.terrain_brush.strength =
                                (self.terrain_brush.strength - 0.1).max(0.05);
                            self.announce_brush();
                        }
                        WKC::Equal if self.terrain_edit_active => {
                            self.terrain_brush.strength =
                                (self.terrain_brush.strength + 0.1).min(1.0);
                            self.announce_brush();
                        }
                        WKC::Comma if self.terrain_edit_active => {
                            self.terrain_brush.paint_layer =
                                self.terrain_brush.paint_layer.checked_sub(1).unwrap_or(
                                    somnium_renderer::terrain::textures::TERRAIN_LAYER_COUNT
                                        as usize
                                        - 1,
                                );
                            self.announce_brush();
                        }
                        WKC::Period if self.terrain_edit_active => {
                            self.terrain_brush.paint_layer = (self.terrain_brush.paint_layer + 1)
                                % somnium_renderer::terrain::textures::TERRAIN_LAYER_COUNT as usize;
                            self.announce_brush();
                        }
                        // Cycle the dab mask. Next to the layer keys because
                        // it is a painting decision, not a sculpting one.
                        WKC::Slash if self.terrain_edit_active => {
                            self.terrain_brush.alpha = self.terrain_brush.alpha.next();
                            self.announce_brush();
                        }
                        WKC::Digit1 if self.terrain_edit_active => self.set_terrain_tool(0),
                        WKC::Digit2 if self.terrain_edit_active => self.set_terrain_tool(1),
                        WKC::Digit3 if self.terrain_edit_active => self.set_terrain_tool(2),
                        WKC::Digit4 if self.terrain_edit_active => self.set_terrain_tool(3),
                        WKC::Digit5 if self.terrain_edit_active => self.set_terrain_tool(4),
                        WKC::Digit6 if self.terrain_edit_active => self.set_terrain_tool(5),
                        _ => {}
                    }
                }
            }
        }

        // ── 2.9 Accessibility (MORROWIND-I) ──────────────────────────────────
        //
        // Every event, not only the ones that look relevant: the adapter tracks
        // window focus and geometry, and a reader whose idea of where the
        // window is has gone stale points at the wrong place on screen. Before
        // the early returns below for the same reason.
        if let (Some(a11y), Some(window)) = (self.a11y.as_mut(), self.window.as_ref()) {
            // Not another window's events: the adapter tracks *this* window's
            // geometry, and telling it about a click that happened somewhere
            // else moves a reader's cursor to a place nothing was clicked.
            if !from_viewport_window {
                a11y.process_event(window, &event);
            }
        }

        // ── 3. Route to native UI; return early if consumed ──────────────────
        let ui_consumed = match (&mut self.ui_manager, from_viewport_window) {
            (Some(ui), false) => ui.process_os_event(&event),
            // Already offered to the widget tree, rooted at the floating
            // viewport, and declined there.
            _ => false,
        };
        if ui_consumed {
            return;
        }

        if self.capture_on_viewport_click(window_id, &event)
            || self.suppress_released_play_input(&event)
        {
            return;
        }

        // Once the editor has declined the event, feed the same physical
        // transition to the action system. Scripts never see this hardware
        // event; they sample the named actions evaluated from it.
        if self.play_session_active {
            self.input.handle_window_event(&event);
        }

        // ── 3.2 Route to the game (MORROWIND-E2) ─────────────────────────────
        //
        // After the editor shell and before the editor's own viewport tools, so
        // a game's HUD can take a click the shell did not want but the sculpt
        // brush would have. See `GameApp::on_os_event` for why the order is
        // MORROWIND-N's to revisit.
        if self.dispatch_game_os_event(&event) {
            return;
        }

        // ── 3.3 Vertex paint brush — before the gizmo, like the other brushes ──
        if !self.play_session_active && self.vertex_paint_active {
            if let WindowEvent::MouseInput {
                state,
                button: winit::event::MouseButton::Left,
                ..
            } = &event
            {
                if *state == winit::event::ElementState::Pressed {
                    if self.vertex_paint_dab(true) {
                        return;
                    }
                } else if self.vertex_paint_stroke.is_some() {
                    self.end_vertex_paint_stroke();
                    return;
                }
            }
            if self.vertex_paint_stroke.is_some()
                && let WindowEvent::CursorMoved { .. } = &event
            {
                self.vertex_paint_dab(false);
                return;
            }
        }

        // ── 3.4 Foliage brush (Phase 17F) — takes priority over sculpting ────
        if !self.play_session_active && self.foliage_paint_active {
            if let WindowEvent::MouseInput {
                state: winit::event::ElementState::Pressed,
                button: winit::event::MouseButton::Left,
                ..
            } = &event
            {
                // A new stroke gets a new chance to explain itself. Latched
                // for the rest of the drag so a held brush cannot repeat it
                // once per mouse-move.
                self.foliage_refusal_reported = false;
                self.foliage_painting = self.paint_foliage_dab();
                if self.foliage_painting {
                    return;
                }
            }
            if let WindowEvent::MouseInput {
                state: winit::event::ElementState::Released,
                button: winit::event::MouseButton::Left,
                ..
            } = &event
            {
                if self.foliage_painting {
                    self.foliage_painting = false;
                    return;
                }
            }
            // Dragging keeps dabbing, which is what makes it a brush rather
            // than a stamp.
            if self.foliage_painting {
                if let WindowEvent::CursorMoved { .. } = &event {
                    self.paint_foliage_dab();
                    return;
                }
            }
        }

        // ── 3.5 Terrain brush stroke (Phase 14D) — takes priority over gizmo ──
        if !self.play_session_active && self.terrain_edit_active {
            if let WindowEvent::MouseInput {
                state: winit::event::ElementState::Pressed,
                button: winit::event::MouseButton::Left,
                ..
            } = &event
            {
                if self.begin_terrain_stroke() {
                    return;
                }
            }
            if let WindowEvent::MouseInput {
                state: winit::event::ElementState::Released,
                button: winit::event::MouseButton::Left,
                ..
            } = &event
            {
                if self.end_terrain_stroke() {
                    return;
                }
            }
        }

        // ── 4. Gizmo LMB pick / drag-end ────────────────────────────────────
        let mut gizmo_consumed = false;

        if !self.play_session_active {
            if let WindowEvent::MouseInput {
                state: winit::event::ElementState::Pressed,
                button: winit::event::MouseButton::Left,
                ..
            } = &event
            {
                // Godot 4.6's select-only mode. A real bug class rather than a
                // preference: without it a click that happens to land on a
                // gizmo axis moves the object you were only trying to select,
                // and the damage is silent until you notice it later.
                //
                // The mode had the opposite failure, and a worse one. It is
                // persisted in `editor.toml`, so once it is on it stays on
                // across every session — and it used to swallow the press with
                // no word of explanation. Every gizmo in the editor was inert,
                // for translate and rotate and scale alike, and nothing
                // anywhere said why. A mode that refuses a gesture has to
                // admit it at the moment it refuses, or it is indistinguishable
                // from a broken feature.
                let started = try_start_gizmo_drag(
                    self.renderer.as_ref(),
                    &self.world,
                    &self.selection.primary,
                    self.cursor_pos,
                    self.viewport_size(),
                    self.settings.editor().gizmo_local_space,
                );
                let blocked = started.is_some() && self.settings.editor().select_only;
                if blocked {
                    let message =
                        "Select Only is on — click it in the toolbar to move, rotate and scale";
                    info!("{message}");
                    if let Some(ui) = self.ui_manager.as_mut() {
                        ui.push_toast(message);
                    }
                }
                let drag = if blocked {
                    None
                } else {
                    started.and_then(|mut drag| {
                        drag.followers = capture_followers(
                            &self.world,
                            self.selection.as_slice(),
                            drag.entity_index,
                        )?;
                        Some(drag)
                    })
                };
                if drag.is_some() {
                    self.gizmo_drag = drag;
                    gizmo_consumed = true;
                } else {
                    // No gizmo axis under the pointer, so a left press in the
                    // viewport is the start of a marquee. It only becomes one
                    // once it is dragged; a plain click still selects.
                    self.marquee = Some(crate::selection::Marquee::new(self.cursor_pos));
                }
            }

            if let WindowEvent::MouseInput {
                state: winit::event::ElementState::Released,
                button: winit::event::MouseButton::Left,
                ..
            } = &event
            {
                if let Some(band) = self.marquee.take() {
                    if band.is_dragged() {
                        self.apply_marquee(band);
                    } else {
                        let hit = self.click_pick();
                        self.selection.set_single(hit);
                        self.after_selection_change();
                        self.reveal_selection_in_outliner(true);
                    }
                    gizmo_consumed = true;
                }
                if let Some(drag) = self.gizmo_drag.take() {
                    // Every moved entity, the followers too: undo used to put back only the primary.
                    let starts = std::iter::once((drag.entity_index, drag.start_transform))
                        .chain(drag.followers.iter().map(|f| (f.entity_index, f.start_transform)));
                    let mut moves: Vec<Box<dyn EditorCommand>> = Vec::new();
                    for (index, start) in starts {
                        let Some(entity) = self.world.find_entity_by_index(index) else {
                            continue;
                        };
                        let end = self.world.get::<Transform>(entity).copied().unwrap_or(start);
                        if end.translation != start.translation
                            || end.rotation != start.rotation
                            || end.scale != start.scale
                        {
                            moves.push(Box::new(SetTransformCmd::new(index, start, end)));
                        }
                    }
                    if !moves.is_empty() {
                        self.undo_stack
                            .push_silent(Box::new(CommandGroup::named("Transform".to_owned(), moves)));
                        self.scene_dirty = true;
                    }
                    gizmo_consumed = true;
                }
            }
        }

        if gizmo_consumed {
            return;
        }

        // ── 5. Forward remaining events to game ──────────────────────────────
        if let Some(engine_event) = translate_window_event(&event) {
            self.forward_engine_event(event_loop, engine_event);
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &winit::event_loop::ActiveEventLoop,
        _device_id: winit::event::DeviceId,
        event: winit::event::DeviceEvent,
    ) {
        if self.state != LifecycleState::Running {
            return;
        }
        if self.play_session_active && self.play_cursor.window.is_none() {
            return;
        }

        let engine_event: Option<EngineEvent> = match event {
            winit::event::DeviceEvent::MouseMotion { delta } => {
                if self.play_session_active {
                    self.input
                        .add_mouse_delta(glam::Vec2::new(delta.0 as f32, delta.1 as f32));
                }
                Some(EngineEvent::MouseMotion {
                    delta_x: delta.0 as f32,
                    delta_y: delta.1 as f32,
                })
            }
            _ => None,
        };

        if let Some(ev) = engine_event {
            let mut ctx = EngineContext::new(
                &self.time,
                &self.config,
                &mut self.world,
                self.physics.as_mut().unwrap(),
                self.audio.as_mut().unwrap(),
                &mut self.jobs,
                &mut self.navigation_editor,
                self.render_ctx.as_ref(),
                self.renderer.as_mut(),
                &mut self.selection.primary,
                self.ui_manager.as_mut().unwrap(),
                crate::camera_speed_from_normalized(self.camera_speed_norm),
                self.simulation_clock,
                &mut self.scripts,
            );
            self.game.on_event(&mut ctx, &ev);
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.sync_play_cursor();
        self.maintain_floating_placement();
        if self.state != LifecycleState::Running {
            return;
        }

        // PORTAL-0-B: the frame body starts here and ends at
        // `wait_for_frame_budget` below. Timed with a plain `Instant` rather
        // than a profiler CPU scope because a scope spanning the render call
        // would still be open when `GpuProfiler::end_frame` harvests them, and
        // that path warns about unclosed scopes for good reason. The value is
        // handed to the profiler at the end of the frame and read by the timing
        // harness during the *next* one; see `GpuProfiler::frame_cpu_ms`.
        let frame_body_started = std::time::Instant::now();
        // Queries run inside poll_authoring below. Keep in-progress markers
        // local so diagnostics observes one complete previous frame throughout.
        let mut frame_timings = [0.0; 6];

        self.time.tick();
        let dt = self.time.delta_time().as_secs_f32();
        if self.play_session_active {
            self.input.update(dt);
            self.script_input.capture(&self.input);
        }
        self.tick_autosave(dt);
        // Phase 16-F: the script profiler counters are per frame, and the
        // frame starts here.
        self.scripts.begin_frame();
        self.zone_begin("Simulation step");

        let path_tracer_active = self
            .world
            .entities_with::<PostProcessComponent>()
            .find_map(|entity| self.world.get::<PostProcessComponent>(entity))
            .is_some_and(|post| post.path_tracer);
        // The real-time path tracer (17 Oct 2026, renderer `path_tracer`) reprojects its history, so the
        // simulation runs on under it; only the old accumulating tracer needed the world held still.
        let _ = path_tracer_active;
        synchronize_path_trace_pause(
            false,
            &mut self.simulation_clock,
            &mut self.simulation_accumulator,
            &mut self.path_trace_previous_simulation_state,
        );

        // Editor-world simulations (water, buoyancy, particles, previews) run
        // in ordinary Edit mode. Pause is the only state that freezes time;
        // Play remains a game-state distinction, not an animation power switch.
        // Phase 16-C: reconcile the live script set with the authored one
        // before any phase runs, so an attachment added this frame is
        // initialised this frame. Only while Play is running — scripts are
        // not allowed to dirty the edit-time scene.
        // MORROWIND-N: a step is a play frame that happens to be paused, so
        // scripts have to be reconciled for it too — otherwise stepping never
        // initialises an attachment added while the simulation was held.
        let stepping = self.simulation_clock.state == SimulationState::Paused
            && self.pending_steps > 0
            && self.play_session_active;
        self.stepping_now = stepping;
        if self.simulation_clock.state == SimulationState::Playing || stepping {
            self.sync_scripts(dt);
        }

        if self.simulation_clock.state != SimulationState::Paused || stepping {
            let fixed_dt = self.simulation_clock.fixed_delta_seconds;
            if stepping {
                // Exactly one step, and never the wall clock: the point of a
                // step is that it is the same size every time, so a slow frame
                // cannot turn one press into three.
                self.pending_steps -= 1;
                self.simulation_accumulator += fixed_dt;
            } else {
                // TALOS capture override: one simulation step per rendered frame
                // keeps water, foliage and vessels at matched times across scales.
                self.simulation_accumulator +=
                    if std::env::var("SOMNIUM_TIME_FIXED_STEP").as_deref() == Ok("1") {
                        fixed_dt
                    } else {
                        dt.min(0.1)
                    };
            }
            while self.simulation_accumulator >= fixed_dt {
                {
                    let mut ctx = EngineContext::new(
                        &self.time,
                        &self.config,
                        &mut self.world,
                        self.physics.as_mut().unwrap(),
                        self.audio.as_mut().unwrap(),
                        &mut self.jobs,
                        &mut self.navigation_editor,
                        self.render_ctx.as_ref(),
                        self.renderer.as_mut(),
                        &mut self.selection.primary,
                        self.ui_manager.as_mut().unwrap(),
                        crate::camera_speed_from_normalized(self.camera_speed_norm),
                        self.simulation_clock,
                        &mut self.scripts,
                    );
                    self.game.on_fixed_update(&mut ctx);
                }
                // `onFixedUpdate` runs here, inside the accumulator and
                // **before** `physics.step`, so a force a script applies is
                // integrated by the same step that applied it. This is the
                // deterministic hook; nothing about the loop needed
                // restructuring to get it.
                if self.simulation_clock.state == SimulationState::Playing {
                    // Jolt → components, so a script sees the velocity it
                    // actually has after last step's collisions rather
                    // than the one it asked for.
                    if let Some(physics) = self.physics.as_ref() {
                        crate::character::read_physics_into_world(
                            &mut self.world,
                            physics,
                            fixed_dt,
                        );
                    }
                    self.script_fixed_update(fixed_dt, dt);
                    // Components → Jolt, after the command apply, so a
                    // script's write is the last word before integration.
                    if let Some(physics) = self.physics.as_mut() {
                        crate::character::write_world_into_physics(&mut self.world, physics);
                    }
                    self.script_input.end_step();
                    self.script_step += 1;
                }
                if let Some(physics) = self.physics.as_mut() {
                    physics.step(fixed_dt);
                }
                self.simulation_clock.elapsed_seconds += fixed_dt;
                self.simulation_accumulator -= fixed_dt;
            }
        }

        self.simulation_clock.interpolation_alpha =
            if self.simulation_clock.state == SimulationState::Playing {
                (self.simulation_accumulator / self.simulation_clock.fixed_delta_seconds)
                    .clamp(0.0, 1.0)
            } else {
                1.0
            };

        self.zone_end();
        self.zone_begin("Game update");
        // ── Gizmo drag: update entity transform each frame while dragging ────
        // Snapping is settings, not constants (Seam 4), and `command()` held
        // during the drag inverts it.
        let snap = SnapSettings {
            translate_m: self.settings.editor().snap_translate_m,
            rotate_deg: self.settings.editor().snap_rotate_deg,
            scale: self.settings.editor().snap_scale,
        }
        .inverted(
            self.ui_manager
                .as_ref()
                .is_some_and(somnium_ui::UiManager::command_modifier_held),
        );
        let viewport = self.viewport_size();
        let drag_result: Option<(u32, Transform)> = self.gizmo_drag.as_ref().and_then(|drag| {
            let (cam, inv_vp) = self
                .renderer
                .as_ref()
                .map(|r| (r.camera_pos, r.picking_view_proj().inverse()))
                .unwrap_or((glam::Vec3::ZERO, glam::Mat4::IDENTITY));
            let new_t = apply_gizmo_drag(drag, cam, inv_vp, self.cursor_pos, viewport, snap);
            Some((drag.entity_index, new_t))
        });
        if let Some((idx, mut new_t)) = drag_result {
            // Snap-to-surface, applied after grid snapping: the grid decides
            // where in the plane the object lands, and the ground decides how
            // high. Doing it the other way round would have the grid quantise
            // the terrain height, which is meaningless.
            if self.settings.editor().snap_to_surface
                && self
                    .gizmo_drag
                    .as_ref()
                    .is_some_and(|drag| drag.mode == GizmoMode::Translate)
                && let Some(mut world_position) = self
                    .gizmo_drag
                    .as_ref()
                    .map(|drag| drag.parent_world.transform_point3(new_t.translation))
                && let Some(height) = self.surface_height_at(world_position)
            {
                world_position.y = height;
                if let Some(drag) = self.gizmo_drag.as_ref() {
                    new_t.translation = drag.parent_world_inverse.transform_point3(world_position);
                }
            }
            let start = self
                .gizmo_drag
                .as_ref()
                .map_or(new_t, |drag| drag.start_transform);
            if let Some(entity) = self.world.find_entity_by_index(idx)
                && let Some(t) = self.world.get_mut::<Transform>(entity)
            {
                *t = new_t;
            }
            // The same delta, applied to every follower's own starting
            // transform. Rotation composes and scale multiplies, because that
            // is what those operations mean; translation adds.
            let world_offset = self.gizmo_drag.as_ref().map_or_else(
                || new_t.translation - start.translation,
                |drag| drag.parent_world.transform_point3(new_t.translation) - drag.gizmo_pos,
            );
            // The followers take the turn in world space (each writes it into its own parent's frame).
            let spin = self.gizmo_drag.as_ref().map_or_else(
                || new_t.rotation * start.rotation.inverse(),
                |drag| {
                    let parent = drag.parent_world.to_scale_rotation_translation().1;
                    parent * new_t.rotation * start.rotation.inverse() * parent.inverse()
                },
            );
            let growth = glam::Vec3::new(
                safe_ratio(new_t.scale.x, start.scale.x),
                safe_ratio(new_t.scale.y, start.scale.y),
                safe_ratio(new_t.scale.z, start.scale.z),
            );
            let pivot = self
                .settings
                .editor()
                .gizmo_pivot_centre
                .then(|| self.focus_target().map(|(centre, _)| centre))
                .flatten();
            let followers = self
                .gizmo_drag
                .as_ref()
                .map(|drag| drag.followers.clone())
                .unwrap_or_default();
            apply_followers(
                &mut self.world,
                &followers,
                world_offset,
                spin,
                growth,
                pivot,
            );
            if let Some(r) = &mut self.renderer {
                let world_position = self.gizmo_drag.as_ref().map_or(new_t.translation, |drag| {
                    drag.parent_world.transform_point3(new_t.translation)
                });
                r.set_gizmo_world_pos(world_position);
            }
        }

        let exit_from_update = {
            // Computed before the context borrows the world, because the
            // orbit pivot reads the selection's transforms.
            let camera_focus = self.camera_focus_request.take();
            let camera_pose = self.camera_pose_request.take();
            let orbit_selection = self.orbit_selection;
            let orbit_pivot = self.focus_target().map(|(centre, _)| centre);
            let mut ctx = EngineContext::new(
                &self.time,
                &self.config,
                &mut self.world,
                self.physics.as_mut().unwrap(),
                self.audio.as_mut().unwrap(),
                &mut self.jobs,
                &mut self.navigation_editor,
                self.render_ctx.as_ref(),
                self.renderer.as_mut(),
                &mut self.selection.primary,
                self.ui_manager.as_mut().unwrap(),
                crate::camera_speed_from_normalized(self.camera_speed_norm),
                self.simulation_clock,
                &mut self.scripts,
            );
            // Handed over on the update tick only: the game's camera moves in
            // `on_update`, so delivering it anywhere else would leave the
            // request sitting for a frame or be honoured twice.
            ctx.camera_focus = camera_focus;
            ctx.camera_pose = camera_pose;
            ctx.orbit_selection = orbit_selection;
            ctx.orbit_pivot = orbit_pivot;
            self.game.on_update(&mut ctx);
            ctx.should_exit
        };
        // An exit asked for in `on_update` is honoured like one asked for in `on_event` or `on_render`:
        // a controller is read in the update, so its button on a menu's Quit arrives here.
        if exit_from_update && self.may_quit() {
            self.initiate_shutdown(event_loop);
            return;
        }
        // A game's menu asked for the pointer, or gave it back: capture follows (`UiManager::set_game_cursor_free`).
        if self.ui_manager.as_mut().is_some_and(|ui| ui.take_game_cursor_changed()) {
            self.sync_play_cursor();
        }
        // Phase 16-C: the variable-rate script phase, and the one place
        // script output reaches the editor's Output Log.
        if self.simulation_clock.state == SimulationState::Playing {
            self.script_update(dt);
        }
        // Phase 16-E: pick up edits made outside the editor. Runs while
        // stopped as well as while playing — an author fixing a compile
        // error wants to see it clear without pressing anything, and a
        // file that still does not compile costs nothing but a diagnostic.
        self.poll_script_reloads();
        self.drain_script_output();

        self.zone_end();
        self.zone_begin("Water sync");
        // Phase IV-C: ECS membership is authoritative for renderer-owned water
        // data. Delete drops textures; undo/redo recreates them from the small
        // stable descriptor, so no stale GPU handle survives in a component.
        let water_descriptors: Vec<_> = self
            .world
            .entities_with::<WaterComponent>()
            .filter(|entity| !crate::is_hidden(&self.world, *entity))
            .filter_map(|entity| {
                let water = self.world.get::<WaterComponent>(entity).copied()?;
                (water.enabled && water.water_id != u32::MAX && water.preset != 0)
                    .then(|| self.water_descriptor(entity, water))
            })
            .collect();
        if let (Some(renderer), Some(render_ctx)) = (&mut self.renderer, &self.render_ctx) {
            let active: std::collections::HashSet<u32> = water_descriptors
                .iter()
                .map(|descriptor| descriptor.water_id)
                .collect();
            for descriptor in water_descriptors {
                if let Err(error) = renderer.ensure_water_body(render_ctx, descriptor) {
                    warn!(
                        "Failed to restore water body {}: {error}",
                        descriptor.water_id
                    );
                }
            }
            renderer.water_bodies.retain_ids(&active);
        }

        self.zone_end();
        // ── Update native UI panels with current frame state ─────────────────
        // PORTAL-0-B: the editor's per-frame panel rebuild had no zone at
        // all, which is why `Frame wall` was the only number anyone could
        // quote about editor cost.
        frame_timings[0] = frame_body_started.elapsed().as_secs_f64() * 1000.0;
        if let Some(r) = &mut self.renderer {
            r.profiler.cpu_begin("Editor panels");
        }
        if self.config.player_mode {
            // A shipped player has no outliner, inspector or panels to feed.
            // Resolving authored materials to runtime ids is the one part of
            // this block a running game depends on.
            self.zone_begin("Material sync");
            self.sync_authored_material_components();
            self.zone_end();
        } else {
            self.zone_begin("Outliner");
            // TOWN-PERF: gathering, decorating and diffing a row per entity cost
            // 4-7 ms a frame at Town's ~10k entities, for a panel that only a
            // person reads. Rows refresh at most every `OUTLINER_REFRESH`, or at
            // once when the entity count or the primary selection changes, so
            // spawns, deletes and clicks still show on the frame they happen.
            let selection_key = self.selection.primary.map(|e| e.index());
            let refresh = self
                .outliner_refreshed
                .is_none_or(|at| at.elapsed() >= OUTLINER_REFRESH)
                || self.outliner_seen != (self.world.entity_count(), selection_key);
            let all_entities: Vec<somnium_ecs::Entity> = if refresh {
                self.world
                    .entities()
                    .filter(|e| self.world.get::<crate::AssetEditSession>(*e).is_none())
                    .collect()
            } else {
                Vec::new()
            };
            let mut hierarchy = std::mem::take(&mut self.outliner_hierarchy);
            if refresh {
                hierarchy.refresh(all_entities.iter().map(|&entity| {
                    crate::outliner_hierarchy::Source {
                        id: entity.index(),
                        generation: entity.generation(),
                        name: self.world.get::<Name>(entity).map(Name::as_str),
                        parent: self.world.get::<Parent>(entity).and_then(|parent| {
                            (parent.entity != somnium_ecs::Entity::DANGLING)
                                .then_some(parent.entity.index())
                        }),
                    }
                }));
            }
            let tree = hierarchy.rows_mut();
            // One reconciliation point per frame. Commands, undo, redo, game
            // code and the drag routes all write `selection.primary` through
            // the `&mut Option<Entity>` shim; this is where the ordered set is
            // brought back into agreement with it and with the world, so no
            // stale or orphaned handle can reach a multi-entity command.
            // Row facts: the badges and the typed filters both read them, and
            // they are gathered every frame outside the retained hierarchy so
            // component changes never wait for a structural/name change.
            for row in tree.iter_mut().filter(|_| refresh) {
                let Some(entity) = self.world.find_entity_by_index(row.id) else {
                    continue;
                };
                if let Some(flags) = self.world.get::<EditorFlags>(entity) {
                    row.hidden = flags.hidden;
                    row.locked = flags.locked;
                }
                entity_tags(&self.world, entity, &mut row.tags);
                self.decorate_outliner_row(entity, row);
                if self
                    .world
                    .get::<crate::prefab::PrefabMember>(entity)
                    .is_some()
                {
                    row.tags.push("prefab");
                    row.name.push_str(" [Prefab]");
                    if self.selection.primary == Some(entity) {
                        let count = crate::prefab_details::refresh(
                            &mut self.world,
                            entity,
                            &self.type_registry,
                        );
                        if count > 0 {
                            row.name.push_str(&format!(" [{count} overrides*]"));
                        }
                    }
                } else if self.selection.primary == Some(entity) {
                    crate::prefab_details::refresh(&mut self.world, entity, &self.type_registry);
                }
            }
            self.selection.retain_alive(&self.world);
            self.selection.reconcile();
            if refresh {
                self.outliner_order = tree
                    .iter()
                    .filter_map(|row| self.world.find_entity_by_index(row.id))
                    .collect();
                self.outliner_refreshed = Some(std::time::Instant::now());
                self.outliner_seen = (self.world.entity_count(), selection_key);
            }
            self.zone_end();
            self.zone_begin("Inspector state");
            let selected_idx = self.selection.primary.map(|e| e.index());
            let selected_ids: Vec<u32> = self
                .selection
                .as_slice()
                .iter()
                .map(|e| e.index())
                .collect();
            let sel_t = self
                .selection
                .primary
                .and_then(|e| self.world.get::<Transform>(e).copied());
            // Phase 17C: terrain layer + foliage settings for the inspector.
            let sel_terrain = self.selection.primary.and_then(|e| {
                let tc = self.world.get::<TerrainComponent>(e)?;
                let r = self.renderer.as_ref()?;
                let t = r.terrain(tc.terrain_id)?;
                let tile = |i: usize| t.layers.get(i).map_or(1.0, |l| l.tiling);
                let paint = self.terrain_brush.paint_layer;
                Some(TerrainInspectorState {
                    paint_layer: paint as f32,
                    tile: tile(paint),
                    relief: t.parallax_scale,
                    wetness: t.wetness,
                    debug_view: self.terrain_debug_view,
                    macro_strength: t.macro_strength,
                    brush: match self.terrain_brush.mode {
                        BrushMode::Raise => 0,
                        BrushMode::Lower => 1,
                        BrushMode::Smooth => 2,
                        BrushMode::Flatten => 3,
                        BrushMode::Noise => 4,
                        BrushMode::Paint => 5,
                    },
                    terrain_edit: self.terrain_edit_active,
                    terrain_paint: self.terrain_edit_active
                        && self.terrain_brush.mode == BrushMode::Paint,
                    foliage_paint: self.foliage_paint_active,
                    hex_tiling: t.hex_tiling,
                    parallax: t.parallax_scale > 0.0,
                    clipmap: r
                        .clipmaps
                        .get(tc.terrain_id as usize)
                        .map(|c| c.enabled)
                        .unwrap_or(false),
                    lod_morph: t.lod_morph,
                    morph_start: t.lod_morph_start,
                    horizon_shadow_on: t.horizon_shadow,
                    sky_visibility_on: t.sky_visibility,
                    relief_normal_on: t.relief_normal,
                    sky_visibility: t.sky_visibility_strength,
                    relief_takeover: t.relief_takeover,
                    splat_noise: t.weight_noise_strength,
                    splat_noise_scale: t.weight_noise_scale,
                    macro_octaves: t.macro_octave_scale,
                    damp_tint: t.skyvis_tint,
                })
            });
            let brush = self.foliage_brush;
            let paint_on = self.foliage_paint_active;
            let erase_on = self.foliage_erase;
            let single_on = brush.single;
            let sel_foliage = self
                .selection
                .primary
                .and_then(|e| self.world.get::<FoliageComponent>(e).cloned())
                .map(|f| {
                    (
                        [
                            brush.density,
                            brush.radius,
                            brush.max_slope_deg,
                            f32::from(brush.kind),
                            brush.scale_min,
                            brush.scale_max,
                            brush.min_layer_weight,
                            f.foliage_shadow_distance,
                            f.cull_distance,
                            f.lod_distance,
                            f.impostor_distance,
                        ],
                        [f.enabled, paint_on, erase_on, single_on],
                    )
                });
            // Phase 16-D: the Scripts section, built from what each
            // attached script declared. Computed before the `ui` borrow
            // because it reads the world and the script host.
            let tool_context = self.persona_tool_context();
            let animation_transport = self.animation_transport();
            let sel_scripts = self.script_inspector_state();
            self.zone_end();
            self.zone_begin("Material sync");
            self.sync_material_sessions();
            self.sync_authored_material_components();
            self.ensure_material_session();
            self.zone_end();
            self.zone_begin("Panel build");
            self.zone_begin("Panel: details");
            let mut generated_panels = self
                .selection.primary
                .map(|entity| {
                    let editors =
                        somnium_ui::editor::property_editors::PropertyEditorRegistry::standard();
                    let rules = somnium_ui::editor::editing_rules::standard_editing_rules(
                        &self.type_registry,
                    );
                    let mut panels = self
                        .type_registry
                        .schemas_on(&self.world, entity)
                        .into_iter()
                        .filter_map(|schema| {
                            let values = (schema.snapshot)(&self.world, entity)?;
                            // CONTROL-F: with more than one entity selected the
                            // panel is the *intersection*. Building it here
                            // rather than in the widget layer is the whole
                            // point — Details receives the same model it always
                            // did, with `mixed` set on the rows that disagree.
                            if self.selection.len() > 1 {
                                let others: Vec<_> = self
                                    .selection
                                    .as_slice()
                                    .iter()
                                    .filter(|other| **other != entity)
                                    .map(|other| (schema.snapshot)(&self.world, *other))
                                    .collect();
                                if others.iter().any(Option::is_none) {
                                    // A member without this component drops the
                                    // whole section, not just its rows.
                                    return None;
                                }
                                let others: Vec<_> =
                                    others.into_iter().flatten().collect();
                                return Some(
                                    somnium_ui::editor::inspector_gen::generate_multi_component_panel(
                                        schema, &values, &others, &editors, &rules,
                                    ),
                                );
                            }
                            Some(somnium_ui::editor::inspector_gen::generate_component_panel(
                                schema, &values, &editors, &rules,
                            ))
                        })
                        .collect::<Vec<_>>();
                    // Asset contents are transient edit-session components,
                    // deliberately absent from the scene registry. They still
                    // use the exact same schema generator and widget tree.
                    let editor_registry = crate::reflect_registry::editor_registry();
                    if let Some(schema) = editor_registry.by_name("somnium.asset.Material")
                        && let Some(values) = (schema.snapshot)(&self.world, entity)
                    {
                        let mut panel = somnium_ui::editor::inspector_gen::generate_component_panel(
                            schema, &values, &editors, &rules,
                        );
                        panel.preview_path = self
                            .world
                            .get::<MaterialComponent>(entity)
                            .and_then(|component| self.material_documents.get(&component.asset))
                            .map(|document| document.path.clone());
                        panels.push(panel);
                    }
                    panels
                })
                .unwrap_or_default();
            if let Some((id, entity)) = self
                .material_asset_target
                .filter(|(_, e)| self.world.is_alive(*e))
            {
                let registry = crate::reflect_registry::editor_registry();
                if let Some(schema) = registry.by_name("somnium.asset.Material")
                    && let Some(values) = (schema.snapshot)(&self.world, entity)
                {
                    let editors =
                        somnium_ui::editor::property_editors::PropertyEditorRegistry::standard();
                    let rules =
                        somnium_ui::editor::editing_rules::standard_editing_rules(&registry);
                    let mut panel = somnium_ui::editor::inspector_gen::generate_component_panel(
                        schema, &values, &editors, &rules,
                    );
                    panel.preview_path = self.material_documents.get(&id).map(|d| d.path.clone());
                    generated_panels.retain(|p| p.component.as_str() != "somnium.asset.Material");
                    generated_panels.push(panel);
                }
            }
            self.zone_end();
            // Settings are properties, so their panel is generated by exactly
            // the same call the entity inspector uses — against the settings
            // store's private world instead of the scene's.
            self.zone_begin("Panel: settings");
            let (settings_panels, settings_overrides) = self.settings_panels();
            self.zone_end();
            // Named after what changed, so a history of twenty rows is not
            // twenty rows reading "Change".
            let (history_entries, history_position) = {
                let (names, position) = self.undo_stack.history();
                (
                    names.into_iter().map(str::to_owned).collect::<Vec<_>>(),
                    position,
                )
            };
            // The corner axis widget's three directions, projected with the
            // live view matrix so it turns with the camera. The rotation is
            // taken without translation: the widget shows orientation, not
            // where the axes happen to be in the world.
            let axis_directions =
                self.renderer
                    .as_ref()
                    .map_or([(1.0, 0.0), (0.0, -1.0), (0.0, 1.0)], |renderer| {
                        let view = renderer.view_proj;
                        std::array::from_fn(|index| {
                            let world = match index {
                                0 => glam::Vec3::X,
                                1 => glam::Vec3::Y,
                                _ => glam::Vec3::Z,
                            };
                            let projected = view.transform_vector3(world);
                            let flat = glam::Vec2::new(projected.x, -projected.y);
                            let flat = flat.normalize_or_zero();
                            (flat.x, flat.y)
                        })
                    });
            let snap_state = (
                self.settings.editor().snap_translate_m,
                self.settings.editor().snap_rotate_deg,
                self.settings.editor().snap_to_surface,
                self.settings.editor().gizmo_local_space,
                self.settings.editor().select_only,
            );
            // The statistics overlay reports the frame the renderer actually
            // submitted, so it is read here, after the frame's draws exist.
            let viewport_statistics = self.settings.editor().show_statistics.then(|| {
                self.renderer.as_ref().map_or_else(
                    somnium_ui::debug::ViewportStats::default,
                    |renderer| {
                        let counters = renderer.profiler.counters;
                        let (width, height) = renderer.scene_extent();
                        somnium_ui::debug::ViewportStats {
                            draw_calls: counters.draw_calls,
                            instances: counters.instances,
                            triangles: counters.triangles,
                            terrain_chunks: counters.terrain_chunks,
                            shadow_casters: counters.shadow_casters,
                            resolution: (width, height),
                            resolution_scale: renderer.dynamic_resolution.scale(),
                            vram_bytes: 0,
                            camera: Some(Self::camera_readout(renderer)),
                        }
                    },
                )
            });
            // The drop target under the cursor is read only while something is
            // being dragged, and finding it walks every entity and raycasts the
            // terrain: 2.4 ms a frame in the Town (16k entities) when it ran
            // every frame, which held the editor CPU-bound below the GPU.
            self.zone_begin("Panel: drop probes");
            let dragging = self.ui_manager.as_ref().is_some_and(|ui| ui.asset_drag_in_progress());
            let (drop_probe_entity, drop_probe_hit) = if dragging {
                (self.viewport_entity_drop_pick(), self.viewport_terrain_drop_hit())
            } else {
                (None, None)
            };
            self.zone_end();
            self.run_editor_script();
            self.touch_selection();
            let selection_card = self.selection_card();
            self.zone_begin("Panel: hand to UI");
            if let Some(ui) = &mut self.ui_manager {
                if refresh {
                    ui.update_outliner_tree(tree, selected_idx);
                    ui.set_outliner_entity_handles(all_entities.iter().copied());
                }
                ui.set_outliner_selection(selected_ids);
                ui.set_clipboard_filled(!self.entity_clipboard.is_empty());
                ui.set_history(history_entries, history_position);
                ui.set_viewport_statistics(viewport_statistics);
                ui.set_axis_widget(axis_directions);
                if let Some(r) = &self.renderer {
                    ui.set_gizmo_mode(match r.gizmo_mode {
                        somnium_renderer::pass::gizmo::GizmoMode::Translate => 0,
                        somnium_renderer::pass::gizmo::GizmoMode::Rotate => 1,
                        somnium_renderer::pass::gizmo::GizmoMode::Scale => 2,
                    });
                }
                ui.set_snap_state(
                    snap_state.0,
                    snap_state.1,
                    snap_state.2,
                    snap_state.3,
                    snap_state.4,
                );
                if ui.preferences_open() {
                    ui.update_settings_panels(settings_panels, &settings_overrides);
                }
                // Levels first, then a separator (empty path), then recents
                // that are not levels — fewer of them beside a level list, so
                // the menu still fits a 900-pixel window.
                let entry = |path: &std::path::PathBuf| (path.to_string_lossy().into_owned(), somnium_vfs::exists(path));
                let recent_cap = if self.level_scenes.is_empty() { usize::MAX } else { 5 };
                let recents: Vec<_> = self
                    .recent_scenes
                    .iter()
                    .filter(|path| !self.level_scenes.contains(path))
                    .take(recent_cap)
                    .map(entry)
                    .collect();
                let mut menu: Vec<(String, bool)> = self.level_scenes.iter().map(entry).collect();
                if !menu.is_empty() && !recents.is_empty() {
                    menu.push((String::new(), false));
                }
                menu.extend(recents);
                ui.set_recent_scenes(menu);
                ui.set_marquee(
                    self.marquee
                        .filter(crate::selection::Marquee::is_dragged)
                        .map(|band| band.rect()),
                );
                ui.set_viewport_drop_probe(drop_probe_entity, drop_probe_hit);
                ui.set_fps(self.time.fps());
                ui.update_splash();
                // Phase 26-Zeta: the status bar is an instrument panel, so it
                // gets the same per-frame facts the Outliner does.
                ui.set_status_stats(tree.len(), self.time.fps());
                ui.set_status_selection(
                    selected_idx
                        .and_then(|idx| tree.iter().find(|row| row.id == idx))
                        .map(|row| row.name.as_str()),
                );
                ui.set_selection_card(selection_card.as_deref());
                if let Some(t) = sel_t {
                    let (rx, ry, rz) = t.rotation.to_euler(glam::EulerRot::XYZ);
                    ui.update_inspector(
                        self.selection.primary,
                        Some(t.translation.to_array()),
                        Some([rx.to_degrees(), ry.to_degrees(), rz.to_degrees()]),
                        Some(t.scale.to_array()),
                    );
                } else {
                    ui.update_inspector(None, None, None, None);
                }
                ui.set_material_target(
                    self.material_asset_target
                        .map(|(_, e)| e)
                        .filter(|e| self.world.is_alive(*e)),
                );
                ui.update_generated_details(self.selection.primary, generated_panels);
                ui.update_terrain_inspector(sel_terrain);
                ui.update_foliage_inspector(sel_foliage);
                ui.update_tool_context(tool_context);
                ui.set_animation_transport(animation_transport);
                ui.update_script_inspector(sel_scripts);
                ui.set_scene_dirty(self.scene_dirty);
                // Phase 26-Zeta-G. Must run after the update_* writes above:
                // the first value a field is seen holding becomes its revert
                // baseline, so observing it earlier would baseline an empty
                // inspector.
                ui.refresh_modified_dots();
                ui.refresh_inspector_filter();
            }
            self.zone_end();
            self.zone_end();
            self.outliner_hierarchy = hierarchy;
        }

        // Phase 29: the overlay is refreshed every frame rather than on
        // selection changes like the inspectors above it — the numbers move
        // whether or not anything was clicked.
        {
            let rows = self
                .renderer
                .as_ref()
                .filter(|r| r.profiler.enabled())
                .map(|r| {
                    let p = &r.profiler;
                    use somnium_ui::{ProfilerRow, icons::IconId};
                    let mut rows: Vec<ProfilerRow> = Vec::new();
                    rows.push(ProfilerRow::section("GPU", IconId::Chart, String::new()));
                    rows.extend(p.results().iter().map(|s| ProfilerRow::timing(s.name, s.ms, s.depth.saturating_add(1))));
                    if p.results().is_empty() {
                        rows.push(ProfilerRow::stat("collecting…", "", 1));
                    }
                    rows.push(ProfilerRow::timing("unattributed", p.unattributed_ms(), 1));
                    // CPU only, and labelled as such: there is no GPU side to a script, and a row under "GPU" that
                    // was really wall time would be a lie that took someone a morning to find.
                    let script = self.scripts.stats();
                    rows.push(ProfilerRow::section(
                        "Scripts (CPU)",
                        IconId::Script,
                        format!("{:.3} ms", script.total_ms()),
                    ));
                    for (label, value) in [
                        ("fixed", format!("{:.3} ms", script.fixed_ms)),
                        ("update", format!("{:.3} ms", script.update_ms)),
                        ("sync + teardown", format!("{:.3} ms", script.sync_ms)),
                        ("calls", script.calls.to_string()),
                        ("commands applied", script.commands.to_string()),
                        ("errors", script.errors.to_string()),
                        ("live instances", script.instances.to_string()),
                        ("VM memory", format!("{} KiB", script.vm_bytes / 1024)),
                    ] {
                        rows.push(ProfilerRow::stat(label, value, 1));
                    }
                    // Background work, folded by name and sorted worst-wait first. Only shown when something ran,
                    // so an idle editor does not carry an empty heading.
                    if !self.job_profile.is_empty() {
                        rows.push(ProfilerRow::section("Background jobs (CPU)", IconId::Activity, String::new()));
                        for job in &self.job_profile {
                            // Queue wait first, because it is the number that explains a stall: run time says the
                            // work was slow, queue wait says the pool was busy, and those have different fixes.
                            rows.push(ProfilerRow::stat(
                                format!("{} x{}", job.name, job.count),
                                format!(
                                    "wait {:.1} ms · ran {:.1} ms · {:?}{}",
                                    job.worst_queued_ms,
                                    job.ran_ms,
                                    job.priority,
                                    if job.expired > 0 {
                                        format!(" · {} expired", job.expired)
                                    } else {
                                        String::new()
                                    }
                                ),
                                1,
                            ));
                        }
                        if self.job_zones_dropped > 0 {
                            rows.push(ProfilerRow::stat(format!("and {} more", self.job_zones_dropped), "", 1));
                        }
                    }
                    rows.push(ProfilerRow::section("CPU", IconId::Cpu, String::new()));
                    if p.cpu_results().is_empty() {
                        rows.push(ProfilerRow::stat("collecting…", "", 1));
                    } else {
                        rows.extend(p.cpu_results().iter().map(|s| ProfilerRow::timing(s.name, s.ms, s.depth.saturating_add(1))));
                    }
                    let c = p.last_counters;
                    let frustum_tag = if SomniumRenderer::cpu_frustum_env_off() {
                        " [forced-off]"
                    } else if !r.cpu_frustum_active() {
                        " [off]"
                    } else {
                        ""
                    };
                    rows.push(ProfilerRow::section("Scene", IconId::Cube, String::new()));
                    rows.push(ProfilerRow::stat("draws", c.draw_calls.to_string(), 1));
                    rows.push(ProfilerRow::stat("triangles", c.triangles.to_string(), 1));
                    rows.push(ProfilerRow::stat(
                        "terrain chunks",
                        format!("{} vis / {} cpu-cull{frustum_tag}", c.terrain_chunks, c.terrain_cpu_culled),
                        1,
                    ));
                    rows.push(ProfilerRow::stat("TLAS instances", c.tlas_instances.to_string(), 1));
                    rows.push(ProfilerRow::stat(
                        "shadow casters",
                        format!("{} / {}", c.shadow_casters, c.draw_calls),
                        1,
                    ));
                    rows
                });
            let fps = self.time.fps() as f32;
            if let Some(ui) = &mut self.ui_manager {
                ui.update_profiler(rows.as_deref(), fps);
            }
        }

        if let Some(r) = &mut self.renderer {
            {
                r.profiler.cpu_end();
            }
        }

        frame_timings[1] = frame_body_started.elapsed().as_secs_f64() * 1000.0;
        if let Some(r) = &mut self.renderer {
            r.profiler.cpu_begin("Jobs & assets");
        }
        self.pump_shader_reload();
        self.pump_jobs();
        self.update_asset_pipeline();
        if let Some(r) = &mut self.renderer {
            {
                r.profiler.cpu_end();
            }
        }
        if let Some(ui) = &mut self.ui_manager {
            if let Some(window) = &self.window {
                ui.begin_frame(window);
            }
        }

        // Evaluate author intent before the game publishes this frame's draw data.
        self.zone_begin("Editor tools");
        let playing = self.simulation_clock.state == SimulationState::Playing || self.stepping_now;
        let preview_dt = if self.stepping_now {
            self.simulation_clock.fixed_delta_seconds
        } else if self.simulation_clock.state == SimulationState::Paused {
            0.0
        } else {
            dt
        };
        if let Some((renderer, render_ctx)) = self.renderer.as_mut().zip(self.render_ctx.as_ref()) {
            crate::blockout::sync(&mut self.world, renderer, render_ctx);
        }
        if let Some(renderer) = self.renderer.as_mut() {
            self.navigation_editor.update(
                &mut self.world,
                renderer,
                &mut self.jobs,
                preview_dt,
                playing,
            );
        }
        self.animation_authoring.update(
            &mut self.world,
            self.physics.as_mut(),
            &mut self.jobs,
            preview_dt,
        );
        self.zone_end();
        self.zone_begin("Transforms");
        crate::propagate_transforms(&mut self.world);
        self.zone_end();
        if playing {
            self.designer_saves.tick(preview_dt);
            self.script_behavior_update(preview_dt);
        }

        self.sync_vertex_paint();
        self.zone_begin("Game render hook");
        {
            let mut ctx = EngineContext::new(
                &self.time,
                &self.config,
                &mut self.world,
                self.physics.as_mut().unwrap(),
                self.audio.as_mut().unwrap(),
                &mut self.jobs,
                &mut self.navigation_editor,
                self.render_ctx.as_ref(),
                self.renderer.as_mut(),
                &mut self.selection.primary,
                self.ui_manager.as_mut().unwrap(),
                crate::camera_speed_from_normalized(self.camera_speed_norm),
                self.simulation_clock,
                &mut self.scripts,
            );
            self.game.on_render(&mut ctx);

            if ctx.should_exit && self.may_quit() {
                self.initiate_shutdown(event_loop);
                return;
            }
        }

        self.zone_end();
        frame_timings[2] = frame_body_started.elapsed().as_secs_f64() * 1000.0;
        self.zone_begin("World partition & terrain");
        // `on_render` is where a game publishes its active editor/player view
        // through `renderer.set_view`. Stream from that same-frame position,
        // not from a stale ECS settings transform or last frame's renderer.
        self.update_world_partition();
        self.update_cell_streaming();

        // The active camera is the listener. Reconcile authored emitters only
        // after `on_render` publishes that same-frame view.
        if self.play_session_active
            && let (Some(audio), Some(renderer)) = (self.audio.as_mut(), self.renderer.as_ref())
        {
            let (_, orientation, _) = renderer
                .view_matrix
                .inverse()
                .to_scale_rotation_translation();
            self.audio_scene.update(
                &self.world,
                self.asset_gate.published(),
                audio,
                renderer.camera_pos,
                orientation,
                dt,
            );
        }

        // ── Particle simulation (Phase 11.5J) ────────────────────────────────
        {
            let frame = self.time.frame_count();
            let particle_dt =
                crate::particle::simulation_delta(&self.simulation_clock, self.stepping_now, dt);
            let sprite_entities: Vec<_> = self
                .world
                .entities_with::<crate::ParticleEmitter>()
                .filter_map(|e| {
                    self.world
                        .get::<crate::ParticleEmitter>(e)
                        .map(|p| (e, p.texture))
                })
                .collect();
            self.queue_texture_ids(
                &sprite_entities
                    .iter()
                    .map(|(_, texture)| *texture)
                    .collect::<Vec<_>>(),
            );
            for (entity, texture) in sprite_entities {
                let slot = self.material_textures.get(&texture).copied().unwrap_or(-1);
                let status = if texture == somnium_asset::database::AssetId::NONE {
                    "Soft round particle"
                } else if slot >= 0 {
                    "Ready"
                } else if self.material_texture_jobs.contains_key(&texture) {
                    "Loading texture"
                } else {
                    "Texture unavailable; check Content and Output Log"
                };
                if let Some(emitter) = self.world.get_mut::<crate::ParticleEmitter>(entity) {
                    emitter.texture_slot = slot;
                    if emitter.texture_status != status {
                        emitter.texture_status = status.into();
                    }
                }
            }
            let reflection = self.renderer.as_ref().and_then(|renderer| {
                crate::staged_mirror::active(
                    &self.world,
                    renderer.camera_pos,
                    renderer.proj_matrix * renderer.view_matrix,
                )
                .map(|mirror| mirror.reflection)
            });
            let gpu_particles = crate::particle::simulate_particles_reflected(
                &mut self.world,
                particle_dt,
                frame,
                reflection,
            );
            if let Some(r) = &mut self.renderer {
                r.set_particles(gpu_particles);
            }
        }

        // ── Terrain editing + submission (Phase 14) ──────────────────────────
        self.apply_terrain_restores();
        if self.play_session_active {
            self.gizmo_drag = None;
            self.terrain_stroke = None;
            self.foliage_painting = false;
            if let Some(r) = &mut self.renderer {
                for terrain in &mut r.terrains {
                    terrain.brush_cursor = [0.0; 4];
                }
            }
        } else {
            self.update_terrain_editing(dt);
        }
        self.update_vertex_paint_cursor();
        self.zone_end();
        if let Some(r) = &mut self.renderer {
            r.profiler.cpu_begin("Scene submit");
        }
        self.submit_terrains();
        self.submit_foliage();
        self.submit_decals();
        self.sync_terrain_colliders();
        if let Some(r) = &mut self.renderer {
            {
                r.profiler.cpu_end();
            }
        }

        self.zone_begin("Editor gizmos");
        // The gizmo follows the entity, not the last selection event. After
        // the game layer has propagated transforms, so a child is anchored
        // where it is drawn rather than where its parent's origin is.
        self.refresh_gizmo_anchor();

        // ── Light gizmos (Phase 13E) ─────────────────────────────────────────
        if !self.play_session_active {
            self.submit_light_gizmos();
            self.submit_audio_gizmos();
            self.submit_spline_gizmos();
        }
        self.update_editor_highlight();
        self.submit_viewport_icons();

        self.zone_end();
        // ── Day cycle (CONTROL-L), then post-processing (Phase 15A1) ─────────
        if let Some(r) = &mut self.renderer {
            r.profiler.cpu_begin("Environment");
        }
        self.apply_time_of_day(dt);
        self.apply_sky(dt);
        self.apply_weather(dt);
        self.publish_time_of_day();
        self.apply_post_process();
        self.apply_camera_settings();
        if let Some(r) = &mut self.renderer {
            {
                r.profiler.cpu_end();
            }
        }

        // MORROWIND-J step 2. Acquired before the editor's encoder exists,
        // because the scene is recorded straight into it rather than into the
        // editor's swapchain. Held across the whole frame and handed to the
        // window it came from below, which draws the context bar over it and
        // presents it.
        // The Material panel's live preview, drawn by the renderer with the scene.
        self.drive_material_preview();
        let scene_frame = self.acquire_floating_viewport();
        let scene_target = scene_frame
            .as_ref()
            .map(|frame| somnium_renderer::SceneTarget {
                view: &frame.view,
                size: frame.size,
            });

        if let (Some(r), Some(c), Some(ui), Some(window)) = (
            &mut self.renderer,
            &self.render_ctx,
            &mut self.ui_manager,
            &self.window,
        ) {
            r.set_editor_overlays_enabled(!self.play_session_active);
            r.time = self.simulation_clock.elapsed_seconds;

            // MORROWIND-J step 3. After the game has set its camera and before
            // the frame is recorded, because the tiles are the editor's and the
            // camera is the game's, and this is the one place that holds both.
            //
            // Single stays *empty* rather than becoming a one-element list: an
            // empty list is the path the renderer took before views existed,
            // and a one-viewport editor should not be paying for a blit to
            // prove a feature it is not using.
            let layout = ui.viewport_layout();
            // The whole of the redirected surface, not a rectangle of this
            // window's. `viewport_physical_rect` reports the *other* window
            // once the viewport is floated, so tiling against it would put four
            // views wherever those numbers happen to land in this swapchain.
            if layout == somnium_ui::viewport_layout::ViewportLayout::Single
                || self.play_session_active
                || scene_target.is_some()
            {
                r.set_scene_views(&[]);
            } else {
                let scale = window.scale_factor() as f32;
                let tiles = layout.tiles(ui.viewport_physical_rect(scale));
                let views = somnium_renderer::view::standard_views(&tiles, r.primary_scene_view());
                r.set_scene_views(&views);
            }
            // MORROWIND-E2. `self.game` is a disjoint field from the four
            // borrowed above, so the game can be handed to the renderer as a
            // callback without any of this becoming a `RefCell`.
            let mut adapter = GameUiAdapter {
                game: self.game.as_mut(),
            };
            r.render_with_game_ui(c, ui, window, Some(&mut adapter), scene_target);
        }

        // MORROWIND-J step 2. After the editor's own frame, and on the same
        // device: each floating window submits its own encoder, so a slow one
        // costs its own frame rather than the editor's.
        self.render_floating(scene_frame);

        // ── Accessibility preferences (MORROWIND-I) ──────────────────────────
        //
        // The platform first, the preference over it. Applied every frame
        // rather than on change because `set_a11y_settings` is two stores and a
        // bool compare, and a change-detection path would be more code than the
        // thing it avoids.
        if let Some(ui) = self.ui_manager.as_mut() {
            let editor = self.settings.editor();
            let platform = somnium_ui::A11ySettings::from_platform();
            let wanted = somnium_ui::A11ySettings {
                reduced_motion: platform.reduced_motion || editor.reduced_motion,
                high_contrast: platform.high_contrast || editor.high_contrast,
            };
            if ui.a11y_settings() != wanted {
                ui.set_a11y_settings(wanted);
            }
        }

        // ── Accessibility tree (MORROWIND-I) ─────────────────────────────────
        //
        // After the render call, because that is what ran layout: a tree
        // published before layout carries last frame's bounds, and a reader
        // pointing one frame behind is a reader pointing at the wrong control
        // during exactly the interactions that move things.
        //
        // Gated on `is_active`, so a run with no screen reader attached — which
        // is almost every run — pays one lock acquisition per frame and does
        // not walk the widget tree at all.
        if let Some(a11y) = self.a11y.as_mut() {
            if a11y.is_active() {
                if let Some(ui) = self.ui_manager.as_ref() {
                    a11y.publish(ui.a11y_tree());
                }
            }
        }

        // ── Drain editor events and apply to ECS ──────────────────────────────
        {
            let mut events: Vec<EditorEvent> = Vec::new();
            if let Some(ui) = &mut self.ui_manager {
                while let Some(ev) = ui.poll_editor_event() {
                    events.push(ev);
                }
            }
            for ev in events {
                self.handle_editor_event(ev);
            }
            // Serviced here rather than in the handler: a window needs the
            // event loop, and this is the first point after the drain that has
            // one.
            for (kind, at) in std::mem::take(&mut self.pending_float) {
                self.float_panel(event_loop, kind, at);
            }
            if let Some(result) = self.pending_map_load.take() {
                let mut ctx = EngineContext::new(
                    &self.time,
                    &self.config,
                    &mut self.world,
                    self.physics.as_mut().unwrap(),
                    self.audio.as_mut().unwrap(),
                    &mut self.jobs,
                    &mut self.navigation_editor,
                    self.render_ctx.as_ref(),
                    self.renderer.as_mut(),
                    &mut self.selection.primary,
                    self.ui_manager.as_mut().unwrap(),
                    crate::camera_speed_from_normalized(self.camera_speed_norm),
                    self.simulation_clock,
                    &mut self.scripts,
                );
                self.game.on_map_loaded(&mut ctx, &result);
            }
        }
        if std::mem::take(&mut self.ui_wants_exit) && self.may_quit() {
            self.initiate_shutdown(event_loop);
            return;
        }

        frame_timings[3] = frame_body_started.elapsed().as_secs_f64() * 1000.0;
        self.zone_begin("Authoring (MCP)");
        self.poll_authoring();
        self.zone_end();

        frame_timings[4] = frame_body_started.elapsed().as_secs_f64() * 1000.0;
        // ── Forward log entries to the output log panel ───────────────────────
        {
            let mut entries: Vec<String> = Vec::new();
            if let Some(rx) = &self.log_rx {
                while let Ok(entry) = rx.try_recv() {
                    entries.push(format!("[{}] {}", entry.level, entry.message));
                }
            }
            if let Some(ui) = &mut self.ui_manager {
                for entry in &entries {
                    ui.append_log(entry);
                }
            }
        }

        frame_timings[5] = frame_body_started.elapsed().as_secs_f64() * 1000.0;
        // A frame over a quarter second is a stall someone will feel (a load, a shader compile): say where it went.
        if frame_timings[5] > 250.0 {
            let t = frame_timings;
            info!(ms = t[5] as u32, simulation = t[0] as u32, panels = (t[1] - t[0]) as u32, game = (t[2] - t[1]) as u32,
                render = (t[3] - t[2]) as u32, authoring = (t[4] - t[3]) as u32, "long frame");
        }
        self.authoring_frame_timings = frame_timings;
        // PORTAL-0-B: before the limiter, so this is engine work and not sleep.
        if let Some(r) = &mut self.renderer {
            r.profiler.frame_cpu_ms = frame_body_started.elapsed().as_secs_f32() * 1000.0;
            // Waits on the GPU and vsync sit inside the render stage; the
            // present half is last frame's, which is close enough for a mean.
            let wait_ms = r.profiler.surface_acquire_ms + r.profiler.submit_present_ms;
            if let Some(report) = self.cpu_watchdog.frame(dt * 1000.0, frame_timings, wait_ms) {
                warn!("{report}");
            }
        }

        // The editor's Display preferences, when they change (and once at start). A standalone player's game owns
        // its own display settings. Before the game's request below, so one made this frame still wins.
        if !self.config.player_mode && self.render_ctx.is_some() {
            let editor = self.settings.editor();
            let wanted = (editor.vsync, editor.frame_cap, editor.frame_generation, editor.graphics_tier);
            if self.display_applied != Some(wanted) {
                let (vsync, cap, frame_generation, tier) = wanted;
                self.time.set_target_fps((cap > 0).then_some(cap));
                if let Some(render_ctx) = self.render_ctx.as_mut() {
                    render_ctx.set_vsync(vsync);
                }
                if let Some(r) = self.renderer.as_mut() {
                    r.set_frame_generation(frame_generation);
                    // `SOMNIUM_GRAPHICS` (a timing run's tier) stays as asked.
                    if std::env::var_os("SOMNIUM_GRAPHICS").is_none() {
                        use somnium_renderer::quality::GraphicsPreset;
                        r.set_graphics_preset(GraphicsPreset::ALL[(tier as usize).min(GraphicsPreset::ALL.len() - 1)]);
                    }
                }
                self.display_applied = Some(wanted);
            }
            // The camera's speed at start, and again whenever the preference changes; the slider follows.
            let speed = editor.camera_speed;
            if self.camera_speed_applied != Some(speed) {
                self.camera_speed_applied = Some(speed);
                self.camera_speed_norm = crate::normalized_from_camera_speed(speed);
                if let Some(ui) = &mut self.ui_manager {
                    ui.update_camera_speed(self.camera_speed_norm, crate::camera_speed_from_normalized(self.camera_speed_norm));
                }
            }
            somnium_ui::widgets::toast::set_lifetime(editor.notification_seconds);
        }
        // Frame pacing asked for by the game's options (vsync, a cap or none): applied between frames.
        if let Some(pacing) = crate::time::take_frame_pacing_request() {
            // `SOMNIUM_FRAME_CAP=60` (0 uncapped) and `SOMNIUM_VSYNC=0/1` override a game's choice, for pacing runs.
            let cap = std::env::var("SOMNIUM_FRAME_CAP").ok().and_then(|v| v.parse::<u32>().ok())
                .map_or(pacing.cap, |c| (c > 0).then_some(c));
            let vsync = std::env::var("SOMNIUM_VSYNC").map_or(pacing.vsync, |v| v != "0");
            self.time.set_target_fps(cap);
            if let Some(render_ctx) = self.render_ctx.as_mut() {
                render_ctx.set_vsync(vsync);
            }
        }
        // The window's mode and size asked for by the game's options: a shipped player's only (the editor keeps its
        // own window, and its immersive view stays borderless).
        if let Some(display) = somnium_ui::take_window_display_request()
            && self.config.player_mode
            && let Some(ui) = &mut self.ui_manager
        {
            ui.set_player_display(display);
        }
        self.movie_frame();
        self.time.wait_for_frame_budget();

        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if self.state != LifecycleState::ShuttingDown {
            warn!("Engine exiting without explicit shutdown — calling on_shutdown");
            self.game.on_shutdown();
        }
        self.state = LifecycleState::ShuttingDown;
        info!(
            frames = self.time.frame_count(),
            elapsed = ?self.time.elapsed(),
            "Somnium Engine exiting"
        );
    }
}

impl<G: GameApp> Engine<G> {
    /// Attach the selected material document as a transient ECS component so
    /// generated Details and `SetFieldCmd` can edit it without a bespoke path.
    fn inspect_material_asset(&mut self, path: std::path::PathBuf) {
        let Ok(path) = path.canonicalize() else {
            return;
        };
        let Ok(root) = self.config.content_root.canonicalize() else {
            return;
        };
        let Ok(relative) = path.strip_prefix(&root) else {
            return;
        };
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("sommat"))
        {
            return;
        }
        let id = somnium_asset::database::AssetId::from_relative_path(relative);
        if !self.material_documents.contains_key(&id) {
            match somnium_asset::material::load_material(&path) {
                Ok(asset) => {
                    self.material_documents.insert(
                        id,
                        MaterialDocument {
                            path: path.clone(),
                            asset,
                            dirty: false,
                        },
                    );
                }
                Err(error) => {
                    self.report_content_error(&path, &error);
                    return;
                }
            }
        }
        let entity = self
            .material_sessions
            .iter()
            .find_map(|(entity, (asset, _))| {
                (*asset == id && self.world.get::<crate::AssetEditSession>(*entity).is_some())
                    .then_some(*entity)
            })
            .unwrap_or_else(|| {
                let asset = self.material_documents[&id].asset.clone();
                let entity = self.world.spawn((crate::AssetEditSession, asset.clone()));
                self.material_sessions.insert(entity, (id, asset));
                entity
            });
        self.material_asset_target = Some((id, entity));
        self.queue_material_textures(id);
        self.ensure_material_runtime(id);
    }

    fn ensure_material_session(&mut self) {
        let Some(entity) = self.selection.primary else {
            return;
        };
        let Some(component) = self.world.get::<MaterialComponent>(entity).copied() else {
            return;
        };
        if component.asset == somnium_asset::database::AssetId::NONE {
            self.material_sessions.remove(&entity);
            let _ = self
                .world
                .remove_component::<somnium_asset::material::MaterialAsset>(entity);
            return;
        }

        if !self.load_material_document(component.asset) {
            return;
        }

        let needs_session = self
            .material_sessions
            .get(&entity)
            .is_none_or(|(asset, _)| *asset != component.asset)
            || self
                .world
                .get::<somnium_asset::material::MaterialAsset>(entity)
                .is_none();
        if needs_session {
            let asset = self.material_documents[&component.asset].asset.clone();
            if let Some(existing) = self
                .world
                .get_mut::<somnium_asset::material::MaterialAsset>(entity)
            {
                *existing = asset.clone();
            } else if let Err(error) = self.world.insert_component(entity, asset.clone()) {
                warn!(%error, "could not attach material edit session");
                return;
            }
            self.material_sessions
                .insert(entity, (component.asset, asset));
        }

        self.queue_material_textures(component.asset);
        self.ensure_material_runtime(component.asset);
    }

    fn queue_material_textures(&mut self, asset_id: somnium_asset::database::AssetId) {
        let Some(document) = self.material_documents.get(&asset_id) else {
            return;
        };
        let slots = [
            document.asset.albedo_map,
            document.asset.normal_map,
            document.asset.metallic_roughness_map,
            document.asset.occlusion_map,
            document.asset.emissive_map,
            document.asset.height_map,
        ];
        self.queue_texture_ids(&slots);
    }

    fn queue_texture_ids(&mut self, slots: &[somnium_asset::database::AssetId]) {
        for &texture_id in slots {
            if texture_id == somnium_asset::database::AssetId::NONE
                || self.material_textures.contains_key(&texture_id)
                || self.material_texture_jobs.contains_key(&texture_id)
            {
                continue;
            }
            let record = self
                .asset_gate
                .published()
                .and_then(|snapshot| snapshot.get(texture_id))
                .cloned();
            let Some(record) = record else {
                continue;
            };
            if record.kind != somnium_asset::database::AssetKind::Texture {
                continue;
            }
            if self.material_texture_failures.get(&texture_id).is_some_and(
                |(bytes, modified, retry_at)| {
                    *bytes == record.metadata.bytes
                        && *modified == record.metadata.modified_unix_ms
                        && std::time::Instant::now() < *retry_at
                },
            ) {
                continue;
            }
            self.material_texture_failures.remove(&texture_id);
            let path = record.absolute_path;
            match self
                .jobs
                .submit("Material texture", JobPriority::Visible, move |ctx| {
                    ctx.check_cancelled()
                        .map_err(|error| format!("{error:?}"))?;
                    let texture = somnium_asset::material::load_material_texture(path)?;
                    ctx.set_progress(1.0);
                    Ok(texture)
                }) {
                Ok(job) => {
                    self.material_texture_jobs.insert(texture_id, job);
                }
                Err(error) => warn!(?error, "material texture queue is full"),
            }
        }
    }

    fn refresh_material_gpu(&mut self, asset_id: somnium_asset::database::AssetId) {
        let (Some(document), Some(runtime_id)) = (
            self.material_documents.get(&asset_id),
            self.material_runtime.get(&asset_id).copied(),
        ) else {
            return;
        };
        let gpu =
            somnium_renderer::material::pool::GpuMaterial::from_asset(&document.asset, |texture| {
                self.material_textures.get(&texture).copied().unwrap_or(-1)
            });
        if let (Some(renderer), Some(ctx)) = (self.renderer.as_mut(), self.render_ctx.as_ref()) {
            renderer
                .materials_pool
                .set_material(&ctx.queue, runtime_id, gpu);
            renderer.set_material_double_sided(runtime_id, document.asset.double_sided);
            renderer.set_material_blend(
                runtime_id,
                document.asset.alpha_mode == somnium_asset::AlphaMode::Blend,
            );
        }
    }

    fn ensure_material_runtime(&mut self, asset_id: somnium_asset::database::AssetId) {
        let Some(runtime_id) = self.resolve_material_runtime(asset_id) else {
            return;
        };
        let entities: Vec<_> = self.world.entities().collect();
        for entity in entities {
            if let Some(material) = self.world.get_mut::<MaterialComponent>(entity)
                && material.asset == asset_id
            {
                material.runtime_id = runtime_id;
            }
        }
    }

    /// The renderer slot for an authored material, allocated on first use.
    fn resolve_material_runtime(
        &mut self,
        asset_id: somnium_asset::database::AssetId,
    ) -> Option<u32> {
        let document = self.material_documents.get(&asset_id)?;
        let renderer = self.renderer.as_mut()?;
        let ctx = self.render_ctx.as_ref()?;
        let runtime_id = if let Some(runtime_id) = self.material_runtime.get(&asset_id).copied() {
            runtime_id
        } else {
            let gpu = somnium_renderer::material::pool::GpuMaterial::from_asset(
                &document.asset,
                |texture| self.material_textures.get(&texture).copied().unwrap_or(-1),
            );
            let runtime_id = renderer.materials_pool.add_material(&ctx.queue, gpu);
            renderer.set_material_double_sided(runtime_id, document.asset.double_sided);
            renderer.set_material_blend(
                runtime_id,
                document.asset.alpha_mode == somnium_asset::AlphaMode::Blend,
            );
            self.material_runtime.insert(asset_id, runtime_id);
            runtime_id
        };
        Some(runtime_id)
    }

    /// Detect reflected edits (including undo/redo), update the shared runtime
    /// slot once, and mirror the same asset value into every open session.
    fn sync_material_sessions(&mut self) {
        let changes: Vec<_> = self
            .material_sessions
            .iter()
            .filter_map(|(entity, (asset_id, observed))| {
                let current = self
                    .world
                    .get::<somnium_asset::material::MaterialAsset>(*entity)?;
                (current != observed).then(|| (*asset_id, current.clone()))
            })
            .collect();

        for (asset_id, current) in changes {
            let live_preview = somnium_asset::preview::render_material_sphere(&current);
            let live_path = self
                .material_documents
                .get(&asset_id)
                .map(|document| document.path.clone());
            if let Some(document) = self.material_documents.get_mut(&asset_id) {
                document.asset = current.clone();
                document.dirty = true;
            }
            for (entity, (session_asset, observed)) in &mut self.material_sessions {
                if *session_asset == asset_id {
                    if let Some(open) = self
                        .world
                        .get_mut::<somnium_asset::material::MaterialAsset>(*entity)
                    {
                        *open = current.clone();
                    }
                    *observed = current.clone();
                }
            }
            self.queue_material_textures(asset_id);
            self.refresh_material_gpu(asset_id);
            if let (Some(path), Some(ui)) = (live_path, self.ui_manager.as_mut()) {
                ui.invalidate_thumbnail(&path);
                let _ = ui.deliver_thumbnail(&path, &live_preview);
            }
        }
    }

    /// Persist dirty material documents and refresh both the embedded header
    /// preview and live thumbnail cell. Scene save is the asset save boundary.
    fn flush_material_assets(&mut self) {
        self.sync_material_sessions();
        let dirty: Vec<_> = self
            .material_documents
            .iter()
            .filter(|(_, document)| document.dirty)
            .map(|(id, document)| (*id, document.path.clone()))
            .collect();
        for (asset_id, path) in dirty {
            let Some(document) = self.material_documents.get_mut(&asset_id) else {
                continue;
            };
            let preview = somnium_asset::preview::render_material_sphere(&document.asset);
            match somnium_asset::material::save_material(&path, &mut document.asset, &preview) {
                Ok(()) => {
                    document.dirty = false;
                    if let Some(ui) = self.ui_manager.as_mut() {
                        ui.invalidate_thumbnail(&path);
                        let _ = ui.deliver_thumbnail(&path, &preview);
                    }
                    self.next_asset_scan = std::time::Instant::now();
                    self.asset_scan_stamp = None;
                }
                Err(error) => self.report_content_error(&path, &error),
            }
        }
    }

    /// Poll immutable asset scans and worker previews without doing file IO in
    /// the frame loop. A periodic 350 ms scan is the portable watcher fallback;
    /// the two-sample gate debounces partial external writes.
    /// Poll for edited shader files and toast the result (MORROWIND-C).
    ///
    /// Throttled to four times a second. A shader edit is a human action and a
    /// quarter-second is imperceptible against the time it takes to alt-tab;
    /// polling fifty-odd modification times every frame would be a cost paid
    /// 240 times per second for a benefit nobody could see.
    ///
    /// Release builds return immediately — `Shaders::poll_reload` is a no-op
    /// there, and a shipped build needs no `.wgsl` files on disk at all.
    fn pump_shader_reload(&mut self) {
        if !cfg!(debug_assertions) {
            return;
        }
        // A timed or automated run must be able to pin the compiled shaders
        // even while another author edits files in the shared checkout.
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ENABLED.get_or_init(|| {
            std::env::var("SOMNIUM_SHADER_HOT_RELOAD").as_deref() != Ok("0")
        }) {
            return;
        }
        const INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);
        let now = std::time::Instant::now();
        if now.duration_since(self.last_shader_poll) < INTERVAL {
            return;
        }
        self.last_shader_poll = now;

        let (Some(renderer), Some(ctx)) = (self.renderer.as_mut(), self.render_ctx.as_ref()) else {
            return;
        };
        // A toast, not a log line: the whole point of hot reload is that the
        // author is looking at the viewport, not at a terminal. A failed edit
        // that only writes to stderr is indistinguishable from an edit that
        // did nothing.
        if let Some(message) = renderer.reload_shaders(ctx)
            && let Some(ui) = self.ui_manager.as_mut()
        {
            ui.push_toast(&message);
        }
    }

    /// Apply finished background work and collect its telemetry. Once a frame.
    ///
    /// MORROWIND-B, Seam 1's third property: the worker produces data, the main
    /// thread installs it, and the installation is budgeted. Two milliseconds
    /// out of a 16.6 ms frame is the starting number — enough to install a
    /// handful of decodes, small enough that a burst of sixty cannot become a
    /// hitch. `drain_completions` returning with work outstanding is the
    /// mechanism working, not a fault, and the remainder lands next frame.
    fn pump_jobs(&mut self) {
        const COMPLETION_BUDGET: std::time::Duration = std::time::Duration::from_millis(2);
        self.jobs.drain_completions(COMPLETION_BUDGET);
        let (zones, dropped) = self.jobs.take_zones();
        if !zones.is_empty() {
            self.job_profile = crate::jobs::profile_rows(&zones);
            self.job_zones_dropped = dropped;
        }
    }

    fn update_asset_pipeline(&mut self) {
        let finished_material_textures: Vec<_> = self
            .material_texture_jobs
            .iter()
            .filter_map(|(asset, job)| job.try_take().map(|result| (*asset, result)))
            .collect();
        for (texture_id, result) in finished_material_textures {
            self.material_texture_jobs.remove(&texture_id);
            match result {
                Ok(texture) => {
                    // Colour maps decode as sRGB; any other slot keeps the bytes linear.
                    let colour = self.material_documents.values().any(|document| {
                        document.asset.albedo_map == texture_id
                            || document.asset.emissive_map == texture_id
                    });
                    if let (Some(renderer), Some(ctx)) =
                        (self.renderer.as_mut(), self.render_ctx.as_ref())
                    {
                        let slot = renderer.upload_material_texture(
                            ctx,
                            &texture.data,
                            texture.width,
                            texture.height,
                            colour,
                        );
                        self.material_textures.insert(texture_id, slot);
                    }
                    let affected: Vec<_> = self
                        .material_documents
                        .iter()
                        .filter(|(_, document)| {
                            let material = &document.asset;
                            [
                                material.albedo_map,
                                material.normal_map,
                                material.metallic_roughness_map,
                                material.occlusion_map,
                                material.emissive_map,
                                material.height_map,
                            ]
                            .contains(&texture_id)
                        })
                        .map(|(asset, _)| *asset)
                        .collect();
                    for asset in affected {
                        self.refresh_material_gpu(asset);
                    }
                }
                Err(error) => {
                    if let Some(record) = self
                        .asset_gate
                        .published()
                        .and_then(|snapshot| snapshot.get(texture_id))
                    {
                        self.material_texture_failures.insert(
                            texture_id,
                            (
                                record.metadata.bytes,
                                record.metadata.modified_unix_ms,
                                std::time::Instant::now() + std::time::Duration::from_secs(5),
                            ),
                        );
                    }
                    warn!(?error, "material texture decode failed; retry delayed");
                }
            }
        }

        let completed_scan = self.asset_scan.as_ref().and_then(JobHandle::try_take);
        if let Some(result) = completed_scan {
            self.asset_scan = None;
            match result {
                Ok((snapshot, index)) => {
                    if let Some(published) = self.asset_gate.stage(snapshot) {
                        if let Some(ui) = self.ui_manager.as_mut() {
                            ui.set_asset_snapshot(published);
                            ui.set_dependency_index(index);
                        }
                    }
                }
                Err(error) => warn!(?error, "asset inventory scan failed"),
            }
        }

        let now = std::time::Instant::now();
        // The poll is 350 ms, and it used to submit a scan on every tick
        // whether or not anything on disk had moved. Three background jobs a
        // second is invisible on the CPU and very visible in the chrome: the
        // status bar's Cancel chip blinked on and off at ~3 Hz, the status text
        // was overwritten with "Asset inventory — 0%" and never restored, and
        // the Jobs panel tore down and rebuilt its rows each cycle because the
        // job id changes every time.
        //
        // A cheap stamp over the content root's directory mtimes settles that:
        // an idle project scans once and then stops. Every explicit
        // invalidation point already sets `next_asset_scan = now`, and those
        // now clear the stamp too, so an edit the stamp cannot see still
        // rescans immediately.
        // A guard, not an early return: everything below this block —
        // thumbnail requests, preview jobs, external imports — has to keep
        // running on a frame where the inventory has nothing to do.
        let due = self.asset_scan.is_none() && now >= self.next_asset_scan;
        // A packed copy does not change under it, and its content is in pack files with no folders to walk:
        // one fixed stamp lists it once, and again only where something here clears the stamp. A player run on
        // loose files (Play From Start, --standalone) keeps the full scan and still sees a file change while it runs.
        let packed = self.config.player_mode && somnium_vfs::mounted();
        let changed = due && {
            let stamp = if packed { (0, 0) } else { content_root_stamp(&self.config.content_root) };
            let moved = self.asset_scan_stamp != Some(stamp);
            self.asset_scan_stamp = Some(stamp);
            self.next_asset_scan = now + std::time::Duration::from_millis(350);
            moved
        };
        if changed {
            let root = self.config.content_root.clone();
            match self
                .jobs
                .submit("Asset inventory", JobPriority::Background, move |ctx| {
                    ctx.check_cancelled()
                        .map_err(|error| format!("{error:?}"))?;
                    if packed {
                        // What is there and where, with nothing hashed or parsed. The dependency index is the
                        // editor's, so a packed copy's is empty.
                        let snapshot = somnium_asset::database::AssetDb::scan_player(root)?;
                        return Ok((snapshot, somnium_asset::depend::DependencyIndex::default()));
                    }
                    let snapshot = somnium_asset::database::AssetDb::scan(root)?;
                    ctx.set_progress(0.8);
                    // On the job, not on the frame: this opens every scene,
                    // prefab, material and document in the project.
                    let index = somnium_asset::depend::DependencyIndex::build(&snapshot);
                    ctx.set_progress(1.0);
                    Ok((snapshot, index))
                }) {
                Ok(handle) => self.asset_scan = Some(handle),
                Err(error) => warn!(?error, "asset scan queue is full"),
            }
        }

        let mut requests = std::mem::take(&mut self.deferred_previews);
        requests.extend(
            self.ui_manager
                .as_mut()
                .map(UiManager::take_thumbnail_requests)
                .unwrap_or_default(),
        );
        for request in requests {
            if self.preview_jobs.contains_key(&request.path) {
                continue;
            }
            // Until the first scan publishes, no path is known yet: failing now would leave the tile broken for
            // the whole session (a failed preview is never asked for again).
            if self.asset_gate.published().is_none() {
                self.deferred_previews.push(request);
                continue;
            }
            let record = self
                .asset_gate
                .published()
                .and_then(|snapshot| {
                    snapshot
                        .records()
                        .iter()
                        .find(|r| r.absolute_path == request.path)
                })
                .cloned();
            let Some(record) = record else {
                if let Some(ui) = self.ui_manager.as_mut() {
                    ui.fail_thumbnail(&request.path);
                }
                continue;
            };
            let cache_root = self.config.content_root.join(".somnium/thumbnails");
            let priority = if request.visible {
                JobPriority::Visible
            } else {
                JobPriority::Background
            };
            let key = request.path.clone();
            // A material whose base colour is a texture: find the texture's file here, where asset ids are known, so
            // the worker can put it on the preview sphere.
            let albedo = (record.kind == somnium_asset::database::AssetKind::Material)
                .then(|| {
                    let material = somnium_asset::material::load_material(&record.absolute_path).ok()?;
                    let id = material.albedo_map;
                    (id != somnium_asset::database::AssetId::NONE)
                        .then(|| self.asset_gate.published())
                        .flatten()?
                        .records()
                        .iter()
                        .find(|r| r.id == id)
                        .map(|r| r.absolute_path.clone())
                })
                .flatten();
            // MORROWIND-B, the deadline's first real customer.
            //
            // An off-screen preview is speculative prefetch: the drawer might
            // scroll to it, and might not. One that is still queued five
            // seconds after it was asked for is almost certainly for a tile
            // nobody is looking at any more, and running it makes the queue
            // *further* behind for the tiles somebody is looking at. Dropping
            // it is what lets a fast scroll through a large folder settle.
            //
            // Visible previews get no deadline: somebody is waiting at a
            // spinner, and late is better than never. Cancellation, not
            // expiry, is the right tool when a visible tile scrolls away.
            const SPECULATIVE_PREVIEW_BUDGET: std::time::Duration =
                std::time::Duration::from_secs(5);
            let mut desc = crate::jobs::JobDesc::new("Asset preview").priority(priority);
            if !request.visible {
                desc = desc.within(SPECULATIVE_PREVIEW_BUDGET);
            }
            match self.jobs.submit_with(desc, move |ctx| {
                ctx.check_cancelled()
                    .map_err(|error| format!("{error:?}"))?;
                let result = match &albedo {
                    Some(texture) => somnium_asset::preview::prepare_material_preview(&record, &cache_root, texture)?,
                    None => somnium_asset::preview::prepare_preview(&record, &cache_root)?,
                };
                ctx.set_progress(1.0);
                Ok(result)
            }) {
                Ok(handle) => {
                    self.preview_jobs.insert(key, handle);
                }
                Err(error) => warn!(?error, "preview queue is full"),
            }
        }

        let finished: Vec<_> = self
            .preview_jobs
            .iter()
            .filter_map(|(path, handle)| handle.try_take().map(|result| (path.clone(), result)))
            .collect();
        for (path, result) in finished {
            self.preview_jobs.remove(&path);
            match result {
                Ok(Some(preview)) => self.preview_ready.push_back((path, preview.rgba)),
                Ok(None) | Err(_) => {
                    if let Some(ui) = self.ui_manager.as_mut() {
                        ui.fail_thumbnail(&path);
                    }
                }
            }
        }
        if let Some(ui) = self.ui_manager.as_mut() {
            ui.deliver_thumbnails_budgeted(
                &mut self.preview_ready,
                somnium_ui::thumbnail::DEFAULT_APPLY_BUDGET,
            );
        }

        let completed_import = self.import_job.as_ref().and_then(JobHandle::try_take);
        if let Some(result) = completed_import {
            self.import_job = None;
            match result {
                Ok((path, scene, materials, stamp)) => {
                    if self.authoring_import_may_publish() {
                        let before = self.world.entity_count();
                        self.finish_import_model(path, scene, materials, stamp);
                        self.authoring_import_finished(Ok(self
                            .world
                            .entity_count()
                            .saturating_sub(before)));
                    }
                }
                Err(error) => {
                    self.authoring_import_finished(Err(format!("{error:?}")));
                    warn!(?error, "model import failed");
                    if let Some(ui) = self.ui_manager.as_mut() {
                        ui.push_toast("Import failed — see the Output Log");
                    }
                }
            }
        }
        let completed_external = self
            .external_import_job
            .as_ref()
            .and_then(JobHandle::try_take);
        if let Some(result) = completed_external {
            self.external_import_job = None;
            match result {
                Ok(files) => {
                    let destinations = files
                        .into_iter()
                        .map(|(_, destination)| destination)
                        .collect();
                    self.undo_stack.push_silent(Box::new(
                        crate::editor_commands::FileImportCmd::new(destinations),
                    ));
                    self.next_asset_scan = std::time::Instant::now();
                    self.asset_scan_stamp = None;
                    if let Some(ui) = self.ui_manager.as_mut() {
                        ui.push_toast("Files imported");
                    }
                }
                Err(error) => warn!(?error, "external file import failed"),
            }
        }
        let active = self.jobs.active();
        if let Some(ui) = self.ui_manager.as_mut() {
            // Housekeeping does not get the status bar. The chip is a
            // *cancellation* affordance for work a person started and might
            // want to stop; a background inventory sweep is neither, and
            // flashing it there taught people to ignore the one place an
            // import or a bake reports itself. The Jobs panel below still
            // lists everything, which is where CONTROL-I said it belonged.
            //
            // DOOM-H: the test used to be `priority != Background`, which only
            // worked while every continuous system sat at that class. Voxel
            // chunk meshing is `Visible` and correctly so, and it would have
            // parked "voxel.chunk_mesh — 0%" and a meaningless Cancel button on
            // the status line for as long as the camera kept moving.
            let status: Vec<_> = active
                .iter()
                .rev()
                .filter(|job| !job.housekeeping)
                .map(|job| somnium_ui::UiJobStatus {
                    id: job.id,
                    name: job.name,
                    progress: job.progress,
                })
                .collect();
            ui.update_jobs(&status);
            // CONTROL-I: the same jobs, in a panel rather than a chip, so a
            // cancelled or failed import is inspectable after the chip has
            // gone. `progress >= 1.0` reads as done; a failed job reports
            // itself rather than simply disappearing.
            ui.set_job_rows(
                active
                    .iter()
                    .rev()
                    .map(|job| {
                        (
                            job.id,
                            job.name.to_string(),
                            job.progress,
                            matches!(
                                job.status,
                                crate::jobs::JobStatus::Failed | crate::jobs::JobStatus::Cancelled
                            ),
                        )
                    })
                    .collect(),
            );
        }
        self.jobs.prune_finished();
    }

    /// Deliver an already-translated input event through the same game/script
    /// path whether it came from the ordinary window route or from an editor
    /// shortcut that deliberately preserves its physical key transition.
    fn forward_engine_event(&mut self, event_loop: &ActiveEventLoop, engine_event: EngineEvent) {
        let mut ctx = EngineContext::new(
            &self.time,
            &self.config,
            &mut self.world,
            self.physics.as_mut().unwrap(),
            self.audio.as_mut().unwrap(),
            &mut self.jobs,
            &mut self.navigation_editor,
            self.render_ctx.as_ref(),
            self.renderer.as_mut(),
            &mut self.selection.primary,
            self.ui_manager.as_mut().unwrap(),
            crate::camera_speed_from_normalized(self.camera_speed_norm),
            self.simulation_clock,
            &mut self.scripts,
        );
        self.game.on_event(&mut ctx, &engine_event);
        let speed_request = ctx.camera_speed_request;

        if ctx.should_exit && self.may_quit() {
            self.initiate_shutdown(event_loop);
            return;
        }

        if matches!(engine_event, EngineEvent::WindowCloseRequested) {
            self.floating_layout.flush(true);
            if self.may_quit() {
                self.initiate_shutdown(event_loop);
            }
        }

        // Phase 20B: apply a camera-speed change requested by game code
        // (RMB + wheel) and keep the toolbar slider in sync with it.
        if let Some(norm) = speed_request {
            self.camera_speed_norm = norm;
            let speed = crate::camera_speed_from_normalized(norm);
            if let Some(ui) = &mut self.ui_manager {
                ui.update_camera_speed(norm, speed);
            }
        }
    }

    /// Whether the editor may close now. With unsaved changes it asks "Save changes?" first and says no; the answer
    /// comes back as `EditorEvent::Quit`. A game run as a game, an automated capture run (`SOMNIUM_CAPTURE_QUIT`) and
    /// an answered question close at once.
    fn may_quit(&mut self) -> bool {
        if self.config.player_mode
            || self.quit_confirmed
            || !self.scene_dirty
            || std::env::var_os("SOMNIUM_CAPTURE_QUIT").is_some()
        {
            return true;
        }
        if self.ui_manager.is_none() {
            return true;
        }
        if self.play_session_active {
            // Back to the editor first, so the question is on screen.
            self.handle_editor_event(EditorEvent::StopSimulation);
        }
        if let Some(ui) = self.ui_manager.as_mut() {
            ui.set_scene_dirty(true);
            ui.prompt_unsaved_quit();
        }
        false
    }

    fn initiate_shutdown(&mut self, event_loop: &ActiveEventLoop) {
        if self.state == LifecycleState::ShuttingDown {
            return;
        }
        info!("Initiating engine shutdown");
        self.release_play_cursor();
        self.state = LifecycleState::ShuttingDown;
        self.game.on_shutdown();
        event_loop.exit();
    }

    // ── Phase 14: terrain editing helpers ────────────────────────────────────

    /// The selected entity's terrain component, if it has one.
    fn selected_terrain(&self) -> Option<TerrainComponent> {
        let entity = self.selection.primary?;
        self.world.get::<TerrainComponent>(entity).copied()
    }

    /// One water body descriptor, with a channel body given its centreline.
    ///
    /// `WaterComponent::descriptor` cannot do this on its own: the path lives
    /// on a *sibling* `SplineComponent`, and the component only sees itself.
    /// Running it every frame is what makes a river editable — see
    /// `landscape::channel_descriptor` for why that needs no dirty flag.
    fn water_descriptor(
        &self,
        entity: somnium_ecs::Entity,
        water: WaterComponent,
    ) -> somnium_renderer::water_body::WaterBodyDescriptor {
        if water.preset != somnium_renderer::water_body::WATER_PRESET_CHANNEL {
            return water.descriptor();
        }
        let Some(spline) = self.world.get::<crate::SplineComponent>(entity) else {
            return water.descriptor();
        };
        // Spline points are entity-local and the bake works in terrain-local
        // metres, so the entity transform is the bridge.
        //
        // That transform is terrain-local either way: the landscape preset
        // parents its water to the terrain, and `Create -> River` places its
        // body *at* the terrain's translation without parenting it. Both put
        // the entity in the same frame, which is the property this relies on
        // and the reason the create handler matches the transform rather than
        // leaving the body at the origin.
        let model = self
            .world
            .get::<Transform>(entity)
            .map_or(glam::Mat4::IDENTITY, Transform::to_matrix);
        crate::landscape::channel_descriptor(water, spline, model)
    }

    /// Flip one of TSUSHIMA's baked-map enables on the selected terrain.
    ///
    /// One helper and a field accessor rather than three near-identical event
    /// arms: the three differ only in which `bool` they reach, and writing that
    /// out three times is how the third one ends up missing the dirty flag the
    /// first two set.
    fn toggle_terrain_baked_map(
        &mut self,
        field: impl Fn(&mut somnium_renderer::terrain::TerrainData) -> &mut bool,
    ) {
        let Some(component) = self.selected_terrain() else {
            return;
        };
        let Some(terrain) = self
            .renderer
            .as_mut()
            .and_then(|renderer| renderer.terrain_mut(component.terrain_id))
        else {
            return;
        };
        let slot = field(terrain);
        *slot = !*slot;
    }

    /// Model matrix of the selected terrain entity.
    fn selected_terrain_model(&self) -> Option<glam::Mat4> {
        let entity = self.selection.primary?;
        self.world.get::<Transform>(entity).map(|t| t.to_matrix())
    }

    /// World-space cursor ray (origin, direction) from the camera through
    /// the current cursor position.
    /// CONTROL-O: the terrain's surface normal at a world position.
    ///
    /// Four vertical raycasts around the point, because the terrain exposes a
    /// raycast and not a normal query and adding one would mean deciding what
    /// a normal means at a chunk seam. Called **once**, when a decal is
    /// created — not from the per-frame drop probe, which stays a single ray.
    ///
    /// Falls back to straight up, which is the right answer for the common
    /// case and a harmless one for the rest: a decal can be rotated.
    fn terrain_normal_at(&mut self, position: glam::Vec3) -> glam::Vec3 {
        const STEP: f32 = 0.5;
        let sample = |engine: &mut Self, x: f32, z: f32| -> Option<f32> {
            let origin = glam::Vec3::new(x, position.y + 500.0, z);
            let terrains: Vec<_> = engine
                .world
                .entities()
                .filter_map(|entity| {
                    let component = engine.world.get::<TerrainComponent>(entity)?;
                    let model = engine
                        .world
                        .get::<Transform>(entity)
                        .map_or(glam::Mat4::IDENTITY, Transform::to_matrix);
                    Some((component.terrain_id, model))
                })
                .collect();
            let renderer = engine.renderer.as_mut()?;
            for (id, model) in terrains {
                let Some(terrain) = renderer.terrain_mut(id) else {
                    continue;
                };
                terrain.model = model;
                if let Some(hit) = terrain.raycast(origin, glam::Vec3::NEG_Y) {
                    return Some(hit.y);
                }
            }
            None
        };

        let (Some(east), Some(west), Some(north), Some(south)) = (
            sample(self, position.x + STEP, position.z),
            sample(self, position.x - STEP, position.z),
            sample(self, position.x, position.z + STEP),
            sample(self, position.x, position.z - STEP),
        ) else {
            return glam::Vec3::Y;
        };
        // Central differences. The cross product of the two tangents is the
        // normal; written out rather than crossed so the sign is visible.
        glam::Vec3::new(west - east, 2.0 * STEP, south - north).normalize_or(glam::Vec3::Y)
    }

    /// The renderer pool slot a material asset currently occupies, or zero.
    ///
    /// Zero is the default material, which is what a decal referencing an
    /// asset the pool has not loaded yet should show: a flat tint rather than
    /// whatever happened to be in slot `n`.
    fn material_runtime_id(&self, asset: somnium_asset::database::AssetId) -> u32 {
        self.world
            .entities()
            .filter_map(|entity| self.world.get::<MaterialComponent>(entity))
            .find(|component| component.asset == asset)
            .map_or(0, |component| component.runtime_id)
    }

    fn viewport_terrain_drop_hit(&mut self) -> Option<[f32; 3]> {
        let (origin, direction) = self.cursor_ray()?;
        let terrains: Vec<_> = self
            .world
            .entities()
            .filter_map(|entity| {
                let component = self.world.get::<TerrainComponent>(entity)?;
                let model = self
                    .world
                    .get::<Transform>(entity)
                    .map_or(glam::Mat4::IDENTITY, Transform::to_matrix);
                Some((component.terrain_id, model))
            })
            .collect();
        let renderer = self.renderer.as_mut()?;
        let mut nearest: Option<(f32, glam::Vec3)> = None;
        for (id, model) in terrains {
            let Some(terrain) = renderer.terrain_mut(id) else {
                continue;
            };
            terrain.model = model;
            let Some(hit) = terrain.raycast(origin, direction) else {
                continue;
            };
            let distance = origin.distance_squared(hit);
            if nearest.is_none_or(|(best, _)| distance < best) {
                nearest = Some((distance, hit));
            }
        }
        nearest.map(|(_, hit)| hit.to_array())
    }

    fn viewport_entity_drop_pick(&self) -> Option<somnium_ecs::Entity> {
        let (origin, direction) = self.cursor_ray()?;
        let renderer = self.renderer.as_ref()?;
        self.world
            .entities()
            .filter_map(|entity| {
                // Locked and hidden entities are deliberately unpickable: that is
                // what the two flags are for, and a drop that landed on an
                // invisible object would be the exact bug they prevent.
                let flags = self
                    .world
                    .get::<EditorFlags>(entity)
                    .copied()
                    .unwrap_or_default();
                if flags.locked || flags.hidden {
                    return None;
                }
                entity_ray_hit_distance(&self.world, renderer, entity, origin, direction)
                    .map(|distance| (distance, entity))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, entity)| entity)
    }

    /// The size, in physical pixels, of the surface the cursor is over.
    ///
    /// Read from the live surface configuration rather than from a cached
    /// `Resized`, because the cache was wrong in two ways at once and both
    /// were invisible until something aimed a ray. `window_event` drops every
    /// event that arrives before the lifecycle reaches `Running`, and on
    /// Windows the window's first `Resized` is one of them — so the cache kept
    /// the *requested* size for the whole session unless the user happened to
    /// drag the window edge. That requested size is also **logical**, while
    /// the surface and the cursor are both physical, so on any display with a
    /// scale factor other than 1.0 the two disagreed by the scale even after a
    /// resize did land.
    ///
    /// Everything that turns a cursor position into a world ray goes through
    /// here: the transform gizmo, the terrain and foliage brushes, the
    /// rubber band, the drop probe. All of them were aiming somewhere the user
    /// was not pointing.
    fn viewport_size(&self) -> (f32, f32) {
        self.render_ctx
            .as_ref()
            .map(|ctx| (ctx.config.width as f32, ctx.config.height as f32))
            .filter(|(w, h)| *w >= 1.0 && *h >= 1.0)
            .unwrap_or(self.viewport_size_hint)
    }

    fn cursor_ray(&self) -> Option<(glam::Vec3, glam::Vec3)> {
        let r = self.renderer.as_ref()?;
        let inv_vp = r.picking_view_proj().inverse();
        let (vw, vh) = self.viewport_size();
        let world_pt = ndc_to_world(self.cursor_pos.0, self.cursor_pos.1, vw, vh, &inv_vp);
        let dir = (world_pt - r.camera_pos).normalize_or_zero();
        (dir != glam::Vec3::ZERO).then_some((r.camera_pos, dir))
    }

    /// Put `path`'s asset into the first field of the selection that accepts
    /// its kind.
    ///
    /// The menu-and-keyboard route to where a drop lands. It exists because a
    /// drag is a gesture with a dozen ways to not quite happen — the pointer a
    /// few pixels off the row, a threshold not crossed, a window that lost
    /// focus mid-drag — and an author who cannot make the drag work needs a
    /// path that is a single click and cannot miss.
    ///
    /// The kind comes from the extension rather than from the asset database,
    /// so this works during the window after a file appears and before the
    /// scan that indexes it has finished.
    fn assign_asset_to_selection(&mut self, path: &std::path::Path) {
        use somnium_ecs::reflect::ReflectValue;

        let Some(entity) = self.selection.primary else {
            self.toast("Select something first — an asset has to be assigned to an entity");
            return;
        };
        let kind = somnium_asset::database::classify(path, false);
        // Ids are minted from the path *relative to the content root*, which
        // is the whole point of `AssetId`: the same file names the same asset
        // whatever the project happens to be checked out at.
        let relative = path.strip_prefix(&self.config.content_root).unwrap_or(path);
        let asset = somnium_asset::database::AssetId::from_relative_path(relative);
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();

        let target = asset_field_for(&self.type_registry, &self.world, entity, kind);

        let Some((component, field, component_name, field_name)) = target else {
            self.toast(&format!(
                "Nothing on this entity takes a {} asset",
                kind.label()
            ));
            return;
        };

        self.handle_editor_event(EditorEvent::SetComponentField {
            entity,
            component,
            field,
            value: ReflectValue::Asset(Some(somnium_ecs::reflect::AssetRef::from_raw(asset.raw()))),
            gesture: GestureId(u64::MAX - 2),
            live: false,
        });
        self.toast(&format!("{name} → {component_name} · {field_name}"));
    }

    /// Say something in the viewport, and in the log.
    ///
    /// Both, always: the log is the record and the toast is the one the author
    /// is actually looking at. Several routes had only the log, which is the
    /// same as saying nothing while someone is working in the viewport.
    fn toast(&mut self, message: &str) {
        info!("{message}");
        if let Some(ui) = self.ui_manager.as_mut() {
            ui.push_toast(message);
        }
    }

    /// Put the whole brush state in front of the author, in the viewport.
    ///
    /// It used to go to `info!`, which means the Output Log, which means a
    /// panel nobody has open while they are painting. The reported symptom was
    /// having to click and look to find out whether the brush was doing
    /// anything — a settings readout that lives somewhere else is the same as
    /// no readout.
    fn announce_brush(&mut self) {
        let brush = self.terrain_brush;
        let message = if brush.mode == BrushMode::Paint {
            format!(
                "{}  ·  layer {}  ·  {:.1} m  ·  strength {:.0}%  ·  {}",
                brush.mode.label(),
                brush.paint_layer,
                brush.radius,
                brush.strength * 100.0,
                brush.alpha.label(),
            )
        } else {
            format!(
                "{}  ·  {:.1} m  ·  strength {:.0}%  ·  {}",
                brush.mode.label(),
                brush.radius,
                brush.strength * 100.0,
                brush.alpha.label(),
            )
        };
        info!("{message}");
        if let Some(ui) = self.ui_manager.as_mut() {
            ui.push_toast(&message);
        }
    }

    /// Select a terrain brush tool by index (0-5 = `BrushMode` order) and
    /// activate terrain edit mode if a terrain is selected.
    fn set_terrain_tool(&mut self, tool: u8) {
        self.terrain_brush.mode = match tool {
            0 => BrushMode::Raise,
            1 => BrushMode::Lower,
            2 => BrushMode::Smooth,
            3 => BrushMode::Flatten,
            4 => BrushMode::Noise,
            _ => BrushMode::Paint,
        };
        self.foliage_paint_active = false;
        if self.selected_terrain().is_none() {
            // The reported symptom: clicking Raise with nothing selected
            // changed the mode, armed nothing, and said nothing, so the whole
            // toolbar read as decorative. A tool that cannot run has to say
            // why — silence is indistinguishable from a broken button.
            self.terrain_edit_active = false;
            let message = format!(
                "{} needs a terrain — select a Landscape in the Outliner first",
                self.terrain_brush.mode.label()
            );
            info!("{message}");
            if let Some(ui) = self.ui_manager.as_mut() {
                ui.push_toast(&message);
            }
            return;
        }
        self.terrain_edit_active = true;
        self.announce_brush();
    }

    /// Explain selection eligibility for both authoring panels and tool input.
    fn persona_target_reason(&self, foliage: bool) -> Option<&'static str> {
        let Some(entity) = self.selection.primary else {
            return Some("Select a Landscape in the Outliner.");
        };
        if self
            .world
            .get::<EditorFlags>(entity)
            .is_some_and(|flags| flags.locked || flags.hidden)
        {
            return Some("Unlock and show the selected Landscape before painting.");
        }
        let Some(terrain) = self.world.get::<TerrainComponent>(entity) else {
            return Some("Select a Landscape in the Outliner.");
        };
        if self
            .renderer
            .as_ref()
            .and_then(|r| r.terrain(terrain.terrain_id))
            .is_none()
            || self.selected_terrain_model().is_none()
        {
            return Some("The selected Landscape has no editable terrain surface.");
        }
        if foliage && self.world.get::<FoliageComponent>(entity).is_none() {
            return Some("Choose a Landscape with a Foliage component.");
        }
        None
    }
    fn persona_tool_context(&self) -> somnium_ui::editor::tool_context::ToolContext {
        use somnium_ui::editor::tool_context::{ToolContext, ToolMode};
        let brush = self.vertex_paint_brush;
        ToolContext {
            material_preview: self.material_studio.state(),
            paint_reason: self.vertex_paint_target().err().map(str::to_owned),
            paint_brush: [brush.radius, brush.strength, brush.falloff],
            paint_flags: [
                brush.erase,
                brush.channels[0],
                brush.channels[1],
                brush.channels[2],
                brush.channels[3],
                self.vertex_paint_preview != 0,
            ],
            mode: if self.vertex_paint_active {
                ToolMode::VertexPaint
            } else if self.foliage_paint_active {
                ToolMode::Foliage
            } else if self.terrain_edit_active {
                ToolMode::Landscape
            } else {
                ToolMode::Select
            },
            target: self
                .selection
                .primary
                .and_then(|e| self.world.get::<Name>(e))
                .map(|n| n.as_str().to_owned())
                .unwrap_or_default(),
            landscape_reason: self.persona_target_reason(false).map(str::to_owned),
            foliage_reason: self.persona_target_reason(true).map(str::to_owned),
            material_name: self
                .material_asset_target
                .and_then(|(id, _)| self.material_documents.get(&id))
                .map(|d| {
                    d.path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                })
                .unwrap_or_default(),
            foliage_visible: self
                .selection
                .primary
                .and_then(|e| self.world.get::<FoliageComponent>(e))
                .is_some_and(|f| f.enabled),
            brush: [
                self.terrain_brush.radius,
                self.terrain_brush.strength,
                self.terrain_brush.hardness,
            ],
            operation: match self.terrain_brush.mode {
                BrushMode::Raise => 0,
                BrushMode::Lower => 1,
                BrushMode::Smooth => 2,
                BrushMode::Flatten => 3,
                BrushMode::Noise => 4,
                BrushMode::Paint => 5,
            },
            layer: self.terrain_brush.paint_layer,
            layer_count: self
                .selected_terrain()
                .and_then(|tc| self.renderer.as_ref()?.terrain(tc.terrain_id))
                .map_or(0, |t| t.layers.len()),
        }
    }
    /// Publish changed paint to the renderer, with each layer's material
    /// loaded and resolved to its renderer slot the way an entity's own
    /// material is. Free on a frame where nothing about paint changed.
    fn sync_vertex_paint(&mut self) {
        if !self.vertex_paint_sync.stale(&self.world) {
            return;
        }
        let mut materials = std::collections::HashMap::new();
        for asset in crate::vertex_paint::layer_assets(&self.world) {
            if self.load_material_document(asset) {
                self.queue_material_textures(asset);
                if let Some(id) = self.resolve_material_runtime(asset) {
                    materials.insert(asset, id);
                }
            }
        }
        if let Some(r) = self.renderer.as_mut() {
            self.vertex_paint_sync.sync(&self.world, r, &materials);
        }
    }

    /// The entity Vertex Paint works on, or why there is none.
    fn vertex_paint_target(&self) -> Result<somnium_ecs::Entity, &'static str> {
        let entity = self.selection.primary.ok_or("Select a mesh to paint.")?;
        if self
            .world
            .get::<EditorFlags>(entity)
            .is_some_and(|flags| flags.locked || flags.hidden)
        {
            return Err("Unlock and show the selected mesh before painting.");
        }
        if self.world.get::<MeshComponent>(entity).is_none() {
            return Err("The selection has no mesh. Select a mesh entity to paint.");
        }
        Ok(entity)
    }

    fn entity_model(&self, entity: somnium_ecs::Entity) -> glam::Mat4 {
        self.world.get::<WorldTransform>(entity).map_or_else(
            || {
                self.world
                    .get::<Transform>(entity)
                    .map_or(glam::Mat4::IDENTITY, Transform::to_matrix)
            },
            |world| world.0,
        )
    }

    /// Make sure the read-back mesh and its world positions are `entity`'s.
    fn vertex_paint_prepare(&mut self, entity: somnium_ecs::Entity) -> bool {
        let offset = self.world.get::<MeshComponent>(entity).map(|m| m.vertex_offset);
        if !self
            .vertex_paint_mesh
            .as_ref()
            .is_some_and(|m| m.entity == entity && Some(m.vertex_offset) == offset)
        {
            let (Some(r), Some(ctx)) = (self.renderer.as_ref(), self.render_ctx.as_ref()) else {
                return false;
            };
            self.vertex_paint_mesh = crate::vertex_paint::PaintMesh::read(&self.world, r, ctx, entity);
            self.vertex_paint_world.0 = glam::Mat4::ZERO;
        }
        let model = self.entity_model(entity);
        match &self.vertex_paint_mesh {
            Some(mesh) => {
                if self.vertex_paint_world.0 != model {
                    self.vertex_paint_world = (model, mesh.world(model).0);
                }
                true
            }
            None => false,
        }
    }

    /// Where the cursor ray meets the painted mesh, if it does.
    fn vertex_paint_hit(&mut self) -> Option<(somnium_ecs::Entity, glam::Vec3)> {
        let entity = self.vertex_paint_target().ok()?;
        if !self.vertex_paint_prepare(entity) {
            return None;
        }
        let (origin, dir) = self.cursor_ray()?;
        let hit = self
            .vertex_paint_mesh
            .as_ref()?
            .raycast(self.vertex_paint_world.0, origin, dir)?;
        Some((entity, hit))
    }

    /// One dab under the cursor; `start` begins a stroke. False when the
    /// cursor is not over the selected mesh, so the click falls through.
    fn vertex_paint_dab(&mut self, start: bool) -> bool {
        let Some((entity, hit)) = self.vertex_paint_hit() else {
            return false;
        };
        let positions = &self.vertex_paint_world.1;
        let mut colors = crate::vertex_paint::colors_of(&self.world, entity, positions.len());
        if start {
            self.vertex_paint_stroke = Some((
                entity,
                self.world
                    .get::<crate::vertex_paint::VertexPaintComponent>(entity)
                    .cloned(),
            ));
        }
        if crate::vertex_paint::dab(&mut colors, positions, hit, &self.vertex_paint_brush) > 0 {
            crate::vertex_paint::store(&mut self.world, entity, &colors);
            self.scene_dirty = true;
        }
        true
    }

    fn end_vertex_paint_stroke(&mut self) {
        let Some((entity, before)) = self.vertex_paint_stroke.take() else {
            return;
        };
        if let Some(after) = self
            .world
            .get::<crate::vertex_paint::VertexPaintComponent>(entity)
            .cloned()
            && before.as_ref() != Some(&after)
        {
            self.undo_stack
                .push_silent(Box::new(crate::vertex_paint::VertexPaintCmd {
                    entity,
                    before,
                    after,
                }));
        }
    }

    /// The brush ring and the mask preview, published to the renderer.
    fn update_vertex_paint_cursor(&mut self) {
        let mut ring = [0.0; 4];
        if self.vertex_paint_active && !self.play_session_active {
            if let Some(r) = self.renderer.as_mut() {
                r.clear_gizmo();
            }
            if let Some((_, hit)) = self.vertex_paint_hit() {
                ring = [hit.x, hit.y, hit.z, self.vertex_paint_brush.radius];
            }
        }
        let preview = if self.vertex_paint_active && !self.play_session_active {
            self.vertex_paint_preview
        } else {
            0
        };
        if let Some(r) = self.renderer.as_mut() {
            r.vertex_paint.brush = ring;
            r.vertex_paint.preview = preview;
        }
    }

    fn handle_vertex_paint_event(&mut self, event: somnium_ui::VertexPaintEvent) {
        use somnium_ui::VertexPaintEvent as E;
        match event {
            E::Toggle => {
                self.end_vertex_paint_stroke();
                self.vertex_paint_active = !self.vertex_paint_active;
                if self.vertex_paint_active {
                    self.terrain_edit_active = false;
                    self.foliage_paint_active = false;
                    if let Err(reason) = self.vertex_paint_target() {
                        self.toast(reason);
                    }
                }
                info!(
                    "Vertex paint: {}",
                    if self.vertex_paint_active { "ON" } else { "off" }
                );
            }
            E::SetFlag(index, on) => match index {
                0 => self.vertex_paint_brush.erase = on,
                1..=4 => self.vertex_paint_brush.channels[usize::from(index - 1)] = on,
                5 => self.vertex_paint_preview = u32::from(on),
                _ => {}
            },
            E::SetBrush(index, value) => match index {
                0 => self.vertex_paint_brush.radius = value.max(0.01),
                1 => self.vertex_paint_brush.strength = value.clamp(0.0, 1.0),
                2 => self.vertex_paint_brush.falloff = value.clamp(0.0, 1.0),
                _ => {}
            },
            E::Copy => {
                let Ok(entity) = self.vertex_paint_target() else {
                    return;
                };
                let count = self.vertex_paint_count(entity);
                self.vertex_paint_clipboard =
                    Some(crate::vertex_paint::colors_of(&self.world, entity, count));
                self.toast("Vertex paint copied");
            }
            E::Fill | E::Clear | E::Paste | E::AutoWeather => self.vertex_paint_selection(event),
        }
    }

    /// Vertex count of `entity`'s mesh as uploaded, 0 when unknown.
    fn vertex_paint_count(&self, entity: somnium_ecs::Entity) -> usize {
        self.world
            .get::<MeshComponent>(entity)
            .and_then(|m| self.renderer.as_ref()?.geometry.static_vertex_count(m.vertex_offset))
            .map_or(0, |n| n as usize)
    }

    /// Fill, clear, paste or auto-weather every selected mesh, one undo step each.
    fn vertex_paint_selection(&mut self, event: somnium_ui::VertexPaintEvent) {
        use somnium_ui::VertexPaintEvent as E;
        let entities: Vec<_> = self
            .selection
            .as_slice()
            .iter()
            .copied()
            .filter(|e| self.world.get::<MeshComponent>(*e).is_some())
            .collect();
        if entities.is_empty() {
            self.toast("Select one or more meshes first");
            return;
        }
        let mut changed = 0;
        for entity in entities {
            let count = self.vertex_paint_count(entity);
            if count == 0 {
                continue;
            }
            let colors = crate::vertex_paint::colors_of(&self.world, entity, count);
            let new = match event {
                E::Fill => {
                    let mut c = colors;
                    let value = if self.vertex_paint_brush.erase { 0.0 } else { 1.0 };
                    crate::vertex_paint::fill(&mut c, self.vertex_paint_brush.channels, value);
                    c
                }
                E::Clear => vec![0; count],
                E::Paste => match &self.vertex_paint_clipboard {
                    Some(c) if c.len() == count => c.clone(),
                    _ => {
                        self.toast("Paste needs copied paint from a mesh with the same vertex count");
                        continue;
                    }
                },
                _ => {
                    let (Some(r), Some(ctx)) = (self.renderer.as_ref(), self.render_ctx.as_ref())
                    else {
                        continue;
                    };
                    let Some(mesh) = crate::vertex_paint::PaintMesh::read(&self.world, r, ctx, entity)
                    else {
                        continue;
                    };
                    let metal = self
                        .world
                        .get::<MaterialComponent>(entity)
                        .and_then(|m| r.materials_pool.get(m.runtime_id))
                        .is_some_and(|m| m.metallic > 0.5);
                    let (positions, normals) = mesh.world(self.entity_model(entity));
                    crate::vertex_paint::auto_weather(&colors, &positions, &normals, &mesh.indices, metal)
                }
            };
            let before = self
                .world
                .get::<crate::vertex_paint::VertexPaintComponent>(entity)
                .cloned();
            crate::vertex_paint::store(&mut self.world, entity, &new);
            if let Some(after) = self
                .world
                .get::<crate::vertex_paint::VertexPaintComponent>(entity)
                .cloned()
                && before.as_ref() != Some(&after)
            {
                self.undo_stack
                    .push_silent(Box::new(crate::vertex_paint::VertexPaintCmd {
                        entity,
                        before,
                        after,
                    }));
                changed += 1;
            }
        }
        if changed > 0 {
            self.scene_dirty = true;
            self.toast(&format!("Vertex paint applied to {changed} mesh(es)"));
        }
    }

    fn cancel_persona_stroke(&mut self) {
        let Some(stroke) = self.terrain_stroke.take() else {
            return;
        };
        let Some(terrain) = self
            .renderer
            .as_mut()
            .and_then(|r| r.terrain_mut(stroke.terrain_id))
        else {
            return;
        };
        if stroke.is_paint {
            terrain.splatmap.data = stroke.start_texels;
            if let Some((x0, z0, x1, z1)) = stroke.region {
                terrain.splatmap.mark_dirty(x0, z0, x1, z1);
            }
            terrain.invalidate_unique_colour();
            terrain.edit_revision = terrain.edit_revision.wrapping_add(1);
        } else {
            terrain.heightmap = stroke.start_heights;
            if let Some((x0, z0, x1, z1)) = stroke.region {
                terrain.mark_region_dirty(x0, z0, x1, z1);
            }
        }
        terrain.brush_cursor = [0.0; 4];
    }

    fn begin_terrain_stroke(&mut self) -> bool {
        if let Some(reason) = self.persona_target_reason(false) {
            if let Some(ui) = &mut self.ui_manager {
                ui.push_toast(reason);
            }
            return false;
        }
        let Some(tc) = self.selected_terrain() else {
            return false;
        };
        let Some(model) = self.selected_terrain_model() else {
            return false;
        };
        let Some((origin, dir)) = self.cursor_ray() else {
            return false;
        };
        let Some(renderer) = self.renderer.as_mut() else {
            return false;
        };
        let Some(terrain) = renderer.terrain_mut(tc.terrain_id) else {
            return false;
        };

        terrain.model = model; // keep raycast in sync with the entity transform
        let Some(hit) = terrain.raycast(origin, dir) else {
            return false;
        };

        let is_paint = self.terrain_brush.mode == BrushMode::Paint;
        // Flatten levels toward the raw height under the initial hit point.
        if self.terrain_brush.mode == BrushMode::Flatten {
            let local = model.inverse().transform_point3(hit);
            self.terrain_brush.target_height =
                terrain.world_height_at(local.x, local.z) / terrain.desc.height_scale.max(0.001);
        }

        self.terrain_stroke = Some(TerrainStroke {
            terrain_id: tc.terrain_id,
            is_paint,
            start_heights: if is_paint {
                Vec::new()
            } else {
                terrain.heightmap.clone()
            },
            start_texels: if is_paint {
                terrain.splatmap.data.clone()
            } else {
                Vec::new()
            },
            region: None,
        });
        true
    }

    /// Apply the active stroke each frame and update the brush cursor uniform.
    fn update_terrain_editing(&mut self, dt: f32) {
        // Phase 17F: the foliage brush gets the same ring. Painting blind was
        // the single worst thing about the first cut of it — you could not see
        // where a stroke would land until after it landed.
        if self.foliage_paint_active {
            let Some(tc) = self.selected_terrain() else {
                return;
            };
            let Some(model) = self.selected_terrain_model() else {
                return;
            };
            let ray = self.cursor_ray();
            let radius = self.foliage_brush.radius;
            let Some(renderer) = self.renderer.as_mut() else {
                return;
            };
            renderer.clear_gizmo();
            let Some(terrain) = renderer.terrain_mut(tc.terrain_id) else {
                return;
            };
            terrain.model = model;
            match ray.and_then(|(o, d)| terrain.raycast(o, d)) {
                Some(hit) => terrain.brush_cursor = [hit.x, hit.z, radius, 3.0],
                None => terrain.brush_cursor = [0.0; 4],
            }
            return;
        }

        if !self.terrain_edit_active {
            // Make sure no stale cursor ring stays visible.
            if let (Some(tc), Some(r)) = (self.selected_terrain(), self.renderer.as_mut()) {
                if let Some(t) = r.terrain_mut(tc.terrain_id) {
                    t.brush_cursor = [0.0; 4];
                }
            }
            return;
        }
        let Some(tc) = self.selected_terrain() else {
            return;
        };
        let Some(model) = self.selected_terrain_model() else {
            return;
        };
        let ray = self.cursor_ray();
        let brush = self.terrain_brush;
        let stroking = self.terrain_stroke.is_some();
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        // Phase 14F-1: regular transform gizmos are hidden in terrain mode.
        renderer.clear_gizmo();
        let Some(terrain) = renderer.terrain_mut(tc.terrain_id) else {
            return;
        };
        terrain.model = model;

        let hit = ray.and_then(|(o, d)| terrain.raycast(o, d));
        let Some(hit) = hit else {
            terrain.brush_cursor = [0.0; 4];
            return;
        };

        // Cursor ring: green for sculpt modes, blue for paint (Phase 14D-3).
        let mode_flag = if brush.mode == BrushMode::Paint {
            2.0
        } else {
            1.0
        };
        terrain.brush_cursor = [hit.x, hit.z, brush.radius, mode_flag];

        if stroking {
            let local = model.inverse().transform_point3(hit);
            let region = if brush.mode == BrushMode::Paint {
                apply_paint(terrain, &brush, local.x, local.z, dt)
            } else {
                apply_sculpt(terrain, &brush, local.x, local.z, dt)
            };
            if let (Some(rg), Some(stroke)) = (region, self.terrain_stroke.as_mut()) {
                stroke.region = Some(match stroke.region {
                    None => rg,
                    Some(acc) => (
                        acc.0.min(rg.0),
                        acc.1.min(rg.1),
                        acc.2.max(rg.2),
                        acc.3.max(rg.3),
                    ),
                });
            }
        }
    }

    /// Finish the active stroke and push an undo command. Returns true if a
    /// stroke was finished.
    fn end_terrain_stroke(&mut self) -> bool {
        let Some(stroke) = self.terrain_stroke.take() else {
            return false;
        };
        self.note_terrain_edit();
        let Some(region) = stroke.region else {
            return true;
        };
        let Some(renderer) = self.renderer.as_ref() else {
            return true;
        };
        let Some(terrain) = renderer.terrain(stroke.terrain_id) else {
            return true;
        };

        let (x0, z0, x1, z1) = region;
        let cmd: Box<dyn crate::editor_commands::EditorCommand> = if stroke.is_paint {
            let row_w = terrain.splatmap.width;
            let extract = |data: &[somnium_renderer::terrain::textures::SplatTexel]| -> Vec<somnium_renderer::terrain::textures::SplatTexel> {
                let mut out = Vec::with_capacity(((x1 - x0 + 1) * (z1 - z0 + 1)) as usize);
                for z in z0..=z1 {
                    let start = (z * row_w + x0) as usize;
                    out.extend_from_slice(&data[start..start + (x1 - x0 + 1) as usize]);
                }
                out
            };
            Box::new(TerrainEditCmd::paint(
                stroke.terrain_id,
                region,
                extract(&stroke.start_texels),
                extract(&terrain.splatmap.data),
                self.terrain_restore_queue.clone(),
            ))
        } else {
            let row_w = terrain.desc.total_vertices_x();
            let extract = |data: &[f32]| -> Vec<f32> {
                let mut out = Vec::with_capacity(((x1 - x0 + 1) * (z1 - z0 + 1)) as usize);
                for z in z0..=z1 {
                    let start = (z * row_w + x0) as usize;
                    out.extend_from_slice(&data[start..start + (x1 - x0 + 1) as usize]);
                }
                out
            };
            Box::new(TerrainEditCmd::sculpt(
                stroke.terrain_id,
                region,
                extract(&stroke.start_heights),
                extract(&terrain.heightmap),
                self.terrain_restore_queue.clone(),
            ))
        };
        // Stroke effects are already applied — record for undo only.
        self.undo_stack.push_silent(cmd);
        if stroke.is_paint {
            if let Some(r) = self.renderer.as_mut() {
                if let Some(t) = r.terrain_mut(stroke.terrain_id) {
                    t.invalidate_unique_colour();
                }
            }
        }
        true
    }

    /// Apply queued terrain restores produced by `TerrainEditCmd` undo/redo.
    fn apply_terrain_restores(&mut self) {
        let ops: Vec<TerrainRestoreOp> = match self.terrain_restore_queue.lock() {
            Ok(mut q) => q.drain(..).collect(),
            Err(_) => return,
        };
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        for op in ops {
            match op {
                TerrainRestoreOp::Foliage {
                    terrain_id,
                    instances,
                } => {
                    if let Some(terrain) = renderer.terrain_mut(terrain_id) {
                        terrain.painted_foliage = instances;
                        terrain.edit_revision = terrain.edit_revision.wrapping_add(1);
                    }
                }
                TerrainRestoreOp::Heights {
                    terrain_id,
                    region,
                    heights,
                } => {
                    let Some(terrain) = renderer.terrain_mut(terrain_id) else {
                        continue;
                    };
                    let (x0, z0, x1, z1) = region;
                    let row_w = terrain.desc.total_vertices_x();
                    let w = (x1 - x0 + 1) as usize;
                    for (i, z) in (z0..=z1).enumerate() {
                        let dst = (z * row_w + x0) as usize;
                        terrain.heightmap[dst..dst + w]
                            .copy_from_slice(&heights[i * w..(i + 1) * w]);
                    }
                    terrain.mark_region_dirty(x0, z0, x1, z1);
                }
                TerrainRestoreOp::Splat {
                    terrain_id,
                    region,
                    texels,
                } => {
                    let Some(terrain) = renderer.terrain_mut(terrain_id) else {
                        continue;
                    };
                    let (x0, z0, x1, z1) = region;
                    let row_w = terrain.splatmap.width;
                    let w = (x1 - x0 + 1) as usize;
                    for (i, z) in (z0..=z1).enumerate() {
                        let dst = (z * row_w + x0) as usize;
                        terrain.splatmap.data[dst..dst + w]
                            .copy_from_slice(&texels[i * w..(i + 1) * w]);
                    }
                    terrain.splatmap.mark_dirty(x0, z0, x1, z1);
                    terrain.invalidate_unique_colour();
                    terrain.edit_revision = terrain.edit_revision.wrapping_add(1);
                }
            }
        }
    }

    /// File > Import Model: pick a glTF/GLB and spawn it into the scene.
    ///
    /// glTF node transforms are relative to the scene origin, so a normally
    /// authored model lands at world (0, 0, 0) while multi-part models keep
    /// their relative layout. One entity is spawned per renderable node, named
    /// from the glTF node so it is identifiable in the outliner.
    fn import_model(&mut self) {
        // Native modal picker. It blocks the event loop for as long as it is
        // open, which is fine for an editor action.
        let Some(path) = rfd::FileDialog::new()
            .set_title("Import 3D Model")
            .add_filter("glTF model", &["glb", "gltf"])
            .pick_file()
        else {
            return; // cancelled
        };
        self.queue_import_model(path, [0.0; 3]);
    }

    fn queue_import_model(&mut self, path: std::path::PathBuf, at: [f32; 3]) {
        if self.import_job.is_some() {
            if let Some(ui) = self.ui_manager.as_mut() {
                ui.push_toast("An import is already running");
            }
            return;
        }
        self.import_spawn_at = at;
        let path_str = path.to_string_lossy().to_string();
        let worker_path = path_str.clone();
        let content_root = self.config.content_root.clone();
        match self
            .jobs
            .submit("glTF import", JobPriority::User, move |ctx| {
                ctx.set_progress(0.05);
                ctx.check_cancelled()
                    .map_err(|error| format!("{error:?}"))?;
                let stamp = import_cache::SourceStamp::read(std::path::Path::new(&worker_path));
                let scene = somnium_asset::load_gltf(&worker_path)?;
                ctx.set_progress(0.7);
                let materials = somnium_asset::material::materialize_gltf_assets(
                    &scene,
                    &worker_path,
                    &content_root,
                )?;
                ctx.set_progress(1.0);
                Ok((worker_path, scene, materials, stamp))
            }) {
            Ok(handle) => {
                self.import_job = Some(handle);
                if let Some(ui) = self.ui_manager.as_mut() {
                    ui.push_toast("Import queued");
                }
            }
            Err(error) => warn!(?error, "model import queue is full"),
        }
    }

    fn queue_external_import(
        &mut self,
        files: Vec<std::path::PathBuf>,
        folder: std::path::PathBuf,
    ) {
        if files.is_empty() || self.external_import_job.is_some() {
            return;
        }
        if folder.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        }) {
            if let Some(ui) = self.ui_manager.as_mut() {
                ui.push_toast("Import folder must be inside Content");
            }
            return;
        }
        let destination = self.config.content_root.join(folder);
        match self
            .jobs
            .submit("File import", JobPriority::User, move |ctx| {
                std::fs::create_dir_all(&destination).map_err(|e| e.to_string())?;
                let mut imported = Vec::new();
                for (index, source) in files.into_iter().enumerate() {
                    ctx.check_cancelled().map_err(|e| format!("{e:?}"))?;
                    let Some(name) = source.file_name() else {
                        continue;
                    };
                    let stem = std::path::Path::new(name)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("asset");
                    let ext = std::path::Path::new(name)
                        .extension()
                        .and_then(|s| s.to_str())
                        .unwrap_or("");
                    let mut target = destination.join(name);
                    let mut suffix = 1u32;
                    while target.exists() {
                        let leaf = if ext.is_empty() {
                            format!("{stem}_{suffix}")
                        } else {
                            format!("{stem}_{suffix}.{ext}")
                        };
                        target = destination.join(leaf);
                        suffix += 1;
                    }
                    std::fs::copy(&source, &target).map_err(|e| e.to_string())?;
                    imported.push((source, target));
                    ctx.set_progress((index + 1) as f32 / imported.len().max(index + 1) as f32);
                }
                Ok(imported)
            }) {
            Ok(handle) => self.external_import_job = Some(handle),
            Err(error) => warn!(?error, "file import queue is full"),
        }
    }

    /// Upload a worker-decoded glTF and spawn its renderable nodes.
    fn finish_import_model(
        &mut self,
        path_str: String,
        scene: somnium_asset::LoadedScene,
        material_assets: Vec<somnium_asset::database::AssetId>,
        stamp: Option<import_cache::SourceStamp>,
    ) {
        let Some((renderer, render_ctx)) = self.renderer.as_mut().zip(self.render_ctx.as_ref())
        else {
            warn!("Cannot import before the renderer is ready");
            return;
        };

        let stamp = stamp.filter(import_cache::SourceStamp::is_current);
        let uploaded = if let Some(nodes) = stamp
            .as_ref()
            .and_then(|stamp| self.imported_uploads.get(stamp))
        {
            // Every part is placed, so every part needs its textures.
            if let Some(stamp) = stamp.as_ref() {
                let all: std::collections::HashSet<usize> = (0..nodes.len()).collect();
                let missing = self.imported_uploads.untextured(stamp, &all);
                if !missing.is_empty() {
                    renderer.texture_scene_nodes(render_ctx, &scene, &nodes, &missing);
                    self.imported_uploads.mark_textured(stamp, &missing);
                }
            }
            nodes
        } else {
            let nodes = renderer.upload_scene(render_ctx, &scene);
            if let Some(stamp) = stamp {
                self.imported_uploads.insert(stamp, &nodes, None);
            }
            nodes
        };
        if uploaded.is_empty() {
            warn!("{} contained no renderable meshes", path_str);
            return;
        }

        let count = uploaded.len();
        let offset = glam::Vec3::from_array(self.import_spawn_at);
        let mut commands: Vec<Box<dyn crate::editor_commands::EditorCommand>> =
            Vec::with_capacity(count);
        let source_path = std::path::Path::new(&path_str);
        let source = self
            .config
            .project_root
            .as_ref()
            .and_then(|root| source_path.strip_prefix(root).ok())
            .unwrap_or(source_path)
            .to_string_lossy()
            .into_owned();
        for (ordinal, node) in uploaded.into_iter().enumerate() {
            let (scale, rotation, translation) = node.transform.to_scale_rotation_translation();
            let name = if node.entity_name.is_empty() {
                Name::new("Imported Mesh")
            } else {
                Name::new(&node.entity_name)
            };
            let snapshot = EntitySnapshot {
                spline: None,
                blockout: None,
                prefab: None,
                persistent_id: None,
                surface_tags: None,
                reflected: vec![(
                    somnium_ecs::reflect::StableId::new("somnium.ImportedMesh"),
                    std::collections::BTreeMap::from([
                        (
                            somnium_ecs::reflect::FieldId(0),
                            somnium_ecs::reflect::ReflectValue::Str(source.clone()),
                        ),
                        (
                            somnium_ecs::reflect::FieldId(1),
                            somnium_ecs::reflect::ReflectValue::I64(ordinal as i64),
                        ),
                    ]),
                )],
                transform: Some(Transform {
                    translation: translation + offset,
                    rotation,
                    scale,
                }),
                name: Some(name),
                wt: Some(WorldTransform::identity()),
                mesh: Some(MeshComponent {
                    vertex_offset: node.vertex_offset,
                    index_offset: node.index_offset,
                    index_count: node.index_count,
                }),
                mat: Some(MaterialComponent {
                    asset: material_assets
                        .get(node.material_index)
                        .copied()
                        .unwrap_or(somnium_asset::database::AssetId::NONE),
                    runtime_id: node.material_id,
                }),
                light: None,
                audio: None,
                mesh_kind: None,
                is_particle_emitter: false,
                environment: false,
                decal: None,
                terrain: None,
                world_partition: None,
                ui_canvas: None,
                voxel_terrain: None,
                foliage: None,
                water: None,
                parent: None,
                children: None,
            };
            commands.push(Box::new(CreateEntityCmd::new(snapshot)));
        }
        self.undo_stack.push(
            Box::new(crate::editor_commands::CommandGroup::new(
                "Import Model",
                commands,
            )),
            &mut self.world,
            &mut self.selection.primary,
        );

        info!("Imported {} ({} mesh nodes)", path_str, count);
        self.scene_dirty = true;
        self.next_asset_scan = std::time::Instant::now();
        self.asset_scan_stamp = None;
        if let Some(ui) = self.ui_manager.as_mut() {
            ui.push_toast("Import finished");
        }
    }

    /// CONTROL-L: run the day cycle, once per frame, before anything reads a
    /// light or a post-process value.
    ///
    /// Order matters and is the reason this is its own method called from
    /// exactly one place: the sun's rotation must be final before
    /// `submit_light_gizmos` draws it and before the game layer reads it into
    /// the light buffer, and the fog/exposure overrides must be recorded
    /// before `apply_post_process` pushes the authored values they replace.
    fn apply_time_of_day(&mut self, dt: f32) {
        self.day_state = None;
        let Some(entity) = self
            .world
            .entities_with::<crate::time_of_day::TimeOfDayComponent>()
            .find(|e| {
                self.world
                    .get::<crate::time_of_day::TimeOfDayComponent>(*e)
                    .is_some()
            })
        else {
            return;
        };
        // The clock only runs during a play session. An editor that advanced
        // time while nobody was playing would make every scene dirty on its
        // own and make a capture unrepeatable.
        if self.play_session_active {
            if let Some(tod) = self
                .world
                .get_mut::<crate::time_of_day::TimeOfDayComponent>(entity)
            {
                tod.advance(dt);
            }
        }
        let Some(tod) = self
            .world
            .get::<crate::time_of_day::TimeOfDayComponent>(entity)
            .cloned()
        else {
            return;
        };
        if !tod.enabled {
            return;
        }
        let mut state = tod.evaluate();

        // Seam 4: the environment variable is an override of a real system now,
        // not the only way to place the sun. It still wins, because every
        // recorded repro in `dev records/` sets it.
        let env_elevation = std::env::var("SOMNIUM_SUN_ELEVATION")
            .ok()
            .and_then(|v| v.parse::<f32>().ok());
        let env_azimuth = std::env::var("SOMNIUM_SUN_AZIMUTH")
            .ok()
            .and_then(|v| v.parse::<f32>().ok());
        if env_elevation.is_some() || env_azimuth.is_some() {
            state.elevation_deg = env_elevation.unwrap_or(state.elevation_deg);
            state.azimuth_deg = env_azimuth.unwrap_or(state.azimuth_deg);
            state.rotation =
                crate::time_of_day::sun_rotation(state.azimuth_deg, state.elevation_deg);
        }

        // The sun is the first directional light. Not a named entity: a scene
        // that renamed "SunLight" would silently stop having a day cycle, and
        // a name is not a type.
        let sun = self.world.entities_with::<LightComponent>().find(|e| {
            self.world
                .get::<LightComponent>(*e)
                .is_some_and(|light| light.light_type == LightType::Directional)
        });
        if let Some(sun) = sun {
            if let Some(transform) = self.world.get_mut::<Transform>(sun) {
                transform.rotation = state.rotation;
            }
            if let Some(light) = self.world.get_mut::<LightComponent>(sun) {
                light.color = state.color;
                // A colour temperature would fight the authored tint ramp, and
                // the ramp is the more specific statement, so the driver wins
                // by clearing the temperature it would otherwise be overridden
                // by. Documented in the component, not discovered here.
                light.color_temperature_k = 0.0;
                if state.intensity.is_finite() {
                    light.intensity = state.intensity;
                }
            }
        }
        // Deliberately **not** setting `scene_dirty`: every value written above
        // is derived from fields that are themselves saved, so reopening the
        // scene reproduces them exactly. A day cycle that made a scene dirty by
        // existing would make "unsaved changes" meaningless.
        self.day_state = Some(state);
    }

    /// CONTROL-M: push the authored sky to the renderer.
    ///
    /// Runs after [`Self::apply_time_of_day`] so the day cycle's cloud-coverage
    /// track can override the authored coverage — which is the chain §6.3 asks
    /// for, and the reason coverage is a track on the clock rather than a
    /// second slider on the sky.
    fn apply_sky(&mut self, dt: f32) {
        // The eye in the sky: the first one that is not hidden (a visibility
        // gate hides it by hiding its entity).
        let eye = self
            .world
            .entities_with::<crate::sky::SkyEyeComponent>()
            .filter(|e| !crate::is_hidden(&self.world, *e))
            .find_map(|e| self.world.get::<crate::sky::SkyEyeComponent>(e).copied());
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.sky_eye = eye.map_or_else(somnium_renderer::SkyEyeParams::default, |e| e.to_params());
        }
        let sky = self
            .world
            .entities_with::<crate::sky::SkyComponent>()
            .find_map(|e| self.world.get::<crate::sky::SkyComponent>(e).copied());
        let coverage_override = self.day_state.and_then(|state| state.cloud_coverage);
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        let Some(sky) = sky else {
            // No Environment: the pass stays exactly as the environment
            // variable left it, which is how a scene with no sky component
            // still honours `SOMNIUM_CLOUDS=1` for a capture.
            return;
        };
        renderer.cloud_pass.enabled = renderer.cloud_pass.env_override.unwrap_or(sky.enabled);
        let mut settings = sky.to_settings();
        if let Some(coverage) = coverage_override {
            settings.coverage = coverage;
        }
        renderer.cloud_pass.settings = settings;
        // The march target's size is part of the authored quality, so pushing
        // settings has to be followed by a resize. `resize` compares extents
        // and returns immediately when nothing changed, so this is free on
        // every frame that is not a quality change.
        if let Some(ctx) = self.render_ctx.as_ref() {
            let (rw, rh) = renderer.scene_extent();
            renderer.cloud_pass.resize(&ctx.device, rw, rh);
        }
        // The wind advances on wall-clock time rather than on the day cycle's
        // timescale: a paused editor should still let you watch the sky move
        // while you author it, and a 60× timescale should not turn the clouds
        // into a blur.
        renderer.cloud_pass.advance_wind(dt);
    }

    /// CONTROL-O: collect this frame's decals and bin them.
    ///
    /// Runs beside `submit_foliage` and for the same reason: the renderer
    /// should be handed a flat list, not asked to walk an ECS. The texture
    /// indices come out of the material pool, so a decal and the mesh beside
    /// it resolve the same material through the same slot — there is no second
    /// path from an `AssetId` to a bindless index.
    fn submit_decals(&mut self) {
        let collected: Vec<(glam::Mat4, crate::decal::DecalComponent, Option<u32>)> = self
            .world
            .entities_with::<crate::decal::DecalComponent>()
            .filter_map(|entity| {
                if crate::is_hidden(&self.world, entity) {
                    return None;
                }
                let decal = self.world.get::<crate::decal::DecalComponent>(entity)?;
                if !decal.enabled || decal.opacity <= 0.001 {
                    return None;
                }
                let transform = entity_world_matrix(&self.world, entity)?;
                let material = self
                    .world
                    .get::<MaterialComponent>(entity)
                    .map(|m| m.runtime_id);
                Some((transform, *decal, material))
            })
            .collect();

        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        let camera = renderer.camera_pos;
        let collected = crate::decal::keep_nearest(
            collected,
            somnium_renderer::pass::decal::MAX_DECALS,
            |(transform, _, _)| transform.w_axis.truncate().distance_squared(camera),
        );
        renderer.decals.clear();
        for (transform, decal, material) in collected {
            let source = material.and_then(|id| renderer.materials_pool.get(id));
            let (base, albedo, normal, orm) =
                source.map_or(([1.0, 1.0, 1.0, 1.0], -1, -1, -1), |m| {
                    (
                        m.base_color,
                        m.albedo_map,
                        m.normal_map,
                        m.metallic_roughness_map,
                    )
                });
            renderer
                .decals
                .push(somnium_renderer::pass::decal::GpuDecal::new(
                    transform,
                    somnium_renderer::pass::decal::DecalLook {
                        base_color: [
                            base[0],
                            base[1],
                            base[2],
                            base[3] * decal.opacity.clamp(0.0, 1.0),
                        ],
                        albedo_map: albedo,
                        normal_map: normal,
                        orm_map: orm,
                        priority: decal.priority,
                        angle_fade_degrees: decal.angle_fade_degrees,
                        normal_strength: decal.normal_strength,
                        roughness: decal.roughness,
                        multiply: decal.multiply,
                    },
                ));
        }
    }

    /// CONTROL-N: step the weather and push it everywhere it is read.
    ///
    /// Runs after [`Self::apply_sky`] so the sky's wind is the one this
    /// overwrites rather than the other way round — §6.3's "wind becomes one
    /// global vector" only means anything if there is a single last writer.
    ///
    /// Nothing here sets `scene_dirty`. Every value written is derived from
    /// fields that are themselves saved, and a world that got dirty by raining
    /// would make "unsaved changes" meaningless.
    fn apply_weather(&mut self, dt: f32) {
        let weather = self
            .world
            .entities_with::<crate::weather::WeatherComponent>()
            .find_map(|e| {
                self.world
                    .get::<crate::weather::WeatherComponent>(e)
                    .copied()
            });
        let Some(weather) = weather else {
            self.weather_state = crate::weather::WeatherState::default();
            if let Some(renderer) = self.renderer.as_mut() {
                renderer.set_foliage_wind([0.0, 0.0], 0.0);
            }
            return;
        };
        self.weather_state = weather.step(self.weather_state, dt);
        let state = self.weather_state;

        // ── The one wind ─────────────────────────────────────────────────────
        //
        // Clouds, the ocean spectrum and precipitation shear all read this.
        // Written only while the weather is enabled, so a scene with weather
        // off keeps every authored wind exactly as it was.
        if weather.enabled {
            let speed = (state.wind[0] * state.wind[0] + state.wind[1] * state.wind[1]).sqrt();
            if let Some(renderer) = self.renderer.as_mut() {
                renderer.cloud_pass.settings.wind = state.wind;
                renderer.water_pass.rain_ripple = state.ripples;
                // Plants: a uniform, not a component write (`wind.rs`).
                renderer.set_foliage_wind(state.wind, weather.foliage_sway);
            }
            // The sea roughens because the wind does, through the spectrum the
            // water already had — not through a second "storminess" knob.
            let bodies: Vec<somnium_ecs::Entity> = self
                .world
                .entities_with::<WaterComponent>()
                .filter(|e| self.world.get::<WaterComponent>(*e).is_some())
                .collect();
            for entity in bodies {
                // Compare first: `get_mut` marks the component changed, and a
                // write every frame would rebuild every cache keyed on water.
                let stale = self
                    .world
                    .get::<WaterComponent>(entity)
                    .is_some_and(|w| w.wind_speed != speed);
                if let Some(water) = stale.then(|| self.world.get_mut::<WaterComponent>(entity)).flatten() {
                    water.wind_speed = speed;
                }
            }
        } else if let Some(renderer) = self.renderer.as_mut() {
            renderer.water_pass.rain_ripple = 0.0;
            renderer.set_foliage_wind([0.0, 0.0], 0.0);
        }

        // ── Wetness ──────────────────────────────────────────────────────────
        if let (Some(renderer), Some(ctx)) = (self.renderer.as_mut(), self.render_ctx.as_ref()) {
            // Meshes, through the one uniform `shading.wgsl` reads. Written
            // every frame including when the weather is off, so the uniform
            // can never hold a stale wetness from weather that has stopped.
            renderer.shading_pass.set_weather(
                &ctx.queue,
                state.wet_diffuse,
                state.wet_specular,
                state.puddles,
            );
            // Terrain, through XV-H's existing uniform. Driven rather than
            // replaced: `SOMNIUM_TERRAIN_WETNESS` and the Terrain tool's own
            // slider still author the value when the weather is off.
            if weather.enabled {
                for terrain in &mut renderer.terrains {
                    terrain.wetness = state.wet_diffuse;
                }
            }
        }

        self.apply_precipitation(weather, state);
    }

    /// CONTROL-N: keep the rain emitter in step with the weather.
    ///
    /// The existing `ParticleEmitter`, camera-anchored and wind-sheared, rather
    /// than a second particle system — which is what CONTROL-K's
    /// `velocity_bias` and `spawn_extents` were added for.
    fn apply_precipitation(
        &mut self,
        weather: crate::weather::WeatherComponent,
        state: crate::weather::WeatherState,
    ) {
        use crate::weather::Precipitation;

        // No particle rate means wet ground without visible rain: no emitter
        // to move with the camera every frame.
        let falling = weather.enabled && state.rate > 0.01 && weather.particle_rate > 0.0;
        if !falling {
            if let Some(entity) = self.precipitation_entity.take() {
                // Despawned rather than left with a zero rate: an emitter with
                // no particles is still an outliner row somebody has to
                // wonder about.
                let _ = self.world.despawn(entity);
            }
            return;
        }

        let camera = self
            .renderer
            .as_ref()
            .map_or(glam::Vec3::ZERO, |r| r.camera_pos);
        let snow = state.precipitation == Precipitation::Snow;

        // Snow falls at about 1 m/s and drifts; rain at about 9 and shears
        // hard. The same emitter, two sets of numbers.
        let fall_speed = if snow { -1.2 } else { -9.0 };
        let shear = if snow { 0.35 } else { 0.12 };
        let colour = if snow {
            somnium_ecs::curve::Gradient::ramp([0.9, 0.93, 1.0, 0.85], [0.9, 0.93, 1.0, 0.0])
        } else {
            somnium_ecs::curve::Gradient::ramp([0.62, 0.70, 0.82, 0.55], [0.62, 0.70, 0.82, 0.0])
        };
        // A box overhead, wide enough that the far edge is out of frame and
        // tall enough that a particle lives long enough to be seen falling.
        let extents = [26.0_f32, 12.0, 26.0];
        let emitter = crate::ParticleEmitter {
            max_particles: 20_000,
            spawn_rate: weather.particle_rate.max(0.0) * state.rate,
            lifetime: 3.0,
            initial_speed: 0.0,
            spread_angle: 0.0,
            size_start: if snow { 0.09 } else { 0.035 },
            size_end: if snow { 0.09 } else { 0.035 },
            color_over_life: colour,
            gravity: 0.0,
            velocity_bias: [state.wind[0] * shear, fall_speed, state.wind[1] * shear],
            spawn_extents: extents,
            ..crate::ParticleEmitter::default()
        };
        let origin = Transform::from_translation(camera + glam::Vec3::new(0.0, 14.0, 0.0));

        match self.precipitation_entity {
            Some(entity) if self.world.is_alive(entity) => {
                if let Some(transform) = self.world.get_mut::<Transform>(entity) {
                    *transform = origin;
                }
                if let Some(existing) = self.world.get_mut::<crate::ParticleEmitter>(entity) {
                    // The live particle list is kept: rewriting the whole
                    // component every frame would restart the rain sixty times
                    // a second.
                    let particles = std::mem::take(&mut existing.particles);
                    let accum = existing.spawn_accum;
                    *existing = emitter;
                    existing.particles = particles;
                    existing.spawn_accum = accum;
                }
            }
            _ => {
                let entity = self.world.spawn((
                    origin,
                    Name::new("Precipitation"),
                    WorldTransform::identity(),
                    emitter,
                    crate::weather::PrecipitationEmitter,
                ));
                self.precipitation_entity = Some(entity);
            }
        }
    }

    /// Snapshot a component value through its schema, without a live entity.
    ///
    /// A scratch world rather than a hand-built `ReflectObject`: the record has
    /// to come from the schema, or a preset would be a second description of
    /// the component's field order — exactly what Seam 1 exists to prevent.
    fn stage_component<C: somnium_ecs::Component + Clone>(
        value: C,
    ) -> Option<somnium_ecs::reflect::ReflectObject> {
        let mut scratch = somnium_ecs::World::new();
        let entity = scratch.spawn((value,));
        let registry = crate::reflect_registry::editor_registry();
        let schema = registry
            .iter()
            .find(|schema| schema.component_id == somnium_ecs::ComponentId::of::<C>())?;
        (schema.snapshot)(&scratch, entity)
    }

    /// Build the command that applies a named sky preset, or `None`.
    fn sky_preset_command(
        &self,
        id: &str,
    ) -> Option<Box<dyn crate::editor_commands::EditorCommand>> {
        let entity = self
            .world
            .entities()
            .find(|e| self.world.get::<crate::sky::SkyComponent>(*e).is_some())?;
        let mut next = self
            .world
            .get::<crate::sky::SkyComponent>(entity)
            .copied()?;
        if !next.apply_preset(id) {
            return None;
        }
        let values = Self::stage_component(next)?;
        crate::editor_commands::SetComponentCmd::new(
            &self.world,
            entity,
            somnium_ecs::reflect::StableId::new("somnium.Sky"),
            values,
            "Sky preset",
        )
        .ok()
        .map(|command| Box::new(command) as Box<dyn crate::editor_commands::EditorCommand>)
    }

    /// Push one or more component writes as a single named undo entry.
    fn push_environment_preset(
        &mut self,
        commands: Vec<Box<dyn crate::editor_commands::EditorCommand>>,
        description: String,
    ) {
        if commands.is_empty() {
            return;
        }
        // `CommandGroup` wants a `&'static str`; a preset's label is built at
        // runtime from the registry's table, so it is leaked once per click.
        // The alternative is a history that reads "Change" — Stride's rule
        // again, and the leak is a handful of bytes per authoring action.
        let description: &'static str = Box::leak(description.into_boxed_str());
        let group = crate::editor_commands::CommandGroup::new(description, commands);
        self.undo_stack.push(
            Box::new(group),
            &mut self.world,
            &mut self.selection.primary,
        );
        self.scene_dirty = true;
    }

    /// CONTROL-L: publish the clock to the viewport context bar.
    ///
    /// Separate from [`Self::apply_time_of_day`] because the bar must show the
    /// hour whether or not the cycle is *enabled* — a disabled cycle is still
    /// a cycle you are about to scrub — while the driver must do nothing at
    /// all when it is off.
    fn publish_time_of_day(&mut self) {
        let hour = self
            .world
            .entities_with::<crate::time_of_day::TimeOfDayComponent>()
            .find_map(|e| {
                self.world
                    .get::<crate::time_of_day::TimeOfDayComponent>(e)
                    .map(|tod| tod.hour.rem_euclid(24.0))
            });
        if let Some(ui) = self.ui_manager.as_mut() {
            ui.update_time_of_day(hour);
        }
    }

    /// Push the scene's post-processing settings to the renderer (Phase 15A1).
    ///
    /// Driven by the first entity carrying a `PostProcessComponent`. With no
    /// Legacy scenes with none or several are normalized to one before the
    /// selected settings are copied into the renderer.
    fn apply_post_process(&mut self) {
        normalize_post_process_singleton(&mut self.world, &mut self.selection.primary);
        // Prefer the selected Post Processing entity. This makes the details
        // panel authoritative even if an imported legacy scene accidentally
        // contains a duplicate; falling back to the first keeps old scenes
        // working when another entity is selected.
        let settings = self
            .selection
            .primary
            .and_then(|e| self.world.get::<PostProcessComponent>(e).cloned())
            .or_else(|| {
                self.world
                    .entities_with::<PostProcessComponent>()
                    .find_map(|e| self.world.get::<PostProcessComponent>(e).cloned())
            })
            .map(|mut pp| {
                pp.aa = crate::AntiAliasing::env_override().unwrap_or(pp.aa);
                // `SOMNIUM_PATH_TRACER=1` (or 0) overrides the scene's own choice too, for timing runs.
                match std::env::var("SOMNIUM_PATH_TRACER").as_deref() {
                    Ok("1") => pp.path_tracer = true,
                    Ok("0") => pp.path_tracer = false,
                    _ => {}
                }
                pp
            });
        if let (Some(pp), Some(r)) = (settings, self.renderer.as_mut()) {
            // The player's graphics tier: gates and scales what the scene
            // authored, never enables what it left off (see `quality`).
            let budget = r.graphics_budget();
            // Phase 24A: exposure is now derived from EV100 rather than being a
            // free multiplier. Auto-exposure overrides it on the GPU from the
            // metered histogram, so this value is what a manual camera would use
            // and the fallback if metering has not produced a reading yet.
            r.exposure = pp.exposure_multiplier();
            r.auto_exposure = pp.auto_exposure;
            // Adaptation is per second, so it needs the real frame time or the
            // eye adjusts at a rate that depends on frame rate.
            r.frame_delta_time = self.time.delta_time().as_secs_f32();
            r.tonemapper = pp.tonemapper.as_index();
            r.exposure_compensation = self
                .day_state
                .and_then(|state| state.exposure_compensation)
                .unwrap_or(pp.exposure_compensation);
            r.light_ramp = pp.light_ramp;
            r.set_night_sky(self.day_state.map_or_else(Default::default, |state| state.night));
            r.shading_mode = u32::from(pp.cel_shading)
                | if pp.pcss_enabled && budget.soft_shadows {
                    2
                } else {
                    0
                }
                | if pp.contact_shadows_enabled && budget.contact_shadows {
                    4
                } else {
                    0
                }
                | if pp.analytic_grad || pp.retro != 0 { 8 } else { 0 }
                // The PS2 picture's textures and surfaces (`shading.wgsl`, bit 512, how far in at bits 16 to 23);
                // they need the analytic gradients.
                | if pp.retro != 0 && pp.retro_amount > 0.0 {
                    512 | ((pp.retro_amount.clamp(0.0, 1.0) * 255.0).round() as u32) << 16
                } else {
                    0
                };
            // A retro picture has no temporal smoothing and no traced light: hard, crawling edges are part of it,
            // and without TAA the traced passes' per-frame samples would show as noise.
            let retro = pp.retro != 0 && pp.retro_amount >= 0.5;
            // The real-time path tracer (17 Oct 2026) replaces only the light: its history is reprojected, so FSR or
            // TAA, the fog and the camera's effects run over it as over the raster (the old accumulating tracer had
            // to switch them all off). Never under the PS2 picture.
            let path_active = (pp.path_tracer || r.path_tracing_requested) && r.raytrace_pass.supported() && !retro;
            // The current experimental wgpu-ffx backend corrupts low-luminance
            // geometry once the directional sun is below the horizon (stars
            // survive while the rest collapses into a broad black band). Keep
            // the authored FSR request, but contain that backend defect with
            // the stable temporal fallback until the embedded FSR shaders are
            // updated. Daylight FSR and real-resolution upscaling remain live.
            // SOMNIUM_FSR_NIGHT=1 lifts the gate to test a fix (C3 in the engine features record).
            let fsr_safe_for_lighting =
                r.light_direction.y > 0.0 || std::env::var("SOMNIUM_FSR_NIGHT").as_deref() == Ok("1");
            r.fsr_pass
                .set_enabled(pp.fsr_enabled() && fsr_safe_for_lighting && !retro);
            r.fsr_pass.sharpness = pp.fsr_sharpness;
            // Use the pass's effective state, not the authored request: on a
            // device without FSR features, `aa` may be `Fsr` while the pass
            // correctly declined it. TAA/CAS must still be allowed.
            let fsr_active = r.fsr_pass.enabled;
            let fsr_fallback = pp.fsr_enabled() && !fsr_active;
            r.taa_pass
                .set_enabled((pp.taa_enabled() || fsr_fallback) && !fsr_active && !retro);
            // On under the path tracer too: the raster keeps the sky's fill there, and its contact shadows with it.
            r.gtao_pass.enabled = pp.gtao_enabled && budget.gtao && !retro;
            r.bloom_pass.enabled = pp.bloom_enabled;
            r.bloom_pass.intensity = pp.bloom_intensity;
            r.bloom_pass.lens_flare = pp.lens_flare.max(r.lens_flare_requested).max(0.0);
            r.dof_pass.enabled = pp.dof_enabled && budget.camera_effects && !retro;
            r.dof_pass.focus_distance = pp.dof_focus_distance;
            r.dof_pass.f_stop = pp.aperture_f_stops;
            // The path tracer traces only the bounced light (29 Oct 2026): the direct light stays the raster's, so its
            // traced shadows (the sun's visibility here, the lamps' rays in shading) stay on under it, at any tier.
            r.restir_pass.enabled = (pp.restir_enabled && budget.traced_direct || path_active) && !retro;
            let restir_gi_active = pp.restir_gi_enabled
                && budget.traced_gi
                && r.restir_gi_pass.supported()
                && !path_active
                && !retro;
            // A tier without traced GI keeps the scene lit indirectly with
            // probes rather than dropping bounce light altogether.
            let gi_stand_in = pp.restir_gi_enabled && !budget.traced_gi && budget.probes;
            r.restir_gi_pass.enabled = restir_gi_active;
            // `probes` is the pre-AB scene field. Treat it as a compatibility
            // request for the portable tier; ReSTIR remains the explicit
            // higher-quality winner if both old/new fields are authored.
            let ddgi_active = ((pp.ddgi_enabled || pp.probes) && budget.probes || gi_stand_in)
                && !restir_gi_active
                && !path_active;
            r.ddgi_pass.configure(
                ddgi_active,
                somnium_renderer::pass::ddgi::DdgiConfig {
                    spacing: pp.ddgi_probe_spacing_m,
                    update_budget: pp.ddgi_update_budget,
                    hysteresis: pp.ddgi_hysteresis,
                    intensity: if pp.ddgi_enabled || gi_stand_in {
                        pp.ddgi_intensity
                    } else {
                        pp.probe_intensity
                    },
                },
            );
            r.water_reflection_pass.enabled =
                pp.rt_reflect_enabled && budget.traced_water && r.water_reflection_pass.supported();
            r.water_reflection_pass.refract_enabled =
                pp.rt_refract_enabled && budget.traced_water && r.water_reflection_pass.supported();
            r.cas_pass.enabled = pp.cas_enabled && !fsr_active;
            r.cas_pass.sharpness = pp.cas_sharpness;
            r.cas_pass.strength = pp.cas_strength;
            r.motion_blur_pass.enabled =
                pp.motion_blur_enabled && budget.camera_effects && !retro;
            r.motion_blur_pass.shutter = pp.motion_blur_shutter;
            r.restir_gi_pass.intensity = pp.restir_gi_intensity;
            r.restir_gi_pass.max_distance = pp.restir_gi_distance;
            r.gtao_pass.radius = pp.gtao_radius;
            r.gtao_pass.intensity = pp.gtao_intensity;
            r.volumetric_pass.enabled = pp.volumetrics_enabled;
            r.volumetric_pass.fog.density = self
                .day_state
                .and_then(|state| state.fog_density)
                .unwrap_or(pp.fog_density);
            r.volumetric_pass.fog.height_falloff = pp.fog_height_falloff;
            r.volumetric_pass.fog.asymmetry = pp.fog_asymmetry;
            r.volumetric_pass.fog.shafts = pp.light_shafts && budget.light_shafts;
            r.volumetric_pass.fog.shaft_intensity = pp.shaft_intensity;
            r.volumetric_pass.fog.sky_occlusion = pp.fog_sky_occlusion;
            r.volumetric_pass.max_distance = pp.fog_range.max(10.0);
            r.volumetric_pass.fog.skylight = pp.fog_skylight;
            r.vertex_paint.fade = pp.paint_fade;
            r.vertex_paint.green = pp.foliage_green;
            r.vertex_paint.fog = [pp.retro_fog[0], pp.retro_fog[1], pp.retro_fog_color[0], pp.retro_fog_color[1], pp.retro_fog_color[2]];
            {
                use somnium_renderer::pass::lighting_extra::{
                    FLAG_CACHE, FLAG_PATH, FLAG_PROBES, FLAG_SDF, FLAG_SPECULAR,
                };
                let rt = r.raytrace_pass.supported();
                let mut flags = 0u32;
                let _ = FLAG_PATH;
                r.path_tracer_pass.enabled = path_active;
                r.path_tracer_pass.bounces = pp.path_bounces;
                let traced_reflections =
                    (pp.traced_reflections || r.traced_reflections_requested) && rt && !path_active && !retro;
                r.path_tracer_pass.reflections = traced_reflections;
                r.path_tracer_pass.reflection_roughness = pp.traced_reflection_roughness;
                if path_active {
                    // Path tracing replaces the bounced light and the reflections (renderer `path_tracer`, which sets
                    // shading's path-mode bit). Baking caches/probes or tracing the separate specular buffer under it
                    // only wastes work.
                    flags = 0;
                } else {
                    if pp.world_cache && budget.traced_gi && rt && !ddgi_active {
                        flags |= FLAG_CACHE;
                    }
                    if pp.specular_gi && budget.traced_gi && rt && !traced_reflections {
                        flags |= FLAG_SPECULAR;
                    }
                    if ddgi_active || (pp.mesh_sdf && !pp.world_cache) {
                        flags |= FLAG_SDF;
                    }
                    if ddgi_active {
                        flags |= FLAG_PROBES;
                    }
                }
                r.lighting_extra_pass.flags = flags;
                r.lighting_extra_pass.intensity = pp.cache_intensity;
                r.lighting_extra_pass.cell_size = if ddgi_active {
                    pp.ddgi_probe_spacing_m
                } else {
                    pp.cache_cell_size
                };
                r.lighting_extra_pass.spec_rough = pp.spec_roughness;
                r.lighting_extra_pass.path_bounces = pp.path_bounces;
            }
            r.grading = somnium_renderer::pass::postprocess::Grading {
                temperature: pp.temperature,
                tint: pp.tint,
                contrast: pp.contrast,
                saturation: pp.saturation,
                gain: pp.gain,
                lift: pp.lift,
                gamma: pp.gamma,
                grain: pp.grain,
                dream: [
                    pp.dream_mode.min(4) as f32,
                    pp.dream_strength.clamp(0.0, 1.0),
                    pp.dream_speed.clamp(0.0, 3.0),
                    if pp.retro != 0 { pp.retro_amount.clamp(0.0, 1.0) } else { 0.0 },
                ],
                time: self.time.elapsed().as_secs_f32(),
                // CONTROL-K: the authored curve is sampled here, once per
                // frame, and the renderer never sees a keyframe. This is the
                // whole "no refresh button" story: editing the curve changes
                // the table on the very next frame because the table is
                // rebuilt on every frame regardless.
                response: (!pp.response_curve.is_empty()).then(|| {
                    let mut table = [0.0_f32; 32];
                    pp.response_curve.sample_into(0.0, 1.0, &mut table);
                    table
                }),
                stylise: [pp.painterly.clamp(0.0, 1.0), pp.ink_lines.clamp(0.0, 1.0), 0.0, 0.0],
            };
            r.authored_picture_shift = somnium_renderer::pass::postprocess::PictureShift {
                kind: if pp.picture_shift <= 3 { pp.picture_shift } else { 0 },
                progress: pp.picture_shift_progress.clamp(0.0, 1.0),
                at: pp.picture_shift_origin,
                reach: pp.picture_shift_reach.max(0.0),
                steady: false,
            };
            r.vignette_strength = pp.effective_vignette();
            r.chromatic_aberration = pp.effective_ca();
            // MORROWIND-AC. One authored value in, two effective flags out, and
            // the renderer no longer re-derives precedence from three booleans.
            r.fxaa_enabled = pp.fxaa_enabled();
            r.oit_pass.enabled = pp.oit_enabled && !path_active;
            r.smaa_pass.set_mode(
                pp.smaa_enabled(),
                pp.smaa_preset.threshold(),
                pp.smaa_preset.max_search_steps(),
            );
            // Phase 22C: rides along with the sun in the directional-light
            // buffer, so every pass that lights anything picks it up.
            r.set_ibl_intensity(pp.ibl_intensity);
        }
    }

    /// Push CPU frustum and dynamic-resolution settings from the Camera entity
    /// (Phase CR-C, extended by DOOM-F).
    fn apply_camera_settings(&mut self) {
        let settings = self
            .world
            .entities_with::<CameraSettingsComponent>()
            .find_map(|e| self.world.get::<CameraSettingsComponent>(e).copied());
        let Some(cam) = settings else {
            // No Camera entity: the renderer keeps its own scale, capped by the tier.
            if let (Some(r), Some(c)) = (self.renderer.as_mut(), self.render_ctx.as_ref()) {
                let cap = r.graphics_budget().render_scale;
                if cap < 1.0 {
                    r.set_graphics_scale(c, cap);
                }
            }
            return;
        };
        if let Some(r) = self.renderer.as_mut() {
            r.set_cpu_frustum(cam.frustum_cull);
        }
        // Separate borrow because the dynamic-resolution setter needs the
        // render context as well — switching the controller off resizes the
        // scene targets back to the base extent there and then.
        if let (Some(r), Some(c)) = (self.renderer.as_mut(), self.render_ctx.as_ref()) {
            let cap = r.graphics_budget().render_scale;
            r.set_graphics_scale(c, cam.scene_scale().min(cap));
            r.set_dynamic_resolution(
                c,
                cam.dynamic_resolution,
                cam.dynamic_target_ms,
                cam.dynamic_floor,
            );
        }
    }

    /// Keep a static heightfield collider in step with every terrain
    /// (Phase 17B).
    ///
    /// Rebuilding the shape means rebuilding Jolt's acceleration tree over a
    /// quarter of a million samples, so it is gated on the terrain's edit
    /// revision. Sculpting rebuilds it once the stroke lands, not per frame.
    fn sync_terrain_colliders(&mut self) {
        let terrains: Vec<(u32, glam::Vec3)> = self
            .world
            .entities_with::<TerrainComponent>()
            .filter_map(|e| {
                let tc = self.world.get::<TerrainComponent>(e)?;
                let pos = self
                    .world
                    .get::<Transform>(e)
                    .map_or(glam::Vec3::ZERO, |t| t.translation);
                Some((tc.terrain_id, pos))
            })
            .collect();

        // A terrain that has gone away should not leave a collider behind.
        let live: std::collections::HashSet<u32> = terrains.iter().map(|(id, _)| *id).collect();
        let stale: Vec<u32> = self
            .terrain_colliders
            .keys()
            .copied()
            .filter(|id| !live.contains(id))
            .collect();
        for id in stale {
            if let Some((_, body)) = self.terrain_colliders.remove(&id) {
                if let Some(p) = self.physics.as_mut() {
                    p.destroy_body(body);
                }
            }
        }

        for (terrain_id, position) in terrains {
            let revision = self
                .renderer
                .as_ref()
                .and_then(|r| r.terrain(terrain_id))
                .map_or(0, |t| t.edit_revision);
            if self
                .terrain_colliders
                .get(&terrain_id)
                .is_some_and(|(rev, _)| *rev == revision)
            {
                continue;
            }

            let Some(renderer) = self.renderer.as_ref() else {
                continue;
            };
            let Some(terrain) = renderer.terrain(terrain_id) else {
                continue;
            };
            let (samples, sample_count, scale) = terrain.heightfield();

            // Drop the old body first: two overlapping static surfaces would
            // fight over every contact.
            if let Some((_, old)) = self.terrain_colliders.remove(&terrain_id) {
                if let Some(p) = self.physics.as_mut() {
                    p.destroy_body(old);
                }
            }

            let Some(physics) = self.physics.as_mut() else {
                continue;
            };
            let body = physics.create_body(RigidBodyDescriptor {
                shape: ColliderShape::HeightField {
                    samples,
                    sample_count,
                    scale,
                },
                position,
                motion_type: MotionType::Static,
                object_layer: somnium_physics::layer::LAYER_NON_MOVING,
                ..Default::default()
            });
            self.terrain_colliders.insert(terrain_id, (revision, body));
            info!("Terrain {terrain_id}: collider rebuilt ({sample_count}x{sample_count} samples)",);
        }
    }

    /// Submit every painted foliage instance (Phase 17F).
    ///
    /// Instances are ordinary draw commands, so they inherit the Phase 15
    /// pipeline — indirect draws, frustum, Hi-Z and per-cluster culling —
    /// without foliage needing to know any of it exists.
    fn submit_foliage(&mut self) {
        let mut counts = somnium_renderer::profiler::FoliageCounters::default();
        let camera_ws = self
            .renderer
            .as_ref()
            .map_or(glam::Vec3::ZERO, |r| r.camera_pos);
        // Where the view looks: ground cover grows round that, not round the camera (WS1-19).
        let forward_ws = self
            .renderer
            .as_ref()
            .map_or(glam::Vec3::NEG_Z, |r| r.view_matrix.inverse().transform_vector3(glam::Vec3::NEG_Z));
        let terrains: Vec<(
            u32,
            glam::Mat4,
            f32,
            f32,
            f32,
            f32,
            somnium_ecs::curve::Curve,
            Option<glam::Vec4>,
        )> = self
            .world
            .entities_with::<TerrainComponent>()
            .filter_map(|e| {
                if crate::is_hidden(&self.world, e) {
                    return None;
                }
                let tc = self.world.get::<TerrainComponent>(e)?;
                let fc = self.world.get::<FoliageComponent>(e)?;
                if !fc.enabled {
                    return None;
                }
                let model = self
                    .world
                    .get::<Transform>(e)
                    .map_or(glam::Mat4::IDENTITY, Transform::to_matrix);
                Some((
                    tc.terrain_id,
                    model,
                    fc.cull_distance,
                    fc.foliage_shadow_distance,
                    fc.lod_distance,
                    fc.impostor_distance,
                    fc.lod_falloff.clone(),
                    self.world
                        .get::<crate::cell_streaming::TerrainStreamingComponent>(e)
                        .map(|s| s.own_area)
                        .filter(|a| *a != glam::Vec4::ZERO),
                ))
            })
            .collect();

        if let Some(r) = self.renderer.as_mut() {
            r.profiler.cpu_begin("Foliage");
        }

        for (
            terrain_id,
            model,
            cull_distance,
            shadow_distance,
            lod_distance,
            impostor_distance,
            lod_falloff,
            own_area,
        ) in terrains
        {
            // Which palette entries this terrain actually uses, so nothing is
            // loaded for a kind that has never been painted. Kept by the
            // terrain's grid, which rebuilds only when its foliage changes.
            let kinds: Vec<u8> = {
                let Some(t) = self.renderer.as_ref().and_then(|r| r.terrain(terrain_id)) else {
                    continue;
                };
                let grid = self.foliage_grids.entry(terrain_id).or_default();
                grid.refresh(t.edit_revision, &t.painted_foliage);
                grid.kinds.clone()
            };
            // Kinds generated round the camera need their meshes as painted ones do.
            let cover_kinds: Vec<u8> =
                self.project_foliage.iter().filter(|(_, e)| e.ground_cover.is_some()).map(|(k, _)| *k).collect();
            for kind in kinds.iter().chain(&cover_kinds) {
                self.ensure_palette_mesh(*kind);
            }

            let Some(t) = self.renderer.as_ref().and_then(|r| r.terrain(terrain_id)) else {
                continue;
            };
            // Phase 17G: reject distant instances before they become draws.
            let camera_local = model.inverse().transform_point3(camera_ws);
            let cull_sq = if cull_distance > 0.0 {
                cull_distance * cull_distance
            } else {
                f32::MAX
            };
            let shadow_sq = if shadow_distance > 0.0 {
                shadow_distance * shadow_distance
            } else {
                f32::MAX
            };
            // Per kind (WS1-6): a palette entry's own draw and shadow distances,
            // else the component's; its LOD distance, looked up here once
            // rather than per instance. A kind with no overrides is tested
            // exactly as before.
            let mut kind_cull = [cull_sq; 256];
            let mut kind_shadow = [shadow_sq; 256];
            let mut kind_lod = [f32::INFINITY; 256];
            let mut kind_reach = [cull_distance; 256];
            for (kind, entry) in &self.project_foliage {
                let k = *kind as usize;
                // Ground cover draws as far as it is generated unless told otherwise.
                if let Some(d) = entry.draw_distance.or(entry.ground_cover.as_ref().map(|g| g.radius)) {
                    (kind_cull[k], kind_reach[k]) = (d * d, d);
                }
                if let Some(s) = entry.shadow_distance {
                    kind_shadow[k] = s * s;
                }
                if let Some(lod) = &entry.lod {
                    kind_lod[k] = lod.distance * lod.distance;
                }
            }
            // Only the ground cells within the farthest kind's reach are visited.
            let reach_sq = kinds.iter().map(|k| kind_cull[*k as usize]).fold(0.0_f32, f32::max);
            let reach = if reach_sq >= f32::MAX { f32::INFINITY } else { reach_sq.sqrt() };
            self.foliage_visit.clear();
            if let Some(grid) = self.foliage_grids.get(&terrain_id) {
                grid.visit([camera_local.x, camera_local.z], reach, |i| self.foliage_visit.push(i));
            }
            let focus_local = crate::ground_cover::view_focus(
                camera_local,
                model.inverse().transform_vector3(forward_ws).normalize_or(glam::Vec3::NEG_Z),
                t.world_height_at(camera_local.x, camera_local.z),
                400.0,
            );
            self.ground_cover.update(terrain_id, t, &self.project_foliage, focus_local, own_area);
            self.foliage_batch.clear();
            let painted = self.foliage_visit.iter().map(|&index| (&t.painted_foliage[index], None));
            let cover = self.ground_cover.instances(terrain_id).iter().map(|c| (&c.instance, Some(c.rotation)));
            for (inst, cover_rotation) in painted.chain(cover) {
                let k = inst.kind as usize;
                counts.candidates = counts.candidates.saturating_add(1);
                // Generated cover is measured from where it grows round; painted kinds from the camera, as before.
                let d = inst.position - if cover_rotation.is_some() { focus_local } else { camera_local };
                // Horizontal distance: flying up should not make ground cover
                // vanish out from under you.
                if d.x * d.x + d.z * d.z > kind_cull[k] {
                    counts.distance_culled = counts.distance_culled.saturating_add(1);
                    continue;
                }
                let Some(Some(parts)) = self.foliage_meshes.get(inst.kind as usize) else {
                    counts.unavailable_mesh = counts.unavailable_mesh.saturating_add(1);
                    continue;
                };
                let far_parts = if d.x * d.x + d.z * d.z > kind_lod[k] {
                    self.foliage_lod_meshes[k].as_ref()
                } else {
                    None
                };
                if far_parts.is_some() {
                    counts.lod_instances += 1;
                }
                let parts = far_parts.unwrap_or(parts);
                // Terrain-local placement composed with the terrain's own
                // transform, so moving the terrain carries its foliage.
                // CONTROL-K: the authored falloff curve, evaluated against
                // normalised horizontal distance. An empty curve is the
                // pre-CONTROL-K behaviour exactly — no multiply at all, not a
                // multiply by one, so an unauthored foliage component cannot
                // change even by a rounding error.
                let horizontal_sq = d.x * d.x + d.z * d.z;
                let scale = if lod_falloff.is_empty() || kind_reach[k] <= 0.0 {
                    inst.scale
                } else {
                    inst.scale * lod_falloff.evaluate(horizontal_sq.sqrt() / kind_reach[k])
                };
                if scale <= 0.0 {
                    counts.scale_culled = counts.scale_culled.saturating_add(1);
                    continue;
                }
                // Yaw then lean. `Ry · Rx` and not the other way round: the
                // lean has to happen in the frame the yaw already chose, or
                // every instance leans due east and the field reads as though
                // one wind flattened it. TSUSHIMA-I stores a single tilt angle
                // for exactly this reason — the random yaw is what makes the
                // random direction.
                let placement = glam::Mat4::from_scale_rotation_translation(
                    glam::Vec3::splat(scale),
                    cover_rotation.unwrap_or_else(|| {
                        glam::Quat::from_rotation_y(inst.yaw) * glam::Quat::from_rotation_x(inst.tilt)
                    }),
                    inst.position,
                );
                // Horizontal, like the draw cull above and for the same
                // reason: climbing a hill should not switch every shadow below
                // you back on.
                let casts = d.x * d.x + d.z * d.z <= kind_shadow[k];
                let dist = (d.x * d.x + d.z * d.z).sqrt();
                // Three mesh LODs. The old "impostor" was an untextured ground
                // plane rotated toward the camera — a black triangle that FSR
                // then ghosted. Past impostor_distance keep the solid parts
                // (trunk / branches). Past lod_distance drop the leaf/twig
                // cutouts. Index-count is only the fallback when the glTF did
                // not mark any part as foliage.
                // A project entry can be a mixed planted patch. Its material
                // parts are not tree LODs: keep all until distance culling.
                let legacy_lod = inst.kind < 128;
                let keep_only = legacy_lod
                    && impostor_distance > 0.0
                    && dist > impostor_distance
                    && parts.len() > 1;
                let drop_heavy = legacy_lod
                    && !keep_only
                    && lod_distance > 0.0
                    && dist > lod_distance
                    && parts.len() > 1;
                let has_leaf = parts.iter().any(|p| p.is_leaf);
                let cheapest = parts
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, p)| p.index_count)
                    .map(|(i, _)| i);
                let heaviest = parts
                    .iter()
                    .enumerate()
                    .max_by_key(|(_, p)| p.index_count)
                    .map(|(i, _)| i);
                let parts_before = self.foliage_batch.len();
                for (i, part) in parts.iter().enumerate() {
                    if keep_only {
                        if has_leaf {
                            if part.is_leaf {
                                continue;
                            }
                        } else if cheapest != Some(i) {
                            continue;
                        }
                    }
                    if drop_heavy {
                        if has_leaf {
                            if part.is_leaf {
                                continue;
                            }
                        } else if heaviest == Some(i) {
                            continue;
                        }
                    }
                    self.foliage_batch
                        .push((*part, model * placement * part.local, casts));
                    counts.submitted_parts = counts.submitted_parts.saturating_add(1);
                    counts.shadow_parts = counts.shadow_parts.saturating_add(u32::from(casts));
                }
                if self.foliage_batch.len() != parts_before {
                    counts.submitted_instances = counts.submitted_instances.saturating_add(1);
                }
            }
            self.foliage_batch.sort_by_key(|(part, _, _)| {
                (part.vertex_offset, part.index_offset, part.material_id)
            });

            if let Some(r) = self.renderer.as_mut() {
                // Kinds kept out of the ray-traced scene (ground cover by default): their meshes still rasterise.
                // Kinds traced only near the camera (their shadow distance, or their own trace distance).
                for (kind, entry) in &self.project_foliage {
                    let reach = if entry.traced() { entry.trace_reach() } else { Some(0.0) };
                    let Some(reach) = reach else { continue };
                    let near = self.foliage_meshes.get(*kind as usize).and_then(Option::as_ref);
                    let far = self.foliage_lod_meshes.get(*kind as usize).and_then(Option::as_ref);
                    for part in near.into_iter().chain(far).flatten() {
                        if reach <= 0.0 {
                            r.exclude_from_tracing(part.vertex_offset);
                        } else {
                            r.limit_tracing(part.vertex_offset, reach);
                        }
                    }
                }
                // Generated cover casts no contact shadows: from the iso camera they read as scribbles (WS1-19d).
                for (kind, entry) in &self.project_foliage {
                    if entry.ground_cover.is_none() {
                        continue;
                    }
                    let near = self.foliage_meshes.get(*kind as usize).and_then(Option::as_ref);
                    let far = self.foliage_lod_meshes.get(*kind as usize).and_then(Option::as_ref);
                    for part in near.into_iter().chain(far).flatten() {
                        r.exclude_from_contact_shadows(part.vertex_offset);
                    }
                }
                for (part, transform, casts_shadow) in self.foliage_batch.drain(..) {
                    r.submit(somnium_renderer::command::DrawCommand {
                        paint: 0,
                        sort_key: somnium_renderer::command::SortKey::new(0, 0, 0),
                        vertex_offset: part.vertex_offset,
                        index_offset: part.index_offset,
                        index_count: part.index_count,
                        material_id: part.material_id,
                        transform,
                        casts_shadow,
                    });
                }
            }
        }
        if let Some(r) = self.renderer.as_mut() {
            r.foliage_submission = counts;
            r.profiler.cpu_end();
        }
    }

    /// Point the brush at the selected entry's own defaults.
    ///
    /// Only the fields the palette has an opinion about. Radius stays where the
    /// author put it, because that is about how they are working rather than
    /// about what they are placing. Slope is not: a cliff face has to be
    /// allowed onto ground the grass default refuses, and that is a fact about
    /// the cliff.
    fn apply_foliage_palette_defaults(&mut self) {
        if let Some(entry) = self.project_foliage.get(&self.foliage_brush.kind) {
            let d = &entry.brush;
            let b = &mut self.foliage_brush;
            b.single = d.single;
            b.density = d.density;
            b.layer = d.layer;
            b.min_layer_weight = d.min_layer_weight;
            b.max_tilt_deg = d.max_tilt_deg;
            b.max_slope_deg = d.max_slope_deg;
            b.scale_min = d.scale_min;
            b.scale_max = d.scale_max;
            return;
        }
        let Some(entry) = FOLIAGE_PALETTE.get(self.foliage_brush.kind as usize) else {
            return;
        };
        let b = &mut self.foliage_brush;
        b.single = entry.single;
        b.density = entry.density;
        b.layer = entry.layer;
        b.min_layer_weight = entry.min_layer_weight;
        b.max_tilt_deg = entry.max_tilt_deg;
        b.max_slope_deg = entry.max_slope_deg;
        b.scale_min = entry.scale_min;
        b.scale_max = entry.scale_max;
    }

    /// Load and upload one palette entry, the first time it is painted.
    fn ensure_palette_mesh(&mut self, kind: u8) {
        if kind >= 128 {
            self.ensure_project_palette_mesh(kind);
            return;
        }
        let idx = kind as usize;
        if idx >= FOLIAGE_PALETTE.len()
            || self.foliage_meshes[idx].is_some()
            || self.foliage_failed[idx]
        {
            return;
        }
        let FoliageEntry { name, path, .. } = FOLIAGE_PALETTE[idx];
        if !somnium_vfs::exists(path) {
            warn!("Foliage: {name} is not installed at {path}");
            return;
        }
        let (Some(renderer), Some(ctx)) = (&mut self.renderer, &self.render_ctx) else {
            return;
        };
        let mut scene = match somnium_asset::load_gltf(path) {
            Ok(s) => s,
            Err(e) => {
                warn!("Foliage: could not load {path}: {e}");
                // Remember the failure. Without this every brush dab retries
                // the import, and a model that cannot load turns each stroke
                // into a stall plus a wall of identical warnings.
                self.foliage_failed[idx] = true;
                return;
            }
        };

        // Which pieces of a palette model are leaves, and what that implies.
        //
        // **The test is "not OPAQUE", not "is BLEND"**, and the difference was
        // half the palette. Poly Haven exports the same kind of plant three
        // ways depending on who authored it: grass and tree leaves come out
        // BLEND, ferns and shrubs and dandelions and nettles come out MASK, and
        // a few arrive OPAQUE with the cut-out in an `*_alpha_*` sidecar that
        // `load_gltf` folds in. Keying on BLEND alone meant a fern was lit as a
        // solid dielectric — no transmission, no two-sidedness, so it was dark,
        // flat, and missing every back face — purely because of which exporter
        // its author used. Nothing about the plant said so.
        //
        // OPAQUE is still excluded, and that is what keeps trunks solid: on
        // every multi-material tree here the bark is OPAQUE and only the leaf
        // material is not.
        //
        // Re-tagging BLEND as MASK is a separate win: left blended it goes
        // through the sorted forward pass — per-object-sorted, no depth write —
        // so blades sort wrongly against each other, cast no shadows, and skip
        // GPU culling. MASK puts them in the visibility buffer where they
        // belong. Models that carry no alpha never fire the cutout and simply
        // gain the opaque path; alpha-carded ones get the clipping for free.
        for m in &mut scene.materials {
            if m.alpha_mode == somnium_asset::AlphaMode::Opaque {
                continue;
            }
            m.alpha_mode = somnium_asset::AlphaMode::Mask;
            if !(m.alpha_cutoff > 0.0 && m.alpha_cutoff < 1.0) {
                m.alpha_cutoff = 0.5;
            }
            // Vegetation lighting: two-sided, translucent, and floored away
            // from the wet-metal sheen a thin dielectric otherwise picks up at
            // night. Deliberately *not* `foliage_card` — see that field's note.
            // These are modelled, atlased plants, and claiming they are cards
            // is what shattered their normals for six phases.
            m.foliage = true;
            m.double_sided = true;
            if m.transmission <= 0.0 {
                m.transmission = 0.5;
            }
        }

        let uploaded = renderer.upload_scene(ctx, &scene);
        if uploaded.is_empty() {
            return;
        }

        // `upload_scene` returns one entry per *primitive*. A glTF node is
        // often several: a sapling is `branches` plus `twigs`, a tree is trunk,
        // branches and leaves. Taking only the biggest primitive planted trees
        // with no trunk, and for the island tree picked a 714k-triangle leaf
        // mesh that renders as nothing.
        //
        // Meanwhile these models are also *collections* — the grass files hold
        // seventeen separate tufts, and instancing all of them would multiply
        // every dab by seventeen. So: group primitives by node, take the one
        // node with the most geometry, and keep all of its primitives.
        //
        // Primitives of one node share that node's transform exactly, which is
        // what the grouping keys on.
        let mut groups: Vec<(glam::Mat4, Vec<&somnium_renderer::renderer::UploadedNode>)> =
            Vec::new();
        for n in &uploaded {
            match groups.iter_mut().find(|(m, _)| *m == n.transform) {
                Some((_, v)) => v.push(n),
                None => groups.push((n.transform, vec![n])),
            }
        }
        let Some((node_xform, parts)) = groups
            .into_iter()
            .max_by_key(|(_, v)| v.iter().map(|n| u64::from(n.index_count)).sum::<u64>())
        else {
            return;
        };

        // The node's own transform is factored out and reapplied per part, so a
        // model authored away from its origin still plants where you click.
        let inv_node = node_xform.inverse();
        let built: Vec<FoliagePart> = parts
            .iter()
            .map(|n| {
                let is_leaf = scene
                    .nodes
                    .iter()
                    .find(|sn| sn.name == n.entity_name)
                    .and_then(|sn| sn.material_index)
                    .and_then(|i| scene.materials.get(i))
                    .is_some_and(|m| {
                        m.foliage
                            || m.alpha_mode != somnium_asset::AlphaMode::Opaque
                            || m.alpha_cutoff > 0.0
                    });
                FoliagePart {
                    vertex_offset: n.vertex_offset,
                    index_offset: n.index_offset,
                    index_count: n.index_count,
                    material_id: n.material_id,
                    local: inv_node * n.transform,
                    is_leaf,
                }
            })
            .collect();
        let tris: u32 = built.iter().map(|p| p.index_count / 3).sum();
        info!(
            "Foliage: loaded {name} ({} parts, {tris} triangles)",
            built.len()
        );
        self.foliage_meshes[idx] = Some(built);
    }

    /// Apply one dab of the foliage brush under the cursor (Phase 17F).
    ///
    /// Returns true when a terrain was hit, so the caller knows the click was
    /// consumed by painting rather than falling through to selection.
    fn paint_foliage_dab(&mut self) -> bool {
        if self
            .selection
            .primary
            .and_then(|e| self.world.get::<FoliageComponent>(e))
            .is_some_and(|f| !f.enabled)
        {
            if !self.foliage_refusal_reported {
                self.foliage_refusal_reported = true;
                if let Some(ui) = &mut self.ui_manager {
                    ui.push_toast(
                        "Foliage is hidden. Enable Visible in the Foliage panel before painting.",
                    );
                }
            }
            return true;
        }
        if let Some(reason) = self.persona_target_reason(true) {
            if let Some(ui) = &mut self.ui_manager {
                ui.push_toast(reason);
            }
            return false;
        }
        let Some(tc) = self.selected_terrain() else {
            return false;
        };
        let Some(model) = self.selected_terrain_model() else {
            return false;
        };
        let Some((origin, dir)) = self.cursor_ray() else {
            return false;
        };

        let brush = self.foliage_brush;
        let erase = self.foliage_erase;
        let seed = self.foliage_stroke_seed;
        self.foliage_stroke_seed = seed.wrapping_add(1);

        let Some(renderer) = self.renderer.as_mut() else {
            return false;
        };
        let Some(terrain) = renderer.terrain_mut(tc.terrain_id) else {
            return false;
        };
        terrain.model = model; // keep the raycast in sync with the entity
        let Some(hit) = terrain.raycast(origin, dir) else {
            return false;
        };
        // `raycast` marches in terrain-local space but transforms the result
        // back to world before returning. Painted instances are stored local,
        // because `submit_foliage` composes them with the terrain's transform —
        // so the hit has to come back down. Skipping this applied the terrain
        // offset twice and dropped every stroke a terrain-width away from the
        // cursor.
        let local_hit = model.inverse().transform_point3(hit);
        let center = [local_hit.x, local_hit.z];

        let before = terrain.painted_foliage.clone();
        if erase {
            let removed = somnium_renderer::terrain::foliage_paint::erase(
                &mut terrain.painted_foliage,
                center,
                brush.radius,
                Some(brush.kind),
            );
            if removed > 0 {
                info!("Foliage: erased {removed}");
            }
            if terrain.painted_foliage != before {
                terrain.edit_revision = terrain.edit_revision.wrapping_add(1);
                self.undo_stack
                    .push_silent(Box::new(crate::editor_commands::FoliageEditCmd::new(
                        tc.terrain_id,
                        before,
                        terrain.painted_foliage.clone(),
                        self.terrain_restore_queue.clone(),
                    )));
                self.scene_dirty = true;
                // The edit layer does not keep painted foliage: Save must say so, as it does for sculpting.
                self.editing.terrain_touched = true;
            }
            return true;
        }

        // The brush needs to read ground heights while writing the instance
        // list, and both live on the terrain. Moving the list out for the
        // duration keeps the borrows disjoint without copying the heightmap.
        let mut painted = std::mem::take(&mut terrain.painted_foliage);
        let report = somnium_renderer::terrain::foliage_paint::paint(
            &mut painted,
            &brush,
            center,
            seed,
            |x, z| terrain.ground_sample(x, z, brush.layer),
        );
        terrain.painted_foliage = painted;
        if terrain.painted_foliage != before {
            terrain.edit_revision = terrain.edit_revision.wrapping_add(1);
            self.undo_stack
                .push_silent(Box::new(crate::editor_commands::FoliageEditCmd::new(
                    tc.terrain_id,
                    before,
                    terrain.painted_foliage.clone(),
                    self.terrain_restore_queue.clone(),
                )));
            self.scene_dirty = true;
            self.editing.terrain_touched = true;
        }
        let total = terrain.painted_foliage.len();
        let entry_name = self.foliage_kind_name(brush.kind).to_owned();
        if report.placed > 0 {
            info!(
                "Foliage: painted {} of {} (total {total})",
                report.placed, entry_name,
            );
        } else if report.refused() {
            self.report_refused_foliage_dab(&entry_name, &brush, &report);
        }
        true
    }

    /// Say why a dab placed nothing, once per stroke.
    ///
    /// # Why this exists
    ///
    /// Thirteen of the twenty-five palette entries carry a layer requirement:
    /// pebbles want gravel, moss wants mossy rock, nettles want mud. Point one
    /// of them at a terrain whose ground is still the default grass and the
    /// brush is *correct* to refuse — and until now the editor's entire
    /// response was nothing. Click, click, click, no instances, no message, no
    /// way to tell a working brush from a broken one.
    ///
    /// Once per stroke, and not once per dab, because a held brush fires with
    /// every mouse-move: a message per dab would be its own bug.
    fn report_refused_foliage_dab(
        &mut self,
        name: &str,
        brush: &somnium_renderer::terrain::foliage_paint::FoliageBrush,
        report: &somnium_renderer::terrain::foliage_paint::PaintReport,
    ) {
        if self.foliage_refusal_reported {
            return;
        }
        self.foliage_refusal_reported = true;
        if report.blocked_by_layer() {
            let layer = somnium_renderer::terrain::textures::LAYER_NAMES
                .get(brush.layer as usize)
                .copied()
                .unwrap_or("that layer");
            warn!(
                "Foliage: {name} needs {layer} painted here — it wants a weight of                  {:.2} and the ground under the brush has at most {:.2}. Paint {layer}                  with the terrain brush first, or lower \"Min layer\" in the Foliage                  Brush section.",
                brush.min_layer_weight, report.best_layer_weight,
            );
        } else {
            warn!(
                "Foliage: {name} placed nothing — the ground under the brush is steeper                  than its {:.0}° limit. Raise \"Max slope\" in the Foliage Brush section                  to allow it.",
                brush.max_slope_deg,
            );
        }
    }

    /// Queue a light gizmo for every light entity (Phase 13E).
    ///
    /// The selected light draws at full brightness so it stands out while being
    /// positioned; the rest are dimmed. Direction follows the same convention as
    /// shading: the light travels along the entity's forward axis (`-Z`).
    fn submit_light_gizmos(&mut self) {
        use somnium_renderer::pass::light_gizmo::{LightGizmoDesc, LightGizmoKind};

        let selected_idx = self.selection.primary.map(|e| e.index());
        // Every frame: lights only, not every entity (16k in the Town).
        let gizmos: Vec<LightGizmoDesc> = self
            .world
            .entities_with::<LightComponent>()
            .filter_map(|e| {
                if crate::is_hidden(&self.world, e) {
                    return None;
                }
                let light = self.world.get::<LightComponent>(e)?;
                let transform = entity_world_matrix(&self.world, e)?;
                let (_, rotation, position) = transform.to_scale_rotation_translation();
                let kind = match light.light_type {
                    LightType::Directional => LightGizmoKind::Directional,
                    LightType::Point | LightType::Rect | LightType::Disc => LightGizmoKind::Point,
                    LightType::Spot | LightType::Tube => LightGizmoKind::Spot,
                };
                Some(LightGizmoDesc {
                    kind,
                    position,
                    direction: rotation.mul_vec3(glam::Vec3::NEG_Z),
                    color: light.color,
                    range: light.range,
                    inner_angle: light.inner_angle,
                    outer_angle: light.outer_angle,
                    selected: selected_idx == Some(e.index()),
                })
            })
            .collect();

        if let Some(r) = self.renderer.as_mut() {
            for g in gizmos {
                r.submit_light_gizmo(g);
            }
        }
    }

    /// Queue attenuation and directivity shapes for authored audio emitters.
    /// Draw every spline as a polyline, with a tick at each control point.
    ///
    /// The curve the author is editing has to be visible before it can be
    /// edited, and the polyline drawn here is the *same* sampling the
    /// nearest-point query uses — so what you see is exactly what the audio
    /// hears, rather than a smooth curve drawn beside a coarse one that is
    /// actually in effect.
    fn submit_spline_gizmos(&mut self) {
        use somnium_renderer::pass::light_gizmo::LineVertex;

        // Selected splines are drawn bright; the rest are dimmed, the same
        // rule the light gizmos already use.
        const BRIGHT: [f32; 3] = [0.30, 0.90, 0.85];
        const DIM: [f32; 3] = [0.13, 0.38, 0.36];

        let mut lines: Vec<LineVertex> = Vec::new();
        // Every frame: splines only, not every entity.
        let entities: Vec<_> = self.world.entities_with::<crate::SplineComponent>().collect();
        for entity in entities {
            let Some(spline) = self.world.get::<crate::SplineComponent>(entity) else {
                continue;
            };
            let flags = self
                .world
                .get::<EditorFlags>(entity)
                .copied()
                .unwrap_or_default();
            if flags.hidden {
                continue;
            }
            let model = self
                .world
                .get::<WorldTransform>(entity)
                .map(|world| world.0)
                .or_else(|| {
                    self.world
                        .get::<Transform>(entity)
                        .map(Transform::to_matrix)
                })
                .unwrap_or(glam::Mat4::IDENTITY);
            let colour = if self.selection.contains(entity) {
                BRIGHT
            } else {
                DIM
            };

            let path: Vec<glam::Vec3> = spline
                .polyline()
                .iter()
                .map(|point| model.transform_point3(*point))
                .collect();
            for pair in path.windows(2) {
                lines.push(LineVertex {
                    position: pair[0].to_array(),
                    color: colour,
                });
                lines.push(LineVertex {
                    position: pair[1].to_array(),
                    color: colour,
                });
            }

            // A cross at each control point, sized in metres rather than in
            // screen space: these mark authored data, and an author needs to
            // see which bend belongs to a point they can move.
            const TICK: f32 = 0.6;
            for point in &spline.points {
                let centre = model.transform_point3(*point);
                for axis in [glam::Vec3::X, glam::Vec3::Y, glam::Vec3::Z] {
                    lines.push(LineVertex {
                        position: (centre - axis * TICK).to_array(),
                        color: colour,
                    });
                    lines.push(LineVertex {
                        position: (centre + axis * TICK).to_array(),
                        color: colour,
                    });
                }
            }
        }

        if !lines.is_empty()
            && let Some(renderer) = self.renderer.as_mut()
        {
            renderer.submit_gizmo_lines(lines);
        }
    }

    fn submit_audio_gizmos(&mut self) {
        use somnium_renderer::pass::light_gizmo::{LightGizmoDesc, LightGizmoKind};

        let selected_idx = self.selection.primary.map(|entity| entity.index());
        // Every frame: emitters only, not every entity.
        let gizmos: Vec<_> = self
            .world
            .entities_with::<crate::AudioEmitterComponent>()
            .filter_map(|entity| {
                if crate::is_hidden(&self.world, entity) {
                    return None;
                }
                let audio = self.world.get::<crate::AudioEmitterComponent>(entity)?;
                let transform = entity_world_matrix(&self.world, entity)?;
                let (_, rotation, position) = transform.to_scale_rotation_translation();
                Some(LightGizmoDesc {
                    kind: if audio.cone_enabled {
                        LightGizmoKind::AudioCone
                    } else {
                        LightGizmoKind::AudioOmni
                    },
                    position,
                    direction: rotation * glam::Vec3::NEG_Z,
                    color: glam::Vec3::new(0.15, 0.85, 1.0),
                    range: audio.max_distance,
                    inner_angle: audio.cone_inner_degrees.to_radians(),
                    outer_angle: audio.cone_outer_degrees.to_radians(),
                    selected: selected_idx == Some(entity.index()),
                })
            })
            .collect();
        if let Some(renderer) = self.renderer.as_mut() {
            for gizmo in gizmos {
                renderer.submit_light_gizmo(gizmo);
            }
        }
    }

    /// Queue every terrain entity for rendering this frame.
    fn submit_terrains(&mut self) {
        let terrains: Vec<(Entity, TerrainComponent, glam::Mat4)> = self
            .world
            .entities_with::<TerrainComponent>()
            .filter_map(|e| {
                // The Outliner's eye means "not drawn", for a terrain exactly
                // as for a mesh.
                if crate::is_hidden(&self.world, e) {
                    return None;
                }
                let tc = self.world.get::<TerrainComponent>(e).copied()?;
                let model = self
                    .world
                    .get::<Transform>(e)
                    .map_or(glam::Mat4::IDENTITY, Transform::to_matrix);
                Some((e, tc, model))
            })
            .collect();
        let mut diagnostics = Vec::with_capacity(terrains.len());
        if let Some(r) = self.renderer.as_mut() {
            for (entity, component, model) in terrains {
                if let Some(terrain) = r.terrain_mut(component.terrain_id) {
                    terrain.configure_virtual_texture(
                        component.virtual_texturing,
                        component.virtual_texture_cache_mib,
                        component.virtual_texture_uploads_per_frame,
                    );
                    let stats = *terrain.virtual_texture.stats();
                    diagnostics.push((
                        entity,
                        stats,
                        terrain.virtual_texture_enabled,
                        terrain.virtual_texture_cache_mib,
                    ));
                }
                r.submit_terrain(component.terrain_id, model);
            }
            // Virtual texturing needs the clipmap, and this loop used to say so
            // by assigning `clipmap.enabled = true` itself. That made it the
            // third writer of one field and, being per-frame, the one that
            // always won -- so the Clipmap checkbox silently did nothing. The
            // requirement is unchanged; it is now expressed once, inside the
            // renderer, against the same `debug_toggles` the checkbox writes.
            r.reconcile_clipmaps();
        }
        for (entity, stats, enabled, cache_mib) in diagnostics {
            if let Some(component) = self.world.get_mut::<TerrainComponent>(entity) {
                component.virtual_texturing = enabled;
                if enabled {
                    component.virtual_texture_cache_mib = cache_mib;
                }
                component.virtual_texture_resident_pages = stats.resident_pages;
                component.virtual_texture_pending_pages = stats.pending_pages;
                component.virtual_texture_hits = stats.hits.min(u64::from(u32::MAX)) as u32;
                component.virtual_texture_misses = stats.misses.min(u64::from(u32::MAX)) as u32;
                component.virtual_texture_evictions =
                    stats.evictions.min(u64::from(u32::MAX)) as u32;
            }
        }
    }

    /// Open a panel in its own OS window, or focus the one already showing it.
    ///
    /// MORROWIND-J step 2. Created here rather than anywhere else because
    /// `create_window` needs an `ActiveEventLoop`, and this is the point in the
    /// frame that has one *and* has just drained the editor's events.
    fn floating_monitors(&self) -> Vec<somnium_ui::floating_layout::MonitorBounds> {
        self.window
            .as_ref()
            .map(|w| {
                w.available_monitors()
                    .map(|m| {
                        let p = m.position();
                        let s = m.size();
                        somnium_ui::floating_layout::MonitorBounds {
                            x: p.x,
                            y: p.y,
                            width: s.width,
                            height: s.height,
                            scale: m.scale_factor(),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
    fn remember_floating_placement(&mut self, kind: somnium_ui::floating::FloatingKind) {
        let Some(w) = self.floating.iter().find(|w| w.kind == kind) else {
            return;
        };
        if w.window.is_maximized() || w.window.is_minimized() == Some(true) {
            return;
        }
        let Ok(p) = w.window.outer_position() else {
            return;
        };
        let size = w.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let scale = w.window.scale_factor().max(0.5);
        self.floating_layout.record(
            kind,
            somnium_ui::floating_layout::Placement {
                x: p.x,
                y: p.y,
                width: size.width as f64 / scale,
                height: size.height as f64 / scale,
            },
        );
    }
    fn maintain_floating_placement(&mut self) {
        self.floating_layout.flush(false);
        if !self.floating_layout.monitor_check_due() || self.floating.is_empty() {
            return;
        }
        let monitors = self.floating_monitors();
        for w in &self.floating {
            if w.window.is_maximized() || w.window.is_minimized() == Some(true) {
                continue;
            }
            let Ok(position) = w.window.outer_position() else {
                continue;
            };
            let size = w.window.inner_size();
            let scale = w.window.scale_factor().max(0.5);
            let actual = somnium_ui::floating_layout::Placement {
                x: position.x,
                y: position.y,
                width: size.width as f64 / scale,
                height: size.height as f64 / scale,
            };
            // Do not fight ordinary drags between screens. Recovery while open
            // applies only when the title bar is completely off every monitor.
            if monitors.iter().any(|m| {
                actual.x as i64 + 64 >= m.x as i64
                    && (actual.x as i64) < m.x as i64 + m.width as i64
                    && actual.y >= m.y
                    && actual.y as i64 + 32 < m.y as i64 + m.height as i64
            }) {
                continue;
            }
            let fixed = actual.recovered(&monitors, w.kind.minimum_size());
            w.window
                .set_outer_position(winit::dpi::PhysicalPosition::new(fixed.x, fixed.y));
            let _ = w
                .window
                .request_inner_size(LogicalSize::new(fixed.width, fixed.height));
            self.floating_layout.record(w.kind, fixed);
        }
    }

    fn float_panel(
        &mut self,
        event_loop: &ActiveEventLoop,
        kind: somnium_ui::floating::FloatingKind,
        at: Option<(f32, f32)>,
    ) {
        if let Some(existing) = self.floating.iter().find(|w| w.kind == kind) {
            // Already open. Raising it is what a user means by asking twice.
            existing.window.focus_window();
            return;
        }
        let Some(ctx) = self.render_ctx.as_ref() else {
            return;
        };
        let (w, h) = kind.default_size();
        let mut placement = self.floating_layout.get(kind);
        if let Some(position) = at.and_then(|at| self.tear_off_position(at)) {
            placement = Some(somnium_ui::floating_layout::Placement {
                x: position.x,
                y: position.y,
                width: placement.map_or(w as f64, |p| p.width),
                height: placement.map_or(h as f64, |p| p.height),
            });
        }
        let mut attrs = WindowAttributes::default()
            .with_title(kind.title())
            .with_inner_size(LogicalSize::new(w, h))
            .with_min_inner_size(LogicalSize::new(
                kind.minimum_size().0,
                kind.minimum_size().1,
            ));
        if let Some(saved) = placement {
            let restored = saved.recovered(&self.floating_monitors(), kind.minimum_size());
            attrs = attrs
                .with_position(winit::dpi::PhysicalPosition::new(restored.x, restored.y))
                .with_inner_size(LogicalSize::new(restored.width, restored.height));
        }
        attrs = apply_brand_icon(attrs);
        if let Some(owner) = self.window.as_ref() {
            attrs = own_window(attrs, owner);
        }
        // The panel is already detached by the time this runs — the manager
        // does that when the command fires. So every failure below has to put
        // it back, or it is in no window at all and there is no control left
        // anywhere to bring it home.
        let window = match event_loop.create_window(attrs) {
            Ok(window) => std::sync::Arc::new(window),
            Err(error) => {
                error!(?error, "could not open a floating window");
                self.dock_panel(kind);
                return;
            }
        };
        let surface = match ctx.instance.create_surface(std::sync::Arc::clone(&window)) {
            Ok(surface) => surface,
            Err(error) => {
                error!(?error, "floating window has no drawable surface");
                self.dock_panel(kind);
                return;
            }
        };
        let size = window.inner_size();
        let mut config = ctx.config.clone();
        config.width = size.width.max(1);
        config.height = size.height.max(1);
        // So `SOMNIUM_FLOAT_PNG` can read this window back. The editor's own
        // surface asks for the same thing for the same reason, and a floating
        // window that could not be looked at without a camera is a floating
        // window nobody can review.
        config.usage |= somnium_ui::wgpu::TextureUsages::COPY_SRC;
        surface.configure(&ctx.device, &config);

        let scale = window.scale_factor() as f32;
        let floating = FloatingWindow {
            kind,
            window,
            surface,
            config,
            scale,
            cursor: winit::dpi::PhysicalPosition::new(0.0, 0.0),
            frames: 0,
            captured: false,
            reported: false,
        };
        // The panel is told its window's size before its first layout, so the
        // first frame is drawn for this window rather than for the default the
        // detach used.
        if let Some(ui) = self.ui_manager.as_mut() {
            ui.resize_floating(kind, floating.logical(), floating.scale);
        }
        floating.window.request_redraw();
        info!(?kind, "floating window opened");
        if std::env::var("SOMNIUM_FLOAT_PNG").is_ok() {
            // Holds `SOMNIUM_CAPTURE_QUIT` open until this window has written
            // its frame, which is always a little after the editor writes its
            // own because this window opened later.
            somnium_renderer::capture::expect_surface_capture();
        }
        self.floating.push(floating);
        if kind.hosts_scene() {
            self.resize_scene_targets();
        }
    }

    /// Where a window torn off at a point in the editor should appear.
    ///
    /// The panel was under the pointer a moment ago and has to still be, or the
    /// gesture reads as the panel vanishing and a window appearing elsewhere.
    /// The cursor lands a little inside the new window's title bar rather than
    /// exactly on its corner, which is where the hand already is.
    fn tear_off_position(&self, at: (f32, f32)) -> Option<winit::dpi::PhysicalPosition<i32>> {
        let origin = self.window.as_ref()?.inner_position().ok()?;
        // Roughly half a title bar in, and a third of the way across a narrow
        // panel. Exactness is not the point: the point is that the window is
        // where the hand is.
        const GRAB_X: f32 = 60.0;
        const GRAB_Y: f32 = 16.0;
        Some(winit::dpi::PhysicalPosition::new(
            origin.x + (at.0 - GRAB_X) as i32,
            origin.y + (at.1 - GRAB_Y) as i32,
        ))
    }

    /// Where the pointer was, on the desktop, when a floating window last saw it.
    ///
    /// `None` when the window has gone or the platform will not say where it
    /// is, which on a drop means "not over the editor" — the safe answer,
    /// because it leaves the panel where the person put it.
    fn floating_cursor_on_screen(
        &self,
        kind: somnium_ui::floating::FloatingKind,
    ) -> Option<(f64, f64)> {
        let window = self.floating.iter().find(|w| w.kind == kind)?;
        // Inner rather than outer: the cursor position is relative to the
        // client area, and on Windows the outer rectangle includes a title bar
        // whose height is not the same on every theme.
        let origin = window.window.inner_position().ok()?;
        Some((
            f64::from(origin.x) + window.cursor.x,
            f64::from(origin.y) + window.cursor.y,
        ))
    }

    /// Whether a point on the desktop is inside the editor's own window.
    fn editor_contains_screen_point(&self, point: (f64, f64)) -> bool {
        self.window
            .as_ref()
            .is_some_and(|window| window_contains_screen_point(window, point))
    }

    /// Whether a point on the desktop is inside one floating panel's window.
    fn floating_contains_screen_point(
        &self,
        kind: somnium_ui::floating::FloatingKind,
        point: (f64, f64),
    ) -> bool {
        self.floating
            .iter()
            .find(|w| w.kind == kind)
            .is_some_and(|w| window_contains_screen_point(&w.window, point))
    }

    /// A panel was carried out of its window and let go: dock it or leave it.
    fn panel_dropped(&mut self, kind: somnium_ui::floating::FloatingKind) {
        let Some(point) = self.floating_cursor_on_screen(kind) else {
            return;
        };
        // Its own window first. A floating panel is always above the editor, so
        // a point inside it belongs to it — and a panel window dropped on top
        // of the editor overlaps it almost always, which would otherwise dock
        // the panel every time the hand let go without leaving.
        if self.floating_contains_screen_point(kind, point) {
            return;
        }
        if !self.editor_contains_screen_point(point) {
            // Dropped on the desktop, which is a window that was moved rather
            // than a panel that was put back.
            return;
        }
        info!(?kind, "panel dropped over the editor; docking it");
        self.remember_floating_placement(kind);
        self.floating_layout.flush(true);
        self.floating.retain(|w| w.kind != kind);
        self.dock_panel(kind);
    }

    /// Return a panel to the dock, wherever the decision was made.
    fn dock_panel(&mut self, kind: somnium_ui::floating::FloatingKind) {
        if let Some(ui) = self.ui_manager.as_mut() {
            ui.set_panel_floating(kind, false);
        }
        if kind.hosts_scene() {
            // The scene comes back to this window, and it is a different size.
            self.resize_scene_targets();
        }
    }

    /// Flip one renderer switch, through the state the renderer actually reads.
    ///
    /// **The bug this exists for.** The Terrain Tools checkboxes used to write
    /// straight to the terrain (`t.hex_tiling = !t.hex_tiling`,
    /// `cm.enabled = !cm.enabled`) while `debug_toggles` — which
    /// [`SomniumRenderer::apply_debug_toggles`] force-writes every one of those
    /// same fields from — kept its own, unchanged opinion. Two sources of truth
    /// for one switch.
    ///
    /// Nothing called `apply_debug_toggles` at runtime, so the divergence sat
    /// there invisibly until DREAMS-B added the first two switches that do
    /// (`dreams_grain`, `dreams_stf`). After that, unchecking **Clipmap** and
    /// then toggling either DREAMS switch silently re-enabled the clipmap —
    /// along with hex tiling, parallax, LOD morph, height blend, macro and
    /// detail fade, all of them snapped back to whatever `debug_toggles` still
    /// believed. The reported symptom was terrain artifacts appearing on a
    /// toggle that has nothing to do with terrain.
    ///
    /// Routing every switch through here also gets the environment override
    /// for free: `set` refuses when a variable owns the switch and says which
    /// one, which the hand-written clipmap arm had to special-case.
    fn toggle_render_switch(&mut self, id: &'static str) {
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        let next = !renderer.debug_toggles.is_on(id);
        // Refuse rather than accept-and-revert. Turning the clipmap off under
        // virtual texturing leaves the terrain shaded from 4x4 placeholder
        // arrays, so the old per-frame code was right to keep it on -- it was
        // only wrong to do it silently, which is indistinguishable from a
        // broken checkbox.
        if id == "terrain_clipmap" && !next && renderer.clipmap_owned_by_virtual_texturing() {
            let states = renderer.debug_toggles.clone();
            if let Some(ui) = self.ui_manager.as_mut() {
                ui.set_render_toggles(states);
                ui.push_toast(
                    "Clipmap is required while virtual texturing is on: the layer                      arrays are placeholders in VT mode and the rings carry the                      real pages.",
                );
            }
            return;
        }
        match renderer.debug_toggles.set(id, next) {
            Ok(()) => {
                renderer.apply_debug_toggles();
                let states = renderer.debug_toggles.clone();
                if let Some(ui) = self.ui_manager.as_mut() {
                    ui.set_render_toggles(states);
                }
                info!(switch = id, on = next, "renderer switch");
            }
            Err(reason) => {
                let states = renderer.debug_toggles.clone();
                if let Some(ui) = self.ui_manager.as_mut() {
                    ui.set_render_toggles(states);
                    ui.push_toast(&reason);
                }
            }
        }
    }

    /// The camera pose, in the units the capture environment variables take.
    ///
    /// Derived from the view matrix rather than from the editor camera,
    /// because the renderer is what this function already has and the two
    /// agree by construction: `EditorCamera::forward_vector` builds the same
    /// vector this reads back out.
    fn camera_readout(renderer: &SomniumRenderer) -> [f32; 5] {
        let m = renderer.view_matrix;
        // Row 2 of a world-to-camera matrix is the camera's backward axis, so
        // forward is its negation. Same derivation  uses.
        let forward = -glam::Vec3::new(m.x_axis.z, m.y_axis.z, m.z_axis.z);
        let forward = forward.normalize_or_zero();
        let pitch = forward.y.clamp(-1.0, 1.0).asin().to_degrees();
        let yaw = forward.z.atan2(forward.x).to_degrees();
        let p = renderer.camera_pos;
        [p.x, p.y, p.z, yaw, pitch]
    }

    /// Route a window event to a floating window, if it belongs to one.
    ///
    /// The main window's handler must not act on a resize that was not its own
    /// — that is the bug a single-window event loop grows the moment it gains a
    /// second window, and it presents as a scissor rectangle validated against
    /// the wrong target. See [`FloatingRoute`] for the case that is not simply
    /// "mine" or "not mine".
    fn floating_window_event(&mut self, id: WindowId, event: &WindowEvent) -> FloatingRoute {
        let Some(index) = self.floating.iter().position(|w| w.window.id() == id) else {
            return FloatingRoute::Main;
        };
        if matches!(
            event,
            WindowEvent::Moved(_) | WindowEvent::Resized(_) | WindowEvent::Focused(false)
        ) {
            self.remember_floating_placement(self.floating[index].kind);
            if matches!(event, WindowEvent::Focused(false)) {
                self.floating_layout.flush(true);
            }
        }
        match event {
            WindowEvent::CloseRequested => {
                // Closing returns the panel to the dock rather than losing it.
                self.remember_floating_placement(self.floating[index].kind);
                self.floating_layout.flush(true);
                let closed = self.floating.remove(index);
                info!(kind = ?closed.kind, "floating window closed");
                self.dock_panel(closed.kind);
            }
            WindowEvent::Resized(size) => {
                if let (Some(ctx), Some(ui)) = (self.render_ctx.as_ref(), self.ui_manager.as_mut())
                {
                    self.floating[index].resize(&ctx.device, ui, size.width, size.height);
                }
                if self.floating[index].kind.hosts_scene() {
                    self.resize_scene_targets();
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                // This window crossed onto a display of another density. The
                // `Resized` that follows re-lays it out; this is the factor
                // that resize has to divide by, so it has to land first.
                self.floating[index].scale = *scale_factor as f32;
                let (kind, scale, logical) = {
                    let w = &self.floating[index];
                    (w.kind, w.scale, w.logical())
                };
                if let Some(ui) = self.ui_manager.as_mut() {
                    ui.resize_floating(kind, logical, scale);
                }
                info!(?kind, scale, "floating window changed display");
            }
            // Everything else is the panel's: pointer, wheel, keys. It reaches
            // the editor's own interface with hit-testing rooted at this
            // panel, so a click here runs exactly the handler a click on the
            // docked panel would have run.
            other => {
                if let WindowEvent::CursorMoved { position, .. } = other {
                    self.floating[index].cursor = *position;
                }
                let kind = self.floating[index].kind;
                let (consumed, detached) = match self.ui_manager.as_mut() {
                    Some(ui) => (
                        ui.process_floating_event(kind, other),
                        ui.is_panel_floating(kind),
                    ),
                    None => (false, false),
                };
                if kind.hosts_scene() && detached && !consumed {
                    // The pointer was over the render rather than over the
                    // bar. A detached viewport is laid out at its window's
                    // origin, so this window's cursor position and
                    // `viewport_physical_rect` are already in the same space
                    // and the editor's tools need no translation to work here.
                    //
                    // `detached` is not redundant with owning the window. The
                    // manager docks the panel on the frame the command runs and
                    // the host closes the window on the next one, so in between
                    // this window is real and its viewport is not. Falling
                    // through then would hand the editor's viewport tools a
                    // pointer position measured in a window they are not in.
                    return FloatingRoute::Viewport;
                }
            }
        }
        FloatingRoute::Handled
    }

    /// Size the renderer's internal targets to whichever window holds the scene.
    ///
    /// MORROWIND-J step 2. The scene is recorded at `render_width` x
    /// `render_height` and lands on a surface; when the viewport floats, that
    /// surface is another window, and targets still sized to the editor's would
    /// render the scene at the wrong resolution and upscale it into a window
    /// that had the pixels all along.
    fn resize_scene_targets(&mut self) {
        let floated = self
            .ui_manager
            .as_ref()
            .is_some_and(|ui| ui.is_panel_floating(somnium_ui::floating::FloatingKind::Viewport));
        let size = if floated {
            self.floating
                .iter()
                .find(|w| w.kind.hosts_scene())
                .map(|w| (w.config.width, w.config.height))
        } else {
            self.render_ctx
                .as_ref()
                .map(|c| (c.config.width, c.config.height))
        };
        // Floating but with no window yet, which is the frame between the
        // command firing and the event loop opening one. The next call catches
        // it, and until then the editor's own targets are the right ones.
        let Some((width, height)) = size else {
            return;
        };
        if let (Some(r), Some(c)) = (&mut self.renderer, &self.render_ctx) {
            let (sw, sh) =
                somnium_renderer::scene_size_for_preset(width, height, self.viewport_resolution);
            r.resize(c, sw, sh);
        }
    }

    /// Take the floating viewport's next swapchain image, if there is one.
    ///
    /// Two conditions, and both matter. The window has to exist, which it does
    /// not for the frame between the command firing and the event loop opening
    /// it; and the panel has to still be floating, which it is not for the
    /// frame between a close and the window being dropped. In either gap the
    /// editor renders the scene into its own window, which is correct — the
    /// dock is holding the viewport in exactly those frames.
    fn acquire_floating_viewport(&mut self) -> Option<AcquiredFrame> {
        use somnium_ui::wgpu;
        let floating = self
            .ui_manager
            .as_ref()?
            .is_panel_floating(somnium_ui::floating::FloatingKind::Viewport);
        if !floating {
            return None;
        }
        let window = self.floating.iter().find(|w| w.kind.hosts_scene())?;
        let output = match window.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex)
            | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
            // Resizing or occluded. The editor draws its own frame without a
            // scene for one frame, which the expanded panels cover.
            _ => return None,
        };
        let view = output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        Some(AcquiredFrame {
            output,
            view,
            size: (window.config.width, window.config.height),
        })
    }

    /// Draw every floating window, after the editor's own frame.
    ///
    /// Nothing is synchronised here and nothing is copied. Each window renders
    /// the panel's own nodes out of the editor's own interface, so a floating
    /// panel cannot fall behind the docked one: there is no second copy of it
    /// to fall behind.
    fn render_floating(&mut self, mut scene_frame: Option<AcquiredFrame>) {
        let Some(ctx) = self.render_ctx.as_ref() else {
            return;
        };
        let Some(ui) = self.ui_manager.as_mut() else {
            return;
        };
        for window in &mut self.floating {
            let frame = if window.kind.hosts_scene() {
                scene_frame.take()
            } else {
                None
            };
            window.render(ui, ctx, frame);
        }
        // Acquired for a viewport window that has closed since. Dropping the
        // image without presenting is how a surface frame is abandoned; leaking
        // it would stall the swapchain within a few frames.
        drop(scene_frame);
    }

    fn handle_editor_event(&mut self, ev: EditorEvent) {
        let remember = matches!(
            &ev,
            EditorEvent::SetLandscapeBrush { live: false, .. }
                | EditorEvent::SetFoliageBrushValue { live: false, .. }
                | EditorEvent::SetTerrainTool(_)
                | EditorEvent::SetTerrainPaintLayer(_)
                | EditorEvent::SelectFoliageKind(_)
                | EditorEvent::ToggleFoliageSingle
                | EditorEvent::ToggleFoliageErase
        );
        self.handle_editor_event_inner(ev);
        if remember {
            crate::authoring_settings::BrushPreferences::capture(
                &self.terrain_brush,
                &self.foliage_brush,
                self.foliage_erase,
            )
            .save();
        }
    }

    fn handle_editor_event_inner(&mut self, ev: EditorEvent) {
        use somnium_ui::{CreateKind, FoliageBrushField as FB, TerrainToolField as TT};

        match ev {
            EditorEvent::AuthoringRequest { method, params } => {
                let result = self.authoring_request(&method, params);
                if let Some(ui) = &mut self.ui_manager {
                    if result.get("ok").and_then(serde_json::Value::as_bool) == Some(false) {
                        let message = result["error"]["message"]
                            .as_str()
                            .unwrap_or("Authoring request failed");
                        ui.push_toast(message);
                    }
                }
            }
            EditorEvent::CreateComponent(name) => self.create_designer_component(&name),
            EditorEvent::DesignerTool(action) => self.run_designer_tool(action),
            EditorEvent::AddComponent(component) => self.edit_selected_components(&component, true),
            EditorEvent::RemoveComponent(component) => self.edit_selected_components(&component, false),
            EditorEvent::ScrubAnimation(time) => {
                if let Ok(entity) = self.animation_selection() {
                    self.animation_authoring.scrub(entity, time);
                }
            }
            EditorEvent::Prefab(action) => {
                self.selection.reconcile();
                let registry = crate::reflect_registry::component_registry();
                let source_before = if matches!(
                    action,
                    somnium_ui::editor_event::PrefabAction::Propagate
                        | somnium_ui::editor_event::PrefabAction::Nest
                ) {
                    self.selection
                        .primary
                        .and_then(|entity| self.world.get::<crate::prefab::PrefabMember>(entity))
                        .and_then(|member| {
                            let path = std::path::PathBuf::from(&member.source);
                            std::fs::read(&path).ok().map(|bytes| (path, bytes))
                        })
                } else {
                    None
                };
                let before = crate::scene_schema::scene_to_json(&mut self.world, &registry);
                match crate::prefab::editor_action(&mut self.world, &mut self.selection, action) {
                    Ok(message) => {
                        if matches!(
                            action,
                            somnium_ui::editor_event::PrefabAction::Instantiate
                                | somnium_ui::editor_event::PrefabAction::Revert
                                | somnium_ui::editor_event::PrefabAction::Propagate
                                | somnium_ui::editor_event::PrefabAction::Nest
                        ) {
                            self.reconstruct_scene_gpu("assets/prefab.somprefab");
                        }
                        let after = crate::scene_schema::scene_to_json(&mut self.world, &registry);
                        let sources = source_before
                            .and_then(|(path, before)| {
                                std::fs::read(&path).ok().map(|after| (path, before, after))
                            })
                            .into_iter()
                            .collect::<Vec<_>>();
                        if before != after
                            || sources.iter().any(|(_, before, after)| before != after)
                        {
                            self.undo_stack.push_silent(Box::new(
                                crate::prefab::PrefabEditCommand::with_sources(
                                    before, after, sources,
                                ),
                            ));
                            self.scene_dirty = true;
                        }
                        if let Some(ui) = &mut self.ui_manager {
                            ui.push_toast(&message);
                        }
                    }
                    Err(error) => {
                        if let Some(ui) = &mut self.ui_manager {
                            ui.push_toast(&error);
                        }
                    }
                }
            }
            EditorEvent::ExportBlockout => {
                let result = (|| -> Result<(), String> {
                    let entity = self.selection.primary.ok_or("Select a blockout entity")?;
                    let blockout = self
                        .world
                        .get::<crate::blockout::BlockoutComponent>(entity)
                        .ok_or("Selection has no Blockout component")?;
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("glTF mesh", &["glb"])
                        .set_directory("assets")
                        .set_file_name("Blockout.glb")
                        .save_file()
                    {
                        blockout.write_glb(&path)?;
                    }
                    Ok(())
                })();
                if let Some(ui) = &mut self.ui_manager {
                    ui.push_toast(
                        &result.map_or_else(|e| e, |()| "Blockout export finished".into()),
                    );
                }
            }
            EditorEvent::OpenAuthoringGraph => {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("Graphs, dialogues and quests", &["somgraph", "somdialogue", "somquest"])
                    .add_filter("Dialogue", &["somdialogue"])
                    .add_filter("Quest", &["somquest"])
                    .add_filter("Authoring graph", &["somgraph"])
                    .set_directory(&self.config.content_root)
                    .pick_file()
                {
                    let result = (|| -> Result<(), String> {
                        if crate::story_authoring::catalogue_for(&path).is_some() {
                            return self.open_story_file(&path);
                        }
                        let bytes = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                        let document: serde_json::Value =
                            serde_json::from_str(&bytes).map_err(|e| e.to_string())?;
                        let catalogue = document["catalogue"]
                            .as_str()
                            .ok_or("Graph has no catalogue")?;
                        let ui = self.ui_manager.as_mut().ok_or("Editor unavailable")?;
                        ui.edit_authoring_graph(catalogue, &bytes)?;
                        ui.set_authoring_graph_source(&path.to_string_lossy());
                        Ok(())
                    })();
                    if let Err(error) = result
                        && let Some(ui) = &mut self.ui_manager
                    {
                        ui.push_toast(&error);
                    }
                }
            }
            EditorEvent::AuthoringGraph {
                catalogue,
                json,
                apply,
                preview,
                source,
            } => {
                let result = self.apply_authoring_graph(
                    &catalogue,
                    &json,
                    apply,
                    preview,
                    source.as_deref(),
                );
                if let Some(ui) = &mut self.ui_manager {
                    let error = result.is_err();
                    let message = result.unwrap_or_else(|e| e);
                    ui.set_authoring_graph_status(&message, error);
                    ui.push_toast(&message);
                }
            }
            EditorEvent::CompleteDrop(request) => {
                use somnium_ui::DropRequest;
                match request {
                    DropRequest::CreateDecal { asset, at } => {
                        let position = glam::Vec3::from(at);
                        let normal = self.terrain_normal_at(position);
                        let transform = crate::decal::placement(position, normal);
                        let runtime_id = self.material_runtime_id(asset);
                        let snapshot = EntitySnapshot {
                            transform: Some(transform),
                            name: Some(Name::new("Decal")),
                            wt: Some(WorldTransform::identity()),
                            decal: Some(crate::decal::DecalComponent::default()),
                            mat: Some(MaterialComponent { asset, runtime_id }),
                            ..EntitySnapshot::default()
                        };
                        // One drop, one undo step — CONTROL-E's rule, and this
                        // is the eighth route through it.
                        let cmd = Box::new(CreateEntityCmd::new(snapshot));
                        self.undo_stack
                            .push(cmd, &mut self.world, &mut self.selection.primary);
                        self.scene_dirty = true;
                        info!("Created decal");
                    }
                    DropRequest::AssignMaterial { asset, entities } => {
                        self.handle_editor_event(EditorEvent::AssignMaterial { entities, asset });
                    }
                    DropRequest::SetAssetField {
                        asset,
                        entity,
                        component,
                        field,
                    } => {
                        self.handle_editor_event(EditorEvent::SetComponentField {
                            entity,
                            component,
                            field,
                            value: somnium_ecs::reflect::ReflectValue::Asset(Some(
                                somnium_ecs::reflect::AssetRef::from_raw(asset.raw()),
                            )),
                            gesture: GestureId(u64::MAX - 1),
                            live: false,
                        });
                    }
                    DropRequest::Reparent { entities, parent } => {
                        match crate::editor_commands::ReparentBatchCmd::new(
                            &mut self.world,
                            entities,
                            parent,
                        ) {
                            Ok(command) => {
                                self.undo_stack.push(
                                    Box::new(command),
                                    &mut self.world,
                                    &mut self.selection.primary,
                                );
                                self.scene_dirty = true;
                            }
                            Err(reason) => {
                                if let Some(ui) = self.ui_manager.as_mut() {
                                    ui.push_toast(&reason);
                                }
                            }
                        }
                    }
                    DropRequest::AttachScripts { assets, entity } => {
                        let paths: Vec<_> = assets
                            .into_iter()
                            .filter_map(|id| {
                                self.asset_gate
                                    .published()
                                    .and_then(|db| db.get(id))
                                    .map(|r| r.absolute_path.clone())
                            })
                            .collect();
                        let mut commands: Vec<Box<dyn crate::editor_commands::EditorCommand>> =
                            Vec::new();
                        for path in paths {
                            match self.scripts.import_script_file(&path) {
                                Ok(asset) => commands.push(Box::new(
                                    crate::editor_commands::AttachScriptCmd::new(
                                        entity.index(),
                                        asset,
                                    ),
                                )),
                                Err(diagnostics) => {
                                    for message in diagnostics.messages {
                                        warn!(%message, "script drop rejected");
                                    }
                                }
                            }
                        }
                        if !commands.is_empty() {
                            self.undo_stack.push(
                                Box::new(crate::editor_commands::CommandGroup::new(
                                    "Attach Scripts",
                                    commands,
                                )),
                                &mut self.world,
                                &mut self.selection.primary,
                            );
                            self.scene_dirty = true;
                        }
                    }
                    DropRequest::LoadScene { asset } => {
                        if let Some(path) = self
                            .asset_gate
                            .published()
                            .and_then(|db| db.get(asset))
                            .map(|r| r.absolute_path.to_string_lossy().into_owned())
                        {
                            self.handle_editor_event(EditorEvent::LoadScene(path));
                        }
                    }
                    DropRequest::SpawnModels { assets, at } => {
                        if let Some(path) = assets
                            .first()
                            .and_then(|id| self.asset_gate.published().and_then(|db| db.get(*id)))
                            .map(|r| r.absolute_path.clone())
                        {
                            self.queue_import_model(path, at);
                        }
                    }
                    DropRequest::ImportExternal { files, folder } => {
                        self.queue_external_import(files, folder)
                    }
                }
            }
            EditorEvent::ModifySelection { id, mode } => {
                let Some(entity) = self.world.find_entity_by_index(id) else {
                    return;
                };
                match mode {
                    somnium_ui::SelectionMode::Replace => {
                        self.selection.set_single(Some(entity));
                    }
                    somnium_ui::SelectionMode::Toggle => self.selection.toggle(entity),
                    somnium_ui::SelectionMode::Range => {
                        let order = std::mem::take(&mut self.outliner_order);
                        self.selection.extend_range(&order, entity);
                        self.outliner_order = order;
                    }
                }
                self.after_selection_change();
            }

            EditorEvent::SelectEntities(ids) => {
                let entities: Vec<_> = ids
                    .into_iter()
                    .filter_map(|idx| self.world.find_entity_by_index(idx))
                    .collect();
                if entities.is_empty() {
                    self.selection.clear();
                } else {
                    self.selection.set_many(entities);
                }
                self.after_selection_change();
            }

            EditorEvent::CopySelected => {
                if self.selection.is_empty() {
                    return;
                }
                self.entity_clipboard =
                    crate::clipboard::EntityClipboard::copy(&self.world, self.selection.as_slice());
                let count = self.entity_clipboard.root_count();
                if let Some(ui) = self.ui_manager.as_mut() {
                    ui.push_toast(&format!("Copied {count}"));
                }
            }

            EditorEvent::PasteClipboard => {
                if self.entity_clipboard.is_empty() {
                    return;
                }
                // Pasting with something selected pastes *into* it, which is
                // what makes Copy/Paste usable for building a hierarchy rather
                // than only for cloning one.
                let parent = self.selection.primary;
                use crate::editor_commands::EditorCommand as _;
                let mut command =
                    crate::clipboard::PasteEntitiesCmd::new(self.entity_clipboard.clone(), parent);
                command.execute(&mut self.world, &mut self.selection.primary);
                let roots = command.roots().to_vec();
                self.undo_stack.push_silent(Box::new(command));
                self.selection.set_many(roots);
                self.after_selection_change();
                self.scene_dirty = true;
            }

            EditorEvent::ToggleEntityFlag {
                entity,
                lock,
                value,
            } => {
                let Some(entity) = self.world.find_entity_by_index(entity) else {
                    return;
                };
                let current = self
                    .world
                    .get::<EditorFlags>(entity)
                    .copied()
                    .unwrap_or_default();
                let mut next = current;
                if lock {
                    next.locked = value.unwrap_or(!current.locked);
                } else {
                    next.hidden = value.unwrap_or(!current.hidden);
                }
                if next == current {
                    return;
                }
                self.undo_stack.push(
                    Box::new(crate::editor_commands::SetEditorFlagsCmd::new(
                        entity, current, next,
                    )),
                    &mut self.world,
                    &mut self.selection.primary,
                );
                // A locked entity keeps its Outliner selection but loses the
                // gizmo, so the viewport stops offering a transform it would
                // refuse to perform.
                self.after_selection_change();
                self.scene_dirty = true;
            }

            EditorEvent::SetSetting {
                component,
                field,
                value,
            } => {
                if let Err(reason) = self.settings.set(component, field, value)
                    && let Some(ui) = self.ui_manager.as_mut()
                {
                    // The "overridden by ..." reason reaches the person, rather than
                    // the control appearing to accept a value it discarded.
                    ui.push_toast(&reason);
                }
                self.apply_settings();
            }

            EditorEvent::SetSettingByName {
                component,
                field_name,
                value,
            } => {
                let Some(field) = self.settings_field_id(component, field_name) else {
                    return;
                };
                self.handle_editor_event(EditorEvent::SetSetting {
                    component,
                    field,
                    value,
                });
            }

            EditorEvent::ToggleSetting {
                component,
                field_name,
            } => {
                let Some(field) = self.settings_field_id(component, field_name) else {
                    return;
                };
                let Some(schema) = self.settings.registry().by_stable_id(component) else {
                    return;
                };
                let (world, entity) = self.settings.world();
                let current =
                    (schema.snapshot)(world, entity).and_then(|record| record.get(&field).cloned());
                let Some(somnium_ecs::reflect::ReflectValue::Bool(value)) = current else {
                    return;
                };
                self.handle_editor_event(EditorEvent::SetSetting {
                    component,
                    field,
                    value: somnium_ecs::reflect::ReflectValue::Bool(!value),
                });
            }

            EditorEvent::ResetAllSettings => {
                for schema in crate::settings::SettingsStore::schemas() {
                    for field in &schema.fields {
                        let _ = self.settings.revert(schema.stable_id, field.id);
                    }
                }
                self.apply_settings();
            }

            EditorEvent::OpenProjectPicker => {
                let Some(folder) = rfd::FileDialog::new()
                    .set_title("Open Game Project (game.project.json)")
                    .pick_folder()
                else {
                    return;
                };
                let result = self.open_editor_project(&folder);
                if let Some(ui) = self.ui_manager.as_mut() {
                    if result.is_ok() {
                        ui.close_welcome();
                    }
                    ui.push_toast(
                        &result.unwrap_or_else(|e| format!("Project could not open: {e}")),
                    );
                }
            }
            EditorEvent::OpenWelcome => self.show_welcome(),
            EditorEvent::OpenProject(folder) => self.open_recent_project(&folder),
            EditorEvent::ForgetRecentProject(folder) => self.forget_recent_project(&folder),
            EditorEvent::SaveProjectThumbnail => self.save_project_thumbnail(),

            EditorEvent::SetDebugView(id) => {
                let Some(view) = somnium_ui::debug::debug_view(id) else {
                    return;
                };
                self.terrain_debug_view = view.code;
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.shading_debug = view.code;
                }
                if let Some(ui) = self.ui_manager.as_mut() {
                    ui.set_active_debug_view(id);
                    ui.push_toast(view.label);
                }
            }

            EditorEvent::ToggleRenderSwitch(id) => self.toggle_render_switch(id),

            EditorEvent::ViewPreset(index) => {
                // A preset frames the selection when there is one and the
                // origin otherwise, so "Top" always looks at something.
                let (centre, radius) = self.focus_target().unwrap_or((glam::Vec3::ZERO, 20.0));
                // The offset direction, from the subject toward the camera.
                let direction = match index {
                    // Straight down is a degenerate yaw, so Top is nudged a
                    // hair off the pole: an exactly vertical look has no
                    // defined heading and the camera would spin on recall.
                    0 => glam::Vec3::new(0.0, 1.0, 0.001).normalize(),
                    1 => glam::Vec3::Z,
                    2 => glam::Vec3::X,
                    _ => glam::Vec3::new(0.6, 0.5, 0.6).normalize(),
                };
                let position = centre + direction * (radius * 3.0);
                let look = (centre - position).normalize_or_zero();
                self.camera_pose_request = Some((
                    position,
                    look.z.atan2(look.x).to_degrees(),
                    look.y.clamp(-1.0, 1.0).asin().to_degrees(),
                ));
            }

            EditorEvent::SetCameraBookmark(slot) => {
                let Some(index) = slot.checked_sub(1).map(usize::from) else {
                    return;
                };
                let Some(renderer) = self.renderer.as_ref() else {
                    return;
                };
                let (width, height) = self.viewport_size();
                let point = ndc_to_world(
                    width * 0.5,
                    height * 0.5,
                    width,
                    height,
                    &renderer.picking_view_proj().inverse(),
                );
                let forward = (point - renderer.camera_pos).normalize_or_zero();
                let yaw = forward.z.atan2(forward.x).to_degrees();
                let pitch = forward.y.clamp(-1.0, 1.0).asin().to_degrees();
                self.camera_bookmarks[index.min(8)] = Some((renderer.camera_pos, yaw, pitch));
                if let Some(ui) = self.ui_manager.as_mut() {
                    ui.push_toast(&format!("Bookmark {slot} set"));
                }
            }

            EditorEvent::RecallCameraBookmark(slot) => {
                let Some(index) = slot.checked_sub(1).map(usize::from) else {
                    return;
                };
                let Some((position, yaw, pitch)) = self.camera_bookmarks[index.min(8)] else {
                    if let Some(ui) = self.ui_manager.as_mut() {
                        ui.push_toast(&format!("Bookmark {slot} is empty"));
                    }
                    return;
                };
                self.camera_pose_request = Some((position, yaw, pitch));
            }

            EditorEvent::ToggleOrbitSelection => {
                self.orbit_selection = !self.orbit_selection;
                if let Some(ui) = self.ui_manager.as_mut() {
                    ui.push_toast(if self.orbit_selection {
                        "Orbit around selection"
                    } else {
                        "Orbit around camera"
                    });
                }
            }

            EditorEvent::OpenPiercingMenu => {
                // Unity 6's affordance, and craft defect C9: in a foliage
                // cluster the thing you want is behind three things you do
                // not, and clicking repeatedly is not a way to reach it.
                self.piercing_candidates = self.entities_under_cursor();
                let rows: Vec<_> = self
                    .piercing_candidates
                    .iter()
                    .map(|entity| {
                        (
                            entity.index(),
                            self.world.get::<Name>(*entity).map_or_else(
                                || format!("Entity {}", entity.index()),
                                |name| name.as_str().to_owned(),
                            ),
                        )
                    })
                    .collect();
                if let Some(ui) = self.ui_manager.as_mut() {
                    ui.open_piercing_menu(rows);
                }
            }

            EditorEvent::PickPierced(index) => {
                if let Some(entity) = self.world.find_entity_by_index(index) {
                    self.selection.set_single(Some(entity));
                    self.after_selection_change();
                }
            }

            EditorEvent::OpenSource { file, line, column } => {
                let source = somnium_ui::log::SourceRef {
                    file: file.clone(),
                    line,
                    column: Some(column),
                    span: (0, 0),
                };
                let template = self.settings.project().external_editor.clone();
                // A configured editor opens at the line — the detail §17.18.6
                // says is the part that matters. Without one the file is
                // revealed instead, because silently doing nothing is how a
                // clickable link becomes a thing people stop clicking.
                match somnium_ui::log::external_editor_command(&template, &source) {
                    Some(parts) => {
                        let (program, arguments) = parts.split_first().expect("non-empty");
                        match std::process::Command::new(program).args(arguments).spawn() {
                            Ok(_) => {}
                            Err(error) => {
                                warn!(%error, "external editor failed to start");
                                if let Some(ui) = self.ui_manager.as_mut() {
                                    ui.push_toast("External editor failed to start");
                                }
                                self.reveal_in_file_browser(&file);
                            }
                        }
                    }
                    None => self.reveal_in_file_browser(&file),
                }
            }

            EditorEvent::CopyText(text) => match copy_to_clipboard(&text) {
                Ok(()) => {
                    if let Some(ui) = self.ui_manager.as_mut() {
                        ui.push_toast("Copied");
                    }
                }
                Err(error) => {
                    warn!(%error, "clipboard write failed");
                    if let Some(ui) = self.ui_manager.as_mut() {
                        ui.push_toast("Could not reach the clipboard");
                    }
                }
            },

            EditorEvent::JumpToHistory(target) => {
                let steps =
                    self.undo_stack
                        .jump_to(target, &mut self.world, &mut self.selection.primary);
                if steps > 0 {
                    self.scene_dirty = true;
                    self.after_selection_change();
                }
            }

            EditorEvent::RequestHistory => {}

            EditorEvent::CancelMarquee => {
                self.marquee = None;
                if let Some(ui) = self.ui_manager.as_mut() {
                    ui.set_marquee(None);
                }
            }

            EditorEvent::SelectAll => {
                let all: Vec<_> = self
                    .world
                    .entities()
                    .filter(|e| self.world.get::<crate::AssetEditSession>(*e).is_none())
                    .collect();
                if all.is_empty() {
                    self.selection.clear();
                } else {
                    self.selection.set_many(all);
                }
                self.after_selection_change();
            }

            EditorEvent::FocusSelection => self.focus_camera_on_selection(),
            EditorEvent::LevelTool(tool) => {
                use somnium_ui::editor_event::LevelTool as L;
                match tool {
                    L::DropToGround => self.drop_selection_to_ground(false),
                    L::AlignToSurface => self.drop_selection_to_ground(true),
                    L::FindFloating => self.find_floating_objects(),
                    L::ToggleHide => self.toggle_hide_selection(),
                    L::Isolate => self.isolate_selection(),
                    L::EndIsolation => self.end_isolation(),
                    L::FindInOutliner => self.reveal_selection_in_outliner(false),
                    L::SelectParent => self.select_parent(),
                    L::SaveSceneAs => self.save_scene_as(),
                    L::CopyIdentity => self.copy_identity(),
                    L::SelectLookedAt => self.select_looked_at(),
                    L::Census => self.census(),
                    L::SelectSameAsset => self.select_same_asset(),
                }
            }

            EditorEvent::RenameSelected => {}

            EditorEvent::RenameEntity { entity, name } => {
                let Some(entity) = self.world.find_entity_by_index(entity) else {
                    return;
                };
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    return;
                }
                let before = self
                    .world
                    .get::<Name>(entity)
                    .map(|name| name.as_str().to_owned())
                    .unwrap_or_default();
                if before == trimmed {
                    return;
                }
                self.undo_stack.push(
                    Box::new(crate::editor_commands::SetNameCmd::new(
                        entity.index(),
                        Name::new(&before),
                        Name::new(trimmed),
                    )),
                    &mut self.world,
                    &mut self.selection.primary,
                );
                self.scene_dirty = true;
            }

            EditorEvent::SelectEntity(opt_idx) => {
                self.selection
                    .set_single(opt_idx.and_then(|idx| self.world.find_entity_by_index(idx)));
                self.after_selection_change();
            }

            EditorEvent::CreateEntity(CreateKind::UiCanvas) => {
                let snapshot = EntitySnapshot {
                    transform: Some(Transform::from_translation(glam::Vec3::ZERO)),
                    name: Some(Name::new("UI Canvas")),
                    wt: Some(WorldTransform::identity()),
                    ui_canvas: Some(UiCanvasComponent::default()),
                    ..EntitySnapshot::default()
                };
                self.undo_stack.push(
                    Box::new(CreateEntityCmd::new(snapshot)),
                    &mut self.world,
                    &mut self.selection.primary,
                );
                self.scene_dirty = true;
                info!("Created runtime UI canvas entity");
            }

            EditorEvent::CreateEntity(CreateKind::VoxelTerrain) => {
                // The voxel world itself is owned by the game layer, which
                // spins its streaming driver up when it sees this component
                // (and tears it down when the entity is deleted).
                let snapshot = EntitySnapshot {
                    spline: None,
                    blockout: None,
                    prefab: None,
                    persistent_id: None,
                    surface_tags: None,
                    reflected: Vec::new(),
                    transform: Some(Transform::from_translation(glam::Vec3::ZERO)),
                    name: Some(Name::new("Voxel Terrain")),
                    light: None,
                    audio: None,
                    mesh: None,
                    mat: None,
                    wt: Some(WorldTransform::identity()),
                    environment: false,
                    decal: None,
                    mesh_kind: None,
                    is_particle_emitter: false,
                    terrain: None,
                    world_partition: None,
                    ui_canvas: None,
                    voxel_terrain: Some(crate::VoxelTerrainComponent::default()),
                    foliage: None,
                    water: None,
                    parent: None,
                    children: None,
                };
                let cmd = Box::new(CreateEntityCmd::new(snapshot));
                self.undo_stack
                    .push(cmd, &mut self.world, &mut self.selection.primary);
                info!("Created voxel terrain entity");
            }

            EditorEvent::CreateEntity(CreateKind::Environment) => {
                if self.world.entities().any(|e| {
                    self.world
                        .get::<crate::time_of_day::TimeOfDayComponent>(e)
                        .is_some()
                }) {
                    warn!("this scene already has an Environment");
                    return;
                }
                let snapshot = EntitySnapshot {
                    transform: Some(Transform::from_translation(glam::Vec3::ZERO)),
                    name: Some(Name::new("Environment")),
                    wt: Some(WorldTransform::identity()),
                    environment: true,
                    ..EntitySnapshot::default()
                };
                let cmd = Box::new(CreateEntityCmd::new(snapshot));
                self.undo_stack
                    .push(cmd, &mut self.world, &mut self.selection.primary);
                info!("Created environment entity");
            }

            EditorEvent::CreateEntity(CreateKind::Terrain) => {
                // Phase 14F-2: terrain is created directly in the engine layer
                // (it needs renderer + render_ctx for GPU resources).
                let Some((renderer, render_ctx)) =
                    self.renderer.as_mut().zip(self.render_ctx.as_ref())
                else {
                    return;
                };
                match crate::create_default_landscape(renderer, render_ctx) {
                    Ok(built) => {
                        let desc = built.preset.terrain;
                        let [wx, wz] = desc.world_size();
                        let cmd = Box::new(CreateLandscapeCmd::new(built.terrain, built.water));
                        self.undo_stack
                            .push(cmd, &mut self.world, &mut self.selection.primary);
                        info!(
                            "Created landscape preset v{} ({}x{} chunks, {:.0}x{:.0} m)",
                            built.preset.version, desc.grid_size[0], desc.grid_size[1], wx, wz,
                        );
                    }
                    Err(error) => warn!("Failed to create default landscape: {error}"),
                }
            }

            EditorEvent::CreateEntity(
                kind @ (CreateKind::Lake | CreateKind::Ocean | CreateKind::Sea | CreateKind::River),
            ) => {
                use crate::WaterBodyKind as K;
                let body = match kind {
                    CreateKind::Ocean => K::Ocean,
                    CreateKind::Sea => K::Sea,
                    CreateKind::River => K::River,
                    _ => K::Lake,
                };
                // A body of water is defined against a terrain: its bounds are
                // terrain-local, and the shader reads that terrain's depth to
                // find the shoreline. Without one there is nothing to be the
                // water *of*.
                let Some((terrain_entity, terrain)) = self
                    .selected_terrain()
                    .map(|component| (self.selection.primary, component))
                    .or_else(|| {
                        self.world.entities().find_map(|entity| {
                            let component = self.world.get::<TerrainComponent>(entity).copied()?;
                            Some((Some(entity), component))
                        })
                    })
                else {
                    warn!(
                        "Create {}: the scene has no terrain to place it on",
                        body.label()
                    );
                    return;
                };
                // Placed in the terrain's own frame rather than parented to it.
                // `respawn` sets a `Parent` component but does not push into the
                // parent's `Children`, and the one place that does — the
                // landscape command — cleans both up on undo. Matching the
                // terrain's transform gets the same local space with none of
                // that bookkeeping to get wrong.
                let placement = terrain_entity
                    .and_then(|entity| self.world.get::<Transform>(entity))
                    .map_or(glam::Vec3::ZERO, |transform| transform.translation);

                let Some((renderer, render_ctx)) =
                    self.renderer.as_mut().zip(self.render_ctx.as_ref())
                else {
                    return;
                };
                let width = terrain.grid_x as f32 * terrain.chunk_cells as f32 * terrain.cell_size;
                let depth = terrain.grid_z as f32 * terrain.chunk_cells as f32 * terrain.cell_size;
                // A river is given a reach across the middle of the terrain
                // rather than the whole of it; the other three fill it, because
                // that is what "the sea" means when you place one.
                let bounds = if body == K::River {
                    [width * 0.25, depth * 0.25, width * 0.75, depth * 0.75]
                } else {
                    [0.0, 0.0, width, depth]
                };
                match crate::landscape::create_water_body(
                    renderer,
                    render_ctx,
                    body,
                    terrain.terrain_id,
                    bounds,
                ) {
                    Ok(mut snapshot) => {
                        snapshot.transform = Some(Transform::from_translation(placement));
                        self.undo_stack.push(
                            Box::new(CreateEntityCmd::new(snapshot)),
                            &mut self.world,
                            &mut self.selection.primary,
                        );
                        info!("Created {} on terrain {}", body.label(), terrain.terrain_id);
                    }
                    Err(error) => warn!("Create {}: {error}", body.label()),
                }
            }

            EditorEvent::CreateEntity(CreateKind::EmptyTerrain) => {
                // Like the Terrain arm above, this has to happen in the engine
                // layer: the terrain's GPU resources are allocated before the
                // entity exists, and the id it hands back is what the component
                // carries.
                let Some((renderer, render_ctx)) =
                    self.renderer.as_mut().zip(self.render_ctx.as_ref())
                else {
                    return;
                };
                let snapshot = crate::landscape::create_empty_terrain(renderer, render_ctx);
                let [wx, wz] = somnium_renderer::terrain::TerrainDescriptor::default().world_size();
                self.undo_stack.push(
                    Box::new(CreateEntityCmd::new(snapshot)),
                    &mut self.world,
                    &mut self.selection.primary,
                );
                info!("Created empty terrain ({wx:.0}x{wz:.0} m, flat, layer 0)");
            }

            EditorEvent::CreateEntity(kind) => {
                let name_str = kind.label();
                let light = match kind {
                    CreateKind::DirectionalLight => Some(LightComponent::directional(
                        crate::light_units::lux::DIRECT_SUNLIGHT,
                    )),
                    CreateKind::PointLight => Some(LightComponent::point(
                        crate::light_units::lumens::BULB_100W,
                        10.0,
                    )),
                    CreateKind::SpotLight => Some(LightComponent::spot(
                        crate::light_units::lumens::FLOODLIGHT,
                        15.0,
                        25.0_f32.to_radians(),
                        35.0_f32.to_radians(),
                    )),
                    CreateKind::RectLight => Some(LightComponent::rect(
                        crate::light_units::lumens::FLOODLIGHT,
                        15.0,
                        0.5,
                        0.25,
                    )),
                    CreateKind::DiscLight => Some(LightComponent::disc(
                        crate::light_units::lumens::FLOODLIGHT,
                        15.0,
                        0.4,
                    )),
                    CreateKind::TubeLight => Some(LightComponent::tube(
                        crate::light_units::lumens::FLOODLIGHT,
                        15.0,
                        0.75,
                        0.04,
                    )),
                    _ => None,
                };
                // A shoreline emitter is an ordinary emitter that happens to
                // carry a path. There is no second component and no second
                // code path: the audio runtime asks where the sound is, and a
                // spline answers "at your nearest point" while everything else
                // answers "at my origin".
                let audio = matches!(kind, CreateKind::AudioEmitter | CreateKind::ShorelineAudio)
                    .then(|| {
                        let mut emitter = crate::AudioEmitterComponent::default();
                        if kind == CreateKind::ShorelineAudio {
                            // A shoreline is heard from far further than a point
                            // source, and it loops: surf does not stop.
                            emitter.max_distance = 120.0;
                            emitter.min_distance = 6.0;
                            emitter.looping = true;
                        }
                        emitter
                    });
                let spline = matches!(kind, CreateKind::Spline | CreateKind::ShorelineAudio)
                    .then(|| crate::SplineComponent::straight(4, 12.0));

                // Determine mesh_kind for procedural mesh entities.
                let mesh_kind = match kind {
                    CreateKind::Cube => Some(MeshKind::Cube),
                    CreateKind::Sphere => Some(MeshKind::Sphere),
                    CreateKind::Plane => Some(MeshKind::Plane),
                    CreateKind::Cylinder => Some(MeshKind::Cylinder),
                    _ => None,
                };

                // Generate and upload mesh geometry if this is a mesh primitive.
                let (mesh, mat) = if let Some(mk) = mesh_kind {
                    if let (Some(renderer), Some(render_ctx)) =
                        (&mut self.renderer, &self.render_ctx)
                    {
                        // Generate procedural geometry.
                        let (verts, idxs) = match mk {
                            MeshKind::Cube => somnium_asset::generate_cube(1.0),
                            MeshKind::Sphere => somnium_asset::generate_sphere(0.5, 32, 16),
                            MeshKind::Plane => somnium_asset::generate_plane(5.0, 1),
                            MeshKind::Cylinder => somnium_asset::generate_cylinder(0.5, 1.0, 32),
                        };

                        // Create or reuse a default material (flat white, mid-roughness).
                        let mat_id = if let Some(id) = self.default_material_id {
                            id
                        } else {
                            let id = renderer.materials_pool.add_material(
                                &render_ctx.queue,
                                somnium_renderer::material::pool::GpuMaterial {
                                    base_color: [0.8, 0.8, 0.8, 1.0],
                                    roughness: 0.5,
                                    metallic: 0.0,
                                    albedo_map: -1,
                                    normal_map: -1,
                                    metallic_roughness_map: -1,
                                    alpha_cutoff: 0.0,
                                    flags: 0,
                                    occlusion_map: -1,
                                    transmission: 0.0,
                                    emissive: [0.0; 3],
                                    emissive_map: -1,
                                    terrain_index: -1,
                                    porosity: 0.5,
                                    normal_scale: 1.0,
                                    height_map: -1,
                                    height_depth: 0.0,
                                    weathering: 0.0,
                                    detile: 0.0,
                                    wind: [0.0; 2],
                                    subsurface: 0.0,
                                    reserved: 0.0,
                                },
                            );
                            self.default_material_id = Some(id);
                            id
                        };

                        // Upload geometry to GPU.
                        let alloc =
                            renderer
                                .geometry
                                .upload_mesh(&render_ctx.queue, &verts, &idxs, mat_id);

                        (
                            Some(MeshComponent {
                                vertex_offset: alloc.vertex_offset,
                                index_offset: alloc.index_offset,
                                index_count: alloc.index_count,
                            }),
                            Some(MaterialComponent {
                                asset: somnium_asset::database::AssetId::NONE,
                                runtime_id: mat_id,
                            }),
                        )
                    } else {
                        (None, None)
                    }
                } else {
                    (None, None)
                };

                let spawn_dist = if light.is_some() || audio.is_some() {
                    5.0
                } else {
                    8.0
                };
                let spawn_dist = if spline.is_some() { 18.0 } else { spawn_dist };
                let (spawn_pos, look, right) =
                    camera_spawn_basis(self.renderer.as_ref(), spawn_dist);
                let rotation = match kind {
                    CreateKind::DiscLight | CreateKind::RectLight | CreateKind::SpotLight => {
                        glam::Quat::from_rotation_arc(glam::Vec3::NEG_Z, look)
                    }
                    CreateKind::TubeLight => {
                        glam::Quat::from_rotation_arc(glam::Vec3::NEG_Z, right)
                    }
                    _ => glam::Quat::IDENTITY,
                };
                let transform = Transform {
                    translation: spawn_pos,
                    rotation,
                    scale: glam::Vec3::ONE,
                };
                let world = WorldTransform(transform.to_matrix());
                let snapshot = EntitySnapshot {
                    spline,
                    blockout: (kind == CreateKind::Blockout)
                        .then(crate::blockout::BlockoutComponent::default),
                    prefab: None,
                    persistent_id: None,
                    surface_tags: None,
                    reflected: Vec::new(),
                    transform: Some(transform),
                    name: Some(Name::new(name_str)),
                    light,
                    audio,
                    mesh,
                    mat,
                    wt: Some(world),
                    environment: false,
                    decal: None,
                    mesh_kind,
                    is_particle_emitter: kind == CreateKind::Particle,
                    terrain: None,
                    world_partition: None,
                    ui_canvas: None,
                    voxel_terrain: None,
                    foliage: None,
                    water: None,
                    parent: None,
                    children: None,
                };
                let cmd = Box::new(CreateEntityCmd::new(snapshot));
                self.undo_stack
                    .push(cmd, &mut self.world, &mut self.selection.primary);
                self.scene_dirty = true;
            }

            EditorEvent::DeleteSelected => {
                // Every selected entity with every part under it. Deleting the primary alone left the rest of a
                // multi-selection, and walking `Children` (sixteen slots) left parts seventeen on standing.
                let roots = self.selection.as_slice().to_vec();
                if !roots.is_empty() {
                    let cmd = Box::new(crate::editor_commands::DeleteSubtreesCmd::new(&mut self.world, &roots));
                    self.undo_stack
                        .push(cmd, &mut self.world, &mut self.selection.primary);
                    self.selection.retain_alive(&self.world);
                    self.selection.reconcile();
                    self.scene_dirty = true;
                    if let Some(r) = &mut self.renderer {
                        r.clear_gizmo();
                    }
                }
            }

            EditorEvent::Undo => {
                if self.undo_stack.undo(&mut self.world, &mut self.selection.primary) {
                    self.scene_dirty = true;
                }
            }

            EditorEvent::Redo => {
                if self.undo_stack.redo(&mut self.world, &mut self.selection.primary) {
                    self.scene_dirty = true;
                }
            }

            EditorEvent::ToggleShadingMode => {
                // Drive the component so the inspector's tick stays truthful;
                // the renderer field is synced from it each frame.
                // Collected first: `entities()` borrows the world immutably and
                // `get_mut` needs it mutably.
                let target = self
                    .world
                    .entities()
                    .find(|e| self.world.get::<PostProcessComponent>(*e).is_some());
                if let Some(e) = target {
                    if let Some(pp) = self.world.get_mut::<PostProcessComponent>(e) {
                        pp.cel_shading = !pp.cel_shading;
                        info!(
                            "Shading mode: {}",
                            if pp.cel_shading { "Cel-Shading" } else { "PBR" },
                        );
                    }
                    return;
                }
                if let Some(r) = &mut self.renderer {
                    r.shading_mode ^= 1;
                    info!(
                        "Shading mode toggled to: {}",
                        if (r.shading_mode & 1) == 1 {
                            "Cel-Shading"
                        } else {
                            "PBR"
                        }
                    );
                }
            }

            EditorEvent::OpenScenePicker => {
                // Both games keep their levels as `scenes/*.scene.json`, which a `.somnium`-only filter hid.
                let start = self
                    .config
                    .project_root
                    .as_ref()
                    .map(|root| root.join("scenes"))
                    .filter(|scenes| scenes.is_dir())
                    .unwrap_or_else(|| self.config.content_root.clone());
                let Some(path) = rfd::FileDialog::new()
                    .set_title("Open Scene")
                    .add_filter("Scene", &["json", "somnium"])
                    .set_directory(&start)
                    .pick_file()
                else {
                    return;
                };
                self.handle_editor_event(EditorEvent::LoadScene(
                    path.to_string_lossy().into_owned(),
                ));
            }

            EditorEvent::AssignAssetToSelection(path) => {
                self.assign_asset_to_selection(std::path::Path::new(&path));
            }

            EditorEvent::SetComponentField {
                entity,
                component,
                field,
                value,
                gesture,
                live,
            } => {
                if !self.world.is_alive(entity) {
                    self.field_gestures.retain(|(g, _), _| *g != gesture);
                    return;
                }
                // CONTROL-F: an edit addressed at the primary is an edit on
                // the whole selection. Details never learns this; it addresses
                // the primary exactly as it always has, and the fan-out
                // happens here, where the selection lives.
                let targets: Vec<somnium_ecs::Entity> =
                    if self.selection.len() > 1 && self.selection.primary == Some(entity) {
                        self.selection
                            .as_slice()
                            .iter()
                            .copied()
                            .filter(|target| self.world.is_alive(*target))
                            .collect()
                    } else {
                        vec![entity]
                    };

                if live {
                    let Some(scope) = SetFieldCmd::scope(component, field) else {
                        warn!("reflected edit addressed an unknown field");
                        return;
                    };
                    for target in &targets {
                        let key = (gesture, *target);
                        if !self.field_gestures.contains_key(&key) {
                            let Some(snapshot) = FieldUndoSnapshot::capture(
                                &self.world,
                                *target,
                                component,
                                field,
                                scope,
                            ) else {
                                warn!("could not capture reflected edit baseline");
                                continue;
                            };
                            self.field_gestures.insert(key, snapshot);
                        }
                        if let Err(error) = SetFieldCmd::apply_live(
                            &mut self.world,
                            *target,
                            component,
                            field,
                            value.clone(),
                        ) {
                            warn!(%error, "rejected reflected live edit");
                            self.field_gestures.remove(&key);
                        }
                    }
                    return;
                }

                let mut baselines: std::collections::HashMap<_, _> = targets
                    .iter()
                    .filter_map(|target| {
                        self.field_gestures
                            .remove(&(gesture, *target))
                            .map(|snapshot| (*target, snapshot))
                    })
                    .collect();
                match crate::editor_commands::SetFieldMultiCmd::new(
                    &self.world,
                    &targets,
                    component,
                    field,
                    value,
                    gesture,
                    |target| baselines.remove(&target),
                ) {
                    Ok(command) => {
                        self.undo_stack.push(
                            Box::new(command),
                            &mut self.world,
                            &mut self.selection.primary,
                        );
                        self.scene_dirty = true;
                    }
                    Err(error) => warn!(%error, "rejected reflected property edit"),
                }
            }

            // CONTROL-L. The context bar and the preset commands both land
            // here. Routed through the one generic field write rather than
            // poking the component, so a scrub from the context bar and a drag
            // in Details produce the same undo entry with the same label.
            EditorEvent::SetTimeOfDayHour { hour, live } => {
                let Some(entity) = self.world.entities().find(|e| {
                    self.world
                        .get::<crate::time_of_day::TimeOfDayComponent>(*e)
                        .is_some()
                }) else {
                    warn!("no Time of Day component in the scene");
                    return;
                };
                let Some(field) = crate::reflect_registry::component_registry()
                    .by_name("somnium.TimeOfDay")
                    .and_then(|schema| schema.fields.iter().find(|f| f.name == "hour"))
                    .map(|f| f.id)
                else {
                    return;
                };
                // One id for the whole scrub, so the drag coalesces into a
                // single undo entry exactly as a Details drag does. `u64::MAX - 2`
                // joins the two sentinels already above; the day scrub is a
                // singleton gesture and cannot overlap another of its own kind.
                self.handle_editor_event(EditorEvent::SetComponentField {
                    entity,
                    component: somnium_ecs::reflect::StableId::new("somnium.TimeOfDay"),
                    field,
                    value: somnium_ecs::reflect::ReflectValue::F64(f64::from(
                        hour.rem_euclid(24.0),
                    )),
                    gesture: GestureId(u64::MAX - 2),
                    live,
                });
            }

            // CONTROL-M / CONTROL-N. Both presets take the same route: mutate
            // a copy, snapshot it through the schema, and push one named
            // `SetComponentCmd`. A weather preset carries its sky with it,
            // because CONTROL-N's exit criterion is *one* preset closing the
            // clouds and starting the rain.
            EditorEvent::SetSkyPreset(id) => {
                let label = somnium_ui::commands::SKY_PRESETS
                    .iter()
                    .find(|(preset, _)| *preset == id)
                    .map_or(id, |(_, label)| *label);
                match self.sky_preset_command(id) {
                    Some(command) => {
                        self.push_environment_preset(vec![command], format!("Sky preset: {label}"))
                    }
                    None => warn!(%id, "no Sky component, or unknown sky preset"),
                }
            }

            EditorEvent::SetWeatherPreset(id) => {
                let label = somnium_ui::commands::WEATHER_PRESETS
                    .iter()
                    .find(|(preset, _)| *preset == id)
                    .map_or(id, |(_, label)| *label);
                let mut commands: Vec<Box<dyn crate::editor_commands::EditorCommand>> = Vec::new();
                let Some(entity) = self.world.entities().find(|e| {
                    self.world
                        .get::<crate::weather::WeatherComponent>(*e)
                        .is_some()
                }) else {
                    warn!("no Weather component in the scene");
                    return;
                };
                let Some(current) = self
                    .world
                    .get::<crate::weather::WeatherComponent>(entity)
                    .copied()
                else {
                    return;
                };
                let mut next = current;
                if !next.apply_preset(id) {
                    warn!(%id, "unknown weather preset");
                    return;
                }
                let Some(values) = Self::stage_component(next) else {
                    return;
                };
                match crate::editor_commands::SetComponentCmd::new(
                    &self.world,
                    entity,
                    somnium_ecs::reflect::StableId::new("somnium.Weather"),
                    values,
                    format!("Weather preset: {label}"),
                ) {
                    Ok(command) => commands.push(Box::new(command)),
                    Err(error) => {
                        warn!(%error, "rejected weather preset");
                        return;
                    }
                }
                if let Some(command) =
                    crate::weather::sky_preset_for(id).and_then(|sky| self.sky_preset_command(sky))
                {
                    commands.push(command);
                }
                self.push_environment_preset(commands, format!("Weather preset: {label}"));
            }

            EditorEvent::SetTerrainToolValue {
                field,
                value,
                live: _,
            } => {
                if matches!(field, TT::AerialDistance) {
                    if let Some(renderer) = &mut self.renderer {
                        renderer.aerial_split = value.clamp(20.0, 4000.0);
                        renderer.classify_pass.aerial_split = renderer.aerial_split;
                    }
                    return;
                }
                let Some(entity) = self.selection.primary else {
                    return;
                };
                match field {
                    TT::PaintLayer => {
                        self.terrain_brush.paint_layer = (value.round().max(0.0) as usize).min(
                            somnium_renderer::terrain::textures::TERRAIN_LAYER_COUNT as usize - 1,
                        );
                    }
                    TT::DebugView => {
                        self.terrain_debug_view = value.round().clamp(0.0, 35.0);
                        if let Some(renderer) = self.renderer.as_mut() {
                            renderer.shading_debug = self.terrain_debug_view;
                        }
                        if let Some(view) = somnium_ui::debug::DEBUG_VIEWS
                            .iter()
                            .find(|view| view.code == self.terrain_debug_view)
                        {
                            if let Some(ui) = self.ui_manager.as_mut() {
                                ui.set_active_debug_view(view.id);
                            }
                        }
                    }
                    TT::TileScale
                    | TT::Relief
                    | TT::Wetness
                    | TT::MacroStrength
                    | TT::MorphStart
                    | TT::SkyVisibility
                    | TT::ReliefTakeover
                    | TT::SplatNoise
                    | TT::SplatNoiseScale
                    | TT::MacroOctaves
                    | TT::DampTint => {
                        let Some(component) = self.world.get::<TerrainComponent>(entity).copied()
                        else {
                            return;
                        };
                        let Some(terrain) = self
                            .renderer
                            .as_mut()
                            .and_then(|renderer| renderer.terrain_mut(component.terrain_id))
                        else {
                            return;
                        };
                        match field {
                            TT::TileScale => {
                                if let Some(layer) =
                                    terrain.layers.get_mut(self.terrain_brush.paint_layer)
                                {
                                    layer.tiling = value.max(0.01);
                                }
                            }
                            TT::Relief => {
                                terrain.parallax_scale = value.clamp(0.0, 4.0);
                                if terrain.parallax_scale > 0.0 {
                                    terrain.parallax_held = terrain.parallax_scale;
                                }
                            }
                            TT::Wetness => terrain.wetness = value.clamp(0.0, 1.0),
                            TT::MacroStrength => terrain.macro_strength = value.clamp(0.0, 1.0),
                            TT::MorphStart => terrain.lod_morph_start = value.clamp(0.0, 1.0),
                            // Phase TSUSHIMA. Every one of these is a strength
                            // whose zero is an exact identity in the shader, so
                            // dragging a slider to its left end gives the
                            // pre-phase image rather than a faint version of the
                            // new one. The upper bounds are the point past which
                            // the term stops describing ground and starts
                            // describing a filter.
                            TT::SkyVisibility => {
                                terrain.sky_visibility_strength = value.clamp(0.0, 1.0);
                            }
                            // Below the near cascade's range there is nothing for
                            // the baked normal to improve on, and past a few
                            // hundred metres the mesh normal it replaces is long
                            // gone anyway.
                            TT::ReliefTakeover => {
                                terrain.relief_takeover = value.clamp(10.0, 600.0);
                            }
                            // Past 1.0 the `4*w*(1-w)` envelope can carry a
                            // weight the whole way across its band, which stops
                            // being an interlocked boundary and becomes a
                            // different boundary.
                            TT::SplatNoise => {
                                terrain.weight_noise_strength = value.clamp(0.0, 1.0);
                            }
                            // Cycles per metre. The upper end is a boundary that
                            // breaks up below the size of one splat texel, which
                            // the splat map cannot resolve and the mip chain
                            // averages away.
                            TT::SplatNoiseScale => {
                                terrain.weight_noise_scale = value.clamp(0.02, 2.0);
                            }
                            TT::MacroOctaves => {
                                terrain.macro_octave_scale = value.clamp(0.0, 4.0);
                            }
                            TT::DampTint => terrain.skyvis_tint = value.clamp(0.0, 4.0),
                            _ => unreachable!(),
                        }
                    }
                    TT::AerialDistance => unreachable!(),
                }
            }

            EditorEvent::SetFoliageBrushValue {
                field,
                value,
                live: _,
            } => {
                if !value.is_finite() {
                    return;
                }
                let brush = &mut self.foliage_brush;
                match field {
                    FB::Density => brush.density = value.clamp(0.0, 40.0),
                    FB::Radius => brush.radius = value.clamp(0.25, 200.0),
                    FB::MaxSlope => brush.max_slope_deg = value.clamp(0.0, 90.0),
                    FB::Kind => {
                        let kind = value.round().clamp(0.0, 255.0) as u8;
                        if (kind as usize) < FOLIAGE_PALETTE.len()
                            || self.project_foliage.contains_key(&kind)
                        {
                            brush.kind = kind;
                        }
                        // The same entry defaults `SelectFoliageKind` applies.
                        // Two ways to change one field that behave differently
                        // is how a slider ends up painting pebbles with a
                        // tree's brush.
                        self.apply_foliage_palette_defaults();
                        return;
                    }
                    FB::ScaleMin => {
                        brush.scale_min = value.clamp(0.01, 1000.0);
                        brush.scale_max = brush.scale_max.max(brush.scale_min);
                    }
                    FB::ScaleMax => {
                        brush.scale_max = value.clamp(0.01, 1000.0);
                        brush.scale_min = brush.scale_min.min(brush.scale_max);
                    }
                    // 0 switches the layer test off entirely, which is what
                    // every pre-TSUSHIMA brush had and what someone reaches for
                    // when the log says a dab was refused for its ground.
                    FB::MinLayerWeight => brush.min_layer_weight = value.clamp(0.0, 1.0),
                }
            }

            EditorEvent::SaveScene => self.save_scene_edits(),
            EditorEvent::NewScene => {
                info!("Creating new scene");
                self.reset_editing(None);
                self.animation_authoring
                    .clear(&mut self.world, self.physics.as_mut());
                self.navigation_editor.clear(&mut self.world);
                self.animation_event_owner = None;
                // Clear the world
                let all_entities: Vec<somnium_ecs::Entity> = self
                    .world
                    .entities()
                    .filter(|e| self.world.get::<crate::AssetEditSession>(*e).is_none())
                    .collect();
                for e in all_entities {
                    self.world.despawn(e);
                }
                self.selection.primary = None;
                self.material_sessions.clear();
                self.material_asset_target = None;
                if let Some(ui) = &mut self.ui_manager {
                    ui.reset_inspector_baseline();
                }
                if let Some(r) = &mut self.renderer {
                    r.clear_gizmo();
                }
                // Spawn a default directional light
                let light_rot = glam::Quat::from_euler(
                    glam::EulerRot::YXZ,
                    (-30.0_f32).to_radians(),
                    (-35.0_f32).to_radians(),
                    0.0,
                );
                self.world.spawn((
                    Transform {
                        translation: glam::Vec3::ZERO,
                        rotation: light_rot,
                        scale: glam::Vec3::ONE,
                    },
                    LightComponent::directional(crate::light_units::lux::DIRECT_SUNLIGHT),
                    Name::new("SunLight"),
                    WorldTransform::identity(),
                ));
                self.world.spawn((
                    Transform {
                        translation: glam::Vec3::new(0.0, 2.0, 8.0),
                        rotation: look_rotation_neg_z(glam::Vec3::NEG_Z),
                        scale: glam::Vec3::ONE,
                    },
                    Name::new("Camera"),
                    WorldTransform::identity(),
                    CameraSettingsComponent::from_env(),
                ));
                self.world.spawn((
                    Transform::from_translation(glam::Vec3::ZERO),
                    Name::new("Post Processing"),
                    WorldTransform::identity(),
                    PostProcessComponent::default(),
                ));
                self.undo_stack = UndoStack::new(128);
                self.scene_dirty = false;
            }

            EditorEvent::DuplicateSelected => {
                if self.selection.is_empty() {
                    return;
                }
                // The whole object, every part (an imported model's root alone is an empty shell), beside its
                // original: the clipboard's subtree copy, under the original's parent, as one undo step.
                let mut clipboard =
                    crate::clipboard::EntityClipboard::duplicate(&self.world, self.selection.as_slice());
                let (renderer, render_ctx) = (&mut self.renderer, &self.render_ctx);
                clipboard.for_each_snapshot_mut(|snapshot, root| {
                    if root {
                        // Offset the duplicate slightly so it's visible.
                        if let Some(transform) = snapshot.transform.as_mut() {
                            transform.translation += glam::Vec3::X;
                        }
                        let name = snapshot.name.as_ref().map_or_else(|| "Entity".to_owned(), |n| n.as_str().to_owned());
                        snapshot.name = Some(Name::new(&format!("{name}_copy")));
                    }
                    // Terrains are not duplicated — two entities sharing one terrain_id would draw the same
                    // terrain twice. Nor is the scene's environment, or what was painted onto the original.
                    snapshot.environment = false;
                    snapshot.terrain = None;
                    snapshot.world_partition = None;
                    snapshot.ui_canvas = None;
                    snapshot.voxel_terrain = None;
                    snapshot.foliage = None;
                    if let Some(component) = snapshot.water.as_mut()
                        && let (Some(renderer), Some(render_ctx)) = (renderer.as_mut(), render_ctx.as_ref())
                    {
                        component.water_id = renderer.allocate_water_body_id();
                        if let Err(error) = renderer.ensure_water_body(render_ctx, component.descriptor()) {
                            warn!("Failed to duplicate water data: {error}");
                        }
                    }
                });
                let count = clipboard.root_count();
                use crate::editor_commands::EditorCommand as _;
                let mut command = crate::clipboard::PasteEntitiesCmd::new(clipboard, None);
                command.execute(&mut self.world, &mut self.selection.primary);
                let roots = command.roots().to_vec();
                self.undo_stack.push_silent(Box::new(command));
                self.selection.set_many(roots);
                self.after_selection_change();
                self.scene_dirty = true;
                info!("Duplicated {count} object(s) with their parts");
            }

            EditorEvent::LoadScene(path) => self.load_scene_file(&path),

            EditorEvent::SetLandscapeBrush {
                field,
                value,
                live: _,
            } => {
                if value.is_finite() {
                    match field {
                        0 => self.terrain_brush.radius = value.clamp(0.5, 128.0),
                        1 => self.terrain_brush.strength = value.clamp(0.05, 1.0),
                        2 => self.terrain_brush.hardness = value.clamp(0.0, 1.0),
                        _ => {}
                    }
                }
            }

            EditorEvent::SetTerrainTool(tool) => {
                self.set_terrain_tool(tool);
            }

            EditorEvent::SetTerrainPaintLayer(layer) => {
                self.terrain_brush.paint_layer = (layer as usize)
                    .min(somnium_renderer::terrain::textures::TERRAIN_LAYER_COUNT as usize - 1);
                self.set_terrain_tool(5);
            }

            EditorEvent::ToggleTerrainPaint => {
                let already = self.terrain_edit_active
                    && self.terrain_brush.mode == BrushMode::Paint
                    && !self.foliage_paint_active;
                if already {
                    self.terrain_edit_active = false;
                    info!("Terrain paint: off");
                } else {
                    self.set_terrain_tool(5);
                    info!("Terrain paint: ON");
                }
            }

            EditorEvent::ToggleTerrainHex => self.toggle_render_switch("hex_tiling"),

            EditorEvent::ToggleTerrainParallax => self.toggle_render_switch("terrain_parallax"),

            // Phase TSUSHIMA-B/C/E. These three are enabled by their baked map
            // being *bound* rather than by a strength, so they are checkboxes
            // and not sliders: unbinding is the exact pre-phase behaviour,
            // where a strength of zero would still be a texture fetch and a
            // multiply by one.
            EditorEvent::ToggleTerrainHorizonShadow => {
                self.toggle_terrain_baked_map(|t| &mut t.horizon_shadow);
            }
            EditorEvent::ToggleTerrainSkyVisibility => {
                self.toggle_terrain_baked_map(|t| &mut t.sky_visibility);
            }
            EditorEvent::ToggleTerrainReliefNormal => {
                self.toggle_terrain_baked_map(|t| &mut t.relief_normal);
            }

            // The environment override and the refresh-on-enable that used to
            // be written out here both live in the shared path now: `set`
            // refuses when `SOMNIUM_TERRAIN_CLIPMAP` owns the switch, and
            // `apply_debug_toggles` invalidates the rings on a false-to-true
            // transition.
            EditorEvent::ToggleTerrainClipmap => self.toggle_render_switch("terrain_clipmap"),

            EditorEvent::SetCpuFrustum(on) => {
                if SomniumRenderer::cpu_frustum_env_off() {
                    info!("CPU frustum cull: forced off (SOMNIUM_CPU_FRUSTUM=0)");
                    if let Some(r) = &mut self.renderer {
                        r.set_cpu_frustum(false);
                    }
                } else {
                    let target = self
                        .world
                        .entities()
                        .find(|e| self.world.get::<CameraSettingsComponent>(*e).is_some());
                    if let Some(e) = target {
                        if let Some(cam) = self.world.get_mut::<CameraSettingsComponent>(e) {
                            cam.frustum_cull = on;
                        }
                    }
                    if let Some(r) = &mut self.renderer {
                        r.set_cpu_frustum(on);
                    }
                    info!("CPU frustum cull: {}", if on { "on" } else { "off" });
                }
            }

            // Phase DOOM-F. The component is the source of truth so the setting
            // survives a scene save; the renderer is told the same frame so the
            // checkbox has a visible effect rather than waiting for a resize.
            EditorEvent::SetDynamicResolution(on) => {
                let target = self
                    .world
                    .entities()
                    .find(|e| self.world.get::<CameraSettingsComponent>(*e).is_some());
                let mut settings = (on, 1000.0 / 60.0, 0.67);
                if let Some(e) = target
                    && let Some(cam) = self.world.get_mut::<CameraSettingsComponent>(e)
                {
                    cam.dynamic_resolution = on;
                    settings = (on, cam.dynamic_target_ms, cam.dynamic_floor);
                }
                if let (Some(r), Some(c)) = (&mut self.renderer, &self.render_ctx) {
                    r.set_dynamic_resolution(c, settings.0, settings.1, settings.2);
                }
                info!(
                    "Dynamic resolution: {} (target {:.2} ms, floor {:.0}%)",
                    if on { "on" } else { "off" },
                    settings.1,
                    settings.2 * 100.0
                );
            }

            // Phase DOOM-E/B/C. All four are renderer-side switches with no
            // scene state behind them, so unlike Dynamic Resolution there is no
            // component to keep in step — the renderer is the source of truth.
            EditorEvent::SetTerrainAerial(on) => {
                if let Some(r) = &mut self.renderer {
                    r.aerial_split_enabled = on;
                    info!(
                        "Aerial terrain LOD: {} (past {:.0} m)",
                        if on { "on" } else { "off" },
                        r.aerial_split
                    );
                }
            }
            EditorEvent::SetTerrainAerialHeroBank(on) => {
                if let Some(r) = &mut self.renderer {
                    r.aerial_hero_bank = on;
                    info!(
                        "Aerial terrain layer scan: {}",
                        if on { "16 (hero bank)" } else { "full" }
                    );
                }
            }
            EditorEvent::SetPixelCensus(on) => {
                if let Some(r) = &mut self.renderer {
                    r.census_pass.enabled = on;
                    info!("Pixel census: {}", if on { "on" } else { "off" });
                }
            }
            EditorEvent::SetShadeBins(on) => {
                if let Some(r) = &mut self.renderer {
                    r.classify_pass.enabled = on;
                    info!("Tile-binned shading: {}", if on { "on" } else { "off" });
                }
            }

            EditorEvent::ToggleTerrainMorph => self.toggle_render_switch("terrain_lod_morph"),

            EditorEvent::SetCameraSpeed(normalized) => {
                self.camera_speed_norm = normalized.clamp(0.0, 1.0);
                let speed = crate::camera_speed_from_normalized(self.camera_speed_norm);
                if let Some(ui) = &mut self.ui_manager {
                    ui.update_camera_speed(self.camera_speed_norm, speed);
                }
            }

            EditorEvent::SetViewportResolution(idx) => {
                self.viewport_resolution = idx as usize;
                self.resize_scene_targets();
                let (sw, sh) = self.renderer.as_ref().map_or((0, 0), |r| r.scene_extent());
                let label = somnium_renderer::VIEWPORT_RESOLUTION_LABELS
                    .get(self.viewport_resolution)
                    .copied()
                    .unwrap_or("Native");
                info!("Viewport 3D {label} ({sw}×{sh})");
            }

            // ── Phase 16-D: scripting ────────────────────────────────────
            EditorEvent::AttachScript(path) => self.attach_script(&std::path::PathBuf::from(path)),

            EditorEvent::CreateScript => self.create_script(),

            EditorEvent::DetachScript(index) => {
                self.push_script_command(|entity| {
                    Box::new(crate::editor_commands::DetachScriptCmd::new(entity, index))
                });
            }

            EditorEvent::ReorderScript { index, delta } => {
                let Some(count) = self.selected_script_count() else {
                    return;
                };
                let target = i64::try_from(index).unwrap_or(0) + i64::from(delta);
                if target < 0 || target >= i64::try_from(count).unwrap_or(0) {
                    // Already at the end of the list. Silently doing
                    // nothing is right here — the arrow is visible on every
                    // row and clamping is what a list is expected to do.
                    return;
                }
                let to = usize::try_from(target).unwrap_or(0);
                self.push_script_command(|entity| {
                    Box::new(crate::editor_commands::ReorderScriptCmd::new(
                        entity, index, to,
                    ))
                });
            }

            EditorEvent::SetScriptEnabled { index, enabled } => {
                self.push_script_command(|entity| {
                    Box::new(crate::editor_commands::SetScriptEnabledCmd::new(
                        entity, index, enabled,
                    ))
                });
            }

            EditorEvent::SetScriptNumber {
                index,
                field,
                value,
                live,
            } => {
                self.set_script_property(
                    index,
                    field,
                    somnium_script::value::ScriptValue::F64(f64::from(value)),
                    live,
                );
            }

            EditorEvent::SetScriptBool {
                index,
                field,
                value,
            } => {
                self.set_script_property(
                    index,
                    field,
                    somnium_script::value::ScriptValue::Bool(value),
                    false,
                );
            }

            EditorEvent::CreateContentFolder { parent, name } => {
                let Some(path) = self.content_target(&parent, &name, None) else {
                    return;
                };
                match std::fs::create_dir(&path) {
                    Ok(()) => {
                        info!("Created {}", path.display());
                        self.after_content_change(&format!(
                            "Created folder {}",
                            path.file_name().unwrap_or_default().to_string_lossy()
                        ));
                    }
                    Err(error) => self.report_content_error(&path, &error.to_string()),
                }
            }

            EditorEvent::CreateContentScript { parent, name } => {
                let Some(path) = self.content_target(&parent, &name, Some("luau")) else {
                    return;
                };
                match std::fs::write(&path, crate::script_host::NEW_SCRIPT_TEMPLATE) {
                    Ok(()) => {
                        info!("Created {}", path.display());
                        // Import it straight away and attach it if
                        // something is selected. Creating a script and
                        // then having to find it in the drawer to attach
                        // it is two steps where one will do.
                        self.attach_script(&path);
                        self.after_content_change(&format!(
                            "Created {}",
                            path.file_name().unwrap_or_default().to_string_lossy()
                        ));
                    }
                    Err(error) => self.report_content_error(&path, &error.to_string()),
                }
            }

            EditorEvent::InspectMaterial(path) => self.inspect_material_asset(path),
            EditorEvent::CreateContentMaterial { parent, name } => {
                let Some(path) = self.content_target(&parent, &name, Some("sommat")) else {
                    return;
                };
                match somnium_asset::material::create_material(&path) {
                    Ok(_) => {
                        info!("Created {}", path.display());
                        self.inspect_material_asset(path.clone());
                        if let Some(ui) = &mut self.ui_manager {
                            ui.select_content(path.clone(), false);
                        }
                        self.next_asset_scan = std::time::Instant::now();
                        self.asset_scan_stamp = None;
                        self.after_content_change(&format!(
                            "Created {}",
                            path.file_name().unwrap_or_default().to_string_lossy()
                        ));
                    }
                    Err(error) => self.report_content_error(&path, &error),
                }
            }

            EditorEvent::RenameContentItem { path, name } => {
                let from = std::path::PathBuf::from(path);
                let leaf = name.trim();
                if leaf.is_empty() || leaf.contains(['/', '\\']) {
                    self.report_content_error(&from, "a name cannot contain a path separator");
                    return;
                }
                // Keep the extension if the author did not retype it, so
                // renaming `Player.luau` to `Character` does not quietly
                // produce a file the importer no longer recognises.
                let mut target = from.with_file_name(leaf);
                if let (Some(old), None) = (from.extension(), target.extension()) {
                    target.set_extension(old);
                }
                if target == from {
                    return;
                }
                if target.exists() {
                    self.report_content_error(&target, "something with that name is already here");
                    return;
                }
                match std::fs::rename(&from, &target) {
                    Ok(()) => {
                        info!("Renamed {} to {}", from.display(), target.display());
                        // A script's asset id is derived from its path, so
                        // a rename makes a *different* asset. Attachments
                        // that named the old one now reference something
                        // that is not there, and say so in the panel —
                        // which is honest, and better than silently
                        // re-pointing them at a file the author may have
                        // meant to fork.
                        if from
                            .extension()
                            .is_some_and(|e| e.eq_ignore_ascii_case("luau"))
                        {
                            let _ = self.scripts.import_script_file(&target);
                            self.drain_script_output();
                        }
                        self.after_content_change(&format!(
                            "Renamed to {}",
                            target.file_name().unwrap_or_default().to_string_lossy()
                        ));
                    }
                    Err(error) => self.report_content_error(&from, &error.to_string()),
                }
            }

            EditorEvent::ShowContentItemInFolder(path) => {
                let path = std::path::PathBuf::from(path);
                if let Err(error) = reveal_in_file_browser(&path) {
                    self.report_content_error(&path, &error);
                }
            }

            EditorEvent::DuplicateContentItem(path) => {
                let from = std::path::PathBuf::from(path);
                if !from.starts_with(&self.config.content_root) || !from.exists() {
                    self.report_content_error(&from, "only something in the project's content can be duplicated");
                    return;
                }
                let target = duplicate_name(&from);
                match copy_content(&from, &target) {
                    Ok(()) => {
                        info!("Duplicated {} to {}", from.display(), target.display());
                        if let Some(ui) = &mut self.ui_manager {
                            ui.select_content(target.clone(), false);
                        }
                        self.next_asset_scan = std::time::Instant::now();
                        self.asset_scan_stamp = None;
                        self.after_content_change(&format!(
                            "Made {}",
                            target.file_name().unwrap_or_default().to_string_lossy()
                        ));
                    }
                    Err(error) => self.report_content_error(&from, &error.to_string()),
                }
            }

            EditorEvent::DeleteContentItem(path) => {
                let path = std::path::PathBuf::from(path);
                // Never the content root itself, never anything outside it.
                if !path.starts_with(&self.config.content_root) || path == self.config.content_root {
                    self.report_content_error(&path, "only something in the project's content can be deleted");
                    return;
                }
                match move_to_recycle_bin(&path) {
                    Ok(()) => {
                        info!("Moved {} to the Recycle Bin", path.display());
                        self.next_asset_scan = std::time::Instant::now();
                        self.asset_scan_stamp = None;
                        self.after_content_change(&format!(
                            "Moved {} to the Recycle Bin",
                            path.file_name().unwrap_or_default().to_string_lossy()
                        ));
                    }
                    Err(error) => self.report_content_error(&path, &error),
                }
            }

            EditorEvent::FloatPanel(kind, at) => self.pending_float.push((kind, at)),

            EditorEvent::PanelDropped(kind) => self.panel_dropped(kind),

            EditorEvent::ClosePanelWindow(kind) => {
                self.remember_floating_placement(kind);
                self.floating_layout.flush(true);
                self.floating.retain(|w| w.kind != kind);
                self.dock_panel(kind);
            }

            EditorEvent::SaveLocalisation => self.save_localisation(),

            EditorEvent::ExportLocalisationCsv => self.export_localisation_csv(),

            EditorEvent::EditContentAsset(path) => {
                let path = std::path::PathBuf::from(path);
                if let Err(error) = edit_content_asset(&path) {
                    self.report_content_error(&path, &error);
                }
            }

            EditorEvent::MakeAssetUnique {
                source,
                entity,
                component,
                field,
            } => {
                let source = std::path::PathBuf::from(source);
                let target = somnium_asset::material::unique_sibling(&source);
                match std::fs::copy(&source, &target) {
                    Ok(_) => {
                        let relative = target
                            .strip_prefix(&self.config.content_root)
                            .unwrap_or(&target);
                        let asset = somnium_ecs::reflect::AssetRef::from_raw(
                            somnium_asset::database::AssetId::from_relative_path(relative).raw(),
                        );
                        self.handle_editor_event(EditorEvent::SetComponentField {
                            entity,
                            component,
                            field,
                            value: somnium_ecs::reflect::ReflectValue::Asset(Some(asset)),
                            gesture: GestureId(u64::MAX),
                            live: false,
                        });
                        self.next_asset_scan = std::time::Instant::now();
                        self.asset_scan_stamp = None;
                        if let Some(ui) = self.ui_manager.as_mut() {
                            ui.push_toast("Made unique asset copy");
                        }
                    }
                    Err(error) => self.report_content_error(&source, &error.to_string()),
                }
            }

            EditorEvent::AssignMaterial { entities, asset } => {
                let command = AssignMaterialCmd::new(&self.world, entities, asset);
                self.undo_stack.push(
                    Box::new(command),
                    &mut self.world,
                    &mut self.selection.primary,
                );
                self.scene_dirty = true;
            }

            EditorEvent::ReloadScripts => {
                let (ok, failed) = self.scripts.reload_all_from_disk();
                self.drain_script_output();
                if let Some(ui) = &mut self.ui_manager {
                    if failed == 0 {
                        ui.clear_script_errors();
                        ui.push_toast(&format!("Reloaded {ok} script(s)"));
                    } else {
                        ui.push_toast(&format!(
                            "Reloaded {ok} script(s); {failed} still failing — see the Output Log"
                        ));
                    }
                }
            }

            EditorEvent::PlaySimulation => {
                self.end_isolation();
                // Phase 16-D: the authored world is captured on the way in,
                // once per session. Resuming from Pause must not recapture
                // it — that would silently make everything a script has
                // done so far the new "authored" state.
                if !self.play_session_active {
                    self.begin_play_session();
                }
                self.simulation_clock.state = SimulationState::Playing;
                self.play_session_active = true;
                self.play_cursor.requested = true;
                self.sync_play_cursor();
                self.audio_scene.set_paused(false);
                self.gizmo_drag = None;
                self.terrain_stroke = None;
                if let Some(r) = &mut self.renderer {
                    r.set_editor_overlays_enabled(false);
                }
                if let Some(ui) = &mut self.ui_manager {
                    ui.update_simulation_controls(1);
                    ui.set_play_overlays_hidden(true);
                }
                info!("Simulation playing");
            }

            EditorEvent::PauseSimulation => {
                self.release_play_cursor();
                self.simulation_clock.state = SimulationState::Paused;
                self.audio_scene.set_paused(true);
                if self.play_session_active {
                    if let Some(r) = &mut self.renderer {
                        r.set_editor_overlays_enabled(false);
                    }
                }
                if let Some(ui) = &mut self.ui_manager {
                    ui.update_simulation_controls(2);
                }
                info!("Simulation paused");
            }

            EditorEvent::StepSimulation => {
                // Refused rather than reinterpreted. Stepping a *running*
                // simulation would either do nothing visible or fight the
                // accumulator, and stepping from Edit would advance a clock
                // that is not running — neither is what the control means, and
                // guessing which one the user wanted is how a debugging tool
                // stops being trustworthy.
                if self.simulation_clock.state != SimulationState::Paused {
                    info!("Step ignored: the simulation is not paused");
                } else if !self.play_session_active {
                    info!("Step ignored: no play session is running");
                } else {
                    self.pending_steps = self.pending_steps.saturating_add(1);
                }
            }

            EditorEvent::StopSimulation => {
                self.release_play_cursor();
                crate::ai::reset_behaviors(&mut self.world);
                self.pending_steps = 0;
                self.simulation_clock.state = SimulationState::Editing;
                self.simulation_clock.elapsed_seconds = 0.0;
                self.simulation_accumulator = 0.0;
                // Phase 16-D: tear the scripts down and put the authored
                // world back before anything else observes it, so Stop is
                // exact rather than approximately exact.
                if self.play_session_active {
                    self.end_play_session();
                }
                self.play_session_active = false;
                if let Some(r) = &mut self.renderer {
                    r.set_editor_overlays_enabled(true);
                }
                if let Some(ui) = &mut self.ui_manager {
                    // A shipped player has no editor to come back to: a game that stops its session to load the
                    // next scene (TSF's title and level changes) stays full-screen in between.
                    ui.set_immersive(self.config.player_mode);
                    ui.update_simulation_controls(0);
                    ui.set_play_overlays_hidden(false);
                }
                info!("Simulation stopped");
            }

            EditorEvent::SetGizmoMode(mode) => {
                self.end_terrain_stroke();
                self.terrain_edit_active = false;
                self.foliage_paint_active = false;
                self.end_vertex_paint_stroke();
                self.vertex_paint_active = false;
                if let Some(r) = &mut self.renderer {
                    r.gizmo_mode = match mode {
                        1 => somnium_renderer::pass::gizmo::GizmoMode::Rotate,
                        2 => somnium_renderer::pass::gizmo::GizmoMode::Scale,
                        _ => somnium_renderer::pass::gizmo::GizmoMode::Translate,
                    };
                }
            }

            EditorEvent::ToggleTerrainEdit => {
                if self.selected_terrain().is_some() {
                    self.terrain_edit_active = !self.terrain_edit_active;
                    if self.terrain_edit_active {
                        self.foliage_paint_active = false;
                        self.vertex_paint_active = false;
                    }
                    info!(
                        "Terrain edit mode: {}",
                        if self.terrain_edit_active {
                            "ON"
                        } else {
                            "off"
                        }
                    );
                } else {
                    info!("Select a terrain entity before pressing F6");
                    if let Some(ui) = &mut self.ui_manager {
                        ui.push_toast("Select a Landscape in the Outliner first");
                    }
                }
            }

            EditorEvent::ToggleImmersiveViewport => {
                if self.config.player_mode {
                    return;
                }
                let entering = self
                    .ui_manager
                    .as_ref()
                    .is_some_and(|ui| !ui.is_immersive());
                if let Some(ui) = &mut self.ui_manager {
                    ui.set_immersive(entering);
                }
                if entering {
                    self.handle_editor_event(EditorEvent::PlaySimulation);
                    info!("Immersive viewport");
                } else {
                    self.release_play_cursor();
                    info!("Immersive viewport exited");
                }
            }

            EditorEvent::ImportModel => {
                self.import_model();
            }

            EditorEvent::CancelJob(id) => {
                if !self.jobs.cancel(id) {
                    warn!(id, "cancel requested for an unknown job");
                }
            }

            EditorEvent::ToggleWaterUnderwater => {
                if let Some(entity) = self.selection.primary {
                    if let Some(water) = self.world.get_mut::<WaterComponent>(entity) {
                        water.underwater_enabled = !water.underwater_enabled;
                        self.scene_dirty = true;
                    }
                }
            }

            EditorEvent::CloseWindow => {
                self.ui_wants_exit = true;
            }

            EditorEvent::Quit { after_save } => {
                if after_save {
                    self.save_scene_edits();
                    if self.scene_dirty {
                        self.toast("Not saved, so the editor stays open");
                        return;
                    }
                }
                self.quit_confirmed = true;
                self.ui_wants_exit = true;
            }

            // Phase 29. The toggle drives collection as well as visibility: a
            // hidden profiler that keeps writing timestamps is paying for a
            // measurement nobody reads.
            EditorEvent::ToggleProfiler => {
                if let Some(r) = self.renderer.as_mut() {
                    if r.profiler.available() {
                        r.profiler.toggle();
                    } else {
                        tracing::warn!("profiler: GPU timestamps unavailable on this adapter");
                    }
                }
            }

            EditorEvent::ToggleFoliage => {
                let edit = self.selection.primary.and_then(|entity| {
                    let enabled = !self.world.get::<FoliageComponent>(entity)?.enabled;
                    let schema = self.type_registry.by_name("somnium.Foliage")?;
                    let field = schema.fields.iter().find(|field| field.name == "enabled")?;
                    Some((entity, schema.stable_id, field.id, enabled))
                });
                if let Some((entity, component, field, enabled)) = edit {
                    self.handle_editor_event(EditorEvent::SetComponentField {
                        entity,
                        component,
                        field,
                        value: somnium_ecs::reflect::ReflectValue::Bool(enabled),
                        gesture: GestureId(u64::MAX - 3),
                        live: false,
                    });
                }
            }

            EditorEvent::ToggleFoliagePaint => {
                self.foliage_paint_active = !self.foliage_paint_active;
                // Sculpting and foliage painting both claim the left button.
                if self.foliage_paint_active {
                    self.terrain_edit_active = false;
                    self.vertex_paint_active = false;
                }
                info!(
                    "Foliage paint: {}",
                    if self.foliage_paint_active {
                        "ON"
                    } else {
                        "off"
                    }
                );
            }
            EditorEvent::VertexPaint(event) => self.handle_vertex_paint_event(event),
            EditorEvent::MaterialStudio(event) => self.handle_material_studio_event(event),
            EditorEvent::ToggleFoliageErase => {
                self.foliage_erase = !self.foliage_erase;
            }
            EditorEvent::ToggleFoliageSingle => {
                self.foliage_brush.single = !self.foliage_brush.single;
            }
            EditorEvent::SelectFoliageKind(kind) => {
                if !self.foliage_kind_exists(kind) {
                    return;
                }
                self.foliage_brush.kind = kind;
                // Trees want one-per-click, ground cover wants a spread, and
                // debris wants a layer test and a lean. Setting the obvious
                // default saves a second click almost every time — and reading
                // it from the entry rather than from the index means adding a
                // seventh entry cannot silently give it a sapling's behaviour.
                self.apply_foliage_palette_defaults();
                info!(
                    "Foliage brush: {}",
                    self.foliage_kind_name(self.foliage_brush.kind)
                );
            }

            EditorEvent::CycleTonemapper => {
                let Some(entity) = self.selection.primary else {
                    return;
                };
                if let Some(pp) = self.world.get_mut::<PostProcessComponent>(entity) {
                    pp.tonemapper = pp.tonemapper.next();
                    info!("Tonemapper: {}", pp.tonemapper.label());
                }
            }
            EditorEvent::SetTonemapper(idx) => {
                let Some(entity) = self.selection.primary else {
                    return;
                };
                if let Some(pp) = self.world.get_mut::<PostProcessComponent>(entity) {
                    pp.tonemapper = match idx {
                        1 => crate::Tonemapper::Aces,
                        2 => crate::Tonemapper::Reinhard,
                        _ => crate::Tonemapper::AgX,
                    };
                    info!("Tonemapper: {}", pp.tonemapper.label());
                }
            }
        }
    }
}

// ─── Gizmo picking / drag math ────────────────────────────────────────────────

/// Place a newly created entity a few metres in front of the camera.
///
/// Origin is usually underground on the default landscape, so Create → Disc /
/// Tube / Cube at (0,0,0) looks like the feature never spawned. `look` is the
/// camera forward (the direction a disc/spot/rect should emit); `right` is the
/// camera's horizontal axis (a tube's length so it reads as a line in view).
/// A cheap fingerprint of the content root: entry count and newest mtime,
/// one directory level deep plus the root itself.
///
/// Not a hash of every file — that would cost more than the scan it is
/// avoiding. It catches a file added, removed or written, which is every way
/// the drawer's contents change from outside the editor. Changes the stamp
/// cannot see are covered by the explicit invalidation points, which clear it.
fn content_root_stamp(root: &std::path::Path) -> (u64, u64) {
    fn fold(dir: &std::path::Path, depth: u32, count: &mut u64, newest: &mut u64) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            *count += 1;
            if let Ok(meta) = entry.metadata() {
                if let Ok(modified) = meta.modified() {
                    if let Ok(age) = modified.duration_since(std::time::UNIX_EPOCH) {
                        *newest = (*newest).max(age.as_secs());
                    }
                }
                if meta.is_dir() && depth > 0 {
                    fold(&entry.path(), depth - 1, count, newest);
                }
            }
        }
    }
    let (mut count, mut newest) = (0_u64, 0_u64);
    fold(root, 2, &mut count, &mut newest);
    (count, newest)
}

fn camera_spawn_basis(
    renderer: Option<&SomniumRenderer>,
    distance: f32,
) -> (glam::Vec3, glam::Vec3, glam::Vec3) {
    let Some(r) = renderer else {
        return (glam::Vec3::ZERO, glam::Vec3::NEG_Z, glam::Vec3::X);
    };
    let look_pt = r
        .view_proj
        .inverse()
        .project_point3(glam::Vec3::new(0.0, 0.0, 0.35));
    let mut look = (look_pt - r.camera_pos).normalize_or_zero();
    if look == glam::Vec3::ZERO {
        look = glam::Vec3::NEG_Z;
    }
    let mut right = look.cross(glam::Vec3::Y).normalize_or_zero();
    if right == glam::Vec3::ZERO {
        right = glam::Vec3::X;
    }
    (r.camera_pos + look * distance, look, right)
}

/// Unproject a screen position to a world-space point (at mid-depth).
/// Where a project's committed settings live, given its content root.
///
/// The file sits beside the content directory rather than inside it, so it is
/// not itself an asset and never shows up in the Content Drawer.
fn config_project_path(config: &EngineConfig) -> std::path::PathBuf {
    config.content_root.parent().map_or_else(
        || std::path::PathBuf::from("project.toml"),
        |parent| parent.join("project.toml"),
    )
}

fn ndc_to_world(cx: f32, cy: f32, vw: f32, vh: f32, inv_vp: &glam::Mat4) -> glam::Vec3 {
    let ndc_x = 2.0 * cx / vw - 1.0;
    let ndc_y = 1.0 - 2.0 * cy / vh;
    let clip = glam::Vec4::new(ndc_x, ndc_y, 0.5, 1.0);
    let world = *inv_vp * clip;
    glam::Vec3::new(world.x, world.y, world.z) / world.w
}

/// Parameter along an axis line at which it is closest to a world-space ray.
///
/// Returns `None` if ray and axis are nearly parallel.
fn ray_axis_param(
    ray_origin: glam::Vec3,
    ray_dir: glam::Vec3,
    axis_origin: glam::Vec3,
    axis_dir: glam::Vec3,
) -> Option<f32> {
    let b = ray_dir.dot(axis_dir);
    let denom = 1.0 - b * b;
    if denom.abs() < 1e-8 {
        return None;
    }
    let w = ray_origin - axis_origin;
    let d = -w.dot(ray_dir);
    let e = -w.dot(axis_dir);
    Some((b * d - e) / denom)
}

/// Signed angle (radians) of where a ray pierces a ring plane.
///
/// Returns `None` if the ray is nearly parallel to the plane or hits behind
/// the camera.
fn ring_angle(
    ray_origin: glam::Vec3,
    ray_dir: glam::Vec3,
    ring_center: glam::Vec3,
    ring_normal: glam::Vec3,
    ring_tangent: glam::Vec3,
    ring_bitangent: glam::Vec3,
) -> Option<f32> {
    let denom = ray_dir.dot(ring_normal);
    if denom.abs() < 1e-8 {
        return None;
    }
    let t = (ring_center - ray_origin).dot(ring_normal) / denom;
    if t < 0.0 {
        return None;
    }
    let v = ray_origin + t * ray_dir - ring_center;
    Some(f32::atan2(v.dot(ring_bitangent), v.dot(ring_tangent)))
}

/// Orthonormal basis vectors for the plane perpendicular to `axis`.
fn ring_plane_basis(axis: GizmoAxis) -> (glam::Vec3, glam::Vec3) {
    match axis {
        GizmoAxis::X => (glam::Vec3::Y, glam::Vec3::Z),
        GizmoAxis::Y => (glam::Vec3::Z, glam::Vec3::X),
        GizmoAxis::Z => (glam::Vec3::X, glam::Vec3::Y),
    }
}

/// Try to begin a gizmo drag.  Returns `Some(state)` if the cursor ray hits
/// an axis handle; `None` if no gizmo is visible or no axis was hit.
fn try_start_gizmo_drag(
    renderer: Option<&SomniumRenderer>,
    world: &somnium_ecs::World,
    selected_entity: &Option<somnium_ecs::entity::Entity>,
    cursor_pos: (f32, f32),
    viewport_size: (f32, f32),
    local_space: bool,
) -> Option<GizmoDragState> {
    let renderer = renderer?;
    if !renderer.editor_overlays_enabled() {
        return None;
    }
    let entity = (*selected_entity)?;
    let gizmo_pos = renderer.gizmo_world_pos?;

    let (vw, vh) = viewport_size;
    if vw < 1.0 || vh < 1.0 {
        return None;
    }

    let camera_pos = renderer.camera_pos;
    let inv_vp = renderer.picking_view_proj().inverse();
    let ray_dir = (ndc_to_world(cursor_pos.0, cursor_pos.1, vw, vh, &inv_vp) - camera_pos)
        .normalize_or_zero();

    let mode = renderer.gizmo_mode;
    let gizmo_rotation = if local_space {
        renderer.gizmo_world_rotation
    } else {
        glam::Quat::IDENTITY
    };
    let axis = gizmo_axis_under_ray(camera_pos, ray_dir, gizmo_pos, mode, gizmo_rotation)?;

    let start_transform = world
        .get::<Transform>(entity)
        .copied()
        .unwrap_or_else(|| Transform::from_translation(glam::Vec3::ZERO));
    let parent_world = parent_world_matrix(world, entity);
    // A collapsed parent has no local-space answer for a world-space gesture.
    // Refuse the drag instead of letting `Mat4::inverse` manufacture NaNs that
    // poison the authored transform and the undo record.
    let parent_world_inverse = invert_affine(parent_world)?;
    let start_world_rotation = world.get::<WorldTransform>(entity).map_or_else(
        || {
            (parent_world * start_transform.to_matrix())
                .to_scale_rotation_translation()
                .1
        },
        |world| world.0.to_scale_rotation_translation().1,
    );

    let axis_dir = gizmo_rotation * axis.world_dir();
    let (start_axis_param, start_angle, ring_tangent, ring_bitangent) = match mode {
        GizmoMode::Translate | GizmoMode::Scale => {
            let s = ray_axis_param(camera_pos, ray_dir, gizmo_pos, axis_dir).unwrap_or(0.0);
            (s, 0.0, glam::Vec3::ZERO, glam::Vec3::ZERO)
        }
        GizmoMode::Rotate => {
            let (tan, bitan) = ring_plane_basis(axis);
            let (tan, bitan) = (gizmo_rotation * tan, gizmo_rotation * bitan);
            let a = ring_angle(camera_pos, ray_dir, gizmo_pos, axis_dir, tan, bitan).unwrap_or(0.0);
            (0.0, a, tan, bitan)
        }
    };

    Some(GizmoDragState {
        // Filled by the caller, which is the only place that knows the
        // selection and the settings.
        followers: Vec::new(),
        local_space,
        axis,
        mode,
        entity_index: entity.index(),
        start_transform,
        start_axis_param,
        start_angle,
        ring_tangent,
        ring_bitangent,
        gizmo_pos,
        parent_world,
        parent_world_inverse,
        start_world_rotation,
    })
}

/// Compute the new entity transform given the current cursor ray.
/// Scale ratio that never divides by zero. A zero starting scale is degenerate
/// but authored scenes contain one occasionally, and `NaN` would spread from
/// it into every follower.
fn safe_ratio(new: f32, old: f32) -> f32 {
    if old.abs() > 1e-6 { new / old } else { 1.0 }
}

/// The snap increments a gizmo drag rounds to.
///
/// Zero means "no snapping on this axis of the problem", which is why they are
/// plain numbers rather than `Option`: a settings file storing `0.0` and a
/// person meaning "off" are the same thing, and one representation for both is
/// one fewer state to get wrong.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SnapSettings {
    /// Translation grid, in metres.
    pub translate_m: f32,
    /// Rotation increment, in degrees.
    pub rotate_deg: f32,
    /// Scale increment.
    pub scale: f32,
}

impl SnapSettings {
    /// Round `value` to the nearest multiple of `step`, or leave it alone when
    /// `step` is zero or not finite.
    #[must_use]
    pub fn quantise(value: f32, step: f32) -> f32 {
        if step > 0.0 && step.is_finite() {
            (value / step).round() * step
        } else {
            value
        }
    }

    /// `command()` held during a drag inverts snapping: on becomes off and off
    /// becomes on. Blender, Unity and Unreal all do this, and it is what makes
    /// a grid usable — you want it most of the time and need to escape it
    /// occasionally, without visiting a menu either way.
    #[must_use]
    pub fn inverted(self, held: bool) -> Self {
        if !held {
            return self;
        }
        // Inverting "off" needs a value to invert *to*. These are the same
        // defaults the settings ship with, so holding the modifier in a scene
        // with snapping off gives the grid everyone expects.
        Self {
            translate_m: if self.translate_m > 0.0 { 0.0 } else { 0.25 },
            rotate_deg: if self.rotate_deg > 0.0 { 0.0 } else { 15.0 },
            scale: if self.scale > 0.0 { 0.0 } else { 0.1 },
        }
    }
}

/// The first field on `entity` that accepts an asset of `kind`.
///
/// Registration order decides, and the probe for "does this entity have that
/// component at all" is `read_field` returning `Some` — the schema's own
/// accessor, rather than a second list of component types that would drift
/// away from it.
fn asset_field_for(
    registry: &somnium_ecs::reflect::TypeRegistry,
    world: &somnium_ecs::World,
    entity: somnium_ecs::Entity,
    kind: somnium_asset::database::AssetKind,
) -> Option<(
    somnium_ecs::reflect::StableId,
    somnium_ecs::reflect::FieldId,
    &'static str,
    &'static str,
)> {
    use somnium_ecs::reflect::FieldType;
    registry.iter().find_map(|schema| {
        let field = schema.fields.iter().find(|field| {
            field.ty == FieldType::Asset
                && kind.bit() & field.asset_kind_mask != 0
                && !field.read_only
        })?;
        (schema.read_field)(world, entity, field.id)?;
        Some((schema.stable_id, field.id, schema.display_name, field.name))
    })
}

/// The gizmo axis a world-space ray hits, if any.
///
/// The gizmo is drawn at a constant size on screen, so its handles live in a
/// space scaled by the camera distance; picking has to enter that same space
/// or the arrows are nowhere near where they look. Both this and the draw in
/// `SomniumRenderer::render` build the model matrix the same way from the same
/// two numbers, which is the only reason they agree.
fn gizmo_axis_under_ray(
    camera_pos: glam::Vec3,
    ray_dir: glam::Vec3,
    gizmo_pos: glam::Vec3,
    mode: GizmoMode,
    rotation: glam::Quat,
) -> Option<GizmoAxis> {
    if ray_dir == glam::Vec3::ZERO {
        return None;
    }
    let dist = (camera_pos - gizmo_pos).length().max(0.5);
    let scale = dist * 0.15;
    let model = glam::Mat4::from_translation(gizmo_pos)
        * glam::Mat4::from_quat(rotation)
        * glam::Mat4::from_scale(glam::Vec3::splat(scale));
    let inv_model = model.inverse();
    gizmo_hit_test(
        inv_model.transform_point3(camera_pos),
        inv_model.transform_vector3(ray_dir).normalize(),
        mode,
    )
}

/// Where the transform gizmo belongs for `primary`, or `None` for no gizmo.
///
/// Split out from [`SomniumApp::refresh_gizmo_anchor`] because the method
/// needs a renderer and therefore a GPU, and this is the half that decides
/// anything. Everything the tests at the bottom of this file assert about
/// gizmo placement is asserted here.
fn gizmo_anchor(
    world: &somnium_ecs::World,
    primary: Option<somnium_ecs::entity::Entity>,
) -> Option<glam::Vec3> {
    let entity = primary?;
    // Locked and hidden are the two flags whose whole job is "do not let the
    // viewport move this". The Outliner keeps the row selected, so the
    // Details panel still reads and edits it.
    let flags = world
        .get::<EditorFlags>(entity)
        .copied()
        .unwrap_or_default();
    if flags.locked || flags.hidden {
        return None;
    }
    // A root's local translation *is* its world position and is always
    // current. A child's is an offset from its parent, and only
    // `WorldTransform` says where it is on screen — anchoring a child by its
    // local translation puts the gizmo near the world origin, nowhere near
    // the thing it is supposed to be a handle for.
    if world.get::<crate::Parent>(entity).is_none() {
        return world
            .get::<Transform>(entity)
            .map(|transform| transform.translation);
    }
    world
        .get::<WorldTransform>(entity)
        .map(|world| world.0.to_scale_rotation_translation().2)
        .or_else(|| {
            world
                .get::<Transform>(entity)
                .map(|transform| transform.translation)
        })
}

fn apply_gizmo_drag(
    drag: &GizmoDragState,
    camera_pos: glam::Vec3,
    inv_vp: glam::Mat4,
    cursor_pos: (f32, f32),
    viewport_size: (f32, f32),
    snap: SnapSettings,
) -> Transform {
    let mut result = drag.start_transform;
    let (vw, vh) = viewport_size;
    if vw < 1.0 || vh < 1.0 {
        return result;
    }

    let world_pt = ndc_to_world(cursor_pos.0, cursor_pos.1, vw, vh, &inv_vp);
    let ray_dir = (world_pt - camera_pos).normalize();
    // Local space turns the handle with the object. World space is the
    // default because a scene's grid is a world-space idea; local is what you
    // want the moment anything is rotated.
    let axis_dir = if drag.local_space {
        (drag.start_world_rotation * drag.axis.world_dir()).normalize_or_zero()
    } else {
        drag.axis.world_dir()
    };
    if axis_dir == glam::Vec3::ZERO {
        return result;
    }

    match drag.mode {
        GizmoMode::Translate => {
            if let Some(s) = ray_axis_param(camera_pos, ray_dir, drag.gizmo_pos, axis_dir) {
                let moved = drag.gizmo_pos + (s - drag.start_axis_param) * axis_dir;
                // Snap the *result*, not the delta: an object already off the
                // grid should land on it, which is what "snap to grid" means
                // to everyone who has used one.
                let snapped_world = glam::Vec3::new(
                    SnapSettings::quantise(moved.x, snap.translate_m),
                    SnapSettings::quantise(moved.y, snap.translate_m),
                    SnapSettings::quantise(moved.z, snap.translate_m),
                );
                result.translation =
                    world_to_local_translation(drag.parent_world_inverse, snapped_world);
            }
        }
        GizmoMode::Scale => {
            if let Some(s) = ray_axis_param(camera_pos, ray_dir, drag.gizmo_pos, axis_dir) {
                if drag.start_axis_param.abs() > 0.01 {
                    let factor = (s / drag.start_axis_param).abs().max(0.01);
                    let mut sc = drag.start_transform.scale;
                    match drag.axis {
                        GizmoAxis::X => sc.x = SnapSettings::quantise(sc.x * factor, snap.scale),
                        GizmoAxis::Y => sc.y = SnapSettings::quantise(sc.y * factor, snap.scale),
                        GizmoAxis::Z => sc.z = SnapSettings::quantise(sc.z * factor, snap.scale),
                    }
                    result.scale = sc;
                }
            }
        }
        GizmoMode::Rotate => {
            if let Some(angle) = ring_angle(
                camera_pos,
                ray_dir,
                drag.gizmo_pos,
                axis_dir,
                drag.ring_tangent,
                drag.ring_bitangent,
            ) {
                let delta = SnapSettings::quantise(
                    (angle - drag.start_angle).to_degrees(),
                    snap.rotate_deg,
                )
                .to_radians();
                // The turn is about a world axis; the authored rotation is in the parent's frame.
                let turn = glam::Quat::from_axis_angle(axis_dir, delta);
                let parent = drag.parent_world.to_scale_rotation_translation().1;
                result.rotation =
                    crate::editor_gizmo::spin_in_parent(parent, turn) * drag.start_transform.rotation;
            }
        }
    }
    result
}

/// Component tags for one entity, used by the Outliner's `type:` filter.
///
/// Derived from the components actually present rather than from a name
/// heuristic, which is the difference between `type:light` finding the lights
/// and `type:light` finding everything called "Lamp".
fn entity_tags(world: &World, entity: somnium_ecs::Entity, tags: &mut Vec<&'static str>) {
    tags.clear();
    if world.get::<LightComponent>(entity).is_some() {
        tags.push("light");
    }
    if world.get::<MeshComponent>(entity).is_some() {
        tags.push("mesh");
    }
    if world.get::<TerrainComponent>(entity).is_some() {
        tags.push("terrain");
    }
    if world.get::<VoxelTerrainComponent>(entity).is_some() {
        tags.push("voxel");
    }
    if world.get::<WaterComponent>(entity).is_some() {
        tags.push("water");
    }
    if world.get::<FoliageComponent>(entity).is_some() {
        tags.push("foliage");
    }
    if world.get::<crate::ParticleEmitter>(entity).is_some() {
        tags.push("particles");
    }
    if world.get::<AudioEmitterComponent>(entity).is_some() {
        tags.push("audio");
    }
    if world.get::<crate::decal::DecalComponent>(entity).is_some() {
        tags.push("decal");
    }
    if world.get::<PostProcessComponent>(entity).is_some() {
        tags.push("postfx");
    }
    if world
        .get::<somnium_script::attachment::ScriptSet>(entity)
        .is_some_and(|set| !set.is_empty())
    {
        tags.push("script");
    }
}

/// The platform command that reads stdin onto the clipboard.
///
/// A shell-out rather than a dependency. Every desktop this editor runs on
/// ships one of these three, and adding a crate — with its own X11/Wayland
/// backends and its own thread — to move a few hundred bytes of log text
/// would be a poor trade. Returned as data so the choice is testable without
/// actually spawning anything.
fn clipboard_command() -> (&'static str, &'static [&'static str]) {
    if cfg!(target_os = "windows") {
        ("cmd", &["/C", "clip"])
    } else if cfg!(target_os = "macos") {
        ("pbcopy", &[])
    } else {
        // `-selection clipboard`, because the default is the middle-click
        // primary selection, which is not what "Copy" means to anyone.
        ("xclip", &["-selection", "clipboard"])
    }
}

/// Put `text` on the system clipboard.
fn copy_to_clipboard(text: &str) -> Result<(), String> {
    use std::io::Write as _;
    let (program, arguments) = clipboard_command();
    let mut child = std::process::Command::new(program)
        .args(arguments)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    child
        .stdin
        .as_mut()
        .ok_or_else(|| "clipboard helper refused stdin".to_string())?
        .write_all(text.as_bytes())
        .map_err(|error| error.to_string())?;
    let status = child.wait().map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("clipboard helper exited with {status}"))
    }
}

/// Choose the component-neutral local bounds used by all viewport ray picks.
fn entity_pick_aabb(
    world: &somnium_ecs::World,
    renderer: &SomniumRenderer,
    entity: somnium_ecs::Entity,
) -> Option<(glam::Vec3, glam::Vec3)> {
    if let Some(mesh) = world.get::<MeshComponent>(entity)
        && let Some((min, max)) = renderer.geometry.mesh_aabb(mesh.vertex_offset)
    {
        return Some((glam::Vec3::from_array(min), glam::Vec3::from_array(max)));
    }

    // Non-mesh authoring volumes still need a viewport handle. Decals use the
    // transform's full scale as their projection box, so a unit local box is
    // exact. Lights and emitters use a deliberately small proxy: selecting a
    // lamp must not claim its whole 40 m illumination range and hide every
    // object behind it.
    authored_proxy_aabb(world, entity)
}

fn authored_proxy_aabb(
    world: &somnium_ecs::World,
    entity: somnium_ecs::Entity,
) -> Option<(glam::Vec3, glam::Vec3)> {
    if world.get::<crate::decal::DecalComponent>(entity).is_some() {
        Some((glam::Vec3::splat(-0.5), glam::Vec3::splat(0.5)))
    } else if world.get::<LightComponent>(entity).is_some()
        || world.get::<AudioEmitterComponent>(entity).is_some()
        || world.get::<crate::ParticleEmitter>(entity).is_some()
    {
        Some((glam::Vec3::splat(-0.35), glam::Vec3::splat(0.35)))
    } else {
        None
    }
}

fn entity_ray_hit_distance(
    world: &somnium_ecs::World,
    renderer: &SomniumRenderer,
    entity: somnium_ecs::Entity,
    origin: glam::Vec3,
    direction: glam::Vec3,
) -> Option<f32> {
    let (min, max) = entity_pick_aabb(world, renderer, entity)?;
    let model = world
        .get::<WorldTransform>(entity)
        .map(|world| world.0)
        .or_else(|| world.get::<Transform>(entity).map(Transform::to_matrix))?;
    let inverse = invert_affine(model)?;
    let local_origin = inverse.transform_point3(origin);
    let local_direction = inverse.transform_vector3(direction);
    let t = ray_aabb_distance(local_origin, local_direction, min, max)?;
    let world_hit = model.transform_point3(local_origin + local_direction * t);
    Some(origin.distance_squared(world_hit))
}

/// Slab-test a ray against a local-space AABB, returning the nearest positive
/// hit distance along `direction`. `direction` need not be normalised, so the
/// result is expressed in the same parameterisation the caller passed in.
fn ray_aabb_distance(
    origin: glam::Vec3,
    direction: glam::Vec3,
    min: glam::Vec3,
    max: glam::Vec3,
) -> Option<f32> {
    let mut near = f32::NEG_INFINITY;
    let mut far = f32::INFINITY;
    for axis in 0..3 {
        let d = direction[axis];
        let o = origin[axis];
        if d.abs() < 1e-8 {
            if o < min[axis] || o > max[axis] {
                return None;
            }
            continue;
        }
        let t0 = (min[axis] - o) / d;
        let t1 = (max[axis] - o) / d;
        near = near.max(t0.min(t1));
        far = far.min(t0.max(t1));
    }
    // A camera inside a box (a town-wide merged mesh, the room it stands in)
    // must not report distance zero, or that box wins every click. Its exit
    // is where the ray actually meets the enclosing surface.
    (far >= near.max(0.0)).then(|| if near >= 0.0 { near } else { far })
}

#[cfg(test)]
mod viewport_control_tests {

    /// Every renderer switch has one writer, and it is `debug_toggles`.
    ///
    /// The defect: the Terrain Tools checkboxes wrote straight to the terrain
    /// while `apply_debug_toggles` force-wrote the same fields back from
    /// `debug_toggles`, which never heard about the click. Nothing called
    /// `apply_debug_toggles` at runtime, so the two stayed out of step
    /// silently until DREAMS-B added the first switches that do — after which
    /// unchecking Clipmap and then toggling Shared Grain turned the clipmap
    /// back on, and the terrain artifacts with it.
    ///
    /// A source check because the alternative needs a GPU: `apply_debug_toggles`
    /// is a method on a renderer that owns device resources, and the rule being
    /// protected is "this arm does not assign", which reads perfectly well.
    #[test]
    fn terrain_switches_are_flipped_through_the_toggle_state() {
        let source = include_str!("app.rs");
        for event in [
            "EditorEvent::ToggleTerrainHex",
            "EditorEvent::ToggleTerrainParallax",
            "EditorEvent::ToggleTerrainMorph",
            "EditorEvent::ToggleTerrainClipmap",
        ] {
            let arm = source
                .split_once(&format!("{event} =>"))
                .unwrap_or_else(|| panic!("{event} has no match arm"))
                .1;
            // The arm ends at the next event, or after a short window for the
            // one-line arms this rule produces.
            let arm = &arm[..arm.find("EditorEvent::").unwrap_or(arm.len().min(400))];
            assert!(
                arm.contains("toggle_render_switch"),
                "{event} does not go through `debug_toggles`, so                  `apply_debug_toggles` will overwrite whatever it set"
            );
            for direct in [
                "hex_tiling = !",
                "lod_morph = !",
                "enabled = !",
                "toggle_parallax()",
            ] {
                assert!(
                    !arm.contains(direct),
                    "{event} still writes `{direct}` directly, which is the                      second source of truth this rule removes"
                );
            }
        }
    }

    /// `somnium_core` does not write `clipmap.enabled`. Nothing outside the
    /// renderer does.
    ///
    /// The bug: the terrain submit loop force-enabled the clipmap for every
    /// virtual-textured terrain, every frame. It was the third writer of that
    /// field, and being per-frame it was the one that always won, so on any
    /// machine taking the BC7 path the Clipmap checkbox had not turned the
    /// clipmap off since virtual texturing landed -- the click was accepted,
    /// reverted inside the same frame, and the checkbox re-ticked itself at
    /// the next inspector refresh. It looked exactly like a checkbox that
    /// randomly turns itself back on.
    ///
    /// The requirement behind it was real: in VT mode the legacy layer arrays
    /// are placeholders and only the rings carry the real pages. It lives in
    /// `SomniumRenderer::reconcile_clipmaps` now, next to the `debug_toggles`
    /// entry it has to agree with.
    #[test]
    fn the_frame_loop_does_not_own_whether_the_clipmap_is_on() {
        let source = include_str!("app.rs");
        let submit = source
            .split_once("fn submit_terrains")
            .expect("submit_terrains exists")
            .1;
        let submit = &submit[..submit
            .find(
                "
    fn ",
            )
            .unwrap_or(submit.len())];
        // Code only. The comment explaining this rule quotes the line the rule
        // forbids, and a test that reads its own explanation is not a test.
        let code: String = submit
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join(
                "
",
            );
        assert!(
            !code.contains("clipmap.enabled"),
            "the terrain submit loop assigns `clipmap.enabled` again; that field              has one writer, `SomniumRenderer::reconcile_clipmaps`"
        );
        assert!(
            submit.contains("reconcile_clipmaps"),
            "nothing reconciles the clipmap per frame, so a virtual-textured              terrain will shade from placeholder layer arrays"
        );
    }

    /// Refusing is not the same as accepting and reverting.
    #[test]
    fn the_clipmap_cannot_be_switched_off_out_from_under_virtual_texturing() {
        let source = include_str!("app.rs");
        let body = source
            .split_once("fn toggle_render_switch")
            .expect("toggle_render_switch exists")
            .1;
        let body = &body[..body
            .find(
                "
    /// ",
            )
            .unwrap_or(body.len())];
        assert!(
            body.contains("clipmap_owned_by_virtual_texturing"),
            "the clipmap switch does not ask whether virtual texturing owns it,              so turning it off shades the terrain from placeholder arrays"
        );
        assert!(
            body.contains("push_toast"),
            "a refused switch has to say why; a switch that silently does              nothing is the bug this replaced"
        );
    }

    /// Every submission path asks the same question about `hidden`.
    ///
    /// A source check rather than a render check, and deliberately so: the
    /// failure it guards is *omission*. Hiding a mesh worked while hiding a
    /// terrain, foliage, a decal or a water body did nothing, because the check
    /// was copy-pasted into the paths that had it and absent from the rest. A
    /// rule spread across six call sites holds in five, and the sixth is the
    /// one the user finds.
    #[test]
    fn every_submitter_consults_the_hidden_flag() {
        let source = include_str!("app.rs");
        for name in [
            "submit_terrains",
            "submit_foliage",
            "submit_decals",
            "submit_light_gizmos",
            "submit_audio_gizmos",
        ] {
            let start = source
                .find(&format!("fn {name}("))
                .unwrap_or_else(|| panic!("{name} has moved or been renamed"));
            // The filter sits near the top of each. A generous window keeps
            // this from breaking on an unrelated edit further down.
            let window = &source[start..(start + 1600).min(source.len())];
            assert!(
                window.contains("is_hidden"),
                "{name} does not consult `is_hidden`, so the Outliner's eye does not reach what it submits"
            );
        }
    }
    use super::{
        EditorFlags, SnapSettings, Transform, WorldTransform, authored_proxy_aabb,
        ray_aabb_distance, world_to_local_translation,
    };

    /// Snapping rounds the *result*, so an object already off the grid lands
    /// on it. Rounding the delta instead would preserve the original error
    /// forever, which is not what "snap to grid" means to anyone.
    #[test]
    fn snapping_lands_on_the_grid_rather_than_preserving_an_offset() {
        assert_eq!(SnapSettings::quantise(1.13, 0.25), 1.25);
        assert_eq!(SnapSettings::quantise(-1.13, 0.25), -1.25);
        assert_eq!(SnapSettings::quantise(1.13, 1.0), 1.0);
    }

    /// A zero step means "off", and so does a step that is not a number. Both
    /// leave the value exactly alone rather than collapsing it to zero.
    #[test]
    fn a_zero_or_invalid_step_disables_snapping() {
        assert_eq!(SnapSettings::quantise(1.13, 0.0), 1.13);
        assert_eq!(SnapSettings::quantise(1.13, -1.0), 1.13);
        assert_eq!(SnapSettings::quantise(1.13, f32::NAN), 1.13);
    }

    /// `command()` inverts snapping in both directions — that is what makes a
    /// grid usable, and testing only one direction would miss the half that
    /// gives a grid to a scene that has none configured.
    #[test]
    fn the_modifier_inverts_snapping_both_ways() {
        let on = SnapSettings {
            translate_m: 0.5,
            rotate_deg: 45.0,
            scale: 0.1,
        };
        let off = on.inverted(true);
        assert_eq!(off.translate_m, 0.0);
        assert_eq!(off.rotate_deg, 0.0);
        assert_eq!(off.scale, 0.0);

        let none = SnapSettings::default();
        let forced = none.inverted(true);
        assert!(forced.translate_m > 0.0);
        assert!(forced.rotate_deg > 0.0);
        assert!(forced.scale > 0.0);

        assert_eq!(on.inverted(false), on, "not holding it changes nothing");
    }

    /// The piercing menu and a plain click share one ray test, so this is
    /// the shared half: the nearest box wins, a box behind the camera never
    /// does, and a miss is a miss.
    #[test]
    fn the_ray_test_orders_by_distance_and_ignores_what_is_behind() {
        let origin = glam::Vec3::ZERO;
        let forward = glam::Vec3::Z;
        let near = ray_aabb_distance(
            origin,
            forward,
            glam::Vec3::new(-1.0, -1.0, 4.0),
            glam::Vec3::new(1.0, 1.0, 6.0),
        );
        let far = ray_aabb_distance(
            origin,
            forward,
            glam::Vec3::new(-1.0, -1.0, 20.0),
            glam::Vec3::new(1.0, 1.0, 22.0),
        );
        assert!(near.unwrap() < far.unwrap());

        assert_eq!(
            ray_aabb_distance(
                origin,
                forward,
                glam::Vec3::new(-1.0, -1.0, -6.0),
                glam::Vec3::new(1.0, 1.0, -4.0),
            ),
            None,
            "a box behind the camera is not under the cursor"
        );
        assert_eq!(
            ray_aabb_distance(
                origin,
                forward,
                glam::Vec3::new(5.0, 5.0, 4.0),
                glam::Vec3::new(6.0, 6.0, 6.0),
            ),
            None,
            "a box the ray misses is not under the cursor"
        );
        // A town-wide mesh enclosing the camera ranks by its far side, so the
        // small prop actually under the cursor still wins.
        let enclosing = ray_aabb_distance(
            origin,
            forward,
            glam::Vec3::splat(-50.0),
            glam::Vec3::splat(50.0),
        );
        assert_eq!(enclosing, Some(50.0));
        assert!(near.unwrap() < enclosing.unwrap());
    }

    #[test]
    fn non_mesh_authoring_entities_have_pickable_proxy_bounds() {
        let mut world = somnium_ecs::World::new();
        let light = world.spawn((Transform::default(), crate::LightComponent::default()));
        let audio = world.spawn((
            Transform::default(),
            crate::AudioEmitterComponent::default(),
        ));
        let particles = world.spawn((Transform::default(), crate::ParticleEmitter::default()));
        let decal = world.spawn((
            Transform::default(),
            crate::decal::DecalComponent::default(),
        ));
        let plain = world.spawn((Transform::default(),));

        for entity in [light, audio, particles, decal] {
            assert!(
                authored_proxy_aabb(&world, entity).is_some(),
                "an authored viewport volume had no pick proxy"
            );
        }
        assert!(authored_proxy_aabb(&world, plain).is_none());
    }

    // ── Assigning an asset without a drag ──────────────────────────

    /// A clip lands on the Audio Emitter's clip field and nowhere else.
    ///
    /// This is the menu route to the thing a drag was supposed to do. It
    /// exists because the drag has repeatedly done nothing at all in the
    /// running editor, and an author needs one path to assigning an asset
    /// that is a single click and cannot be missed by a few pixels.
    #[test]
    fn a_clip_finds_the_audio_emitters_field() {
        use somnium_asset::database::AssetKind;
        let registry = crate::reflect_registry::component_registry();
        let mut world = somnium_ecs::World::new();
        let emitter = world.spawn((
            Transform::default(),
            crate::AudioEmitterComponent::default(),
        ));

        let found = super::asset_field_for(&registry, &world, emitter, AssetKind::Audio);
        let (component, _, _, field_name) = found.expect("an emitter must accept a clip");
        assert_eq!(
            component,
            somnium_ecs::reflect::StableId::new("somnium.AudioEmitter")
        );
        assert_eq!(field_name, "audio");
    }

    /// And the same entity refuses a texture rather than dropping it into
    /// whichever asset field happens to come first in the registry.
    #[test]
    fn an_emitter_does_not_take_a_texture() {
        use somnium_asset::database::AssetKind;
        let registry = crate::reflect_registry::component_registry();
        let mut world = somnium_ecs::World::new();
        let emitter = world.spawn((
            Transform::default(),
            crate::AudioEmitterComponent::default(),
        ));
        assert!(super::asset_field_for(&registry, &world, emitter, AssetKind::Texture).is_none());
    }

    /// An entity that has no asset field at all is not a target, however
    /// many other components it carries.
    #[test]
    fn an_entity_with_no_asset_field_accepts_nothing() {
        use somnium_asset::database::AssetKind;
        let registry = crate::reflect_registry::component_registry();
        let mut world = somnium_ecs::World::new();
        let plain = world.spawn((Transform::default(), WorldTransform::identity()));
        for kind in [AssetKind::Audio, AssetKind::Texture, AssetKind::Mesh] {
            assert!(super::asset_field_for(&registry, &world, plain, kind).is_none());
        }
    }

    // ── Gizmo picking ──────────────────────────────────────────────

    /// A camera at `+Z` looking at the origin, and the matrix a click is
    /// unprojected through.
    fn look_at_origin(surface: (f32, f32)) -> (glam::Vec3, glam::Mat4) {
        let camera = glam::Vec3::new(0.0, 0.0, 12.0);
        let view = glam::Mat4::look_at_rh(camera, glam::Vec3::ZERO, glam::Vec3::Y);
        let proj =
            glam::Mat4::perspective_rh(60.0_f32.to_radians(), surface.0 / surface.1, 0.1, 1000.0);
        (camera, proj * view)
    }

    fn axis_at(
        cursor: (f32, f32),
        viewport: (f32, f32),
        surface: (f32, f32),
    ) -> Option<super::GizmoAxis> {
        let (camera, view_proj) = look_at_origin(surface);
        let inv = view_proj.inverse();
        let world = super::ndc_to_world(cursor.0, cursor.1, viewport.0, viewport.1, &inv);
        super::gizmo_axis_under_ray(
            camera,
            (world - camera).normalize_or_zero(),
            glam::Vec3::ZERO,
            super::GizmoMode::Translate,
            glam::Quat::IDENTITY,
        )
    }

    #[test]
    fn local_gizmo_hit_testing_uses_the_same_rotation_as_drawing() {
        let surface = (1920.0, 1080.0);
        let (camera, view_proj) = look_at_origin(surface);
        let cursor = (surface.0 * 0.5, surface.1 * 0.5 - 68.0);
        let world = super::ndc_to_world(
            cursor.0,
            cursor.1,
            surface.0,
            surface.1,
            &view_proj.inverse(),
        );
        let rotation = glam::Quat::from_rotation_z(90.0_f32.to_radians());
        assert_eq!(
            super::gizmo_axis_under_ray(
                camera,
                (world - camera).normalize_or_zero(),
                glam::Vec3::ZERO,
                super::GizmoMode::Translate,
                rotation,
            ),
            Some(super::GizmoAxis::X),
            "local X is drawn along world +Y after the quarter turn"
        );
    }

    /// **The bug that made every gizmo inert.** `viewport_size` was a cache
    /// filled from `Resized`, and `window_event` drops every event that
    /// arrives before the lifecycle reaches `Running` — which on Windows
    /// includes the window's first one. The cache therefore kept the
    /// *requested logical* size for the whole session, while the cursor and
    /// the surface were both in physical pixels. On a 1.5× display that is a
    /// 50% error on both axes, and a click on an arrow unprojects to a ray
    /// pointing somewhere else entirely.
    ///
    /// Nothing was visibly broken, which is the point: the gizmo drew in the
    /// right place, the click landed on it, and the drag simply never started.
    #[test]
    fn a_click_on_an_arrow_picks_it_only_when_the_viewport_size_is_the_real_one() {
        // A 1280×720 window on a 1.5× display: the surface, and the cursor,
        // are 1920×1080.
        let surface = (1920.0, 1080.0);
        let stale = (1280.0, 720.0);

        // Straight down the +X arrow from a camera on +Z: a little right of
        // centre, vertically centred.
        let on_the_x_arrow = (surface.0 * 0.5 + 68.0, surface.1 * 0.5);

        assert_eq!(
            axis_at(on_the_x_arrow, surface, surface),
            Some(super::GizmoAxis::X),
            "with the real surface size the click picks the arrow it is on"
        );
        assert_ne!(
            axis_at(on_the_x_arrow, stale, surface),
            Some(super::GizmoAxis::X),
            "and with the stale logical size it does not — this is the whole bug"
        );
    }

    /// The centre of the gizmo is inside every handle's box, so it must
    /// resolve to *an* axis rather than nothing: a click there is a drag, not
    /// a miss that falls through to a rubber band.
    #[test]
    fn the_centre_of_the_gizmo_is_always_a_hit() {
        let surface = (1600.0, 900.0);
        assert!(axis_at((surface.0 * 0.5, surface.1 * 0.5), surface, surface).is_some());
    }

    /// Empty sky is not a handle. Without this the previous test passes for a
    /// hit test that says yes to everything.
    #[test]
    fn a_click_in_the_corner_hits_nothing() {
        let surface = (1600.0, 900.0);
        assert_eq!(axis_at((12.0, 12.0), surface, surface), None);
    }

    // ── Gizmo placement ────────────────────────────────────────────

    /// The bug: `Create` sets the selection through the undo stack without
    /// raising a selection event, and the gizmo anchor used to be pushed
    /// only from selection events. A freshly created Audio Emitter was
    /// therefore fully editable in the Details panel and had no working
    /// handle in the viewport — the gizmo was still on whatever came
    /// before it. Reading the anchor out of the world is what makes that
    /// unrepresentable, so this asserts the read rather than a push.
    #[test]
    fn the_anchor_is_wherever_the_entity_currently_is() {
        let mut world = somnium_ecs::World::new();
        let entity = world.spawn((
            Transform::from_translation(glam::Vec3::new(1.0, 2.0, 3.0)),
            WorldTransform::identity(),
        ));
        assert_eq!(
            super::gizmo_anchor(&world, Some(entity)),
            Some(glam::Vec3::new(1.0, 2.0, 3.0))
        );

        // A typed Details translation, an Undo and a script write are all
        // this: the transform moved and nothing raised a selection event.
        world.get_mut::<Transform>(entity).unwrap().translation = glam::Vec3::new(-4.0, 0.5, 9.0);
        assert_eq!(
            super::gizmo_anchor(&world, Some(entity)),
            Some(glam::Vec3::new(-4.0, 0.5, 9.0)),
            "the gizmo has to follow the entity, not the last selection event"
        );
    }

    /// A child's local translation is an offset, so anchoring by it would
    /// park the gizmo near the parent's origin rather than on the child.
    #[test]
    fn a_child_is_anchored_where_it_is_drawn() {
        let mut world = somnium_ecs::World::new();
        let parent = world.spawn((
            Transform::from_translation(glam::Vec3::new(10.0, 0.0, 0.0)),
            WorldTransform(glam::Mat4::from_translation(glam::Vec3::new(
                10.0, 0.0, 0.0,
            ))),
        ));
        let child = world.spawn((
            Transform::from_translation(glam::Vec3::new(0.0, 2.0, 0.0)),
            WorldTransform(glam::Mat4::from_translation(glam::Vec3::new(
                10.0, 2.0, 0.0,
            ))),
            crate::Parent { entity: parent },
        ));
        assert_eq!(
            super::gizmo_anchor(&world, Some(child)),
            Some(glam::Vec3::new(10.0, 2.0, 0.0))
        );
    }

    /// A world-space gizmo result must cross the inverse parent transform
    /// before it is stored in the child's local `Transform`. Translation-only
    /// parents hid this bug; rotation and non-uniform scale expose it.
    #[test]
    fn a_child_gizmo_world_delta_is_written_back_in_parent_local_space() {
        let parent = glam::Mat4::from_scale_rotation_translation(
            glam::Vec3::new(2.0, 3.0, 4.0),
            glam::Quat::from_rotation_y(90.0_f32.to_radians()),
            glam::Vec3::new(10.0, -2.0, 5.0),
        );
        let start_local = glam::Vec3::new(1.0, 2.0, 3.0);
        let start_world = parent.transform_point3(start_local);
        let delta = glam::Vec3::new(4.0, -3.0, 2.0);
        let new_local = world_to_local_translation(parent.inverse(), start_world + delta);

        assert!(
            parent
                .transform_point3(new_local)
                .abs_diff_eq(start_world + delta, 1e-4),
            "the stored local point did not reproduce the gizmo's world result"
        );
        assert_ne!(
            new_local,
            start_local + delta,
            "adding the world delta directly would only be valid for an identity parent"
        );
    }

    /// Locked and hidden exist to stop the viewport moving something. The
    /// gizmo is the viewport moving something.
    #[test]
    fn a_locked_or_hidden_entity_offers_no_handle() {
        for flags in [
            EditorFlags {
                locked: true,
                ..EditorFlags::default()
            },
            EditorFlags {
                hidden: true,
                ..EditorFlags::default()
            },
        ] {
            let mut world = somnium_ecs::World::new();
            let entity = world.spawn((
                Transform::from_translation(glam::Vec3::ONE),
                WorldTransform::identity(),
                flags,
            ));
            assert_eq!(super::gizmo_anchor(&world, Some(entity)), None);
        }
        assert_eq!(super::gizmo_anchor(&somnium_ecs::World::new(), None), None);
    }

    /// A ray that starts inside a box hits it where it leaves, never at a
    /// negative distance (the box stays pickable) and never at zero (a
    /// town-wide mesh around the camera would otherwise win every click).
    #[test]
    fn a_ray_starting_inside_a_box_hits_it_at_its_exit() {
        assert_eq!(
            ray_aabb_distance(
                glam::Vec3::ZERO,
                glam::Vec3::Z,
                glam::Vec3::splat(-1.0),
                glam::Vec3::splat(1.0),
            ),
            Some(1.0)
        );
    }

    use super::FOLIAGE_PALETTE;

    /// Every palette entry's mesh is one the fetch script knows how to get.
    ///
    /// The failure mode this pins is quiet: a typo in a path, or an entry added
    /// without adding it to the script, gives a brush that warns "not
    /// installed" forever, and nobody can tell from that whether the download
    /// was never run or the name is wrong.
    #[test]
    fn the_palette_matches_the_fetch_script() {
        let script = include_str!("../../../tools/fetch_foliage.sh");
        let listed: Vec<&str> = script
            .split("ALL=(")
            .nth(1)
            .expect("the script still declares ALL=(")
            .split(')')
            .next()
            .expect("ALL=( is still closed")
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect();

        for entry in FOLIAGE_PALETTE {
            // `assets/foliage/<slug>/<slug>_2k.gltf`
            let slug = entry
                .path
                .strip_prefix("assets/foliage/")
                .and_then(|rest| rest.split('/').next())
                .unwrap_or_else(|| panic!("{} is not under assets/foliage", entry.name));
            assert!(
                listed.contains(&slug),
                "palette entry {} wants {slug}, which tools/fetch_foliage.sh does not fetch",
                entry.name
            );
            assert!(
                entry.path.ends_with(&format!("/{slug}_2k.gltf")),
                "{} does not follow <slug>/<slug>_2k.gltf, which is the layout                  the fetch script writes",
                entry.name
            );
        }

        for slug in listed {
            assert!(
                FOLIAGE_PALETTE.iter().any(|e| e.path.contains(slug)),
                "the fetch script downloads {slug}, which no palette entry uses"
            );
        }
    }

    /// The combo box lists exactly what the palette holds, in order.
    ///
    /// `somnium_ui` sits below `somnium_core` in the dependency graph, so it
    /// cannot read `FOLIAGE_PALETTE` and keeps its own display list. That is a
    /// duplicate, and this is what stops it drifting — a mislabelled entry
    /// paints something other than what it says.
    #[test]
    fn the_combo_box_lists_the_palette() {
        assert_eq!(
            somnium_ui::FOLIAGE_KIND_NAMES.len(),
            FOLIAGE_PALETTE.len(),
            "the palette and the UI's name list are different lengths"
        );
        for (index, entry) in FOLIAGE_PALETTE.iter().enumerate() {
            assert_eq!(
                somnium_ui::FOLIAGE_KIND_NAMES[index],
                entry.name,
                "palette index {index} disagrees about its name"
            );
        }
    }

    /// Every entry's brush defaults have to be usable, not merely present.
    ///
    /// A scale range the wrong way round, a density of zero on a spread brush
    /// or a layer index past the table are all silent: the brush simply places
    /// nothing and the author concludes the mesh is broken.
    #[test]
    fn every_palette_entry_can_actually_paint() {
        let layers = somnium_renderer::terrain::textures::TERRAIN_LAYER_COUNT;
        for entry in FOLIAGE_PALETTE {
            assert!(
                entry.scale_min > 0.0 && entry.scale_min <= entry.scale_max,
                "{}: scale range {}..{} is empty or inverted",
                entry.name,
                entry.scale_min,
                entry.scale_max
            );
            assert!(
                entry.single || entry.density > 0.0,
                "{}: a spread brush at zero density places nothing",
                entry.name
            );
            assert!(
                u32::from(entry.layer) < layers,
                "{}: layer {} is past the {layers}-layer table",
                entry.name,
                entry.layer
            );
            assert!(
                (0.0..=1.0).contains(&entry.min_layer_weight),
                "{}: a layer threshold above 1 can never be met",
                entry.name
            );
            assert!(
                (0.0..=90.0).contains(&entry.max_tilt_deg)
                    && (0.0..=90.0).contains(&entry.max_slope_deg),
                "{}: angles are degrees from vertical and horizontal, 0..=90",
                entry.name
            );
        }
    }
}

impl<G: GameApp> Engine<G> {
    fn apply_authoring_graph(
        &mut self,
        catalogue: &str,
        json: &str,
        apply: bool,
        preview: bool,
        document_source: Option<&str>,
    ) -> Result<String, String> {
        if crate::story_authoring::is_story_catalogue(catalogue) {
            return self.apply_story_document(catalogue, json, apply, preview, document_source);
        }
        if !apply {
            let catalogue_def = match catalogue {
                "somnium.scatter" => somnium_ui::graph::scatter::catalogue(),
                "somnium.behavior" => somnium_ui::graph::behavior::catalogue(),
                _ => return Err("Open a scatter or behavior graph first".into()),
            };
            let graph = somnium_ui::graph::serial::from_json(json, &catalogue_def)
                .map_err(|e| e.to_string())?;
            // Source graphs can be saved as drafts; Preview and Apply enforce
            // runtime validity without discarding the designer's work.
            let validation = if catalogue == "somnium.scatter" {
                somnium_ui::graph::scatter::compile(&graph).map(|_| ())
            } else {
                somnium_ui::graph::behavior::compile(&graph).map(|_| ())
            };
            let path = document_source.map(std::path::PathBuf::from).or_else(|| {
                rfd::FileDialog::new()
                    .add_filter("Authoring graph", &["somgraph"])
                    .set_directory("assets")
                    .set_file_name("NewGraph.somgraph")
                    .save_file()
            });
            if let Some(path) = path {
                crate::save_game::atomic_write(&path, json.as_bytes())?;
                if let Some(ui) = &mut self.ui_manager {
                    ui.set_authoring_graph_source(&path.to_string_lossy());
                }
                return Ok(validation.map_or_else(
                    |error| format!("Saved draft · {error}"),
                    |()| format!("Saved {}", path.display()),
                ));
            }
            return Ok("Graph save cancelled".into());
        }
        if catalogue == "somnium.behavior" && preview {
            let graph = somnium_ui::graph::serial::from_json(
                json,
                &somnium_ui::graph::behavior::catalogue(),
            )
            .map_err(|e| e.to_string())?;
            somnium_ui::graph::behavior::compile(&graph)?;
            return Ok(format!(
                "Behavior valid · {} nodes · Apply attaches to the selected entity",
                graph.nodes().len()
            ));
        }
        let source = self
            .selection
            .primary
            .ok_or("Select a scene entity first")?;
        if catalogue == "somnium.behavior" {
            let before = crate::scene_schema::scene_to_json(&mut self.world, &self.type_registry);
            crate::ai::attach_behavior(&mut self.world, source, json.to_owned())?;
            let after = crate::scene_schema::scene_to_json(&mut self.world, &self.type_registry);
            self.undo_stack
                .push_silent(Box::new(crate::prefab::PrefabEditCommand::new(
                    before, after,
                )));
            self.after_selection_change();
            self.scene_dirty = true;
            return Ok("Attached behavior graph to selected entity".into());
        }
        if catalogue != "somnium.scatter" {
            return Err("Open a scatter or behavior graph first".into());
        }
        let graph =
            somnium_ui::graph::serial::from_json(json, &somnium_ui::graph::scatter::catalogue())
                .map_err(|e| e.to_string())?;
        let rule = somnium_ui::graph::scatter::compile(&graph)?;
        let origin = self
            .world
            .get::<Transform>(source)
            .map_or(glam::Vec3::ZERO, |t| t.translation);
        let settings = crate::scatter_scene::ScatterSettings::for_source(&self.world, source);
        let origin = self
            .world
            .get::<WorldTransform>(source)
            .map_or(origin, |transform| transform.0.w_axis.truncate());
        let (min, max) = settings.region(origin)?;
        let terrains: Vec<_> = self
            .world
            .entities()
            .filter_map(|e| {
                let component = self.world.get::<TerrainComponent>(e)?;
                Some((
                    component.terrain_id,
                    self.world
                        .get::<Transform>(e)
                        .map_or(glam::Mat4::IDENTITY, Transform::to_matrix),
                    self.world
                        .get::<crate::scatter_scene::SurfaceTagsComponent>(e)
                        .cloned()
                        .unwrap_or_default()
                        .tags(),
                ))
            })
            .collect();
        let images = rule.load_images(min, max)?;
        let renderer = &mut self.renderer;
        let snapshots =
            crate::scatter_scene::bake(&self.world, source, &rule, min, max, &images, |p| {
                let sample = |renderer: &mut Option<SomniumRenderer>,
                              x: f32,
                              z: f32|
                 -> Option<(f32, usize)> {
                    if terrains.is_empty() {
                        return Some((origin.y, usize::MAX));
                    }
                    let renderer = renderer.as_mut()?;
                    let mut best: Option<(f32, usize)> = None;
                    for (index, (id, model, _)) in terrains.iter().enumerate() {
                        if let Some(terrain) = renderer.terrain_mut(*id) {
                            terrain.model = *model;
                            if let Some(hit) = terrain.raycast(
                                glam::Vec3::new(x, origin.y + 10_000.0, z),
                                glam::Vec3::NEG_Y,
                            ) {
                                if best.is_none_or(|(height, _)| hit.y > height) {
                                    best = Some((hit.y, index));
                                }
                            }
                        }
                    }
                    best
                };
                let (height, terrain_index) = sample(renderer, p.x, p.y)?;
                let dx = sample(renderer, p.x + 0.1, p.y).map_or(height, |v| v.0)
                    - sample(renderer, p.x - 0.1, p.y).map_or(height, |v| v.0);
                let dz = sample(renderer, p.x, p.y + 0.1).map_or(height, |v| v.0)
                    - sample(renderer, p.x, p.y - 0.1).map_or(height, |v| v.0);
                let tags = terrains.get(terrain_index).map_or_else(
                    || std::collections::BTreeMap::from([("ground".into(), 1.0)]),
                    |terrain| terrain.2.clone(),
                );
                Some(somnium_asset::scatter::SurfacePoint {
                    position: glam::Vec3::new(p.x, height, p.y),
                    normal: glam::Vec3::new(-dx, 0.2, -dz).normalize(),
                    tags,
                })
            })?;
        let count = snapshots.len();
        if preview {
            return Ok(format!(
                "Preview: {count} instances in {:.1} × {:.1} m · Apply creates one undo step",
                settings.width, settings.depth
            ));
        }
        let commands = snapshots
            .into_iter()
            .map(|snapshot| {
                Box::new(CreateEntityCmd::new(snapshot)) as Box<dyn crate::EditorCommand>
            })
            .collect();
        self.undo_stack.push(
            Box::new(crate::editor_commands::CommandGroup::new(
                "Apply scatter graph",
                commands,
            )),
            &mut self.world,
            &mut self.selection.primary,
        );
        self.scene_dirty |= count > 0;
        Ok(format!(
            "Scattered {count} instances in {:.1} × {:.1} m; Undo reverses the batch",
            settings.width, settings.depth
        ))
    }
}

#[path = "app_designer.rs"]
mod designer;

#[path = "app_authoring.rs"]
mod authoring_host;

#[path = "app_welcome.rs"]
mod welcome_host;

#[path = "app_import_cache.rs"]
mod import_cache;

#[path = "app_play_input.rs"]
mod play_input;

#[path = "app_material_studio.rs"]
mod material_studio_host;

#[path = "app_story.rs"]
mod story_host;

#[path = "app_cell_streaming.rs"]
mod cell_streaming_host;
#[path = "app_editing.rs"]
mod editing_host;

include!("app_project_foliage.rs");
