//! Look inside a game's pack files, the way the game reads them.
//!
//!   cargo run -p somnium_vfs --example pak -- list  <game folder>            every packed file and its size
//!   cargo run -p somnium_vfs --example pak -- has   <game folder> <path>     is this file in the packs (or loose)?
//!   cargo run -p somnium_vfs --example pak -- cat   <game folder> <path>     write one file's bytes to stdout
//!
//! `<game folder>` is the folder that holds `paks/`.
use std::io::Write;
use std::path::Path;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(verb), Some(root)) = (args.first(), args.get(1)) else {
        return Err("usage: pak list|has|cat <game folder> [path]".into());
    };
    let root = Path::new(root);
    somnium_vfs::mount_dir(root, &root.join("paks"))?;
    match (verb.as_str(), args.get(2)) {
        ("list", _) => {
            let mut out = std::io::stdout().lock();
            for dir in ["assets", "scenes", "data"] {
                for file in somnium_vfs::walk_files(root.join(dir)) {
                    let name = file.strip_prefix(root).unwrap_or(&file).to_string_lossy().replace('\\', "/");
                    writeln!(out, "{:>11}  {name}", somnium_vfs::len(&file).unwrap_or(0))?;
                }
            }
        }
        ("has", Some(path)) => println!("{}", somnium_vfs::is_file(root.join(path))),
        ("cat", Some(path)) => std::io::stdout().lock().write_all(&somnium_vfs::read(root.join(path))?)?,
        _ => return Err("usage: pak list|has|cat <game folder> [path]".into()),
    }
    Ok(())
}
