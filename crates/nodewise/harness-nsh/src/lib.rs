//! The stage both programs of the harness run: an app whose one window shows one component of the
//! app, in a box of the size asked, with the app's state built from a list of method calls (or
//! restored from a state read before). The embedding program asks for a scene with the host event
//! `render` and reads the outcome from [`take_reply`]. Everything about the app comes from the list
//! nodewise writes into it (`nodewise_components`): its state type, how to make one, its components, its
//! methods and fields.
//!
//! `nodewise-harness` runs the stage on nsh's headless engine (the tree, the events); `nodewise-painter`
//! runs the same stage on the GTK platform, to draw pictures.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use app::nodewise_components::{self as cc, J, State};
use nsh_core::JsonValue;
use nsh_core::element::Root;
use nsh_core::element::{desktop, input};
use nsh_core::prelude::*;
use serde_json::{Value, json};

/// The box a component gets when the request names no size (nodewise sends the app's window).
pub const DEFAULT_SIZE: (f32, f32) = (760.0, 540.0);

/// The test id of the box the component is in.
pub const STAGE_ID: &str = "harness-stage";

/// What the last `render` or `report` event came to: the app's state, or what was wrong.
static REPLY: Mutex<Option<Result<Value, String>>> = Mutex::new(None);

/// The events the stand-in sent since they were last taken.
static EMITTED: Mutex<Vec<Value>> = Mutex::new(Vec::new());

/// The events the shown component sent since the last call (only a stand-in sends any).
pub fn take_emitted() -> Vec<Value> {
    std::mem::take(&mut *EMITTED.lock().unwrap_or_else(|e| e.into_inner()))
}

/// How many scenes the stage has shown (the painter waits for the next one).
pub static SCENES: AtomicU64 = AtomicU64::new(0);

/// The outcome of the last host event the stage handled, once (`None` if it has not run yet).
pub fn take_reply() -> Option<Result<Value, String>> {
    REPLY.lock().unwrap_or_else(|e| e.into_inner()).take()
}

fn reply(outcome: Result<Value, String>) {
    *REPLY.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
}

/// The app's root: the stage in a window.
pub fn root() -> Root {
    Root::of::<Stage>()
}

/// What the stage shows.
#[derive(Clone)]
struct Scene {
    component: String,
    /// The component's node id, as nodewise sends it: how the list nodewise writes names it.
    id: String,
    width: f32,
    height: f32,
    state: State,
    /// For the component `standin`: its size and elements.
    standin: Option<Value>,
    /// Its box lays it out in a row (as its parent in the app does), else in a column.
    row: bool,
}

#[component]
fn Stage() -> impl IntoElement {
    desktop::window()
        .id("main")
        .title("nodewise-harness".to_owned())
        .default_size(size(px(1600.0), px(1200.0)))
        .content(move || {
            let scene: Rc<RefCell<Option<Scene>>> = Rc::new(RefCell::new(None));
            let shown = signal(0_u64);
            {
                let scene = scene.clone();
                on_host_event("render", move |data: &JsonValue| match make_scene(data) {
                    Ok(made) => {
                        let state = state_of(&made.state);
                        *scene.borrow_mut() = Some(made);
                        shown.update(|n| *n += 1);
                        SCENES.fetch_add(1, Ordering::SeqCst);
                        reply(Ok(state));
                    }
                    Err(why) => reply(Err(why)),
                });
            }
            {
                let scene = scene.clone();
                on_host_event("report", move |_: &JsonValue| {
                    reply(match scene.borrow().as_ref() {
                        Some(s) => Ok(state_of(&s.state)),
                        None => Err("nothing was rendered yet".into()),
                    })
                });
            }
            dynamic(move || {
                shown.get();
                let scene = scene.borrow().clone()?;
                Some(show(scene))
            })
        })
}

