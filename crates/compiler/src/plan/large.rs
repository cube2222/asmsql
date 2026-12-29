//! Calculating with [large decimals](crate::large).

use super::{Arithmetic, Comparison, Expr, ExprKind, Type};
use crate::{RowFunction, TextFunction, large::{LargeFunction, LargeKind, from_bytes, to_bytes}, text::no_result};

fn of_values(kind: LargeKind, values: Vec<Expr>) -> Expr {
    let large = values.iter().filter(|value| value.ty.is_large()).count();
    Expr::of_row(RowFunction::Large(LargeFunction { kind, large: large as u8, small: (values.len() - large) as u8 }), values)
}

impl LargeFunction {
    /// The same if some of the values are large now that had 64 bits.
    pub fn of_larger(self, values: Vec<Expr>) -> Expr {
        match (self.kind, &values[..]) {
            (LargeKind::Same { .. }, [value]) if value.ty.is_large() => value.clone(),
            _ => of_values(self.kind, values.into_iter().map(Expr::enlarged).collect()),
        }
    }
}

impl Type {
    /// Whether it's a decimal that can need more than 64 bits.
    pub fn is_large(self) -> bool {
        matches!(self, Type::LargeDecimal { .. })
    }

    /// Whether it's a decimal that isn't one of these, but can still turn out to be. The planner only decides that right before a query runs, so nothing may conclude from this
    /// type that a value fits in 64 bits.
    pub fn can_be_large(self) -> bool {
        matches!(self, Type::Decimal { digits: 19.., .. })
    }
}

impl Expr {
    /// The same decimal with 128 bits.
    pub fn enlarged(self) -> Expr {
        let scale = self.ty.scale();
        if self.ty.is_large() { self } else { of_values(LargeKind::Same { scale }, vec![self]) }
    }

    /// `+`, `-` or `*` of two decimals, or of a decimal and a whole number. The result has this many digits after the point, and fails if it needs more than 38 in total.
    pub fn large_arithmetic(op: Arithmetic, left: Expr, right: Expr, scale: u8) -> Expr {
        let is_swapped = right.ty.is_large() && !left.ty.is_large();
        let values = if is_swapped { vec![right, left] } else { vec![left, right] };
        let result = of_values(LargeKind::Calculated { op, scale, is_swapped }, values);
        let len = Expr::of_text(TextFunction::Length, result.clone().as_text(Type::Text));
        let number = |number: i64| Expr::constant(number, Type::Int64);
        if let ExprKind::Constant(1..) | ExprKind::Null = len.kind {
            return result;
        }
        let error = Expr::text(&no_result("the result of a calculation needs more than 38 digits")).rest();
        let error = Expr::case(Expr::compare(Comparison::Eq, len, number(0)), error, number(0));
        Expr { ty: result.ty, kind: ExprKind::Parsed { value: Box::new(result), error: Box::new(error) } }
    }

    /// Compares two decimals with the same scale, of which at least one is large.
    pub fn compare_large(op: Comparison, left: Expr, right: Expr) -> Expr {
        Expr::compare_texts(op, left.enlarged(), right.enlarged())
    }

    /// The closest float with 64 bits.
    pub fn large_to_float(self) -> Expr {
        let scale = self.ty.scale();
        of_values(LargeKind::Float { scale }, vec![self])
    }

    /// A constant that doesn't fit in 64 bits.
    pub fn of_large_constant(number: i128, scale: u8) -> Expr {
        Expr::text(&to_bytes(number)).as_text(Type::LargeDecimal { digits: 38, scale })
    }

    /// If it's a constant that has a large type, its number.
    pub fn large_constant(&self) -> Option<i128> {
        match &self.kind {
            ExprKind::Text(text) if self.ty.is_large() => Some(from_bytes(text.bytes())),
            _ => None,
        }
    }

    /// The same constant with 64 bits if that's enough.
    pub fn as_small_as_possible(self) -> Expr {
        match self.large_constant().map(i64::try_from) {
            Some(Ok(number)) => Expr::constant(number, Type::Decimal { digits: 38, scale: self.ty.scale() }),
            _ => self,
        }
    }
}
