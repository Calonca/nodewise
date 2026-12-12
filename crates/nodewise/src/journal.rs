//! Changes that are all or nothing. Every file nodewise writes for a change goes through here; while a
//! journal is open (a `nodewise run` script, one change command), the first write to a file keeps what
//! it held, so a failure can put every file back as it was and take away the files and folders the
//! change made.

mod tests;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};

/// Path -> its bytes before the first write (`None`: it did not exist). Folders made: `None` too.
static OPEN: Mutex<Option<BTreeMap<PathBuf, Option<Vec<u8>>>>> = Mutex::new(None);

/// What every file the last committed journal held was before its change (`None`: the file was new).
static LAST: Mutex<Option<BTreeMap<PathBuf, Option<Vec<u8>>>>> = Mutex::new(None);

/// Tests that open the journal take this first: there is one journal per process.
#[cfg(test)]
pub static TEST_LOCK: Mutex<()> = Mutex::new(());

/// Opens a journal (one at a time; a second `begin` keeps the first).
pub fn begin() {
    let mut j = OPEN.lock().unwrap_or_else(|e| e.into_inner());
    if j.is_none() {
        *j = Some(BTreeMap::new());
    }
    nodewise_core::db::set_change_open(true);
}

fn note(path: &Path) {
    let mut j = OPEN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(j) = j.as_mut() {
        j.entry(path.to_path_buf())
            .or_insert_with(|| if path.is_dir() { Some(vec![]) } else { std::fs::read(path).ok() });
    }
}

/// Writes a file, kept in the journal.
pub fn write(path: impl AsRef<Path>, bytes: impl AsRef<[u8]>) -> Result<()> {
    let path = path.as_ref();
    if let Some(dir) = path.parent() {
        create_dir_all(dir)?;
    }
    note(path);
    // A project keeping its contracts beside the code: a block nodewise writes into code goes there.
    if let Some(clean) = crate::store::decompose(path, bytes.as_ref()) {
        return std::fs::write(path, clean).with_context(|| format!("writing {}", path.display()));
    }
    std::fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))
}

/// Makes a folder and those above it, each new one kept in the journal.
pub fn create_dir_all(dir: impl AsRef<Path>) -> Result<()> {
    let dir = dir.as_ref();
    let mut missing = vec![];
    let mut at = Some(dir);
    while let Some(d) = at {
        if d.exists() {
            break;
        }
        missing.push(d.to_path_buf());
        at = d.parent();
    }
    for d in missing.iter().rev() {
        note(d);
    }
    std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display()))
}

/// Removes a file, kept in the journal.
pub fn remove(path: &Path) -> Result<()> {
    note(path);
    std::fs::remove_file(path).with_context(|| format!("removing {}", path.display()))
}

/// Removes a folder and all in it, each file kept in the journal.
pub fn remove_dir(dir: &Path) -> Result<()> {
    let mut files = vec![];
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d)?.flatten() {
            let p = e.path();
            if p.is_dir() { stack.push(p) } else { files.push(p) }
        }
    }
    for f in files {
        remove(&f)?;
    }
    // The folders go; a rollback makes them again with the files.
    std::fs::remove_dir_all(dir).with_context(|| format!("removing {}", dir.display()))
}

/// Closes the journal and keeps what was written.
pub fn commit() {
    // With no journal open (a second commit after the verdict), the last change keeps its originals:
    // what the verdict writes later (pictures) is never journaled, so never taken for the script's.
    if let Some(done) = OPEN.lock().unwrap_or_else(|e| e.into_inner()).take() {
        *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(done);
    }
    nodewise_core::db::set_change_open(false);
    // The index the change kept in memory: written once, now.
    crate::index::flush_held();
}

