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

`convert` does not exist yet. The system builds a stand-in from its contract:

- For an input that matches an example, it returns that example's output.
- For any other input, it returns a value of the right shape that obeys the rules
  (`convert(5, m, m)` returns 5).
- It refuses a call the contract does not allow, so a parent that passes a wrong argument fails now.

So one agent writes and tests `convert_line` against the stand-in, while another writes the real
`convert` and is checked against the same examples and rules. Both were held to one text, so they fit.

## UI example

```
contract mode_menu
  in     modes: list<text>, current: text
  emits  mode_chosen(text)
  rule    current in modes
  example shows button(current)
  example on click(button)       shows list(modes)
  example on click(item("Converter")) emits mode_chosen("Converter")
```

A UI contract covers structure and events. How it looks is checked with pictures, not with the contract.

## Rewriting in another language

Because the contract is not written in the host language, `rewrite(convert)` in another language is
checked by the same examples and rules, unchanged.

## What it cannot do

- Catch a bug that no example and no rule mentions.
- Say that the contract itself is the right design.
