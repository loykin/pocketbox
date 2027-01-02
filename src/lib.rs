//! Boxes for other programs: a Linux in one file, that runs inside the process which opens it.
//!
//! [`Machine`] is the short way to use one; [`boxes`] has what there is to do with their files, and
//! commands with a terminal. The command `pocketbox` is made of this. Nothing in here uses the
//! terminal, waits for signals or ends the process. The interface is not settled yet.
//!
//! What it is made of itself does not show: of other libraries, only the traits of serde are part of
//! the interface.

#![warn(missing_docs, missing_debug_implementations)]

pub mod boxes;
mod embedded;
mod error;
mod input;
pub mod machine;
pub mod places;

pub use embedded::{GuestFile, guest_files};
pub use error::{Error, ErrorKind, Result};
pub use machine::{Machine, Output, Process};

/// The version of this library.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// SHA-256 of the managed core build inputs, or "unmanaged" for a direct Cargo build.
pub const CORE_ID: &str = match option_env!("POCKETBOX_CORE_ID") {
    Some(id) => id,
    None => "unmanaged",
};

/// The Linux that this library is built with.
pub const GUEST: Guest = Guest {
    release: env!("POCKETBOX_GUEST_RELEASE"),
    linux: env!("POCKETBOX_GUEST_LINUX"),
    alpine: env!("POCKETBOX_GUEST_ALPINE"),
};

/// A Linux for programs with this library: a kernel and the files it starts from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Guest {
    /// Its release, `https://github.com/loykin/pocketbox/releases/tag/` and this. That has the source
    /// and the licences of what is inside, which go with each program that is passed on.
    pub release: &'static str,
    /// The version of the kernel.
    pub linux: &'static str,
    /// The version of Alpine Linux.
    pub alpine: &'static str,
}

/// Has faults on macOS found with signals, before the first VM. Programs signed by Apple, such as
/// its Python, are ended otherwise. Where a program uses wasmtime of this version too, its own
/// `Config` needs `macos_use_mach_ports(false)` then: wasmtime allows only one way in a process.
pub fn use_signals() {
    unkernel_rs::FAULTS_AS_SIGNALS.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Has `tell` called with the reason before the kernel is compiled for this computer, by whichever
/// thread starts a machine then. That can take a minute, and is done once: what came out is kept in
/// [`places::cache_dir`]. A program that [carries](guest_files) a compiled one does it only if that
/// does not fit, as after it was built with another version of wasmtime. No network is used. The last `tell` counts.
pub fn on_kernel_compile(tell: impl Fn(&str) + Send + Sync + 'static) {
    unkernel_rs::embedded::tell_of_compiling(std::sync::Arc::new(tell));
}

/// Makes VMs of this process use our engine, and the guest in the executable if there is one. The
/// functions that start a box do it too; it has to be before the first VM.
pub fn prepare() {
    pocketbox_cpu::prefer();
    embedded::install();
}
