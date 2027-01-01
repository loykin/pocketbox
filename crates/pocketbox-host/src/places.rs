//! Where the system keeps what belongs to this user. Nothing is made there.

use crate::system;
use std::ffi::OsString;
use std::path::PathBuf;

/// A variable that says something.
pub(crate) fn var(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

/// The home directory, as the variable for it has it.
pub fn home() -> Option<PathBuf> {
    std::env::var_os(system::HOME).map(PathBuf::from)
}

/// For the data of programs, each in a folder of its own.
pub fn data() -> Option<PathBuf> {
    system::data()
}

/// For what is only on this computer, where the system has one place for that and for caches.
pub fn local() -> Option<PathBuf> {
    system::local()
}
