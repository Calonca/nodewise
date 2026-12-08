//! The calculator's window: the line with its result, the keypad, and the history.

mod calculator;
mod history;
mod keypad;
mod look;
mod script;

use nsh_core::desktop::WindowAttributes;
use nsh_core::element::{desktop, input};
use nsh_core::prelude::*;

pub use calculator::{Calculator, Entry, Key};

/// What nodewise writes for its UI harness (`[ui.registry]` in nodewise.toml): the components, the state's
/// methods and fields. Empty when built without nodewise.
#[doc(hidden)]
pub mod nodewise_components {
    #![allow(dead_code, unused_imports, clippy::all)]
    include!(concat!(env!("OUT_DIR"), "/nodewise_components.rs"));
}

// contract App
//   note    the app: one window titled Calculator, at least 560 x 460, of window_size's size, whose content
//   note    binds the keyboard, replays CALC_SCRIPT and shows the component calculator. Not rendered by the
//   note    harness (a window cannot sit inside its stage); the content is checked on calculator
/// The app: one window (on a phone, the one screen) with the calculator in it.
#[component]
pub fn App() -> impl IntoElement {
    let calc = Calculator::new();
    let (width, height) = window_size();
    let mut attributes = WindowAttributes::default();
    attributes.min_size = Some(Some(size(px(560.0), px(460.0))));
    desktop::window()
        .id("main")
        .title("Calculator".to_owned())
        .default_size(size(px(width), px(height)))
        .attributes(attributes)
        .content(move || {
            keypad::bind_keyboard(calc);
            script::replay_from_env(calc);
            calculator(calc)
        })
}

// contract window_size
//   note    CALC_WINDOW=WxH (the headless runs set it) gives another size; the checks run without it
//   example window_size() = [760, 540]
/// `CALC_WINDOW=WxH` opens the window at that size; the headless runs use it.
fn window_size() -> (f32, f32) {
    std::env::var("CALC_WINDOW")
        .ok()
        .and_then(|v| {
            let (w, h) = v.split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?))
        })
        .unwrap_or((760.0, 540.0))
}

// contract calculator
//   size    fill x fill
//   example shows input(""), text("History"), button("7"), button("=")
//   example state new() |> edit("2+3") |> evaluate shows input("5"), item("2+3 = 5")
//   example on click(button("7")) then line = "7"
//   example state new() |> edit("2+3") on click(button("=")) shows item("2+3 = 5") then line = "5"
//   example state new() |> edit("2+3") |> evaluate |> edit("7") on click(item("2+3 = 5")) then line = "2+3"
//   example state new() |> edit("6*7") on key("enter") then line = "42"
fn calculator(calc: Calculator) -> View {
    view()
        .size_full()
        .flex_row()
        .gap(px(14.0))
        .p(px(14.0))
        .bg(look::window())
        .child(view().flex_col().flex_1().gap(px(12.0)).child(display(calc)).child(keypad::keypad(calc)))
        .child(history::history(calc))
}

// contract display
//   size    fill x 92
//   example shows input("")
//   example state new() |> edit("2+3") shows input("2+3"), text("= 5")
//   example state new() |> edit("2+") |> evaluate shows text("The expression is incomplete")
//   example on type(input, "7*6") shows text("= 42") then line = "7*6"
/// The line being written and, under it, its value or what is wrong with it.
fn display(calc: Calculator) -> View {
    let field = input()
        .value(calc.line)
        .placeholder("0".to_owned())
        .placeholder_color(move || look::now(look::muted()))
        .auto_focus(true)
        .submit_behavior(SubmitBehavior::Submit)
        .text_size(px(30.0))
        .text_color(look::ink())
        .on_change(move |text: &str| calc.edit(text))
        .on_submit(move |_: &str| calc.evaluate());
    let status = move || match calc.error.get() {
        Some(why) => text(why).text_size(px(15.0)).text_color(look::error()),
        None => {
            let value = calc.preview().map(|v| format!("= {v}")).unwrap_or_default();
            text(value).text_size(px(17.0)).text_color(look::muted())
        }
    };
    view()
        .flex_col()
        .gap(px(6.0))
        .px(px(18.0))
        .py(px(14.0))
        .rounded(px(14.0))
        .bg(look::panel())
        .child(field)
        .child(view().h(px(22.0)).child(dynamic(status)))
}
