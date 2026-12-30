//! Calculating with [large decimals](crate::large).

use super::{Arithmetic, Comparison, Expr, ExprKind, Type};
use crate::{Error, RowFunction, TextFunction, large::{LARGEST, LargeFunction, LargeKind, PIECES, calculated, from_bytes, to_bytes}, text::{cannot_convert, no_result, not_converted}};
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

/// An expression that fails with this [error](crate::error_at) if the condition is true. If that's null, it isn't.
fn unless(is_wrong: Expr, error: &[u8], value: Expr) -> Expr {
    match is_wrong.kind {
        ExprKind::Constant(0) | ExprKind::Null => value,
        _ => {
            let error = Expr::case(is_wrong, Expr::text(error).rest(), Expr::constant(0, Type::Int64));
            Expr { ty: value.ty, kind: ExprKind::Parsed { value: Box::new(value), error: Box::new(error) } }
        }
    }
}

/// An empty text stands for a number that can't be calculated.
fn unless_empty(value: Expr, error: &str) -> Expr {
    unless(is_empty(&value), &no_result(error), value)
}

fn is_empty(value: &Expr) -> Expr {
    let len = Expr::of_text(TextFunction::Length, value.clone().as_text(Type::Text));
    match len.kind {
        ExprKind::Constant(len) => Expr::constant((len == 0) as i64, Type::Boolean),
        ExprKind::Null => Expr::null(Type::Boolean),
        _ => Expr::compare(Comparison::Eq, len, Expr::constant(0, Type::Int64)),
    }
}

/// Both sides of a calculation, if it's this one.
fn sides(expr: &Expr, wanted: Arithmetic) -> Option<(&Expr, &Expr)> {
    if let ExprKind::Arithmetic { op, left, right } = &expr.kind && *op == wanted { Some((left, right)) } else { None }
}

/// The number of a constant, however many bits it needs.
fn known(value: &Expr) -> Option<i128> {
    if let ExprKind::Constant(number) = value.kind { Some(number as i128) } else { value.large_constant() }
}

