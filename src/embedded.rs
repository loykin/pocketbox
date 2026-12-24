//! The guest inside the executable, if it was built with one (see build.rs).

use unkernel_rs::embedded::{Files, provide};

static FILES: Option<Files> = include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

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
