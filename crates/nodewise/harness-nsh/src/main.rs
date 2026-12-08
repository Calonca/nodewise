//! `nodewise-harness`: the UI harness nodewise ships for Native Shell apps. One long-lived program that reads JSON requests on
//! stdin, one per line, and writes one JSON answer per line on stdout (logs go to stderr). The
//! protocol is in this crate's README.
//!
//! The tree and the events come from nsh's headless engine (`nsh_testing::Headless`), which runs
//! the stage of `nodewise_harness` with no window. Pictures come from `nodewise-painter`, the same stage on
//! the GTK platform on a private Xvfb (see `painter`).

mod painter;
mod tree;

use std::io::{BufRead, Write};
use std::time::Instant;

use nodewise_harness::{DEFAULT_SIZE, STAGE_ID, take_emitted, take_reply};
use nsh_core::geometry::{Points, Size};
use nsh_core::platform::Os;
use nsh_engine::EngineConfig;
use nsh_testing::Headless;
use serde_json::{Value, json};

/// The last scene rendered: what a picture draws and an event acts on.
struct Last {
    component: String,
    /// The component's node id (for a component from nodewise's list).
    id: Value,
    width: f32,
    height: f32,
    /// The component's measured size, which a picture shows.
    size: [f64; 2],
    /// The stand-in's size and elements, for the component `standin`.
    standin: Value,
    /// Its box lays it out in a row.
    row: Value,
}

struct Harness {
    app: Headless,
    viewport: (f32, f32),
    last: Option<Last>,
    painter: Option<painter::Painter>,
}

/// The last panic's message: a component that panics while it renders leaves no reply, and this
/// says why.
static LAST_PANIC: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn main() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        *LAST_PANIC.lock().unwrap_or_else(|e| e.into_inner()) = Some(info.to_string());
        default_hook(info);
    }));
    let started = Instant::now();
    let mut harness = match Harness::start() {
        Ok(h) => h,
        Err(why) => {
            answer(&json!({"ready": false, "error": why}));
            std::process::exit(1);
        }
    };
    answer(&json!({"ready": true, "ms": ms(started)}));
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let begun = Instant::now();
        let request: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                answer(&json!({"ok": false, "error": format!("not a JSON request: {e}")}));
                continue;
            }
        };
        let op = request["op"].as_str().unwrap_or("");
        let outcome = match op {
            "render" => harness.render(&request),
            "event" => harness.event(&request),
            "picture" => harness.picture(&request),
            "stop" => {
                harness.stop();
                answer(&json!({"ok": true}));
                return;
            }
            "" => Err("the request has no `op` (render, picture, event, stop)".into()),
            other => Err(format!("no op `{other}`: the ops are render, picture, event, stop")),
        };
        match outcome {
            Ok(mut v) => {
                v["ms"] = json!(ms(begun));
                // `ok` first, as the protocol shows it.
                let mut out = serde_json::Map::new();
                out.insert("ok".into(), json!(true));
                if let Value::Object(fields) = v {
                    out.extend(fields);
                }
                answer(&Value::Object(out));
            }
            Err(why) => answer(&json!({"ok": false, "error": why})),
        }
    }
    harness.stop();
}

