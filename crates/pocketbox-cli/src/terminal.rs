//! The terminal of the command, and the signals it gets.

use pocketbox::boxes::running::{Event, GRACE};
use pocketbox_host::terminal::{self, Signal};
pub use pocketbox_host::terminal::{RawMode, size as terminal_size};
use std::io::{self, IsTerminal};
use std::sync::mpsc::{Receiver, Sender, channel};

/// Tells somebody who waits how far it is, until it is dropped.
pub struct Progress(bool);

impl Progress {
    pub fn new() -> Self {
        Self(io::stderr().is_terminal())
    }

    pub fn show(&self, done: u64, all: u64) {
        if self.0 {
            eprint!("\r{:3} %", done * 100 / all);
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        if self.0 {
            eprint!("\r      \r");
        }
    }
}

/// From here on, what would end this process comes as events. If they do not help, the third
/// time it ends as it would have. `size` is that of the terminal.
pub fn events(size: fn() -> (u16, u16)) -> (Sender<Event>, Receiver<Event>) {
    let (sender, receiver) = channel();
    let to = sender.clone();
    let tell = move |signal| {
        to.send(match signal {
            Signal::Resize => Event::Resize,
            Signal::Stop(name, grace) => Event::Stop(name, grace),
        })
        .is_ok()
    };
    terminal::listen(tell, GRACE, size);
    (sender, receiver)
}
