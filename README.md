# nodewise

Node-level code edits for coding agents, checked after every change.

nodewise keeps a codebase as a database of nodes (functions, types and UI components) and lets a
coding agent read and change the code through it instead of through plain file edits. Each node
can carry a **contract**: a short block above it with its shape, worked examples and rules. The
examples and rules become tests, stand-ins for code not written yet, and a narrow set of checks to
rerun after a change.

- **Contracts**: one small language, the same in every host language and for UI. Examples are
  run exactly; rules are run on many generated inputs.
- **Change scripts**: a change is a plain text file of steps, or a JavaScript snippet calling
  nodewise's operations as typed functions. It is all or nothing, and ends with one check of
  everything it reached and one verdict.
- **A live web viewer**: `nodewise web` shows the changes agents make as they happen, and each
  project's modules and nodes.

## Repository layout

| Path | What it holds |
| --- | --- |
| `crates/nodewise-contract` | The contract language: finding contract blocks in source files and parsing them |
| `crates/nodewise-core` | The node database, the rules file (`nodewise.toml`), build folders and the help topics |
| `crates/nodewise-sessions` | Reading Claude Code's saved sessions: calls, failures, repeated work, tokens, time |
| `crates/nodewise-view` | Change records and the `nodewise web` viewer |
| `crates/nodewise` | The `nodewise` command-line program, its skill and its UI harness |
| `docs/` | The spec and the contract language |
| `examples/calculator/` | A desktop calculator kept with nodewise, its own Cargo workspace |

## Installing and building

nodewise is written in Rust (edition 2024). With a recent stable toolchain:

```sh
cargo build --release --locked        # target/release/nodewise
cargo install --path crates/nodewise  # puts `nodewise` on your PATH
cargo test --workspace --locked       # the workspace's tests
```

Rust projects need rust-analyzer: install it with `rustup component add rust-analyzer` (or name one in
`NODEWISE_RUST_ANALYZER`). Who uses what, renames, removals and the tests a change reaches all come from
it. nodewise waits while it loads a project (at most `NODEWISE_RA_WAIT_SECS`, 300 s by default), and when
it does not answer, the command does nothing and says so: nodewise never guesses links from names.

One rust-analyzer runs per project: nodewise starts it with the first command and keeps it loaded while
it is in use (it stops after 300 s idle, `NODEWISE_DAEMON_IDLE_SECS`). It is used as an editor uses it:
nodewise asks it about the items a command or a change names when it needs them (who uses this, what does
this use, level by level only as far as the command goes), keeps the answers for the session and drops
those a change may make stale. Only `nodewise unused`, which needs who uses every item, asks about
all of them. It is told of every changed
file and never starts a second one. While it loads, a command waits and says every 15 s how far it is; a
command given up (or `nodewise daemon --stop`) stops what it asked. `nodewise daemon --status` says what
was asked so far. Its settings cost no answer: at start it reads ahead only what the file edited last needs, no `cargo check` on save;
build scripts and procedural macros stay on. It may use half the machine's memory, or
what `NODEWISE_RA_MEMORY` says (`12G`): over that, or when the machine has almost none left, nodewise stops it,
says so, and does not start it again for ten minutes (`nodewise daemon` does at once). With `NODEWISE_NO_DAEMON=1`
none stays loaded: the index's links then come from one `rust-analyzer scip` run, and what needs the
loaded one (the tests a change reaches, renames) is refused.

## Quick start

In a Rust project (a Cargo workspace or a single crate):

```sh
nodewise setup                 # nodewise.toml, the hook that blocks plain edits, the agent's skill
nodewise check --all --fresh   # every check generated from the contracts, reusing nothing
nodewise help                  # the help topics: flow, change, read, contracts, ui, ...
```

`nodewise setup --off` turns it off again (plain edits allowed). For an existing project,
`nodewise adopt` does the setup and also writes first contracts from its tests and public functions.

Reading the code through nodewise (the names here are from `examples/calculator/`):

```sh
nodewise map                            # the project at a glance: modules and the most-used nodes
nodewise find 'format*'                 # nodes by name, text or description
nodewise show calc_core::format::format_number
nodewise callers calc_core::format::format_number
nodewise context format_number history  # what a change needs to read, in one call
```

Changing it with a change script (`nodewise help change` has every step):

```sh
nodewise run - <<'EOF'
== example_add calc_core::format::format_number
format_number(2.5) = "2.5"
EOF
```

The script is applied in full or not at all, then the checks it reaches run and one verdict is
printed. Before it, within about a second when rust-analyzer is loaded, comes a **first answer**: the
errors rust-analyzer finds in the files the change wrote and in those that use an item whose interface
it changed. It says what it is and what it looked at, and it is never the verdict: rust-analyzer does not
know every error the compiler does, and runs no test. The compiler follows: the changed crates, and, unless
the change stays inside the bodies of plain functions, every crate of the project that depends on them. `nodewise api` lists every operation a script can call, and `nodewise undo` puts back the
files the last script wrote.

