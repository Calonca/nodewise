# What a contract is

A contract is a short promise about one function or one UI component. Four parts, the same text in
every programming language, written in a comment or annotation above the code:

1. **Shape**: what goes in and what comes out, in a small neutral set of types.
2. **Examples**: a few worked cases, input and expected output.
3. **Rules**: a few statements that hold for every input.
4. **Errors and effects**: which errors it may return; for UI, which events it sends.

It does not prove the function right. It gives checks that are run against the real code: every
example, and every rule on many generated inputs. The guarantee is as strong as what is written.

## Logic example

```
contract convert
  in   value: number, from: unit, to: unit
  out  number | error(unknown_unit, wrong_kind)
  example convert(1, km, m)  = 1000
  example convert(0, c, f)   = 32
  example convert(1, km, kg) = error(wrong_kind)
  rule    convert(x, u, u) = x
  rule    convert(convert(x, a, b), b, a) ≈ x
```

## How it lets the parent be written first

The parent turns the line "12 km in mi" into "7.46 mi":

```
contract convert_line
  in   line: text
  out  text | error(bad_line)
  calls parse_quantity, convert
  example convert_line("1 km in m") = "1000 m"
  example convert_line("hello")     = error(bad_line)
```

`convert` does not exist yet: its body is only `todo!()`. The system builds a stand-in from its
contract:

- For an input that matches an example, it returns that example's output.
- For any other input, it stops with a message naming the missing example and the call that adds
  it (`nodewise.example_add("convert", "convert(5, m, cm) = <value>")`). It never makes up an answer.

So one agent writes and tests `convert_line` against the stand-in, while another writes the real
`convert` and is checked against the same examples and rules. Both were held to one text, so they fit.

## UI example

The history panel of the calculator in `examples/calculator/` (`calc_app::history::history`):

```
contract history
  size    260 x fill
  example shows text("History"), text("Results appear here. Press one to use it again.")
  example state new() |> edit("2+3") |> evaluate shows list(1), item("2+3 = 5")
  example state new() |> edit("2+3") |> evaluate |> edit("7") on click(item("2+3 = 5")) then line = "2+3"
```

Each example builds a state (`new()`, then the state's methods), and says what the component shows
or what an event does to the state. A UI contract covers structure and events. How it looks is
checked with pictures, not with the contract.

## Rewriting in another language

Because the contract is not written in the host language, `rewrite(convert)` in another language is
checked by the same examples and rules, unchanged.

## What it cannot do

- Catch a bug that no example and no rule mentions.
- Say that the contract itself is the right design.
