//! Where a program finds the library on macOS is for the program to say.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=include/pocketbox.h");
    let header = include_str!("include/pocketbox.h");
    let define = |name: &str| {
        let prefix = format!("#define {name} ");
        header
            .lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .unwrap()
    };
    assert_eq!(
        define("POCKETBOX_VERSION").trim_matches('"'),
        env!("CARGO_PKG_VERSION"),
        "update pocketbox.h to match the workspace version"
    );
    let abi: u32 = define("POCKETBOX_ABI_VERSION").parse().unwrap();
    println!("cargo:rustc-env=POCKETBOX_ABI_VERSION={abi}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,-install_name,@rpath/libpocketbox_c.dylib");
    }
}
