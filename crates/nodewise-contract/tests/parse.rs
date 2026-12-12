use nodewise_contract::*;

fn block(src: &str) -> Contract {
    let b = extract_blocks(src, "//");
    assert_eq!(b.len(), 1, "{b:?}");
    parse_contract(&b[0].text).unwrap_or_else(|e| panic!("{e}\n{}", b[0].text))
}

#[test]
fn logic_contract() {
    let c = block(
        r#"
// contract evaluate
//   in      source: text
//   out     number | error(empty, incomplete, division_by_zero, unknown_name(text))
//   example evaluate("2 + 3 * 4") = 14
//   example evaluate("1 / 0")     = error(division_by_zero)
//   example evaluate("0.1+0.2")   ~= 0.3
//   gen     x: number(-1000..1000)
//   rule    evaluate(format_number(x)) ≈ x when abs(x) < 1e9 and x is ok
/// A doc comment
pub fn evaluate(source: &str) -> Result<f64, Error> { todo!() }
"#,
    );
    assert_eq!(c.name, "evaluate");
    assert_eq!(c.ins, vec![Param { name: "source".into(), ty: Type::Text }]);
    let out = c.out.unwrap();
    assert_eq!(out.ok_type(), &Type::Number);
    assert_eq!(out.error_variants().unwrap()[3].payload, vec![Type::Text]);
    assert_eq!(c.examples.len(), 3);
    assert_eq!(c.examples[0].to_string(), "evaluate(\"2 + 3 * 4\") = 14");
    assert_eq!(
        c.examples[1].expected,
        Expr::Call { name: "error".into(), args: vec![Expr::Name { name: "division_by_zero".into() }] }
    );
    assert_eq!(c.examples[2].cmp, Cmp::Approx);
    assert_eq!(c.gens[0].generator, Gen::Number { lo: -1000.0, hi: 1000.0 });
    assert_eq!(c.rules[0].to_string(), "evaluate(format_number(x)) ≈ x when abs(x) < 1000000000 and x is ok");
    assert_eq!(c.rules[0].line, 8);
}

#[test]
fn methods_pipes_records_and_types() {
    let c = parse_contract(
        "contract Calculator.edit\n  in self: Calculator, text: text\n  type Entry = {line: text, value: option<number>}\n  type Key = enum(digit(int), op(text), clear)\n  calls Calculator.preview, evaluate\n  example new() |> edit(\"2+\") |> preview = none\n  example new().edit(\"1\").line = \"1\"\n  rule len(x) >= 0\n  gen x: list(one_of(1, 2), max 3)\n  example f({a: [1, -2.5], b: none}) = -x + 2 * y\n",
    )
    .unwrap();
    assert_eq!(c.ins[0].ty, Type::Named { name: "Calculator".into() });
    assert_eq!(c.types[0].ty.to_string(), "{line: text, value: option<number>}");
    assert_eq!(c.types[1].ty.to_string(), "enum(digit(int), op(text), clear)");
    assert_eq!(c.calls, vec!["Calculator.preview", "evaluate"]);
    assert_eq!(c.examples[0].call.to_string(), "new() |> edit(\"2+\") |> preview");
    assert!(matches!(c.examples[1].call, Expr::Field { .. }));
    assert_eq!(c.examples[2].expected.to_string(), "-x + 2 * y");
    assert_eq!(c.examples[2].call.to_string(), "f({a: [1, -2.5], b: none})");
}

