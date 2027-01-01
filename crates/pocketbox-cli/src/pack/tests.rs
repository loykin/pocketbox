use super::chunks::{CHUNK, Chunks, Writer};
use super::erofs::{self, Kind, Tree};
use super::recipe::Step;
use super::{Content, dir, file, image};
use std::io::{Read, Write};
use std::path::Path;
use unkernel_rs::disk::Image;

fn made(text: &str) -> super::Node<Content> {
    file(0o644, Content::Made(text.into()))
}

fn text(tree: &super::Root, path: &str) -> String {
    match &tree.nodes[tree.get(path.as_bytes()).unwrap()].kind {
        Kind::File {
            content: Content::Made(bytes),
            ..
        } => String::from_utf8(bytes.clone()).unwrap(),
        _ => panic!("{path} is not a file"),
    }
}

#[test]
fn a_tree_follows_links_and_keeps_replaced_directories() {
    let mut tree = Tree::new();
    tree.put(b"usr/bin", dir(0o755)).unwrap();
    let link = |to: &str| super::Node {
        mode: erofs::S_IFLNK | 0o777,
        kind: Kind::Link(to.into()),
        ..made("")
    };
    tree.put(b"/bin", link("usr/bin")).unwrap();
    tree.put(b"/a/b/up", link("../../usr")).unwrap();
    tree.put(b"/bin/tool", made("1")).unwrap();
    tree.put(b"/a/b/up/bin/other", made("2")).unwrap();
    assert_eq!(text(&tree, "/usr/bin/tool"), "1");
    assert_eq!(text(&tree, "usr/./bin/other"), "2");
    tree.put(b"/usr/bin/", dir(0o700)).unwrap();
    assert_eq!(text(&tree, "/usr/bin/tool"), "1");

    tree.put(b"/x", link("y")).unwrap();
    tree.put(b"/y", link("x")).unwrap();
    assert!(tree.put(b"/x/file", made("")).is_err());
    assert!(tree.put(b"/usr/bin/tool/below", made("")).is_err());
    let tool = tree.get(b"/usr/bin/tool").unwrap();
    assert!(tree.hard_link(&[b'n'; 256], tool).is_err());
}

#[test]
fn chunks_give_back_what_was_written() {
    // Some that get smaller, some that do not, and an incomplete last one.
    let mut state = 1u64;
    let data: Vec<u8> = (0..CHUNK * 5 + 1234)
        .map(|i| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            if (i / CHUNK).is_multiple_of(2) {
                (i / 100) as u8
            } else {
                (state >> 56) as u8
            }
        })
        .collect();
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(b"before").unwrap();
    let mut writer = Writer::new(&file);
    writer.write_all(&data).unwrap();
    let (size, ends) = writer.finish().unwrap();
    assert_eq!(size, data.len() as u64);
    let image = Chunks::new(file.try_clone().unwrap(), 6, size, ends.clone()).unwrap();
    for (off, len) in [
        (0, data.len()),
        (CHUNK - 3, 7),
        (CHUNK * 5, 1234),
        (4096, 65536),
    ] {
        let mut got = vec![0; len];
        image.read_at(&mut got, off as u64).unwrap();
        assert!(got == data[off..off + len], "{len} at {off}");
    }
    assert!(image.read_at(&mut [0; 2], size - 1).is_err());
    assert!(Chunks::new(file, 6, size + CHUNK as u64, ends).is_err());
}

#[test]
fn an_image_has_whole_blocks_and_needs_all_of_a_file() {
    let mut tree = Tree::new();
    tree.put(b"/f", made(&"x".repeat(10_000))).unwrap();
    let mut out = Vec::new();
    let read = |c: &Content| match c {
        Content::Made(bytes) => Ok(std::io::Cursor::new(bytes.clone())),
        _ => unreachable!(),
    };
    erofs::write(&tree, "label", read, &mut out).unwrap();
    assert_eq!(out.len() % 4096, 0);
    let blocks = u32::from_le_bytes(out[1024 + 36..][..4].try_into().unwrap());
    assert_eq!(blocks as usize, out.len() / 4096);
    assert_eq!(&out[1024 + 64..][..6], b"label\0");
    let short = |_: &Content| Ok(std::io::empty().take(0));
    assert!(erofs::write(&tree, "label", short, &mut Vec::new()).is_err());
}

