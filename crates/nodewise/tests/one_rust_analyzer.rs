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
    fn new(name: &str) -> Fixture {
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
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn double(x: i32) -> i32 {\n    add(x, x)\n}\n\nfn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\n\
             #[cfg(test)]\nmod tests {\n    #[test]\n    fn doubles() {\n        assert_eq!(super::double(2), 4);\n    }\n}\n",
        )
        .unwrap();
        let ra = dir.join("rust-analyzer.sh");
        std::fs::write(
            &ra,
            format!("#!/bin/sh\necho \"$*\" >> '{}'\nexec rust-analyzer \"$@\"\n", dir.join("starts.log").display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ra, std::fs::Permissions::from_mode(0o755)).unwrap();
        Fixture { dir, root }
    }

    fn nodewise(&self, args: &[&str]) -> Output {
        let out = Command::new(env!("CARGO_BIN_EXE_nodewise"))
            .arg("--project")
            .arg(&self.root)
            .args(args)
            .env("NODEWISE_RUST_ANALYZER", self.dir.join("rust-analyzer.sh"))
            // The resident one also for a project in a build folder, beside any other project's.
            .env("NODEWISE_DAEMON", "1")
            .env("NODEWISE_RESIDENT", "100")
            .env_remove("NODEWISE_NO_DAEMON")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "nodewise {args:?} failed:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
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
    let f = Fixture::new("one-rust-analyzer");
    f.nodewise(&["index", "--wait"]);
    f.nodewise(&["run", "-e", r#"nodewise.body_replace("one_ra::add", "a + b", "b + a")"#]);
    // A run started in the background after the verdict starts within a moment.
    std::thread::sleep(std::time::Duration::from_secs(3));
    // The resident one runs with no arguments; nothing else was started.
    assert_eq!(f.starts(), vec![String::new()], "rust-analyzer starts");
}
