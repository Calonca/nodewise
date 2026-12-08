//! Counting one transcript: per task and in total.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Serialize;

use crate::Tokens;
use crate::parse::{Event, Transcript, Work, one_line};

/// Gaps between two rows longer than this are left out of the active time.
pub const IDLE_GAP_MS: i64 = 5 * 60 * 1000;

/// Work done again: the same file range read again (with no write to it in between), the same
/// command or search run again.
#[derive(Debug, Clone, Serialize)]
pub struct Repeat {
    pub tool: String,
    pub what: String,
    /// How many times it was done in all (2 or more).
    pub times: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Stats {
    pub calls: u64,
    pub by_tool: BTreeMap<String, u64>,
    /// Calls whose result came back with `is_error`.
    pub failed: u64,
    pub failed_by_tool: BTreeMap<String, u64>,
    /// Calls that did work already done (see [`Repeat`]).
    pub repeated: u64,
    pub repeats: Vec<Repeat>,
    /// API messages (each message id once).
    pub messages: u64,
    pub tokens: Tokens,
    /// First and last timestamps, milliseconds since 1970.
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub wall_ms: i64,
    /// The wall time without gaps over 5 minutes.
    pub active_ms: i64,
    #[serde(skip)]
    times: Vec<i64>,
}

impl Stats {
    /// Adds `other` to `self`. Times are merged, so wall and active time are those of the union.
    pub fn add(&mut self, other: &Stats) {
        self.calls += other.calls;
        for (k, v) in &other.by_tool {
            *self.by_tool.entry(k.clone()).or_default() += v;
        }
        self.failed += other.failed;
        for (k, v) in &other.failed_by_tool {
            *self.failed_by_tool.entry(k.clone()).or_default() += v;
        }
        self.repeated += other.repeated;
        self.repeats.extend(other.repeats.iter().cloned());
        self.messages += other.messages;
        self.tokens.add(&other.tokens);
        self.times.extend(&other.times);
        self.finish_times();
    }

