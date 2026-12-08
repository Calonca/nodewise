//! A test hook: `CALC_SCRIPT` replays input when the app starts, so a headless run
//! (tools/headless.sh) can show the app after use. The words are separated by spaces: `=` is
//! Enter, `ESC` Escape, `BS` backspace, `@N` presses the Nth history row (0 is the newest), and
//! any other word is typed at the end of the line.

use nsh_core::prelude::*;

use crate::calculator::{Calculator, Key};

// contract replay_from_env
//   note    with CALC_SCRIPT set, 300 ms after the start it replays its words: `=` Enter, `ESC` clear,
//   note    `BS` backspace, `@N` recalls history entry N, any other word is typed at the end of the line.
//   note    Not checked here: it reads the environment and waits on the app's timer (tools/headless.sh uses it)
pub fn replay_from_env(calc: Calculator) {
    let Ok(script) = std::env::var("CALC_SCRIPT") else { return };
    // After the first frame, as a person's input would come.
    set_timeout(std::time::Duration::from_millis(300), move || {
        for word in script.split_whitespace() {
            match word {
                "=" => calc.evaluate(),
                "ESC" => calc.press(Key::Clear),
                "BS" => calc.press(Key::Backspace),
                _ => match word.strip_prefix('@').and_then(|n| n.parse::<usize>().ok()) {
                    Some(n) => {
                        if let Some(entry) = calc.history.get_untracked().get(n) {
                            calc.recall(entry);
                        }
                    }
                    None => calc.edit(&(calc.line.get_untracked() + word)),
                },
            }
        }
    });
}
