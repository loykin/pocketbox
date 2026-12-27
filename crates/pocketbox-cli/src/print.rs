//! `print!` and `println!` for when nobody reads the output any more, such as after `| head`: those
//! of the standard library end the program then, with whatever it still had to do.

use std::fmt::Arguments;
use std::io::{self, Write};

pub fn print(what: Arguments) {
    match io::stdout().write_fmt(what) {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => panic!("cannot write the output: {e}"),
        _ => {}
    }
}

macro_rules! print {
    ($($what:tt)*) => { crate::print::print(format_args!($($what)*)) };
}

macro_rules! println {
    () => { print!("\n") };
    ($($what:tt)*) => { print!("{}\n", format_args!($($what)*)) };
}