fn show(scene: Scene) -> View {
    let part = match scene.standin.as_ref() {
        Some(spec) => standin(spec, scene.width, scene.height),
        // `make_scene` made sure the list has it.
        None => cc::render(&scene.id, scene.state).unwrap_or_else(view),
    };
    let stage = view().test_id(STAGE_ID);
    let stage = if scene.row { stage.flex_row() } else { stage.flex_col() };
    stage.w(px(scene.width)).h(px(scene.height)).child(part)
}

/// The scene a `render` event asks for: `id` (the component's node id), `width`, `height`, `row`,
/// and `state` (a list of method calls) or `restore` (a state as [`state_of`] gives it); or
/// `standin` (a stand-in's size and elements) in place of a component.
fn make_scene(data: &Value) -> Result<Scene, String> {
    let standin = data.get("standin").filter(|v| v.is_object()).cloned();
    let id = data["id"].as_str().unwrap_or("").to_owned();
    if standin.is_none() && !cc::COMPONENTS.contains(&id.as_str()) {
        return Err(format!(
            "no component `{id}` in nodewise's list (.nodewise/components.rs): the list holds {}",
            cc::COMPONENTS.join(", ")
        ));
    }
    let component = if standin.is_some() { "standin".to_owned() } else { id.clone() };
    let width = dimension(data, "width", DEFAULT_SIZE.0)?;
    let height = dimension(data, "height", DEFAULT_SIZE.1)?;
    let state = cc::new_state();
    if let Some(saved) = data.get("restore").filter(|v| !v.is_null()) {
        cc::state_put(state, &to_j(saved)).map_err(|e| format!("restore: {e}"))?;
        // What was put back must read back the same, or the picture would be of another state.
        let back = from_j(&cc::state_get(state));
        if &back != saved {
            let differ: Vec<String> = match (saved, &back) {
                (Value::Object(a), Value::Object(b)) => a.iter().filter(|(k, v)| b.get(*k) != Some(*v)).map(|(k, _)| k.clone()).collect(),
                _ => vec!["the state".into()],
            };
            return Err(format!("restore: the state could not be put back ({} read back otherwise), so no picture of it can be made", differ.join(", ")));
        }
    } else {
        apply_calls(state, data.get("state").unwrap_or(&Value::Null))?;
    }
    let row = data["row"].as_bool().unwrap_or(false);
    Ok(Scene { component, id, width, height, state, standin, row })
}

fn dimension(data: &Value, name: &str, default: f32) -> Result<f32, String> {
    match data.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => match v.as_f64() {
            Some(n) if n > 0.0 && n <= 4000.0 => Ok(n as f32),
            _ => Err(format!("`{name}` must be a number of pixels from 1 to 4000, not {v}")),
        },
    }
}

/// Applies the state's method calls in order: `["new"]` first (a fresh state, as `make_scene` has
/// it), then `["edit", "2+3"]`, `["converter.edit", "12"]`: any method nodewise lists.
fn apply_calls(state: State, calls: &Value) -> Result<(), String> {
    let calls = match calls {
        Value::Null => return Ok(()),
        Value::Array(calls) => calls,
        other => return Err(format!("`state` must be a list of calls like [\"edit\",\"2+\"], not {other}")),
    };
    for (i, call) in calls.iter().enumerate() {
        let parts = call.as_array().ok_or_else(|| format!("state call {i}: {call} is not a list"))?;
        let name = parts.first().and_then(Value::as_str).unwrap_or("");
        if matches!(name, "new" | "default") && i == 0 && parts.len() == 1 {
            continue;
        }
        let args: Vec<J> = parts[1..].iter().map(to_j).collect();
        match cc::call(state, name, &args) {
            Some(r) => r.map_err(|e| format!("state call {i}: `{name}`: {e}"))?,
            None => {
                return Err(format!(
                    "state call {i}: no method `{name}`: the methods nodewise lists are {}",
                    cc::METHODS.join(", ")
                ));
            }
        }
    }
    Ok(())
}

