//! The on-screen keys.

use nsh_core::prelude::*;

use crate::calculator::{Calculator, Key};
use crate::look::Face;

// contract Cap
//   example digit("7") = {label: "7", key: insert("7"), face: digit}
struct Cap {
    label: &'static str,
    key: Key,
    face: Face,
}

// contract cap
//   example cap("C", clear, command) = {label: "C", key: clear, face: command}
//   example cap("=", evaluate, equals) = {label: "=", key: evaluate, face: equals}
const fn cap(label: &'static str, key: Key, face: Face) -> Cap {
    Cap { label, key, face }
}

// contract digit
//   example digit("7") = {label: "7", key: insert("7"), face: digit}
//   example digit(".") = {label: ".", key: insert("."), face: digit}
const fn digit(text: &'static str) -> Cap {
    cap(text, Key::Insert(text), Face::Digit)
}

// contract op
//   example op("×", "*") = {label: "×", key: insert("*"), face: operator}
//   example op("xʸ", "^") = {label: "xʸ", key: insert("^"), face: operator}
const fn op(label: &'static str, text: &'static str) -> Cap {
    cap(label, Key::Insert(text), Face::Operator)
}

// contract func
//   example func("√", "sqrt(") = {label: "√", key: insert("sqrt("), face: function}
//   example func("π", "pi") = {label: "π", key: insert("pi"), face: function}
const fn func(label: &'static str, text: &'static str) -> Cap {
    cap(label, Key::Insert(text), Face::Function)
}

// contract ROWS
//   note    the keypad's keys, six rows of five; `=` is a row of its own, added by keypad
//   example len(ROWS) = 6
const ROWS: [[Cap; 5]; 6] = [
    [func("sin", "sin("), func("cos", "cos("), func("tan", "tan("), func("ln", "ln("), func("log", "log(")],
    [func("√", "sqrt("), func("abs", "abs("), func("π", "pi"), func("e", "e"), op("xʸ", "^")],
    [digit("7"), digit("8"), digit("9"), op("(", "("), op(")", ")")],
    [digit("4"), digit("5"), digit("6"), op("×", "*"), op("÷", "/")],
    [digit("1"), digit("2"), digit("3"), op("+", "+"), op("−", "-")],
    [
        digit("0"),
        digit("."),
        op("%", "%"),
        cap("C", Key::Clear, Face::Command),
        cap("⌫", Key::Backspace, Face::Command),
    ],
];

// contract keypad
//   size    fill x fill
//   example shows button("sin"), button("√"), button("7"), button("×"), button("C"), button("⌫"), button("=")
//   example on click(button("7")) then line = "7"
//   example state new() |> edit("2") on click(button("×")) then line = "2*"
//   example state new() |> edit("9") on click(button("√")) then line = "9sqrt("
//   example state new() |> edit("12") on click(button("⌫")) then line = "1"
//   example state new() |> edit("12") on click(button("C")) then line = ""
//   example state new() |> edit("2+3") on click(button("=")) then line = "5"
//   example state new() |> edit("2+") on click(button("=")) then error = "The expression is incomplete"
pub fn keypad(calc: Calculator) -> View {
    let mut pad = view().flex_col().gap(px(8.0)).flex_1();
    for row in &ROWS {
        let mut line = view().flex_row().gap(px(8.0)).flex_1();
        for cap in row {
            line = line.child(key(calc, cap.label, cap.key, cap.face));
        }
        pad = pad.child(line);
    }
    pad.child(view().flex_row().flex_1().child(key(calc, "=", Key::Evaluate, Face::Equals)))
}

// contract key
//   size    fill x fill
//   note    the harness renders it as the digit key 7 (`[ui.registry] values` in nodewise.toml), in a row as the keypad lays it
//   example shows button("7"), text("7")
//   example on click(button("7")) then line = "7"
//   example state new() |> edit("12") on click(button("7")) then line = "127"
//   example state new() |> edit("2+3") |> evaluate on click(button("7")) then line = "7"
pub(crate) fn key(calc: Calculator, label: &'static str, key: Key, face: Face) -> View {
    let size = if matches!(face, Face::Function) && label.chars().count() > 1 { 15.0 } else { 20.0 };
    view()
        .flex_1()
        .items_center()
        .justify_center()
        .rounded(px(10.0))
        .bg(face.fill())
        .active(move |s| s.bg(face.pressed()))
        .cursor_pointer()
        .on_press(move |_: &PressEvent| calc.press(key))
        .child(text(label).text_size(px(size)).text_color(face.label()))
}

// contract bind_keyboard
//   note    the harness renders it as an empty box with the window's bindings (no input takes the keys first)
//   example state new() |> edit("2+3") on key("escape") then line = ""
/// The keyboard's keys: the same keys as the keypad, bound for the whole window.
pub fn bind_keyboard(calc: Calculator) {
    on_key("escape", move |_| calc.press(Key::Clear));
}
