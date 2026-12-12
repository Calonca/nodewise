//! What a change script did, kept after it: one record per transaction in the project's
//! `.nodewise/records/<id>.json`, written by nodewise when the script starts (as running) and again when it
//! ends, pass or fail. The records are bounded: past [`MAX_BYTES`] the oldest lose their code
//! hunks first (their summaries stay), and past [`MAX_RECORDS`] the oldest go.
//!
//! The machine-wide list of projects that have nodewise active is `$XDG_STATE_HOME/nodewise/projects.json`
//! (`~/.local/state/nodewise/projects.json`), kept by `nodewise setup` and by each change.

use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

pub const RECORD_VERSION: u32 = 1;
/// A project's records together, at most (code hunks of the oldest go first).
pub const MAX_BYTES: u64 = 24 << 20;
/// Records kept per project, at most (the oldest go).
pub const MAX_RECORDS: usize = 3000;
/// A file's diff is kept only up to this many lines; past it, its counts only.
pub const MAX_DIFF_LINES: usize = 4000;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Record {
    pub version: u32,
    /// Sortable: `<start ms since 1970>-<pid>`.
    pub id: String,
    /// Milliseconds since 1970.
    pub started: u64,
    #[serde(default)]
    pub ended: Option<u64>,
    /// The project's folder.
    pub project: String,
    pub pid: u32,
    #[serde(default)]
    pub who: Who,
    /// The script as the agent gave it (plain text or JavaScript), and its name (`change`, a file).
    pub script: String,
    #[serde(default)]
    pub script_name: String,
    #[serde(default)]
    pub ops: Vec<Op>,
    #[serde(default)]
    pub model: Model,
    #[serde(default)]
    pub files: Vec<FileChange>,
    #[serde(default)]
    pub verdict: Verdict,
    /// When `nodewise undo` took the change back (ms since 1970).
    #[serde(default)]
    pub undone: Option<u64>,
    /// What keeping this record cost the change, in milliseconds.
    #[serde(default)]
    pub record_ms: f64,
}

/// Who ran the change, as the environment says (never invented): the coding agent's session id
/// and a name (`NODEWISE_AGENT`, else the agent program's own variable).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Who {
    #[serde(default)]
    pub session: Option<String>,
    /// The program (`AI_AGENT`, as `claude-code_2-1-337_agent`).
    #[serde(default)]
    pub agent: Option<String>,
    /// The agent's own name, when one is given (`NODEWISE_AGENT`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Op {
    pub op: String,
    pub args: serde_json::Value,
    pub ms: u64,
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    /// What the operation said it did (its change line), when it changed something.
    #[serde(default)]
    pub note: Option<String>,
    /// Where its time went, in ms, in order: `[["index", 12], ["edit", 3], ["links", 40]]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<(String, f64)>,
}

