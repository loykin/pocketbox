//! Requests of a line each, from whoever may send too much.

use std::io::{self, BufRead};

pub const MAX_STDIN_LINE_BYTES: usize = 16 * 1024 * 1024;

pub enum BoundedLine {
    Eof,
    Line(String),
    TooLong,
}

pub fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<BoundedLine> {
    let mut buf = Vec::new();
    let mut oversized = false;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            if buf.is_empty() && !oversized {
                return Ok(BoundedLine::Eof);
            }
            break;
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if !oversized && buf.len() + take <= max_bytes {
                buf.extend_from_slice(&chunk[..take]);
            } else {
                oversized = true;
            }
            reader.consume(take);
            break;
        }
        let len = chunk.len();
        if !oversized && buf.len() + len <= max_bytes {
            buf.extend_from_slice(chunk);
        } else {
            oversized = true;
            buf.clear();
        }
        reader.consume(len);
    }
    if oversized {
        return Ok(BoundedLine::TooLong);
    }
    let line = String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(BoundedLine::Line(line))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_line_enforces_limit_and_recovers() {
        let input = b"01234567890123456789\n{\"shutdown\":true}\n";
        let mut reader = io::BufReader::new(&input[..]);
        assert!(matches!(
            read_bounded_line(&mut reader, 18).unwrap(),
            BoundedLine::TooLong
        ));
        match read_bounded_line(&mut reader, 32).unwrap() {
            BoundedLine::Line(l) => assert_eq!(l.trim(), "{\"shutdown\":true}"),
            _ => panic!("expected subsequent line"),
        }
    }
}
