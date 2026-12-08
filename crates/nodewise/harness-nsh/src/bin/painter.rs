//! `nodewise-painter`: the harness's stage on the GTK platform, to draw pictures. `nodewise-harness`
//! starts it on a private Xvfb. It reads one JSON scene per line on stdin (the stage's
//! `render` data plus `path`), shows it, saves a PNG of the stage's box at `path`, and answers one
//! line: `{"ok":true}` or `{"ok":false,"error":...}`. It ends when stdin closes.

use std::io::{BufRead, Write};
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use nodewise_harness::{SCENES, take_reply};
use nsh_platform_linux as platform;
use platform::gtk4::{self as gtk, gdk, glib, prelude::*};
use serde_json::{Value, json};

/// Scenes painted so far by this painter.
static PAINTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn main() {
    let host = nsh_engine::HostChannel::default();
    let channel = host.clone();
    std::thread::spawn(move || serve(&channel));
    let mut options = platform::AppOptions {
        title: "nodewise-harness".to_owned(),
        app_id: "dev.nodewise.painter".to_owned(),
        ..Default::default()
    };
    options.host = host;
    options.size = (1600, 1200);
    let _ = platform::run_app(platform::AppSource::Rust(nodewise_harness::root()), options);
}

fn serve(host: &nsh_engine::HostChannel) {
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let reply = match paint(host, &line) {
            Ok(fields) => json!({"ok": true, "fields": fields}),
            Err(why) => json!({"ok": false, "error": why}),
        };
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{reply}");
        let _ = out.flush();
    }
    std::process::exit(0);
}