    fn finish_times(&mut self) {
        self.times.sort_unstable();
        self.start_ms = self.times.first().copied();
        self.end_ms = self.times.last().copied();
        self.wall_ms = match (self.start_ms, self.end_ms) {
            (Some(a), Some(b)) => b - a,
            _ => 0,
        };
        self.active_ms = self.times.windows(2).map(|w| w[1] - w[0]).filter(|gap| *gap <= IDLE_GAP_MS).sum();
    }
}

/// One task: from a real user prompt to the next.
#[derive(Debug, Clone, Serialize)]
pub struct Task {
    /// 1 for the first prompt; 0 for anything before it.
    pub index: usize,
    pub prompt: String,
    pub stats: Stats,
    /// Tool call ids made in this task (to find which task spawned an agent).
    #[serde(skip)]
    pub call_ids: HashSet<String>,
}

/// One transcript counted.
#[derive(Debug, Clone, Serialize)]
pub struct Counted {
    pub total: Stats,
    pub tasks: Vec<Task>,
    /// Tool call id -> tool name, for every call in the file.
    #[serde(skip)]
    pub call_names: HashMap<String, String>,
}

/// Call ids and message ids already counted in other files of the same session (a forked agent's
/// file starts with a copy of the call that spawned it).
#[derive(Debug, Default)]
pub struct Seen {
    pub calls: HashSet<String>,
    pub messages: HashSet<String>,
}

pub fn count(t: &Transcript) -> Counted {
    count_after(t, &mut Seen::default())
}

/// Counts `t`, leaving out calls and messages in `seen`, and adds this file's to it.
pub fn count_after(t: &Transcript, seen: &mut Seen) -> Counted {
    let mut tasks: Vec<Task> =
        vec![Task { index: 0, prompt: String::new(), stats: Stats::default(), call_ids: HashSet::new() }];
    let mut call_names: HashMap<String, String> = HashMap::new();
    let mut seen_results: HashSet<String> = HashSet::new();
    // Work key -> (tool, what, times).
    let mut work: HashMap<String, (String, String, u64)> = HashMap::new();
    let mut work_order: Vec<String> = Vec::new();
    // Read keys still "seen" per path (a write to the path forgets them).
    let mut reads_of: HashMap<String, Vec<String>> = HashMap::new();
    let mut fresh: HashSet<String> = HashSet::new();

    for e in &t.events {
        if let Event::Prompt(p) = e {
            let index = tasks.len();
            tasks.push(Task {
                index,
                prompt: one_line(p, 80),
                stats: Stats::default(),
                call_ids: HashSet::new(),
            });
            continue;
        }
        let task = tasks.last_mut().expect("there is always a task");
        let s = &mut task.stats;
        match e {
            Event::Time(ms) => s.times.push(*ms),
            Event::Prompt(_) => {}
            Event::ToolUse { call, work: w } => {
                if !seen.calls.insert(call.id.clone()) {
                    continue;
                }
                s.calls += 1;
                *s.by_tool.entry(call.name.clone()).or_default() += 1;
                call_names.insert(call.id.clone(), call.name.clone());
                task.call_ids.insert(call.id.clone());
                let (key, what) = match w {
                    Some(Work::Read { path, key, what }) => {
                        reads_of.entry(path.clone()).or_default().push(key.clone());
                        (key, what)
                    }
                    Some(Work::Same { key, what }) => (key, what),
                    Some(Work::Write { path }) => {
                        for k in reads_of.remove(path).unwrap_or_default() {
                            fresh.insert(k);
                        }
                        continue;
                    }
                    None => continue,
                };
                let entry = work.entry(key.clone()).or_insert_with(|| {
                    work_order.push(key.clone());
                    (call.name.clone(), what.clone(), 0)
                });
                if fresh.remove(key) {
                    // Read again after a write: new content, not a repeat.
                } else if entry.2 > 0 {
                    s.repeated += 1;
                }
                entry.2 += 1;
            }
            Event::ToolResult { tool_use_id, is_error } => {
                let elsewhere = seen.calls.contains(tool_use_id) && !call_names.contains_key(tool_use_id);
                if *is_error && !elsewhere && seen_results.insert(tool_use_id.clone()) {
                    let name = call_names.get(tool_use_id).cloned().unwrap_or_else(|| "?".into());
                    s.failed += 1;
                    *s.failed_by_tool.entry(name).or_default() += 1;
                }
            }
            Event::Usage { message_id, tokens, .. } => {
                if seen.messages.insert(message_id.clone()) {
                    s.messages += 1;
                    s.tokens.add(tokens);
                }
            }
        }
    }

    for task in &mut tasks {
        task.stats.finish_times();
    }
    // Drop an empty "before the first prompt" task.
    if tasks.len() > 1 && tasks[0].stats.calls == 0 && tasks[0].stats.messages == 0 {
        let first_times = std::mem::take(&mut tasks[0].stats.times);
        tasks[1].stats.times.extend(first_times);
        tasks[1].stats.finish_times();
        tasks.remove(0);
    }
    let mut total = Stats::default();
    for task in &tasks {
        total.add(&task.stats);
    }
    total.repeats = work_order
        .iter()
        .filter_map(|k| work.get(k))
        .filter(|(_, _, n)| *n > 1)
        .map(|(tool, what, n)| Repeat { tool: tool.clone(), what: what.clone(), times: *n })
        .collect();
    Counted { total, tasks, call_names }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tasks_tokens_repeats_and_time() {
        let text = r#"
{"type":"user","timestamp":"2026-01-01T10:00:00Z","message":{"role":"user","content":"one"}}
{"type":"assistant","timestamp":"2026-01-01T10:00:01Z","message":{"id":"m1","usage":{"input_tokens":1,"output_tokens":10},"content":[{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"a.rs"}}]}}
{"type":"assistant","timestamp":"2026-01-01T10:00:02Z","message":{"id":"m1","usage":{"input_tokens":1,"output_tokens":10},"content":[{"type":"tool_use","id":"t2","name":"Read","input":{"file_path":"a.rs"}}]}}
{"type":"user","timestamp":"2026-01-01T10:00:03Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"x"},{"type":"tool_result","tool_use_id":"t2","is_error":true,"content":"x"}]}}
{"type":"assistant","timestamp":"2026-01-01T10:00:04Z","message":{"id":"m2","usage":{"input_tokens":1,"output_tokens":5},"content":[{"type":"tool_use","id":"t3","name":"Edit","input":{"file_path":"a.rs","old_string":"a","new_string":"b"}}]}}
{"type":"assistant","timestamp":"2026-01-01T10:00:05Z","message":{"id":"m3","usage":{"input_tokens":1,"output_tokens":5},"content":[{"type":"tool_use","id":"t4","name":"Read","input":{"file_path":"a.rs"}}]}}
{"type":"user","timestamp":"2026-01-01T11:00:00Z","message":{"role":"user","content":"two"}}
{"type":"assistant","timestamp":"2026-01-01T11:00:10Z","message":{"id":"m4","usage":{"output_tokens":7},"content":[{"type":"tool_use","id":"t5","name":"Bash","input":{"command":"ls"}},{"type":"tool_use","id":"t6","name":"Bash","input":{"command":"ls"}}]}}
"#;
        let c = count(&Transcript::parse(text));
        assert_eq!(c.tasks.len(), 2);
        let (a, b) = (&c.tasks[0].stats, &c.tasks[1].stats);
        assert_eq!((a.calls, a.failed, a.repeated, a.messages), (4, 1, 1, 3));
        assert_eq!(a.tokens.output, 20, "m1 counted once");
        assert_eq!((b.calls, b.repeated, b.tokens.output), (2, 1, 7));
        assert_eq!(c.total.calls, 6);
        assert_eq!(c.total.wall_ms, 3_610_000);
        // The hour between the tasks is left out of the active time.
        assert_eq!(c.total.active_ms, 15_000);
        let reps: Vec<_> = c.total.repeats.iter().map(|r| (r.what.as_str(), r.times)).collect();
        assert_eq!(reps, [("a.rs", 3), ("ls", 2)]);
    }
}
