//! Calculating with [large decimals](crate::large).

use super::{Arithmetic, Comparison, Expr, ExprKind, Type};
use crate::{Error, RowFunction, TextFunction, large::{LARGEST, LargeFunction, LargeKind, PIECES, from_bytes, to_bytes}, text::no_result};
use std::array::from_fn;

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

/// An expression that fails with this if the condition is true. If that's null, it isn't.
fn unless(is_wrong: Expr, error: &str, value: Expr) -> Expr {
    match is_wrong.kind {
        ExprKind::Constant(0) | ExprKind::Null => value,
        _ => {
            let error = Expr::case(is_wrong, Expr::text(&no_result(error)).rest(), Expr::constant(0, Type::Int64));
            Expr { ty: value.ty, kind: ExprKind::Parsed { value: Box::new(value), error: Box::new(error) } }
        }
    }
}

/// An empty text stands for a number that can't be calculated.
fn unless_empty(value: Expr, error: &str) -> Expr {
    let len = Expr::of_text(TextFunction::Length, value.clone().as_text(Type::Text));
    let is_empty = match len.kind {
        ExprKind::Constant(len) => Expr::constant((len == 0) as i64, Type::Boolean),
        ExprKind::Null => len,
        _ => Expr::compare(Comparison::Eq, len, Expr::constant(0, Type::Int64)),
    };
    unless(is_empty, error, value)
}

const TOO_LARGE: &str = "the result of a calculation needs more than 38 digits";

impl Expr {
    /// The same decimal with 128 bits.
    pub fn enlarged(self) -> Expr {
        let scale = self.ty.scale();
        if self.ty.is_large() { self } else { of_values(LargeKind::Same { scale }, vec![self]) }
    }

    /// Calculates with the numbers of two decimals, one of which can also be a whole number. The result has this many digits after the point, and fails if it needs more than 38 in
    /// total.
    pub fn large_arithmetic(op: Arithmetic, left: Expr, right: Expr, scale: u8) -> Expr {
        let is_swapped = right.ty.is_large() && !left.ty.is_large();
        // Dividing by a constant other than 0 always works.
        let always_works = matches!(op, Arithmetic::Floor | Arithmetic::Modulo) || op.divides() && matches!(right.kind, ExprKind::Constant(1..));
        let values = if is_swapped { vec![right, left] } else { vec![left, right] };
        let result = of_values(LargeKind::Calculated { op, scale, is_swapped }, values);
        if always_works { result } else { unless_empty(result, &if op.divides() { Error::DivisionByZero.to_string() } else { TOO_LARGE.into() }) }
    }

    pub fn large_abs(self) -> Expr {
        let scale = self.ty.scale();
        of_values(LargeKind::Abs { scale }, vec![self])
    }

    /// Compares two decimals with the same scale, of which at least one is large.
    pub fn compare_large(op: Comparison, left: Expr, right: Expr) -> Expr {
        Expr::compare_texts(op, left.enlarged(), right.enlarged())
    }

    /// The same number with another type for decimals or whole numbers. Fails if that can't have it.
    pub fn large_cast(self, ty: Type) -> Expr {
        let scale = self.ty.scale();
        let (min, max) = match ty {
            Type::Decimal { digits, .. } => (1 - 10i128.pow(digits as u32), 10i128.pow(digits as u32) - 1),
            _ => (ty.limits().min as i128, ty.limits().max as i128),
        };
        let beyond = |op, limit| Expr::compare_large(op, self.clone(), Expr::of_large_constant(limit, scale));
        let is_beyond = if max < LARGEST { beyond(Comparison::Lt, min).or(beyond(Comparison::Gt, max)) } else { Expr::constant(0, Type::Boolean) };
        let value = match ty {
            Type::Decimal { digits: digits @ 19.., scale } => self.clone().as_text(Type::LargeDecimal { digits, scale }),
            _ => of_values(LargeKind::Whole, vec![self.clone()]),
        };
        let value = unless(is_beyond, &Error::OutOfRange.to_string(), value);
        if value.ty.is_text() || value.ty == ty { value } else { value.cast(ty) }
    }

    /// The closest float with 64 bits.
    pub fn large_to_float(self) -> Expr {
        let scale = self.ty.scale();
        of_values(LargeKind::Float { scale }, vec![self])
    }

    pub fn large_to_text(self) -> Expr {
        let scale = self.ty.scale();
        of_values(LargeKind::Text { scale }, vec![self])
    }

    /// All [pieces](LargeKind::Piece) of a large decimal.
    pub fn pieces(&self) -> [Expr; PIECES as usize] {
        from_fn(|number| of_values(LargeKind::Piece { number: number as u8 }, vec![self.clone()]))
    }

    /// A sum, given those of all pieces.
    pub fn of_pieces(sums: [Expr; PIECES as usize], scale: u8) -> Expr {
        unless_empty(of_values(LargeKind::Pieces { scale }, sums.into()), TOO_LARGE)
    }

    /// A constant that doesn't fit in 64 bits.
    pub fn of_large_constant(number: i128, scale: u8) -> Expr {
        Expr::text(&to_bytes(number)).as_text(Type::LargeDecimal { digits: 38, scale })
    }

    /// If it's a constant that doesn't fit in 64 bits, its number.
    pub fn large_constant(&self) -> Option<i128> {
        match (&self.kind, self.ty) {
            (ExprKind::LargeConstant(number), _) => Some(*number),
            (ExprKind::Text(text), Type::LargeDecimal { .. }) => Some(from_bytes(text.bytes())),
            _ => None,
        }
    }

    /// The constant that takes the place of a subquery in the front end, which only knows small decimals. See [`ExprKind::LargeConstant`].
    pub fn for_front_end(self) -> Expr {
        if !self.ty.is_large() {
            return self;
        }
        let ty = Type::Decimal { digits: 38, scale: self.ty.scale() };
        let Some(number) = self.large_constant() else { return Expr::null(ty) };
        Expr { ty, kind: i64::try_from(number).map_or(ExprKind::LargeConstant(number), ExprKind::Constant) }
    }
}
