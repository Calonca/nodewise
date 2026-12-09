//! A change's check in the background (friction 115): a change returns once its files parse and
//! its names resolve; the build and checks of what it touched start at once, detached, and
//! `nodewise check` gives the verdict, waiting for that run and taking its result when the files are
//! still as it saw them.


use std::path::PathBuf;

use anyhow::Result;

use crate::config::Project;

/// Whether `NODEWISE_NO_BACKGROUND` is set: nodewise then starts no process that outlives or runs beside
/// the command. Everything that starts one asks this first.
pub fn off() -> bool {
    std::env::var_os("NODEWISE_NO_BACKGROUND").is_some()
}

/// The background run's folder: `pending` (the files changed since the last verdict), `pid`,
/// `stamp` (the pending files as the run saw them), `out` and `status` (its verdict).
pub fn dir(p: &Project) -> PathBuf {
    p.state_dir().join("bg")
}

/// The files changed since the last verdict.
pub fn pending(p: &Project) -> Vec<String> {
    std::fs::read_to_string(dir(p).join("pending")).unwrap_or_default().lines().map(str::to_string).filter(|l| !l.is_empty()).collect()
}

pub fn pending_add(p: &Project, files: &[String]) -> Result<()> {
    let mut all = pending(p);
    for f in files {
        if !all.contains(f) {
            all.push(f.clone());
        }
    }
    std::fs::create_dir_all(dir(p))?;
    std::fs::write(dir(p).join("pending"), all.join("\n"))?;
    Ok(())
}

pub fn clear_pending(p: &Project) {
    let _ = std::fs::remove_file(dir(p).join("pending"));
}

/// The pending files' names and contents, hashed: a run's result holds while this is the same.
pub fn stamp(p: &Project) -> String {
    let mut h = blake3::Hasher::new();
    for f in pending(p) {
        h.update(f.as_bytes());
        h.update(&std::fs::read(p.root.join(&f)).unwrap_or_default());
    }
    h.finalize().to_hex().to_string()
}

/// Whether a background run is going.
pub fn running(p: &Project) -> bool {
    let Some(pid) = std::fs::read_to_string(dir(p).join("pid")).ok().and_then(|t| t.trim().parse::<i32>().ok()) else { return false };
    // SAFETY: signal 0 sends nothing; it asks whether the process is there.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Starts `nodewise check` detached, its output in `out` and its exit code in `status`. False when one
/// is already going (the next `nodewise check` waits for it and checks the rest), or none may start.
pub fn start(p: &Project) -> Result<bool> {
    if off() || running(p) {
        return Ok(false);
    }
    let d = dir(p);
    std::fs::create_dir_all(&d)?;
    for f in ["out", "status"] {
        let _ = std::fs::remove_file(d.join(f));
    }
    std::fs::write(d.join("stamp"), stamp(p))?;
    let exe = std::env::current_exe()?;
    let script = format!("\"$0\" check > '{0}/out' 2>&1; echo $? > '{0}/status.tmp'; mv '{0}/status.tmp' '{0}/status'", d.display());
    let mut c = std::process::Command::new("sh");
    c.args(["-c", &script]).arg(&exe).current_dir(&p.root).env("NODEWISE_BG_CHECK", "1").env("NODEWISE_KEEP_CHANGED", "1");
    c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    // SAFETY: setsid in the child before exec: the run outlives the shell that made the change.
    unsafe {
        use std::os::unix::process::CommandExt;
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let child = c.spawn()?;
    std::fs::write(d.join("pid"), child.id().to_string())?;
    Ok(true)
}

/// For `nodewise check`: waits for a background run, then its output and exit code when the pending
/// files are still as it saw them; none when there was no run or the files changed since.
pub fn take(p: &Project) -> Option<(String, i32)> {
    let d = dir(p);
    let started = std::time::Instant::now();
    let mut said = false;
    while running(p) && started.elapsed() < std::time::Duration::from_secs(1800) {
        if !said {
            eprintln!("nodewise: waiting for the check that the last change started");
            said = true;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let status = std::fs::read_to_string(d.join("status")).ok()?.trim().parse::<i32>().ok()?;
    let out = std::fs::read_to_string(d.join("out")).unwrap_or_default();
    let same = std::fs::read_to_string(d.join("stamp")).is_ok_and(|s| s == stamp(p));
    for f in ["out", "status", "stamp", "pid"] {
        let _ = std::fs::remove_file(d.join(f));
    }
    same.then_some((out, status))
}
