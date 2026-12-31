//! A change that is fine in its own crate and breaks another one fails: the verdict compiles the crates that
//! depend on what changed, and the first answer (rust-analyzer's) names the place before it.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Fixture(PathBuf);

impl Fixture {
    fn nodewise(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_nodewise"))
            .arg("--project")
            .arg(&self.0)
            .args(args)
            .env("NODEWISE_DAEMON", "1")
            .env("NODEWISE_RESIDENT", "100")
            .env_remove("NODEWISE_NO_DAEMON")
            .output()
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.nodewise(&["daemon", "--stop"]);
    }
}

fn said(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

#[test]
fn a_change_that_breaks_another_crate_fails() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("other-crates");
    let _ = std::fs::remove_dir_all(&root);
    for (path, text) in [
        ("nodewise.toml", ""),
        ("Cargo.toml", "[workspace]\nresolver = \"2\"\nmembers = [\"a\", \"b\"]\n"),
        ("a/Cargo.toml", "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        (
            "b/Cargo.toml",
            "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\na = { path = \"../a\" }\n",
        ),
        ("a/src/lib.rs", "pub fn width(x: u32) -> u32 {\n    x + 1\n}\n"),
        ("b/src/main.rs", "fn main() {\n    let w: u32 = a::width(2);\n    println!(\"{w}\");\n}\n"),
    ] {
        let f = root.join(path);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, text).unwrap();
    }
    let f = Fixture(root);
    let users = f.nodewise(&["callers", "a::width"]);
    assert!(said(&users).contains("b::main"), "{}", said(&users));
    f.nodewise(&["warm", "--wait"]);
    let run = |script: &str| {
        // (A change is refused while the dependencies build.)
        for _ in 0..50 {
            let o = f.nodewise(&["run", "-e", script]);
            if !said(&o).contains("still building") {
                return o;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        panic!("the dependencies never ended building");
    };
    let body = run(r#"nodewise.body_set("a::width", "{ 1 + x }")"#);
    assert!(body.status.success(), "{}", said(&body));
    let o = run(
        r#"nodewise.signature_set("a::width", "pub fn width(x: u32) -> u64"); nodewise.body_set("a::width", "{ u64::from(x) + 1 }")"#,
    );
    let text = said(&o);
    let first = text.find("first answer").expect(&text);
    assert!(text[first..].contains("b/src/main.rs:2"), "the first answer names it:\n{text}");
    assert!(!o.status.success() && text.contains("the code does not compile"), "the verdict fails:\n{text}");
    // The other crate is still broken, whatever the next change touches: no verdict passes until it is not.
    let after = run(r#"nodewise.body_set("a::width", "{ 1 + u64::from(x) }")"#);
    assert!(!after.status.success() && said(&after).contains("b/src/main.rs:2"), "{}", said(&after));
    let back = run(
        r#"nodewise.signature_set("a::width", "pub fn width(x: u32) -> u32"); nodewise.body_set("a::width", "{ x + 1 }")"#,
    );
    assert!(back.status.success(), "{}", said(&back));
}
