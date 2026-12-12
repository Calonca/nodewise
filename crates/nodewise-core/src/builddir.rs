//! Build folders. Cargo names a unit of a workspace member the same in every checkout with the
//! same layout (and a `cdylib` member's library has no hash at all), and judges it fresh by file
//! times; so two checkouts sharing a build folder can link each other's code. Each checkout, and
//! each copy nodewise builds in, has its own build folder (`.nodewise/build/<name>`). Only the units of
//! dependencies are shared, and only between builds of the same kind: the machine's folder for a
//! compiler, a build environment and a folder name (`machine`). A build folder takes its units
//! before a build (reflink copies) and gives back the ones it compiled after. Units of builds with
//! other features or environments are never mixed: cargo takes them for fresh and rustc refuses
//! them.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::config::Project;
use crate::config::dir;

/// The package and crate names of the project's own crates (every Cargo.toml with a package).
pub fn members(project: &Project) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let walker = walkdir::WalkDir::new(&project.root).into_iter().filter_entry(|e| {
        let n = e.file_name().to_string_lossy();
        !(e.file_type().is_dir() && (n == "target" || n == ".nodewise" || n == ".git" || n == "node_modules"))
    });
    for e in walker.flatten() {
        if e.file_name() != "Cargo.toml" {
            continue;
        }
        let Ok(t) = std::fs::read_to_string(e.path()).unwrap_or_default().parse::<toml::Table>() else {
            continue;
        };
        if let Some(name) = t.get("package").and_then(|p| p.get("name")).and_then(|n| n.as_str()) {
            out.insert(name.to_string());
            out.insert(name.replace('-', "_"));
        }
    }
    out
}

/// Whether a unit's file or folder name is one of the project's own crates.
pub fn is_member(name: &str, members: &BTreeSet<String>) -> bool {
    let of = |n: &str| {
        members.iter().any(|m| n == m || n.starts_with(&format!("{m}-")) || n.starts_with(&format!("{m}.")))
    };
    of(name) || name.strip_prefix("lib").is_some_and(of)
}

/// The packages the project's lock files name; none when it has no lock file yet.
fn locked(project: &Project) -> Option<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    let walker = walkdir::WalkDir::new(&project.root).into_iter().filter_entry(|e| {
        let n = e.file_name().to_string_lossy();
        !(e.file_type().is_dir() && (n == "target" || n == ".nodewise" || n == ".git" || n == "node_modules"))
    });
    for e in walker.flatten().filter(|e| e.file_name() == "Cargo.lock") {
        let t = std::fs::read_to_string(e.path()).ok()?.parse::<toml::Table>().ok()?;
        out.extend(
            t.get("package")
                .and_then(|p| p.as_array())
                .into_iter()
                .flatten()
                .filter_map(|p| p.get("name")?.as_str())
                .map(String::from),
        );
    }
    (!out.is_empty()).then_some(out)
}

/// Whether a build folder is for checks: the checks' own, the background build's, the tests'. (The
/// tests are built in the project itself and the checks in a copy of it: one folder for both would
/// hand each the other's crates.)
pub fn for_checks(name: &str) -> bool {
    ["check", "warm", "tests"].contains(&name)
}

/// The profile folder the checks build in.
fn check_profile(project: &Project) -> &str {
    match project.rules.build.profile.as_deref() {
        None | Some("dev") | Some("test") => "debug",
        Some("bench") => "release",
        Some(p) => p,
    }
}

/// Removes from a checks' build folder the units of packages the project does not use (copied from
/// other projects' builds).
fn drop_foreign(root: &Path, locked: &BTreeSet<String>, members: &BTreeSet<String>) {
    for profile in profiles(root) {
        let p = root.join(&profile);
        let foreign: BTreeSet<String> = units(&p)
            .filter(|(package, _)| !locked.contains(package) && !members.contains(package))
            .map(|(_, hash)| hash)
            .collect();
        if foreign.is_empty() {
            continue;
        }
        // The records first: cargo builds a unit that has none.
        for sub in [".fingerprint", "build", "deps"] {
            for e in std::fs::read_dir(p.join(sub)).into_iter().flatten().flatten() {
                if unit_hash(&e.file_name().to_string_lossy()).is_some_and(|h| foreign.contains(&h)) {
                    let _ = if e.path().is_dir() {
                        std::fs::remove_dir_all(e.path())
                    } else {
                        std::fs::remove_file(e.path())
                    };
                }
            }
        }
    }
}

