//! SQL text to syntax tree: a hand-written lexer and a recursive-descent
//! parser, with Pratt parsing for expressions.

pub mod ast;
mod lexer;
mod parser;

pub use parser::parse;