/// The change to the model: nodes and links, before and after.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Model {
    #[serde(default)]
    pub nodes: Vec<NodeChange>,
    #[serde(default)]
    pub links_added: Vec<LinkRef>,
    #[serde(default)]
    pub links_removed: Vec<LinkRef>,
    /// Links among the touched nodes and their neighbours that stayed, for the drawing.
    #[serde(default)]
    pub links_kept: Vec<LinkRef>,
    /// The neighbours of the touched nodes (one step), for the drawing.
    #[serde(default)]
    pub context: Vec<NodeRef>,
    /// Shared code: the placements written, per node.
    #[serde(default)]
    pub placements: Vec<Placement>,
    /// Why the model change is not known (a change undone on error), if so.
    #[serde(default)]
    pub note: Option<String>,
    /// Where its links come from: `exact` (the language server's answer covers the files as they
    /// are, before and after), else `by name: <why, and how old the server's answer is>`.
    #[serde(default)]
    pub links: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NodeRef {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub module: String,
    #[serde(default)]
    pub file: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NodeChange {
    /// `added`, `removed`, `changed`, `renamed`, `moved`.
    pub change: String,
    pub id: String,
    pub name: String,
    pub kind: String,
    pub module: String,
    pub file: String,
    /// The type a method belongs to.
    #[serde(default)]
    pub owner: Option<String>,
    /// For a renamed or moved node: where it was.
    #[serde(default)]
    pub from: Option<NodeRef>,
    /// What changed: `body`, `signature`, `doc`, `contract`.
    #[serde(default)]
    pub what: Vec<String>,
    /// Its lines after the change (none for a removed node) and before (none for an added one).
    #[serde(default)]
    pub lines: Option<(usize, usize)>,
    #[serde(default)]
    pub lines_before: Option<(usize, usize)>,
    #[serde(default)]
    pub file_before: Option<String>,
    /// After the change: what uses it, and what it uses (ids).
    #[serde(default)]
    pub used_by: Vec<String>,
    #[serde(default)]
    pub uses: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct LinkRef {
    pub from: String,
    pub to: String,
    pub kind: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Placement {
    pub id: String,
    pub files: Vec<String>,
    /// Where the code is in each placement after the change: (file, first line, last line).
    #[serde(default)]
    pub spans: Vec<(String, usize, usize)>,
}

/// The change to one file: a line diff with three lines of context.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    /// `added`, `removed`, `changed`.
    pub status: String,
    pub added: usize,
    pub removed: usize,
    #[serde(default)]
    pub hunks: Vec<Hunk>,
    /// The hunks were dropped to keep the records small, or the file was too big to diff.
    #[serde(default)]
    pub dropped: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Hunk {
    /// First line in the old and new file (1-based).
    pub old_start: usize,
    pub new_start: usize,
    /// `[mark, text]`: mark is ` `, `+` or `-`.
    pub lines: Vec<(char, String)>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Verdict {
    /// `running`, `passed`, `failed` (a check failed: the files stay), `error` (the script
    /// stopped: nothing was written).
    pub status: String,
    /// The verdict line (`check: 12 passed (4 nodes)`), or the failure's text.
    #[serde(default)]
    pub line: String,
    #[serde(default)]
    pub message: Option<String>,
    /// The checks that ran: node, check, passed or not, ms.
    #[serde(default)]
    pub checks: Vec<CheckRun>,
    #[serde(default)]
    pub exit: i32,
    /// Where the time went: `{"seconds": 9.5, "parts": {"build checks": 7.6, ...}}`.
    #[serde(default)]
    pub time: serde_json::Value,
    /// What the verdict built (`the test program of calc_core`, `the parse check of ticker.js`), and
    /// what it ran again from a build kept for exactly these sources.
    #[serde(default)]
    pub built: Vec<String>,
    #[serde(default)]
    pub kept: Vec<String>,
    /// The nodes whose checks it ran, and how many of them kept their last results.
    #[serde(default)]
    pub nodes: Vec<String>,
    #[serde(default)]
    pub reused: usize,
    /// Notes on the code the change wrote and the project's rules (`refuse`: the change failed).
    #[serde(default)]
    pub notes: Vec<NoteRun>,
}

/// One note on written code, or one breach of a project's rule.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NoteRun {
    pub node: String,
    pub rule: String,
    pub text: String,
    #[serde(default)]
    pub refuse: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CheckRun {
    pub node: String,
    pub check: String,
    pub status: String,
    pub ms: f64,
    #[serde(default)]
    pub message: Option<String>,
}

/// One row of a list: the record without its code hunks, arguments and checks.
#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub id: String,
    pub started: u64,
    pub ended: Option<u64>,
    pub project: String,
    pub who: Who,
    pub status: String,
    pub undone: Option<u64>,
    pub line: String,
    pub ops: Vec<String>,
    pub nodes: Vec<(String, String, String, String)>,
    pub from: Vec<Option<String>>,
    pub links: (usize, usize),
    pub files: Vec<(String, usize, usize)>,
    pub running_dead: bool,
    /// The script's first line, for a change still running.
    pub script_head: String,
}

impl Record {
    pub fn summary(&self) -> Summary {
        Summary {
            id: self.id.clone(),
            started: self.started,
            ended: self.ended,
            project: self.project.clone(),
            who: self.who.clone(),
            status: self.verdict.status.clone(),
            undone: self.undone,
            line: self.verdict.line.clone(),
            ops: self.ops.iter().map(|o| o.op.clone()).collect(),
            nodes: self
                .model
                .nodes
                .iter()
                .map(|n| (n.change.clone(), n.name.clone(), n.kind.clone(), n.module.clone()))
                .collect(),
            from: self
                .model
                .nodes
                .iter()
                .map(|n| n.from.as_ref().map(|f| format!("{}|{}", f.name, f.module)))
                .collect(),
            links: (self.model.links_added.len(), self.model.links_removed.len()),
            files: self.files.iter().map(|f| (f.path.clone(), f.added, f.removed)).collect(),
            running_dead: self.verdict.status == "running" && !alive(self.pid),
            script_head: self
                .script
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .chars()
                .take(120)
                .collect(),
        }
    }
}

/// Whether a process still runs (a record left `running` by a change that was killed).
pub fn alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

pub fn records_dir(project_root: &Path) -> PathBuf {
    project_root.join(".nodewise").join("records")
}

/// Writes a record whole (a temporary file renamed over it, so a reader never sees half).
pub fn write(project_root: &Path, r: &Record) -> Result<PathBuf> {
    let dir = records_dir(project_root);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.json", r.id));
    let tmp = dir.join(format!(".{}.tmp", r.id));
    std::fs::write(&tmp, serde_json::to_vec(r)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

pub fn read(path: &Path) -> Option<Record> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// The record files of a project, oldest first (ids sort by time).
pub fn list(project_root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(records_dir(project_root))
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.extension().is_some_and(|x| x == "json")
                        && !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'))
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// Keeps the records within bounds: the oldest lose their hunks first, then past the count the
/// oldest go. Returns how many were trimmed or removed.
pub fn prune(project_root: &Path) -> usize {
    let files = list(project_root);
    let mut n = 0;
    if files.len() > MAX_RECORDS {
        for p in &files[..files.len() - MAX_RECORDS] {
            if std::fs::remove_file(p).is_ok() {
                n += 1;
            }
        }
    }
    let files = list(project_root);
    let sizes: Vec<u64> = files.iter().map(|p| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)).collect();
    let mut total: u64 = sizes.iter().sum();
    let mut i = 0;
    // The newest stay whole.
    while total > MAX_BYTES && i + 1 < files.len() {
        if let Some(mut r) = read(&files[i])
            && r.files.iter().any(|f| !f.hunks.is_empty())
        {
            for f in &mut r.files {
                f.hunks.clear();
                f.dropped = true;
            }
            if write(project_root, &r).is_ok() {
                let now = std::fs::metadata(&files[i]).map(|m| m.len()).unwrap_or(0);
                total = total.saturating_sub(sizes[i].saturating_sub(now));
                n += 1;
            }
        }
        i += 1;
    }
    n
}

/// The machine-wide list of projects with nodewise active.
pub fn projects_file() -> Option<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(state.join("nodewise").join("projects.json"))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KnownProject {
    pub root: String,
    /// The last change seen here (ms since 1970), or when it was set up.
    pub last: u64,
}

pub fn projects() -> Vec<KnownProject> {
    let Some(f) = projects_file() else { return vec![] };
    std::fs::read(&f)
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<KnownProject>>(&b).ok())
        .unwrap_or_default()
}

/// Puts a project on the machine-wide list (or updates its time). Written only when it changes,
/// as a whole file renamed into place.
/// How long a project whose folder is gone stays on the machine's list.
pub const GONE_AFTER_MS: u64 = 24 * 3600 * 1000;

pub fn note_project(root: &Path, at: u64) -> Result<()> {
    let Some(f) = projects_file() else { return Ok(()) };
    let root = root.to_string_lossy().to_string();
    let mut all = projects();
    // A folder gone from the disk (its records gone with it) leaves the list a day after its
    // last change; the page shows none of it meanwhile.
    all.retain(|p| {
        Path::new(&p.root).join("nodewise.toml").is_file()
            || p.root == root
            || at.saturating_sub(p.last) < GONE_AFTER_MS
    });
    match all.iter_mut().find(|p| p.root == root) {
        // A time a minute old is near enough: most changes write nothing here.
        Some(p) if at.saturating_sub(p.last) < 60_000 => return Ok(()),
        Some(p) => p.last = at,
        None => all.push(KnownProject { root, last: at }),
    }
    if let Some(d) = f.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = f.with_extension(format!("json.{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(&all)?)?;
    std::fs::rename(&tmp, &f)?;
    Ok(())
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_written_record_reads_back() {
        let dir = std::env::temp_dir().join(format!("nodewise-view-rec-{}", std::process::id()));
        let mut r = Record {
            version: RECORD_VERSION,
            id: "1-1".into(),
            started: 1,
            project: dir.to_string_lossy().into(),
            ..Default::default()
        };
        r.files.push(FileChange {
            path: "a.rs".into(),
            status: "changed".into(),
            added: 1,
            removed: 1,
            hunks: crate::diff::hunks("a\nb", "a\nc", 3),
            dropped: false,
        });
        r.model.nodes.push(NodeChange { change: "added".into(), lines: Some((1, 2)), ..Default::default() });
        let p = write(&dir, &r).unwrap();
        let back = read(&p).expect("reads back");
        assert_eq!(back.files[0].hunks, r.files[0].hunks);
        if let Ok(f) = std::env::var("NODEWISE_VIEW_READ") {
            let bytes = std::fs::read(&f).unwrap();
            serde_json::from_slice::<Record>(&bytes).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