#[test]
fn ui_contract() {
    let c = block(
        r#"
    // contract keypad
    //   in      calc: Calculator
    //   emits   mode_chosen(text), closed
    //   size    fill x 110..300
    //   example shows button("7"), button("+"), text("History")
    //   example state new() |> edit("2+") shows text("The expression is incomplete")
    //   example state new() on click(button("7")) then line = "7"
    //   example on click(item("Converter")) emits mode_chosen("Converter")
    //   example on type(input, "2+3") shows text("= 5") hides text("0")
    //   example on key("escape") then line = ""
    //   example on click(button("Calculator")), click(item("Converter")) shows text("km") then mode = converter
    //   example on click(button("x")) on type(input, "1") shows text("1")
    //   example state new() |> converter.edit("1") |> toggle_menu then line = "1"
    //   example at 400 x 300 shows text("History")
    //   exception slow: the first render loads fonts fingerprint 0a1b needed render_ms > 200
    //   note    the keys follow the phone layout
    fn keypad() {}
"#,
    );
    assert_eq!(c.emits.len(), 2);
    assert_eq!(c.size.unwrap().width, Dim::Fill);
    assert_eq!(c.size.unwrap().height, Dim::Range { lo: 110.0, hi: 300.0 });
    assert_eq!(c.ui.len(), 10);
    assert_eq!(c.ui[9].stage, Some((400.0, 300.0)));
    assert_eq!(c.ui[9].to_string(), "at 400 x 300 shows text(\"History\")");
    assert_eq!(c.ui[0].to_string(), "shows button(\"7\"), button(\"+\"), text(\"History\")");
    assert_eq!(
        c.ui[1].to_string(),
        "state new() |> edit(\"2+\") shows text(\"The expression is incomplete\")"
    );
    assert_eq!(c.ui[2].to_string(), "state new() on click(button(\"7\")) then line = \"7\"");
    assert_eq!(c.ui[4].outcomes.len(), 2);
    assert_eq!(c.ui[5].events[0].value, Some(Expr::Text { value: "escape".into() }));
    // Several events, in order: with commas or with `on` again.
    assert_eq!(c.ui[6].events.len(), 2);
    assert_eq!(c.ui[6].outcomes.len(), 2);
    assert_eq!(
        c.ui[6].to_string(),
        "on click(button(\"Calculator\")), click(item(\"Converter\")) shows text(\"km\") then mode = converter"
    );
    assert_eq!(c.ui[7].events.len(), 2);
    // A method of a state held in a field: `|> converter.edit("1")`.
    assert_eq!(c.ui[8].state.as_ref().unwrap().to_string(), "new() |> converter.edit(\"1\") |> toggle_menu");
    let e = &c.exceptions[0];
    assert_eq!((e.check.as_str(), e.reason.as_str()), ("slow", "the first render loads fonts"));
    assert_eq!(e.fingerprint.as_deref(), Some("0a1b"));
    assert_eq!(e.needed.as_deref(), Some("render_ms > 200"));
    assert_eq!(c.notes.len(), 1);
}

#[test]
fn errors_name_the_line() {
    let e = parse_contract("contract f\n  in x: number\n  exmple f(1) = 2\n").unwrap_err();
    assert_eq!(e.line, 3);
    assert!(e.message.contains("unknown line `exmple`"), "{e}");
    let e = parse_contract("contract f\n  example f(1) 2\n").unwrap_err();
    assert!(e.message.contains("expected a comparison"), "{e}");
    let e = parse_contract("contract f\n  example f(\"a) = 2\n").unwrap_err();
    assert!(e.message.contains("closing"), "{e}");
    let e = parse_contract("contract f\n  rule f(x) = x when x\n").unwrap_err();
    assert!(e.message.contains("comparison"), "{e}");
    assert!(parse_contract("contract f g\n").is_err());
}

#[test]
fn blocks_end_and_continue() {
    let src = "// contract a\n//   in x: number\n//   example a(1, \\\n// 2) = 3\n//\n// not part\nfn a() {}\n//contract b\n//  out text\nfn b() {}\n/// contract c\n";
    let b = extract_blocks(src, "//");
    assert_eq!(b.len(), 2);
    assert_eq!((b[0].start_line, b[0].end_line), (1, 4));
    let c = parse_contract(&b[0].text).unwrap();
    assert_eq!(c.examples[0].call.to_string(), "a(1, 2)");
    assert_eq!(b[1].name, "b");
    assert_eq!(&src[b[1].byte_range.clone()], "//contract b\n//  out text\n");
}

#[test]
fn prints_minus_zero() {
    let c = parse_contract("contract f\n  example f(-0) = \"0\"\n").unwrap();
    assert_eq!(c.examples[0].to_string(), "f(-0) = \"0\"");
}

#[test]
fn prints_field_of_a_pipe_in_parentheses() {
    let c = parse_contract("contract f\n  example (new() |> evaluate).line = \"5\"\n").unwrap();
    assert_eq!(c.examples[0].to_string(), "(new() |> evaluate).line = \"5\"");
}

#[test]
fn several_variables_on_one_gen_line() {
    let c =
        parse_contract("contract f\n  gen x: number(-5..5), u: one_of(a, b)\n  rule f(x, u) = x\n").unwrap();
    assert_eq!(c.gens.len(), 2);
    assert_eq!(c.gens[1].var, "u");
    let c =
        parse_contract("contract f\n  gen a, b: number(0..9), u: one_of(x, y)\n  rule f(a, b) = f(b, a)\n")
            .unwrap();
    assert_eq!(c.gens.iter().map(|g| g.var.as_str()).collect::<Vec<_>>(), ["a", "b", "u"]);
}

#[test]
fn focus_is_an_event() {
    let c = parse_contract("contract bind_keyboard\n  example state new() |> edit(\"12\") on focus(input(\"12\")), key(\"escape\") then line = \"\"").unwrap();
    let ex = &c.ui[0];
    assert_eq!(ex.events.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(), ["focus", "key"]);
    assert!(ex.events[0].target.is_some());
}
