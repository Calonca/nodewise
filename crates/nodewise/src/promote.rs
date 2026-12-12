//! The program a project makes and runs itself (nodewise, worked on through nodewise): a released build is
//! kept in `.nodewise/released/`, and a new one replaces it only after it passes the project's whole
//! check, run by the new program. `[program] package` and `bin` in nodewise.toml name it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use nodewise_core::config::Project;

/// `[program] package` and `bin` of the nodewise.toml at `root`.
pub fn program(root: &Path) -> Option<(String, String)> {
    let text = std::fs::read_to_string(root.join("nodewise.toml")).ok()?;
    let v: toml::Value = toml::from_str(&text).ok()?;
    let p = v.get("program")?;
    Some((p.get("package")?.as_str()?.to_string(), p.get("bin")?.as_str()?.to_string()))
}

/// Whether `[program] trial = true` is set in `nodewise.toml` (verdicts leave a runnable binary in `.nodewise/trial/`).
pub fn auto_trial(root: &Path) -> bool {
    std::fs::read_to_string(root.join("nodewise.toml"))
        .ok()
        .and_then(|t| toml::from_str::<toml::Value>(&t).ok())
        .and_then(|v| v.get("program")?.get("trial")?.as_bool())
        .unwrap_or(false)
}

/// The cargo profile to use for fast trial builds: `[program] profile`, else `trial` if defined
/// in Cargo.toml, else `[build] profile`, else cargo's default dev profile.
pub fn trial_profile(project: &Project) -> Option<String> {
    if let Ok(text) = std::fs::read_to_string(project.root.join("nodewise.toml"))
        && let Ok(v) = toml::from_str::<toml::Value>(&text)
        && let Some(p) = v.get("program").and_then(|p| p.get("profile")).and_then(|p| p.as_str())
    {
        return Some(p.to_string());
    }
    if let Ok(manifest) = std::fs::read_to_string(project.root.join("Cargo.toml"))
        && let Ok(v) = toml::from_str::<toml::Value>(&manifest)
        && v.get("profile").and_then(|p| p.get("trial")).is_some()
    {
        return Some("trial".into());
    }
    project.rules.build.profile.clone()
}

/// Builds a fast runnable trial binary of `[program]` into `.nodewise/trial/<bin>`, sharing the
/// machine's dependency cache. Returns `(path_to_trial_bin, elapsed_ms)`.
pub fn build_trial(project: &Project) -> Result<(PathBuf, f64)> {
    let (package, bin) = program(&project.root).context(
        "nodewise.toml names no program: add `[program] package = \"<package>\"` and `bin = \"<binary>\"`",
    )?;
    let profile = trial_profile(project);
    let build_name =
        if profile.as_deref() == project.rules.build.profile.as_deref() { "check" } else { "trial" };
    nodewise_core::builddir::before(project, build_name);
    let env = project.build_env_for(build_name);
    let queue = crate::work::queue_of(project);
    let mut args: Vec<String> = vec![
        "build".into(),
        "-p".into(),
        package.clone(),
        "--bin".into(),
        bin.clone(),
        "--message-format=json".into(),
        "--keep-going".into(),
    ];
    args.extend(crate::modules::feature_args(project, &package, &["--bin".into(), bin.clone()]));
    if let Some(prof) = &profile {
        args.extend(["--profile".into(), prof.clone()]);
    }
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    let kind = format!("trial-{package}-{}", profile.as_deref().unwrap_or("dev"));
    let (out, ms, _) =
        crate::work::run_queued(project, "build program", !crate::work::is_warm(project, &kind), |big| {
            let mut c = crate::work::queued(&queue, big, "cargo", &argv);
            c.current_dir(&project.root).envs(env.iter().map(|(k, v)| (k, v)));
            c
        })?;
    nodewise_core::builddir::after(project, build_name);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let exe = stdout
        .lines()
        .filter(|l| l.starts_with('{'))
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["reason"] == "compiler-artifact" && v["target"]["name"] == bin.as_str())
        .find_map(|v| v["executable"].as_str().map(PathBuf::from));
    let Some(exe) = exe.filter(|_| out.status.success()) else {
        let errors: Vec<String> =
            crate::work::read_cargo_output(&stdout).0.iter().map(|e| e.rendered.clone()).collect();
        if errors.is_empty() {
            let err = format!("{}\n{}", String::from_utf8_lossy(&out.stderr), stdout);
            let tail: Vec<&str> = err
                .lines()
                .filter(|l| !l.starts_with('{') && !l.trim().is_empty())
                .rev()
                .take(12)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            bail!("{bin} does not build:\n{}", tail.join("\n"));
        }
        bail!("{bin} does not build:\n{}", errors.join("\n"));
    };
    crate::work::mark_warm(project, &kind);
    let dir = project.state_dir().join("trial");
    std::fs::create_dir_all(&dir)?;
    let dest = dir.join(&bin);
    let tmp = dir.join(format!("{bin}.new"));
    let _ = std::fs::remove_file(&tmp);
    if std::fs::hard_link(&exe, &tmp).is_err() {
        std::fs::copy(&exe, &tmp)?;
    }
    std::fs::rename(&tmp, &dest)?;
    Ok((dest, ms))
}