/// The units of a profile folder: each one's package and hash.
fn units(profile: &Path) -> impl Iterator<Item = (String, String)> {
    std::fs::read_dir(profile.join(".fingerprint")).into_iter().flatten().flatten().filter_map(|e| {
        let name = e.file_name().to_string_lossy().to_string();
        let hash = unit_hash(&name)?;
        Some((name[..name.len() - hash.len() - 1].to_string(), hash))
    })
}

/// The profile folders of a build folder (`fast`, `debug`): those holding `.fingerprint`.
fn profiles(root: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(root) else { return vec![] };
    rd.flatten()
        .filter(|e| e.path().join(".fingerprint").is_dir())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect()
}

/// Copies the dependency units `from` has and `to` lacks. Outputs (`deps`) go before the records
/// that name them (`build`, `.fingerprint`). Each lands under a temporary name first, so a build
/// reading `to` never sees half of one. Only `only`'s: units of the packages it names, in its profile
/// folder (a folder of every project's units holds far more than one needs). Returns how many
/// entries were copied.
fn sync(
    from: &Path,
    to: &Path,
    members: &BTreeSet<String>,
    only: Option<(&BTreeSet<String>, Option<&str>)>,
) -> usize {
    let mut copied = 0;
    for profile in profiles(from).into_iter().filter(|p| only.and_then(|o| o.1).is_none_or(|o| o == p)) {
        let hashes: Option<BTreeSet<String>> = only.map(|(packages, _)| {
            units(&from.join(&profile))
                .filter(|(package, _)| packages.contains(package))
                .map(|(_, hash)| hash)
                .collect()
        });
        let asked = |n: &str| hashes.as_ref().is_none_or(|h| unit_hash(n).is_none_or(|u| h.contains(&u)));
        for sub in ["deps", "build", ".fingerprint"] {
            let src = from.join(&profile).join(sub);
            let dst = to.join(&profile).join(sub);
            let Ok(rd) = std::fs::read_dir(&src) else { continue };
            let have: BTreeSet<String> = std::fs::read_dir(&dst)
                .map(|r| r.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect())
                .unwrap_or_default();
            let missing: Vec<String> = rd
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| {
                    !n.starts_with(".nodewise-tmp") && !have.contains(n) && !is_member(n, members) && asked(n)
                })
                .collect();
            if missing.is_empty() {
                continue;
            }
            copied += missing.len();
            let tmp = dst.join(format!(".nodewise-tmp-{}", std::process::id()));
            if std::fs::create_dir_all(&tmp).is_err() {
                continue;
            }
            for chunk in missing.chunks(400) {
                let _ = std::process::Command::new("cp")
                    .arg("-a")
                    .arg("--reflink=auto")
                    .arg("-t")
                    .arg(&tmp)
                    .args(chunk.iter().map(|n| src.join(n)))
                    .stderr(std::process::Stdio::null())
                    .status();
            }
            for n in &missing {
                let _ = std::fs::rename(tmp.join(n), dst.join(n));
            }
            let _ = std::fs::remove_dir_all(&tmp);
        }
    }
    copied
}

/// Whether `stamp` is missing or older than `mins` minutes (updates it when true).
fn due(stamp: &Path, mins: u64) -> bool {
    let stale = stamp
        .metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_none_or(|e| e.as_secs() >= mins * 60);
    if stale {
        if let Some(p) = stamp.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        let _ = std::fs::write(stamp, "");
    }
    stale
}

/// Before a build in `name`: its folder, with the shared dependency units it lacks.
pub fn before(project: &Project, name: &str) -> PathBuf {
    let d = dir(project, name);
    // Dependency units from builds of the same kind (this folder's name, the same compiler and
    // build environment), on this machine: the same units, built the same way.
    if let Some(m) = machine(project, name) {
        heal(&m);
        let (members, locked) = (members(project), locked(project));
        // Other builds (the app's window, the agent's own) may use any profile.
        let checks = for_checks(name);
        sync(&m, &d, &members, locked.as_ref().map(|l| (l, checks.then(|| check_profile(project)))));
        if checks && let Some(l) = &locked {
            drop_foreign(&d, l, &members);
        }
    }
    heal(&d);
    d
}

