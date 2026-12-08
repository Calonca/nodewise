---
name: nodewise
description: Use when working in a project kept by nodewise (it has a nodewise.toml): reading, changing and checking its code goes through nodewise.
---

# nodewise

The code is nodes (functions, types, components, tests, macros), each with a contract (examples in
the comment above it). Never read or edit `.rs` source files directly (`cat`, `sed`, `grep`, `rg`,
`git diff` are blocked by a hook); use nodewise commands instead.

A project of JavaScript mods (`[ui] kind = "mods"` in nodewise.toml) is JavaScript: the same reads and
change scripts, no contracts, and code several mods hold as copies kept as one node, written in
every placement. Read `nodewise help js` first there.

## Read in one call
- `nodewise context <names> "<texts>"`: compact by default (short named nodes whole; long or
  text-matched nodes as signature + matching lines with line numbers, plus doc matches). Pass
  `--full` for whole bodies.
- `nodewise find <name or text or question>`: searches nodes, fields/variants (`Type.field`), modules,
  code lines, and docs (the `[prose]` paths, `nodewise.toml`) in one call; multi-word questions fall back to
  semantic search (`nodewise search "<what it does>"`).
- `nodewise show <node|Type.field|module|file.rs|doc>...`: small nodes include numbered code; large nodes
  print a line-range outline first. Add `--match <text>`, `--lines A-B` (or `target:A-B` / `file.rs:LINE`),
  or `--body` for all.
- `nodewise callers <node|Type.field> [--lines]`, `nodewise callees <node>`, `nodewise map`, `nodewise unused`,
  `nodewise only <node>`.

## Change in one call
Put all steps in one plain text script (`nodewise run - <<'EOF'`, `--all` for prose/command checks,
`--bin` to leave a fast runnable binary in `.nodewise/trial/`):

```
== body_replace calc_core::format::format_number
old lines (whitespace-loose; add nth=2, near=LINE, or all=true if repeated)
== with
new lines (leave empty after == with to delete lines; also works on docs/toml)
== replace_in callers:format_number
old_call(x)
== with
new_call(x, true)
== rename Parser.peek next_token
== node_move parse_number parse_unit calc_core::units
== node_remove Unit.Feet calc_core::convert::feet_to_m with_used=true
== node_add calc_core::format after=format_number
fn pad(s: &str) -> String { format!("{s:>3}") }
```

Any op of `nodewise api` works as `== <op> ...` (`body_set`, `signature_set`, `use_add`, `use_remove`,
`example_add`, `file_set`). One run compiles/checks what it touched and prints the verdict: do not
follow it with `nodewise check` or `nodewise show`. A rename or removal lists the docs and text files that
still name the old name, or says that none does: no need to grep for it. Removing an enum variant
takes its match arms. `nodewise diff [<commit>]` shows the change as a plain diff; `nodewise undo` takes back
the last change script.

A project with `[store] contracts = "sidecar"` keeps its contracts in `.nodewise/contracts.json`, and its
files hold plain code: work the same way (reads show the contract, `contract_set`, `example_add`
and a `node_add` with its contract write there). A node renamed or removed outside nodewise is said on the
next call (its contract re-attached, or kept as an orphan). `nodewise convert --to sidecar|comments`
moves the contracts both ways.

After a change, notes on the nodes it wrote (a long function, a body like another node's, the
project's `[[rule]]`s in nodewise.toml) end its answer; a rule at level `refuse` fails the change, and
`allow <rule>: <reason>` in the node's contract or doc keeps it (`nodewise help notes`).

More: `nodewise help <topic>` (flow, change, read, contracts, js,
ui, app, parallel, debug, notes).
