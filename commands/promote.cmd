# `nodewise promote` in a project that names no program says what to add.
in projects/no-program
$ nodewise promote
> error: nodewise.toml names no program: add `[program] package = "<package>"` and `bin = "<binary>"`
exit 1

# Going back with nothing kept: the same, the program comes first.
in projects/no-program
$ nodewise promote --back
> error: nodewise.toml names no program: add `[program] package = "<package>"` and `bin = "<binary>"`
exit 1
