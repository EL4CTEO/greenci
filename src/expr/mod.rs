//! GitHub Actions expression language: `${{ ... }}`.
//!
//! The pipeline is the classic one: [`lexer`] turns text into tokens,
//! [`parser`] builds an [`Expr`] tree, [`eval`] walks it against a set of
//! [`Contexts`]. Values are plain [`serde_json::Value`]s, so `toJSON` and
//! `fromJSON` are free and contexts can be stored on disk as they are.

mod eval;
mod lexer;
mod parser;
mod template;

pub use eval::{Contexts, Status, evaluate, is_truthy, loose_eq, num, to_display};
pub use parser::{Expr, parse};
pub use template::{eval_condition, eval_string, eval_template, eval_value, has_expression};

use std::fmt;

/// An error in an expression, with the position (in characters) where it
/// was found, relative to the start of the expression text.
#[derive(Debug, Clone, PartialEq)]
pub struct ExprError {
    pub message: String,
    pub pos: usize,
}

impl ExprError {
    pub(crate) fn new(message: impl Into<String>, pos: usize) -> Self {
        Self { message: message.into(), pos }
    }
}

impl fmt::Display for ExprError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (at position {})", self.message, self.pos + 1)
    }
}

impl std::error::Error for ExprError {}
