//! Boxes for other programs: a Linux in one file, that runs inside the process which opens it.
//!
//! This is what the command `pocketbox` is made of. Nothing in here uses the terminal, waits for
//! signals or ends the process. The interface is not settled yet.

pub mod boxes;
mod embedded;
pub mod lock;
pub mod places;
pub mod private;

/// Makes VMs of this process use our engine, and the guest in the executable if there is one. The
/// functions that start a box do it too; it has to be before the first VM.
pub fn prepare() {
    pocketbox_cpu::prefer();
    embedded::install();
}
