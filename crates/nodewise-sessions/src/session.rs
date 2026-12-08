//! Where Claude Code keeps sessions, and one session read with all its subagents.
//!
//! Layout under the projects folder (default `~/.claude/projects`):
//! - `<project folder>/<session id>.jsonl`: the main session.
//! - `<project folder>/<session id>/subagents/agent-<agent id>.jsonl`: a subagent (Agent tool,
//!   forked skill, or an agent's own agent), with `agent-<agent id>.meta.json` beside it naming
//!   the spawning call (`toolUseId`), the type and the description.
//! - `<project folder>/<session id>/subagents/workflows/<run id>/agent-<agent id>.jsonl`: the
//!   agents of a Workflow run; the run id comes back in the Workflow call's result.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use crate::Tokens;
use crate::parse::Transcript;
use crate::stats::{Counted, Seen, Stats, Task, count_after};

/// The default projects folder: `$HOME/.claude/projects`.
pub fn default_projects_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude").join("projects"))
}

/// The folder name Claude Code uses for a project: its absolute path with every character
/// that is not a letter or a digit (`/`, `.`, `_`, ...) replaced by `-`.
pub fn folder_name(project_path: &Path) -> String {
    project_path.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// The project folder of a project path: tried as given and with links resolved (a home folder
/// may be reached through a link), the first that exists.
pub fn project_folder(projects_dir: &Path, project_path: &Path) -> Option<PathBuf> {
    let abs = std::path::absolute(project_path).ok()?;
    let mut candidates = vec![abs.clone()];
    // Resolve links in the longest part that still exists (the project may be gone).
    for anc in abs.ancestors() {
        if let Ok(c) = fs::canonicalize(anc) {
            candidates.push(c.join(abs.strip_prefix(anc).unwrap_or(Path::new(""))));
            break;
        }
    }
    if let Some(d) = candidates.iter().map(|p| projects_dir.join(folder_name(p))).find(|d| d.is_dir()) {
        return Some(d);
    }
    // The same folder mounted at two places (`/home` and `/var/home`): one folder whose name
    // ends with this path's name.
    let name = folder_name(&abs);
    let mut found = project_folders(projects_dir)
        .into_iter()
        .filter(|d| d.file_name().is_some_and(|n| n.to_string_lossy().ends_with(&name)));
    match (found.next(), found.next()) {
        (Some(d), None) => Some(d),
        _ => None,
    }
}

/// The main session files in a project folder.
pub fn sessions_in(folder: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl") && p.is_file())
        .collect();
    out.sort();
    out
}

/// The project folders under the projects folder.
pub fn project_folders(projects_dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(projects_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    out.sort();
    out
}

/// A session given by path, by id, or by the start of its id, searched in every project folder.
pub fn find_session(projects_dir: &Path, which: &str) -> Result<PathBuf, String> {
    let p = Path::new(which);
    if p.is_file() {
        return Ok(p.to_path_buf());
    }
    let mut found = Vec::new();
    for folder in project_folders(projects_dir) {
        for s in sessions_in(&folder) {
            if s.file_stem().is_some_and(|n| n.to_string_lossy().starts_with(which)) {
                found.push(s);
            }
        }
    }
    match found.len() {
        0 => Err(format!("no session `{which}` under {}", projects_dir.display())),
        1 => Ok(found.remove(0)),
        n => Err(format!("{n} sessions start with `{which}`; give more of the id")),
    }
}

/// One file counted: the main session or a subagent.
#[derive(Debug, Clone, Serialize)]
pub struct Part {
    /// `main`, or the agent id.
    pub id: String,
    pub path: PathBuf,
    /// For an agent: its type and description (from the meta file), or the workflow run.
    pub kind: String,
    pub description: String,
    /// The tool call that started it, and where that call is: `main` or an agent id, and the task.
    pub parent_call: Option<String>,
    pub parent: Option<String>,
    pub parent_task: Option<usize>,
    /// 0 for the main session, 1 for its agents, 2 for their agents.
    pub depth: usize,
    pub total: Stats,
    pub tasks: Vec<Task>,
    /// Lines that did not parse (a file being written).
    pub bad_lines: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Session {
    pub id: String,
    pub project_folder: String,
    pub main: Part,
    /// Subagents, ordered by start time.
    pub agents: Vec<Part>,
    pub total_main: Stats,
    pub total_with_agents: Stats,
    /// Claude Code's own totals from the last `cost-state` row of the main file, per model.
    pub claude_code_totals: Option<std::collections::BTreeMap<String, Tokens>>,
}

struct Read {
    transcript: Transcript,
    counted: Counted,
}

fn read_file(path: &Path, seen: &mut Seen) -> std::io::Result<Read> {
    let text = fs::read_to_string(path)?;
    let transcript = Transcript::parse(&text);
    let counted = count_after(&transcript, seen);
    Ok(Read { transcript, counted })
}

fn agent_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            agent_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "jsonl")
            && p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("agent-"))
        {
            out.push(p);
        }
    }
}

