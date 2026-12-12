//! The dependency build in the background: `nodewise setup --ui nsh`, `nodewise adopt` and the first nodewise
//! command in a project whose dependencies were never built start it at once and return. It builds
//! the workspace's crates as the checks do (same profile, features and flags, through the
//! machine's queue) with no checks in them, then the UI harness. A build nodewise starts meanwhile waits
//! for it instead of starting a second cold build. `nodewise warm --status` tells where it is.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde_json::{Value, json};

use nodewise_core::config::Project;
use nodewise_core::config::machine_cache;

/// Set in the background build's own process: its builds do not wait for themselves.
const CHILD: &str = "NODEWISE_WARM_CHILD";

fn status_path(project: &Project) -> PathBuf {
    project.state_dir().join("warm.json")
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn read(project: &Project) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(status_path(project)).ok()?).ok()
}

fn write(project: &Project, v: &Value) {
    let _ = std::fs::create_dir_all(project.state_dir());
    let _ = std::fs::write(status_path(project), v.to_string());
}

pub(crate) fn alive(pid: u64) -> bool {
    // SAFETY: signal 0 only asks whether the process exists.
    pid > 0 && unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
}

/// The background build still running: its status.
fn running(project: &Project) -> Option<Value> {
    let v = read(project)?;
    (v["done"] != true && alive(v["pid"].as_u64().unwrap_or(0))).then_some(v)
}

/// The background build while it builds what checks use: its last phase, the real program
/// (`nodewise picture --window`), is in a folder of its own and keeps no check waiting.
fn blocking(project: &Project) -> Option<Value> {
    running(project).filter(|v| !v["phase"].as_str().is_some_and(|p| p.starts_with("building the program")))
}

/// Starts the background build unless one runs or ran. Returns the line to print, if it started.
pub fn start(project: &Project) -> Result<Option<String>> {
    if std::env::var_os(CHILD).is_some() || running(project).is_some() {
        return Ok(None);
    }
    let log = std::fs::File::create(project.state_dir().join("warm.log"))?;
    let mut c = std::process::Command::new(std::env::current_exe()?);
    c.args(["--project", &project.root.to_string_lossy(), "warm", "--run"])
        .env(CHILD, "1")
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    {
        use std::os::unix::process::CommandExt;
        // Its own group: it outlives the command that started it, and a ^C there does not stop it.
        c.process_group(0);
    }
    let child = c.spawn()?;
    write(project, &json!({"pid": child.id(), "started": now(), "phase": "starting", "done": false}));
    Ok(Some("nodewise: the dependency build started in the background, through the machine's queue (`nodewise warm --status`); checks wait for it".into()))
}

/// For the first nodewise command in a project: starts the build when the dependencies were never
/// built and none was started.
pub fn start_if_cold(project: &Project) {
    if std::env::var_os(CHILD).is_none() {
        clear(project);
    }
    if std::env::var_os(CHILD).is_some()
        || read(project).is_some()
        || project.root.components().any(|c| c.as_os_str() == ".nodewise")
    {
        return;
    }
    let crates = crate::modules::crates(project);
    if crates.is_empty()
        || crates.iter().any(|(_, c)| crate::work::is_warm(project, &format!("check-{}", c.package)))
    {
        return;
    }
    // Built here before (a worktree started from another, a build setting changed): the checks
    // build what they need, a unit at a time; a whole background build would only make them wait.
    if std::fs::read_dir(nodewise_core::config::dir(project, "check")).is_ok_and(|mut d| d.next().is_some()) {
        return;
    }
    if let Ok(Some(line)) = start(project) {
        eprintln!("{line}");
    }
}

