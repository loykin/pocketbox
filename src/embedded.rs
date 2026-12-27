//! The guest inside the executable, if it was built with one (see build.rs).

use unkernel_rs::embedded::{Files, provide};

static FILES: Option<Files> = include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

/// Its files by the names that build.rs knows, if there is one.
pub fn files() -> Option<[(&'static str, &'static [u8]); 3]> {
    FILES.as_ref().map(|files| {
        [
            ("unkernel.wasm", files.bundle),
            ("kernel.cwasm", files.kernel),
            ("alpine.erofs", files.alpine),
        ]
    })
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
