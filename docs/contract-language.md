# The contract language

A contract is a promise about one node (a function, a type or a UI component). Its text is the same in
every host language. It sits in a marked comment block directly above its node; doc comments and
attributes may stand between the block and the node.

```rust
// contract evaluate
//   in      source: text
//   out     number | error(empty, incomplete, division_by_zero, domain, out_of_range)
//   example evaluate("2 + 3 * 4") = 14
//   example evaluate("1 / 0")     = error(division_by_zero)
//   gen     x: number(-1000..1000)
//   rule    evaluate(format_number(x)) ≈ x when abs(x) < 1e9
pub fn evaluate(source: &str) -> Result<f64, Error> { ... }
```

## The block

- It starts with a line `// contract <name>` (`#` instead of `//` in hosts that comment with `#`).
- It goes on over the next comment lines that are indented more than the first, and ends at the
  first line that is not. A line ending in `\` continues on the next one.
- `<name>` is the node's name: `evaluate`, or `Type.method` for a method (`Expr.eval`).
- Each line starts with a keyword. The order is free; each keyword may repeat except `in` and `out`.
- `in`, `out`, `calls` and `type` repeat the code: leave them out and nodewise takes them from the
  signature and the links. Write `out` when it lists errors, or a `type` line when it says more
  than the code. A node with no contract block at all has the shape of its code. Write a contract
  where it says something the shape does not: public functions, methods that change their state,
  components. Private helpers need none. `nodewise.contract_trim()` in a script drops the lines the code already says.

## Lines

```
in      <param>: <type>, ...          inputs; for a method the first is `self: <Type>`
out     <type>                        output; `none` (or no line) for none
type    <Name> = <type>               a named type, declared once in the project
calls   <name>, ...                   nodes it uses (optional, checked against the database)
example <expr> = <value>              exact; `≈` (or `~=`) for numbers within 1e-9 relative
recorded <expr> = <value>             what the code does today, not what it should (written by
                                      `nodewise adopt`); checked like an example until it is
                                      reviewed and made an `example`, or the code is fixed
gen     <var>: <generator>, ...       how a rule's variables are generated (default: from their type);
                                      `gen a, b: number(0..9)` gives two variables the same generator
rule    <expr> <cmp> <expr> [when <cond>]
emits   <event>(<type>, ...), ...     UI: the events it sends
size    <dim> x <dim>                 UI: the space it takes
example [state <expr>] shows <elem>, ...
example [state <expr>] on <event>(<elem>[, <value>]) <outcome>
note    <text>                        free text, ignored by checks
exception <check>: <reason> [fingerprint <hex>] [needed <expr>]
```

### Types

`number`, `int`, `text`, `bool`, `none`, `list<T>`, `map<K, V>`, `option<T>`, a tuple `(T, U)`,
a record `{a: T, b: U}` (a struct with those fields),
an enum `enum(a, b, c)` or with payloads `enum(number(number), name(text))`, an error
`error(a, b(text))`, a named type (`Expr`, any name not in the list above), and a choice `T | U`
(only in `out`, usually `T | error(...)`).

- A type alias is declared as what it stands for: `type Spanned = (Token, int)` for
  `type Spanned = (Token, usize);`.
- A type the project does not define is written by its last name: `View`, `Formatter`, and
  `Termination` for a `main` that returns `impl Termination`. A component's own output is not
  checked; a function that returns a component's value says `out View` (or `option<View>`).
- `fmt::Result` is `none | error(...)`, and `io::Result<T>` is `T | error(...)`.
- `main` that returns `()` has no `out` line.

### Values

```
14   -2.5   1e-12   inf   -inf   nan   "text"   true   false   none   [1, 2]   (token, 0)
{line: "2", error: none}
pi              an enum variant with no payload (written in snake_case)
number(2)       an enum variant with a payload; several values: binary(add, number(1), number(2))
Expr.binary(add, number(1), number(2))   a variant with its type, when a node has the same name
error(empty)    an error; error(unknown_name("foo")) with its payload, error(unknown_name) any payload
```

Names are compared without case and without `_`, so `division_by_zero` matches `DivisionByZero`.

### Expressions (in examples, rules, states)

```
f(a, b)          a call of a node; arguments are values or expressions
look::error()    a node by its path, when its name is taken (`error`) or shared
x.f(a)           a method: the same as f(x, a) for a node `X.f`
x |> f(a)        f(x, a); when f gives none, the result is x (for a state changed in place)
x.field          a field (read through the reader the rules file names for wrappers like Signal)
-x  x + y  x - y  x * y  x / y     on numbers; `+` also joins texts
abs(x)  len(x)   built in
```

A rule compares two expressions with `=`, `≈`, `!=`, `<`, `<=`, `>` or `>=`. Its condition after
`when` is one or more comparisons joined by `and`; a comparison may also be `x is error`,
`x is error(kind)` or `x is ok`. A rule holds for every generated value of its variables; it is run
on many of them (100 by default, set in the rules file). Anything that needs more than one comparison
is a hand-written test.

### Generators

`number(a..b)`, `int(a..b)`, `text(<alphabet>, max <n>)`, `bool`, `one_of(v1, v2, ...)`,
`list(<generator>, max <n>)`. A variable with no `gen` line takes its type's default.

### UI

```
emits   mode_chosen(text)
size    fill x 110                    each side: fill, a number of pixels, min N, or N..M
example shows text("History")
example state new() |> edit("2+") shows text("The expression is incomplete")
example state new() on click(button("7")) then line = "7"
example on click(item("Converter")) emits mode_chosen("Converter")
```

- An element is a kind and its visible label: `button("7")`, `text("= 5")`, `input("2+3")`,
  `row`, `list(3)` (a list of three items). No positions, no colours.
- `state <expr>` builds the state the component is rendered with; without it, the default state.
- An event: `click(<elem>)`, `type(<elem>, "text")`, `focus(<elem>)`, `key("escape")`. Several
  events run in order: `on click(button("2")), click(button("+"))`.
- An outcome: `shows <elem>, ...`, `hides <elem>`, `emits <event>(<value>)`, or `then <field> = <value>`
  (a field of the state after the event). A `recorded` UI example may name no outcome: its
  approved picture is what it records.

## Not in the language

Loops, quantifiers, several comparisons in one rule, positions and colours. These are hand-written
tests or pictures.
