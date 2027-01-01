//! A driver whose connections do what a test wants, also what a system does only now and then.

use crate::{Driver, Lock, System};
use std::fs::File;
use std::io;
use std::net::TcpStream;
use std::sync::Mutex;
use std::time::Duration;

/// What is at every port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ports {
    /// Nobody, which is known at once.
    Closed,
    /// Nothing ever comes back. Seen on Windows for closed ports, for hours, on a computer whose
    /// timers of TCP had stopped.
    Silent,
}

/// Locks are those of the system: they work on files that the test makes.
pub struct Fake {
    ports: Ports,
    waited: Mutex<Duration>,
}

impl Fake {
    /// One whose ports are all so.
    pub fn new(ports: Ports) -> Self {
        Self {
            ports,
            waited: Mutex::default(),
        }
    }

    /// How long its user would have waited for answers. The test does not.
    pub fn waited(&self) -> Duration {
        *self.waited.lock().unwrap()
    }
}

impl Driver for Fake {
    fn lock(&self, file: &File, how: Lock) -> io::Result<bool> {
        System.lock(file, how)
    }

    fn connect(&self, _: u16, patience: Duration) -> io::Result<Option<TcpStream>> {
        match self.ports {
            Ports::Closed => Ok(None),
            Ports::Silent => {
                *self.waited.lock().unwrap() += patience;
                Err(io::ErrorKind::TimedOut.into())
            }
        }
    }
}