/// A JSON value as the state's own value type (nodewise writes it; the app has no serde).
fn to_j(v: &Value) -> J {
    match v {
        Value::Null => J::Null,
        Value::Bool(b) => J::Bool(*b),
        Value::Number(n) => J::Num(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => J::Str(s.clone()),
        Value::Array(xs) => J::List(xs.iter().map(to_j).collect()),
        Value::Object(m) => J::Obj(m.iter().map(|(k, v)| (k.clone(), to_j(v))).collect()),
    }
}

fn from_j(j: &J) -> Value {
    match j {
        J::Null => Value::Null,
        J::Bool(b) => json!(b),
        // Whole numbers as integers, as the fields hold them.
        J::Num(n) if n.fract() == 0.0 && n.abs() < 9e15 => json!(*n as i64),
        J::Num(n) => json!(n),
        J::Str(s) => json!(s),
        J::List(xs) => Value::Array(xs.iter().map(from_j).collect()),
        J::Obj(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), from_j(v))).collect()),
    }
}

/// The state as the checks read it: every field nodewise can read, nested states too.
pub fn state_of(state: &State) -> Value {
    from_j(&cc::state_get(*state))
}

/// A stand-in component: a plain box of the declared `size` (each side a number of pixels, or
/// `"fill"` for the box's), showing the declared `elements` one under another. A button or an item
/// whose element has `emits` (`{"event": name, "value": v}`) sends it when clicked.
fn standin(spec: &Value, box_width: f32, box_height: f32) -> View {
    let side = |i: usize, all: f32| spec["size"][i].as_f64().map_or(all, |v| v as f32);
    let mut out = view()
        .flex_col()
        .gap(px(8.0))
        .p(px(8.0))
        .w(px(side(0, box_width)))
        .h(px(side(1, box_height)))
        .bg(rgb(0xeeeeee))
        .border(px(1.0))
        .border_color(rgb(0x999999));
    let min = spec["min_button"].as_f64().unwrap_or(0.0) as f32;
    for element in spec["elements"].as_array().into_iter().flatten() {
        out = out.child(standin_element(element, min));
    }
    out
}

/// One element of a stand-in; `min` is the smallest side of a button (the project's layout rules).
fn standin_element(element: &Value, min: f32) -> View {
    let kind = element["kind"].as_str().unwrap_or("view");
    let label = element["label"].as_str().unwrap_or("").to_owned();
    match kind {
        "button" | "item" => pressable(label, element.get("emits").cloned(), min),
        "text" => view().child(text(label)),
        "input" => view().child(input().value(signal(label))),
        "list" => {
            let mut items = view().flex_col().gap(px(4.0));
            match element.get("items") {
                Some(Value::Array(list)) => {
                    for item in list {
                        let label = item["label"].as_str().unwrap_or("").to_owned();
                        items = items.child(pressable(label, item.get("emits").cloned(), min));
                    }
                }
                Some(n) => {
                    for i in 0..n.as_u64().unwrap_or(0) {
                        items = items.child(pressable(format!("Item {}", i + 1), None, min));
                    }
                }
                None => {}
            }
            view().flex_1().child(scroll().flex_1().child(items))
        }
        _ => {
            let mut out =
                if kind == "row" { view().flex_row().gap(px(8.0)) } else { view().flex_col().gap(px(8.0)) };
            for child in element["children"].as_array().into_iter().flatten() {
                out = out.child(standin_element(child, min));
            }
            out
        }
    }
}

fn pressable(label: String, emits: Option<Value>, min: f32) -> View {
    view()
        .min_w(px(min))
        .min_h(px(min))
        .px(px(12.0))
        .py(px(6.0))
        .rounded(px(6.0))
        .bg(rgb(0xdddddd))
        .on_press(move |_: &PressEvent| {
            if let Some(e) = &emits {
                EMITTED.lock().unwrap_or_else(|e| e.into_inner()).push(e.clone());
            }
        })
        .child(text(label))
}