/// A library unit whose fingerprint is there and whose library is not (files deleted from a build
/// folder to free space): cargo takes it as built and rustc then cannot find the crate (E0463).
/// Its fingerprint goes, so cargo builds it again. Returns how many went.
pub fn heal(root: &Path) -> usize {
    let mut gone = 0;
    for profile in profiles(root) {
        let p = root.join(&profile);
        let have: std::collections::HashSet<String> = std::fs::read_dir(p.join("deps"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| unit_hash(&e.file_name().to_string_lossy()))
            .collect();
        for e in std::fs::read_dir(p.join(".fingerprint")).into_iter().flatten().flatten() {
            let Some(h) = unit_hash(&e.file_name().to_string_lossy()) else { continue };
            let lib = std::fs::read_dir(e.path())
                .into_iter()
                .flatten()
                .flatten()
                .any(|f| f.file_name().to_string_lossy().starts_with("lib-"));
            if lib && !have.contains(&h) && std::fs::remove_dir_all(e.path()).is_ok() {
                gone += 1;
            }
        }
    }
    gone
}

/// Removes the compiler's older saved sessions: it reads a crate's newest one, and leaves the one before
/// it (`incremental/<crate>/s-<time>-...`), which can double the folder.
fn drop_old_sessions(root: &Path) {
    let folders = |d: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(d)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect()
    };
    for krate in profiles(root).iter().flat_map(|p| folders(&root.join(p).join("incremental"))) {
        let mut sessions: Vec<String> = folders(&krate)
            .iter()
            .filter_map(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .filter(|n| n.starts_with("s-"))
            .collect();
        // One being written: the compiler is at work here, and tidies up itself.
        if sessions.iter().any(|n| n.ends_with("-working")) {
            continue;
        }
        // Named by their time, in base 36.
        let time = |n: &str| n.split('-').nth(1).and_then(|t| u128::from_str_radix(t, 36).ok()).unwrap_or(0);
        sessions.sort_by_key(|n| time(n));
        sessions.pop();
        for old in sessions {
            let _ = std::fs::remove_dir_all(krate.join(&old));
            if let Some((lock, _)) = old.rsplit_once('-') {
                let _ = std::fs::remove_file(krate.join(format!("{lock}.lock")));
            }
        }
    }
}

/// After a build in `name`: the dependency units it compiled, given to the shared folder.
pub fn after(project: &Project, name: &str) {
    let d = dir(project, name);
    if let Some(m) = machine(project, name) {
        let added = sync(&d, &m, &members(project), None);
        if added > 0 || due(&m.join(".last-prune"), 10) {
            mark_used(&m, &d);
            prune_machine(&m);
        }
    }
    drop_old_sessions(&d);
    let builds = project.build_home().join("build");
    if due(&builds.join(".last-prune"), 5) {
        for other in std::fs::read_dir(&builds).into_iter().flatten().flatten() {
            drop_old_sessions(&other.path());
        }
        prune(project, name);
    }
}

/// Removes the project's own units (workspace members) from a build folder, so its next build
/// compiles them again. Cargo names a `cdylib` member's library without a hash, so two builds of
/// it with other features in one folder write the same file, and cargo, which judges by file
/// times, takes the other build's library for its own; this is the way out.
pub fn forget_members(project: &Project, name: &str) -> usize {
    let d = dir(project, name);
    let members = members(project);
    let mut gone = 0;
    for profile in profiles(&d) {
        for sub in ["deps", "build", ".fingerprint"] {
            for e in std::fs::read_dir(d.join(&profile).join(sub)).into_iter().flatten().flatten() {
                if is_member(&e.file_name().to_string_lossy(), &members) {
                    let p = e.path();
                    let ok = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
                    if ok.is_ok() {
                        gone += 1;
                    }
                }
            }
        }
    }
    gone
}

/// The bytes under `p` (files' sizes; shared reflinked blocks are counted in each copy).
fn size(p: &Path) -> u64 {
    walkdir::WalkDir::new(p)
        .into_iter()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

/// Keeps the build folders (`.nodewise/build`) under `[build] keep_gb`: first the profile folders no longer built, then
/// whole copies' folders, the one used longest ago first; never `used`, the one just built.
/// Returns what it deleted.
pub fn prune(project: &Project, used: &str) -> Vec<PathBuf> {
    let root = project.build_home().join("build");
    let limit = (project.rules.build.keep_gb * 1e9) as u64;
    let mut gone = vec![];
    let Ok(rd) = std::fs::read_dir(&root) else { return gone };
    let copies: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    let mut total: u64 = copies.iter().map(|c| size(c)).sum();
    if total <= limit {
        return gone;
    }
    let current = check_profile(project);
    for c in &copies {
        for prof in profiles(c).into_iter().filter(|p| p != current) {
            let p = c.join(&prof);
            let s = size(&p);
            if std::fs::remove_dir_all(&p).is_ok() {
                total = total.saturating_sub(s);
                gone.push(p);
            }
        }
    }
    // Then copies, least recently built first (the newest file time in their profile folder).
    let mut others: Vec<(std::time::SystemTime, &PathBuf)> = copies
        .iter()
        .filter(|c| c.file_name().is_some_and(|n| n != used))
        // Never the folders every check builds in: the checkout stays warm, and a new worktree
        // starts from them (`crate::worktree`).
        .filter(|c| {
            c.file_name().is_none_or(|n| {
                !["check", "tests", "main", "window", "scip"].contains(&n.to_string_lossy().as_ref())
            })
        })
        // Nor one a build of this moment may use (the checks and the harness build at once).
        .filter(|c| {
            std::fs::metadata(c.join(current).join(".fingerprint"))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_none_or(|age| age > std::time::Duration::from_secs(600))
        })
        .map(|c| {
            (
                std::fs::metadata(c.join(current).join(".fingerprint"))
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH),
                c,
            )
        })
        .collect();
    others.sort();
    for (_, c) in others {
        if total <= limit {
            break;
        }
        let s = size(c);
        if std::fs::remove_dir_all(c).is_ok() {
            total = total.saturating_sub(s);
            gone.push(c.clone());
        }
    }
    if !gone.is_empty() {
        let _ = crate::log::record(
            project,
            "build-pruned",
            serde_json::json!({"deleted": gone.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(), "left_bytes": total}),
        );
    }
    gone
}

/// The machine's folder of dependency units (`~/.cache/nodewise/deps/<compiler>`), shared by every
/// project on the machine; none when `NODEWISE_DEPS_CACHE=off`. A unit's file names carry cargo's hash
/// of its package, version, source, features, profile and dependencies, so one folder per compiler
/// holds the units of any lock file, and a project takes the ones its lock asks for. Workspace
/// members are never put in it (`is_member`), as in the project's shared folder.
pub fn machine(project: &Project, name: &str) -> Option<PathBuf> {
    if std::env::var("NODEWISE_DEPS_CACHE").is_ok_and(|v| v == "off") {
        return None;
    }
    let compiler = compiler();
    if compiler.is_empty() {
        return None;
    }
    // The build's environment is part of the key: cargo's unit names leave out RUSTFLAGS and what
    // a build script reads (GTK's `-sys` crates read PKG_CONFIG_PATH), so units built with another
    // GTK folder have the same names and other contents, and mixing them breaks the build.
    let env: Vec<(String, String)> = project
        .build_env_for(name)
        .into_iter()
        .filter(|(k, _)| {
            !["CARGO_BUILD_BUILD_DIR", "CARGO_TARGET_DIR", "NODEWISE_SHARED_DIR"].contains(&k.as_str())
        })
        .collect();
    // And the kind of build (the folder's name: checks, harness, window): builds with other features
    // leave units that do not hold together when mixed (rustc refuses them, E0463).
    // The background build and the tests build what the checks need: the checks' units.
    let kind = if for_checks(name) { "check" } else { name };
    let key = blake3::hash(format!("{compiler}{env:?}{kind}").as_bytes()).to_hex()[..16].to_string();
    Some(crate::config::machine_cache().join("deps").join(key))
}

/// The compiler, as a short hash of `rustc -vV` (empty when rustc does not answer): part of the key
/// of everything nodewise keeps built.
pub fn compiler() -> String {
    static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    KEY.get_or_init(|| {
        std::process::Command::new("rustc")
            .arg("-vV")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| blake3::hash(&o.stdout).to_hex()[..16].to_string())
            .unwrap_or_default()
    })
    .clone()
}

