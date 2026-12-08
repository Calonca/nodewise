# Contracts

The language: `docs/contract-language.md`.

Write in a contract only what the code does not say: examples, rules, errors, UI lines. The
shape (`in`, `out`, `calls`, `type`) comes from the signature. Public functions, methods that
change their state and components need examples; private helpers need no contract.
Contract first, body after: a body of `todo!()` gets a stand-in that answers the examples.
The verdict of your last script is the check you hand back. Run `nodewise check` (it runs what
changed and reuses the rest) only after changes made outside nodewise scripts, such as a `git`
merge.

- If a check fails because nodewise generated wrong code (a compile error in `.nodewise/check/`, a name
  resolved to the wrong node), the tool is wrong. Don't bend the contract around it: report the
  message and the contract line.
- `x |> m` passes on what `m` returns. If `m` returns a value rather than the changed state, you
  can't chain on after it.
- `error(...)` always means an error value of a `Result`. A function that returns a bare error type
  is matched by its variant: `unexpected("+", 2)`.
- Use a `gen` line with `one_of(...)` for inputs that must be valid. A `when` that throws away most
  of the cases fails.
- A name that two nodes share must be given in full (`calc_app::parts::display`). The error lists
  the full names.

## Methods that override others

A trait's method (required or default) and a base class's method are nodes; each override knows what
it overrides. `nodewise show` on a base lists its overrides (and, for a trait, the implementers that take
its default or lack it); on an override, what it overrides and, in JavaScript, whether it calls it
(`super`). `nodewise callers` of an override adds "may be reached through <base> from ..."; `nodewise callees`
of a caller adds the overrides a call through a base may reach. An override is used when its base is.

Changes follow the family in one script: `rename` renames the base, every override and every call;
`signature_set` on a base gives each override the same signature and names the bodies to look at;
`node_remove` of an override says what its calls now run (refused when the base has no default);
a Rust base goes only with its overrides in the same call. A trait or base class that gains a method
lists the implementers that lack it.

Contracts inherit (Rust): a rule or example on a base method runs for every implementer, with
`self` as the implementer's value (`{}`, for a type without fields; one with fields says so and
needs its own examples). Write `rule len(self.hello()) > 0` once on the trait's method; an override
adds its own examples. A base rule an override breaks fails on that override, which is how a
weakened rule is found: nodewise runs the base's rules against it, it does not compare the rules.
