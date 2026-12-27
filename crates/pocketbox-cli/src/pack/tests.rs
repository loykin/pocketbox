use super::chunks::{CHUNK, Chunks, Writer};
use super::erofs::{self, Kind, Tree};
use super::{Content, dir, file};
use std::io::{Read, Write};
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
