//! `nodewise sessions ...`: the coding agent's saved sessions, counted.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use clap::Subcommand;
use nodewise_sessions::session::{
    default_projects_dir, find_session, project_folder, project_folders, sessions_in,
};
use nodewise_sessions::{Part, Session, Stats, read_session};

#[derive(Subcommand)]
pub enum SessionsCmd {
    /// The sessions of a project, oldest first.
    List {
        /// The projects folder. Default: $HOME/.claude/projects.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// The project, by its path (the folder Claude Code ran in). Default: the current folder.
        #[arg(long = "for", value_name = "PATH")]
        for_path: Option<PathBuf>,
        /// Every project.
        #[arg(long, conflicts_with = "for_path")]
        all: bool,
    },
    /// One session with its subagents: calls, failures, repeated work, tokens, time.
    Show {
        /// A session id (or the start of one), or the path of its .jsonl file.
        session: String,
        /// The projects folder. Default: $HOME/.claude/projects.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// One row per task (a user prompt to the next) and the tool calls of each.
        #[arg(long)]
        tasks: bool,
    },
}

fn projects_dir(dir: &Option<PathBuf>) -> Result<PathBuf> {
    match dir {
        Some(d) => Ok(d.clone()),
        None => default_projects_dir().ok_or_else(|| anyhow!("HOME is not set: give --dir")),
    }
}

pub fn run(cmd: &SessionsCmd, json: bool) -> Result<()> {
    match cmd {
        SessionsCmd::List { dir, for_path, all } => {
            list(&projects_dir(dir)?, for_path.as_deref(), *all, json)
        }
        SessionsCmd::Show { session, dir, tasks } => {
            let path = find_session(&projects_dir(dir)?, session).map_err(|e| anyhow!(e))?;
            let s = read_session(&path).with_context(|| format!("reading {}", path.display()))?;
            let reads = source_reads(&s);
            if json {
                let mut v = serde_json::to_value(&s)?;
                v["source_reads"] = serde_json::to_value(&reads)?;
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                show(&s, *tasks);
                show_reads(&reads);
            }
            Ok(())
        }
    }
}

