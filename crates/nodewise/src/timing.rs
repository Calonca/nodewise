//! Where a command's time went: parts added where the time is spent (the wait for the queue, the
//! build, the harness, the checks, the render), printed as one line when the command ends.

use std::sync::Mutex;
use std::time::{Duration, Instant};

static PARTS: Mutex<Vec<(&'static str, Duration)>> = Mutex::new(Vec::new());
static START: Mutex<Option<Instant>> = Mutex::new(None);

/// Parts timed on other threads (in parallel with the command, or in the background): kept apart,
/// never summed into the command's time.
static BACKGROUND: Mutex<Vec<(&'static str, Duration)>> = Mutex::new(Vec::new());

/// The command's own thread: its parts are the ones that add up to its time.
static MAIN: Mutex<Option<std::thread::ThreadId>> = Mutex::new(None);

/// The time since the command started.
pub fn elapsed() -> Duration {
    START.lock().unwrap().map(|s| s.elapsed()).unwrap_or_default()
}

/// How long a part has taken so far.
pub fn part_total(name: &str) -> Duration {
    PARTS.lock().unwrap().iter().filter(|(n, _)| *n == name).map(|(_, d)| *d).sum()
}

/// The parts so far (for the time of one step: the parts after it less these).
pub fn snapshot() -> Vec<(&'static str, Duration)> {
    PARTS.lock().unwrap().clone()
}

/// The parts added since `before`, in order, in ms: `[("index", 12.0), ...]`.
pub fn since(before: &[(&'static str, Duration)]) -> Vec<(String, f64)> {
    let now = snapshot();
    now.iter()
        .filter_map(|(n, d)| {
            let was = before.iter().find(|(m, _)| m == n).map(|(_, d)| *d).unwrap_or_default();
            let ms = d.saturating_sub(was).as_secs_f64() * 1000.0;
            (ms >= 0.05).then(|| (n.to_string(), (ms * 10.0).round() / 10.0))
        })
        .collect()
}

/// What the parts open now have spent in parts inside them (one entry per open part).
static OPEN: Mutex<Vec<Duration>> = Mutex::new(Vec::new());

/// The command starts.
pub fn begin() {
    *START.lock().unwrap() = Some(Instant::now());
    *MAIN.lock().unwrap() = Some(std::thread::current().id());
}

/// `took` more of `part`.
pub fn add(part: &'static str, took: Duration) {
    credit(part, took);
    if let Some(top) = OPEN.lock().unwrap().last_mut() {
        *top += took;
    }
}

/// Adds to a part's total only.
fn credit(part: &'static str, took: Duration) {
    let main = *MAIN.lock().unwrap();
    let mut p = if main.is_some_and(|m| m != std::thread::current().id()) {
        BACKGROUND.lock().unwrap()
    } else {
        PARTS.lock().unwrap()
    };
    match p.iter_mut().find(|(n, _)| *n == part) {
        Some((_, d)) => *d += took,
        None => p.push((part, took)),
    }
}

/// Times `f` as `part`. A part inside it (an index read inside an operation) keeps its own time,
/// and the outer part is given only the rest, so no second is counted twice.
pub fn part<T>(part: &'static str, f: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    OPEN.lock().unwrap().push(Duration::ZERO);
    let out = f();
    let took = t.elapsed();
    let inner = OPEN.lock().unwrap().pop().unwrap_or_default();
    credit(part, took.saturating_sub(inner));
    if let Some(top) = OPEN.lock().unwrap().last_mut() {
        *top += took;
    }
    out
}

/// The line: the whole, then each part (biggest first), the rest as `other`. None for a command
/// that took under a second.
pub fn line() -> Option<String> {
    let total = START.lock().unwrap().map(|s| s.elapsed())?;
    let mut parts = PARTS.lock().unwrap().clone();
    // `NODEWISE_TIME=1`: always, in hundredths under a second (to measure the short calls too).
    let always = std::env::var_os("NODEWISE_TIME").is_some_and(|v| v == "1");
    if total < Duration::from_secs(1) && !always {
        return None;
    }
    let fine = total < Duration::from_secs(1);
    let (least, other_least) = if fine {
        (Duration::from_millis(10), Duration::from_millis(10))
    } else {
        (Duration::from_millis(50), Duration::from_millis(100))
    };
    let counted: Duration = parts.iter().map(|(_, d)| *d).sum();
    if let Some(rest) = total.checked_sub(counted).filter(|r| *r >= other_least) {
        parts.push(("other", rest));
    }
    parts.retain(|(_, d)| *d >= least);
    parts.sort_by_key(|p| std::cmp::Reverse(p.1));
    let mut list: Vec<String> =
        parts
            .iter()
            .map(|(n, d)| {
                if fine {
                    format!("{n} {:.2}", d.as_secs_f64())
                } else {
                    format!("{n} {:.1}", d.as_secs_f64())
                }
            })
            .collect();
    // Beside it, not in it: what ran on other threads.
    let bg: Vec<String> = BACKGROUND
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, d)| *d >= least)
        .map(|(n, d)| format!("{n} {:.1}", d.as_secs_f64()))
        .collect();
    if !bg.is_empty() {
        list.push(format!("in parallel: {}", bg.join(", ")));
    }
    Some(if fine {
        format!("time: {:.2} s ({})", total.as_secs_f64(), list.join(", "))
    } else {
        format!("time: {:.1} s ({})", total.as_secs_f64(), list.join(", "))
    })
}

/// The same as JSON: `{"seconds": 9.5, "parts": {"build checks": 7.6, ..., "other": 0.4},
/// "background": {"lsp": 9.0}}`. `seconds` is the wall time; the parts add up to it (`other` is
/// the rest); what ran on other threads is in `background`, never in the sum.
pub fn json() -> Option<serde_json::Value> {
    let total = START.lock().unwrap().map(|s| s.elapsed())?;
    let r = |d: Duration| serde_json::json!((d.as_secs_f64() * 100.0).round() / 100.0);
    let own = PARTS.lock().unwrap().clone();
    let counted: Duration = own.iter().map(|(_, d)| *d).sum();
    let mut parts: serde_json::Map<String, serde_json::Value> =
        own.iter().map(|(n, d)| (n.to_string(), r(*d))).collect();
    parts.insert("other".into(), r(total.saturating_sub(counted)));
    let background: serde_json::Map<String, serde_json::Value> =
        BACKGROUND.lock().unwrap().iter().map(|(n, d)| (n.to_string(), r(*d))).collect();
    Some(serde_json::json!({"seconds": r(total), "parts": parts, "background": background}))
}

/// Prints the line (on stderr: a `--json` output stays clean) and ends the process with `code`.
pub fn exit(code: i32) -> ! {
    // A change's record is written whole as it ends, pass or fail.
    crate::record::finish(code, None);
    report();
    std::process::exit(code)
}

pub fn report() {
    if let Some(l) = line() {
        eprintln!("{l}");
    }
}
