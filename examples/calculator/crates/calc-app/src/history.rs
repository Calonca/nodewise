//! The list of past lines; pressing one puts it back in the line.

use nsh_core::prelude::*;

use crate::calculator::{Calculator, Entry};
use crate::look;

// contract history
//   size    260 x fill
//   example shows text("History"), text("Results appear here. Press one to use it again.")
//   example state new() |> edit("2+3") |> evaluate shows list(1), item("2+3 = 5")
//   example state new() |> edit("2+3") |> evaluate |> edit("1+1") |> evaluate shows list(2), item("1+1 = 2"), item("2+3 = 5")
//   example state new() |> edit("2+3") |> evaluate |> edit("7") on click(item("2+3 = 5")) then line = "2+3"
pub fn history(calc: Calculator) -> View {
    let empty = move || calc.history.with(Vec::is_empty);
    let rows = each(move || calc.history.get(), |entry: &Entry| entry.id, move |entry, _| row(calc, entry));
    view()
        .flex_col()
        .w(px(260.0))
        .rounded(px(14.0))
        .bg(look::panel())
        .overflow_hidden()
        .child(
            view()
                .px(px(16.0))
                .pt(px(14.0))
                .pb(px(10.0))
                .border_b(px(1.0))
                .border_color(look::hairline())
                .child(
                    text("History")
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(look::muted()),
                ),
        )
        .child(dynamic(move || {
            empty().then(|| {
                view().p(px(16.0)).child(
                    text("Results appear here. Press one to use it again.")
                        .text_size(px(13.0))
                        .text_color(look::muted()),
                )
            })
        }))
        .child(scroll().flex_1().child(view().flex_col().child(rows)))
}

// contract row
//   size    fill x 40..80
//   note    the harness renders the row of the history's newest entry, so every example computes a line first
//   example state new() |> edit("2+3") |> evaluate shows button("2+3 = 5"), text("2+3"), text("= 5")
//   example state new() |> edit("2+3") |> evaluate |> edit("7") on click(button("2+3 = 5")) then line = "2+3"
pub(crate) fn row(calc: Calculator, entry: ReadSignal<Entry>) -> View {
    view()
        .flex_col()
        .items_end()
        .px(px(16.0))
        .py(px(10.0))
        .border_b(px(1.0))
        .border_color(look::hairline())
        .cursor_pointer()
        .hover(|s| s.bg(look::window()))
        .on_press(move |_: &PressEvent| calc.recall(&entry.get_untracked()))
        .child(text(move || entry.get().expression).text_size(px(13.0)).text_color(look::muted()))
        .child(text(move || format!("= {}", entry.get().result)).text_size(px(17.0)).text_color(look::ink()))
}
