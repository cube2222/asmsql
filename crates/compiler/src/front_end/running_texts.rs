//! `string_agg` and `array_agg` over windows that grow with each row, as in `string_agg(s, ',') OVER (PARTITION BY p ORDER BY o)`.
//!
//! Each row has the first part of what the whole partition has. So that's made only once, and each row only needs to know how long its part is:
//!
//! ```text
//! string_agg(s, ',') OVER (PARTITION BY p ORDER BY o)
//!     → the first sum(strlen(s) + 1) OVER (PARTITION BY p ORDER BY o) - 1 bytes of string_agg(s, ',' ORDER BY o) OVER (PARTITION BY p)
//! array_agg(x) OVER (PARTITION BY p ORDER BY o)
//!     → (array_agg(x ORDER BY o) OVER (PARTITION BY p))[1:nullif(count(1) OVER (PARTITION BY p ORDER BY o), 0)]
//! ```
//!
//! All texts of a partition share their memory in this way, while other engines need as much as for all of them together. This only works if rows with the same key are in the
//! same frame, as in the usual one with `RANGE`, because their order in both isn't always the same.

use super::expression::constant_text;
use sqlparser::ast::{
    self, FunctionArg, FunctionArgExpr, FunctionArgumentClause, FunctionArgumentList, FunctionArguments, Ident, ObjectName, WindowFrameBound, WindowFrameUnits, WindowSpec, WindowType,
};

/// The first bytes of a text, given how many. Nobody can write a function with this name by accident.
pub const START_OF_TEXT: &str = "start of text";

pub fn call(name: Ident, arguments: Vec<ast::Expr>, over: Option<WindowSpec>, filter: Option<Box<ast::Expr>>) -> ast::Expr {
    let args = arguments.into_iter().map(|argument| FunctionArg::Unnamed(FunctionArgExpr::Expr(argument))).collect();
    let args = FunctionArguments::List(FunctionArgumentList { duplicate_treatment: None, args, clauses: vec![] });
    of_arguments(name, args, over, filter)
}

fn of_arguments(name: Ident, args: FunctionArguments, over: Option<WindowSpec>, filter: Option<Box<ast::Expr>>) -> ast::Expr {
    ast::Expr::Function(ast::Function {
        name: ObjectName::from(vec![name]),
        uses_odbc_syntax: false,
        parameters: FunctionArguments::None,
        args,
        filter,
        null_treatment: None,
        over: over.map(WindowType::WindowSpec),
        within_group: vec![],
    })
}

fn number(number: usize) -> ast::Expr {
    ast::Expr::value(ast::Value::Number(number.to_string(), false))
}

/// The same in another way, if it's one of those.
pub fn rewritten(expr: &ast::Expr) -> Option<ast::Expr> {
    // With all fields, so that there can't be another one that nobody looks at.
    let ast::Expr::Function(ast::Function { name, uses_odbc_syntax: false, parameters: FunctionArguments::None, args: FunctionArguments::List(list), filter, null_treatment: None, over: Some(WindowType::WindowSpec(window)), within_group }) = expr else {
        return None;
    };
    let FunctionArgumentList { duplicate_treatment: None, args, clauses } = list else { return None };
    let WindowSpec { window_name: None, partition_by, order_by, window_frame } = window else { return None };
    let grows = window_frame.as_ref().is_none_or(|frame| {
        let is_usual = matches!((&frame.start_bound, &frame.end_bound), (WindowFrameBound::Preceding(None), None | Some(WindowFrameBound::CurrentRow)));
        is_usual && frame.units != WindowFrameUnits::Rows
    });
    if !grows || order_by.is_empty() || !clauses.is_empty() || !within_group.is_empty() {
        return None;
    }
    let values = args.iter().map(|argument| if let FunctionArg::Unnamed(FunctionArgExpr::Expr(value)) = argument { Some(value) } else { None }).collect::<Option<Vec<_>>>()?;
    let whole = || {
        let clauses = vec![FunctionArgumentClause::OrderBy(order_by.clone())];
        let args = FunctionArguments::List(FunctionArgumentList { duplicate_treatment: None, args: args.clone(), clauses });
        let window = WindowSpec { window_name: None, partition_by: partition_by.clone(), order_by: vec![], window_frame: None };
        of_arguments(Ident::new(name.to_string()), args, Some(window), filter.clone())
    };
    let so_far = |name: &str, value: ast::Expr| call(Ident::new(name), vec![value], Some(window.clone()), filter.clone());
    let binary = |left: ast::Expr, op: ast::BinaryOperator, right: ast::Expr| ast::Expr::BinaryOp { left: Box::new(left), op, right: Box::new(right) };
    match (&name.to_string().to_lowercase()[..], &values[..]) {
        ("string_agg", [value, separator]) => {
            let more = number(constant_text(separator)?.len());
            let text = ast::Expr::Cast { kind: ast::CastKind::Cast, expr: Box::new((*value).clone()), data_type: ast::DataType::Text, format: None };
            let size = binary(call(Ident::new("strlen"), vec![text], None, None), ast::BinaryOperator::Plus, more.clone());
            let len = binary(so_far("sum", size), ast::BinaryOperator::Minus, more);
            Some(call(Ident::with_quote('"', START_OF_TEXT), vec![whole(), len], None, None))
        }
        ("array_agg" | "list", [_]) => {
            // All rows count, also those with a null. If a filter leaves none, it's null, and not an empty list.
            let count = call(Ident::new("nullif"), vec![so_far("count", number(1)), number(0)], None, None);
            let part = ast::Subscript::Slice { lower_bound: Some(number(1)), upper_bound: Some(count), stride: None };
            Some(ast::Expr::CompoundFieldAccess { root: Box::new(whole()), access_chain: vec![ast::AccessExpr::Subscript(part)] })
        }
        _ => None,
    }
}
