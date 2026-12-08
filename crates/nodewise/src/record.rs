//! What a change script says when it ends, and the marker that tells reads a change is running.
//!
//! A script that calls an operation that changes something marks the project (`.nodewise/` holds
//! the running process's id) until the process ends, so reads in other processes write nothing
//! beside it. Its verdict is printed as one value. The full record of each change (its operations,
//! the change to the model and the code, where the time went), kept for the web viewer, comes with
//! the viewer crate; until then the hooks it needs are here and keep nothing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use nodewise_core::config::Project;

/// The operations that only read: a script of these alone is no transaction.
const READS: &[&str] = &["find", "node", "show", "callers", "callees", "shape", "nodes", "grep", "links", "check", "debug", "time", "isolate", "view"];

/// Whether an operation only reads.
pub fn is_read(op: &str) -> bool {
    READS.contains(&op)
}

/// The project a running script changes, when it marked it.
static LIVE: Mutex<Option<PathBuf>> = Mutex::new(None);

fn live() -> std::sync::MutexGuard<'static, Option<PathBuf>> {
    LIVE.lock().unwrap_or_else(|e| e.into_inner())
}

/// A verdict: its line (`check: 12 passed (4 nodes)`) and, when it failed, the failure's text.
#[derive(Debug, Clone, Default)]
pub struct Verdict {
    pub line: String,
    pub message: Option<String>,
}

/// The script's text as the agent wrote it (kept by the change's record).
pub fn given(_text: &str) {}

/// A script starts: the project is marked as changing.
pub fn begin(project: &Project, _src: &str, _name: &str) {
    *live() = Some(project.root.clone());
    // Reads in other processes see a change running and write nothing beside it.
    let _ = std::fs::create_dir_all(project.state_dir());
    let _ = std::fs::write(crate::index::change_marker(project), std::process::id().to_string());
}

/// Before an operation runs. Returns the count of changes so far, for [`after_op`].
pub fn before_op(cx: &crate::api::Ctx, _name: &str) -> usize {
    cx.changes.borrow().len()
}

/// After an operation: its result (kept by the change's record).
pub fn after_op(_cx: &crate::api::Ctx, _name: &str, _args: &serde_json::Value, _ms: u64, _error: Option<String>, _changes_before: usize) {}

/// The script stopped on an error and its files are about to be put back (kept by the change's record).
pub fn attempted(_files: &BTreeMap<PathBuf, Option<Vec<u8>>>) {}

/// The script's files are kept (kept by the change's record).
pub fn committed(_files: &BTreeMap<PathBuf, Option<Vec<u8>>>) {}

/// A verdict line with nothing more to it.
pub fn verdict_line(_status: &str, line: &str) -> Verdict {
    Verdict { line: line.into(), message: None }
}

/// The verdict of a change, one value: printed (its message when it has one, else its line).
pub fn say(v: Verdict) {
    let text = v.message.unwrap_or(v.line);
    println!("{}", text.trim_end());
}

/// More notes for the verdict (kept by the change's record).
pub fn more_notes(_notes: &[crate::notes::Note]) {}

/// The notes said on the code a change wrote (kept by the change's record).
pub fn notes(_notes: &[crate::notes::Note]) {}

/// The process ends: the change is over, and reads may write again. Done once.
pub fn finish(_exit: i32, _error: Option<&str>) {
    let Some(root) = live().take() else { return };
    if let Ok(p) = Project::find(Some(&root))
        && std::fs::read_to_string(crate::index::change_marker(&p)).is_ok_and(|t| t.trim() == std::process::id().to_string())
    {
        let _ = std::fs::remove_file(crate::index::change_marker(&p));
    }
}

/// `nodewise undo` took the last change back (kept by the change's record).
pub fn mark_undone(_project: &Project) {}

/// `nodewise setup` made a project (kept on the machine's list of projects for the viewer).
pub fn note_project(_root: &Path) {}
