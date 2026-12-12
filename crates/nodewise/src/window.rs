//! `nodewise picture --window`: the real program, built with its window (GTK) and run headless in a
//! private Xvfb (its own display, nothing on any screen), shot after it settles. A
//! state line puts the program's state where the line says before the window shows
//! (`NODEWISE_START`, read by `nodewise_components::start`).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use nodewise_core::config::Project;

/// Builds the program and returns its path.
pub fn build(project: &Project) -> Result<PathBuf> {
    let Some(reg) = &project.rules.ui.registry else {
        bail!(
            "`nodewise picture --window` needs `[ui] kind = \"nsh\"` and its registry (`nodewise setup --ui nsh`)"
        )
    };
    let package = crate::modules::crates(project)
        .into_iter()
        .find(|(n, _)| n == &reg.krate)
        .map(|(_, c)| c.package.clone())
        .with_context(|| format!("no crate `{}` (`[ui.registry] krate`) in the workspace", reg.krate))?;
    crate::nshharness::write(project)?;
    let db = crate::index::open(project)?;
    nodewise_core::registry::write(project, &db)?;
    nodewise_core::builddir::before(project, "window");
    // Its own build folder: the program has the `desktop` feature, the harness's copy of the app not;
    // in one folder the app's library (no hash in its name) would be linked across the two.
    let mut env = project.build_env_for("window");
    env.push((
        "NODEWISE_PROFILE".into(),
        project.rules.build.profile.clone().unwrap_or_else(|| "dev".into()),
    ));
    env.push((
        "NODEWISE_COMPONENTS".into(),
        nodewise_core::registry::path(project).to_string_lossy().to_string(),
    ));
    let queue = crate::work::queue_of(project);
    let script = project.state_dir().join("harness").join("window.sh").to_string_lossy().to_string();
    let (out, _, _) = crate::work::keeping_lock(project, || {
        crate::work::run_queued(project, "build program", !crate::work::is_warm(project, "window"), |big| {
            let mut c = crate::work::queued(&queue, big, &script, &[package.as_str()]);
            c.current_dir(&project.root).envs(env.iter().map(|(k, v)| (k, v)));
            c
        })
    })?;
    nodewise_core::builddir::after(project, "window");
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() {
        let err = format!("{}\n{stdout}", String::from_utf8_lossy(&out.stderr));
        let lines: Vec<&str> = err.lines().filter(|l| !l.trim().is_empty()).collect();
        let first =
            lines.iter().position(|l| l.starts_with("error")).unwrap_or(lines.len().saturating_sub(20));
        bail!("the program does not build:\n{}", lines[first..].join("\n"));
    }
    crate::work::mark_warm(project, "window");
    let exes: Vec<&str> = stdout.lines().filter_map(|l| l.strip_prefix("nodewise: program ")).collect();
    match exes.as_slice() {
        [one] => Ok(PathBuf::from(one)),
        [] => bail!(
            "{package} has no program: its Cargo.toml needs a [[bin]] (with the feature `desktop`); `nodewise setup --ui nsh` makes one"
        ),
        many => Ok(PathBuf::from(many[0])),
    }
}

