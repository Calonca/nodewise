//! What the calculator holds and does, apart from how it looks: the line, the last error, the
//! history, and what each key does to them.

use calc_core::{Function, evaluate, format_number};
use nsh_core::prelude::*;

// contract Entry
//   example (new() |> edit("2+3") |> evaluate).history = [{id: 0, expression: "2+3", result: "5"}]
/// A line that was computed, and what it came to.
#[derive(Clone, PartialEq)]
pub struct Entry {
    pub id: u64,
    pub expression: String,
    pub result: String,
}

// contract Key
//   example (new() |> edit("12") |> press(backspace)).line = "1"
/// What a key of the keypad (or of the keyboard) asks for.
#[derive(Clone, Copy, PartialEq)]
pub enum Key {
    /// Adds this text at the end of the line.
    Insert(&'static str),
    Evaluate,
    Clear,
    Backspace,
}

// contract Calculator
//   note    every field is a signal; a contract reads it through the reader in nodewise.toml
//   example new().line = ""
//   example new().error = none
//   example new().history = []
//   example new().fresh = false
/// The calculator's state. Its signals are handles, so it is `Copy` and every view keeps one.
#[derive(Clone, Copy)]
pub struct Calculator {
    /// The expression being written.
    pub line: Signal<String>,
    /// Why the last Enter gave no result, until the line changes.
    pub error: Signal<Option<String>>,
    /// Newest first.
    pub history: Signal<Vec<Entry>>,
    /// The line holds a result just computed: an operator goes on from it, anything else replaces it.
    pub(crate) fresh: Signal<bool>,
    pub(crate) next_id: Signal<u64>,
}

impl Default for Calculator {
    // contract Calculator.default
    //   example default().line = ""
    //   example default().history = []
    //   example default().next_id = 0
    fn default() -> Self {
        Self::new()
    }
}

impl Calculator {
    // contract Calculator.new
    //   example new().line = ""
    //   example new().error = none
    //   example new().history = []
    //   example new().fresh = false
    //   example new().next_id = 0
    pub fn new() -> Self {
        Calculator {
            line: signal(String::new()),
            error: signal(None),
            history: signal(Vec::new()),
            fresh: signal(false),
            next_id: signal(0),
        }
    }

    // contract Calculator.preview
    //   example new() |> preview = none
    //   example new() |> edit("2+3") |> preview = "5"
    //   example new() |> edit("7") |> preview = none
    //   example new() |> edit(" 7 ") |> preview = none
    //   example new() |> edit("2+") |> preview = none
    //   example new() |> edit("1/3") |> preview = "0.333333333333"
    //   example new() |> edit("2+3") |> evaluate |> preview = none
    /// The value of the line as it stands, while it has one (shown before Enter is pressed).
    pub fn preview(&self) -> Option<String> {
        let line = self.line.get();
        evaluate(&line).ok().map(format_number).filter(|value| *value != line.trim())
    }

    // contract Calculator.edit
    //   example (new() |> edit("2+3")).line = "2+3"
    //   example (new() |> edit("2+") |> evaluate |> edit("2+3")).error = none
    //   example (new() |> edit("2+3") |> evaluate |> edit("57")).line = "7"
    //   example (new() |> edit("2+3") |> evaluate |> edit("5+1")).line = "5+1"
    //   example (new() |> edit("2+3") |> evaluate |> edit("5 ×2")).line = "5 ×2"
    //   example (new() |> edit("2+3") |> evaluate |> edit("5")).fresh = true
    //   example (new() |> edit("2+3") |> evaluate |> edit("")).line = ""
    //   gen     s: text("0123456789+-*/(). ", max 12)
    //   rule    (new() |> edit(s)).line = s
    /// The line, as the person changed it by typing.
    pub fn edit(&self, text: &str) {
        let line = self.line.get_untracked();
        if line == text {
            return;
        }
        // A number typed right after a result starts a new line.
        let text = match text.strip_prefix(line.as_str()) {
            Some(added) if self.fresh.get_untracked() && !added.is_empty() && !continues(added) => added,
            _ => text,
        };
        self.fresh.set(false);
        self.line.set(text.to_owned());
        self.error.set(None);
    }

