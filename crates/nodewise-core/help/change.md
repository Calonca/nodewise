# Changing

A change is a plain text file of steps, with no escaping (`nodewise run change.txt`, or the text on
standard input: `nodewise run - <<'EOF'`). A line `== <op> <words>` starts a step: the op is any call
of `nodewise api`, the words are its first arguments, a word `key=value` goes into its options, and
the lines under it are its next argument. `== with` adds one more text to the step above.

```
== body_replace calc_core::format::format_number
let s = format!("{n}");
== with
let s = format!("{n:.2}");
== node_add calc_core::format after=format_number
/// Pads a number to a width.
fn pad(s: &str, w: usize) -> String { format!("{s:>w$}") }
== example_add calc_core::format::pad
pad("1", 3) = "  1"
```

A crate's integration tests are modules too (`calc_core::tests::it` is `tests/it.rs`). Unit
tests that depend on what a change touches run with its checks, unless nodewise.toml has `[checks] unit_tests = false`; integration
tests do when it has `integration_tests = true`.

The Rust files a script wrote are formatted when it ends, by `rustfmt` with the project's own
`rustfmt.toml` and edition (none when `rustfmt` is not installed).

The old text of `body_replace` may be copied from the file or from `nodewise show --body` and the new
text written at any indentation: it lands at the file's. The same steps can be a JavaScript file
(`nodewise.body_replace(node, old, new)`), which can also read, loop and decide.

Change only through a nodewise script: `nodewise spec add design.js` for a design, `nodewise run script.js`
for anything else, `nodewise run -e '<one line>'` for one small change. A script is all or nothing
(an error names the call and leaves every file as it was) and ends with one check of everything
it reached and one verdict, so don't follow it with `nodewise check` or `nodewise show`. A script can read
too (`nodewise.show`, `nodewise.find`, `nodewise.callers`, `nodewise.nodes`...), decide, and change in the same call.
`nodewise api` lists every call with its types.
- New nodes: `nodewise.node_add(module, code, {doc, public, after})` (`"calc_core::convert"`). A
  module that is new is made with its `mod` line, and a crate that is new with it; a new file is
  the code as given (its header comments on top, its `use` lines in their order). Otherwise `use`
  lines go with the module's own; a `use` of another crate of the workspace makes it a dependency. An
  item the module has already (same name; a method by its type) is refused, with where it is, and
  no file changes: an existing node is changed with `body_set` (a type's whole item too) and the
  calls below. A `fn ...;` with no body gets `todo!()`. A function given with no module
  (`nodewise.node_add(code)`, `== node_add` and the code) goes beside its first caller, else into the
  module the change touched most; the answer says where. A type as the place
  (`nodewise.node_add("calc_core::Unit", code)`) puts the code in its own `impl` block.
- `nodewise.body_set`, `nodewise.contract_set`, `nodewise.example_add`, `nodewise.example_set`,
  `nodewise.example_remove`, `nodewise.rename`, `nodewise.doc_set` (a node or a module), `nodewise.use_add`,
  `nodewise.use_remove`, `nodewise.signature_set` and `nodewise.visibility_set` (both recheck the callers).
  `body_set` of a fn takes its body or the whole fn: comments before the braces go first inside
  them, comments before the whole fn go above it (a `///` doc in place of its doc). Of a type,
  trait, constant or macro it takes the whole item or its braces: doc, attributes and contract
  lines are written once (derives merged), its visibility stays when none is given, and another
  name is refused (`nodewise.rename` changes it).
- Delete: `nodewise.node_remove(["parse_unit", "Unit.Feet"])` takes each node (or field, variant)
  with its contract, doc, a type's impls and methods, its pictures, the `use` lines only it
  needed, and a module or crate left empty. It is refused while something else uses them, and
  names who: remove those in the same call, change them first, or pass `{with_callers: true}`.
  Contracts elsewhere that name them are listed for you to fix. `nodewise.node_move(node, module)`
  moves a node (a type with its impls) within its crate; paths that named it follow.
- Crates: made by the first node added to them. A program, or a crate from the registry as a
  dependency: `nodewise.crate_add(name, {bin: true})`, `nodewise.crate_dep(crate, "name@version")`,
  `nodewise.crate_dep_remove(crate, name)`. An empty folder becomes a project with `nodewise setup`.
- Manifests and build scripts are nodes named by their path (`nodewise show Cargo.toml`,
  `nodewise show crates/app/build.rs`): a profile or `[workspace.package]` line is changed with
  `nodewise.body_replace("Cargo.toml", old, new)`. `nodewise.file_set(path, text)` makes or replaces
  a Cargo.toml, a `build.rs` or a program root (`src/main.rs`, `src/bin/<name>.rs`) whole.
- One piece of any node's code (or a doc/non-code file like `nodewise.toml` or `crates/nodewise-core/help/flow.md`):
  `nodewise.body_replace(node, old, new, {nth, near, all})` (white space loose, but a space the old text
  starts or ends with must be there: ` foo(` is not in `test_foo(`; pass `nth=K`,
  `near=LINE`, or `all=true` if `old` repeats; leave the text after `== with` empty to delete
  lines); the whole body: `nodewise.body_set`. Across many callers or a module in one step:
  `nodewise.replace_in("callers:<node>" | "<module>" | "all" | ["a", "b"], old, new)`.
- Moving several sibling nodes together keeps them clean with one path update across the crate:
  `nodewise.node_move(["a", "b"], "calc_core::new_mod")` (plain: `== node_move a b calc_core::new_mod`).
  Pass `nodewise run --all` to run the full project check (including prose and command checks) in the
  same call.