/// The first command in a worktree where no check has run yet (a new worktree: the dependencies are
/// shared, the project's own code is not built here) runs every check once in the background, so the
/// first change rebuilds only what it touched and reuses the results of what it did not. Not for a
/// project with a UI harness (its checks render), nor while the dependency build runs: both at once
/// would compile the same dependencies twice. Its output goes to `.nodewise/warm-checks.log`.
pub fn checks_if_cold(project: &Project) {
    if std::env::var_os(CHILD).is_some() || running(project).is_some() || project.rules.ui.registry.is_some()
    {
        return;
    }
    let dir = project.state_dir();
    let started = dir.join("warm-checks.log");
    if started.exists() || dir.join("checks.json").exists() || crate::modules::crates(project).is_empty() {
        return;
    }
    // Made new: of two commands at once, one starts it.
    let Ok(log) = std::fs::File::options().write(true).create_new(true).open(&started) else { return };
    let Ok(me) = std::env::current_exe() else { return };
    let mut c = std::process::Command::new(me);
    c.args(["--project", &project.root.to_string_lossy(), "check", "--all"])
        .env(CHILD, "1")
        .stdin(std::process::Stdio::null())
        .stdout(
            log.try_clone().map(std::process::Stdio::from).unwrap_or_else(|_| std::process::Stdio::null()),
        )
        .stderr(std::process::Stdio::from(log));
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    if let Ok(child) = c.spawn() {
        let _ = std::fs::write(dir.join("warm-checks.pid"), child.id().to_string());
    }
}