/// Paints a scene; returns what the window's text fields hold, as drawn (the rest of the text is
/// drawn by the engine, from the state the harness checks was put back).
fn paint(host: &nsh_engine::HostChannel, line: &str) -> Result<Vec<String>, String> {
    let mut scene: Value = serde_json::from_str(line).map_err(|e| format!("not JSON: {e}"))?;
    let path = scene["path"].as_str().ok_or("no `path`")?.to_owned();
    let width = scene["width"].as_f64().unwrap_or(760.0) as f32;
    let height = scene["height"].as_f64().unwrap_or(540.0) as f32;
    // The component's measured size, else the whole box.
    let crop = |i: usize, all: f32| scene["crop"][i].as_f64().map_or(all, |v| (v as f32).clamp(1.0, all));
    let (width, height) = (crop(0, width), crop(1, height));
    scene.as_object_mut().map(|o| o.remove("path"));
    let before = SCENES.load(Ordering::SeqCst);
    take_reply();
    host.send("render", scene)?;
    // The stage takes the event once the app runs (events wait for it).
    let begun = Instant::now();
    loop {
        if let Some(Err(why)) = take_reply() {
            return Err(why);
        }
        if SCENES.load(Ordering::SeqCst) > before {
            break;
        }
        if begun.elapsed() > Duration::from_secs(20) {
            return Err("the stage did not take the scene within 20 s".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let (tx, rx) = mpsc::channel();
    // A fresh painter's window takes a moment to apply its first styles; later scenes, a frame.
    let first = PAINTED.fetch_add(1, Ordering::SeqCst) == 0;
    let settle = Duration::from_millis(if first { 120 } else { 20 });
    glib::MainContext::default().invoke(move || shoot_when_shown(tx, width, height, settle, Instant::now()));
    let png =
        rx.recv_timeout(Duration::from_secs(20)).map_err(|_| "the window drew no picture".to_owned())??;
    std::fs::write(&path, png).map_err(|e| format!("{path}: {e}"))?;
    let (tx, rx) = mpsc::channel();
    glib::MainContext::default().invoke(move || {
        let mut out = vec![];
        if let Some(w) = window() {
            fields(w.upcast_ref::<gtk::Widget>(), &mut out);
        }
        let _ = tx.send(out);
    });
    rx.recv_timeout(Duration::from_secs(5)).map_err(|_| "the window did not say what its fields hold".to_owned())
}

/// The texts of the `gtk::Text` fields under `w`, in order.
fn fields(w: &gtk::Widget, out: &mut Vec<String>) {
    if let Some(t) = w.downcast_ref::<gtk::Text>() {
        out.push(t.text().to_string());
    }
    let mut c = w.first_child();
    while let Some(k) = c {
        fields(&k, out);
        c = k.next_sibling();
    }
}

/// On the main thread: once the window is there and has had a moment to apply the scene's views,
/// draws the stage's box.
fn shoot_when_shown(tx: mpsc::Sender<Result<Vec<u8>, String>>, width: f32, height: f32, settle: Duration, since: Instant) {
    glib::timeout_add_local_once(settle, move || match window() {
        Some(window) => {
            no_caret(&window);
            shoot_until_still(tx, window, width, height, None, Instant::now())
        }
        None if since.elapsed() < Duration::from_secs(15) => shoot_when_shown(tx, width, height, settle, since),
        None => {
            let _ = tx.send(Err("the stage's window did not open".into()));
        }
    });
}

/// Draws the box again every 25 ms until two drawings in a row are the same, so a picture never
/// catches the window half way through applying a style (the first scene of a fresh painter, on a
/// busy machine, sometimes lacked the window's background). Gives the last one after 3 s.
fn shoot_until_still(
    tx: mpsc::Sender<Result<Vec<u8>, String>>,
    window: gtk::Window,
    width: f32,
    height: f32,
    last: Option<Vec<u8>>,
    since: Instant,
) {
    let (texture, now) = match shot(&window, width, height) {
        Ok(t) => t,
        Err(why) => {
            let _ = tx.send(Err(why));
            return;
        }
    };
    // Compared as pixels; encoded once, when still.
    if last.as_ref() == Some(&now) || since.elapsed() > Duration::from_secs(3) {
        let _ = tx.send(Ok(texture.save_to_png_bytes().to_vec()));
        return;
    }
    glib::timeout_add_local_once(Duration::from_millis(25), move || {
        shoot_until_still(tx, window, width, height, Some(now), since)
    });
}

/// Text fields draw no caret: the window has the keyboard focus on a display with no window
/// manager, and a caret blinks (a picture would catch it on or off).
fn no_caret(window: &gtk::Window) {
    thread_local!(static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    if DONE.with(|d| d.replace(true)) {
        return;
    }
    let css = gtk::CssProvider::new();
    #[allow(deprecated)]
    css.load_from_data("* { caret-color: transparent; }");
    gtk::style_context_add_provider_for_display(&WidgetExt::display(window), &css, gtk::STYLE_PROVIDER_PRIORITY_USER);
}

/// The window the stage shows in.
fn window() -> Option<gtk::Window> {
    gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Window>().ok())
        .find(|w| w.is_visible() && w.child().is_some() && w.title().as_deref() == Some("nodewise-harness"))
}

/// The window's content's top left `width` x `height` (where the stage is), and its pixels.
fn shot(window: &gtk::Window, width: f32, height: f32) -> Result<(gdk::Texture, Vec<u8>), String> {
    let child = window.child().ok_or("the window shows nothing")?;
    window.allocate(window.width(), window.height(), -1, None);
    let scale = window.scale_factor().max(1) as f32;
    let snapshot = gtk::Snapshot::new();
    snapshot.scale(scale, scale);
    let origin =
        child.compute_point(window, &gtk::graphene::Point::zero()).unwrap_or_else(gtk::graphene::Point::zero);
    snapshot.translate(&gtk::graphene::Point::new(-origin.x(), -origin.y()));
    window.snapshot_child(&child, &snapshot);
    let bounds = gtk::graphene::Rect::new(0.0, 0.0, width * scale, height * scale);
    let node = snapshot
        .to_node()
        .unwrap_or_else(|| gtk::gsk::ColorNode::new(&gdk::RGBA::TRANSPARENT, &bounds).upcast());
    let renderer = window.renderer().ok_or("the window has no renderer")?;
    let texture = renderer.render_texture(&node, Some(&bounds));
    let stride = texture.width() as usize * 4;
    let mut pixels = vec![0u8; stride * texture.height() as usize];
    texture.download(&mut pixels, stride);
    Ok((texture, pixels))
}