/// The size limit of the machine's folder of units: `NODEWISE_DEPS_CACHE_GB`, else 10 GB.
fn machine_limit() -> u64 {
    let gb = std::env::var("NODEWISE_DEPS_CACHE_GB").ok().and_then(|v| v.parse::<f64>().ok()).unwrap_or(10.0);
    (gb * 1e9) as u64
}

// contract unit_hash
//   example unit_hash("libserde-1a2b3c4d5e6f7a8b.rlib") = "1a2b3c4d5e6f7a8b"
//   example unit_hash("serde-1a2b3c4d5e6f7a8b") = "1a2b3c4d5e6f7a8b"
//   example unit_hash("build-script-build") = none
/// The hash cargo puts in a unit's file names: what the files of one unit share.
pub fn unit_hash(name: &str) -> Option<String> {
    let stem = name.split('.').next().unwrap_or(name);
    let h = stem.rsplit('-').next()?;
    (h.len() == 16 && h.chars().all(|c| c.is_ascii_hexdigit()) && stem.len() > 16).then(|| h.to_string())
}

/// Notes that the units in `dir` were used now (`.used/<hash>`): the cache is pruned by last
/// use, and the units' own file times stay as cargo wrote them (cargo compares them).
fn mark_used(cache: &Path, dir: &Path) {
    let used = cache.join(".used");
    let _ = std::fs::create_dir_all(&used);
    for profile in profiles(dir) {
        for e in std::fs::read_dir(dir.join(&profile).join(".fingerprint")).into_iter().flatten().flatten() {
            if let Some(h) = unit_hash(&e.file_name().to_string_lossy()) {
                let p = used.join(&h);
                if !p.exists()
                    || std::fs::File::options()
                        .write(true)
                        .open(&p)
                        .and_then(|f| f.set_modified(std::time::SystemTime::now()))
                        .is_err()
                {
                    let _ = std::fs::write(&p, "");
                }
            }
        }
    }
}

