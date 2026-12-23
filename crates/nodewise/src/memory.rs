//! How much memory the resident rust-analyzer may use: on a large project it can take many gigabytes, and a
//! machine that runs out freezes. The daemon looks several times a second, and stops it when it is over the
//! limit, or when the machine has almost none left; the reason is kept, and the next command that needs
//! rust-analyzer is refused with it instead of starting the same again.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use nodewise_core::config::Project;

/// How long after such a stop none is started again, unless asked (`nodewise daemon`) or the limit changed.
const REST: Duration = Duration::from_secs(600);

/// `8G`, `6000M`, or a number of megabytes; in megabytes.
fn parse(v: &str) -> Option<u64> {
    let v = v.trim();
    let (n, unit) = v.split_at(v.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(v.len()));
    let n: f64 = n.parse().ok()?;
    let mb = match unit.trim().to_ascii_uppercase().trim_end_matches("IB").trim_end_matches('B') {
        "G" => n * 1024.0,
        "" | "M" => n,
        _ => return None,
    };
    (mb >= 1.0).then_some(mb as u64)
}

/// A line of `/proc/meminfo`, in megabytes.
fn meminfo(name: &str) -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = text.lines().find(|l| l.strip_prefix(name).is_some_and(|r| r.starts_with(':')))?;
    Some(line.split_whitespace().nth(1)?.parse::<u64>().ok()? / 1024)
}

/// The most rust-analyzer and what it starts may use, in megabytes: `NODEWISE_RA_MEMORY`, else half the
/// machine's memory.
pub fn limit_mb() -> u64 {
    std::env::var("NODEWISE_RA_MEMORY")
        .ok()
        .and_then(|v| parse(&v))
        .unwrap_or_else(|| meminfo("MemTotal").map_or(8192, |t| t / 2))
}

/// Why rust-analyzer must stop now, if it must: it uses `used_mb`.
fn over(used_mb: u64, limit_mb: u64, total_mb: u64, available_mb: u64) -> Option<String> {
    if used_mb > limit_mb {
        return Some(format!(
            "it used {used_mb} MB, over its limit of {limit_mb} MB (NODEWISE_RA_MEMORY sets it, `12G`; half the machine's memory when unset)"
        ));
    }
    // One that uses little is not what fills the machine.
    let least = (total_mb / 20).clamp(512, 2048);
    (available_mb < least && used_mb > 1024).then(|| {
        format!("the machine had only {available_mb} MB of memory left, with {used_mb} MB of it used by rust-analyzer")
    })
}

/// [`over`] for the machine as it is.
pub fn must_stop(used_mb: u64) -> Option<String> {
    let (total, available) = (meminfo("MemTotal")?, meminfo("MemAvailable")?);
    over(used_mb, limit_mb(), total, available)
}

fn file(project: &Project) -> PathBuf {
    project.state_dir().join("ra.stopped")
}

/// Keeps why it was stopped.
pub fn stopped(project: &Project, why: &str) {
    let _ = std::fs::write(file(project), format!("{}\n{why}", limit_mb()));
}

/// Forgets it: rust-analyzer is asked for (`nodewise daemon`).
pub fn forget(project: &Project) {
    let _ = std::fs::remove_file(file(project));
}

/// Why none is started now: it was stopped for memory a short while ago, under this same limit.
pub fn resting(project: &Project) -> Option<String> {
    let text = std::fs::read_to_string(file(project)).ok()?;
    let age = SystemTime::now().duration_since(file(project).metadata().ok()?.modified().ok()?).ok()?;
    let (limit, why) = text.split_once('\n')?;
    (age < REST && limit == limit_mb().to_string()).then(|| {
        format!(
            "nodewise stopped it {} s ago so that the computer does not run out of memory: {why}. \
             It is not started again for {} minutes; `nodewise daemon` starts it now",
            age.as_secs(),
            REST.as_secs() / 60
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_stops_over_its_limit_or_when_the_machine_is_nearly_full() {
        assert_eq!(
            (parse("8G"), parse("1.5GiB"), parse("700"), parse("x")),
            (Some(8192), Some(1536), Some(700), None)
        );
        assert!(over(5000, 8000, 16000, 6000).is_none());
        assert!(over(8001, 8000, 16000, 6000).unwrap().contains("over its limit"));
        assert!(over(5000, 8000, 16000, 700).unwrap().contains("only 700 MB"));
        assert!(over(300, 8000, 16000, 700).is_none(), "a small one is not what fills it");
    }
}
