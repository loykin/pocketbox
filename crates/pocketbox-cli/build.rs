//! `POCKETBOX_NOTICES` names the text with the licences of all that is in the executable, which the
//! `licenses` command prints: scripts/release/notices.py writes it.

use std::{env, fs, path::Path};

fn main() {
    println!("cargo:rerun-if-env-changed=POCKETBOX_NOTICES");
    println!("cargo:rerun-if-changed=build.rs");
    let notices = match env::var("POCKETBOX_NOTICES") {
        Ok(file) if !file.is_empty() => {
            let path =
                fs::canonicalize(&file).unwrap_or_else(|e| panic!("POCKETBOX_NOTICES={file}: {e}"));
            println!("cargo:rerun-if-changed={}", path.display());
            format!("Some(include_str!({path:?}))")
        }
        _ => "None".into(),
    };
    let out = env::var_os("OUT_DIR").unwrap();
    fs::write(Path::new(&out).join("notices.rs"), notices).unwrap();
}