fn answer(v: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

fn ms(since: Instant) -> f64 {
    (since.elapsed().as_secs_f64() * 100_000.0).round() / 100.0
}

impl Harness {
    fn start() -> Result<Harness, String> {
        let mut config = EngineConfig::new(nodewise_harness::root());
        // A desktop, as the app runs on.
        config.environment.os = Os::Linux;
        let mut app =
            Headless::start(config).map_err(|e| format!("the headless engine did not start: {e}"))?;
        app.first_render()?;
        let mut harness = Harness { app, viewport: (0.0, 0.0), last: None, painter: None };
        harness.viewport(DEFAULT_SIZE.0, DEFAULT_SIZE.1)?;
        Ok(harness)
    }

    fn viewport(&mut self, width: f32, height: f32) -> Result<(), String> {
        if self.viewport != (width, height) {
            self.app.set_viewport(Size { width: Points(width), height: Points(height) })?;
            self.viewport = (width, height);
        }
        Ok(())
    }

    /// `render`: a fresh state, the calls of `state` applied, the component `id` shown in a box of
    /// `width` x `height` (nodewise sends the app's window when the example names none).
    fn render(&mut self, request: &Value) -> Result<Value, String> {
        let mut scene = request.clone();
        let standin = request.get("standin").filter(|v| v.is_object()).cloned().unwrap_or(Value::Null);
        let component = if standin.is_null() {
            request["id"].as_str().or(request["component"].as_str()).unwrap_or("").to_owned()
        } else {
            "standin".to_owned()
        };
        scene["component"] = json!(component);
        // A stand-in's box is its declared size where that is a number.
        let side = |name: &str, i: usize, default: f32| {
            request[name].as_f64().or_else(|| standin["size"][i].as_f64()).map_or(default, |v| v as f32)
        };
        let width = side("width", 0, DEFAULT_SIZE.0);
        let height = side("height", 1, DEFAULT_SIZE.1);
        scene["width"] = json!(width);
        scene["height"] = json!(height);
        // The window holds the box, at least the app's default window.
        self.viewport(width.max(DEFAULT_SIZE.0).ceil(), height.max(DEFAULT_SIZE.1).ceil())?;
        take_reply();
        take_emitted();
        LAST_PANIC.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.app.send_host_event("render", scene.clone())?;
        // The stage registers its handler when the window mounts its content: a render that comes
        // before that finds none. Let the app settle and ask again (a render is a fresh scene, so
        // twice does no harm).
        let mut reply = take_reply();
        for _ in 0..3 {
            if reply.is_some() {
                break;
            }
            self.app.settle();
            self.app.catch_up();
            reply = take_reply();
            if reply.is_none() {
                self.app.send_host_event("render", scene.clone())?;
                reply = take_reply();
            }
        }
        let state = reply.unwrap_or_else(|| {
            Err(match LAST_PANIC.lock().unwrap_or_else(|e| e.into_inner()).take() {
                Some(p) => format!("the component panicked while it rendered: {p}"),
                None => "the stage did not answer the render".into(),
            })
        })?;
        let row = request["row"].clone();
        let id = request["id"].clone();
        self.last = Some(Last { component, id, width, height, size: [0.0, 0.0], standin, row });
        self.answer(state)
    }

    /// The answer to a render or an event: the component's size and tree, and the state.
    fn answer(&mut self, state: Value) -> Result<Value, String> {
        self.app.settle();
        self.app.catch_up();
        let tree = tree::read(self.app.screen(), STAGE_ID)?;
        if let Some(last) = &mut self.last {
            last.size = tree.size;
        }
        // The stage's box too: what an overlay (an absolute dropdown) must lie in.
        let stage = self.last.as_ref().map(|l| json!([l.width, l.height]));
        Ok(json!({"size": tree.size, "stage": stage, "tree": tree.root, "state": state}))
    }

    fn state(&mut self) -> Result<Value, String> {
        take_reply();
        self.app.send_host_event("report", Value::Null)?;
        take_reply().unwrap_or_else(|| Err("the stage did not report its state".into()))
    }

    /// `event`: a click, typing or a key on the last render.
    fn event(&mut self, request: &Value) -> Result<Value, String> {
        if self.last.is_none() {
            return Err("render something first: an event acts on the last render".into());
        }
        self.app.catch_up();
        LAST_PANIC.lock().unwrap_or_else(|e| e.into_inner()).take();
        let tree = tree::read(self.app.screen(), STAGE_ID)?;
        let target = &request["target"];
        match request["event"].as_str().unwrap_or("") {
            "click" => {
                let id = tree.find(target, request["nth"].as_u64(), tree::Purpose::Click)?;
                self.app.press(&format!("view:{id}"))?;
            }
            "type" => {
                let text = request["text"].as_str().ok_or("a `type` event needs `text`")?;
                let target = if target.is_null() { json!({"kind": "input"}) } else { target.clone() };
                let id = tree.find(&target, request["nth"].as_u64(), tree::Purpose::Type)?;
                let selector = format!("view:{id}");
                if request["replace"].as_bool().unwrap_or(false) {
                    self.app.clear(&selector)?;
                }
                self.app.type_text(&selector, text)?;
            }
            // The keyboard focus put in a field, for keys that act
            // differently while a field is being edited.
            "focus" => {
                let target = if target.is_null() { json!({"kind": "input"}) } else { target.clone() };
                let id = tree.find(&target, request["nth"].as_u64(), tree::Purpose::Type)?;
                // A field takes no press: typing nothing gives it the focus, as a keyboard does.
                self.app.type_text(&format!("view:{id}"), "")?;
            }
            "key" => {
                let key =
                    request["key"].as_str().ok_or("a `key` event needs `key` (escape, enter, a, ...)")?;
                self.app.press_key(&key_name(key))?;
            }
            "" => return Err("the request has no `event` (click, type, focus, key)".into()),
            other => return Err(format!("no event `{other}`: the events are click, type, focus, key")),
        }
        let state = self.state()?;
        let mut out = self.answer(state)?;
        // A stand-in sends the events its elements declare.
        out["emitted"] = json!(take_emitted());
        // A handler that panicked (the app goes on): said, not left to look like a wrong value.
        if let Some(p) = LAST_PANIC.lock().unwrap_or_else(|e| e.into_inner()).take() {
            out["panicked"] = json!(p);
        }
        Ok(out)
    }

    /// `picture`: the last render drawn by the GTK platform, saved as a PNG at `path`.
    fn picture(&mut self, request: &Value) -> Result<Value, String> {
        let path = request["path"].as_str().ok_or("a picture needs `path`")?;
        let last = self.last.as_ref().ok_or("render something first: a picture draws the last render")?;
        let path = std::path::absolute(path).map_err(|e| format!("{path}: {e}"))?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let scene = json!({
            "component": last.component,
            "id": last.id,
            "width": last.width,
            "height": last.height,
            // The whole box when asked (a named box, the app's root view), else what the component
            // measured.
            "crop": if request["whole"].as_bool() == Some(true) { json!([last.width, last.height]) } else { json!(last.size) },
            "standin": last.standin,
            "row": last.row,
            "restore": self.state()?,
            "path": path.display().to_string(),
        });
        if self.painter.is_none() {
            self.painter = Some(painter::Painter::start()?);
        }
        let painter = self.painter.as_mut().expect("started above");
        let painted = match painter.paint(&scene) {
            Ok(f) => f,
            Err(why) => {
                // A painter that failed may be gone: start again next time.
                self.painter = None;
                return Err(why);
            }
        };
        // The fields the render has must be the ones painted, or the picture is of another state.
        let tree = tree::read(self.app.screen(), STAGE_ID)?;
        let mut rendered = vec![];
        inputs(&tree.root, &mut rendered);
        if rendered.len() == painted.len() && rendered != painted {
            let _ = std::fs::remove_file(&path);
            return Err(format!(
                "the picture is of another state: its text fields hold {painted:?}, the render's {rendered:?}"
            ));
        }
        Ok(json!({"path": path.display().to_string()}))
    }

    fn stop(&mut self) {
        self.painter = None;
    }
}

/// The values of the inputs in a tree, in order.
fn inputs(v: &Value, out: &mut Vec<String>) {
    if v["kind"] == "input" {
        out.push(v["label"].as_str().unwrap_or("").to_owned());
    }
    for c in v["children"].as_array().into_iter().flatten() {
        inputs(c, out);
    }
}

/// The key names a request gives (`escape`), as the driver reads them (`Escape`).
fn key_name(key: &str) -> String {
    match key.to_ascii_lowercase().as_str() {
        "escape" | "esc" => "Escape".into(),
        "enter" | "return" => "Enter".into(),
        "backspace" => "Backspace".into(),
        "tab" => "Tab".into(),
        "space" => "Space".into(),
        "delete" => "Delete".into(),
        _ => key.to_owned(),
    }
}