/// Reads a main session file and every subagent file stored with it.
pub fn read_session(path: &Path) -> std::io::Result<Session> {
    let id = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let project_folder = path
        .parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut seen = Seen::default();
    let main_read = read_file(path, &mut seen)?;

    let mut files = Vec::new();
    if let Some(dir) = path.parent() {
        agent_files(&dir.join(&id).join("subagents"), &mut files);
    }
    let meta_of = |f: &Path| -> Value {
        fs::read_to_string(f.with_extension("meta.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Value::Null)
    };
    // Parents before their agents, so that copies of a parent's calls are counted once.
    let mut files: Vec<(u64, PathBuf, Value)> = files
        .into_iter()
        .map(|f| {
            let meta = meta_of(&f);
            (meta.get("spawnDepth").and_then(Value::as_u64).unwrap_or(1), f, meta)
        })
        .collect();
    files.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));

    struct Agent {
        id: String,
        path: PathBuf,
        meta: Value,
        run_id: Option<String>,
        read: Read,
    }
    let mut agents = Vec::new();
    for (_, f, meta) in files {
        let stem = f.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let agent_id = stem.trim_start_matches("agent-").to_string();
        let run_id = f
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| n.starts_with("wf_"));
        let read = read_file(&f, &mut seen)?;
        agents.push(Agent { id: agent_id, path: f, meta, run_id, read });
    }

    // Who made each call (file id, task index), and which call started each agent or run.
    let mut call_owner: HashMap<String, (String, usize)> = HashMap::new();
    let mut spawn_links: HashMap<String, String> = HashMap::new();
    let mut note = |owner: &str, r: &Read| {
        for t in &r.counted.tasks {
            for c in &t.call_ids {
                call_owner.insert(c.clone(), (owner.to_string(), t.index));
            }
        }
        for (k, v) in &r.transcript.spawn_links {
            spawn_links.entry(k.clone()).or_insert_with(|| v.clone());
        }
    };
    note("main", &main_read);
    for a in &agents {
        note(&a.id, &a.read);
    }

    let mut parts: Vec<Part> = agents
        .into_iter()
        .map(|a| {
            let meta_str = |k: &str| a.meta.get(k).and_then(Value::as_str).map(str::to_string);
            let parent_call = meta_str("toolUseId")
                .or_else(|| spawn_links.get(&a.id).cloned())
                .or_else(|| a.run_id.as_ref().and_then(|r| spawn_links.get(r).cloned()));
            let owner = parent_call.as_ref().and_then(|c| call_owner.get(c));
            let mut kind = meta_str("agentType").unwrap_or_else(|| "agent".into());
            if let Some(r) = &a.run_id {
                kind = format!("{kind} in workflow {r}");
            }
            Part {
                id: a.id,
                path: a.path,
                kind,
                description: meta_str("description").unwrap_or_default(),
                parent_call,
                parent: owner.map(|o| o.0.clone()).or_else(|| meta_str("parentAgentId")),
                parent_task: owner.map(|o| o.1),
                depth: 1,
                total: a.read.counted.total,
                tasks: a.read.counted.tasks,
                bad_lines: a.read.transcript.bad_lines,
            }
        })
        .collect();
    // Depth: follow the parents.
    let parent_of: HashMap<String, Option<String>> =
        parts.iter().map(|p| (p.id.clone(), p.parent.clone())).collect();
    for p in &mut parts {
        let mut depth = 1;
        let mut cur = p.parent.clone();
        while let Some(c) = cur.filter(|c| c != "main") {
            depth += 1;
            cur = parent_of.get(&c).cloned().flatten();
            if depth > 10 {
                break;
            }
        }
        p.depth = depth;
    }
    parts.sort_by_key(|p| p.total.start_ms);

    let main = Part {
        id: "main".into(),
        path: path.to_path_buf(),
        kind: "session".into(),
        description: String::new(),
        parent_call: None,
        parent: None,
        parent_task: None,
        depth: 0,
        total: main_read.counted.total,
        tasks: main_read.counted.tasks,
        bad_lines: main_read.transcript.bad_lines,
    };
    let total_main = main.total.clone();
    let mut total_with_agents = main.total.clone();
    for p in &parts {
        total_with_agents.add(&p.total);
    }
    total_with_agents.repeats.clear();
    Ok(Session {
        id,
        project_folder,
        main,
        agents: parts,
        total_main,
        total_with_agents,
        claude_code_totals: main_read.transcript.cost_state,
    })
}
