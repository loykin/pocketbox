//! The terminal of a command, and what asks it to end. Only for a program that has both for
//! itself: a library in the process of somebody else must not use this.

use crate::system;
use std::time::Duration;

/// Columns and rows, or 80 and 24 where there is no terminal.
pub fn size() -> (u16, u16) {
    system::terminal_size().unwrap_or((80, 24))
}

/// While there is one, the terminal passes keys on as they are.
pub struct RawMode(#[allow(dead_code, reason = "it ends when this is dropped")] system::RawMode);

impl RawMode {
    /// None if there is no terminal.
    pub fn enter() -> Option<Self> {
        system::RawMode::enter().map(Self)
    }
}

/// What a command is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    /// The terminal has another size.
    Resize,
    /// To end within that time, with the name Linux has for the reason, as `TERM`.
    Stop(&'static str, Duration),
}

/// From here on, what would end this process goes to `tell` instead, which says whether anybody
/// still listens. The third time the process ends as it would have. It gets `grace`, or less
/// where the system does not wait that long. `size` is that of the terminal.
///
/// To be called before other threads are started, and once.
pub fn listen(
    tell: impl Fn(Signal) -> bool + Send + Sync + 'static,
    grace: Duration,
    size: fn() -> (u16, u16),
) {
    system::listen(Box::new(tell), grace, size);
}
