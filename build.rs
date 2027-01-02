//! Puts the guest into the program, so that it needs no network where it runs. The files are fetched
//! once per user, from the release that guest.json names, and checked against its digests. The kernel
//! is compiled by the first start, and kept in the cache.
//!
//! `POCKETBOX_EMBED` names a folder that `pocketbox embed-files` wrote to take them from there, with
//! the compiled kernel, and nothing is fetched. If it is set but empty, nothing is put in: that is
//! for the programs which make those files, and for tests.
//!
//! The files are not under this repository's licence (the kernel is GPL-2.0-only), so they are
//! never kept in it.

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{env, fs};

fn main() {
    println!("cargo:rerun-if-env-changed=POCKETBOX_EMBED");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=guest.json");
    let guest = fs::read_to_string("guest.json").unwrap();
    let guest: Value = serde_json::from_str(&guest).unwrap();
    let text = |name: &str| guest[name].as_str().unwrap();
    for name in ["release", "linux", "alpine"] {
        let variable = name.to_uppercase();
        println!("cargo:rustc-env=POCKETBOX_GUEST_{variable}={}", text(name));
    }
    let pinned = pinned(&guest);
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let value = match env::var_os("POCKETBOX_EMBED") {
        Some(dir) if dir.is_empty() => "None".into(),
        Some(dir) => {
            let dir = fs::canonicalize(&dir).unwrap_or_else(|e| {
                panic!(
                    "POCKETBOX_EMBED={}: {e}. It has to be a full path",
                    dir.display()
                )
            });
            for name in ["unkernel.wasm", "kernel.cwasm", "alpine.erofs"] {
                println!("cargo:rerun-if-changed={}", dir.join(name).display());
            }
            // What the program says of its guest has to be true.
            for file in &pinned {
                let path = dir.join(file.name);
                assert!(
                    right(&path, &file.sha256).is_some(),
                    "{} is missing, or not that of {}",
                    path.display(),
                    text("release")
                );
            }
            files(&dir, true)
        }
        None => {
            fetch(&out, text("version"), &pinned).unwrap_or_else(|e| {
                panic!(
                    "{e}\n\nThe first build needs the network, for the Linux that goes into the \
                     program. To build without it, name in POCKETBOX_EMBED a folder that \
                     `pocketbox embed-files` wrote elsewhere."
                )
            });
            files(&out, false)
        }
    };
    fs::write(out.join("embedded.rs"), value).unwrap();
}

/// The files in `dir` as an expression for `src/embedded.rs`.
fn files(dir: &Path, compiled: bool) -> String {
    let include = |name: &str| {
        let path = dir.join(name);
        assert!(path.is_file(), "{} is missing", path.display());
        format!("include_bytes!({path:?})")
    };
    format!(
        "Some(Files {{ bundle: {}, kernel: {}, alpine: {} }})",
        include("unkernel.wasm"),
        if compiled {
            include("kernel.cwasm")
        } else {
            "&[]".into()
        },
        include("alpine.erofs"),
    )
}

/// The files of the guest: name, digest, and where they are.
struct Pinned {
    name: &'static str,
    sha256: String,
    urls: Vec<String>,
}

fn pinned(guest: &Value) -> Vec<Pinned> {
    let release = guest["release"].as_str().unwrap();
    let releases = "https://github.com/loykin/pocketbox/releases/download";
    let of = |name| {
        let file = &guest["files"][name];
        // Our release is not there before its tag is pushed. The digest decides anyway.
        let also = file["also"].as_array().unwrap().iter();
        let also = also.map(|url| url.as_str().unwrap().to_owned());
        Pinned {
            name,
            sha256: file["sha256"].as_str().unwrap().to_owned(),
            urls: std::iter::once(format!("{releases}/{release}/{name}"))
                .chain(also)
                .collect(),
        }
    };
    vec![of("unkernel.wasm"), of("alpine.erofs")]
}

/// The file at `path`, if it is the right one.
fn right(path: &Path, sha256: &str) -> Option<Vec<u8>> {
    fs::read(path).ok().filter(|bytes| digest(bytes) == sha256)
}

/// Puts the files into `out`, from the cache of this user if they are there.
fn fetch(out: &Path, version: &str, files: &[Pinned]) -> Result<(), String> {
    let cache = cache();
    for file in files {
        let to = out.join(file.name);
        if right(&to, &file.sha256).is_some() {
            continue;
        }
        // By digest, so that projects with other guests do not take the place of each other. The
        // second is where the programs and scripts of this repository have it.
        let kept = cache.as_ref().map(|dir| {
            [
                dir.join("guest").join(&file.sha256),
                dir.join(format!("v{version}")).join(file.name),
            ]
        });
        let there = kept.iter().flatten();
        let bytes = match there.clone().find_map(|path| right(path, &file.sha256)) {
            Some(bytes) => bytes,
            None => {
                let bytes = download(file)?;
                // Another build fetches it again if it cannot be kept.
                if let Some([path, _]) = &kept {
                    let _ = keep(path, &bytes);
                }
                bytes
            }
        };
        fs::write(&to, bytes).map_err(|e| format!("{}: {e}", to.display()))?;
    }
    Ok(())
}

/// Where programs with the library keep theirs too, see `src/places.rs`.
fn cache() -> Option<PathBuf> {
    let var = |name| {
        env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(dir) = var("POCKETBOX_CACHE_DIR") {
        return Some(dir);
    }
    if cfg!(windows) {
        return Some(var("LOCALAPPDATA")?.join("pocketbox").join("cache"));
    }
    let xdg = var("XDG_CACHE_HOME").filter(|dir| dir.is_absolute());
    let dir = xdg.or_else(|| Some(var("HOME")?.join(".cache")))?;
    Some(dir.join("pocketbox"))
}

fn digest(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// From the first place that has the right one.
fn download(file: &Pinned) -> Result<Vec<u8>, String> {
    let agent = ureq::AgentBuilder::new()
        .https_only(true)
        .try_proxy_from_env(true)
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(60))
        .build();
    let once = |url: &str| -> Result<Vec<u8>, String> {
        let answer = agent.get(url).call().map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        let mut body = answer.into_reader().take(64 << 20);
        body.read_to_end(&mut bytes)
            .map_err(|e| format!("{url}: {e}"))?;
        let got = digest(&bytes);
        if got != file.sha256 {
            return Err(format!(
                "{url}: its SHA-256 is {got} and not {}",
                file.sha256
            ));
        }
        Ok(bytes)
    };
    let mut failed = Vec::new();
    for _ in 0..3 {
        failed.clear();
        for url in &file.urls {
            match once(url) {
                Ok(bytes) => return Ok(bytes),
                Err(e) => failed.push(e),
            }
        }
    }
    Err(failed.join("\n"))
}

/// Never leaves half a file there, and other builds may do the same now.
fn keep(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.persist(path)?;
    Ok(())
}