#[test]
fn a_recipe_becomes_arguments() {
    let recipe = super::Recipe::parse(
        r#"
        output = "box"
        [build]
        allow-hosts = ["example.com"]
        [start]
        command = ["agent", "--fast"]
        mem = 512
        allow-hosts = ["api.example.com"]
        work = "/work"
        state = "box.state"
        private = ["/home/user/.agent"]
        env = { A = "b c" }
        timeout = 60
        options = ["--ask-net"]
        "#,
    )
    .unwrap();
    assert_eq!(recipe.build.allow_hosts, ["example.com"]);
    assert_eq!(
        recipe.start.unwrap().args().join("|"),
        "exec|--mem|512|--allow-host|api.example.com|--mount|.:/work|--cwd|/work|--disk|\
         {dir}/box.state|--private|/home/user/.agent|--env|A=b c|--timeout-ms|60000|--ask-net|--|agent|--fast"
    );
    for wrong in [
        "output = 'x'\nruns = []",
        "output = 'x'\n[start]\ncommand = []",
        "output = 'x'\n[start]\ncommand = ['a']\nstate = '../a'",
        "output = 'x'\n[start]\ncommand = ['a']\nprivate = ['../a']",
        "output = 'x'\n[start]\ncommand = ['a']\nterminal = true\ntimeout = 1",
    ] {
        assert!(super::Recipe::parse(wrong).is_err(), "{wrong}");
    }
}

#[test]
fn the_recipe_of_the_readme_is_one() {
    let readme = include_str!("../../../../README.md");
    let text = readme.split("```toml").nth(1).unwrap();
    let recipe = super::Recipe::parse(text.split("```").next().unwrap()).unwrap();
    assert_eq!(recipe.start.unwrap().command, ["agent"]);
}

#[test]
fn the_recipes_of_the_examples_are_some() {
    for text in [
        include_str!("../../../../examples/claude/pocketbox.toml"),
        include_str!("../../../../examples/codex/pocketbox.toml"),
    ] {
        let start = super::Recipe::parse(text).unwrap().start.unwrap();
        assert!(!start.private.is_empty(), "{text}");
    }
}

/// A layer of an image: name, what `kind` it is, and its content or where it leads.
fn layer(entries: &[(&str, tar::EntryType, &str)]) -> std::sync::Arc<std::fs::File> {
    let mut tar = tar::Builder::new(tempfile::tempfile().unwrap());
    for &(name, kind, value) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_mode(0o640);
        header.set_uid(1234);
        header.set_gid(0);
        let mut data = value.as_bytes();
        if !kind.is_file() {
            data = &[];
            if !kind.is_dir() {
                header.set_link_name(value).unwrap();
            }
        }
        header.set_size(data.len() as u64);
        tar.append_data(&mut header, name, data).unwrap();
    }
    std::sync::Arc::new(tar.into_inner().unwrap())
}

fn content(root: &super::Root, path: &str) -> Option<String> {
    let mut text = String::new();
    let Kind::File { content, size } = &root.nodes[root.resolve(path.as_bytes())?].kind else {
        return None;
    };
    let from = super::open(content).unwrap();
    from.take(*size).read_to_string(&mut text).unwrap();
    Some(text)
}

#[test]
fn layers_go_on_top_of_each_other() {
    use tar::EntryType::{Directory, Link, Regular, Symlink};
    let mut root = super::Root::new();
    let lower = layer(&[
        ("usr/bin/tool", Regular, "tool"),
        ("bin", Symlink, "usr/bin"),
        ("old/a", Regular, "a"),
        ("old/deep/b", Regular, "b"),
        ("gone", Regular, "gone"),
        ("loop", Symlink, "loop"),
        ("up", Symlink, "../../bin/../bin"),
        ("etc/passwd", Regular, "app:x:7:7::/:/bin/sh"),
    ]);
    image::add_layer(&mut root, lower).unwrap();
    let upper = layer(&[
        ("old", Directory, ""),
        ("old/new", Regular, "new"),
        // It takes away what is below, not what this layer has.
        ("old/.wh..wh..opq", Regular, ""),
        (".wh.gone", Regular, ""),
        (".wh.never", Regular, ""),
        ("bin/copy", Link, "bin/tool"),
        ("bin/other", Regular, "other"),
    ]);
    image::add_layer(&mut root, upper).unwrap();
    assert_eq!(content(&root, "/usr/bin/copy").unwrap(), "tool");
    assert_eq!(content(&root, "/up/other").unwrap(), "other");
    assert_eq!(content(&root, "/old/new").unwrap(), "new");
    for path in [
        "/old/a",
        "/old/deep/b",
        "/old/.wh..wh..opq",
        "/gone",
        "/.wh.gone",
        "/loop",
    ] {
        assert!(root.resolve(path.as_bytes()).is_none(), "{path}");
    }
    let tool = &root.nodes[root.resolve(b"/bin/tool").unwrap()];
    assert_eq!((tool.uid, tool.mode & 0o7777), (1234, 0o640));

    for (user, account) in [
        ("0:0", "root"),
        ("app:app", "app"),
        ("7", "7"),
        ("99:5", "99"),
    ] {
        assert_eq!(image::account(&mut root, user).unwrap(), account);
    }
    assert!(image::account(&mut root, "nobody").is_err());
    let accounts = "app:x:7:7::/:/bin/sh\nu99:x:99:5::/:/bin/sh\n";
    assert_eq!(content(&root, "/etc/passwd").unwrap(), accounts);
}

