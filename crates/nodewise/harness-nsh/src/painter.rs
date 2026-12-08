//! Pictures. nsh's headless engine draws nothing (its screenshot needs a real platform), so a
//! picture is drawn by `nodewise-painter`, the same stage on the GTK platform, on a private Xvfb (any
//! Linux machine has it; nothing on any screen). Both start at the first picture and
//! stay until the harness stops; each picture is one JSON line to the painter and one back.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

/// The size of the display's screen: the largest picture.
pub const OUTPUT: (u32, u32) = (1600, 1200);

pub struct Painter {
    display: Child,
    painter: Child,
    to: Option<ChildStdin>,
    from: BufReader<ChildStdout>,
    /// The folder of the run (the painter's data home).
    dir: PathBuf,
}

impl Painter {
    pub fn start() -> Result<Painter, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let bin = exe.with_file_name("nodewise-painter");
        if !bin.exists() {
            return Err(format!(
                "pictures need {} next to the harness: nodewise builds it with the harness",
                bin.display()
            ));
        }
        let dir = exe.parent().unwrap_or(Path::new(".")).join(format!("harness-run-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("data")).map_err(|e| format!("{}: {e}", dir.display()))?;
        let mut display = Command::new("Xvfb");
        display
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            // It writes the number of the display it took, then a line end.
            .args(["-displayfd", "1", "-screen", "0", &format!("{}x{}x24", OUTPUT.0, OUTPUT.1), "-nolisten", "tcp"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        dies_with_us(&mut display);
        let mut display = display
            .spawn()
            .map_err(|e| format!("Xvfb (the private display pictures are drawn on) did not start: {e}"))?;
        let said = display.stdout.take().expect("piped");
        let mut display = Kill(Some(display));
        let mut number = String::new();
        BufReader::new(said).read_line(&mut number).map_err(|e| e.to_string())?;
        let number = number.trim().to_owned();
        if number.is_empty() {
            return Err("Xvfb did not say its display".into());
        }
        // Inside a toolbox the GTK runtime is on the host.
        let mut command = if Path::new("/run/.toolboxenv").exists() {
            let mut c = Command::new("flatpak-spawn");
            c.arg("--host").arg("env");
            c
        } else {
            Command::new("env")
        };
        command
            .arg("WAYLAND_DISPLAY=")
            .arg("GDK_BACKEND=x11")
            .arg(format!("DISPLAY=:{number}"))
            .arg(format!("XDG_DATA_HOME={}", dir.join("data").display()))
            .arg("DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent/nodewise-harness-bus")
            .arg("GTK_A11Y=none")
            .arg(&bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        dies_with_us(&mut command);
        let mut painter = command.spawn().map_err(|e| format!("{} did not start: {e}", bin.display()))?;
        let to = painter.stdin.take().expect("piped");
        let from = BufReader::new(painter.stdout.take().expect("piped"));
        Ok(Painter { display: display.0.take().expect("set"), painter, to: Some(to), from, dir })
    }

    /// Draws `scene` (the stage's `render` data plus `path`) and saves it.
    /// Returns what the painted window's text fields hold.
    pub fn paint(&mut self, scene: &Value) -> Result<Vec<String>, String> {
        let width = scene["width"].as_f64().unwrap_or(0.0);
        let height = scene["height"].as_f64().unwrap_or(0.0);
        if width > f64::from(OUTPUT.0) || height > f64::from(OUTPUT.1) {
            return Err(format!("a picture is at most {}x{} pixels", OUTPUT.0, OUTPUT.1));
        }
        let to = self.to.as_mut().expect("open until dropped");
        writeln!(to, "{scene}").and_then(|_| to.flush()).map_err(|e| format!("the painter is gone: {e}"))?;
        let mut line = String::new();
        let n = self.from.read_line(&mut line).map_err(|e| format!("the painter is gone: {e}"))?;
        if n == 0 {
            return Err("the painter stopped (its log is on stderr)".into());
        }
        let reply: Value =
            serde_json::from_str(&line).map_err(|e| format!("the painter said {line:?}: {e}"))?;
        if reply["ok"].as_bool() == Some(true) {
            Ok(reply["fields"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default())
        } else {
            Err(format!("the painter: {}", reply["error"].as_str().unwrap_or("failed")))
        }
    }
}

impl Drop for Painter {
    fn drop(&mut self) {
        // The painter ends when its stdin closes; the display is stopped.
        drop(self.to.take());
        let begun = Instant::now();
        while begun.elapsed() < Duration::from_secs(3) {
            if let Ok(Some(_)) = self.painter.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.painter.kill();
        let _ = self.painter.wait();
        let _ = self.display.kill();
        let _ = self.display.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The child is killed when the harness ends, however it ends (nodewise ends the harness's whole
/// process group too; this covers a harness killed alone).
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

/// Kills the child if the start fails half way.
struct Kill(Option<Child>);

impl Drop for Kill {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}
