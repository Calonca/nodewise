# UI examples and the harness

- A component's own arguments can't come from a contract. The harness picks them; say so in a
  `note`.
- A UI example's `state` can call any visible method of the state, a nested state's by path
  (`state new() |> menu.open |> converter.edit("12 km")`), and `then` reads any visible field
  (`then converter.line = "12 km"`): nodewise lists them for the harness. Several events run in order:
  `on click(button("Calculator")), click(item("Converter")) then mode = converter`.
  `focus(input(""))` puts the keyboard focus in a field first, for keys that act differently
  while a field is edited: `state new() |> edit("12") on focus(input("12")), key("escape") then
  line = ""`.
  A UI example renders in the app's window unless it names a box: `example at 400 x 300 shows ...`.
- How the harness names what it sees, for `shows`, `hides` and `click`:
  - `text("...")`: a text; `input("...")`: a text field, by what it holds.
  - `button("...")`: any view that takes presses, by the texts inside it joined with a space
    (`button("2+3 = 5")`).
  - `list`: a scroll view; `item("...")`: each view in its content, by its texts. A pressable view
    in a list is an `item`, not a `button`.
  - `row` and `column`: other views, by how their children lie (else `view`).
- Never write a UI harness. For a Native Shell app, `nodewise setup --ui nsh --app <crate> --state
  <Type>` gives the one nodewise ships (headless display, painter, GTK headers, the app's build script
  and `nodewise_components` module), the same for every app. What it renders a component with is in
  nodewise.toml: `[ui.stage]` (`window`, `sizes` per component, `row` for those laid out in a row),
  `[ui.registry.values]` (a value per parameter type) and `[ui.registry.around]` (code run around a
  component, such as binding the keyboard).
- A new component renders in the harness with nothing else to edit: nodewise lists it for the harness.
  One it cannot list (an argument the harness has no value for) says why in its failed render.
