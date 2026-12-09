# Agents in parallel

- Each agent works in its own git worktree. That worktree has its own `.nodewise/` (database, check
  copies, records), which git ignores. Never point one worktree's nodewise at another's.
- Work and check in your worktree (nodewise indexes by itself; after a `git` checkout or merge,
  `nodewise index` takes a moment). Commit to your own branch
  only, with contracts and pictures in the same commits as the code.
- The one who merges does it in the main worktree:
  1. `git merge <branch>`. Contracts are comments, so they merge like code. A conflict inside a
     contract block is resolved like code too.
  2. `nodewise index`, then `nodewise check --all --fresh` (every check runs again; its last line names the programs it ran without building them again, kept from exactly the same sources and compiler). Changes from separate branches
     can break each other only once they are together.
  3. `nodewise view` shows what the merge changed.
  Then remove the worktree.

Every build nodewise starts in a worktree stays in that worktree (`.nodewise/`, or the folder `[build]
target` in nodewise.toml names); dependencies are copied from a cache of the machine. For a cargo run
of your own, `eval "$(nodewise target)"` first.

Every command that takes a second or more ends with one line on stderr of where its time went
(`time: 9.5 s (build checks 7.6, paint 2.1, ...)`; `--json` has it as `time`).

The machine may queue builds (its own settings, never the project's): nothing to do. Your own cargo
runs go through the machine's queue too, at most 4G.
