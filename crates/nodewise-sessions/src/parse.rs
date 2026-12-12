//! Reading one session file (JSONL) into a flat list of events.
//!
//! Only rows of type `assistant` (tool calls, usage) and `user` (tool results, prompts) count.
//! Other rows are ignored; some of them (`api-request-blob`) repeat whole messages, tool calls
//! included, and would count them twice.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;

use crate::Tokens;

/// One tool call made by the model.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// A short description of the input: the command, the file path, the description.
    pub summary: String,
    /// The whole input, and the folder the call ran in (for questions such as "which files did
    /// it read").
    #[serde(skip)]
    pub input: Value,
    #[serde(skip)]
    pub cwd: String,
}

/// What a call does, to find the same work done again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Work {
    /// Reading a file: the path and the range. The same key again is a repeat, unless the file
    /// was written in between.
    Read { path: String, key: String, what: String },
    /// A command or another call where the same input again is a repeat.
    Same { key: String, what: String },
    /// Writing a file: earlier reads of it no longer count as seen.
    Write { path: String },
}

#[derive(Debug, Clone)]
pub enum Event {
    /// Any row with a timestamp, in milliseconds since 1970.
    Time(i64),
    /// A real user prompt: starts a task.
    Prompt(String),
    ToolUse {
        call: ToolCall,
        work: Option<Work>,
    },
    ToolResult {
        tool_use_id: String,
        is_error: bool,
    },
    /// The usage of one API message; the same message id repeats over several rows.
    Usage {
        message_id: String,
        model: String,
        tokens: Tokens,
    },
}

/// A session file read into events, in file order.
#[derive(Debug, Clone, Default)]
pub struct Transcript {
    pub events: Vec<Event>,
    /// From tool results: a spawned agent id or workflow run id -> the tool call that spawned it.
    pub spawn_links: HashMap<String, String>,
    /// The last `cost-state` row: Claude Code's own totals per model.
    pub cost_state: Option<BTreeMap<String, Tokens>>,
    /// Lines that are not JSON (a file still being written ends mid-line).
    pub bad_lines: usize,
}

impl Transcript {
    pub fn parse(text: &str) -> Transcript {
        let mut t = Transcript::default();
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(row) => t.read_row(&row),
                Err(_) => t.bad_lines += 1,
            }
        }
        t
    }

    fn read_row(&mut self, row: &Value) {
        match row.get("type").and_then(Value::as_str) {
            Some("assistant") => self.read_assistant(row),
            Some("user") => self.read_user(row),
            Some("cost-state") => self.cost_state = Some(read_cost_state(row)),
            _ => {}
        }
        // After the row's content, so that a prompt's own time belongs to the task it starts.
        if let Some(ms) = row.get("timestamp").and_then(Value::as_str).and_then(parse_time) {
            self.events.push(Event::Time(ms));
        }
    }

    fn read_assistant(&mut self, row: &Value) {
        let Some(msg) = row.get("message") else { return };
        if let (Some(id), Some(usage)) = (msg.get("id").and_then(Value::as_str), msg.get("usage")) {
            let n = |k: &str| usage.get(k).and_then(Value::as_u64).unwrap_or(0);
            self.events.push(Event::Usage {
                message_id: id.to_string(),
                model: msg.get("model").and_then(Value::as_str).unwrap_or("?").to_string(),
                tokens: Tokens {
                    input: n("input_tokens"),
                    output: n("output_tokens"),
                    cache_write: n("cache_creation_input_tokens"),
                    cache_read: n("cache_read_input_tokens"),
                },
            });
        }
        for block in blocks(msg) {
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let id = str_of(block, "id");
            let name = str_of(block, "name");
            let input = block.get("input").cloned().unwrap_or(Value::Null);
            let cwd = str_of(row, "cwd");
            let call = ToolCall {
                id,
                summary: summarize(&name, &input),
                name: name.clone(),
                input: input.clone(),
                cwd,
            };
            let work = work_of(&name, &input);
            self.events.push(Event::ToolUse { call, work });
        }
    }

    fn read_user(&mut self, row: &Value) {
        let Some(msg) = row.get("message") else { return };
        let mut spawned_by = None;
        for block in blocks(msg) {
            if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                let tool_use_id = str_of(block, "tool_use_id");
                let is_error = block.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                spawned_by = Some(tool_use_id.clone());
                self.events.push(Event::ToolResult { tool_use_id, is_error });
            }
        }
        // The result of an Agent, forked skill or Workflow call names what it started.
        if let (Some(tool_use_id), Some(result)) = (spawned_by, row.get("toolUseResult")) {
            for k in ["agentId", "runId"] {
                if let Some(id) = result.get(k).and_then(Value::as_str) {
                    self.spawn_links.entry(id.to_string()).or_insert_with(|| tool_use_id.clone());
                }
            }
        }
        if let Some(text) = real_prompt(row, msg) {
            self.events.push(Event::Prompt(text));
        }
    }
}