/// Closes the journal and puts back every file as it was: files it made are removed, then the
/// folders it made. Returns how many paths it put back.
pub fn rollback() -> usize {
    crate::index::drop_held();
    nodewise_core::db::set_change_open(false);
    let Some(j) = OPEN.lock().unwrap_or_else(|e| e.into_inner()).take() else { return 0 };
    let mut dirs = vec![];
    for (path, old) in &j {
        match old {
            Some(bytes) if !path.is_dir() => {
                // A removed folder comes back with its files.
                if let Some(d) = path.parent() {
                    let _ = std::fs::create_dir_all(d);
                }
                let _ = std::fs::write(path, bytes);
            }
            Some(_) => {}
            None if path.is_dir() => dirs.push(path.clone()),
            None => {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    // Deepest first: a made folder holds only what the change made.
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for d in dirs {
        let _ = std::fs::remove_dir_all(&d);
    }
    j.len()
}

/// What every file the open journal holds was before the change (the change's record keeps it).
pub fn pending() -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    OPEN.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

/// Whether a journal is open (a script running): its steps are judged together at its end.
pub fn is_open() -> bool {
    OPEN.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

/// What every file the last committed change wrote was before it (`None`: the file is new).
pub fn originals() -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    LAST.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

/// The files the open change has written so far (empty when none is open).
pub fn written_now() -> Vec<PathBuf> {
    OPEN.lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

fn digest(bytes: &[u8]) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// Keeps what the last committed change script wrote over (`.nodewise/undo.json`), for `nodewise undo`.
pub fn save_undo(project: &nodewise_core::config::Project) {
    let last = originals();
    let mut files = vec![];
    for (path, before) in &last {
        if path.is_dir() || before.as_ref().is_some_and(|b| b.is_empty() && path.is_dir()) {
            continue;
        }
        let before = match before {
            Some(b) => match String::from_utf8(b.clone()) {
                Ok(s) => serde_json::Value::String(s),
                Err(_) => return,
            },
            None => serde_json::Value::Null,
        };
        let after = std::fs::read(path).ok().map(|b| digest(&b));
        files.push(serde_json::json!({"path": path, "before": before, "after": after}));
    }
    if files.is_empty() {
        return;
    }
    let _ = std::fs::write(
        project.state_dir().join("undo.json"),
        serde_json::json!({"files": files}).to_string(),
    );
}

/// `nodewise undo`: puts back every file the last change script wrote, as it was before (a file it made
/// is removed). Refused when one of them changed since; done once.
pub fn undo(project: &nodewise_core::config::Project) -> Result<String> {
    let at = project.state_dir().join("undo.json");
    let Ok(text) = std::fs::read_to_string(&at) else {
        anyhow::bail!(
            "no change to undo: the last change script was undone already, or none was made here yet"
        )
    };
    let v: serde_json::Value = serde_json::from_str(&text)?;
    let files = v["files"].as_array().cloned().unwrap_or_default();
    for f in &files {
        let path = PathBuf::from(f["path"].as_str().unwrap_or(""));
        let now = std::fs::read(&path).ok().map(|b| digest(&b));
        if now.as_deref() != f["after"].as_str() {
            anyhow::bail!(
                "{} changed since the last change script: nothing was undone",
                path.strip_prefix(&project.root).unwrap_or(&path).display()
            );
        }
    }
    let mut out = vec![];
    for f in &files {
        let path = PathBuf::from(f["path"].as_str().unwrap_or(""));
        let rel = path.strip_prefix(&project.root).unwrap_or(&path).display().to_string();
        match f["before"].as_str() {
            Some(s) => {
                std::fs::write(&path, s)?;
                out.push(format!("  {rel}: put back"));
            }
            None => {
                let _ = std::fs::remove_file(&path);
                // Folders the change made, left empty (up to the project's root).
                let mut d = path.parent();
                while let Some(dir) = d {
                    if dir == project.root
                        || !dir.starts_with(&project.root)
                        || std::fs::remove_dir(dir).is_err()
                    {
                        break;
                    }
                    d = dir.parent();
                }
                out.push(format!("  {rel}: removed (the change made it)"));
            }
        }
    }
    let _ = std::fs::remove_file(&at);
    Ok(format!("undone: the last change script, {} files\n{}", files.len(), out.join("\n")))
}

/// `nodewise diff [<commit>]`: the project's files against a commit (default: HEAD), as `git diff`
/// gives it, with the files git does not track yet shown whole.
pub fn git_diff(project: &nodewise_core::config::Project, base: Option<&str>) -> Result<String> {
    let base = base.unwrap_or("HEAD");
    let run = |args: &[&str]| -> Result<String> {
        let o = std::process::Command::new("git")
            .args(args)
            .current_dir(&project.root)
            .output()
            .context("running git")?;
        if !o.status.success() && o.status.code() != Some(1) {
            anyhow::bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let mut out = run(&["diff", base, "--", "."])?;
    for f in
        run(&["ls-files", "--others", "--exclude-standard", "--", "."])?.lines().filter(|l| !l.is_empty())
    {
        out.push_str(&run(&["diff", "--no-index", "--", "/dev/null", f])?);
    }
    if out.trim().is_empty() {
        out = format!("no difference from {base}\n");
    }
    Ok(out)
}
