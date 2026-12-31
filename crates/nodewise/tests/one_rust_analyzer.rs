//! One rust-analyzer per project: the resident one. The first links of a project, a change and its
//! check are all answered by it, and nodewise starts no `rust-analyzer scip` beside it.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The fixture: a small crate, and a `rust-analyzer` that writes down every start before it runs.
struct Fixture {
    dir: PathBuf,
    root: PathBuf,
}

impl Fixture {
    fn new(name: &str, files: &[(&str, &str)]) -> Fixture {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("proj");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("nodewise.toml"), "").unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"one_ra\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        for (path, text) in files {
            std::fs::write(root.join(path), text).unwrap();
        }
        let ra = dir.join("rust-analyzer.sh");
        std::fs::write(
            &ra,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nexec rust-analyzer \"$@\"\n",
                dir.join("starts.log").display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ra, std::fs::Permissions::from_mode(0o755)).unwrap();
        Fixture { dir, root }
    }

    fn nodewise(&self, args: &[&str]) -> Output {
        let out = self.try_nodewise(args);
        assert!(
            out.status.success(),
            "nodewise {args:?} failed:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    /// A change, given again while it is refused because the dependencies still build (nothing is done then).
    fn change(&self, script: &str) -> Output {
        for _ in 0..50 {
            let out = self.try_nodewise(&["run", "-e", script]);
            if out.status.success() || !String::from_utf8_lossy(&out.stderr).contains("still building") {
                assert!(
                    out.status.success(),
                    "{script} failed:\n{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                return out;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        panic!("the dependencies never ended building");
    }

    fn try_nodewise(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_nodewise"))
            .arg("--project")
            .arg(&self.root)
            .args(args)
            .env("NODEWISE_RUST_ANALYZER", self.dir.join("rust-analyzer.sh"))
            // The resident one also for a project in a build folder, beside any other project's.
            .env("NODEWISE_DAEMON", "1")
            .env("NODEWISE_RESIDENT", "100")
            .env_remove("NODEWISE_NO_DAEMON")
            .output()
            .unwrap()
    }

    /// Every start of rust-analyzer, by its arguments (`--version`, asked whether it is there, left out).
    fn starts(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("starts.log"))
            .unwrap_or_default()
            .lines()
            .filter(|l| *l != "--version")
            .map(str::to_string)
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_nodewise"))
            .arg("--project")
            .arg(&self.root)
            .args(["daemon", "--stop"])
            .output();
    }
}

#[test]
fn a_change_and_its_check_use_only_the_resident_rust_analyzer() {
    let f = Fixture::new(
        "one-rust-analyzer",
        &[(
            "src/lib.rs",
            "pub fn double(x: i32) -> i32 {\n    add(x, x)\n}\n\nfn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\n\
             #[cfg(test)]\nmod tests {\n    #[test]\n    fn doubles() {\n        assert_eq!(super::double(2), 4);\n    }\n}\n",
        )],
    );
    f.nodewise(&["index", "--wait"]);
    f.change(r#"nodewise.body_replace("one_ra::add", "a + b", "b + a")"#);
    // A run started in the background after the verdict starts within a moment.
    std::thread::sleep(std::time::Duration::from_secs(3));
    // The resident one runs with no arguments; nothing else was started.
    assert_eq!(f.starts(), vec![String::new()], "rust-analyzer starts");
}

/// The links rust-analyzer's own index (`rust-analyzer scip`) gives, from the resident one: uses
/// through a renamed import and a renamed re-export count as uses of the item, and neither a trait
/// method's implementation nor `Self` is a use of what it names.
#[test]
fn the_resident_rust_analyzer_gives_the_links_its_index_gives() {
    let f = Fixture::new(
        "renamed-uses",
        &[
            (
                "src/lib.rs",
                "pub mod users;\n\npub mod print {\n    pub fn number(n: i32) -> String {\n        n.to_string()\n    }\n}\n\n\
                 pub use print::number as format_number;\n\npub trait Shape {\n    fn area(&self) -> i32;\n}\n\n\
                 pub struct Square(pub i32);\n\nimpl Square {\n    fn new(s: i32) -> Self {\n        Self(s)\n    }\n\n\
                 pub fn bigger(&self) -> i32 {\n        Self::new(self.0 + 1).0\n    }\n}\n\n\
                 impl Shape for Square {\n    fn area(&self) -> i32 {\n        self.0 * self.0\n    }\n}\n\n\
                 pub fn total(s: &dyn Shape) -> i32 {\n    s.area()\n}\n",
            ),
            (
                "src/users.rs",
                "use crate::format_number;\nuse crate::print::number as num;\n\n\
                 pub fn through_reexport() -> String {\n    format_number(1)\n}\n\n\
                 pub fn through_alias() -> String {\n    num(2)\n}\n",
            ),
        ],
    );
    let callers = |id: &str| String::from_utf8_lossy(&f.nodewise(&["callers", id]).stdout).to_string();
    let check = |when: &str| {
        let number = callers("one_ra::print::number");
        for user in ["one_ra::users::through_reexport", "one_ra::users::through_alias"] {
            assert!(
                number.contains(&format!("{user}  (")),
                "{when}: {user} not among the users of number:\n{number}"
            );
        }
        let area = callers("one_ra::Shape.area");
        assert!(area.contains("one_ra::total  ("), "{when}: total does not call Shape.area:\n{area}");
        assert!(!area.contains("one_ra::Square.area  ("), "{when}: its implementation is no call:\n{area}");
        let square = callers("one_ra::Square");
        for method in ["one_ra::Square.new", "one_ra::Square.bigger"] {
            assert!(
                !square.contains(&format!("{method}  (")),
                "{when}: `Self` in {method} is no use:\n{square}"
            );
        }
    };
    f.nodewise(&["index", "--wait"]);
    check("first links");
    // Only the users' file changes: its links are asked again.
    f.change(
        r#"nodewise.body_replace("one_ra::users::through_reexport", "format_number(1)", "format_number(3)")"#,
    );
    check("after a change");
}

/// What the resident rust-analyzer was asked: (references, definitions, test lists).
fn asked(f: &Fixture) -> (u64, u64, u64) {
    let v: serde_json::Value =
        serde_json::from_slice(&f.nodewise(&["daemon", "--status", "--json"]).stdout).unwrap();
    let n = |k: &str| v["asked"][k].as_u64().unwrap_or_else(|| panic!("no count of {k} asked in {v}"));
    (n("references"), n("definitions"), n("runnables"))
}

/// A small crate of many functions, of which `a` is used by `b` and `c` by nothing.
fn many(name: &str) -> Fixture {
    let mut lib = String::from(
        "pub fn a() -> i32 {\n    1\n}\n\npub fn b() -> i32 {\n    a() + 1\n}\n\npub fn c() -> i32 {\n    3\n}\n",
    );
    for i in 0..40 {
        lib.push_str(&format!("\npub fn f{i}() -> i32 {{\n    c() + {i}\n}}\n"));
    }
    lib.push_str(
        "\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn b_is_two() {\n        assert_eq!(super::b(), 2);\n    }\n\n\
         #[test]\n    fn c_is_three() {\n        assert_eq!(super::c(), 3);\n    }\n}\n",
    );
    Fixture::new(name, &[("src/lib.rs", &lib)])
}

/// Like an IDE: who uses a node is asked about that node, not about every node of the project.
#[test]
fn a_question_about_one_node_asks_about_that_node() {
    let f = many("asked-on-demand");
    let out = String::from_utf8_lossy(&f.nodewise(&["callers", "one_ra::a"]).stdout).to_string();
    assert!(out.contains("one_ra::b  ("), "b calls a:\n{out}");
    let (refs, defs, _) = asked(&f);
    assert!(refs <= 2, "{refs} references asked for one node's callers (the project has 45 nodes)");
    assert_eq!(defs, 0, "definitions asked for one node's callers");
    // Its callees: the names in it, asked where they lead.
    let out = String::from_utf8_lossy(&f.nodewise(&["callees", "one_ra::b"]).stdout).to_string();
    assert!(out.contains("one_ra::a  ("), "b calls a:\n{out}");
    let (refs2, _, _) = asked(&f);
    assert_eq!(refs2, refs, "references asked for one node's callees");
}

/// What a node uses, asked of rust-analyzer where its names lead, is what `references` gives from the
/// other end: a renamed import is a use, `Self` is not.
#[test]
fn what_a_node_uses_matches_who_uses_what() {
    let f = Fixture::new(
        "callees-renamed",
        &[
            (
                "src/lib.rs",
                "pub mod users;\n\npub mod print {\n    pub fn number(n: i32) -> String {\n        n.to_string()\n    }\n}\n\n\
                 pub use print::number as format_number;\n\npub struct Square(pub i32);\n\nimpl Square {\n    fn new(s: i32) -> Self {\n        Self(s)\n    }\n\n\
                 /// Uses [`Square::new`] (a doc link is no use).\n    pub fn bigger(&self) -> i32 {\n        Self::new(self.0 + 1).0\n    }\n}\n",
            ),
            (
                "src/users.rs",
                "use crate::format_number;\nuse crate::print::number as num;\n\n\
                 pub fn through_reexport() -> String {\n    format_number(1)\n}\n\n\
                 pub fn through_alias() -> String {\n    num(2)\n}\n",
            ),
        ],
    );
    let callees = |id: &str| String::from_utf8_lossy(&f.nodewise(&["callees", id]).stdout).to_string();
    for user in ["one_ra::users::through_reexport", "one_ra::users::through_alias"] {
        let out = callees(user);
        assert!(out.contains("one_ra::print::number  ("), "{user} uses number:\n{out}");
    }
    let out = callees("one_ra::Square.bigger");
    assert!(out.contains("one_ra::Square.new  ("), "bigger calls new:\n{out}");
    assert!(!out.contains("one_ra::Square  ("), "`Self` is no use of Square:\n{out}");
}

/// After a change, the tests are those that use what changed, asked from it up; rust-analyzer lists the
/// tests of their files only.
#[test]
fn a_change_runs_the_tests_that_reach_it_and_asks_only_about_it() {
    let f = many("tests-on-demand");
    f.nodewise(&["index", "--wait"]);
    // A first run of all, to have results to keep (once the dependencies are built: a check refuses
    // while they are).
    let mut done = false;
    for _ in 0..20 {
        f.nodewise(&["warm", "--wait"]);
        if f.try_nodewise(&["check", "--all"]).status.success() {
            done = true;
            break;
        }
    }
    assert!(done, "the first check never ran");
    let before = asked(&f);
    let out = f.change(r#"nodewise.body_replace("one_ra::a", "1", "0 + 1")"#);
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("tests: 1 run"), "the test of b reaches a:\n{text}");
    assert!(
        text.contains("not reached by the change") || text.contains("unchanged"),
        "c's test is not run:\n{text}"
    );
    let after = asked(&f);
    // a, then b (its user), then the test that uses b; the change's record asks about a before and after.
    assert!(after.0 - before.0 <= 8, "{} references asked for a change of one node", after.0 - before.0);
    assert!(after.2 - before.2 <= 1, "{} files' tests listed for a change in one file", after.2 - before.2);
}
