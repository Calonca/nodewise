//! The contract language: finding contract blocks in source files and parsing them.
//! The grammar is in `docs/contract-language.md`.

pub mod ast;
mod lex;
mod parse;
mod print;

pub use ast::*;
pub use parse::parse_contract;
pub use print::number as format_number;

/// Why a contract does not parse, with the line in its block (1 = the `contract` line).
#[derive(Debug, Clone, PartialEq)]
pub struct ParseError {
    pub line: usize,
    pub message: String,
}

impl ParseError {
    pub fn at(line: usize, message: impl Into<String>) -> ParseError {
        ParseError { line, message: message.into() }
    }
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ParseError {}

/// Names are compared without case and without `_`: `division_by_zero` matches `DivisionByZero`.
pub fn same_name(a: &str, b: &str) -> bool {
    norm(a) == norm(b)
}

pub fn norm(a: &str) -> String {
    a.chars().filter(|c| *c != '_').flat_map(char::to_lowercase).collect()
}

/// A contract block as found in a file.
#[derive(Debug, Clone)]
pub struct Block {
    pub name: String,
    /// `contract <name>` and the block's lines, comment marks and the common indent removed.
    pub text: String,
    /// 1-based, inclusive.
    pub start_line: usize,
    pub end_line: usize,
    /// From the start of the first line to the end of the last (its newline included).
    pub byte_range: std::ops::Range<usize>,
}

/// Finds the contract blocks: a comment line `<comment> contract <name>`, then the comment lines
/// under it, at the same column and indented more after the comment mark. A line ending in `\`
/// goes on on the next comment line, whatever its indent.
pub fn extract_blocks(source: &str, comment: &str) -> Vec<Block> {
    let mut out = vec![];
    let lines: Vec<&str> = source.split_inclusive('\n').collect();
    let mut offs = vec![0usize];
    for l in &lines {
        offs.push(offs.last().unwrap() + l.len());
    }
    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].trim_start();
        let after = t.strip_prefix(comment).filter(|r| !r.starts_with('/') && !r.starts_with('!'));
        let Some(name) = after.map(str::trim_start).and_then(|r| r.strip_prefix("contract ")) else {
            i += 1;
            continue;
        };
        let col = lines[i].len() - t.len();
        let after = after.unwrap();
        let base = after.len() - after.trim_start().len();
        let mut text = format!("contract {}\n", name.trim());
        let mut j = i + 1;
        let mut cont = false;
        while j < lines.len() {
            let u = lines[j].trim_start();
            let Some(body) = u.strip_prefix(comment) else { break };
            let ind = body.len() - body.trim_start().len();
            let content = body.trim();
            if !cont && (lines[j].len() - u.len() != col || ind <= base || content.is_empty()) {
                break;
            }
            text.push_str("  ");
            text.push_str(content);
            text.push('\n');
            cont = content.ends_with('\\');
            j += 1;
        }
        out.push(Block {
            name: name.trim().to_string(),
            text,
            start_line: i + 1,
            end_line: j,
            byte_range: offs[i]..offs[j],
        });
        i = j;
    }
    out
}
