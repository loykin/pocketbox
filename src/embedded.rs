//! The guest inside the executable, if it was built with one (see build.rs).

use unkernel_rs::DEFAULT_UNKERNEL_VERSION;
use unkernel_rs::embedded::{Files, provide};
use wasmtime::{Result, bail};

static FILES: Option<Files> = include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

/// A file of the Linux in this program.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct GuestFile {
    /// Its name in the folder that `POCKETBOX_EMBED` names for a build.
    pub name: &'static str,
    /// What is in it.
    pub bytes: &'static [u8],
}

impl std::fmt::Debug for GuestFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({} bytes)", self.name, self.bytes.len())
    }
}

/// The files of the Linux that this program carries, which a build puts in. Without `kernel.cwasm`
/// the first machine on a computer compiles the kernel, and keeps it in
/// [`cache_dir`](crate::places::cache_dir). None if `POCKETBOX_EMBED` was set but empty for the
/// build: then machines start only where the files are in that folder. None is ever downloaded.
pub fn guest_files() -> Option<Vec<GuestFile>> {
    let files = FILES.as_ref()?;
    let named = [
        ("unkernel.wasm", files.bundle),
        ("kernel.cwasm", files.kernel),
        ("alpine.erofs", files.alpine),
    ];
    let there = named.into_iter().filter(|(_, bytes)| !bytes.is_empty());
    Some(
        there
            .map(|(name, bytes)| GuestFile { name, bytes })
            .collect(),
    )
}

/// Says what to do where there is no Linux to start.
pub fn check() -> Result<()> {
    let kept = || {
        let version = format!("v{DEFAULT_UNKERNEL_VERSION}");
        crate::places::cache_dir()
            .join(version)
            .join("unkernel.wasm")
    };
    if FILES.is_none() && !kept().is_file() {
        bail!(
            "this program was built without its Linux: POCKETBOX_EMBED was set but empty. Build it \
             again without that variable"
        );
    }
    Ok(())
}

/// Makes VMs use it.
pub fn install() {
    if let Some(Files {
        bundle,
        kernel,
        alpine,
    }) = FILES
    {
        // SAFETY: scripts/core.sh had this program write it, or it is empty.
        unsafe {
            provide(Files {
                bundle,
                kernel,
                alpine,
            })
        };
    }
}

#[cfg(test)]
mod tests {
    use unkernel_rs::{
        DEFAULT_ALPINE_SHA256, DEFAULT_BUNDLE_SHA256, DEFAULT_UNKERNEL_VERSION, KERNEL_RELEASE,
    };

    #[test]
    fn a_build_and_the_vm_library_mean_the_same_guest() {
        let guest = include_str!("../guest.json");
        let guest: serde_json::Value = serde_json::from_str(guest).unwrap();
        assert_eq!(guest["version"], DEFAULT_UNKERNEL_VERSION);
        let files = &guest["files"];
        assert_eq!(files["unkernel.wasm"]["sha256"], DEFAULT_BUNDLE_SHA256);
        assert_eq!(files["alpine.erofs"]["sha256"], DEFAULT_ALPINE_SHA256);
        // Where the command gets it that was built without one.
        let also = files["unkernel.wasm"]["also"].to_string();
        let there = guest["release"] == KERNEL_RELEASE
            || also.contains(&format!("/{KERNEL_RELEASE}/unkernel.wasm"));
        assert!(there, "{KERNEL_RELEASE}");
    }
}
