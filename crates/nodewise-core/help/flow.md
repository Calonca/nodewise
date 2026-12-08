# A feature in few calls

Every call costs a turn, and every build costs time. A feature of a few nodes and a screen takes
**five calls**: setup (once per project), the design, the bodies, one fix round, a picture. Hold
yourself to a budget (a feature of a converter's size: under 30 calls in all, reading included) and
end your report with your call count and what kept it above the ideal.

## The flow, on a real app

A tip splitter: a bill, a tip of 10, 15 or 20%, a number of people, what each pays.

**0. Setup** (an empty folder; skip in an existing project):

```
nodewise setup --ui nsh --app tip_app --state Tip --root-view view::screen --title Tip
```
```
made the crate tip-app: a library (the checks build it without GTK), the program that opens its window ...
nodewise: the dependency build started in the background, through the machine's queue (`nodewise warm --status`); checks wait for it
```
It returns at once and builds the dependencies in the background. Write the design meanwhile.
A command that would wait more than a minute for that build (up to ten minutes for the first project
on a machine; about half a minute for the next, which takes its dependencies from nodewise's machine cache)
ends at once, changes nothing and says how long is left: then run `nodewise warm --wait` in one call
with a time limit of 10 minutes, and the command again. Do not poll; `nodewise warm --status` says
where the build is.

**1. The design, in one script**: every crate, module and node, with signatures and contracts, no
bodies. `nodewise spec add scripts/design.js`:

```js
nodewise.node_add("tip_core", `
/// Why a bill cannot be split.
#[derive(Debug, Clone, PartialEq)]
pub enum SplitError { BadAmount(String), NoPeople }

// contract parse_amount
//   example parse_amount("42.50") = 42.5
//   example parse_amount(" 12 ") = 12
//   example parse_amount("abc") = error(bad_amount("abc"))
pub fn parse_amount(text: &str) -> Result<f64, SplitError>;

// contract share
//   example share(100, 15, 4) ≈ 28.75
//   example share(50, 10, 0) = error(no_people)
/// What each person pays: the bill plus the tip (in percent), split evenly.
pub fn share(bill: f64, percent: f64, people: u32) -> Result<f64, SplitError>;
`);
nodewise.node_add("tip_app", `
use nsh_core::prelude::*;
#[derive(Debug, Clone, Copy)]
pub struct Tip { pub bill: Signal<String>, pub percent: Signal<u32>, pub people: Signal<u32> }
impl Tip {
    // contract Tip.new
    //   example new().people = 1
    pub fn new() -> Tip;
    // contract Tip.add_person
    //   example (new() |> add_person).people = 2
    pub fn add_person(&self);
    // contract Tip.each
    //   example (new() |> edit_bill("100") |> add_person).each() = "$57.50"
    //   example (new() |> edit_bill("abc")).each() = "Enter the bill"
    pub fn each(&self) -> String;
    // ... edit_bill, choose, remove_person the same way
}
`);
nodewise.node_add("tip_app::view", `
use nsh_core::prelude::*;
use crate::Tip;
// contract screen
//   example state new() |> edit_bill("100") on click(button("20%")) then percent = 20
//   example state new() |> edit_bill("100") shows text("$115.00")
pub fn screen(tip: Tip) -> impl IntoElement;
`);
nodewise.crate_dep("tip_app", "tip_core");
```
```
node add: added: SplitError, parse_amount, share. Without a contract: SplitError
...
spec: 6 examples answered by stand-ins; ...
waiting for bodies: 5 checks that need a body ...
check: 19 passed (9 nodes)
```
The design is checked before any body: contracts parse, the skeleton builds, stand-ins answer the
examples, and two examples that contradict each other fail here.

**2. The bodies, in one script**: `nodewise run scripts/bodies.js` with `nodewise.body_set(node, "{ ... }")`
for each function, or the same `node_add` with the bodies (an add of an existing node replaces it).
One build, every check, one verdict with only what failed:

```
FAIL screen: 1/2 passed
     failed ui          the UI examples
            the harness does not build:
error[E0425]: cannot find function `input` in this scope
FAIL share: 2/4 passed
     failed example 2   example share(100, 15, 4) = 28.75
            got 28.749999999999996, expected 28.75
11 checks: 8 passed, 3 failed, 0 slow
```

**3. One fix round**: read the whole verdict, fix all of it in one script, run once. (Here the
`use` line of `input` was left out on purpose, to show a round.)
`nodewise run scripts/fix.js`:

```js
nodewise.use_add("tip_app::view", "nsh_core::element::input");
nodewise.example_set("share", "share(100, 15, 4)", "share(100, 15, 4) ≈ 28.75");
```
```
check: 18 passed (3 nodes)
```

**4. Look at it**: `nodewise picture 'state new() |> edit_bill("84") |> choose(20) |> add_person'`
prints the path of a PNG to open; the same call checks and approves the components' pictures, so
a feature ends with it. `nodewise picture --window '<line>'` builds the real program and shoots its
window, headless: the proof that the program runs, worth one call at the end of an app.

That is the feature. A script ends with its own check and verdict: do not follow it with
`nodewise check` or `nodewise show`. Its last verdict is the check you hand back.

A script runs in order, all or nothing: `nodewise.rename` also renames the name in every contract, so
don't change those contract lines again in the same script.

## Plan before the first call

1. Learn the libraries in one or two calls: `nodewise api nsh` writes a page (`.nodewise/api/nsh.md`) with
   every element, style helper (`p`, `gap`, `w`, `p_4()`), event, key name and colour, and prints
   its sections. Grep that page; don't read the library file by file. `use nsh_core::prelude::*;`
   brings in most; the page's section "Not in the prelude" gives the `use` line of the rest (a
   text field: `use nsh_core::element::input;`). The smallest screen has every piece you need:

   ```rust
   view().flex_col().gap(px(12.0)).p(px(16.0)).bg(rgb(0x1b1e26))
       .child(text(move || format!("{}", state.count.get())).text_3xl().text_color(rgb(0xe6e8ee)))
       .child(view().px(px(14.0)).py(px(8.0)).rounded(px(8.0)).cursor_pointer()
           .bg(move || if state.step.get() == 5 { rgb(0x4a7dff) } else { rgb(0x2b3140) })
           .on_press(move || state.choose(5))
           .child(text("5")))
   ```
   A button is a `view()` with `.on_press(...)`; a style may be a closure of the state.
2. Decide every node: crates, modules, types, functions, the state's methods, the components.
3. Write the design script with all of them, then the bodies script with all of them.

| Instead of | Do |
|---|---|
| adding nodes one by one | one `nodewise spec add` with every node |
| `nodewise check` after each change | nothing: each script checks what it reached |
| `nodewise show` of what you just wrote | nothing: the script's lines say what changed |
| rerunning a command to see its output again | read the output you have (`> file` if long) |
| one script per failure | one script that fixes every failure of the verdict |
| reading a library's sources | `nodewise api <crate>`, then grep its page |
| several reads to decide | one script that reads (`nodewise.show`, `nodewise.find`, `nodewise.callers`), decides and changes |

What to verify, and when: nothing per node; everything once per step (each script does it); a
full fresh run (`nodewise check --all --fresh`) before a merge.

## The examples are the tests

- The examples and rules in a node's contract **are** its tests. nodewise generates and runs them when
  the node's body is added. Never write a hand-written test, a doc test or a second check for
  something a contract example already says.
- For a simple function, two or three examples are enough: the usual case, an edge, an error. A
  `rule` (with a `gen` line) replaces a table of examples.
- Say a behaviour once, at the lowest node that owns it. Callers and screens get one example that
  proves the wiring (the value reaches the screen), not the table of values again. In the tip app,
  `share` owns the arithmetic and `no_people`; `Tip.each` has one wiring example and its own
  message; `screen` has one `shows`. One wrong digit should fail one or two checks, not seventeen.
- `nodewise dups` lists examples that repeat a callee's example through a caller with nothing new, with
  the example kept for each caller. Drop them with one script of `nodewise.example_remove(node, "<text>")`.
- A hand-written test is only for what a contract cannot say. Name the reason in a comment beside it.
- Contracts earn their place on public functions, state methods and components. Private helpers
  need none; their callers' examples reach them.

## Subagents

Give each subagent whole modules (a crate, a screen), the design's signatures they depend on, and
this skill. Each works the same way: one design, one bodies script, one fix round, in its own
worktree. The main agent merges and runs one `nodewise check --all --fresh`. A new worktree needs no
setup and no wait: its first nodewise command copies (copy on write) the state and build folders of the
worktree it was made in, so its first change has its verdict in about ten seconds.

Then read the `nodewise` skill for the rest: reading through nodewise, the contract language, what trips
agents up.
