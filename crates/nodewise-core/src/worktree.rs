use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::config::Project;

/// The first command in a worktree with no `.nodewise/`: a copy-on-write copy (reflink) of the
/// `.nodewise/` of the repository's nearest other worktree that has one (the main checkout first): the
/// index, the check records, the kept pictures and the build folders. Content hashes then decide
/// what of it is still good (the index rereads files whose hash differs, a check result is reused
/// only when its sources hash the same). The files this worktree has as the other has them take
/// the other's file times, so cargo, which judges by file times, takes the copied units as built.
/// Nothing is copied when the disk cannot reflink: a plain copy would cost the space and time it
/// is meant to save. `NODEWISE_WORKTREE_START=off` turns it off.
pub fn start(project: &Project) -> Option<String> {
    let state = project.state_dir();
    if state.exists() || std::env::var("NODEWISE_WORKTREE_START").is_ok_and(|v| v == "off") {
        return None;
    }
    let src = source(project)?;
    let t0 = Instant::now();
    let tmp = project.root.join(format!(".nodewise.start-{}", std::process::id()));
    let ok = std::process::Command::new("cp")
        .args(["-a", "--reflink=always"])
        .arg(src.join(".nodewise"))
        .arg(&tmp)
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        let _ = std::fs::remove_dir_all(&tmp);
        return Some(format!(
            "nodewise: this worktree starts empty: {} could not be copied with reflink (copy on write), and a plain copy is not made",
            src.join(".nodewise").display()
        ));
    }
    // What belongs to the other worktree's processes, not to the state.
    for f in ["warm.json", "warm.log", "log.jsonl", "ra.pid", "ra.starting"] {
        let _ = std::fs::remove_file(tmp.join(f));
    }
    if std::fs::rename(&tmp, &state).is_err() {
        // Another command of this worktree started it meanwhile.
        let _ = std::fs::remove_dir_all(&tmp);
        return None;
    }
    let (same, other) = same_times(&src, &project.root);
    let _ = crate::log::record(
        project,
        "worktree-start",
        serde_json::json!({"from": src.display().to_string(), "ms": t0.elapsed().as_millis() as u64, "same_files": same, "other_files": other}),
    );
    Some(format!(
        "nodewise: this worktree starts from {} (a reflink copy of its .nodewise/: index, check records, build folders; {same} files as there kept its file times, {other} differ) in {:.1} s",
        src.display(),
        t0.elapsed().as_secs_f64()
    ))
}

/// The same project in the nearest other worktree of the repository that has been indexed.
fn source(project: &Project) -> Option<PathBuf> {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(&project.root)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
    };
    let top = PathBuf::from(git(&["rev-parse", "--show-toplevel"])?.trim());
    let canon = |p: &Path| p.canonicalize().unwrap_or(p.to_path_buf());
    let rel = canon(&project.root).strip_prefix(canon(&top)).ok()?.to_path_buf();
    let head = git(&["rev-parse", "HEAD"]).unwrap_or_default().trim().to_string();
    let list = git(&["worktree", "list", "--porcelain"])?;
    // Worktrees with their commits, in git's order (the main checkout first).
    let mut trees: Vec<(PathBuf, String)> = vec![];
    for l in list.lines() {
        if let Some(w) = l.strip_prefix("worktree ") {
            trees.push((PathBuf::from(w), String::new()));
        } else if let (Some(h), Some(last)) = (l.strip_prefix("HEAD "), trees.last_mut()) {
            last.1 = h.to_string();
        }
    }
    let here = canon(&top);
    // The nearest: one at the same commit, then the worktree this one is inside (a subagent's
    // under `.wt/`), then the main checkout, then the rest; never a folder that holds another
    // project at the same path (other packages: another app, at another commit).
    let rank = |i: usize, w: &Path, h: &str| {
        if h == head {
            0
        } else if here.starts_with(canon(w)) {
            1
        } else if i == 0 {
            2
        } else {
            3
        }
    };
    let ours = packages(&project.root.to_string_lossy());
    let mut found: Vec<(usize, PathBuf)> = trees
        .iter()
        .enumerate()
        .filter(|(_, (w, _))| canon(w) != here)
        .map(|(i, (w, h))| (rank(i, w, h), w.join(&rel)))
        .filter(|(_, p)| p.join(".nodewise").join("db.json").is_file())
        .filter(|(_, p)| ours.is_empty() || packages(&p.to_string_lossy()) == ours)
        .collect();
    found.sort_by_key(|(r, _)| *r);
    found.into_iter().next().map(|(_, p)| p)
}

/// Gives each file of `dst` that has the same content in `src` the file time it has there (the
/// sources, manifests and lock a build reads; not `.nodewise`, `target`, `.git`). Returns how many
/// were the same and how many differ.
fn same_times(src: &Path, dst: &Path) -> (usize, usize) {
    let (mut same, mut other) = (0, 0);
    let walker = walkdir::WalkDir::new(dst).into_iter().filter_entry(|e| {
        let n = e.file_name().to_string_lossy();
        !(e.file_type().is_dir()
            && (n == ".nodewise"
                || n == "target"
                || n == ".git"
                || n == "node_modules"
                || n.starts_with(".nodewise.start-")))
    });
    for e in walker.flatten().filter(|e| e.file_type().is_file()) {
        let Ok(rel) = e.path().strip_prefix(dst) else { continue };
        let s = src.join(rel);
        let (Ok(sm), Ok(dm)) = (std::fs::metadata(&s), e.metadata()) else {
            other += 1;
            continue;
        };
        if sm.len() != dm.len() || std::fs::read(&s).ok() != std::fs::read(e.path()).ok() {
            other += 1;
            continue;
        }
        if let Ok(t) = sm.modified() {
            if std::fs::File::options().write(true).open(e.path()).and_then(|f| f.set_modified(t)).is_ok() {
                same += 1;
                continue;
            }
        }
        other += 1;
    }
    (same, other)
}

// contract packages
/// The package names of the Cargo project in a folder: its own, and its workspace members'
/// (a `crates/*` member read from the folder), sorted. Two folders with other packages hold
/// another project, whatever their path.
pub fn packages(dir: &str) -> Vec<String> {
    let dir = Path::new(dir);
    let read =
        |p: &Path| std::fs::read_to_string(p).ok().and_then(|t| t.parse::<toml_edit::DocumentMut>().ok());
    let mut out: Vec<String> = vec![];
    let Some(root) = read(&dir.join("Cargo.toml")) else { return out };
    if let Some(n) = root.get("package").and_then(|p| p.get("name")).and_then(|n| n.as_str()) {
        out.push(n.to_string());
    }
    let members: Vec<String> = root
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(|m| m.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    for m in members {
        let dirs: Vec<PathBuf> = match m.strip_suffix("/*") {
            Some(parent) => std::fs::read_dir(dir.join(parent))
                .map(|rd| rd.flatten().map(|e| e.path()).collect())
                .unwrap_or_default(),
            None => vec![dir.join(&m)],
        };
        for d in dirs {
            if let Some(n) = read(&d.join("Cargo.toml")).and_then(|t| {
                t.get("package").and_then(|p| p.get("name")).and_then(|n| n.as_str()).map(str::to_string)
            }) {
                out.push(n);
            }
        }
    }
    out.sort();
    out.dedup();
    out
}
