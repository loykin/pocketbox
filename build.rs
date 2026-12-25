//! Puts the guest into the executable: with `POCKETBOX_EMBED` naming a directory that
//! `pocketbox embed-files` wrote, `src/embedded.rs` includes the files there. Without it the
//! executable looks for them in its cache and downloads them. See scripts/pack.sh.
//!
//! `POCKETBOX_NOTICES` names the text with the licences of all this, which the `licenses` command
//! prints: scripts/release/notices.py writes it.
//!
//! The files are not under this repository's licence (the kernel is GPL-2.0-only), so they are
//! never kept in it.

use std::{env, fs, path::Path};

fn main() {
    println!("cargo:rerun-if-env-changed=POCKETBOX_EMBED");
    println!("cargo:rerun-if-env-changed=POCKETBOX_NOTICES");
    println!("cargo:rerun-if-changed=build.rs");
    let value = match env::var("POCKETBOX_EMBED") {
        Ok(dir) if !dir.is_empty() => {
            let dir =
                fs::canonicalize(&dir).unwrap_or_else(|e| panic!("POCKETBOX_EMBED={dir}: {e}"));
            let include = |name: &str| {
                let path = dir.join(name);
                assert!(path.is_file(), "{} is missing", path.display());
                println!("cargo:rerun-if-changed={}", path.display());
                format!("include_bytes!({path:?})")
            };
            format!(
                "Some(Files {{ bundle: {}, kernel: {}, alpine: {} }})",
                include("unkernel.wasm"),
                include("kernel.cwasm"),
                include("alpine.erofs"),
            )
        }
        _ => "None".into(),
    };
    let out = env::var_os("OUT_DIR").unwrap();
    fs::write(Path::new(&out).join("embedded.rs"), value).unwrap();
    let notices = match env::var("POCKETBOX_NOTICES") {
        Ok(file) if !file.is_empty() => {
            let path =
                fs::canonicalize(&file).unwrap_or_else(|e| panic!("POCKETBOX_NOTICES={file}: {e}"));
            println!("cargo:rerun-if-changed={}", path.display());
            format!("Some(include_str!({path:?}))")
        }
        _ => "None".into(),
    };
    fs::write(Path::new(&out).join("notices.rs"), notices).unwrap();
}
