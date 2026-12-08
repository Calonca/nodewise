# Splitting a crate

A change rebuilds the checks of the crate it touches, all of it. A large crate makes every change
slow; nodewise says so on the change when the crate is large and its build was slow (`[notes]
large_crate_lines`, `slow_build_seconds`).

    nodewise crate split <crate> --plan

Read only. It offers groups of modules that can be a crate of their own: the crate depends on the
new one, and the new one uses nothing that stays (each group is a module with everything it uses).
For each: its lines, the links that would cross the boundary, what must become public, and what a
typical change would rebuild after the split (from the crate's last commits: how often a change
touched the group). Below, the cycles that keep the largest modules in, and the core (the modules
most others use) with what holds it; each with the smallest move that breaks it
(`nodewise.node_move(node, module)`). The same crate gives the same plan.

    == crate_split <crate> into <new-crate> plan=1
    == crate_split <crate> into <new-crate> db config

One change: the new crate (manifest with the dependencies its code names, workspace member, the
crate's dependency on it), the module files moved, `crate::m` paths and `use` lines rewritten in
the crate and in every crate that named them, `include_str!` paths written from the new place,
visibility widened only where the boundary needs it (each listed), contracts kept beside the code
following their nodes. Refused, naming the links, when the two crates would depend on each other.
It takes modules; a node goes into a module of its own first. `nodewise undo` takes the whole split back.
