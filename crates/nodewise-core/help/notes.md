# Notes and the project's rules

After each change, nodewise looks at the nodes the change wrote, and only those, and prints a note for
each one that breaks a rule. A note is advice: the verdict still passes. A change with nothing to
say prints nothing. The notes come from a cache of per-node facts (`.nodewise/notes-cache.json`), in
milliseconds.

## Built-in notes: `[notes]` in nodewise.toml

    [notes]
    long_function = 60      # lines of a body (default: clippy.toml's too-many-lines-threshold, else 60)
    similar_body = 0.85     # code this close to another node's (Dice of their normalised tokens)
    large_crate_lines = 15000  # with slow_build_seconds: a crate this big whose checks build slowly
    slow_build_seconds = 3     # gets a note on the change (once per session) naming `nodewise crate split`
    too_many_params = 6     # (default: clippy.toml's too-many-arguments-threshold, else 6)
    deep_nesting = 4        # braces nested inside a body
    unused = true           # nothing uses it (JavaScript: no exact and no unknown user)

`false` turns one off. JavaScript also notes a function written in as one more placement of a
shared node (`copies`).

Duplicates are found by code alone. A function declaration, a function or arrow held in a constant
and a method are one kind of unit (Rust: a fn, a closure in a `const`, a method); parameters and
locals count by position, strings and numbers by their type only, so a renamed copy written as an
arrow is still found ("the same code, whatever the name, form and local names, as ..."), with the
two ways to make them one (which name stays is yours to say). Units under 30 tokens, and near
matches of fewer than five lines (wrappers around helpers that exist), are not reported. A class
most of whose methods are another's is said once, for the class ("4 of 5 methods of `System` are
the same in ..."). `nodewise notes --all` lists the largest first (lines times similarity).

Each finding shows an id, `[dup-1a2b3c4d]`. A duplicate kept on purpose:

    [notes.ignore]
    dup-1a2b3c4d = "each mod paints its own line"

An ignore with no reason does not count; `nodewise notes --all` lists ignores that match nothing now.

## The project's rules: `[[rule]]`

    [[rule]]
    name = "no-anyhow"
    say = "use the crate's own error type, not anyhow"
    forbid_use = "anyhow"     # a crate, path, function or macro: `anyhow::Result`, `unwrap`, `println!`
    in = "crates/core"        # optional: a crate, module, mod or folder
    lang = "rust"             # optional: `rust` or `js`
    level = "refuse"          # `note` (the default) prints; `refuse` fails the change

Other kinds: `forbid_text = "..."` (plain text in a body), `max_lines`, `max_params`, `max_depth`,
`name_style = true` (Rust: snake_case functions, CamelCase types, SCREAMING_CASE constants;
JavaScript: camelCase functions, PascalCase classes). `forbid_use` sees a path written out and the
names a `use` or `import` line brings in from it.

A refusal fails the verdict of the change that wrote the code; the code stays (`nodewise undo` takes it
back). Code that was already there never blocks a change.

## Exceptions

`allow <rule>: <reason>` in the node's contract or doc comment (`/// allow no-anyhow: wraps the
library's own errors`). An `allow` without a reason does not count. The built-in notes take one
too (`allow long_function: a table of cases`).

## The debt

`nodewise notes --all` lists every node's notes and breaches; `nodewise notes --all --rule no-anyhow` one
rule's; `nodewise notes <node>...` some nodes'.
