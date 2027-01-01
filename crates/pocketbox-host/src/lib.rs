//! What pocketbox needs of the system it runs on, with one meaning on all of them.
//!
//! This is the only place that asks which system it is. `unix.rs` and `windows.rs` have the same
//! functions, and the compiler takes one of them; what all systems do alike is not in them.
//!
//! A [`Driver`] only does what it is told and says what it found. What follows from that, such as
//! whether a box runs, is for those above it, who do not know which system it is. `contract` has
//! what every driver must do, as tests that run on each system.
//!
//! "There is none" and "it could not be found out" are never the same answer: the first is a value
//! and the second an error.

#[cfg(feature = "testing")]
pub mod contract;
#[cfg(feature = "testing")]
pub mod fake;
pub mod files;
pub mod places;
pub mod terminal;

#[cfg_attr(unix, path = "unix.rs")]
#[cfg_attr(windows, path = "windows.rs")]
mod system;

use std::fs::{File, TryLockError};
use std::io;
use std::net::{Ipv4Addr, TcpStream};
use std::time::Duration;

/// Who else can have a lock at the same time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lock {
    /// Nobody.
    Alone,
    /// Those who take it shared, too.
    Shared,
}

/// One system.
pub trait Driver: Send + Sync {
    /// Locks the file without waiting, and says whether it did: if not, another handle has it. An
    /// error says that it could not be found out.
    ///
    /// The lock is gone with the last handle that is a copy of this one, also when the process
    /// that had it was killed. So it can tell whether that one is still there. Whether others can
    /// read or write a locked file without asking for the lock differs between systems: nobody may
    /// count on either.
    fn lock(&self, file: &File, how: Lock) -> io::Result<bool>;

    /// Connects to a port of this computer. None: nobody listens there. An error says that it could
    /// not be found out within `patience`.
    ///
    /// A system may need all of that time where nobody listens, and then not know it: Windows asks
    /// a closed port again before it gives up. So this cannot tell quickly whether somebody is
    /// there; a lock can.
    fn connect(&self, port: u16, patience: Duration) -> io::Result<Option<TcpStream>>;
}

/// The system this was built for.
#[derive(Clone, Copy, Debug, Default)]
pub struct System;

impl Driver for System {
    fn lock(&self, file: &File, how: Lock) -> io::Result<bool> {
        let locked = match how {
            Lock::Alone => file.try_lock(),
            Lock::Shared => file.try_lock_shared(),
        };
        match locked {
            Ok(()) => Ok(true),
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    fn connect(&self, port: u16, patience: Duration) -> io::Result<Option<TcpStream>> {
        match TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), patience) {
            Ok(stream) => Ok(Some(stream)),
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => Ok(None),
            Err(e) => Err(e),
        }
    }
}