#[test]
fn an_image_is_told_from_an_executable() {
    for name in [
        "debian:13-slim",
        "ghcr.io/a/b:v1",
        "localhost:5000/a:1",
        "saved/image.tar",
    ] {
        assert!(image::is_one(Path::new(name)), "{name}");
    }
    let digest = format!("debian@sha256:{}", "a".repeat(64));
    assert!(image::is_one(Path::new(&digest)));
    for name in [
        "debian",
        "./tools",
        "../a/tools.exe",
        r"C:\tools",
        r"C:\a\tools.exe",
        "C:/a/tools",
    ] {
        assert!(!image::is_one(Path::new(name)), "{name}");
    }
}

#[test]
fn a_recipe_can_be_json_and_have_steps() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.json");
    let text = r#"{"$schema": "x", "output": "out", "from": "debian:13", "workdir": "/app",
        "steps": [{"run": "make"}, {"copy": "src", "to": ".", "exclude": ["old"]}],
        "start": {}}"#;
    std::fs::write(&path, text).unwrap();
    let recipe = super::Recipe::read(&path).unwrap();
    assert_eq!(recipe.output, dir.path().join("out"));
    assert_eq!(recipe.from.unwrap(), Path::new("debian:13"));
    assert!(matches!(&recipe.steps[0], Step::Run(run) if run == "make"));
    let Step::Copy { from, to, exclude } = &recipe.steps[1] else {
        panic!("{:?}", recipe.steps);
    };
    assert_eq!((from, &to[..]), (&dir.path().join("src"), "."));
    assert_eq!(exclude, &["old"]);

    for wrong in [
        "steps = [{ run = 'a', to = 'b' }]",
        "steps = [{ copy = 'a' }]",
        "steps = [{ copy = 'a', to = '' }]",
        "steps = [{ run = 'a' }]\nrun = ['b']",
        "workdir = 'app'",
        "[start]",
    ] {
        let text = format!("output = 'x'\n{wrong}");
        assert!(super::Recipe::parse(&text).is_err(), "{wrong}");
    }
}

/// Editors have to know what we do.
#[test]
fn the_schema_has_what_a_recipe_can_have() {
    let schema: serde_json::Value = serde_json::from_str(super::SCHEMA).unwrap();
    let known = |text: &str| -> Vec<String> {
        // It lists all in its message.
        let error = match super::Recipe::parse(text) {
            Err(e) => format!("{e:?}"),
            Ok(_) => panic!("{text}"),
        };
        let list = error.split_once("expected one of ").expect(&error).1;
        let list = list.lines().next().unwrap().split('`').skip(1).step_by(2);
        let mut list: Vec<_> = list.map(String::from).collect();
        list.sort();
        list
    };
    let at = |path: &str| -> Vec<String> {
        let part = schema.pointer(path).unwrap();
        assert_eq!(part["additionalProperties"], false, "{path}");
        let mut list: Vec<_> = part["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        list.sort();
        list
    };
    assert_eq!(known("nothing = 1"), at(""));
    assert_eq!(
        known("output = 'x'\n[build]\nnothing = 1"),
        at("/properties/build")
    );
    assert_eq!(
        known("output = 'x'\n[start]\nnothing = 1"),
        at("/properties/start")
    );
    let steps = "/properties/steps/items/oneOf";
    let mut both = [at(&format!("{steps}/0")), at(&format!("{steps}/1"))].concat();
    both.sort();
    assert_eq!(known("output = 'x'\nsteps = [{ nothing = 1 }]"), both);
}

/// What the CI met once: an executable that had just run could not be replaced. Made here on
/// purpose, as it comes and goes.
#[cfg(windows)]
#[test]
fn an_executable_is_replaced_once_nothing_has_it_open() {
    use super::put_in_place;
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agent.exe");
    std::fs::write(&path, b"old").unwrap();
    // FILE_SHARE_READ and no FILE_SHARE_DELETE, so the file cannot be replaced meanwhile.
    let mut options = std::fs::OpenOptions::new();
    let held = options.read(true).share_mode(1).open(&path).unwrap();
    let new = || {
        let mut file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        file.write_all(b"new").unwrap();
        file
    };
    assert!(new().persist(&path).is_err());
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(held);
    });
    put_in_place(new(), &path).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"new");
}
