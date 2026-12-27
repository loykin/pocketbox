//! What `pocketbox licenses` prints: whoever has only the executable learns from it what is
//! inside, under which licences, and where the source is.

use std::io::{self, Write};

/// All licences, if the executable was built with them (see build.rs).
static NOTICES: Option<&str> = include!(concat!(env!("OUT_DIR"), "/notices.rs"));

/// `packed`: whether the Linux inside is one that `pocketbox pack` made.
fn text(notices: Option<&str>, packed: bool) -> String {
    let version = env!("CARGO_PKG_VERSION");
    let mut out = format!(
        "pocketbox {version}\n\n{}\n",
        include_str!("../../../LICENSE")
    );
    if packed {
        out += "This executable was made with `pocketbox pack`. What that added to its Linux is not listed\n\
                here; whoever made the executable knows it.\n\n";
    }
    match notices {
        Some(notices) => {
            out += &format!(
                "The source of the Linux system inside, which is partly under the GNU General Public\n\
                 License, is the file pocketbox-sources.tar of\n\
                 https://github.com/loykin/pocketbox/releases/tag/v{version}\n\n{notices}"
            );
        }
        None => {
            out += "This executable was not made by a release of pocketbox and lacks the full texts of the\n\
                    licences below. Whoever passes it on has to add them, and the source of the parts under\n\
                    the GPL.\n\n";
            out += include_str!("../../../THIRD-PARTY.md");
        }
    }
    out
}

pub fn print(packed: bool) -> io::Result<()> {
    match io::stdout().write_all(text(NOTICES, packed).as_bytes()) {
        // Such as by `| head`.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        done => done,
    }
}

#[cfg(test)]
mod tests {
    use super::text;

    #[test]
    fn a_release_has_its_notices_and_names_the_source() {
        let release = text(Some("all the texts\n"), false);
        assert!(release.contains("MIT License") && release.ends_with("all the texts\n"));
        let source = concat!("releases/tag/v", env!("CARGO_PKG_VERSION"), "\n");
        assert!(release.contains(source) && !release.contains("pocketbox pack"));

        let own = text(None, true);
        assert!(own.contains("GPL-2.0-only") && own.contains("lacks the full texts"));
        assert!(own.contains("`pocketbox pack`") && !own.contains(source));
    }
}
