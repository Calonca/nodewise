# An app or a feature in three calls

1. `nodewise spec add design.js`: one script of `nodewise.node_add(module, code, {doc})` calls with every
   crate, module and node of the design, each with its signature and contract and no body
   (`pub fn parse(source: &str) -> Result<Expr, Error>;`; a `const fn` is data and comes whole). nodewise
   checks the design at once: the contracts parse, the skeleton builds, stand-ins answer the
   examples (two that contradict each other fail). It lists what waits for bodies, and which cases
   callers' examples use that a callee's contract does not give. A call of the design that fails
   does not stop it: every failed call is listed with its line, the rest is written, and a
   script of just the failed calls, put right, finishes the design (`nodewise run` stays all or
   nothing).
2. `nodewise run bodies.js`: the same adds with the bodies. One build, every check (logic, UI, layout,
   pictures), one verdict with only what failed.
3. `nodewise picture ['on click(button("2")), click(button("+"))' ...]`: pictures of the app, headless,
   as paths to look at (`[ui] app` in nodewise.toml names its root view); the same call checks the
   components' pictures (`--approve` keeps changed ones). `nodewise picture --window ['state new() |>
   edit("2+3") |> equals' ...]` builds the real program (its window, with GTK) and shoots it
   headless in the state a line gives: the proof that the program runs.

## A Native Shell app from an empty folder

`nodewise setup --ui nsh --app calc_app --state Calculator --root-view view::screen --title Calculator`
makes everything around the design, in one call, and starts the dependency build in the background
(it returns at once; later builds wait for it; `nodewise warm --status` tells where it is):
- the workspace (`Cargo.toml`, a `fast` profile) and the crate `crates/calc-app`: a library the
  checks build without GTK, and a program (`src/main.rs`, feature `desktop`, on by default) whose
  `App` opens the window with the root view on `Calculator::new()`. `App`, `main` and the build
  script are setup's: don't add them in the design. The design gives the state (`Calculator`,
  with `new()`), the root view (`view::screen(calculator: Calculator) -> impl IntoElement`) and
  the rest. A crate of logic is made by its first node; the app's dependency on it:
  `nodewise.crate_dep("calc_app", "calc_core")` (`nodewise.crate_dep_remove` takes one out).
- nodewise.toml, every line written out: `[ui] kind = "nsh"`, `app` (the root view's node id);
  `[ui.registry] krate`, `args` (`calculator: crate::Calculator`), `values` (a value per parameter
  type); `[rust] readers` / `makers` / `writers` (how a field held in a `Signal` is read, made and
  set: `{}.get_untracked()`, `nsh_core::prelude::signal({})`, `{}.set({})`), `test_wrapper` (the
  reactive runtime the app's checks run in) and `no_default_features` (the checks build without
  the window).
- Components return `View` or `impl IntoElement`, private ones too: nodewise lists them all for the
  harness. The program's window (`App`) is not a component to render: `--window` shoots it.
- `nodewise api nsh` is a page of Native Shell's API from its source (element functions, builder and
  style methods, events), kept in `.nodewise/api/nsh.md` to grep; `nodewise api nsh-base` the widgets.

A step that fails is fixed by one more call with only the nodes that change: a node that is there
already is changed with `body_set` (a type's whole item too) or `contract_set`, never added again
(`node_add` of a name the module has is refused).

An existing Rust project becomes a nodewise project with `nodewise adopt` (one call). It writes nodewise.toml,
the hooks and the harness, turns plain tests into examples, writes what public pure functions and
the app's state do today as `recorded` lines, and prints what needs a mind. `recorded` says what the
code does, not what it should: make the right ones `example`, and fix the code where one is wrong.