fn blocks(msg: &Value) -> &[Value] {
    msg.get("content").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

fn str_of(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or_default().to_string()
}

/// Text the user typed (or queued, or a slash command), as opposed to tool results, meta rows
/// (skill bodies, reminders), compaction summaries, task notifications and command output.
fn real_prompt(row: &Value, msg: &Value) -> Option<String> {
    let flag = |k: &str| row.get(k).and_then(Value::as_bool).unwrap_or(false);
    if flag("isMeta") || flag("isCompactSummary") {
        return None;
    }
    if row.pointer("/origin/kind").and_then(Value::as_str).is_some_and(|k| k != "human") {
        return None;
    }
    let text = match msg.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => {
            if blocks.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")) {
                return None;
            }
            blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        }
        _ => return None,
    };
    let trimmed = text.trim_start();
    const NOT_PROMPTS: [&str; 6] = [
        "<task-notification>",
        "<local-command-stdout>",
        "<local-command-stderr>",
        "<local-command-caveat>",
        "<system-reminder>",
        "[Request interrupted",
    ];
    if trimmed.is_empty() || NOT_PROMPTS.iter().any(|p| trimmed.starts_with(p)) {
        return None;
    }
    Some(text)
}

fn read_cost_state(row: &Value) -> BTreeMap<String, Tokens> {
    let mut out = BTreeMap::new();
    if let Some(models) = row.get("modelUsage").and_then(Value::as_object) {
        for (model, u) in models {
            let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
            out.insert(
                model.clone(),
                Tokens {
                    input: n("inputTokens"),
                    output: n("outputTokens"),
                    cache_write: n("cacheCreationInputTokens"),
                    cache_read: n("cacheReadInputTokens"),
                },
            );
        }
    }
    out
}

fn input_str<'a>(input: &'a Value, k: &str) -> &'a str {
    input.get(k).and_then(Value::as_str).unwrap_or_default()
}

fn file_path(input: &Value) -> &str {
    let p = input_str(input, "file_path");
    if p.is_empty() { input_str(input, "notebook_path") } else { p }
}

fn summarize(name: &str, input: &Value) -> String {
    let s = match name {
        "Bash" => input_str(input, "command"),
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => file_path(input),
        "Grep" | "Glob" => input_str(input, "pattern"),
        "Agent" | "Task" => input_str(input, "description"),
        "Skill" => input_str(input, "skill"),
        _ => "",
    };
    one_line(s, 100)
}

/// The first line of `s`, cut to `max` characters.
pub fn one_line(s: &str, max: usize) -> String {
    let first = s.trim().lines().next().unwrap_or_default();
    let more = s.trim().lines().nth(1).is_some();
    if first.chars().count() > max {
        format!("{}…", first.chars().take(max).collect::<String>())
    } else if more {
        format!("{first} …")
    } else {
        first.to_string()
    }
}

fn work_of(name: &str, input: &Value) -> Option<Work> {
    let num = |k: &str| input.get(k).filter(|v| !v.is_null()).map(|v| v.to_string());
    Some(match name {
        "Read" => {
            let path = file_path(input).to_string();
            let (off, lim) = (num("offset"), num("limit"));
            let mut what = path.clone();
            if off.is_some() || lim.is_some() {
                what.push_str(&format!(
                    " (offset {}, limit {})",
                    off.as_deref().unwrap_or("-"),
                    lim.as_deref().unwrap_or("-")
                ));
            }
            Work::Read { path, key: format!("Read {what}"), what }
        }
        "Bash" => {
            let cmd = input_str(input, "command");
            Work::Same { key: format!("Bash {cmd}"), what: one_line(cmd, 100) }
        }
        "Grep" | "Glob" => {
            let key = format!("{name} {input}");
            Work::Same { key, what: format!("{name} {}", one_line(input_str(input, "pattern"), 80)) }
        }
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => Work::Write { path: file_path(input).to_string() },
        _ => return None,
    })
}