/// The kept program of the project at `root`, when there is one: what hooks and commands run.
pub fn kept(root: &Path) -> Option<PathBuf> {
    let (_, bin) = program(root)?;
    let k = root.join(".nodewise/released").join(bin);
    k.is_file().then_some(k)
}

/// Builds the program, runs its `check --all --fresh` on the project, and keeps it when that
/// passes (the kept one before it stays as `<bin>.previous`). With `back`: the previous one
/// is kept again.
pub fn promote(project: &Project, back: bool) -> Result<String> {
    let (package, bin) = program(&project.root).context(
        "nodewise.toml names no program: add `[program] package = \"<package>\"` and `bin = \"<binary>\"`",
    )?;
    let dir = project.state_dir().join("released");
    let kept = dir.join(&bin);
    let previous = dir.join(format!("{bin}.previous"));
    if back {
        if !previous.is_file() {
            bail!("no previous {bin} is kept: nothing to go back to");
        }
        let swap = dir.join(format!("{bin}.swap"));
        std::fs::rename(&kept, &swap).ok();
        std::fs::rename(&previous, &kept)?;
        std::fs::rename(&swap, &previous).ok();
        return Ok(format!(
            "back to the previous {bin}: {} (the one it replaced is {})",
            kept.display(),
            previous.display()
        ));
    }
    // Its own build folder: the checks' copies build the code, never the program.
    nodewise_core::builddir::before(project, "promote");
    let env = project.build_env_for("promote");
    let queue = crate::work::queue_of(project);
    // A release build: every hook call runs the kept program.
    let features = crate::modules::feature_args(project, &package, &["--bin".into(), bin.clone()]);
    let mut args = vec![
        "build",
        "--release",
        "-p",
        package.as_str(),
        "--bin",
        bin.as_str(),
        "--message-format=json",
        "--keep-going",
    ];
    args.extend(features.iter().map(String::as_str));
    let (out, _, _) = crate::work::run_queued(project, "build program", true, |big| {
        let mut c = crate::work::queued(&queue, big, "cargo", &args);
        c.current_dir(&project.root).envs(env.iter().map(|(k, v)| (k, v)));
        c
    })?;
    nodewise_core::builddir::after(project, "promote");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let exe = stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["reason"] == "compiler-artifact" && v["target"]["name"] == bin.as_str())
        .find_map(|v| v["executable"].as_str().map(PathBuf::from));
    let Some(exe) = exe.filter(|_| out.status.success()) else {
        let errors: Vec<String> =
            crate::work::read_cargo_output(&stdout).0.iter().map(|e| e.rendered.clone()).collect();
        bail!("{bin} does not build; the kept one stays:\n{}", errors.join("\n"));
    };
    // The new program checks the whole project, reusing nothing.
    let run = std::process::Command::new(&exe)
        .args(["check", "--all", "--fresh"])
        .current_dir(&project.root)
        .output()
        .with_context(|| format!("running {}", exe.display()))?;
    if !run.status.success() {
        let text =
            format!("{}{}", String::from_utf8_lossy(&run.stdout), String::from_utf8_lossy(&run.stderr));
        let tail: Vec<&str> = text.lines().rev().take(20).collect::<Vec<_>>().into_iter().rev().collect();
        bail!(
            "the new {bin} does not pass its own check (--all --fresh); the kept one stays:\n{}",
            tail.join("\n")
        );
    }
    std::fs::create_dir_all(&dir)?;
    if kept.is_file() {
        std::fs::copy(&kept, &previous)?;
    }
    let tmp = dir.join(format!("{bin}.new"));
    std::fs::copy(&exe, &tmp)?;
    std::fs::rename(&tmp, &kept)?;
    let verdict = String::from_utf8_lossy(&run.stdout)
        .lines()
        .find(|l| l.contains(" checks: "))
        .unwrap_or("")
        .to_string();
    Ok(format!(
        "promoted: {} ({verdict}); the one before is {} (`nodewise promote --back` takes it back)",
        kept.display(),
        previous.display()
    ))
}