/// Runs `exe` on a private Xvfb of `size`, makes the state `calls` (name and arguments), waits
/// `wait`, and saves a picture at `out`.
pub fn shoot(
    project: &Project,
    exe: &Path,
    calls: &[Vec<String>],
    size: (u32, u32),
    wait: Duration,
    out: &Path,
) -> Result<()> {
    let dir = project.state_dir().join(format!("window-run-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("data"))?;
    // A caret that blinks keeps two shots from being the same: it stays lit.
    std::fs::create_dir_all(dir.join("config/gtk-4.0"))?;
    std::fs::write(dir.join("config/gtk-4.0/settings.ini"), "[Settings]\ngtk-cursor-blink=false\n")?;
    // Xvfb keeps its screen in a file of `fb` (XWD), read for each shot.
    std::fs::create_dir_all(dir.join("fb"))?;
    let mut xvfb = Command::new("Xvfb");
    xvfb.env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .args([
            "-displayfd",
            "1",
            "-screen",
            "0",
            &format!("{}x{}x24", size.0, size.1),
            "-nolisten",
            "tcp",
            "-fbdir",
        ])
        .arg(dir.join("fb"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    dies_with_us(&mut xvfb);
    let mut xvfb =
        Gone(xvfb.spawn().context("Xvfb did not start (the private display the program is shot on)")?);
    let said_display = xvfb.0.stdout.take().context("Xvfb gave no output")?;
    let mut number = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(said_display), &mut number)?;
    let display = format!(":{}", number.trim());
    if number.trim().is_empty() {
        bail!("Xvfb did not say its display");
    }
    let fb = dir.join("fb/Xvfb_screen0");
    let start: String = calls.iter().map(|c| c.join("\u{1f}") + "\n").collect();
    // Inside a toolbox the GTK runtime is on the host.
    let mut command = if Path::new("/run/.toolboxenv").exists() {
        let mut c = Command::new("flatpak-spawn");
        c.arg("--host").arg("env");
        c
    } else {
        Command::new("env")
    };
    let app_log = std::fs::File::create(dir.join("app.log"))?;
    command
        .arg("WAYLAND_DISPLAY=")
        .arg("GDK_BACKEND=x11")
        .arg(format!("DISPLAY={display}"))
        .arg(format!("XDG_DATA_HOME={}", dir.join("data").display()))
        .arg(format!("XDG_CONFIG_HOME={}", dir.join("config").display()))
        .arg("DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent/nodewise-window-bus")
        .arg("GTK_A11Y=none")
        .arg(format!("NODEWISE_START={start}"))
        .arg(exe)
        .stdin(Stdio::null())
        .stdout(app_log.try_clone()?)
        .stderr(app_log);
    dies_with_us(&mut command);
    // The desktop before the program: a shot the same as this one is not of the window.
    let desktop = screenshot(&fb, &dir, "desktop")?.0.map(|(_, b)| b);
    let mut app = Gone(command.spawn().with_context(|| format!("{} did not start", exe.display()))?);
    // Shots from half a second on, a quarter second apart, until two in a row are the same (the
    // window is up and still), or `wait` has gone by: the last one then.
    let begun = Instant::now();
    std::thread::sleep(Duration::from_millis(500).min(wait));
    let mut last: Option<Shot> = None;
    let mut said;
    // No window manager: the window is put at the corner and given the screen, as a kiosk would.
    let mut fitted = false;
    let png = loop {
        if !fitted {
            fitted = Command::new("xdotool")
                .env("DISPLAY", &display)
                .args([
                    "search",
                    "--onlyvisible",
                    "--name",
                    ".*",
                    "windowmove",
                    "%@",
                    "0",
                    "0",
                    "windowsize",
                    "%@",
                    &size.0.to_string(),
                    &size.1.to_string(),
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !fitted {
                std::thread::sleep(Duration::from_millis(50));
                if begun.elapsed() < wait {
                    continue;
                }
            }
        }
        if let Ok(Some(status)) = app.0.try_wait() {
            let tail = std::fs::read_to_string(dir.join("app.log")).unwrap_or_default();
            let tail: Vec<&str> = tail.lines().rev().take(15).collect::<Vec<_>>().into_iter().rev().collect();
            bail!("the program ended before its picture ({status}):\n{}", tail.join("\n"));
        }
        let (now, why) = screenshot(&fb, &dir, &format!("shot-{}", begun.elapsed().as_millis()))?;
        said = why;
        // Still, and not the empty desktop: the window is up.
        let still =
            matches!((&last, &now), (Some((_, a)), Some((_, b))) if a == b && Some(b) != desktop.as_ref());
        if now.is_some() {
            last = now;
        }
        if still || begun.elapsed() >= wait {
            break last.map(|(p, _)| p);
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    drop(app);
    drop(xvfb);
    // A call of the line that failed: the picture is of another state.
    let log = std::fs::read_to_string(dir.join("app.log")).unwrap_or_default();
    let failed: Vec<&str> = log.lines().filter_map(|l| l.strip_prefix("nodewise-start-failed: ")).collect();
    if !failed.is_empty() {
        bail!("the state of the line was not made, so no picture: {}", failed.join("; "));
    }
    if calls.iter().any(|c| !matches!(c[0].as_str(), "new" | "default"))
        && !log.lines().any(|l| l == "nodewise-start-done")
    {
        bail!(
            "the program did not make the line's state: its `App` must call `nodewise_components::start(state)` on the state it shows (`nodewise setup --ui nsh` writes it so)"
        );
    }
    let Some(png) = png else {
        bail!("no picture was taken: {said}");
    };
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::rename(&png, out).or_else(|_| std::fs::copy(&png, out).map(|_| ()))?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// A picture's file and its bytes.
type Shot = (PathBuf, Vec<u8>);

/// One shot of the display at `socket`, in `dir/<name>`: the file and its bytes, and what the
/// screenshooter said.
fn screenshot(fb: &Path, dir: &Path, name: &str) -> Result<(Option<Shot>, String)> {
    let bytes = match std::fs::read(fb) {
        Ok(b) => b,
        Err(e) => return Ok((None, format!("Xvfb's screen file {}: {e}", fb.display()))),
    };
    let (w, h, rgba) = match xwd_rgba(&bytes) {
        Ok(v) => v,
        Err(e) => return Ok((None, format!("{e:#}"))),
    };
    let mut png = vec![];
    {
        let mut enc = png::Encoder::new(&mut png, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()?.write_image_data(&rgba)?;
    }
    let at = dir.join(format!("{name}.png"));
    std::fs::write(&at, &png)?;
    Ok((Some((at, png)), String::new()))
}

/// The pixels of an XWD image (Xvfb's `-fbdir` screen file) as RGBA: its width, height and bytes.
/// 24 or 32 bits a pixel, in either byte order, colours by the masks of its header.
fn xwd_rgba(b: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    let field = |i: usize| -> Result<u32> {
        b.get(i * 4..i * 4 + 4)
            .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
            .context("an XWD header cut short")
    };
    let header = field(0)? as usize;
    if field(1)? != 7 {
        bail!("not an XWD (version 7) image");
    }
    let (w, h) = (field(4)?, field(5)?);
    let msb = field(7)? == 1;
    let bpp = field(11)? as usize;
    let line = field(12)? as usize;
    let masks = [field(14)?, field(15)?, field(16)?];
    let colours = field(19)? as usize;
    if bpp != 24 && bpp != 32 {
        bail!("an XWD image of {bpp} bits a pixel");
    }
    let start = header + colours * 12;
    let need = start + line * h as usize;
    if b.len() < need {
        bail!("an XWD image cut short ({} of {need} bytes)", b.len());
    }
    let shift = |m: u32| m.trailing_zeros();
    let mut out = Vec::with_capacity(w as usize * h as usize * 4);
    for y in 0..h as usize {
        let row = &b[start + y * line..];
        for x in 0..w as usize {
            let p = &row[x * bpp / 8..x * bpp / 8 + bpp / 8];
            let v = match (bpp, msb) {
                (32, false) => u32::from_le_bytes([p[0], p[1], p[2], p[3]]),
                (32, true) => u32::from_be_bytes([p[0], p[1], p[2], p[3]]),
                (_, false) => u32::from_le_bytes([p[0], p[1], p[2], 0]),
                (_, true) => u32::from_be_bytes([0, p[0], p[1], p[2]]),
            };
            for m in masks {
                out.push(((v & m) >> shift(m)) as u8);
            }
            out.push(255);
        }
    }
    Ok((w, h, out))
}

fn dies_with_us(c: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: prctl is async-signal-safe; nothing else runs between fork and exec.
    unsafe {
        c.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
}

/// A child killed when it goes out of scope.
struct Gone(std::process::Child);

impl Drop for Gone {
    fn drop(&mut self) {
        // SIGTERM first: `flatpak-spawn` passes it on to the program on the host, SIGKILL it cannot.
        // SAFETY: a plain kill(2) of our own child.
        unsafe {
            libc::kill(self.0.id() as libc::pid_t, libc::SIGTERM);
        }
        let begun = Instant::now();
        while begun.elapsed() < Duration::from_secs(2) {
            if let Ok(Some(_)) = self.0.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
