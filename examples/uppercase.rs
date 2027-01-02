use pocketbox::Machine;
use std::time::Duration;

fn main() -> pocketbox::Result<()> {
    let vm = Machine::plain().start()?;
    let output = vm
        .command(["tr", "a-z", "A-Z"])
        .input("hello\n")
        .timeout(Duration::from_secs(5))
        .output()?
        .success()?;
    print!("{}", output.text());
    vm.stop()
}