    // contract Calculator.press
    //   example (new() |> press(insert("7"))).line = "7"
    //   example (new() |> edit("2") |> press(insert("*"))).line = "2*"
    //   example (new() |> edit("12") |> press(backspace)).line = "1"
    //   example (new() |> edit("2*sin(") |> press(backspace)).line = "2*"
    //   example (new() |> edit("12") |> press(clear)).line = ""
    //   example (new() |> edit("2+3") |> press(evaluate)).line = "5"
    //   example (new() |> edit("2+3") |> press(evaluate) |> press(insert("7"))).line = "7"
    //   example (new() |> edit("2+3") |> press(evaluate) |> press(insert("*"))).line = "5*"
    pub fn press(&self, key: Key) {
        match key {
            Key::Insert(text) => {
                let line = self.line.get_untracked() + text;
                self.edit(&line);
            }
            Key::Backspace => {
                let line = self.line.get_untracked();
                self.edit(without_last(&line));
            }
            Key::Clear => self.edit(""),
            Key::Evaluate => self.evaluate(),
        }
    }

    // contract Calculator.evaluate
    //   example (new() |> edit("2+3") |> evaluate).line = "5"
    //   example (new() |> edit("2+3") |> evaluate).fresh = true
    //   example (new() |> edit(" 2+3 ") |> evaluate).history = [{id: 0, expression: "2+3", result: "5"}]
    //   example (new() |> edit("1") |> evaluate |> edit("1+1") |> evaluate).history = [{id: 1, expression: "1+1", result: "2"}, {id: 0, expression: "1", result: "1"}]
    //   example (new() |> edit("2+") |> evaluate).error = "The expression is incomplete"
    //   example (new() |> edit("2+") |> evaluate).line = "2+"
    //   example (new() |> edit("2+") |> evaluate).history = []
    //   example (new() |> edit("1/0") |> evaluate).error = "Division by zero"
    /// Computes the line: the result replaces it and joins the history, or the error is shown.
    pub fn evaluate(&self) {
        let expression = self.line.get_untracked().trim().to_owned();
        match evaluate(&expression) {
            Ok(value) => {
                let result = format_number(value);
                let id = self.next_id.get_untracked();
                self.next_id.set(id + 1);
                self.history.update(|h| h.insert(0, Entry { id, expression, result: result.clone() }));
                self.line.set(result);
                self.error.set(None);
                self.fresh.set(true);
            }
            Err(error) => self.error.set(Some(error.to_string())),
        }
    }

    // contract Calculator.recall
    //   example (new() |> edit("2+3") |> evaluate |> recall({id: 0, expression: "2+3", result: "5"})).line = "2+3"
    //   example (new() |> edit("2+3") |> evaluate |> recall({id: 0, expression: "2+3", result: "5"})).fresh = false
    //   example (new() |> edit("5") |> evaluate |> recall({id: 7, expression: "55", result: "55"})).line = "55"
    //   example (new() |> edit("2+") |> evaluate |> recall({id: 0, expression: "1", result: "1"})).error = none
    /// Puts a past expression back in the line.
    pub fn recall(&self, entry: &Entry) {
        self.fresh.set(false);
        self.edit(&entry.expression);
    }
}

// contract continues
//   example continues("+ 2") = true
//   example continues("  ×3") = true
//   example continues(")") = true
//   example continues("7") = false
//   example continues("(") = false
//   example continues("") = false
//   gen     s: text("0123456789+-*/(). ", max 8)
//   rule    continues("+" + s) = true
//   rule    continues("7" + s) = false
/// Whether `added` goes on from what is before it (`+ 2`) rather than starting something new (`7`).
fn continues(added: &str) -> bool {
    added.trim_start().starts_with(['+', '-', '*', '/', '^', '%', ')', '×', '÷', '−'])
}

// contract without_last
//   example without_last("12") = "1"
//   example without_last("") = ""
//   example without_last("2*sin(") = "2*"
//   example without_last("sqrt(") = ""
//   example without_last("2*(") = "2*"
//   example without_last("2×") = "2"
//   gen     s: text("0123456789+-*/(). ", max 12)
//   rule    without_last(s + "7") = s
/// `line` without its last character, or without its last function and its `(` (`2*sin(` → `2*`).
fn without_last(line: &str) -> &str {
    if let Some(before_paren) = line.strip_suffix('(') {
        for (name, _) in Function::ALL {
            if let Some(before) = before_paren.strip_suffix(name) {
                return before;
            }
        }
    }
    let mut chars = line.chars();
    chars.next_back();
    chars.as_str()
}
