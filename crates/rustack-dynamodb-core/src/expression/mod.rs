//! DynamoDB expression parsing and evaluation.
//!
//! This module provides a complete implementation of DynamoDB's expression language,
//! supporting condition/filter/key-condition expressions, update expressions, and
//! projection expressions. The pipeline is:
//!
//! 1. **Lexing**: Tokenize the expression string into a token stream.
//! 2. **Parsing**: Build an AST from the token stream using recursive descent.
//! 3. **Evaluation**: Walk the AST to evaluate conditions, apply updates, or project attributes.

pub mod ast;
pub mod cache;
pub mod evaluator;
pub mod parser;

pub use ast::{
    AttributePath, Expr, Operand, PathElement, UpdateExpr, collect_names_from_expr,
    collect_names_from_projection, collect_names_from_update, collect_paths_from_expr,
    collect_values_from_expr, collect_values_from_update,
};
pub use cache::{
    ExpressionCacheStats, MAX_EXPRESSION_CACHE_ENTRIES, clear_expression_cache,
    expression_cache_stats, parse_condition_cached, parse_projection_cached, parse_update_cached,
};
pub use evaluator::EvalContext;
pub use parser::{ExpressionError, parse_condition, parse_projection, parse_update};
