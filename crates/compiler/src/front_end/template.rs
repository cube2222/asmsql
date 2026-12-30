//! Expressions that are written as SQL, with others in place of some names.

use super::{statement::parsed_expr, walk::walk_mut};
use sqlparser::ast::{Expr, VisitorMut};
use std::ops::ControlFlow;

/// Puts values in place of names without quotes. What's in a value stays as it is.
pub fn filled(template: &str, values: &[(&str, &Expr)]) -> Expr {
    struct Fill<'a>(&'a [(&'a str, &'a Expr)]);
    impl VisitorMut for Fill<'_> {
        type Break = ();

        fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            if let Expr::Identifier(name) = expr
                && name.quote_style.is_none()
                && let Some((_, value)) = self.0.iter().find(|(other, _)| *other == name.value)
            {
                *expr = if matches!(value, Expr::BinaryOp { .. } | Expr::UnaryOp { .. }) { Expr::Nested(Box::new((*value).clone())) } else { (*value).clone() };
            }
            ControlFlow::Continue(())
        }
    }
    let mut result = parsed_expr(template);
    _ = walk_mut(&mut result, &mut Fill(values));
    result
}
