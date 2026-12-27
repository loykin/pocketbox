//! Boxes for other programs: a Linux in one file, that runs inside the process which opens it.
//!
//! [`Machine`] is the short way to use one; [`boxes`] has what there is to do with their files, and
//! commands with a terminal. The command `pocketbox` is made of this. Nothing in here uses the
//! terminal, waits for signals or ends the process. The interface is not settled yet.
//!
//! What it is made of itself does not show: of other libraries, only the traits of serde are part of
//! the interface.

#![warn(missing_docs)]

pub mod boxes;
mod embedded;
mod error;
pub mod machine;
pub mod places;

#[doc(hidden)]
pub use embedded::files as guest_files;
pub use error::{Error, ErrorKind, Result};
pub use machine::{Machine, Output, Process};

/// The version of this library.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Has faults on macOS found with signals, before the first VM. Programs signed by Apple, such as
/// its Python, are ended otherwise. Where a program uses wasmtime of this version too, its own
/// `Config` needs `macos_use_mach_ports(false)` then: wasmtime allows only one way in a process.
pub fn use_signals() {
    unkernel_rs::FAULTS_AS_SIGNALS.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Makes VMs of this process use our engine, and the guest in the executable if there is one. The
/// functions that start a box do it too; it has to be before the first VM.
pub fn prepare() {
    pocketbox_cpu::prefer();
    embedded::install();
}
