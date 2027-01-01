//! What a command of a [`Machine`](crate::Machine) is to read: given at its start, or while it runs.

use std::io::{self, Read};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

/// Whoever writes more than this waits until the command took some of it.
const ROOM: usize = 64 << 10;

#[derive(Default)]
struct State {
    bytes: Vec<u8>,
    /// Those before are on their way to the command.
    from: usize,
    /// Nothing more comes.
    closed: bool,
    /// Nobody takes any more.
    over: bool,
    /// All that was taken has arrived, and the command gets more as soon as there is some.
    waits: bool,
}

/// Why nothing more goes in.
#[derive(Debug, PartialEq)]
pub enum Full {
    Closed,
    /// The command has ended, or is about to be told so.
    Over,
}

/// Both ends of it have this.
#[derive(Default)]
pub struct Input {
    state: Mutex<State>,
    changed: Condvar,
}

impl Input {
    /// One that has `bytes`, and gets more if it is `open`.
    pub fn new(bytes: Vec<u8>, open: bool) -> Arc<Self> {
        let state = State {
            bytes,
            closed: !open,
            ..State::default()
        };
        Arc::new(Self {
            state: Mutex::new(state),
            changed: Condvar::new(),
        })
    }

    fn wait_while(&self, busy: impl FnMut(&mut State) -> bool) -> MutexGuard<'_, State> {
        let state = self.state.lock().unwrap();
        self.changed.wait_while(state, busy).unwrap()
    }

    /// Waits until there is room.
    pub fn wait_for_room(&self) {
        drop(self.wait_while(|s| !s.closed && !s.over && s.bytes.len() - s.from >= ROOM));
    }

    /// Adds as much as there is room for, and says how much that is.
    pub fn write(&self, bytes: &[u8]) -> Result<usize, Full> {
        let mut state = self.state.lock().unwrap();
        if state.over {
            return Err(Full::Over);
        }
        if state.closed {
            return Err(Full::Closed);
        }
        let room = ROOM.saturating_sub(state.bytes.len() - state.from);
        let count = bytes.len().min(room);
        state.bytes.extend(&bytes[..count]);
        self.changed.notify_all();
        Ok(count)
    }

    /// The command reads its end after what is there.
    pub fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.changed.notify_all();
    }

    /// The command is over.
    pub fn end(&self) {
        let mut state = self.state.lock().unwrap();
        state.over = true;
        state.bytes = Vec::new();
        state.from = 0;
        self.changed.notify_all();
    }

    /// Whether it is open, and nothing is on its way to the command.
    pub fn is_idle(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.waits && !state.closed && state.from == state.bytes.len()
    }
}

/// The end for the command.
pub struct Reader(pub Arc<Input>);

impl Read for Reader {
    fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
        // Whoever asks for more has sent what was taken before.
        self.0.state.lock().unwrap().waits = true;
        let mut state = self
            .0
            .wait_while(|s| !s.closed && !s.over && s.from == s.bytes.len());
        state.waits = false;
        let count = to.len().min(state.bytes.len() - state.from);
        to[..count].copy_from_slice(&state.bytes[state.from..][..count]);
        state.from += count;
        // Not each time, which would move all the rest for every little piece.
        if state.from > state.bytes.len() / 2 {
            let from = std::mem::take(&mut state.from);
            state.bytes.drain(..from);
        }
        self.0.changed.notify_all();
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_has_room_for_so_much_and_says_when_nothing_is_left() {
        let input = Input::new(b"ab".to_vec(), true);
        let mut reader = Reader(input.clone());
        assert!(!input.is_idle());
        let mut to = [0; 8];
        assert_eq!(reader.read(&mut to).unwrap(), 2);
        // It was taken, which does not say that it arrived.
        assert!(!input.is_idle());
        assert_eq!(input.write(&vec![b'x'; ROOM + 5]).unwrap(), ROOM);
        assert_eq!(input.write(b"y").unwrap(), 0);
        let rest = std::thread::spawn(move || {
            let mut all = Vec::new();
            reader.read_to_end(&mut all).unwrap();
            all.len()
        });
        input.wait_for_room();
        while !input.is_idle() {
            std::thread::yield_now();
        }
        assert_eq!(input.write(b"end").unwrap(), 3);
        input.close();
        assert_eq!(input.write(b"late"), Err(Full::Closed));
        assert_eq!(rest.join().unwrap(), ROOM + 3);
        assert!(!input.is_idle());

        let input = Input::new(Vec::new(), true);
        input.write(&vec![0; ROOM]).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| input.wait_for_room());
            input.end();
        });
        assert_eq!(input.write(b"z"), Err(Full::Over));
    }
}