nodewise builds dependencies and runs the first checks in the background, so later commands answer
sooner.

nodewise builds in the project's `.nodewise/`, so each git worktree has its own builds. To put them
elsewhere, name a folder in `nodewise.toml`, or in the variable `NODEWISE_TARGET_DIR`, which wins:

```toml
[build]
target = "target"           # in this checkout, beside cargo's own: target/nodewise/
# target = "/data/builds"   # one folder for every checkout; each gets its own inside it
```

A relative path is taken from the folder of `nodewise.toml`; one that does not lead to a folder named
`target` gets one inside it.

## Tests

A change also runs the unit tests that depend on what it changed, through any number of calls, whether that
has a contract or not. `nodewise check --all` runs all of them. A test is not run again while nothing it
depends on has changed since it passed (`--fresh` runs it all the same); a test that failed always runs.
Files git ignores (what tests write into an ignored `tmp/`) are never something a test depends on.

rust-analyzer says which tests there are and what depends on what: nodewise asks who uses the items that
changed since the last run, and who uses those, as far as it goes; the tests among them run, and
rust-analyzer lists the tests of their files only. When it does not answer (it is not
installed, or another project's keeps the machine's room: `NODEWISE_RESIDENT`), no test is run or taken
as passed: the check fails and says why. A test that uses something rust-analyzer cannot resolve (the names in a
`macro_rules!` body) depends on all its package and the packages it uses. `nodewise.toml` says which tests run:

```toml
[checks]
unit_tests = true          # true when left out
integration_tests = false  # false when left out: the tests in `tests/`
```

A crate's integration tests are nodes of the module `<crate>::tests::<file>`: shown, edited, and counted
as users of what they call, whether they run or not.

## Watching changes: `nodewise web`

Each change script leaves a record in the project's `.nodewise/records/`: the script, its operations
with their results, the nodes and links it changed, a diff per file, the verdict, the checks and the
time. `nodewise setup` and every change keep the machine's list of nodewise projects.

```sh
nodewise web                                  # http://127.0.0.1:7311/, every listed project
nodewise web --port 7400 --show path/to/project
```

The Live screen streams the changes from all projects as they are recorded; one change opens as its
model drawing beside its diff. The Project screen shows a project's modules as blocks with what
uses what; a module opens in place, and a node opens whole with the changes that touched it. The
server listens on 127.0.0.1 only unless `--host` is given, serves files only from listed projects,
and never changes them.

A project is named by its repository, then its branch or worktree when not the main one, then the
subfolder holding `nodewise.toml`; `name = "..."` under `[project]` in its `nodewise.toml` wins.

To group projects by the workspaces you use (terminal tabs, editor windows, ...), set a command in
`~/.config/nodewise/config.toml` that prints `folder<TAB>label` lines. It runs at most once a
minute:

```toml
[web]
spaces = '''printf '%s\t%s\n' "$HOME/src/app" "App" "$HOME/src/tools" "Tools"'''
```

## The example: `examples/calculator/`

A desktop calculator in Rust with [Native Shell](https://nsh.dev) (GTK 4 on Linux), kept with
nodewise: every function, type and component has a contract, and the components have approved
pictures in `pictures/`. It is its own Cargo workspace and does not depend on nodewise.

- `crates/calc-core`: the arithmetic. A tokenizer, a recursive-descent parser to a syntax tree and
  its evaluator; pure Rust, no UI and no I/O.
- `crates/calc-app`: the window. The expression line with its live value or error, the keypad, and
  the history.

It shows logic contracts (`calc-core`), UI contracts with `size` lines and pictures (`calc-app`), a
state object held in signals, and a `nodewise.toml` with a UI harness, layout rules and limits.

```sh
cd examples/calculator
cargo test -p calc-core             # the core's own tests
nodewise check --all --fresh        # every contract's checks; the UI checks build a GTK 4 harness
tools/desktop.sh                    # builds target/fast/calc (needs GTK 4's development files)
target/fast/calc                    # opens the window
```

The UI checks (they build nodewise's harness and its GTK 4 painter) and the desktop build need GTK
4's development files, found by pkg-config: `libgtk-4-dev` on Debian and Ubuntu, `gtk4-devel` on
Fedora. On Fedora without them, nodewise unpacks them once per machine for its harness (with
`dnf download`, into `~/.cache/nodewise/gtk-dev`; nothing is installed). `tools/headless.sh out.png`
runs the built app in a headless weston and saves a screenshot.

## Documentation

- [docs/spec.md](docs/spec.md): what nodewise is, and how nodes, contracts, tests, stand-ins, UI
  checks and the viewer fit together.
- [docs/contract-language.md](docs/contract-language.md): the contract language, line by line.
- [docs/contract-example.md](docs/contract-example.md): what a contract is, with a worked example.
- `nodewise help <topic>`: the help topics an agent reads, also in `crates/nodewise-core/help/`.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option (`MIT OR Apache-2.0`).

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in
this work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without
any additional terms or conditions.