fn list(projects: &Path, for_path: Option<&Path>, all: bool, json: bool) -> Result<()> {
    let folders = if all {
        project_folders(projects)
    } else {
        let p = match for_path {
            Some(p) => p.to_path_buf(),
            None => std::env::current_dir()?,
        };
        vec![project_folder(projects, &p).ok_or_else(|| {
            anyhow!("no sessions for {} under {} (try --all)", p.display(), projects.display())
        })?]
    };
    let mut rows = Vec::new();
    for f in &folders {
        for s in sessions_in(f) {
            match read_session(&s) {
                Ok(s) => rows.push(s),
                Err(e) => eprintln!("skipped {}: {e}", s.display()),
            }
        }
    }
    rows.sort_by_key(|s| s.total_with_agents.start_ms);
    if json {
        let out: Vec<_> = rows
            .iter()
            .map(|s| {
                serde_json::json!({
                    "id": s.id, "project_folder": s.project_folder, "path": s.main.path,
                    "tasks": s.main.tasks.len(), "agents": s.agents.len(),
                    "first_prompt": s.main.tasks.iter().map(|t| t.prompt.as_str()).find(|p| !p.is_empty()),
                    "total_main": s.total_main, "total_with_agents": s.total_with_agents,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    println!(
        "{:<8}  {:<16}  {:>5}  {:>6}  {:>5}  {:>6}  {:>6}  {:>9}  {:>7}  first prompt",
        "session", "started", "tasks", "agents", "calls", "failed", "repeat", "output", "active"
    );
    for s in &rows {
        let t = &s.total_with_agents;
        let prompt = s.main.tasks.iter().map(|t| t.prompt.as_str()).find(|p| !p.is_empty()).unwrap_or("");
        println!(
            "{:<8}  {:<16}  {:>5}  {:>6}  {:>5}  {:>6}  {:>6}  {:>9}  {:>7}  {}",
            short(&s.id),
            t.start_ms.map(date).unwrap_or_default(),
            s.main.tasks.len(),
            s.agents.len(),
            t.calls,
            t.failed,
            t.repeated,
            num(t.tokens.output),
            dur(t.active_ms),
            cut(prompt, 50),
        );
    }
    if all {
        println!("{} sessions in {} project folders", rows.len(), folders.len());
    } else {
        println!("{} sessions in {}", rows.len(), folders[0].display());
    }
    Ok(())
}

fn header() {
    println!(
        "{:<34} {:>5} {:>6} {:>6} {:>8} {:>9} {:>10} {:>12} {:>8} {:>8}",
        "", "calls", "failed", "repeat", "input", "output", "cache-w", "cache-r", "wall", "active"
    );
}

fn row(label: &str, s: &Stats) {
    println!(
        "{:<34} {:>5} {:>6} {:>6} {:>8} {:>9} {:>10} {:>12} {:>8} {:>8}",
        cut(label, 34),
        s.calls,
        s.failed,
        s.repeated,
        num(s.tokens.input),
        num(s.tokens.output),
        num(s.tokens.cache_write),
        num(s.tokens.cache_read),
        dur(s.wall_ms),
        dur(s.active_ms),
    );
}

fn tools_line(indent: &str, s: &Stats) {
    if s.by_tool.is_empty() {
        return;
    }
    let mut tools: Vec<_> = s.by_tool.iter().collect();
    tools.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let list: Vec<String> = tools
        .iter()
        .map(|(k, v)| match s.failed_by_tool.get(*k) {
            Some(f) => format!("{k} {v} ({f} failed)"),
            None => format!("{k} {v}"),
        })
        .collect();
    println!("{indent}{}", list.join(", "));
}

fn agent_label(a: &Part) -> String {
    format!("{}agent {}", "  ".repeat(a.depth), short(&a.id))
}

fn agent_note(a: &Part) -> String {
    let from = match (&a.parent, a.parent_task) {
        (Some(p), Some(t)) if p == "main" => format!("from task {t}"),
        (Some(p), Some(t)) => format!("from agent {} task {t}", short(p)),
        (Some(p), None) => format!("from {}", short(p)),
        _ => "parent not found".into(),
    };
    let call = a.parent_call.as_deref().map(|c| format!(", call {c}")).unwrap_or_default();
    format!("{}: {} ({from}{call})", a.kind, cut(&a.description, 60))
}

fn show(s: &Session, tasks: bool) {
    let start = s.total_with_agents.start_ms.map(date).unwrap_or_default();
    println!("session {}  {}  started {start}", s.id, s.project_folder);
    println!("  {}", s.main.path.display());
    println!();
    header();
    if tasks {
        for t in &s.main.tasks {
            let label =
                if t.index == 0 { "before the first prompt".into() } else { format!("task {}", t.index) };
            row(&label, &t.stats);
            if !t.prompt.is_empty() {
                println!("    > {}", cut(&t.prompt, 100));
            }
            tools_line("    ", &t.stats);
            for a in s
                .agents
                .iter()
                .filter(|a| a.parent.as_deref() == Some("main") && a.parent_task == Some(t.index))
            {
                agent_rows(s, a);
            }
        }
        for a in s.agents.iter().filter(|a| a.parent.as_deref() != Some("main") && a.depth == 1) {
            agent_rows(s, a);
        }
    } else {
        row("main session", &s.main.total);
        tools_line("    ", &s.main.total);
        for a in &s.agents {
            row(&agent_label(a), &a.total);
            println!("    {}", agent_note(a));
        }
    }
    println!();
    row("total, main session alone", &s.total_main);
    row(&format!("total, with {} agents", s.agents.len()), &s.total_with_agents);
    tools_line("    ", &s.total_with_agents);

    let mut repeats: Vec<(String, &nodewise_sessions::Repeat)> =
        s.main.total.repeats.iter().map(|r| ("main".to_string(), r)).collect();
    for a in &s.agents {
        repeats.extend(a.total.repeats.iter().map(|r| (short(&a.id).to_string(), r)));
    }
    if !repeats.is_empty() {
        repeats.sort_by_key(|r| std::cmp::Reverse(r.1.times));
        println!();
        println!("repeated work (times done, where):");
        for (who, r) in repeats.iter().take(15) {
            println!("  {:>3}x {:<8} {:<5} {}", r.times, cut(who, 8), r.tool, tail(&r.what, 90));
        }
        if repeats.len() > 15 {
            println!("  ... {} more (--json has all)", repeats.len() - 15);
        }
    }
    if let Some(cc) = &s.claude_code_totals {
        let mut t = nodewise_sessions::Tokens::default();
        for v in cc.values() {
            t.add(v);
        }
        println!();
        println!(
            "Claude Code's own totals (cost-state, all models): input {}, output {}, cache-w {}, cache-r {}",
            num(t.input),
            num(t.output),
            num(t.cache_write),
            num(t.cache_read)
        );
    }
    let bad: usize = s.main.bad_lines + s.agents.iter().map(|a| a.bad_lines).sum::<usize>();
    if bad > 0 {
        println!("{bad} lines did not parse (a file still being written?)");
    }
}

fn agent_rows(s: &Session, a: &Part) {
    row(&agent_label(a), &a.total);
    println!("    {}", agent_note(a));
    tools_line("    ", &a.total);
    for c in s.agents.iter().filter(|c| c.parent.as_deref() == Some(a.id.as_str())) {
        agent_rows(s, c);
    }
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max - 1).collect::<String>())
    }
}

/// The end of `s`, for paths whose end tells them apart.
fn tail(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max { s.to_string() } else { format!("…{}", s.chars().skip(n - max + 1).collect::<String>()) }
}

fn num(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn dur(ms: i64) -> String {
    let s = ms / 1000;
    if s >= 3600 {
        format!("{}h{:02}m", s / 3600, s % 3600 / 60)
    } else {
        format!("{}m{:02}s", s / 60, s % 60)
    }
}

/// UTC date and time, `YYYY-MM-DD HH:MM`.
fn date(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000) / 60_000;
    // Civil from days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", rem / 60, rem % 60)
}

/// One call that read a source file of a nodewise project directly, not through nodewise.
#[derive(serde::Serialize)]
pub struct SourceRead {
    pub who: String,
    pub tool: String,
    pub files: Vec<String>,
    pub what: String,
}

/// The calls of the session and its agents that read source files kept by nodewise (any project with a
/// `nodewise.toml`, on or off) with the Read or Grep tool or a shell command.
fn source_reads(s: &Session) -> Vec<SourceRead> {
    let mut out = vec![];
    let parts = std::iter::once(("main".to_string(), &s.main.path))
        .chain(s.agents.iter().map(|a| (short(&a.id).to_string(), &a.path)));
    for (who, path) in parts {
        let Ok(text) = std::fs::read_to_string(path) else { continue };
        let t = nodewise_sessions::parse::Transcript::parse(&text);
        let mut seen = std::collections::HashSet::new();
        for e in &t.events {
            let nodewise_sessions::parse::Event::ToolUse { call, .. } = e else { continue };
            if !seen.insert(call.id.clone()) {
                continue;
            }
            let cwd = if call.cwd.is_empty() { PathBuf::from("/") } else { PathBuf::from(&call.cwd) };
            let files = crate::hook::source_reads(&call.name, &call.input, &cwd, true);
            if !files.is_empty() {
                out.push(SourceRead {
                    who: who.clone(),
                    tool: call.name.clone(),
                    files: files.iter().map(|f| f.display().to_string()).collect(),
                    what: call.summary.clone(),
                });
            }
        }
    }
    out
}

fn show_reads(reads: &[SourceRead]) {
    println!();
    if reads.is_empty() {
        println!("source reads: 0 (no call read a source file of a nodewise project directly)");
        return;
    }
    let mut files: Vec<&str> = reads.iter().flat_map(|r| r.files.iter().map(String::as_str)).collect();
    files.sort();
    files.dedup();
    println!(
        "source reads: {} calls read source files of a nodewise project directly, {} files:",
        reads.len(),
        files.len()
    );
    for r in reads.iter().take(20) {
        println!("  {:<8} {:<5} {}", cut(&r.who, 8), r.tool, tail(&r.what, 90));
    }
    if reads.len() > 20 {
        println!("  ... {} more (--json has all)", reads.len() - 20);
    }
    println!("  files: {}", files.iter().take(30).copied().collect::<Vec<_>>().join(", "));
}
