//! The calculator's colors, each with a light and a dark value, and its sizes.

use nsh_core::prelude::*;

// contract pair
//   gen     a: int(0..16777215)
//   gen     b: int(0..16777215)
//   rule    pair(a, b).light = pair(a, 0).light
//   rule    pair(a, b).dark = pair(0, b).dark
//   rule    pair(a, a).light = pair(a, a).dark
fn pair(light: u32, dark: u32) -> AdaptiveColor {
    AdaptiveColor { light: rgb(light).into(), dark: rgb(dark).into() }
}

// contract window
//   note    0xf4f2ee light, 0x1b1c1f dark
//   example window() = pair(16052974, 1776671)
//   rule    window() != panel()
/// The window behind everything.
pub fn window() -> AdaptiveColor {
    pair(0xf4f2ee, 0x1b1c1f)
}

// contract panel
//   note    0xffffff light, 0x25272b dark
//   example panel() = pair(16777215, 2434859)
//   rule    panel() != window()
/// The panel the line and the history sit on.
pub fn panel() -> AdaptiveColor {
    pair(0xffffff, 0x25272b)
}

// contract ink
//   note    0x1d1f23 light, 0xeceae6 dark
//   example ink() = pair(1908515, 15526630)
//   rule    ink() != panel()
pub fn ink() -> AdaptiveColor {
    pair(0x1d1f23, 0xeceae6)
}

// contract muted
//   note    0x7a7770 light, 0x8f8d88 dark
//   example muted() = pair(8025968, 9407880)
//   rule    muted() != ink()
//   rule    muted() != panel()
pub fn muted() -> AdaptiveColor {
    pair(0x7a7770, 0x8f8d88)
}

// contract hairline
//   note    0xe3dfd7 light, 0x34363b dark
//   example hairline() = pair(14933975, 3421755)
//   rule    hairline() != panel()
pub fn hairline() -> AdaptiveColor {
    pair(0xe3dfd7, 0x34363b)
}

// contract error
//   note    0xb3261e light, 0xf2867e dark: the colour of the display's error line
//   note    no example: `error()` in a contract is the error value, so this node cannot be called from one
pub fn error() -> AdaptiveColor {
    pair(0xb3261e, 0xf2867e)
}

// contract Face
//   example digit("7").face = digit
//   example cap("C", clear, command).face = command
/// The kinds of keys, each with its own face.
#[derive(Clone, Copy, PartialEq)]
pub enum Face {
    Digit,
    Operator,
    Function,
    Command,
    Equals,
}

impl Face {
    // contract Face.fill
    //   example fill(digit) = pair(16777215, 3026997)
    //   example fill(equals) = pair(3104080, 6270614)
    //   gen     f: one_of(digit, operator, function, command, equals)
    //   rule    fill(f) != pressed(f)
    //   rule    fill(f) != window()
    pub fn fill(self) -> AdaptiveColor {
        match self {
            Face::Digit => pair(0xffffff, 0x2e3035),
            Face::Operator => pair(0xe9e5dd, 0x393b41),
            Face::Function => pair(0xeeebe5, 0x303237),
            Face::Command => pair(0xf3dfd6, 0x4a302b),
            Face::Equals => pair(0x2f5d50, 0x5fae96),
        }
    }

    // contract Face.pressed
    //   example pressed(digit) = pair(15328992, 3816514)
    //   gen     f: one_of(digit, operator, function, command, equals)
    //   rule    pressed(f) != fill(f)
    pub fn pressed(self) -> AdaptiveColor {
        match self {
            Face::Digit => pair(0xe9e6e0, 0x3a3c42),
            Face::Operator => pair(0xd9d4ca, 0x46484f),
            Face::Function => pair(0xded9d0, 0x3c3e44),
            Face::Command => pair(0xe6c9bd, 0x5b3a33),
            Face::Equals => pair(0x234a3f, 0x4c9580),
        }
    }

    // contract Face.label
    //   example label(digit) = ink()
    //   example label(operator) = ink()
    //   example label(equals) = pair(16777215, 1056795)
    //   example label(command) = pair(9059114, 15774886)
    //   gen     f: one_of(digit, operator, function, command, equals)
    //   rule    label(f) != fill(f)
    pub fn label(self) -> AdaptiveColor {
        match self {
            Face::Equals => pair(0xffffff, 0x10201b),
            Face::Command => pair(0x8a3b2a, 0xf0b4a6),
            Face::Function => pair(0x4f4c46, 0xb9b6b0),
            _ => ink(),
        }
    }
}

// contract now
//   note    the colour in the appearance now: color.light, or color.dark when the desktop is dark.
//   note    No example: it reads the engine's environment, which nsh sets only while components run
//   note    (a plain test panics: the core sets the environment before components run)
/// The value of `color` in the current appearance, for the props that take a single color.
pub fn now(color: AdaptiveColor) -> Hsla {
    if dark() { color.dark } else { color.light }
}
