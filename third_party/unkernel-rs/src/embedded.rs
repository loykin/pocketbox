//! A guest the program carries itself, instead of one in the cache.

use crate::cache::{
    DEFAULT_ALPINE_SHA256, DEFAULT_BUNDLE_SHA256, DEFAULT_UNKERNEL_VERSION, KernelCacheMode,
    prepare_artifacts_for_cpus, resolve_bundle_path, sha256_hex,
};
pub use crate::disk::Image;
use std::fs::File;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use wasmtime::{Config, Engine, Result, bail};

/// The contents of what [`crate::Vm::write_embedded_files`] wrote for this very program.
pub struct Files {
    /// The upstream release: kernel, initramfs, command line, data disk.
    pub bundle: &'static [u8],
    /// Its kernel, patched and compiled for this processor. Empty if the first start is to do that.
    pub kernel: &'static [u8],
    pub alpine: &'static [u8],
}

static FILES: OnceLock<Files> = OnceLock::new();
static ROOT: Mutex<Option<Arc<dyn Image>>> = Mutex::new(None);

/// Makes VMs that boot from now on use `image`, labelled `kwroot`, instead of the Alpine image.
pub fn provide_root(image: Arc<dyn Image>) {
    *ROOT.lock().unwrap() = Some(image);
}

/// Disks for one VM that the program brings itself.
#[derive(Clone)]
pub struct Disks {
    /// Labelled `kwroot`, instead of the Alpine image.
    pub root: Arc<dyn Image>,
    /// The data disk, and the file it is in. Snapshots of a VM do not know it.
    pub data: (Arc<File>, Arc<dyn Image>),
}

impl std::fmt::Debug for Disks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Disks").finish_non_exhaustive()
    }
}

pub(crate) fn root() -> Option<Arc<dyn Image>> {
    ROOT.lock().unwrap().clone()
}

/// Makes VMs use `files` for the default release, before the first one boots.
///
/// # Safety
/// `kernel` is native code that will run as it is.
pub unsafe fn provide(files: Files) {
    let _ = FILES.set(files);
}

/// Gets the reason why a kernel is compiled.
pub type Tell = Arc<dyn Fn(&str) + Send + Sync>;

static TELL: Mutex<Option<Tell>> = Mutex::new(None);

/// Has `tell` called before a kernel is compiled, which takes long.
pub fn tell_of_compiling(tell: Tell) {
    *TELL.lock().unwrap() = Some(tell);
}

pub(crate) fn compiling(why: &str) {
    let tell = TELL.lock().unwrap().clone();
    if let Some(tell) = tell {
        tell(why);
    }
}

pub(crate) fn get() -> Option<&'static Files> {
    FILES.get()
}

/// Writes to `dir` the files of [`Files`].
pub(crate) fn write(
    mut config: Config,
    cache_root: &Path,
    offline: bool,
    dir: &Path,
) -> Result<()> {
    if !pocketbox_cpu::enabled() {
        bail!("the kernel has to be compiled for the JIT, which is off or not for this processor");
    }
    // With a target named, only the processor features named are used, not all this one has.
    let system = match std::env::consts::OS {
        "macos" => "apple-darwin",
        "windows" => "pc-windows-msvc",
        _ => "unknown-linux-gnu",
    };
    config.target(&format!("{}-{system}", std::env::consts::ARCH))?;
    for feature in pocketbox_cpu::KERNEL_FEATURES {
        // SAFETY: wasmtime checks them against the processor before it runs the code.
        unsafe { config.cranelift_flag_enable(feature) };
    }
    let engine = &Engine::new(&config)?;
    let art = prepare_artifacts_for_cpus(
        engine,
        None,
        Some("alpine"),
        None,
        cache_root,
        DEFAULT_UNKERNEL_VERSION,
        offline,
        true,
        // What is in the cache was compiled for this very processor.
        KernelCacheMode::MemoryOnly,
        1,
    )?;
    let (bundle, alpine) = match get() {
        Some(files) => (files.bundle.to_vec(), files.alpine.to_vec()),
        None => {
            let path = resolve_bundle_path(None, cache_root, DEFAULT_UNKERNEL_VERSION, offline)?;
            let Some(alpine) = art.distro_path else {
                bail!("no Alpine image");
            };
            (std::fs::read(path)?, std::fs::read(alpine)?)
        }
    };
    std::fs::create_dir_all(dir)?;
    for (bytes, name, pin) in [
        (bundle, "unkernel.wasm", DEFAULT_BUNDLE_SHA256),
        (alpine, "alpine.erofs", DEFAULT_ALPINE_SHA256),
    ] {
        if sha256_hex(&bytes) != pin {
            bail!("{name} is not the pinned one");
        }
        std::fs::write(dir.join(name), bytes)?;
    }
    std::fs::write(dir.join("kernel.cwasm"), art.module.serialize()?)?;
    Ok(())
}
