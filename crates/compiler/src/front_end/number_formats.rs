//! `to_char` for numbers, see [`NumberFormat`]. The number gets the digits that the format has after the point first, and then it's a text:
//!
//! ```text
//! to_char(x, 'FM999,990.00')  →  format(x::DECIMAL(9, 2)::VARCHAR)
//! ```

use super::{
    expression::{Scope, constant_text, exact, is_null},
    types::{self, float},
    unsupported,
};
use crate::{Comparison, Expr, NumberFormat, Result, TextFunction, Type};
use sqlparser::ast;

/// `None` if it's about something else than a number.
pub fn to_char(expr: &ast::Expr, value: &ast::Expr, format: &ast::Expr, scope: &mut dyn Scope) -> Option<Result<Expr>> {
    let value = exact(value, scope).ok()?.without_small();
    let is_number = types::is_exact_number(value.ty) || value.ty.is_float();
    if !is_number || types::is_null(&value) {
        return None;
    }
    let Some(format) = constant_text(format) else {
        return Some(if is_null(format) { Ok(Expr::null(Type::Text)) } else { unsupported(format!("`{expr}`, because the format isn't a constant")) });
    };
    Some(NumberFormat::new(&format).map_or_else(|reason| unsupported(format!("the format `{format}` for a number: {reason}")), |format| formatted(value, format)))
}

fn formatted(value: Expr, format: NumberFormat) -> Result<Expr> {
    // Its largest number has 20 digits.
    let value = if value.ty == Type::UInt64 { types::cast(value, Type::Decimal { digits: 20, scale: 0 })? } else { value };
    // One more digit is enough to see that it's too large.
    let ty = Type::Decimal { digits: (format.whole + 1 + format.scale) as u8, scale: format.scale as u8 };
    let value = types::cast(within(value, format.whole as u32)?, ty)?;
    Ok(Expr::of_text(TextFunction::FormatNumber(format.into()), types::concat(vec![value])?))
}

/// The same number if it has at most this many digits before the point, and otherwise the first one that has more.
fn within(value: Expr, most: u32) -> Result<Expr> {
    let ty = value.ty;
    let limits = if ty.is_float() {
        [1.0, -1.0].map(|sign: f64| float(sign * 10f64.powi(most as i32), ty))
    } else {
        let (digits, scale) = types::digits(ty).expect("it's a number");
        let digits = (digits - scale) as u32;
        if digits <= most {
            return Ok(value);
        }
        let limit = Expr::decimal(10i128.pow(most), Type::Decimal { digits: most as u8 + 1, scale: 0 });
        [limit.clone(), types::negative(limit)?].map(|limit| types::cast(limit, ty)).into_iter().collect::<Result<Vec<_>>>()?.try_into().expect("there are two")
    };
    let is_beyond = |op, limit: &Expr| types::compare(op, value.clone(), limit.clone());
    let [most, least] = &limits;
    Ok(Expr::case(is_beyond(Comparison::Ge, most)?, most.clone(), Expr::case(is_beyond(Comparison::Le, least)?, least.clone(), value)))
}
