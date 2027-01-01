//! The guest inside the executable, if it was built with one (see build.rs).

use unkernel_rs::embedded::{Files, provide};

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

/// The files of the Linux that this program carries. None if it was built without one
/// (`POCKETBOX_EMBED`): then the first machine takes one from [`cache_dir`](crate::places::cache_dir),
/// or downloads what is not there.
pub fn guest_files() -> Option<Vec<GuestFile>> {
    let files = FILES.as_ref()?;
    let named = [
        ("unkernel.wasm", files.bundle),
        ("kernel.cwasm", files.kernel),
        ("alpine.erofs", files.alpine),
    ];
    let all = named.map(|(name, bytes)| GuestFile { name, bytes });
    Some(all.into())
}

/// Makes VMs use it.
pub fn install() {
    if let Some(Files {
        bundle,
        kernel,
        alpine,
    }) = FILES
    {
        // SAFETY: scripts/pack.sh had this program write them.
        unsafe {
            provide(Files {
                bundle,
                kernel,
                alpine,
            })
        };
    }
}
