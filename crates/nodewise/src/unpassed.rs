//! The files that differ from the last state of the project that compiled, each with its text then
//! (`.nodewise/unpassed.json`). A change that broke another crate leaves it broken: the next verdict
//! compiles all that differs from that state, not only what the next change touched.

use std::collections::BTreeMap;
use std::path::PathBuf;

use nodewise_core::config::Project;
use serde::{Deserialize, Serialize};

/// A file's text at the last state that compiled.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
enum Was {
    Text(String),
    /// It was not there.
    New,
    /// It is no text: what depends on it counts as reached.
    Unknown,
}

type Kept = BTreeMap<String, Was>;

fn path(project: &Project) -> PathBuf {
    project.state_dir().join("unpassed.json")
}

fn load(project: &Project) -> Kept {
    std::fs::read(path(project)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Adds what a change wrote over; a file already kept keeps its older text. Then the files to compile,
/// and their texts at the last state that compiled (as [`crate::journal::originals`] gives a change's).
/// `files` are the change's own, always among them.
pub fn add(
    project: &Project,
    files: &[String],
    originals: &BTreeMap<PathBuf, Option<Vec<u8>>>,
) -> anyhow::Result<(Vec<String>, BTreeMap<PathBuf, Option<Vec<u8>>>)> {
    let mut kept = load(project);
    for (p, was) in originals {
        let Ok(rel) = p.strip_prefix(&project.root) else { continue };
        if p.is_dir() {
            continue;
        }
        kept.entry(rel.to_string_lossy().into_owned()).or_insert_with(|| match was {
            None => Was::New,
            Some(b) => String::from_utf8(b.clone()).map_or(Was::Unknown, Was::Text),
        });
    }
    // A file put back as it was differs from nothing.
    kept.retain(|f, was| match (std::fs::read_to_string(project.root.join(f)), was) {
        (Ok(now), Was::Text(t)) => now != *t,
        (Err(_), Was::New) => project.root.join(f).exists(),
        _ => true,
    });
    std::fs::create_dir_all(project.state_dir())?;
    std::fs::write(path(project), serde_json::to_vec(&kept)?)?;
    let mut all = files.to_vec();
    all.extend(kept.keys().filter(|f| !files.contains(f)).cloned());
    // (A file of `files` that is as it was: its own text, so that no other crate counts as reached.)
    let mut texts = originals.clone();
    for f in files.iter().filter(|f| !kept.contains_key(*f)) {
        let p = project.root.join(f);
        if let Ok(now) = std::fs::read(&p) {
            texts.insert(p, Some(now));
        }
    }
    for (f, was) in kept {
        let p = project.root.join(f);
        match was {
            Was::Text(t) => drop(texts.insert(p, Some(t.into_bytes()))),
            Was::New => drop(texts.insert(p, None)),
            Was::Unknown => drop(texts.remove(&p)),
        }
    }
    Ok((all, texts))
}

/// The project compiles as it is: what changes from here on is compared with this state.
pub fn clear(project: &Project) {
    let _ = std::fs::remove_file(path(project));
}