/// Together with a number that has 64 bits, this never has more than 38 digits.
const SAFE: i128 = LARGEST / 2;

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
        if let (Some(left), Some(right)) = (known(&left), known(&right)) && let Some(result) = calculated(op, left, right).filter(|number| number.unsigned_abs() <= LARGEST as u128) {
            return Expr::of_large_constant(result, scale);
        }
        if let Arithmetic::Add | Arithmetic::Subtract = op && let Some(more) = known(&right) {
            let more = if op == Arithmetic::Add { more } else { -more };
            if more == 0 {
                return left.enlarged();
            }
            // Several constants are a single one, such as in `u + 1`, where that's added to 2^63 and what's stored for a `UBIGINT`.
            if let Some((value, before)) = left.with_constant() && (before + more).abs() <= SAFE {
                return Expr::large_arithmetic(Arithmetic::Add, value.clone(), Expr::of_large_constant(before + more, scale), scale);
            }
        }
        // This always works.
        if op.divides() && left.ty.is_large() && let ExprKind::Constant(divisor @ (..=-1 | 1..)) = right.kind {
            return of_values(LargeKind::DividedBy { op, scale, divisor }, vec![left]);
        }
        let is_small = |side: &Expr| !side.ty.is_large() || side.large_constant().is_some_and(|number| number.abs() <= SAFE);
        let always_works = match op {
            Arithmetic::Add | Arithmetic::Subtract => is_small(&left) && is_small(&right),
            // At most 2^126.
            Arithmetic::Multiply => !left.ty.is_large() && !right.ty.is_large(),
            _ => false,
        };
        let is_swapped = right.ty.is_large() && !left.ty.is_large();
        let values = if is_swapped { vec![right, left] } else { vec![left, right] };
        let result = of_values(LargeKind::Calculated { op, scale, is_swapped }, values);
        if always_works {
            return result;
        }
        unless_empty(result, &if op.divides() { Error::DivisionByZero.to_string() } else { TOO_LARGE.into() })
    }

    /// If it's a number with 64 bits plus a constant, both of these.
    fn with_constant(&self) -> Option<(&Expr, i128)> {
        let ExprKind::OfRow { function: RowFunction::Large(LargeFunction { kind: LargeKind::Calculated { op, is_swapped, .. }, .. }), values } = &self.kind else { return None };
        let [first, second] = &values[..] else { return None };
        match (op, known(first), known(second)) {
            (Arithmetic::Add, Some(number), None) if !second.ty.is_large() => Some((second, number)),
            (Arithmetic::Add, None, Some(number)) if !first.ty.is_large() => Some((first, number)),
            (Arithmetic::Subtract, None, Some(number)) if !first.ty.is_large() && !is_swapped => Some((first, -number)),
            _ => None,
        }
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
        let value = unless(is_beyond, &no_result(&Error::OutOfRange.to_string()), value);
        if value.ty.is_text() || value.ty == ty { value } else { value.cast(ty) }
    }

    /// The decimal that a text stands for. Null if there's none and `or_null` is set, and otherwise an error.
    pub fn text_to_large(text: Expr, ty: Type, or_null: bool) -> Expr {
        let Type::Decimal { digits, scale } = ty else { unreachable!("it's a decimal") };
        let error = if let ExprKind::Text(text) = &text.kind { cannot_convert(text.bytes(), ty) } else { format!("a text to {ty}") };
        let value = Expr::of_text(TextFunction::LargeDecimal { digits, scale }, text);
        if or_null { value.or_null() } else { unless(is_empty(&value), &not_converted(&error), value) }
    }

    /// The text that a small decimal was read from, if it was. Not for constants, whose text is gone.
    pub fn unparsed(&self) -> Option<&Expr> {
        if let ExprKind::OfText { function: TextFunction::Parse { .. }, value } = &self.kind { Some(value) } else { None }
    }

    /// The same for the closest decimal to a float with 64 bits.
    pub fn float_to_large(float: Expr, ty: Type, or_null: bool) -> Expr {
        let Type::Decimal { digits, scale } = ty else { unreachable!("it's a decimal") };
        let value = of_values(LargeKind::OfFloat { digits, scale }, vec![float]);
        if or_null { value.or_null() } else { unless_empty(value, &Error::OutOfRange.to_string()) }
    }

    /// The same number as another decimal, or null if it doesn't fit.
    pub fn large_cast_or_null(self, ty: Type) -> Expr {
        let Type::Decimal { digits, scale: to } = ty else { unreachable!("it's a decimal") };
        let mut value = self.enlarged();
        while value.ty.scale() != to {
            let from = value.ty.scale();
            // At most as many zeros as fit in 64 bits. Of several steps, only the last one may round.
            let scale = to.clamp(from.saturating_sub(18), from + 18);
            let unit = 10i64.pow(scale.abs_diff(from) as u32);
            value = if scale > from {
                of_values(LargeKind::Calculated { op: Arithmetic::Multiply, scale, is_swapped: false }, vec![value, Expr::constant(unit, Type::Int64)])
            } else if scale > to {
                of_values(LargeKind::DividedBy { op: Arithmetic::Divide, scale, divisor: unit }, vec![value])
            } else {
                of_values(LargeKind::Rounded { scale, divisor: unit }, vec![value])
            };
        }
        let most = 10i128.pow(digits as u32) - 1;
        let beyond = |op, limit| Expr::compare_large(op, value.clone(), Expr::of_large_constant(limit, to));
        let has_none = if most < LARGEST { is_empty(&value).or(beyond(Comparison::Lt, -most)).or(beyond(Comparison::Gt, most)) } else { is_empty(&value) };
        Expr::case(has_none, Expr::null(value.ty), value).as_text(Type::LargeDecimal { digits, scale: to })
    }

    /// Null instead of an empty text.
    fn or_null(self) -> Expr {
        Expr::case(is_empty(&self), Expr::null(self.ty), self)
    }

    /// Divides by a power of ten, and rounds to the closest number, or to the one further away from 0 in the middle.
    pub fn large_rounded(self, divisor: i64, scale: u8) -> Expr {
        of_values(LargeKind::Rounded { scale, divisor }, vec![self])
    }

    /// If the front end divides by a power of ten and rounds here: the value, and that power. There's a single function for it.
    pub fn as_rounded(&self) -> Option<(&Expr, i64)> {
        // x / 100 + x % 100 * 2 / 100
        let (quotient, more) = sides(self, Arithmetic::Add)?;
        let (value, unit) = sides(quotient, Arithmetic::Divide)?;
        let (twice, by) = sides(more, Arithmetic::Divide)?;
        let (rest, two) = sides(twice, Arithmetic::Multiply)?;
        let is_same = by == unit && two.kind == ExprKind::Constant(2) && sides(rest, Arithmetic::Remainder) == Some((value, unit));
        if let ExprKind::Constant(divisor) = unit.kind && is_same { Some((value, divisor)) } else { None }
    }

    /// Hides that a decimal has 128 bits, for the front end. The planner takes this away before anything else looks at it.
    pub fn as_small(self) -> Expr {
        let Type::LargeDecimal { digits, scale } = self.ty else { return self };
        Expr { ty: Type::Decimal { digits, scale }, kind: ExprKind::Cast(Box::new(self)) }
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

    /// What this is a piece of, if it's one.
    pub fn whole(&self) -> Option<&Expr> {
        match &self.kind {
            ExprKind::OfRow { function: RowFunction::Large(function), values } if matches!(function.kind, LargeKind::Piece { .. }) => values.first(),
            _ => None,
        }
    }

    /// A number in parts with 64 bits, of which the first one is the largest: `(a * unit + b) * unit + c`. All of them together always fit in 128 bits.
    pub fn of_parts(parts: Vec<Expr>, unit: i64, scale: u8) -> Expr {
        let calculated = |op, values| of_values(LargeKind::Calculated { op, scale, is_swapped: false }, values);
        let add = |all: Expr, part: Expr| calculated(Arithmetic::Add, vec![calculated(Arithmetic::Multiply, vec![all, Expr::constant(unit, Type::Int64)]), part]);
        parts.into_iter().reduce(add).expect("there are several")
    }

    /// These parts and the unit, if it's made like that.
    pub fn parts_with_64_bits(&self) -> Option<(Vec<&Expr>, i64)> {
        let (first, last) = self.calculated_by(Arithmetic::Add)?;
        let (before, unit) = first.calculated_by(Arithmetic::Multiply)?;
        let ExprKind::Constant(unit) = unit.kind else { return None };
        let mut parts = if before.ty.is_large() { before.parts_with_64_bits().filter(|(_, other)| *other == unit)?.0 } else { vec![before] };
        parts.push(last);
        (!last.ty.is_large()).then_some((parts, unit))
    }

    fn calculated_by(&self, wanted: Arithmetic) -> Option<(&Expr, &Expr)> {
        match &self.kind {
            ExprKind::OfRow { function: RowFunction::Large(LargeFunction { kind: LargeKind::Calculated { op, .. }, .. }), values } if *op == wanted => Some((&values[0], &values[1])),
            _ => None,
        }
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
        if self.is_composite() {
            return self.map_parts(|part| part.clone().for_front_end());
        }
        if !self.ty.is_large() {
            return self;
        }
        let ty = Type::Decimal { digits: 38, scale: self.ty.scale() };
        self.large_constant().map_or(Expr::null(ty), |number| Expr::decimal(number, ty))
    }

    /// A constant for the front end that can have more than 64 bits.
    pub fn decimal(number: i128, ty: Type) -> Expr {
        Expr { ty, kind: i64::try_from(number).map_or(ExprKind::LargeConstant(number), ExprKind::Constant) }
    }
}
