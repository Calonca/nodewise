# JavaScript: a project of mods

A project whose nodewise.toml has a `[js]` table keeps JavaScript modules: every folder with a
`mod.json` is a mod (a plugin a host app loads), and its `.js` files are modules. `nodewise setup`
on a folder of mods writes nodewise.toml and the hooks, and says how many nodes the mods share.

## Nodes

- Ids are `<mod>::<file>::<name>`: `tally::main::Tally`, `tally::main::Tally.render` (a method),
  `clock::face::faceText`, and `shared::<file>::<name>` for a node several mods hold
  (`shared::lib::text::plural`).
- Nodes: top-level functions, classes (a class that extends `View` is a component), their
  methods, top-level constants.
- Links are exact or unknown, never guessed from a name. Exact: the TypeScript language server
  (`tsc --lsp`, installed by nodewise into `~/.cache/nodewise/ts`), and scope and imports while it has not
  read the files as they are now (it runs in the background; reads never wait, and say how old
  its answer is). Unknown: `x.m()` where nothing resolved `x`; it may reach every method `m`.
- `callers` lists the exact callers, then "may also be reached from (unknown receiver)". A rename
  changes the exact uses and lists the unknown ones (and a call that may reach another method of
  the same name); a removal names its unknown users; `unused` lists what has no exact and no
  unknown user. Entry points: each mod's default-exported class, its `init` and its `render`.
- JSON, Python and shell files are not nodes.
- `nodewise nodes`, `find`, `show`, `callers`, `callees`, `context`, `search` work as for Rust.
  `nodewise show tally::main` gives a module's imports and nodes. There are no contracts: the verdict
  is the mods' check.

## Code several mods hold is one node

A mod cannot import from outside its folder, so mods hold copies of the code they share. nodewise finds
them itself: a function, class or constant with the same name and the same code (white space aside)
in several files is ONE node, `shared::<file>::<name>`, with several placements (a class with its
methods). The same code under another name or in another form (an arrow constant, other local
names) is a `similar_body` note that offers the rename and `copies_join` that make it one. No shared folder or
nodewise.toml line is needed; a shared folder, when there is one, is one more placement.

- Reads show it once, with `placements (3, written together): ...`; `callers` covers every mod.
- A change to it (body, doc, rename, removal) is written in every placement in the same call.
- A mod that imports a shared node from a file of its own that lacks it (`import { plural } from
  "./lib/text.js"`) gets the node written there, with what it needs from its file: only what the
  mod uses, never a whole file.
- Placements follow from use. The change that removes a mod's last use of a shared node takes
  that mod's placement out in the same change, and says so; one that leaves a node used nowhere
  names `node_remove` for it. Judged once, at the end of the script. Placements that were unused
  before (`nodewise unused` lists them) go with `== placements_from_use <node>` (or `all`).
- A copy that differs (a hand edit, a pull) is no longer that node, and no change writes over it.
  It is said once, when it appears; `nodewise copies` lists every one, `nodewise copies <name>` shows the
  diff against the code as nodewise last wrote it. The shared id stays with the placements that still
  hold that code, even one. `nodewise.copies_join(name, file)` makes them one again with that file's
  code; or rename one to keep two.
- Copies are found by code only: the same name with other code (two constants `KEY` with other
  values) is two nodes.

## Changes

The same scripts as for Rust (`nodewise run file.js`, `nodewise run -e`, the plain `== op` format):

- `body_replace`, `body_set`: inside a node.
- `node_add("<mod>::<file>", code, {after})`: functions, classes, constants (one of the same
  name is replaced); `import` lines in the code join the module's. A new file is made.
  `node_add("<mod>::<file>::<Class>", code)` adds or replaces methods.
- `node_remove(nodes, {with_callers, with_used})`: also takes the imports and export-list entries
  that name them, and the imports only their code used. Refused while other code uses them.
- `node_move(nodes, "<mod>::<file>")` or `node_move(nodes, "<shared folder>::<file>")` (plain:
  `== node_move a b c <module>`, the last name is the module): the text with its spacing, its
  imports, `export` only where code outside the new module uses it, every import of it (a
  shared module through each mod's copy, made where a mod has none). A target that is a node,
  or a new module under an existing file's name, is refused.
- `rename(node, new)`: the definition, its uses, the imports of it everywhere, `ns.name`, export
  lists. A method: its definition and `this.name` in its class; other `.name` uses are listed.
- `use_add("<mod>::<file>", 'import { x } from "./y.js"')`.
- `replace_in("<mod>::<file>", old, new)`, and `body_replace` on a module (`lib::labels`), a file
  path, `mod.json` or a layout file: text outside the nodes too (a header, the imports).
- `doc_set("<mod>::<file>", text)`: the module's header comment (`//` lines at its top);
  `doc_set(node, text)`: the `//` lines above a node. An empty text takes them out.

`nodewise diff [<commit>]` shows the change as a plain diff (new files whole); `nodewise undo` takes back the
last change script (refused when its files changed since). The read hook blocks `git diff` and
`git show` on code; it lets `git status` and searches of docs through.

The verdict: every changed file parses, then the host app's check on each mod holding a changed
file, in a private sandbox (its own home, a private Xvfb). Under a second. It proves the mods
load and draw once; it does not know what the change was meant to do: read the change's lines
(`changed:`, `nodewise diff`) and take a picture.

## Pictures

- `nodewise picture <mod> [--size 480x360] [--props '{"k": 1}']`: one mod alone in the window.
- `nodewise picture --layout layouts/look.json [--size 1200x800]`: a whole look.
- `--do '<command> [<JSON args>]'` (repeat, in order) runs host app commands before the shot:
  `--do 'workspace.new {"name": "demo"}'` opens a workspace, so the parts that show only with one
  (title bar, tab rows) appear. The host app's command list names them. `--theme <name>`
  draws with a theme (a preset or `themes/<name>.json`); a lone mod is on the default theme.
- `--do` also takes what a user does, mixed with commands in the same order: `click X Y [right]`,
  `move X Y`, `scroll DY`, `key K` (`enter`, `escape`, `tab`, `up`, `ctrl+s`, `a`), `type <text>`,
  `wait <ms>`. X and Y are pixels in the window; xdotool drives the app's Xvfb, so the picture shows
  what a click or a key did: `nodewise picture counter --do 'click 100 40' --do 'type 12' --do 'key
  enter'`. Each step adds about 0.2 s.
- `--settle <ms>` (600): how long the app draws first; a widget that updates later needs more.

Each runs a private copy of the host app (own HOME and app home, private Xvfb, own session) that
nodewise stops and removes after the picture. It prints the picture's path and what the app's
status and log report: a mod that failed to load or threw while drawing, a step that failed, and
a picture of one flat colour (nothing drawn).
