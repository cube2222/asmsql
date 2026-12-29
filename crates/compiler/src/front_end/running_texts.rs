//! `string_agg`, `array_agg` and `json_agg` over windows with an order, as in `string_agg(s, ',') OVER (PARTITION BY p ORDER BY o)`.
//!
//! Each row has a part of what the whole partition has. So that's made only once, and each row only needs to know where its part starts and ends:
//!
//! ```text
//! string_agg(s, ',') OVER (PARTITION BY p ORDER BY o)
//!     → the first sum(strlen(s) + 1) OVER (PARTITION BY p ORDER BY o) - 1 bytes of string_agg(s, ',' ORDER BY o) OVER (PARTITION BY p)
//! array_agg(x) OVER (PARTITION BY p ORDER BY o)
//!     → (array_agg(x ORDER BY o) OVER (PARTITION BY p))[1:nullif(count(1) OVER (PARTITION BY p ORDER BY o), 0)]
//! ```
//!
//! If the frame doesn't start with the partition, there's one more sum up to its end, and what's in the frame is subtracted from that.
//!
//! All texts of a partition share their memory in this way, while other engines need as much as for all of them together. Rows with the same key are in the same frames, except with
//! `ROWS`. Then their order has to be the same everywhere, so the [number of the row](super::random) is one more key.

use super::{expression::constant_text, random, windows::is_marked};
use sqlparser::ast::{
    self, FunctionArg, FunctionArgExpr, FunctionArgumentClause, FunctionArgumentList, FunctionArguments, Ident, ObjectName, OrderByExpr, WindowFrame, WindowFrameBound, WindowFrameUnits,
    WindowSpec, WindowType,
};

/// The bytes between two places of a text. Nobody can write a function with this name by accident.
pub const PART_OF_TEXT: &str = "part of text";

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
    let usual = WindowFrame { units: WindowFrameUnits::Range, start_bound: WindowFrameBound::Preceding(None), end_bound: None };
    let frame = window_frame.as_ref().unwrap_or(&usual);
    let has_rows = frame.units == WindowFrameUnits::Rows;
    if order_by.is_empty() && !has_rows || frame.end_bound.as_ref().is_some_and(is_marked) || !clauses.is_empty() || !within_group.is_empty() {
        return None;
    }
    let starts_first = matches!(frame.start_bound, WindowFrameBound::Preceding(None));
    let is_whole = starts_first && matches!(frame.end_bound, Some(WindowFrameBound::Following(None)));
    if is_whole && order_by.is_empty() {
        // That's possible as it is.
        return None;
    }
    let row = (has_rows && !is_whole).then(|| OrderByExpr { expr: random::current_row(), options: ast::OrderByOptions { sort: None, nulls_first: None }, with_fill: None });
    let order_by: Vec<OrderByExpr> = order_by.iter().cloned().chain(row).collect();
    let values = args.iter().map(|argument| if let FunctionArg::Unnamed(FunctionArgExpr::Expr(value)) = argument { Some(value) } else { None }).collect::<Option<Vec<_>>>()?;
    let name = &name.to_string().to_lowercase()[..];
    let whole = |name: &str| {
        let clauses = vec![FunctionArgumentClause::OrderBy(order_by.clone())];
        let args = FunctionArguments::List(FunctionArgumentList { duplicate_treatment: None, args: args.clone(), clauses });
        let window = WindowSpec { window_name: None, partition_by: partition_by.clone(), order_by: vec![], window_frame: None };
        of_arguments(Ident::new(name), args, Some(window), filter.clone())
    };
    let within = |name: &str, value: ast::Expr, frame: Option<WindowFrame>| {
        let window = WindowSpec { window_name: None, partition_by: partition_by.clone(), order_by: order_by.clone(), window_frame: frame };
        call(Ident::new(name), vec![value], Some(window), filter.clone())
    };
    let in_frame = |name: &str, value: ast::Expr| within(name, value, window_frame.clone());
    // `None` if it's the same.
    let up_to_end = |name: &str, value: ast::Expr| (!starts_first).then(|| within(name, value, Some(WindowFrame { start_bound: WindowFrameBound::Preceding(None), ..frame.clone() })));
    let binary = |left: ast::Expr, op: ast::BinaryOperator, right: ast::Expr| ast::Expr::BinaryOp { left: Box::new(left), op, right: Box::new(right) };
    let minus = |left: ast::Expr, right: ast::Expr| binary(left, ast::BinaryOperator::Minus, right);
    match (name, &values[..]) {
        ("string_agg" | "json_group_object" | "json_object_agg" | "jsonb_object_agg", [_, _]) | ("array_agg" | "list" | "json_group_array" | "json_agg" | "jsonb_agg", [_]) if is_whole => Some(whole(name)),
        ("string_agg", [value, separator]) => {
            let more = number(constant_text(separator)?.len());
            let text = ast::Expr::Cast { kind: ast::CastKind::Cast, expr: Box::new((*value).clone()), data_type: ast::DataType::Text, format: None };
            let size = binary(call(Ident::new("strlen"), vec![text], None, None), ast::BinaryOperator::Plus, more.clone());
            let own = in_frame("sum", size.clone());
            let [from, to] = up_to_end("sum", size).map_or([number(0), own.clone()], |all| [minus(all.clone(), own), all]);
            Some(call(Ident::with_quote('"', PART_OF_TEXT), vec![whole(name), from, minus(to, more)], None, None))
        }
        (name @ ("array_agg" | "list" | "json_group_array" | "json_agg" | "jsonb_agg"), [_]) => {
            // All rows count, also those with a null. If a filter leaves none, it's null, and not an empty list.
            let own = || in_frame("count", number(1));
            let count = call(Ident::new("nullif"), vec![own(), number(0)], None, None);
            let plus = |left: ast::Expr, right: ast::Expr| binary(left, ast::BinaryOperator::Plus, right);
            let [first, last] = up_to_end("count", number(1)).map_or([number(1), count.clone()], |all| [plus(minus(all.clone(), own()), number(1)), plus(minus(all, own()), count)]);
            let part = ast::Subscript::Slice { lower_bound: Some(first), upper_bound: Some(last), stride: None };
            let root = Box::new(whole(if name.starts_with("json") { "array_agg" } else { name }));
            let list = ast::Expr::CompoundFieldAccess { root, access_chain: vec![ast::AccessExpr::Subscript(part)] };
            Some(if name.starts_with("json") { call(Ident::new("to_json"), vec![list], None, None) } else { list })
        }
        _ => None,
    }
}