// contract parse_time
//   example parse_time("not a time") = none
//   example parse_time("2000-03-01T01:00:00+01:00") = 951868800000
//   example parse_time("2000-03-01T00:00:00.000Z") = 951868800000
//   example parse_time("1970-01-01T00:00:01.5Z") = 1500
//   example parse_time("1970-01-01T00:00:00Z") = 0
/// An RFC 3339 time (`2026-01-02T03:04:05.678Z` or with `+01:00`) as milliseconds since 1970.
pub fn parse_time(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut i = 19;
    let mut ms = 0;
    if b.get(i) == Some(&b'.') {
        let start = i + 1;
        i = start;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let frac = s.get(start..i)?;
        let first3: String = frac.chars().chain("000".chars()).take(3).collect();
        ms = first3.parse::<i64>().ok()?;
    }
    let offset_min = match b.get(i)? {
        b'Z' | b'z' => 0,
        c @ (b'+' | b'-') => {
            let sign = if *c == b'+' { 1 } else { -1 };
            sign * (num(i + 1..i + 3)? * 60 + num(i + 4..i + 6)?)
        }
        _ => return None,
    };
    // Days from civil (Howard Hinnant's algorithm).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(((days * 24 + h) * 60 + mi - offset_min) * 60_000 + sec * 1000 + ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("1970-01-01T00:00:01.5Z"), Some(1500));
        assert_eq!(parse_time("2000-03-01T00:00:00.000Z"), Some(951_868_800_000));
        assert_eq!(parse_time("2000-03-01T01:00:00+01:00"), Some(951_868_800_000));
        assert_eq!(parse_time("not a time"), None);
    }

    #[test]
    fn calls_results_usage_and_prompts() {
        let text = r#"
{"type":"user","timestamp":"2026-01-01T10:00:00Z","message":{"role":"user","content":"build it"}}
{"type":"assistant","timestamp":"2026-01-01T10:00:01Z","message":{"id":"m1","model":"x","usage":{"input_tokens":3,"output_tokens":10,"cache_creation_input_tokens":100,"cache_read_input_tokens":1000},"content":[{"type":"text","text":"ok"}]}}
{"type":"assistant","timestamp":"2026-01-01T10:00:02Z","message":{"id":"m1","model":"x","usage":{"input_tokens":3,"output_tokens":10,"cache_creation_input_tokens":100,"cache_read_input_tokens":1000},"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}
{"type":"api-request-blob","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}
{"type":"user","timestamp":"2026-01-01T10:00:03Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":"no"}]}}
{"type":"user","isMeta":true,"message":{"role":"user","content":"skill body"}}
{"type":"user","message":{"role":"user","content":[{"type":"text","text":"<system-reminder>x</system-reminder>"}]}}
{"type":"user","message":{"role":"user","content":"[Request interrupted by user]"}}
{"type":"user","timestamp":"2026-01-01T10:10:00Z","message":{"role":"user","content":[{"type":"text","text":"now test"}]}}
not json
"#;
        let t = Transcript::parse(text);
        assert_eq!(t.bad_lines, 1);
        let prompts: Vec<_> = t
            .events
            .iter()
            .filter_map(|e| if let Event::Prompt(p) = e { Some(p.as_str()) } else { None })
            .collect();
        assert_eq!(prompts, ["build it", "now test"]);
        let calls = t.events.iter().filter(|e| matches!(e, Event::ToolUse { .. })).count();
        assert_eq!(calls, 1, "the api-request-blob copy is not a call");
        assert!(t.events.iter().any(|e| matches!(e, Event::ToolResult { is_error: true, .. })));
        let usages = t.events.iter().filter(|e| matches!(e, Event::Usage { .. })).count();
        assert_eq!(usages, 2, "one per row; the reader counts each message id once");
        // The prompt's time comes after the prompt.
        assert!(matches!(t.events[0], Event::Prompt(_)));
        assert!(matches!(t.events[1], Event::Time(_)));
    }

    #[test]
    fn spawn_links() {
        let text = r#"
{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t9","content":"started"}]},"toolUseResult":{"status":"async_launched","agentId":"a1"}}
{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t10","content":"started"}]},"toolUseResult":{"runId":"wf_1"}}
"#;
        let t = Transcript::parse(text);
        assert_eq!(t.spawn_links.get("a1").map(String::as_str), Some("t9"));
        assert_eq!(t.spawn_links.get("wf_1").map(String::as_str), Some("t10"));
    }
}
