//! Embeds the shipped recurring profiles so a release binary installed outside
//! this repository still certifies recurring handlers.

use std::env;
use std::fs;
use std::path::Path;

const EMBEDDED_DIRS: &[&str] = &["builtin/recurring", "recurring"];

fn main() {
    let manifest_dir = env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let profiles_root = Path::new(&manifest_dir).join("profiles");
    println!("cargo:rerun-if-changed=profiles");
    // php/*.php are embedded with include_str!, which cargo tracks itself.

    let mut entries = Vec::new();
    for dir in EMBEDDED_DIRS {
        let path = profiles_root.join(dir);
        println!("cargo:rerun-if-changed={}", path.display());
        let mut files = fs::read_dir(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
            .map(|entry| entry.expect("profile dir entry").path())
            .filter(|file| file.extension().is_some_and(|ext| ext == "json"))
            .collect::<Vec<_>>();
        files.sort();
        for file in files {
            let name = file.file_name().expect("file name").to_string_lossy();
            entries.push(format!(
                "    ({:?}, include_str!({:?})),\n",
                format!("{dir}/{name}"),
                file.display().to_string()
            ));
        }
    }

    let out = Path::new(&env::var("OUT_DIR").expect("OUT_DIR")).join("embedded_profiles.rs");
    fs::write(
        out,
        format!(
            "/// (path relative to profiles/, contents) for every shipped profile.\n\
             pub const EMBEDDED_PROFILES: &[(&str, &str)] = &[\n{}];\n",
            entries.concat()
        ),
    )
    .expect("write embedded_profiles.rs");
}
