//! Prints where the hooks of `patch.rs` belong in a kernel.
use wasmparser::{KnownCustom, Name, Operator as O, Parser, Payload};
fn main() {
    let wasm = std::fs::read(std::env::args().nth(1).unwrap()).unwrap();
    let (mut imports, mut names, mut bodies) = (0u32, std::collections::HashMap::new(), vec![]);
    for p in Parser::new(0).parse_all(&wasm) {
        match p.unwrap() {
            Payload::ImportSection(s) => {
                for i in s.into_imports() {
                    if matches!(i.unwrap().ty, wasmparser::TypeRef::Func(_)) {
                        imports += 1
                    }
                }
            }
            Payload::CodeSectionEntry(b) => bodies.push(b),
            Payload::CustomSection(c) => {
                if let KnownCustom::Name(n) = c.as_known() {
                    for n in n {
                        if let Ok(Name::Function(m)) = n {
                            for f in m {
                                let f = f.unwrap();
                                names.insert(f.index, f.name.to_string());
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    println!("imports {imports}, functions {}", bodies.len());
    for (i, b) in bodies.iter().enumerate() {
        let index = imports + i as u32;
        let name = names.get(&index).map(String::as_str).unwrap_or("");
        let ops: Vec<O> = b
            .get_operators_reader()
            .unwrap()
            .into_iter()
            .map(|o| o.unwrap())
            .collect();
        if name.contains("lush") && name.contains("kw") {
            println!("{index} {name} ops {}", ops.len());
        }
        if name != "user_mode_loop" {
            continue;
        }
        println!(
            "{index} {name} ops {} locals {:?}",
            ops.len(),
            b.get_locals_reader()
                .unwrap()
                .into_iter()
                .map(|l| l.unwrap())
                .collect::<Vec<_>>()
        );
        for (n, o) in ops.iter().enumerate() {
            if let O::Call { function_index } = o {
                let f = names.get(function_index).map(String::as_str).unwrap_or("?");
                if ops.len() < 400
                    || n < 700
                    || n + 700 > ops.len()
                    || f.contains("x64")
                    || f.contains("x86")
                    || f.contains("a64")
                {
                    println!("  {n} call {function_index} {f}");
                }
            }
            if let O::GlobalSet { global_index } = o {
                println!("  {n} global.set {global_index}");
            }
        }
        if let Some(r) = std::env::args().nth(2) {
            let (a, z) = r.split_once("..").unwrap();
            let (a, z): (usize, usize) = (a.parse().unwrap(), z.parse().unwrap());
            for (n, op) in ops.iter().enumerate().take(z).skip(a) {
                println!("  {n} {op:?}");
            }
        }
    }
}
