//! Every test has a Valkey (the free Redis) of its own, from the same box. The box stays as it was made.

use pocketbox::{Machine, Process, Result};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::time::Duration;

struct Valkey {
    machine: Machine,
    _server: Process,
}

impl Valkey {
    fn start() -> Result<Self> {
        let machine = Machine::open("valkey.qcow2")
            .temporary()
            .memory(256)
            .publish(6379)
            .start()?;
        let server = machine
            .command(["valkey-server", "--protected-mode", "no", "--save", ""])
            .spawn()?;
        machine.wait_for_port(6379, Duration::from_secs(20))?;
        Ok(Self {
            machine,
            _server: server,
        })
    }

    /// What your program would do with a client.
    fn ask(&self, command: &str) -> Result<String> {
        let mut stream = TcpStream::connect(("127.0.0.1", self.machine.port(6379)?))?;
        write!(stream, "{command}\r\n")?;
        let mut answer = String::new();
        BufReader::new(stream).read_line(&mut answer)?;
        Ok(answer.trim_end().into())
    }
}

#[test]
fn counts() -> Result<()> {
    let valkey = Valkey::start()?;
    assert_eq!(valkey.ask("INCR visits")?, ":1");
    assert_eq!(valkey.ask("INCR visits")?, ":2");
    Ok(())
}

#[test]
fn starts_empty() -> Result<()> {
    let valkey = Valkey::start()?;
    assert_eq!(valkey.ask("EXISTS visits")?, ":0");
    assert_eq!(valkey.ask("SET visits 100")?, "+OK");
    let there = valkey.machine.run(["valkey-cli", "GET", "visits"])?;
    assert_eq!(there.success()?.text(), "100\n");
    Ok(())
}
