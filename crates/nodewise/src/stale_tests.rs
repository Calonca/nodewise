#![cfg(test)]
//! Friction 60: no result is reused after a change to what a check compiles, built for real.

use crate::check::Status;
use crate::checking::check_scoped_with;
use nodewise_core::config::Project;

fn index(p: &Project) -> nodewise_core::db::Db {
    crate::index::build(p, &crate::index::source_files(p).unwrap(), false).unwrap()
}
/// Two crates, built for real: `b::quarter` calls `a::half` (f64), and `a::bump` adds one to
/// a u8 (it wraps while the profile has no overflow checks).
fn two_crates(name: &str) -> Project {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-fixtures").join(name);
    let _ = std::fs::remove_dir_all(&root);
    for c in ["a", "b"] {
        std::fs::create_dir_all(root.join(format!("crates/{c}/src"))).unwrap();
    }
    std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\nresolver = \"2\"\n\n[profile.dev]\noverflow-checks = false\n").unwrap();
    std::fs::write(root.join("nodewise.toml"), "exclude = [\"target\", \".nodewise\"]\n").unwrap();
    std::fs::write(
        root.join("crates/a/Cargo.toml"),
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("crates/a/src/lib.rs"),
        "// contract half\n//   example half(4.0) = 2\npub fn half(x: f64) -> f64 {\n    x / 2.0\n}\n\n// contract bump\n//   example bump(255) = 0\npub fn bump(x: u8) -> u8 {\n    x + 1\n}\n",
    )
    .unwrap();
    std::fs::write(root.join("crates/b/Cargo.toml"), "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\na = { path = \"../a\" }\n").unwrap();
    std::fs::write(root.join("crates/b/src/lib.rs"), "use a::half;\n\n// contract quarter\n//   example quarter(8.0) = 2\npub fn quarter(x: f64) -> f64 {\n    half(half(x))\n}\n").unwrap();
    Project::open(&root).unwrap()
}

/// `check --all` as it is now: the nodes (by name) whose checks did not all pass, sorted.
fn failing(p: &Project) -> Vec<String> {
    let db = index(p);
    let (_, results) = check_scoped_with(p, &db, &[], true, false, false).unwrap();
    let mut out: Vec<String> = results
        .iter()
        .filter(|r| r.status != Status::Passed)
        .filter_map(|r| db.node(&r.node).map(|n| n.name.clone()))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Changes a file of the fixture, by replacing a piece of it.
fn change(p: &Project, file: &str, from: &str, to: &str) {
    let f = p.root.join(file);
    let text = std::fs::read_to_string(&f).unwrap();
    assert!(text.contains(from), "{file} has no {from:?}");
    std::fs::write(&f, text.replacen(from, to, 1)).unwrap();
}

#[test]
fn a_callee_signature_change_fails_its_caller_and_the_revert_passes() {
    // Friction 60: `half` from f64 to f32 broke `quarter` (E0308) while the check said all
    // reused, pass; and after the revert the error was still reported.
    let p = two_crates("stale-signature");
    assert_eq!(failing(&p), Vec::<String>::new());
    change(&p, "crates/a/src/lib.rs", "pub fn half(x: f64) -> f64", "pub fn half(x: f32) -> f32");
    assert_eq!(failing(&p), vec!["quarter".to_string()]);
    change(&p, "crates/a/src/lib.rs", "pub fn half(x: f32) -> f32", "pub fn half(x: f64) -> f64");
    assert_eq!(failing(&p), Vec::<String>::new());
}

#[test]
fn a_manifest_or_profile_change_is_not_reused() {
    // Friction 60: a renamed dependency in a crate's Cargo.toml (E0432) and the workspace's
    // `overflow-checks = true` were both answered with the results from before.
    let p = two_crates("stale-manifest");
    assert_eq!(failing(&p), Vec::<String>::new());
    change(&p, "crates/b/Cargo.toml", "a = { path", "aa = { package = \"a\", path");
    assert_eq!(failing(&p), vec!["quarter".to_string()]);
    change(&p, "crates/b/Cargo.toml", "aa = { package = \"a\", path", "a = { path");
    assert_eq!(failing(&p), Vec::<String>::new());
    change(&p, "Cargo.toml", "overflow-checks = false", "overflow-checks = true");
    assert_eq!(failing(&p), vec!["bump".to_string()]);
    change(&p, "Cargo.toml", "overflow-checks = true", "overflow-checks = false");
    assert_eq!(failing(&p), Vec::<String>::new());
}
