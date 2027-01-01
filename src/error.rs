//! What goes wrong, for those who use the library. The parts inside have the errors of wasmtime,
//! which must not get out: another version of it would be another interface of ours.

use std::error::Error as StdError;
use std::fmt;

/// What a function of this library returns.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Why something did not work. `{}` is the reason, and `{:#}` has what led to it, too.
pub struct Error {
    kind: ErrorKind,
    inner: wasmtime::Error,
}

/// What a program may want to know about an [`Error`] without reading it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// Someone else has the file of the box.
    Busy,
    /// The box does not run.
    NotRunning,
    /// The box is paused, and it was not said whether it is to go on.
    Paused,
    /// The box wants the network, which the user of this computer did not allow yet.
    NotAllowed,
    /// The machine was stopped or paused meanwhile.
    Stopped,
    /// It took longer than it was given.
    TimedOut,
    /// Anything else.
    Other,
}

impl Error {
    /// One for a program's own reasons.
    pub fn other(reason: impl fmt::Display) -> Self {
        outside_error(wasmtime::format_err!("{reason}"))
    }

    /// Which kind of reason it was.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt(f)
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt(f)
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        // The first one is what this says itself.
        self.inner.chain().nth(1)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        outside_error(error.into())
    }
}

/// A reason whose kind is known.
#[derive(Debug)]
struct Known(ErrorKind, String);

impl fmt::Display for Known {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.1)
    }
}

impl StdError for Known {}

pub(crate) fn known(kind: ErrorKind, reason: impl Into<String>) -> wasmtime::Error {
    wasmtime::Error::new(Known(kind, reason.into()))
}

/// Which kind of reason it was, still inside.
pub(crate) fn kind_of(inner: &wasmtime::Error) -> ErrorKind {
    let known = inner.chain().find_map(|e| e.downcast_ref::<Known>());
    known.map_or(ErrorKind::Other, |known| known.0)
}

/// The error of the parts inside, for those outside.
fn outside_error(inner: wasmtime::Error) -> Error {
    // A function for them may have been used inside.
    inner.downcast::<Error>().unwrap_or_else(|inner| {
        let kind = kind_of(&inner);
        Error { kind, inner }
    })
}

/// Does `work` with the errors inside, and returns that of the library.
pub(crate) fn outside<T>(work: impl FnOnce() -> wasmtime::Result<T>) -> Result<T> {
    work().map_err(outside_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_say_the_same_outside_and_keep_their_kind() {
        let inner = || -> wasmtime::Result<()> { Err(known(ErrorKind::Busy, "in use")) };
        let error = outside(inner).unwrap_err();
        assert_eq!(
            (error.kind(), &*error.to_string()),
            (ErrorKind::Busy, "in use")
        );
        assert!(error.source().is_none());

        // Through the inside once more.
        let again = outside(|| Ok(outside(inner)?)).unwrap_err();
        assert_eq!(again.kind(), ErrorKind::Busy);

        let long = wasmtime::Error::from(std::io::Error::other("deep")).context("above");
        let text = format!("{long:#}");
        let error = outside::<()>(|| Err(long)).unwrap_err();
        assert_eq!(
            (error.to_string(), format!("{error:#}")),
            ("above".into(), text.clone())
        );
        assert_eq!(error.source().unwrap().to_string(), "deep");
        // For whoever has the errors of wasmtime, as our command does.
        assert_eq!(format!("{:#}", wasmtime::Error::new(error)), text);
        assert_eq!(Error::other("mine").to_string(), "mine");
    }
}