/// Keeps the machine's folder of units under its limit: the units used longest ago go first,
/// all of a unit's files at once.
pub fn prune_machine(cache: &Path) -> u64 {
    // The limit holds for the whole cache: every key's folder together, oldest units first.
    let root = cache.parent().unwrap_or(cache);
    let limit = machine_limit();
    let total = size(root);
    if total <= limit {
        return 0;
    }
    let keys: Vec<PathBuf> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    let mut units: BTreeMap<(PathBuf, String), (std::time::SystemTime, Vec<PathBuf>, u64)> = BTreeMap::new();
    for key in &keys {
        for profile in profiles(key) {
            for sub in ["deps", "build", ".fingerprint"] {
                for e in std::fs::read_dir(key.join(&profile).join(sub)).into_iter().flatten().flatten() {
                    let Some(h) = unit_hash(&e.file_name().to_string_lossy()) else { continue };
                    let s = size(&e.path());
                    let u = units.entry((key.clone(), h.clone())).or_insert_with(|| {
                        let t = std::fs::metadata(key.join(".used").join(&h))
                            .and_then(|m| m.modified())
                            .unwrap_or(std::time::UNIX_EPOCH);
                        (t, vec![], 0)
                    });
                    u.1.push(e.path());
                    u.2 += s;
                }
            }
        }
    }
    let mut order: Vec<(std::time::SystemTime, (PathBuf, String))> =
        units.iter().map(|(k, u)| (u.0, k.clone())).collect();
    order.sort();
    let mut left = total;
    let mut freed = 0;
    for (_, k) in order {
        if left <= limit {
            break;
        }
        let (_, paths, s) = &units[&k];
        for p in paths {
            let _ = if p.is_dir() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) };
        }
        let _ = std::fs::remove_file(k.0.join(".used").join(&k.1));
        left = left.saturating_sub(*s);
        freed += s;
    }
    // A key's folder with no unit left goes whole.
    for key in &keys {
        let empty = profiles(key)
            .iter()
            .all(|p| std::fs::read_dir(key.join(p).join("deps")).map_or(true, |mut d| d.next().is_none()));
        if empty && key != cache {
            let _ = std::fs::remove_dir_all(key);
        }
    }
    freed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_project_s_units_are_never_shared() {
        let m: BTreeSet<String> =
            ["calc-app", "calc_app", "calc-core", "calc_core"].iter().map(|s| s.to_string()).collect();
        for n in [
            "libcalc_app.rlib",
            "libcalc_app.so",
            "calc_app.d",
            "libcalc_core-1db6b1bb2f54b750.rlib",
            "calc-app-7c076cf42630b01f",
            "calc_app-41f1847d66d5ac5b",
        ] {
            assert!(is_member(n, &m), "{n}");
        }
        for n in ["libc-0a1b.rlib", "libgtk4-12ab.rlib", "serde-99", "calc-0a1b", "libcalculus-ff.rlib"] {
            assert!(!is_member(n, &m), "{n}");
        }
    }
}
