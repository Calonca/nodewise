//! Semantic node finding: find nodes by what they do ("where is the build folder chosen"), not
//! only by name.
//!
//! Maintains a cached one-line summary per node (`.nodewise/summaries.json`, keyed by node fingerprint),
//! and ranks candidates offline with BM25 + identifier/synonym expansion. No network is involved.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use nodewise_core::config::Project;
use nodewise_core::db::{Db, Kind, Node};

const CACHE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeSummary {
    pub id: String,
    pub kind: String,
    pub file: String,
    pub line: usize,
    pub fingerprint: String,
    pub summary: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SummaryCache {
    version: u32,
    entries: BTreeMap<String, NodeSummary>,
}

fn cache_path(project: &Project) -> PathBuf {
    project.state_dir().join("summaries.json")
}

/// First sentence of a doc string, or a concise fallback built from signature + callees.
fn make_summary(db: &Db, n: &Node) -> String {
    let doc = n.doc.trim();
    if !doc.is_empty() {
        // First sentence (up to ~160 chars).
        let first = doc
            .split(". ")
            .next()
            .unwrap_or(doc)
            .trim()
            .trim_end_matches('.');
        let clipped: String = first.chars().take(160).collect();
        return format!("{clipped} [{}]", short_sig(&n.signature));
    }
    let callees: Vec<String> = db
        .callees(&n.id)
        .into_iter()
        .take(4)
        .map(|l| l.to.rsplit("::").next().unwrap_or(&l.to).to_string())
        .collect();
    if callees.is_empty() {
        short_sig(&n.signature)
    } else {
        format!("{} (uses: {})", short_sig(&n.signature), callees.join(", "))
    }
}

fn short_sig(sig: &str) -> String {
    sig.trim().chars().take(110).collect()
}

/// Loads `.nodewise/summaries.json`, incrementally updating only nodes whose fingerprint changed.
pub fn ensure_summaries(project: &Project, db: &Db) -> Vec<NodeSummary> {
    let path = cache_path(project);
    let mut cache: SummaryCache = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(|c: &SummaryCache| c.version == CACHE_VERSION)
        .unwrap_or_else(|| SummaryCache { version: CACHE_VERSION, entries: BTreeMap::new() });

    let mut dirty = false;
    let mut keep: BTreeSet<String> = BTreeSet::new();
    for n in &db.nodes {
        if matches!(n.kind, Kind::Test | Kind::Manifest | Kind::BuildScript) {
            continue;
        }
        keep.insert(n.id.clone());
        let fp = format!("{}:{}", n.fingerprint, nodewise_core::db::hash_hex(n.doc.as_bytes()));
        let fresh = cache
            .entries
            .get(&n.id)
            .is_some_and(|e| e.fingerprint == fp && e.file == n.file && e.line == n.span.start_line);
        if !fresh {
            cache.entries.insert(
                n.id.clone(),
                NodeSummary {
                    id: n.id.clone(),
                    kind: n.kind.as_str().to_string(),
                    file: n.file.clone(),
                    line: n.span.start_line,
                    fingerprint: fp,
                    summary: make_summary(db, n),
                },
            );
            dirty = true;
        }
    }
    let before = cache.entries.len();
    cache.entries.retain(|id, _| keep.contains(id));
    if cache.entries.len() != before {
        dirty = true;
    }
    if dirty {
        let _ = std::fs::create_dir_all(project.state_dir());
        let tmp = path.with_extension("json.tmp");
        if let Ok(bytes) = serde_json::to_vec(&cache)
            && std::fs::write(&tmp, bytes).is_ok()
        {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
    cache.entries.into_values().collect()
}

const STOP: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "can", "do", "does", "for", "from", "get", "has",
    "have", "how", "in", "into", "is", "it", "its", "of", "on", "or", "that", "the", "this", "to",
    "what", "when", "where", "which", "who", "why", "with", "pub", "fn", "let", "mut", "str", "self",
    "string", "vec", "option", "result", "bool", "usize", "u32", "u64", "i32", "i64", "f64",
];

fn stem(w: &str) -> String {
    let w = w.to_lowercase();
    if w.len() <= 3 {
        return w;
    }
    for suf in ["ies", "ing", "ed", "es", "s"] {
        if let Some(base) = w.strip_suffix(suf)
            && base.len() >= 3
        {
            return if suf == "ies" { format!("{base}y") } else { base.to_string() };
        }
    }
    w
}

/// Splits snake_case, camelCase, and punctuation into normalized stemmed tokens.
fn tokenize(text: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let chars: Vec<char> = text.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if c.is_alphanumeric() {
            let split_camel = c.is_uppercase()
                && i > 0
                && chars[i - 1].is_lowercase()
                && !cur.is_empty();
            if split_camel {
                let s = stem(&cur);
                if s.len() >= 2 && !STOP.contains(&s.as_str()) {
                    out.push(s);
                }
                cur.clear();
            }
            cur.push(c.to_ascii_lowercase());
        } else if !cur.is_empty() {
            let s = stem(&cur);
            if s.len() >= 2 && !STOP.contains(&s.as_str()) {
                out.push(s);
            }
            cur.clear();
        }
    }
    if !cur.is_empty() {
        let s = stem(&cur);
        if s.len() >= 2 && !STOP.contains(&s.as_str()) {
            out.push(s);
        }
    }
    out
}

/// Light domain synonym expansion for natural-language code questions.
fn expand_query(tokens: &[String]) -> Vec<(String, f64)> {
    const SYNONYMS: &[(&str, &[&str])] = &[
        ("folder", &["dir", "directory", "path", "builddir"]),
        ("directory", &["dir", "folder", "path"]),
        ("dir", &["folder", "path", "builddir"]),
        ("chosen", &["pick", "select", "target", "dir", "env", "find"]),
        ("choose", &["pick", "select", "target", "dir", "env"]),
        ("dead", &["unused", "unreached"]),
        ("unused", &["dead"]),
        ("delete", &["remove", "drop", "prune"]),
        ("remove", &["delete", "drop", "prune"]),
        ("move", &["relocat", "node_move"]),
        ("rename", &["name"]),
        ("test", &["check", "example", "rule"]),
        ("check", &["test", "verdict", "compile"]),
        ("fast", &["speed", "time", "cache", "warm"]),
        ("slow", &["time", "limit", "timing"]),
        ("search", &["find", "grep", "context", "query"]),
        ("read", &["show", "context", "view", "grep"]),
        ("edit", &["change", "replace", "write", "set"]),
        ("compile", &["build", "cargo", "check"]),
        ("build", &["compile", "builddir", "target", "cargo"]),
        ("hook", &["block", "guard", "refus"]),
        ("picture", &["screenshot", "paint", "render", "ui", "window"]),
    ];
    let mut weights: HashMap<String, f64> = HashMap::new();
    for t in tokens {
        *weights.entry(t.clone()).or_insert(0.0) = 1.0;
        for (k, syns) in SYNONYMS {
            if *k == t.as_str() {
                for s in *syns {
                    let st = stem(s);
                    weights.entry(st).or_insert(0.65);
                }
            }
        }
    }
    weights.into_iter().collect()
}

/// Searches nodes by natural-language description (e.g. "where is X handled").
/// Uses cached one-line summaries + offline BM25.
pub fn search(project: &Project, db: &Db, query: &str, limit: usize) -> String {
    let summaries = ensure_summaries(project, db);
    let q_tokens = tokenize(query);
    if q_tokens.is_empty() {
        return "search query has no keywords; try e.g. `nodewise search \"where is the build folder chosen\"`\n".into();
    }
    let expanded = expand_query(&q_tokens);

    // Build per-node weighted token bags + document frequencies.
    let mut docs: Vec<(&NodeSummary, HashMap<String, f64>)> = Vec::with_capacity(summaries.len());
    let mut df: HashMap<String, usize> = HashMap::new();
    for s in &summaries {
        let mut bag: HashMap<String, f64> = HashMap::new();
        let name_part = s.id.rsplit("::").next().unwrap_or(&s.id);
        let mod_part = s.id.rsplit_once("::").map_or("", |(m, _)| m);
        for t in tokenize(name_part) {
            *bag.entry(t).or_insert(0.0) += 3.0;
        }
        for t in tokenize(mod_part) {
            *bag.entry(t).or_insert(0.0) += 2.0;
        }
        for t in tokenize(&s.summary) {
            *bag.entry(t).or_insert(0.0) += 1.5;
        }
        for k in bag.keys() {
            *df.entry(k.clone()).or_insert(0) += 1;
        }
        docs.push((s, bag));
    }

    let n_docs = summaries.len().max(1) as f64;
    let mut scored: Vec<(f64, &NodeSummary)> = vec![];
    for (s, bag) in &docs {
        let mut score = 0.0;
        let mut matched_distinct = 0usize;
        for (qt, qw) in &expanded {
            if let Some(&tf) = bag.get(qt) {
                let d = *df.get(qt).unwrap_or(&1) as f64;
                let idf = ((n_docs + 1.0) / (d + 0.5)).ln().max(0.2);
                score += qw * idf * (1.0 + tf.ln());
                if *qw >= 0.99 {
                    matched_distinct += 1;
                }
            }
        }
        if score > 0.0 {
            // Coverage bonus for matching multiple distinct query terms.
            score *= 1.0 + 0.35 * matched_distinct as f64;
            scored.push((score, *s));
        }
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.id.cmp(&b.1.id)));
    if scored.is_empty() {
        return format!("no node matches \"{query}\" (searched {} cached summaries)\n", summaries.len());
    }

    let mut out = String::new();
    for (_, s) in scored.iter().take(limit) {
        let _ = writeln!(out, "{}  ({}, {}:{})", s.id, s.kind, s.file, s.line);
        let _ = writeln!(out, "  {}", s.summary);
    }
    let _ = writeln!(
        out,
        "({} of {} cached summaries matched \"{query}\"; `nodewise show <node> --body` or `nodewise context <ids>`)",
        scored.len().min(limit),
        summaries.len()
    );
    out
}
