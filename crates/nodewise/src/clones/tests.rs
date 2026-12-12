use super::unit;

#[test]
fn a_renamed_arrow_is_the_same_unit_as_a_declaration() {
    let decl = "export function viewport(size, margin) {\n  const inner = Math.max(0, size.w - margin * 2);\n  const tall = Math.max(0, size.h - margin * 2);\n  return { w: inner, h: tall, ratio: tall === 0 ? 0 : inner / tall };\n}";
    let arrow = "export const winSize = (box, pad) => {\n  const wide = Math.max(0, box.w - pad * 2);\n  const tall = Math.max(0, box.h - pad * 2);\n  return { w: wide, h: tall, ratio: tall === 0 ? 0 : wide / tall, };\n};";
    assert_eq!(unit(decl, true), unit(arrow, true));
    assert!(unit(decl, true).is_some());
}

#[test]
fn an_expression_body_is_the_block_that_returns_it() {
    assert_eq!(unit("const twice = n => n * 2;", true), unit("function double(x) { return x * 2; }", true));
    assert_eq!(
        unit("label() { return `${this.name}: ${this.seen}`; }", true),
        unit("title() { return \"x\"; }", true)
    );
}

#[test]
fn names_from_outside_stay() {
    assert_ne!(
        unit("function a(x) { return Math.max(x, 1); }", true),
        unit("function b(x) { return Math.min(x, 1); }", true)
    );
    assert_ne!(unit("function a(x) { return x.w; }", true), unit("function b(x) { return x.h; }", true));
}

#[test]
fn rust_forms_are_one_unit() {
    let f = unit("pub fn clamp(v: f64, lo: f64) -> f64 {\n    if v < lo { lo } else { v }\n}", false);
    let c = unit("const CLAMP: fn(f64, f64) -> f64 = |x, floor| if x < floor { floor } else { x };", false);
    let m = unit("fn bound<T: Into<f64>>(&self, a: f64, b: f64) -> f64 { if a < b { b } else { a } }", false);
    assert!(f.is_some());
    assert_eq!(f, c);
    assert_eq!(f, m);
    assert_eq!(unit("pub struct S { a: u8 }", false), None);
    assert_eq!(unit("const N: u32 = 3;", false), None);
}
