# Packing a game

Somnium only (not in Lucid yet). A player's build of a game can ship its content in a few pack files instead of
thousands of loose files. The crate is `somnium_vfs`.

## How reads work

A game mounts its packs when it starts, usually every `*.pak` in one folder:

```rust
somnium_vfs::mount_dir(&game_root, &game_root.join("paks"))?;
```

From then on, a read under that root that goes through `somnium_vfs` (the engine's model, image, material, sound,
scene, terrain and world-partition loaders among them) asks the mounted packs first and falls back to the disk for a
path no pack holds. A later pack wins over an earlier one for the same path. A run that mounts nothing (the editor,
development, tests) reads exactly as before. In a player run with packs mounted, the asset inventory is listed once
from the packs instead of rescanning folders.

The calls mirror the standard library: `somnium_vfs::read`, `open`, `exists`, `is_file`, `read_dir`, `walk_files` and
the rest. Code that reads content with `std::fs` sees only loose files, so a game should use these calls for anything
it ships in a pack. `somnium_vfs::misses()` lists every path a read asked for under a mounted root and found nowhere, for a check
run.

## The format

A pack is the magic `SOMPAK02`, then the files' bytes, then an index, then a trailer giving the index's offset and
length. Each index entry holds the path (relative to the mounted root, forward slashes; lookups ignore case, as
Windows does), the file's offset and length, and a stamp of its content. The stamp is what `modified` returns, so a
file reads as changed only when its bytes changed, not whenever its pack is rewritten.

Files of 1 MiB and more start on a 1 MiB boundary, so Steam's patcher, which works in 1 MiB chunks, finds them
unchanged when files before them grow or shrink. The cost is some padding between large files.

Each file's bytes and the index are scrambled with a fixed key, so a pack does not show its pictures, models and file
names to a hex viewer or a file-carving tool. **This is obscuring, not encryption:** the key ships in the game.

`somnium_vfs::write_pack(out, files)` writes a pack from (path in the pack, file on disk) pairs. It serves tests and
tools; a game's packager writes the same format.

## Looking inside a pack

```sh
cargo run -p somnium_vfs --example pak -- list <game folder>            # every packed file and its size
cargo run -p somnium_vfs --example pak -- has  <game folder> <path>     # is this file in the packs (or loose)?
cargo run -p somnium_vfs --example pak -- cat  <game folder> <path>     # write one file's bytes to stdout
```

`<game folder>` is the folder that holds `paks/`.
