//! `fetch-guest`, `images` and `embed-files`: the files of the Linux itself.

use crate::args::CommonVmArgs;
use pocketbox::places::cache_dir;
use std::io::{self, Write};
use std::path::PathBuf;
use unkernel_rs::Vm;
use unkernel_rs::cache::{KernelCacheMode, list_cached_distro_images, prepare_artifacts_for_cpus};
use wasmtime::{Config, Engine, Result};

pub fn fetch(args: CommonVmArgs) -> Result<i32> {
    let mut wt_cfg = Config::new();
    wt_cfg.wasm_threads(true);
    wt_cfg.shared_memory(true);
    wt_cfg.wasm_simd(true);
    wt_cfg.epoch_interruption(true);
    let engine = Engine::new(&wt_cfg)?;

    let cache_root = args.cache_dir.clone().unwrap_or_else(cache_dir);
    let distro = if args.distro == "none" {
        None
    } else {
        Some(args.distro.as_str())
    };
    let art = prepare_artifacts_for_cpus(
        &engine,
        args.bundle.as_deref(),
        distro,
        args.distro_file.as_deref(),
        &cache_root,
        &args.unkernel_version,
        args.offline,
        true,
        KernelCacheMode::from_options(args.rebuild_cache, args.no_disk_cache),
        args.cpus(),
    )?;

    println!(
        "Ready ({}) in {} ms\n  cache_dir: {}\n  cwasm:     {}\n  distro:    {}\n  initrd:    {} KiB",
        if art.from_cwasm_cache {
            "reused compiled kernel"
        } else {
            "compiled kernel"
        },
        art.load_ms,
        art.cache_dir.display(),
        if args.no_disk_cache {
            "disabled".into()
        } else {
            art.cwasm_path.display().to_string()
        },
        art.distro_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "none".into()),
        art.initrd.len() / 1024
    );
    Ok(0)
}

pub fn images(cache_dir: Option<PathBuf>) -> Result<i32> {
    let cache_root = cache_dir.unwrap_or_else(pocketbox::places::cache_dir);
    let images = list_cached_distro_images(&cache_root)?;
    let mut out = io::stdout().lock();
    writeln!(out, "Cache directory {}", cache_root.display())?;
    if images.is_empty() {
        writeln!(out, "No cached distro images found.")?;
        return Ok(0);
    }

    writeln!(
        out,
        "\n{:<16} {:<24} {:>10}  PATH",
        "IMAGE", "RELEASE", "SIZE (MiB)"
    )?;
    for image in images {
        let name = image.path.file_name().unwrap_or_default().to_string_lossy();
        let size_mib = image.size_bytes as f64 / 1_048_576.0;
        writeln!(
            out,
            "{name:<16} {:<24} {size_mib:>10.1}  {}",
            image.release,
            image.path.display()
        )?;
    }
    Ok(0)
}

/// `pocketbox embed-files`: the Linux of this executable, or that in the cache.
pub fn embed_files(vm: CommonVmArgs, dir: PathBuf) -> Result<i32> {
    let files = pocketbox::guest_files();
    // Without the compiled kernel, as a plain build is, it is compiled below.
    if let Some(files) = files.filter(|files| files.iter().any(|f| f.name == "kernel.cwasm")) {
        std::fs::create_dir_all(&dir)?;
        for file in files {
            std::fs::write(dir.join(file.name), file.bytes)?;
        }
        return Ok(0);
    }
    // scripts/core.sh comes here.
    Vm::write_embedded_files(&vm.to_vm_config()?, &dir)?;
    Ok(0)
}