/// A change or check run by an agent never waits behind the warm-up check run (`checks_if_cold`):
/// that run is stopped (its whole group, the queued build with it) and the change builds what it
/// needs itself; cargo keeps what the warm-up had built.
pub fn yield_to_change(project: &Project) {
    if std::env::var_os(CHILD).is_some() {
        return;
    }
    // The background index (rust-analyzer, a big slot of the queue): the change needs the slot more,
    // and its own index starts it again after.
    // A program built after the last change: this change makes it stale.
    if let Some(pid) = std::fs::read_to_string(project.state_dir().join("after-build.pid"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        let _ = std::fs::remove_file(project.state_dir().join("after-build.pid"));
        if alive(pid) {
            crate::timing::part("warm-up stop", || stop_group(pid));
        }
    }
    stop_background_scip(project);
    let file = project.state_dir().join("warm-checks.pid");
    let Some(pid) = std::fs::read_to_string(&file).ok().and_then(|s| s.trim().parse::<u64>().ok()) else {
        return;
    };
    let _ = std::fs::remove_file(&file);
    if !alive(pid) {
        return;
    }
    crate::timing::part("warm-up stop", || stop_group(pid));
}

/// Stops a background `rust-analyzer scip` run an earlier nodewise started (`.nodewise/scip-bg.pid`):
/// nodewise starts none now, and one left running is a second rust-analyzer beside the resident one.
pub fn stop_background_scip(project: &Project) {
    let scip = project.state_dir().join("scip-bg.pid");
    if let Some(pid) = std::fs::read_to_string(&scip).ok().and_then(|s| s.trim().parse::<u64>().ok()) {
        let _ = std::fs::remove_file(&scip);
        if alive(pid) {
            crate::timing::part("warm-up stop", || stop_group(pid));
        }
    }
    let _ = std::fs::remove_file(project.state_dir().join("scip.lock"));
}

/// After a change whose verdict passed: `cargo build` of the workspace in the background, in the
/// build folder `nodewise target` gives, so the agent's own `cargo build` that follows has nothing left
/// to do (or waits on cargo's lock for the rest) instead of building it all a second time. The
/// next change stops it.
pub fn build_after_change(project: &Project) {
    if std::env::var_os(CHILD).is_some()
        || crate::ecma::is_js(project)
        || !project.root.join("Cargo.toml").is_file()
    {
        return;
    }
    let queue = crate::work::queue_of(project);
    let mut c = crate::work::queued(&queue, false, "cargo", &["build", "--quiet"]);
    c.current_dir(&project.root)
        .envs(project.build_env_for("outside"))
        .env(CHILD, "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    if let Ok(child) = c.spawn() {
        let _ = std::fs::write(project.state_dir().join("after-build.pid"), child.id().to_string());
    }
}

/// Stops a process group nodewise started in the background (its pid is the group's): TERM, then KILL
/// after 1.5 s; its queue client ends with it, and the queue frees its slot.
fn stop_group(pid: u64) {
    let t0 = Instant::now();
    let mut hard = false;
    while alive(pid) && t0.elapsed() < Duration::from_secs(3) {
        if !hard && t0.elapsed() > Duration::from_millis(1500) {
            hard = true;
        }
        // SAFETY: signals to the process group this project's background work started.
        unsafe {
            libc::killpg(pid as i32, if hard { libc::SIGKILL } else { libc::SIGTERM });
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Removes what a background build that ended leaves: its copy of the project and its build folder.
/// What it built for the checks is in the machine's folder of units (`nodewise_core::builddir`).
fn clear(project: &Project) {
    let build = nodewise_core::config::dir(project, "warm");
    let copy = project.state_dir().join("warm");
    if (!build.exists() && !copy.exists()) || running(project).is_some_and(|v| v["pid"] != std::process::id())
    {
        return;
    }
    let _ = std::fs::remove_dir_all(build);
    let _ = std::fs::remove_dir_all(copy);
}

/// The background build itself (`nodewise warm --run`).
pub fn run(project: &Project) -> Result<()> {
    let started = read(project).and_then(|v| v["started"].as_f64()).unwrap_or_else(now);
    let pid = std::process::id();
    let phase = |p: &str| write(project, &json!({"pid": pid, "started": started, "phase": p, "done": false}));
    let outcome = (|| -> Result<()> {
        for (_, c) in crate::modules::crates(project) {
            if c.bin {
                continue;
            }
            phase(&format!("building {} as the checks do", c.package));
            // The crate empty: its dependencies are what is built (a design may not compile yet).
            let mut empty = std::collections::BTreeMap::new();
            empty.insert(format!("{}/src/lib.rs", c.dir.trim_end_matches('/')), String::new());
            let w = crate::work::prepare(project, "warm", &[], &empty)?;
            let mut args =
                vec!["test", "-p", c.package.as_str(), "--no-run", "--lib", "--message-format=json"];
            if let Some(prof) = &project.rules.build.profile {
                args.push("--profile");
                args.push(prof.as_str());
            }
            let feats = project.rules.rust.features.get(&c.package).map(|f| f.join(",")).unwrap_or_default();
            if !feats.is_empty() {
                args.push("--features");
                args.push(&feats);
            }
            if project.rules.rust.no_default_features.contains(&c.package) {
                args.push("--no-default-features");
            }
            let kind = format!("check-{}", c.package);
            let (out, _, _) =
                crate::work::run_queued(project, "build", !crate::work::is_warm(project, &kind), |big| {
                    crate::work::cargo(&w, &args, big)
                })?;
            nodewise_core::builddir::after(project, "warm");
            if out.status.success() {
                crate::work::mark_warm(project, &kind);
            } else {
                // An empty crate that does not build yet (a design to come) is no failure here.
                println!(
                    "{} did not build: {}",
                    c.package,
                    String::from_utf8_lossy(&out.stderr)
                        .lines()
                        .rev()
                        .find(|l| l.starts_with("error"))
                        .unwrap_or("")
                );
            }
        }
        if project.rules.ui.registry.is_some() && !project.rules.ui.harness_build.is_empty() {
            phase("building the UI harness");
            if let Err(e) = crate::uicheck::build(project) {
                println!("the harness did not build: {e:#}");
            }
            // The program too (`nodewise picture --window`): its own build folder, with the window's
            // dependencies (GTK). Before the design the app's own code does not build yet; its
            // dependencies are built all the same, which is the slow part.
            phase("building the program (its window)");
            if let Err(e) = crate::window::build(project) {
                println!("the program did not build yet: {}", format!("{e:#}").lines().next().unwrap_or(""));
            }
        }
        Ok(())
    })();
    clear(project);
    let took = now() - started;
    // The machine's last time: what the next project's commands expect to wait.
    if outcome.is_ok() {
        let _ = std::fs::create_dir_all(machine_cache());
        let _ = std::fs::write(machine_cache().join("warm-seconds"), format!("{took:.0}"));
    }
    write(
        project,
        &json!({"pid": pid, "started": started, "phase": "done", "done": true, "ok": outcome.is_ok(), "error": outcome.as_ref().err().map(|e| format!("{e:#}")), "seconds": took}),
    );
    outcome
}

/// `nodewise warm --status`.
pub fn status(project: &Project) -> String {
    match read(project) {
        None => "no background build was started in this project".into(),
        Some(v) if v["done"] == true => format!(
            "the background build ended {} after {:.0} s{}",
            if v["ok"] == true { "well" } else { "with an error" },
            v["seconds"].as_f64().unwrap_or(0.0),
            v["error"].as_str().map(|e| format!(": {e}")).unwrap_or_default()
        ),
        Some(v) if !alive(v["pid"].as_u64().unwrap_or(0)) => "the background build stopped before it ended (see .nodewise/warm.log); the next check builds what is missing".into(),
        Some(v) => format!(
            "the background build is running ({:.0} s): {} (log: .nodewise/warm.log)",
            now() - v["started"].as_f64().unwrap_or_else(now),
            v["phase"].as_str().unwrap_or("")
        ),
    }
}

/// Before a build: when the background build runs, waits for it, saying so and for how long.
pub fn wait(project: &Project) {
    crate::timing::part("background build wait", || wait_timed(project))
}

fn wait_timed(project: &Project) {
    if std::env::var_os(CHILD).is_some() {
        return;
    }
    let Some(v) = blocking(project) else { return };
    let begun = Instant::now();
    let started = v["started"].as_f64().unwrap_or_else(now);
    eprintln!(
        "nodewise: waiting for the dependency build started {:.0} s ago (`nodewise warm --status`), instead of a second cold build",
        now() - started
    );
    let mut said = Instant::now();
    while blocking(project).is_some() {
        std::thread::sleep(Duration::from_millis(500));
        if said.elapsed() > Duration::from_secs(30) {
            let phase =
                read(project).and_then(|v| v["phase"].as_str().map(str::to_string)).unwrap_or_default();
            eprintln!("nodewise: still waiting ({:.0} s): {phase}", begun.elapsed().as_secs_f64());
            said = Instant::now();
        }
    }
    eprintln!("nodewise: the dependency build is done; waited {:.0} s", begun.elapsed().as_secs_f64());
}

/// How long the last background build on this machine took, in seconds.
fn machine_seconds() -> Option<f64> {
    std::fs::read_to_string(machine_cache().join("warm-seconds")).ok()?.trim().parse().ok()
}

/// When the background build is running and would keep a command waiting more than a minute:
/// the line to end the command with at once (how long is left, what to run).
pub fn too_long(project: &Project) -> Option<String> {
    if std::env::var_os(CHILD).is_some() {
        return None;
    }
    let v = blocking(project)?;
    let elapsed = now() - v["started"].as_f64().unwrap_or_else(now);
    // Waited for only when it surely ends within a minute: the machine's last build took a known
    // time and this one is within a minute of it. A first build on a machine (no time known: up to
    // ten minutes) or one past the last one's time may have long to go.
    // What is left, when it can be told: the last build on this machine (of any project) is a
    // guide only while this one has not passed it.
    let (left, said) = match machine_seconds() {
        Some(last) if last - elapsed > 0.0 => (
            last - elapsed,
            format!("about {:.0} s left, judging by the last build on this machine", last - elapsed),
        ),
        Some(last) => (
            600.0,
            format!("past the last build on this machine ({last:.0} s); how long is left is not known"),
        ),
        None => (600.0, "the first build on this machine; how long is left is not known".to_string()),
    };
    if left <= 60.0 {
        return None;
    }
    Some(format!(
        "nodewise: the dependencies are still building ({}; started {elapsed:.0} s ago, {said}). Nothing was done. Run `nodewise warm --wait` in one call with a time limit of at least {:.0} s, then this command again.",
        v["phase"].as_str().unwrap_or(""),
        left + 60.0
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No variable turns the background off: with `NODEWISE_NO_BACKGROUND` set, the build starts all
    /// the same.
    #[test]
    fn no_variable_stops_the_background_build() {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-fixtures/warm-starts");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".nodewise")).unwrap();
        std::fs::write(root.join("nodewise.toml"), "").unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"cold\"\nversion = \"0.1.0\"\n").unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        let p = Project::open(&root).unwrap();
        // SAFETY: no other test reads it. (The process started is this test program, which refuses
        // the arguments and ends at once.)
        unsafe { std::env::set_var("NODEWISE_NO_BACKGROUND", "1") };
        let started = start(&p).unwrap();
        unsafe { std::env::remove_var("NODEWISE_NO_BACKGROUND") };
        assert!(started.is_some(), "nothing started");
    }
}
