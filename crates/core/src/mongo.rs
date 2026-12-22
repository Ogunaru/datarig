//! MongoDB JSON command tooling: tolerant lexer, balanced top-level statement splitter,
//! strict order-preserving JSON command parser, and safety classifier.

pub mod lex;
pub mod parse;
pub mod risk;
pub mod split;

#[cfg(test)]
mod tests;
