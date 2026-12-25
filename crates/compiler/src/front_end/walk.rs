//! Goes through a part of the syntax tree with a visitor.
//!
//! The parser's own `visit` is generic, so the compiler makes a copy of the whole walk with its 900 functions for each kind of visitor. That
//! was more than half of the time for compiling this crate. So all visitors go through these two functions, which only need one copy.

use sqlparser::ast::{self, Visit, VisitMut, Visitor, VisitorMut};
use std::ops::ControlFlow;

pub fn walk(part: &impl Visit, visitor: &mut dyn Visitor<Break = ()>) -> ControlFlow<()> {
    part.visit(&mut Any(visitor))
}

pub fn walk_mut(part: &mut impl VisitMut, visitor: &mut dyn VisitorMut<Break = ()>) -> ControlFlow<()> {
    part.visit(&mut AnyMut(visitor))
}

struct Any<'a>(&'a mut dyn Visitor<Break = ()>);
struct AnyMut<'a>(&'a mut dyn VisitorMut<Break = ()>);

/// Two functions of a visitor that only pass on what they get, before and after a part.
macro_rules! both {
    ([$($reference:tt)+] $before:ident $after:ident $node:ty) => {
        fn $before(&mut self, node: $($reference)+ $node) -> ControlFlow<()> {
            self.0.$before(node)
        }

        fn $after(&mut self, node: $($reference)+ $node) -> ControlFlow<()> {
            self.0.$after(node)
        }
    };
}

/// These are all functions of the trait. If one was missing, a visitor that has it would silently not be asked.
macro_rules! pass_on {
    ($any:ident, $visitor:ident, $reference:tt) => {
        impl $visitor for $any<'_> {
            type Break = ();

            both!($reference pre_visit_query post_visit_query ast::Query);
            both!($reference pre_visit_select post_visit_select ast::Select);
            both!($reference pre_visit_relation post_visit_relation ast::ObjectName);
            both!($reference pre_visit_table_factor post_visit_table_factor ast::TableFactor);
            both!($reference pre_visit_expr post_visit_expr ast::Expr);
            both!($reference pre_visit_statement post_visit_statement ast::Statement);
            both!($reference pre_visit_value post_visit_value ast::ValueWithSpan);
            both!($reference pre_visit_ident post_visit_ident ast::Ident);
            both!($reference pre_visit_order_by post_visit_order_by ast::OrderBy);
            both!($reference pre_visit_order_by_expr post_visit_order_by_expr ast::OrderByExpr);
            both!($reference pre_visit_group_by post_visit_group_by ast::GroupByExpr);
        }
    };
}
pass_on!(Any, Visitor, [&]);
pass_on!(AnyMut, VisitorMut, [&mut]);
