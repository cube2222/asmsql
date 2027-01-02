//! Expressions with resolved columns and known types.

use super::{Arithmetic, Bounds, Column, Comparison, Exact, Type, conversion_can_fail, converted, float_order, numbers::{boolean, compared}};
use crate::{
    ConstantText, FloatFunction, JsonFunction, ListFunction, MomentFormat, Nulls, RowFunction, TextEnd, TextFunction, TextRange, ZoneFunction, ZoneKind,
    calendar::{self, DateFunction},
    json_values::{self, Found}, lists::{Item, ListKind, ListRow, list_of}, parse_text,
    print::{NumberForm, printed},
    text::unreadable,
    zones::printed_offset,
};
use std::{collections::BTreeSet, sync::Arc};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Expr {
    pub ty: Type,
    pub kind: ExprKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ExprKind {
    /// By its number in the input. If it's text, this stands for the first of its two numbers wherever it's not
    /// just part of a [`TextFunction`].
    Column(usize),
    /// The second number of a column with text, or of another function of one that is text again.
    Rest(Box<Expr>),
    /// Of the same. For everything else that is text, see [`Expr::of_text`].
    OfText { function: TextFunction, value: Box<Expr> },
    /// The value that a text stands for. Fails if `error` is neither 0 nor null, and then it's the address of what's wrong, even if the value
    /// is null. See [`Expr::parsed`].
    Parsed { value: Box<Expr>, error: Box<Expr> },
    Constant(i64),
    /// A decimal constant that needs more than 64 bits, but has the type of the others. Only the front end has these. The planner puts a
    /// [large decimal](crate::large) in its place before anything else looks at it.
    LargeConstant(i128),
    /// A constant that is text. As for a column, this also stands for the first of its two numbers.
    Text(ConstantText),
    /// The text of all of these, one right after the other. What isn't text looks as it does in a result. Null if one of them is.
    Concat(Vec<Expr>),
    /// A part of such a text: a whole number that doesn't look as usual.
    InForm { value: Box<Expr>, form: NumberForm },
    /// Of several values, of which the first ones are text and all others whole numbers. If some of them are constants, it can be an `OfText` instead,
    /// see [`Expr::of_row`].
    OfRow { function: RowFunction, values: Vec<Expr> },
    /// A list with something calculated for each value of another one. `others` are values of the row that this needs. Null if the list is. See [`Expr::each_value`].
    EachValue { list: Box<Expr>, others: Vec<Expr>, each: Box<Each> },
    /// A value that's calculated from the first two values of a list, and then from that and the next one, and so on. `others` are as above. Null if the list is.
    Reduced { list: Box<Expr>, others: Vec<Expr>, reduce: Box<Reduce> },
    /// A number for the row of the table, which is larger for each row that comes later. The build of a query adds this where the order of the table matters.
    /// See [`GroupState::place`](crate::GroupState::place).
    Place,
    /// A struct, or something else with one in it, as the columns that it has in a query, see [`Type::stored_types`]. Only the front end has these, and every plan has the
    /// single ones. So a field is an expression like any other, and all of them are null if the struct is.
    Composite(Vec<Expr>),
    /// The constant that isn't there, of any type.
    Null,
    /// A value that isn't known yet: the one of a subquery that has to run first. While a subquery is looked at, it's also one from
    /// the query around it. Nothing with this in it can run.
    Unknown,
    /// The first value where the condition is true, and otherwise the second one, also where it's null. Only what's picked
    /// can fail. If it's text, both of its numbers are picked on their own.
    Case { condition: Box<Expr>, then: Box<Expr>, otherwise: Box<Expr> },
    /// The larger or the smaller one of two values that aren't text. If one of them is null, it's the other one.
    Extreme { largest: bool, left: Box<Expr>, right: Box<Expr> },
    /// Calculates with the numbers that stand for the values, so both sides of a sum have the same
    /// scale. Null if either side is. Fails if the type can't have the result.
    Arithmetic { op: Arithmetic, left: Box<Expr>, right: Box<Expr> },
    /// The same number as a value of another type. Fails if that type can't have it.
    Cast(Box<Expr>),
    /// Of a date. Fails if the result is one that doesn't exist.
    OfDate { function: DateFunction, value: Box<Expr> },
    /// Of a timestamp, together with a time zone. Fails if the type can't have the result.
    InZone { function: ZoneFunction, value: Box<Expr> },
    /// A number without its sign. Fails if the type can't have it, which is only possible for the smallest integer.
    Abs(Box<Expr>),
    /// How many of the 64 bits of a whole number are 1.
    CountBits(Box<Expr>),
    /// 64 random bits, which only depend on a whole number and this key. For [`random()`](crate::random_bits), that's the number of the row, so that all copies of an expression
    /// have the same value.
    Random { of: Box<Expr>, key: i64 },
    /// Of two floats that have its type.
    FloatArithmetic { op: Arithmetic, left: Box<Expr>, right: Box<Expr> },
    /// A number that's always the same for the same values, and hardly ever for others. It has 64 bits. None of the values can be null.
    Hash(Vec<Expr>),
    /// Of one of them.
    OfFloat { function: FloatFunction, value: Box<Expr> },
    /// The closest value of another type, where at least one of the two is a float. See [`converted`].
    Convert(Box<Expr>),
    /// An integer that compares to others of its kind like the float does. Both kinds of zero are the same, and
    /// so are all NaNs, which are larger than everything else.
    FloatOrder(Box<Expr>),
    /// The float with this order, without a sign if it's zero or NaN.
    FromFloatOrder(Box<Expr>),
    /// Of numbers with the same scale, or of two columns with text. Null if either side is.
    Compare { op: Comparison, left: Box<Expr>, right: Box<Expr> },
    /// Whether the value is one of these, which are sorted. Null if it's null.
    In { value: Box<Expr>, list: Arc<[i64]> },
    /// False if one of these is, even if another one is null. There are at least two, and none of them is an `AND` itself, so that thousands of conditions
    /// aren't thousands of levels. See [`Expr::and`].
    And(Vec<Expr>),
    /// True if one of these is, even if another one is null. The same goes for them.
    Or(Vec<Expr>),
    /// Null if the value is.
    Not(Box<Expr>),
    IsNull(Box<Expr>),
}

/// What's calculated for each value of a list. These expressions aren't about the input: [column 0](Each::VALUE) is the value of the list, [column 1](Each::PLACE) its place, counted
/// from 1, and after them come the [others](ExprKind::EachValue).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Each {
    /// Only values for which this is true are part of the new list.
    pub filter: Option<Expr>,
    pub value: Expr,
}

impl Each {
    pub const VALUE: usize = 0;
    pub const PLACE: usize = 1;
    pub const OTHERS: usize = 2;

    /// Only something that's calculated.
    pub fn of(value: Expr) -> Each {
        Each { filter: None, value }
    }

    fn exprs(&self) -> impl Iterator<Item = &Expr> {
        self.filter.iter().chain([&self.value])
    }

    fn with_columns(&self, change: &dyn Fn(usize) -> Expr) -> Each {
        Each { filter: self.filter.as_ref().map(|filter| filter.with_columns(change)), value: self.value.with_columns(change) }
    }

    /// Both at once, given how many others the first one has. The others of the second one come after them. `None` if that's not possible, or would calculate something too often.
    fn then(&self, others: usize, next: &Each) -> Option<Each> {
        /// How large what's calculated several times can be.
        const MOST_REPEATED: usize = 40;
        fn size(expr: &Expr) -> usize {
            1 + expr.parts().into_iter().map(size).sum::<usize>()
        }
        fn count(expr: &Expr, number: usize) -> usize {
            if expr.kind == ExprKind::Column(number) { 1 } else { expr.parts().into_iter().map(|part| count(part, number)).sum() }
        }
        let uses = |number: usize| next.exprs().map(|expr| count(expr, number)).sum::<usize>();
        if self.filter.is_some() && uses(Each::PLACE) > 0 || uses(Each::VALUE) > 1 && uses(Each::VALUE) * size(&self.value) > MOST_REPEATED {
            return None;
        }
        let types: std::collections::HashMap<usize, Type> = next.exprs().flat_map(Expr::columns).map(|column| (column.column_number(), column.ty)).collect();
        let next = next.with_columns(&|number| match number {
            Each::VALUE => self.value.clone(),
            Each::PLACE => Expr::column(number, types[&number]),
            _ => Expr::column(number + others, types[&number]),
        });
        let filter = match (&self.filter, next.filter) {
            (Some(first), Some(second)) => Some(first.clone().and(second)),
            (first, second) => second.or(first.clone()),
        };
        Some(Each { filter, value: next.value })
    }
}

/// What `list_reduce` calculates in each step. That isn't about the input either: [column 0](Reduce::RESULT) is the result so far, then come the next value of the list and its place,
/// and after them the [others](ExprKind::Reduced).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Reduce {
    /// Which of the others it starts with. Without one, that's the first value of the list, which can't be empty then.
    pub start: Option<usize>,
    /// It has the same type as the result so far.
    pub next: Expr,
}

impl Reduce {
    pub const RESULT: usize = 0;
    pub const VALUE: usize = 1;
    pub const PLACE: usize = 2;
    pub const OTHERS: usize = 3;
}

/// Longer lists for `generate_series` are made while the query runs, and not while it's planned.
const MOST_CONSTANT: i64 = 1000;

impl Expr {
    pub fn column(number: usize, ty: Type) -> Expr {
        Expr { ty, kind: ExprKind::Column(number) }
    }

    pub fn constant(value: i64, ty: Type) -> Expr {
        Expr { ty, kind: ExprKind::Constant(value) }
    }

    pub fn text(text: &[u8]) -> Expr {
        Expr { ty: Type::Text, kind: ExprKind::Text(ConstantText::new(text)) }
    }

    /// A constant list of values with this type.
    pub fn list(of: Type, items: &[Option<Item>]) -> Expr {
        Expr { ty: Type::list(of), ..Expr::text(&list_of(of, items)) }
    }

    /// See [`ExprKind::Place`].
    pub fn place() -> Expr {
        Expr { ty: Type::Int64, kind: ExprKind::Place }
    }

    pub fn null(ty: Type) -> Expr {
        Expr::each_stored(ty, &mut |ty| Expr { ty, kind: ExprKind::Null })
    }

    pub fn unknown(ty: Type) -> Expr {
        Expr::each_stored(ty, &mut |ty| Expr { ty, kind: ExprKind::Unknown })
    }

    /// A value whose columns have these types, one after the other.
    pub fn each_stored(ty: Type, column: &mut dyn FnMut(Type) -> Expr) -> Expr {
        if ty.is_composite() { Expr { ty, kind: ExprKind::Composite(ty.stored_types().into_iter().map(column).collect()) } } else { column(ty) }
    }

    /// The columns that it has in a query. That's only the expression itself, unless there's a struct in it.
    pub fn stored(self) -> Vec<Expr> {
        if let ExprKind::Composite(parts) = self.kind { parts } else { vec![self] }
    }

    pub fn is_composite(&self) -> bool {
        matches!(self.kind, ExprKind::Composite(_))
    }

    /// The same value with a [larger type](Type::without_small) for small numbers. That's all that most functions know.
    pub fn without_small(self) -> Expr {
        let ty = self.ty.without_small();
        if ty == self.ty {
            return self;
        }
        let mut parts = self.stored();
        if ty.is_composite() { Expr { ty, kind: ExprKind::Composite(parts) } } else { parts.swap_remove(0) }
    }

    /// The other way round, for a type whose larger one this has.
    pub fn with_small(self, ty: Type) -> Expr {
        if ty == self.ty { self } else { Expr { ty, kind: ExprKind::Composite(self.stored()) } }
    }

    /// Both values have the same type.
    pub fn case(condition: Expr, then: Expr, otherwise: Expr) -> Expr {
        if then.is_composite() {
            let (ty, mut otherwise) = (then.ty, otherwise.stored().into_iter());
            let parts = then.stored().into_iter().map(|then| Expr::case(condition.clone(), then, otherwise.next().expect("both have the same type"))).collect();
            return Expr { ty, kind: ExprKind::Composite(parts) };
        }
        Expr { ty: then.ty, kind: ExprKind::Case { condition: Box::new(condition), then: Box::new(then), otherwise: Box::new(otherwise) } }
    }

    /// If it's a `CASE`, this does something with each of its values instead. The same goes for text that may turn out to be wrong.
    fn for_each_case(self, change: &dyn Fn(Expr) -> Expr) -> Expr {
        match self.kind {
            ExprKind::Parsed { value, error } if value.ty.is_text() => {
                let value = value.for_each_case(change);
                Expr { ty: value.ty, kind: ExprKind::Parsed { value: Box::new(value), error } }
            }
            ExprKind::Case { condition, then, otherwise } => Expr::case(*condition, then.for_each_case(change), otherwise.for_each_case(change)),
            _ => change(self),
        }
    }

    /// One that is true or false.
    pub fn boolean(kind: ExprKind) -> Expr {
        Expr { ty: Type::Boolean, kind }
    }

    pub fn float_order(self) -> Expr {
        let ty = if self.ty == Type::Float32 { Type::Int32 } else { Type::Int64 };
        match self.kind {
            ExprKind::Constant(bits) => Expr::constant(float_order(bits, ty.stored()), ty),
            _ => Expr { ty, kind: ExprKind::FloatOrder(Box::new(self)) },
        }
    }

    /// `ty` is the one of the float.
    pub fn from_float_order(self, ty: Type) -> Expr {
        Expr { ty, kind: ExprKind::FromFloatOrder(Box::new(self)) }
    }

    /// A number with the same order: the order of a float, or anything else as it is.
    pub fn ordered(self) -> Expr {
        if self.ty.is_float() { self.float_order() } else { self }
    }

    pub fn rest(self) -> Expr {
        self.for_each_case(&|text| match text.kind {
            ExprKind::Null => Expr::null(Type::Int64),
            _ => Expr { ty: Type::Int64, kind: ExprKind::Rest(Box::new(text)) },
        })
    }

    /// A function of anything that is text. In the result, all functions are about a column, or about another function of one,
    /// because these are calculated while reading it.
    pub fn of_text(function: TextFunction, value: Expr) -> Expr {
        let ty = function.ty();
        value.for_each_case(&|text| match text.kind {
            ExprKind::Null => Expr::null(ty),
            ExprKind::Text(text) if let TextFunction::Json(function) = &function => match function.apply(text.bytes()) {
                Found::Nothing => Expr::null(ty),
                Found::Text(found) => Expr { ty, ..Expr::text(&found) },
                Found::Number(number) => Expr::constant(number, ty),
                Found::Wrong(_) => Expr::constant(0, ty),
            },
            // Both paths together only take one kernel.
            ExprKind::OfText { function: TextFunction::Json(ref first), ref value } if first.ty() == Type::Json && let TextFunction::Json(function) = &function && let Some(both) = first.then(function) => {
                Expr { ty, kind: ExprKind::OfText { function: TextFunction::Json(both), value: value.clone() } }
            }
            ExprKind::Text(text) if ty.is_text() => Expr { ty, ..Expr::text(&function.apply_text(text.bytes())) },
            // The length of an interval, which is only null if one of the others is as well.
            ExprKind::OfRow { function: RowFunction::Interval, values } if function == TextFunction::Prefix(64) => values[0].clone(),
            ExprKind::OfRow { function: RowFunction::Uuid, mut values } if let Some(half) = [TextFunction::Prefix(64), TextFunction::SecondHalf].iter().position(|half| *half == function) => values.swap_remove(half),
            ExprKind::Text(text) => Expr::constant(function.apply(text.bytes()), ty),
            _ => Expr { ty, kind: ExprKind::OfText { function: function.clone(), value: Box::new(text) } },
        })
    }

    /// See [`ExprKind::Hash`].
    pub fn hash(values: Vec<Expr>) -> Expr {
        Expr { ty: Type::UInt64, kind: ExprKind::Hash(values) }
    }

    /// The second number of what a function makes of a text, if it isn't text itself. It says whether something is wrong, see [`TextFunction::Parse`]
    /// and [`TextFunction::Json`].
    pub fn second_of_text(function: TextFunction, text: Expr) -> Expr {
        let number = |number: u64| Expr::constant(number as i64, Type::Int64);
        text.for_each_case(&|text| match (&text.kind, &function) {
            (ExprKind::Null, _) => Expr::null(Type::Int64),
            (ExprKind::Text(text), TextFunction::Json(function)) => match function.apply(text.bytes()) {
                Found::Nothing => number(json_values::MISSING),
                Found::Text(found) => Expr::text(&found).rest(),
                Found::Number(_) => number(0),
                Found::Wrong(error) => Expr::text(&error).rest(),
            },
            (ExprKind::Text(text), TextFunction::Parse { ty, explains }) => match parse_text(text.bytes(), *ty) {
                Some(_) => number(0),
                None if !explains => number(1),
                // This is always long enough to have an address.
                None => Expr::text(&unreadable(text.bytes(), *ty)).rest(),
            },
            (ExprKind::Text(text), TextFunction::ParseMoment { format, explains }) => match format.read(text.bytes()) {
                Some(_) => number(0),
                None if !explains => number(1),
                None => Expr::text(&format.error(text.bytes())).rest(),
            },
            (ExprKind::Text(text), TextFunction::List(function)) => number(function.error(text.bytes()) as u64),
            _ => Expr::of_text(function.clone(), text).rest(),
        })
    }

    /// What a function finds in JSON. Null if there's nothing. If it's a cast, it fails for values that can't be converted.
    pub fn json(function: JsonFunction, value: Expr) -> Expr {
        Expr::of_json(function, value, false)
    }

    /// The same, but also null for what can't be converted.
    pub fn json_or_null(function: JsonFunction, value: Expr) -> Expr {
        Expr::of_json(function, value, true)
    }

    fn of_json(function: JsonFunction, value: Expr, or_null: bool) -> Expr {
        let (value, function) = match value.as_json() {
            Some((first, value)) if first.ty() == Type::Json && let Some(both) = first.then(&function) => (value.clone(), both),
            _ => (value, function),
        };
        let ty = function.ty();
        let of_text = TextFunction::Json(function);
        value.for_each_case(&|json| {
            if let (ExprKind::Text(text), TextFunction::Json(function)) = (&json.kind, &of_text) {
                return match function.apply(text.bytes()) {
                    Found::Wrong(error) if !or_null => {
                        let error = Expr::text(&error).rest();
                        Expr { ty, kind: ExprKind::Parsed { value: Box::new(Expr::constant(0, ty)), error: Box::new(error) } }
                    }
                    Found::Wrong(_) => Expr::null(ty),
                    _ => Expr::of_text(of_text.clone(), json),
                };
            }
            let found = Expr::of_text(of_text.clone(), json);
            if found.kind == ExprKind::Null {
                return found;
            }
            // It says what's wrong, if anything is.
            let second = found.clone().rest();
            let is = |op, number: u64| Expr::compare(op, second.clone(), Expr::constant(number as i64, Type::Int64));
            if or_null && of_text.has_errors() {
                return Expr::case(is(Comparison::Eq, 0), found, Expr::null(ty));
            }
            let there = is(Comparison::Ne, json_values::MISSING);
            let found = if of_text.has_errors() { Expr { ty, kind: ExprKind::Parsed { value: Box::new(found), error: Box::new(second) } } } else { found };
            Expr::case(there, found, Expr::null(ty))
        })
    }

    /// If that made it: the function, and what it's about.
    pub(crate) fn as_json(&self) -> Option<(&JsonFunction, &Expr)> {
        let ExprKind::Case { condition, then, otherwise } = &self.kind else { return None };
        let ExprKind::OfText { function: TextFunction::Json(function), value } = &then.kind else { return None };
        let is_there = matches!(&condition.kind, ExprKind::Compare { op: Comparison::Ne, left, .. } if matches!(&left.kind, ExprKind::Rest(found) if found == then));
        (is_there && otherwise.kind == ExprKind::Null).then_some((function, value))
    }

    /// If that made it: the function, and what it's about.
    pub(super) fn as_second_of_text(&self) -> Option<(&TextFunction, &Expr)> {
        let ExprKind::Rest(of) = &self.kind else { return None };
        match &of.kind {
            ExprKind::OfText { function, value } if function.has_second_number() => Some((function, value)),
            _ => None,
        }
    }

    /// The same text as another type that is stored like this.
    pub fn as_text(self, ty: Type) -> Expr {
        self.for_each_case(&|text| Expr { ty, ..text })
    }

    /// The value that a text stands for, as another type. Fails if it doesn't stand for one.
    pub fn parsed(text: Expr, ty: Type) -> Expr {
        let error = Expr::parse_error(text.clone(), ty, true);
        Expr { ty, kind: ExprKind::Parsed { value: Box::new(Expr::parsed_value(text, ty, true)), error: Box::new(error) } }
    }

    /// Any value if it doesn't.
    fn parsed_value(text: Expr, ty: Type, explains: bool) -> Expr {
        match ty {
            // JSON stays as it is, so it's only checked.
            Type::Json => text.as_text(ty),
            // Its value is no number.
            Type::Blob => Expr::of_text(TextFunction::ReadBytes, text),
            Type::Uuid => Expr::of_text(TextFunction::ReadUuid, text),
            _ => Expr::of_text(TextFunction::Parse { ty, explains }, text),
        }
    }

    /// The date or timestamp that a text stands for in a format. Fails if it doesn't have that.
    pub fn moment(text: Expr, format: Arc<MomentFormat>) -> Expr {
        let (ty, function) = (format.ty, TextFunction::ParseMoment { format, explains: true });
        let error = Expr::second_of_text(function.clone(), text.clone());
        Expr { ty, kind: ExprKind::Parsed { value: Box::new(Expr::of_text(function, text)), error: Box::new(error) } }
    }

    /// The same, but null instead of a failure.
    pub fn moment_or_null(text: Expr, format: Arc<MomentFormat>) -> Expr {
        let (ty, function) = (format.ty, TextFunction::ParseMoment { format, explains: false });
        let has_format = Expr::compare(Comparison::Eq, Expr::second_of_text(function.clone(), text.clone()), Expr::constant(0, Type::Int64));
        Expr::case(has_format, Expr::of_text(function, text), Expr::null(ty))
    }

    /// The same as [`parsed`](Self::parsed), but null instead of a failure.
    pub fn parsed_or_null(text: Expr, ty: Type) -> Expr {
        Expr::case(Expr::can_be_parsed(text.clone(), ty), Expr::parsed_value(text, ty, false), Expr::null(ty))
    }

    /// Whether a text stands for a value of this type.
    pub fn can_be_parsed(text: Expr, ty: Type) -> Expr {
        Expr::compare(Comparison::Eq, Expr::parse_error(text, ty, false), Expr::constant(0, Type::Int64))
    }

    /// 0 if a text stands for a value of this type, and otherwise the address of an error, or any other number if nobody reads that.
    fn parse_error(text: Expr, ty: Type, explains: bool) -> Expr {
        Expr::second_of_text(TextFunction::Parse { ty, explains }, text)
    }

    /// How far local time is ahead of UTC at a moment, as `+02`.
    pub fn offset_text(self) -> Expr {
        let zone = self.ty.zone().expect("it has one");
        let units = if self.ty.has_nanos() { 1000 } else { 1 };
        let mut offsets = zone.offsets().into_iter().map(|offset| (offset * units, Expr::text(printed_offset(offset).as_bytes())));
        let (_, first) = offsets.next().expect("there's at least one");
        if zone.only_offset().is_some() {
            return first;
        }
        let offset = Expr::in_zone(ZoneFunction { zone, kind: ZoneKind::Offset, units }, self.clone(), Type::Int64);
        offsets.fold(first, |others, (known, text)| Expr::case(Expr::compare(Comparison::Eq, offset.clone(), Expr::constant(known, Type::Int64)), text, others))
    }

    /// A moment is printed as its local time, and how far that's ahead of UTC. An infinite one has no offset.
    fn printed_parts(self) -> Vec<Expr> {
        let Some(zone) = self.ty.zone().filter(|_| !matches!(self.kind, ExprKind::Null | ExprKind::Constant(_))) else { return vec![self] };
        let (units, ty) = (if self.ty.has_nanos() { 1000 } else { 1 }, self.ty.without_zone());
        vec![Expr::in_zone(ZoneFunction { zone, kind: ZoneKind::ToLocal, units }, self.clone(), ty), Expr::case(self.clone().is_infinite(), Expr::text(b""), self.offset_text())]
    }

    /// Puts constants next to each other together, and leaves out what makes no difference.
    pub fn concat(parts: Vec<Expr>) -> Expr {
        let mut all: Vec<Expr> = vec![];
        for part in parts.into_iter().flat_map(Expr::printed_parts) {
            let part = match part.kind {
                ExprKind::Null => return Expr::null(Type::Text),
                ExprKind::Constant(number) if !part.ty.is_text() => Expr::text(printed(number, part.ty).as_bytes()),
                ExprKind::InForm { value, form } => match value.kind {
                    ExprKind::Null => return Expr::null(Type::Text),
                    ExprKind::Constant(number) => Expr::text(form.text(number).as_bytes()),
                    _ => Expr { ty: Type::Text, kind: ExprKind::InForm { value, form } },
                },
                _ => part,
            };
            match (part.kind, all.last_mut().map(|last| &mut last.kind)) {
                (ExprKind::Concat(parts), _) => all.extend(parts),
                (ExprKind::Text(text), _) if text.bytes().is_empty() => {}
                (ExprKind::Text(text), Some(ExprKind::Text(last))) => *last = ConstantText::new(&[last.bytes(), text.bytes()].concat()),
                (kind, _) => all.push(Expr { ty: part.ty, kind }),
            }
        }
        match &all[..] {
            [] => Expr::text(b""),
            [only] if only.ty.is_text() && !matches!(only.kind, ExprKind::InForm { .. }) => only.clone().as_text(Type::Text),
            _ => Expr { ty: Type::Text, kind: ExprKind::Concat(all) },
        }
    }

    /// The text of a whole number.
    pub fn in_form(value: Expr, form: NumberForm) -> Expr {
        Expr::concat(vec![Expr { ty: Type::Text, kind: ExprKind::InForm { value: Box::new(value), form } }])
    }

    /// A function of several values, or a simpler one if only a single text isn't a constant.
    pub fn of_row(function: RowFunction, mut values: Vec<Expr>) -> Expr {
        let ty = function.ty();
        if let RowFunction::Like(like) = function && !like.is_exact() {
            // What's in the pattern may be known better by now.
            let text = values.remove(0);
            let (escape, ignores_case) = like.options();
            return Expr::like(text, Expr::concat(like.joined(Expr::text(b"%"), values)), escape, ignores_case);
        }
        match function.nulls() {
            // One that's collected for `array_agg` is never a constant.
            Nulls::Kept if ty != Type::Text && let Some(items) = values.iter().map(constant_item).collect::<Option<Vec<_>>>() => return Expr::list(values[0].ty, &items),
            Nulls::Kept => return Expr { ty, kind: ExprKind::OfRow { function, values } },
            Nulls::Ignored => {
                values.retain(|value| value.kind != ExprKind::Null);
                match &values[..] {
                    [] => return Expr::null(ty),
                    [only] => return only.clone(),
                    _ => {}
                }
            }
            Nulls::Result if values.iter().any(|value| value.kind == ExprKind::Null) => return Expr::null(ty),
            Nulls::Result => {}
        }
        let (texts, numbers) = values.split_at(function.texts());
        let texts: Vec<Option<&[u8]>> = texts.iter().map(|value| if let ExprKind::Text(text) = &value.kind { Some(text.bytes()) } else { None }).collect();
        let numbers: Option<Vec<i64>> = numbers.iter().map(|value| if let ExprKind::Constant(number) = value.kind { Some(number) } else { None }).collect();
        if let (Some(texts), Some(numbers)) = (texts.iter().copied().collect::<Option<Vec<&[u8]>>>(), &numbers) {
            // It may turn out that nothing needs it.
            let count = match function {
                RowFunction::List { kind: ListRow::Series, .. } => numbers[2],
                RowFunction::List { kind: ListRow::Resize { .. }, .. } => numbers[0],
                _ => 0,
            };
            if count > MOST_CONSTANT {
                return Expr { ty, kind: ExprKind::OfRow { function, values } };
            }
            if function.can_fail() && function.with_constants(&texts[1..].iter().map(|text| Some(*text)).collect::<Vec<_>>(), numbers).is_none() {
                return Expr { ty, kind: ExprKind::OfRow { function, values } };
            }
            return if ty.is_text() { Expr { ty, ..Expr::text(&function.apply_text(&texts, numbers)) } } else { Expr::constant(function.apply(&texts, numbers), ty) };
        }
        match numbers.and_then(|numbers| function.with_constants(&texts[1..], &numbers)) {
            Some(function) => Expr::of_text(function, values.swap_remove(0)),
            None => Expr { ty, kind: ExprKind::OfRow { function, values } },
        }
    }

    /// A list with something for each value of another one. If that's one of these itself, there's never a list in between.
    pub fn each_value(list: Expr, others: Vec<Expr>, each: Each) -> Expr {
        let ty = Type::list(each.value.ty);
        match list.kind {
            ExprKind::Null => return Expr::null(ty),
            ExprKind::EachValue { list: inner, others: before, each: first } => match first.then(before.len(), &each) {
                Some(both) => return Expr::each_value(*inner, [before, others].concat(), both),
                None => return Expr { ty, kind: ExprKind::EachValue { list: Box::new(Expr { ty: list.ty, kind: ExprKind::EachValue { list: inner, others: before, each: first } }), others, each: Box::new(each) } },
            },
            _ if each == Each::of(Expr::column(Each::VALUE, each.value.ty)) && list.ty == ty => return list,
            _ => {}
        }
        // Constants are a part of the calculation, and each of the others is only there once.
        let mut different: Vec<Expr> = vec![];
        let places: Vec<Expr> = others.into_iter().map(|other| {
            if matches!(other.kind, ExprKind::Constant(_) | ExprKind::Text(_) | ExprKind::Null) {
                return other;
            }
            let number = different.iter().position(|known| *known == other).unwrap_or(different.len());
            let column = Expr::column(Each::OTHERS + number, other.ty);
            if number == different.len() {
                different.push(other);
            }
            column
        }).collect();
        let value = crate::lists::values_of(list.ty).expect("it's a list");
        let each = each.with_columns(&|number| match number {
            Each::VALUE => Expr::column(number, value),
            Each::PLACE => Expr::column(number, Type::Int64),
            _ => places[number - Each::OTHERS].clone(),
        });
        Expr { ty, kind: ExprKind::EachValue { list: Box::new(list), others: different, each: Box::new(each) } }
    }

    /// See [`ExprKind::Reduced`].
    pub fn reduced(list: Expr, others: Vec<Expr>, reduce: Reduce) -> Expr {
        let ty = reduce.next.ty;
        if list.kind == ExprKind::Null { Expr::null(ty) } else { Expr { ty, kind: ExprKind::Reduced { list: Box::new(list), others, reduce: Box::new(reduce) } } }
    }

    /// The larger or the smaller one of two values with the same type. Null doesn't count.
    pub fn extreme(largest: bool, left: Expr, right: Expr) -> Expr {
        let ty = left.ty;
        match (&left.kind, &right.kind) {
            (ExprKind::Null, _) => right,
            (_, ExprKind::Null) => left,
            _ if ty.is_text() => Expr { ty, ..Expr::of_row(RowFunction::Extreme { largest }, vec![left, right]) },
            _ => Expr { ty, kind: ExprKind::Extreme { largest, left: Box::new(left), right: Box::new(right) } },
        }
    }

    pub fn compare(op: Comparison, left: Expr, right: Expr) -> Expr {
        Expr::boolean(ExprKind::Compare { op, left: Box::new(left), right: Box::new(right) })
    }

    /// The same for text. Comparing it with a constant is a function of it.
    pub fn compare_texts(op: Comparison, left: Expr, right: Expr) -> Expr {
        // Whether one of them can't be converted has nothing to do with the other one.
        let (left, right) = match (left.kind, right.kind) {
            (ExprKind::Parsed { value, error }, right_kind) => {
                let compared = Expr::compare_texts(op, *value, Expr { ty: right.ty, kind: right_kind });
                return Expr::boolean(ExprKind::Parsed { value: Box::new(compared), error });
            }
            (left_kind, ExprKind::Parsed { value, error }) => {
                let compared = Expr::compare_texts(op, Expr { ty: left.ty, kind: left_kind }, *value);
                return Expr::boolean(ExprKind::Parsed { value: Box::new(compared), error });
            }
            (left_kind, right_kind) => (Expr { ty: left.ty, kind: left_kind }, Expr { ty: right.ty, kind: right_kind }),
        };
        left.for_each_case(&|left| {
            right.clone().for_each_case(&|right| match (&left.kind, &right.kind) {
                (ExprKind::Null, _) | (_, ExprKind::Null) => Expr::null(Type::Boolean),
                (_, ExprKind::Text(text)) => against_text(op, left.clone(), text.bytes()),
                (ExprKind::Text(text), _) => against_text(op.swapped(), right, text.bytes()),
                _ => Expr::compare(op, left.clone(), right),
            })
        })
    }

    pub fn arithmetic(op: Arithmetic, left: Expr, right: Expr, ty: Type) -> Expr {
        Expr { ty, kind: ExprKind::Arithmetic { op, left: Box::new(left), right: Box::new(right) } }
    }

    pub fn cast(self, ty: Type) -> Expr {
        Expr { ty, kind: ExprKind::Cast(Box::new(self)) }
    }

    pub fn of_date(function: DateFunction, value: Expr) -> Expr {
        let ty = if function.is_date() { Type::Date } else { Type::Int64 };
        Expr { ty, kind: ExprKind::OfDate { function, value: Box::new(value) } }
    }

    pub fn in_zone(function: ZoneFunction, value: Expr, ty: Type) -> Expr {
        Expr { ty, kind: ExprKind::InZone { function, value: Box::new(value) } }
    }

    pub fn float_arithmetic(op: Arithmetic, left: Expr, right: Expr) -> Expr {
        Expr { ty: left.ty, kind: ExprKind::FloatArithmetic { op, left: Box::new(left), right: Box::new(right) } }
    }

    pub fn abs(self) -> Expr {
        Expr { ty: self.ty, kind: ExprKind::Abs(Box::new(self)) }
    }

    pub fn count_bits(self) -> Expr {
        Expr { ty: Type::Int32, kind: ExprKind::CountBits(Box::new(self)) }
    }

    /// See [`ExprKind::Random`].
    pub fn random(self, key: i64) -> Expr {
        Expr { ty: Type::Int64, kind: ExprKind::Random { of: Box::new(self), key } }
    }

    pub fn of_float(function: FloatFunction, value: Expr) -> Expr {
        Expr { ty: value.ty, kind: ExprKind::OfFloat { function, value: Box::new(value) } }
    }

    /// A float with 64 bits, for one that can have 32.
    pub fn convert_to_double(self) -> Expr {
        if self.ty == Type::Float64 { self } else { self.convert(Type::Float64) }
    }

    pub fn convert(self, ty: Type) -> Expr {
        Expr { ty, kind: ExprKind::Convert(Box::new(self)) }
    }

    pub fn and(self, other: Expr) -> Expr {
        let of = |expr: Expr| if let ExprKind::And(parts) = expr.kind { parts } else { vec![expr] };
        Expr::boolean(ExprKind::And(joined(of(self), of(other))))
    }

    pub fn or(self, other: Expr) -> Expr {
        let of = |expr: Expr| if let ExprKind::Or(parts) = expr.kind { parts } else { vec![expr] };
        Expr::boolean(ExprKind::Or(joined(of(self), of(other))))
    }

    pub fn negated(self) -> Expr {
        Expr::boolean(ExprKind::Not(Box::new(self)))
    }

    pub fn is_null(self) -> Expr {
        match self.kind {
            ExprKind::Null => return Expr::constant(1, Type::Boolean),
            ExprKind::Constant(_) | ExprKind::Text(_) => return Expr::constant(0, Type::Boolean),
            ExprKind::Composite(parts) => return parts.into_iter().next().expect("the first one says that").is_null(),
            _ => {}
        }
        Expr::boolean(ExprKind::IsNull(Box::new(self)))
    }

    /// Something that's null for the same rows, if that takes less to read: lists in files don't have to be put together to find that out.
    pub fn for_presence(&self) -> Expr {
        match (&self.kind, self.ty) {
            (ExprKind::Column(_), Type::List(of)) => Expr::of_text(TextFunction::List(ListFunction { of: *of, kind: ListKind::Length }), self.clone()),
            _ => self.clone(),
        }
    }

    /// The expressions that it's made of, one level down.
    pub fn parts(&self) -> Vec<&Expr> {
        match &self.kind {
            ExprKind::Column(_) | ExprKind::Constant(_) | ExprKind::LargeConstant(_) | ExprKind::Text(_) | ExprKind::Null | ExprKind::Unknown | ExprKind::Place => vec![],
            ExprKind::Concat(parts) | ExprKind::OfRow { values: parts, .. } | ExprKind::And(parts) | ExprKind::Or(parts) | ExprKind::Hash(parts) | ExprKind::Composite(parts) => {
                parts.iter().collect()
            }
            ExprKind::Case { condition, then, otherwise } => vec![condition, then, otherwise],
            ExprKind::Arithmetic { left, right, .. } | ExprKind::Compare { left, right, .. } | ExprKind::Extreme { left, right, .. } => vec![left, right],
            ExprKind::Parsed { value, error } => vec![value, error],
            ExprKind::FloatArithmetic { left, right, .. } => vec![left, right],
            ExprKind::Convert(value) | ExprKind::OfDate { value, .. } | ExprKind::InZone { value, .. } | ExprKind::Abs(value) | ExprKind::CountBits(value) | ExprKind::Random { of: value, .. } | ExprKind::OfFloat { value, .. } => vec![value],
            ExprKind::Cast(value) | ExprKind::FloatOrder(value) | ExprKind::Not(value) | ExprKind::IsNull(value) => vec![value],
            ExprKind::In { value, .. } | ExprKind::FromFloatOrder(value) | ExprKind::Rest(value) | ExprKind::OfText { value, .. } | ExprKind::InForm { value, .. } => vec![value],
            ExprKind::EachValue { list, others, .. } | ExprKind::Reduced { list, others, .. } => [&**list].into_iter().chain(others).collect(),
        }
    }

    /// The same expression with other parts.
    pub fn map_parts(&self, mut change: impl FnMut(&Expr) -> Expr) -> Expr {
        match &self.kind {
            ExprKind::Concat(parts) => return Expr::concat(parts.iter().map(change).collect()),
            ExprKind::OfRow { function, values } => return Expr { ty: self.ty, ..Expr::of_row(*function, values.iter().map(change).collect()) },
            ExprKind::And(parts) => return parts.iter().map(change).reduce(Expr::and).expect("there are at least two"),
            ExprKind::Or(parts) => return parts.iter().map(change).reduce(Expr::or).expect("there are at least two"),
            ExprKind::Hash(values) => return Expr::hash(values.iter().map(change).collect()),
            // It can be a constant now.
            ExprKind::OfText { function, value } => return Expr { ty: self.ty, ..Expr::of_text(function.clone(), change(value)) },
            ExprKind::Composite(parts) => return Expr { ty: self.ty, kind: ExprKind::Composite(parts.iter().map(change).collect()) },
            ExprKind::Extreme { largest, left, right } => return Expr::extreme(*largest, change(left), change(right)),
            ExprKind::Reduced { list, others, reduce } => return Expr::reduced(change(list), others.iter().map(change).collect(), (**reduce).clone()),
            ExprKind::EachValue { list, others, each } => return Expr::each_value(change(list), others.iter().map(change).collect(), (**each).clone()),
            _ => {}
        }
        let mut change = |part: &Expr| Box::new(change(part));
        let kind = match &self.kind {
            ExprKind::Column(_) | ExprKind::Constant(_) | ExprKind::LargeConstant(_) | ExprKind::Text(_) | ExprKind::Null | ExprKind::Unknown | ExprKind::Place => self.kind.clone(),
            ExprKind::Concat(_) | ExprKind::OfRow { .. } | ExprKind::OfText { .. } | ExprKind::And(_) | ExprKind::Or(_) | ExprKind::Hash(_) | ExprKind::Composite(_) | ExprKind::Extreme { .. } | ExprKind::EachValue { .. } | ExprKind::Reduced { .. } => unreachable!("they are handled above"),
            ExprKind::Case { condition, then, otherwise } => {
                ExprKind::Case { condition: change(condition), then: change(then), otherwise: change(otherwise) }
            }
            ExprKind::Arithmetic { op, left, right } => ExprKind::Arithmetic { op: *op, left: change(left), right: change(right) },
            ExprKind::Compare { op, left, right } => ExprKind::Compare { op: *op, left: change(left), right: change(right) },
            ExprKind::Cast(value) => ExprKind::Cast(change(value)),
            ExprKind::FloatArithmetic { op, left, right } => ExprKind::FloatArithmetic { op: *op, left: change(left), right: change(right) },
            ExprKind::OfFloat { function, value } => ExprKind::OfFloat { function: *function, value: change(value) },
            ExprKind::Convert(value) => ExprKind::Convert(change(value)),
            ExprKind::Abs(value) => ExprKind::Abs(change(value)),
            ExprKind::CountBits(value) => ExprKind::CountBits(change(value)),
            ExprKind::Random { of, key } => ExprKind::Random { of: change(of), key: *key },
            ExprKind::OfDate { function, value } => ExprKind::OfDate { function: *function, value: change(value) },
            ExprKind::InZone { function, value } => ExprKind::InZone { function: *function, value: change(value) },
            ExprKind::FloatOrder(value) => ExprKind::FloatOrder(change(value)),
            ExprKind::FromFloatOrder(value) => ExprKind::FromFloatOrder(change(value)),
            ExprKind::Rest(value) => ExprKind::Rest(change(value)),
            ExprKind::InForm { value, form } => ExprKind::InForm { value: change(value), form: *form },
            ExprKind::Parsed { value, error } => ExprKind::Parsed { value: change(value), error: change(error) },
            ExprKind::In { value, list } => ExprKind::In { value: change(value), list: list.clone() },
            ExprKind::Not(value) => ExprKind::Not(change(value)),
            ExprKind::IsNull(value) => ExprKind::IsNull(change(value)),
        };
        Expr { ty: self.ty, kind }
    }

    /// The same expression where columns have other numbers.
    pub fn map_columns(&self, number: &dyn Fn(usize) -> usize) -> Expr {
        match self.kind {
            ExprKind::Column(column) => Expr::column(number(column), self.ty),
            _ => self.map_parts(|part| part.map_columns(number)),
        }
    }

    /// What's known about the numbers that stand for its values, given the columns of its input. For columns with
    /// floats, `input` is about their order, so it only says something about [`ExprKind::FloatOrder`].
    pub fn bounds(&self, input: &dyn Fn(usize) -> Bounds) -> Bounds {
        let parts: Vec<Bounds> = self.parts().iter().map(|part| part.bounds(input)).collect();
        self.bounds_over(&parts, input)
    }

    /// The same if the bounds of its [parts](Self::parts) are known already.
    fn bounds_over(&self, bounds: &[Bounds], input: &dyn Fn(usize) -> Bounds) -> Bounds {
        let nullable = bounds.iter().any(|b| b.nullable);
        match &self.kind {
            // Conditions rely on that, also if somebody only says that nothing is known about it.
            ExprKind::Column(number) if self.ty == Type::Boolean => {
                let Bounds { min, max, nullable } = input(*number);
                Bounds { min: min.clamp(0, 1), max: max.clamp(0, 1), nullable }
            }
            ExprKind::Column(number) if !self.ty.is_float() && !self.ty.is_text() => input(*number),
            ExprKind::Column(number) => Bounds { nullable: input(*number).nullable, ..self.ty.limits() },
            ExprKind::Rest(_) | ExprKind::Concat(_) | ExprKind::InForm { .. } | ExprKind::FromFloatOrder(_) => Bounds { nullable, ..self.ty.limits() },
            ExprKind::Parsed { .. } if self.ty.infinity().is_some() => Bounds { nullable, ..bounds[0] },
            ExprKind::Parsed { .. } => Bounds { nullable, ..self.ty.limits() },
            ExprKind::FloatArithmetic { .. } | ExprKind::OfFloat { .. } | ExprKind::Convert(_) => Bounds { nullable, ..self.ty.limits() },
            ExprKind::Reduced { .. } => Bounds { nullable: true, ..self.ty.values() },
            // Whether one of the others is null has nothing to do with the list.
            ExprKind::EachValue { .. } => Bounds { nullable: bounds[0].nullable, ..self.ty.values() },
            ExprKind::OfText { function, .. } => Bounds { nullable, ..function.bounds() },
            ExprKind::Hash(_) => Bounds::ANY,
            ExprKind::OfRow { function, .. } => {
                let nullable = match function.nulls() {
                    Nulls::Result => nullable,
                    Nulls::Ignored => bounds.iter().all(|b| b.nullable),
                    Nulls::Kept => false,
                };
                Bounds { nullable, ..function.bounds() }
            }
            ExprKind::Extreme { largest, .. } => extreme_bounds(*largest, self.ty, [bounds[0], bounds[1]]),
            ExprKind::Constant(value) => Bounds::constant(*value),
            ExprKind::Text(_) | ExprKind::LargeConstant(_) => self.ty.limits(),
            ExprKind::Null => Bounds::NULL,
            ExprKind::Composite(_) => Bounds::UNKNOWN,
            ExprKind::Place => Bounds::new(0, LAST_PLACE),
            ExprKind::Unknown => Bounds { nullable: true, ..self.ty.values() },
            ExprKind::Case { then, otherwise, .. } => either_bounds([then, otherwise], [bounds[1], bounds[2]]),
            ExprKind::Arithmetic { op, left, right } => self.with_infinity(input, bounds, Bounds { nullable, ..op.results(bounds[0].of(left.ty), bounds[1].of(right.ty)).within(self.ty.limits()) }),
            ExprKind::Abs(value) => Bounds { nullable, ..bounds[0].of(value.ty).abs().within(self.ty.limits()) },
            ExprKind::CountBits(_) => Bounds { nullable, ..Bounds::new(0, 64) },
            ExprKind::Random { .. } => Bounds { nullable, ..Bounds::ANY },
            ExprKind::Cast(value) if value.is_same_moment(self.ty) => bounds[0],
            ExprKind::Cast(value) => self.with_infinity(input, bounds, Bounds { nullable, ..bounds[0].of(value.ty).within(self.ty.limits()) }),
            ExprKind::OfDate { function, .. } => self.with_infinity(input, bounds, Bounds { nullable, ..Exact::from(function.bounds(bounds[0])).within(self.ty.limits()) }),
            ExprKind::InZone { function, .. } => self.with_infinity(input, bounds, Bounds { nullable, ..function.bounds(bounds[0]).within(self.ty.limits()) }),
            ExprKind::FloatOrder(value) => {
                let (min, max) = Column::widest(value.ty);
                let known = if let ExprKind::Column(number) = value.kind { input(number) } else { Bounds::ANY };
                Bounds { nullable, ..Exact::from(known).within(Bounds::new(min, max)) }
            }
            ExprKind::Compare { op, left, right } => Bounds { nullable, ..compared(*op, bounds[0].of(left.ty), bounds[1].of(right.ty)) },
            ExprKind::In { list, .. } => {
                let possible = list.iter().any(|value| bounds[0].contains(*value as i128));
                Bounds { nullable, ..boolean(false, possible) }
            }
            ExprKind::And(_) => {
                Bounds { nullable, ..boolean(bounds.iter().all(|b| b.min == 1), bounds.iter().all(|b| b.max == 1)) }
            }
            ExprKind::Or(_) => {
                Bounds { nullable, ..boolean(bounds.iter().any(|b| b.min == 1), bounds.iter().any(|b| b.max == 1)) }
            }
            ExprKind::Not(_) => Bounds { nullable, ..boolean(bounds[0].max == 0, bounds[0].min == 0) },
            ExprKind::IsNull(_) => boolean(false, nullable),
        }
    }

    /// Whether a cast from this to another type only gives it another name.
    pub fn is_same_moment(&self, ty: Type) -> bool {
        self.ty.infinity().is_some() && self.ty.infinity() == ty.infinity()
    }

    /// The bounds of something that's calculated, given what they are without anything infinite.
    fn with_infinity(&self, input: &dyn Fn(usize) -> Bounds, parts: &[Bounds], result: Bounds) -> Bounds {
        let Some(infinity) = self.ty.infinity() else {
            // As a number, it's just what's stored.
            let is_missing = |(part, bounds): (&Expr, &Bounds)| infinities(part.ty, *bounds) != [false; 2];
            return Bounds { nullable: result.nullable || !matches!(self.kind, ExprKind::Cast(_)) && self.parts().into_iter().zip(parts).any(is_missing), ..result };
        };
        let [before, after] = self.moments().into_iter().map(|moment| infinities(moment.ty, moment.bounds(input))).fold([false; 2], |all, one| [all[0] || one[0], all[1] || one[1]]);
        Bounds { min: if before { -infinity } else { result.min }, max: if after { infinity } else { result.max }, ..result }
    }

    /// If it's a calculation, the dates and timestamps that go into it, each of them once. That's not about numbers that were made from one by a cast, because these are
    /// just what's stored.
    pub fn moments(&self) -> Vec<&Expr> {
        let is_calculated = match &self.kind {
            ExprKind::Arithmetic { .. } | ExprKind::OfDate { .. } | ExprKind::InZone { .. } => true,
            ExprKind::Cast(value) => self.ty.infinity().is_some() && !value.is_same_moment(self.ty),
            _ => false,
        };
        let mut found = vec![];
        if is_calculated {
            self.parts().into_iter().for_each(|part| part.add_moments(&mut found));
        }
        found
    }

    fn add_moments<'a>(&'a self, found: &mut Vec<&'a Expr>) {
        let is_moment = self.ty.infinity().is_some();
        match &self.kind {
            ExprKind::Cast(value) if !is_moment && value.ty.infinity().is_some() => {}
            ExprKind::Arithmetic { .. } | ExprKind::OfDate { .. } | ExprKind::InZone { .. } | ExprKind::Cast(_) => self.parts().into_iter().for_each(|part| part.add_moments(found)),
            _ if is_moment => found.extend(Some(self).filter(|own| !found.contains(own))),
            ExprKind::Case { then, otherwise, .. } => [then, otherwise].into_iter().for_each(|part| part.add_moments(found)),
            ExprKind::Extreme { .. } | ExprKind::Abs(_) | ExprKind::Convert(_) | ExprKind::FloatArithmetic { .. } | ExprKind::OfFloat { .. } => self.parts().into_iter().for_each(|part| part.add_moments(found)),
            _ => {}
        }
    }

    /// Whether a date or a timestamp is infinite.
    pub fn is_infinite(self) -> Expr {
        let infinity = self.ty.infinity().expect("it's a date or a timestamp");
        let ty = self.ty;
        let is = |op, number: i64| Expr::compare(op, self.clone(), Expr::constant(number, ty));
        is(Comparison::Ge, infinity).or(is(Comparison::Le, -infinity))
    }

    /// Whether something in it can be null because it's calculated from an infinite date, such as its year, given the columns of its input.
    pub fn can_lose_infinity(&self, input: &dyn Fn(usize) -> Bounds) -> bool {
        let can_be_infinite = |moment: &Expr| infinities(moment.ty, moment.bounds(input)) != [false; 2];
        !self.find(|expr| expr.ty.infinity().is_none() && expr.moments().into_iter().any(can_be_infinite)).is_empty()
    }

    /// Whether it's null [exactly if one of its columns is](Self::is_strict), given these columns. What's calculated from something infinite is null as well.
    pub fn is_strict_for(&self, input: &dyn Fn(usize) -> Bounds) -> bool {
        self.is_strict() && !self.can_lose_infinity(input)
    }

    /// Whether calculating it can fail for some row, given the columns of its input.
    pub fn can_fail(&self, input: &dyn Fn(usize) -> Bounds) -> bool {
        // This can be said without calculating the value. See `simplified`.
        let is_known = matches!(&self.kind, ExprKind::IsNull(value) if value.is_strict_for(input));
        !is_known && (self.can_fail_itself(input) || self.parts().iter().any(|part| part.can_fail(input)))
    }

    /// The same without what it's made of.
    fn can_fail_itself(&self, input: &dyn Fn(usize) -> Bounds) -> bool {
        match &self.kind {
            ExprKind::Arithmetic { op, left, right } => !op.range(left.bounds(input), right.bounds(input)).fits(self.ty.limits()),
            ExprKind::Cast(value) => !value.is_same_moment(self.ty) && !Exact::from(value.bounds(input)).fits(self.ty.limits()),
            ExprKind::Abs(value) => !Exact::from(value.bounds(input)).abs().fits(self.ty.limits()),
            ExprKind::Convert(value) => conversion_can_fail(value.ty, self.ty) && !value.is_between(&|end| converted(end, value.ty, self.ty).is_some()),
            ExprKind::Parsed { .. } => true,
            ExprKind::OfDate { function, value } => !Exact::from(function.bounds(value.bounds(input))).fits(self.ty.limits()),
            ExprKind::InZone { function, value } => !function.bounds(value.bounds(input)).fits(self.ty.limits()),
            ExprKind::EachValue { each, .. } => each.exprs().any(Expr::is_fallible),
            ExprKind::Reduced { reduce, .. } => reduce.start.is_none() || reduce.next.is_fallible(),
            ExprKind::OfRow { function, .. } => function.can_fail(),
            _ => false,
        }
    }

    /// Whether it's moved between two constants, as in `least(greatest(x, 1), 5)`, for which something is true. The [bounds](Self::bounds) don't say that about floats.
    fn is_between(&self, is_true: &dyn Fn(i64) -> bool) -> bool {
        let without = |expr: &Expr, limit: bool| match &expr.kind {
            ExprKind::Extreme { largest, left, right } if *largest == limit && let ExprKind::Constant(end) = right.kind && is_true(end) => Some((**left).clone()),
            _ => None,
        };
        without(self, false).is_some_and(|value| without(&value, true).is_some())
    }

    /// Whether calculating it could fail if all columns could have any value. Unlike `can_fail`, this doesn't
    /// depend on statistics.
    ///
    /// This decides what runs first, and then rules out rows for everything else. Dates and timestamps that are calculated from
    /// others should be among that, so it doesn't count that this fails if they are hundreds of thousands of years away.
    pub fn is_fallible(&self) -> bool {
        match &self.kind {
            // This can be said without calculating the value. See `simplified`.
            ExprKind::IsNull(value) if value.is_strict() => false,
            _ => self.can_fail_for_any() || self.parts().iter().any(|part| part.is_fallible()),
        }
    }

    /// The same without what it's made of.
    pub fn can_fail_for_any(&self) -> bool {
        const DAYS: i64 = 200_000 * 365;
        if let ExprKind::OfRow { function, .. } = &self.kind {
            return function.can_fail();
        }
        // Finding the columns of all others would take most of the time for large expressions.
        if !matches!(self.kind, ExprKind::Arithmetic { .. } | ExprKind::Cast(_) | ExprKind::Abs(_) | ExprKind::Convert(_) | ExprKind::Parsed { .. } | ExprKind::OfDate { .. } | ExprKind::InZone { .. } | ExprKind::EachValue { .. } | ExprKind::Reduced { .. }) {
            return false;
        }
        let columns = self.columns();
        self.can_fail_itself(&|number| {
            let column = columns.iter().find(|column| column.kind == ExprKind::Column(number));
            match (column.map(|column| column.ty.without_zone()), self.ty.without_zone()) {
                (Some(Type::Date), Type::Date | Type::Timestamp) => Bounds::new(-DAYS, DAYS),
                (Some(Type::Timestamp), Type::Date | Type::Timestamp) => Bounds::new(-DAYS * calendar::DAY, DAYS * calendar::DAY),
                (ty, _) => ty.map_or(Bounds::ANY, |ty| ty.limits()),
            }
        })
    }

    /// A condition where only what makes it true matters, so that a null is the same as false.
    pub fn as_filter(&self) -> Expr {
        match &self.kind {
            ExprKind::Null => Expr::constant(0, Type::Boolean),
            ExprKind::And(_) | ExprKind::Or(_) => self.map_parts(Expr::as_filter),
            // Such as `x IS TRUE`.
            ExprKind::Case { condition, then, otherwise } if [then, otherwise].map(|value| &value.kind) == [&ExprKind::Constant(1), &ExprKind::Constant(0)] => condition.as_filter(),
            ExprKind::Case { condition, then, otherwise } if self.as_json().is_none() => {
                let (then, otherwise) = (then.as_filter(), otherwise.as_filter());
                let is_never = |value: &Expr| value.kind == ExprKind::Constant(0);
                // `CASE WHEN x IS NULL THEN NULL ELSE a = b END` is `x IS NOT NULL AND a = b`, which can also connect tables.
                let is_about_nulls = condition.disjuncts().iter().all(|part| matches!(&part.kind, ExprKind::IsNull(value) if !value.is_fallible()));
                if is_never(&then) && is_about_nulls {
                    return condition.disjuncts().into_iter().map(|part| part.clone().negated()).chain(otherwise.conjuncts().into_iter().cloned()).reduce(Expr::and).expect("there are two");
                }
                if is_never(&then) && is_never(&otherwise) && !condition.is_fallible() { otherwise } else { Expr::case((**condition).clone(), then, otherwise) }
            }
            _ => self.clone(),
        }
    }

    /// Replaces whatever is certain, given the columns of its input. Whether a query fails must not depend on
    /// statistics, so anything that can fail stays.
    pub fn simplified(&self, input: &dyn Fn(usize) -> Bounds) -> Expr {
        self.simplified_with_bounds(input).0
    }

    /// Also returns the [bounds](Self::bounds) of the result. They're needed at every level, so working them out from the start each time would take far too long
    /// for large expressions.
    pub fn simplified_with_bounds(&self, input: &dyn Fn(usize) -> Bounds) -> (Expr, Bounds) {
        let with_bounds = |expr: Expr| {
            let bounds = expr.bounds(input);
            (expr, bounds)
        };
        // The text may be a constant by now.
        if let Some((function, text)) = self.as_second_of_text() {
            return with_bounds(Expr::second_of_text(function.clone(), text.simplified(input)));
        }
        if let ExprKind::And(conditions) | ExprKind::Or(conditions) = &self.kind {
            return self.simplified_conditions(conditions, input);
        }
        let mut parts = vec![];
        let simplify = |part: &Expr| {
            let (part, bounds) = part.simplified_with_bounds(input);
            parts.push(bounds);
            part
        };
        let expr = self.map_parts(simplify).with_smaller_divisor(input);
        let is = |expr: &Expr, value: i64| expr.kind == ExprKind::Constant(value);
        let constant = |value: i64| (Expr::constant(value, self.ty), Bounds::constant(value));
        match &expr.kind {
            // What isn't picked can't fail.
            ExprKind::Case { condition, then, .. } if is(condition, 1) => return ((**then).clone(), parts[1]),
            ExprKind::Case { condition, otherwise, .. } if is(condition, 0) || condition.kind == ExprKind::Null => return ((**otherwise).clone(), parts[2]),
            // It's either false or null.
            ExprKind::Case { condition, otherwise, .. } if parts.len() == 3 && parts[0].max == 0 && !condition.can_fail(input) => return ((**otherwise).clone(), parts[2]),
            // Such as `x IS TRUE`, if it can't be null.
            ExprKind::Case { condition, then, otherwise } if is(then, 1) && is(otherwise, 0) && self.ty == Type::Boolean && !parts[0].nullable => return ((**condition).clone(), parts[0]),
            ExprKind::Parsed { value, error } if is(error, 0) || value.kind == ExprKind::Null => return ((**value).clone(), parts[0]),
            // What was calculated like a column may be a constant by now, or one of several texts.
            ExprKind::Rest(text) if !text.is_like_column() => return with_bounds((**text).clone().rest()),
            ExprKind::OfText { function, value } if !value.is_like_column() => return with_bounds(Expr::of_text(function.clone(), (**value).clone())),
            ExprKind::Compare { op, left, right } if expr.compares_texts() && !(left.is_like_column() && right.is_like_column()) => {
                return with_bounds(Expr::compare_texts(*op, (**left).clone(), (**right).clone()));
            }
            // All that matters is whether one of the columns is null.
            ExprKind::IsNull(value) if !matches!(value.kind, ExprKind::Column(_)) && value.is_strict_for(input) => {
                let nullable = value.columns().into_iter().filter(|column| column.bounds(input).nullable);
                return nullable.map(|column| column.clone().is_null()).reduce(Expr::or).map_or(constant(0), with_bounds);
            }
            _ => {}
        }
        // These may have other parts by now.
        let has_changed = matches!(self.kind, ExprKind::Concat(_) | ExprKind::OfRow { .. } | ExprKind::EachValue { .. } | ExprKind::Reduced { .. } | ExprKind::Extreme { .. } | ExprKind::Arithmetic { op: Arithmetic::Floor, .. })
            || matches!(self.kind, ExprKind::OfText { .. }) && !matches!(expr.kind, ExprKind::OfText { .. });
        let bounds = if has_changed { expr.bounds(input) } else { expr.bounds_over(&parts, input) };
        if bounds.min == bounds.max && !bounds.nullable && !expr.can_fail(input) { constant(bounds.min) } else { (expr, bounds) }
    }

    /// The same for the parts of an `AND`. The ones that are true make no difference, and one that's false decides about all of them. For `OR`, it's the other
    /// way around.
    fn simplified_conditions(&self, conditions: &[Expr], input: &dyn Fn(usize) -> Bounds) -> (Expr, Bounds) {
        let (join, neutral): (fn(Expr, Expr) -> Expr, i64) = if let ExprKind::And(_) = self.kind { (Expr::and, 1) } else { (Expr::or, 0) };
        let is = |expr: &Expr, value: i64| expr.kind == ExprKind::Constant(value);
        let constant = |value: i64| (Expr::constant(value, self.ty), Bounds::constant(value));
        let simplified = conditions.iter().map(|condition| condition.simplified_with_bounds(input));
        let (conditions, bounds): (Vec<Expr>, Vec<Bounds>) = simplified.filter(|(condition, _)| !is(condition, neutral)).unzip();
        if conditions.iter().any(|condition| is(condition, 1 - neutral)) && !conditions.iter().any(|condition| condition.can_fail(input)) {
            return constant(1 - neutral);
        }
        let Some(expr) = conditions.into_iter().reduce(join) else { return constant(neutral) };
        let bounds = if let [only] = bounds[..] { only } else { expr.bounds_over(&bounds, input) };
        if bounds.min == bounds.max && !bounds.nullable && !expr.can_fail(input) { constant(bounds.min) } else { (expr, bounds) }
    }

    /// `x * 6 // 60` is `x // 10`, rounded down, unless the product doesn't fit. Numbers of seconds often become timestamps like
    /// this.
    fn with_smaller_divisor(self, input: &dyn Fn(usize) -> Bounds) -> Expr {
        let ExprKind::Arithmetic { op: Arithmetic::Floor, left, right } = &self.kind else { return self };
        let ExprKind::Arithmetic { op: Arithmetic::Multiply, left: value, right: factor } = &left.kind else { return self };
        match (&factor.kind, &right.kind) {
            (&ExprKind::Constant(factor @ 1..), &ExprKind::Constant(divisor)) if divisor % factor == 0 && !left.can_fail(input) => {
                let smaller = Expr::arithmetic(Arithmetic::Floor, (**value).clone(), Expr::constant(divisor / factor, right.ty), self.ty);
                smaller.with_smaller_divisor(input)
            }
            _ => self,
        }
    }

    /// The columns in it, each of them once.
    pub fn columns(&self) -> Vec<&Expr> {
        self.find(|expr| matches!(expr.kind, ExprKind::Column(_)))
    }

    /// What it needs from its input: columns, the rest of those with text, functions and comparisons of text, and what's [made](Expr::is_made)
    /// from several columns. Each of them once.
    pub fn inputs(&self) -> Vec<&Expr> {
        self.find(Expr::is_input)
    }

    /// Whether it's one of these itself.
    pub fn is_input(&self) -> bool {
        match &self.kind {
            ExprKind::Column(_) | ExprKind::OfText { .. } | ExprKind::Concat(_) | ExprKind::OfRow { .. } | ExprKind::EachValue { .. } | ExprKind::Reduced { .. } | ExprKind::Place => true,
            ExprKind::Rest(text) => !matches!(text.kind, ExprKind::Text(_)),
            _ => self.compares_texts(),
        }
    }

    /// Whether text comes from a column, or is calculated like one.
    pub fn is_like_column(&self) -> bool {
        matches!(self.kind, ExprKind::Column(_) | ExprKind::OfText { .. }) || self.is_made()
    }

    /// Whether it's calculated for all rows of a batch, before anything knows where it's needed. That's the case for text that's put together,
    /// and for functions of several values, or of each value of a list.
    pub fn is_made(&self) -> bool {
        matches!(self.kind, ExprKind::Concat(_) | ExprKind::OfRow { .. } | ExprKind::EachValue { .. } | ExprKind::Reduced { .. })
    }

    pub fn compares_texts(&self) -> bool {
        matches!(&self.kind, ExprKind::Compare { left, .. } if left.ty.is_text())
    }

    /// Whether it can only be calculated for the columns of a table, because some of it is [made](Expr::is_made), or a function of text that needs
    /// memory.
    pub fn needs_table(&self) -> bool {
        let needs_table = |expr: &Expr| match &expr.kind {
            ExprKind::OfText { function, .. } => function.needs_work(),
            _ => expr.is_made(),
        };
        needs_table(self) || self.parts().iter().any(|part| part.needs_table())
    }

    /// Whether some of it [is made](Expr::is_made).
    pub fn has_made(&self) -> bool {
        self.is_made() || self.parts().iter().any(|part| part.has_made())
    }

    /// The outermost parts of this kind, each of them once.
    pub fn find(&self, is_wanted: impl Fn(&Expr) -> bool + Copy) -> Vec<&Expr> {
        if is_wanted(self) {
            return vec![self];
        }
        let mut found = vec![];
        for part in self.parts().into_iter().flat_map(|part| part.find(is_wanted)) {
            if !found.contains(&part) {
                found.push(part);
            }
        }
        found
    }

    /// Puts others in place of the outermost parts for which there is one.
    pub fn replaced(&self, other: &dyn Fn(&Expr) -> Option<Expr>) -> Expr {
        other(self).unwrap_or_else(|| self.map_parts(|part| part.replaced(other)))
    }

    /// Whether a condition can be true if its columns have these values, which are constants.
    pub fn can_hold_for(&self, values: &dyn Fn(usize) -> Expr) -> bool {
        let value = self.with_columns(values).simplified(&|_| Bounds::UNKNOWN);
        !matches!(value.kind, ExprKind::Constant(0) | ExprKind::Null)
    }

    pub fn column_numbers(&self) -> BTreeSet<usize> {
        self.columns().into_iter().map(|column| column.column_number()).collect()
    }

    /// Of an expression that is a column.
    pub fn column_number(&self) -> usize {
        if let ExprKind::Column(number) = self.kind { number } else { unreachable!("{self:?} is not a column") }
    }

    /// The columns that make it null if they are.
    pub fn strict_columns(&self) -> BTreeSet<usize> {
        match &self.kind {
            ExprKind::Column(number) => BTreeSet::from([*number]),
            ExprKind::Extreme { left, right, .. } => &left.strict_columns() & &right.strict_columns(),
            ExprKind::OfRow { function, .. } if function.nulls() == Nulls::Kept => BTreeSet::new(),
            ExprKind::And(parts) | ExprKind::Or(parts) => common_columns(parts),
            ExprKind::OfRow { function, values } if function.nulls() == Nulls::Ignored => common_columns(values),
            // Null is always null.
            ExprKind::Case { then: value, otherwise: null, .. } | ExprKind::Case { then: null, otherwise: value, .. } if null.kind == ExprKind::Null => value.strict_columns(),
            ExprKind::Case { then, otherwise, .. } => &then.strict_columns() & &otherwise.strict_columns(),
            ExprKind::IsNull(_) => BTreeSet::new(),
            ExprKind::EachValue { list, .. } => list.strict_columns(),
            // It can also be null for other reasons.
            ExprKind::Reduced { .. } => BTreeSet::new(),
            _ => self.parts().into_iter().flat_map(|part| part.strict_columns()).collect(),
        }
    }

    /// Whether it's only null if all of its parts are.
    pub(super) fn ignores_nulls(&self) -> bool {
        match &self.kind {
            ExprKind::Extreme { .. } => true,
            ExprKind::OfRow { function, .. } => function.nulls() == Nulls::Ignored,
            _ => false,
        }
    }

    /// Whether it never is, because a null is a part of the value.
    pub fn keeps_nulls(&self) -> bool {
        matches!(&self.kind, ExprKind::OfRow { function, .. } if function.nulls() == Nulls::Kept)
    }

    /// Whether it's null exactly if one of its columns is. Not if it has the value of a subquery that hasn't run yet, because that can be null.
    pub fn is_strict(&self) -> bool {
        self.strict_columns() == self.column_numbers() && self.find(|expr| matches!(expr.kind, ExprKind::Null | ExprKind::Unknown)).is_empty()
    }

    /// The condition that it isn't null.
    pub fn is_present(self) -> Expr {
        self.is_null().negated()
    }

    /// The same expression with other ones as the columns of its input. `None` if it needs anything else.
    pub fn in_terms_of(&self, others: &[Expr]) -> Option<Expr> {
        if let Some(number) = others.iter().position(|other| other == self) {
            return Some(Expr::column(number, self.ty));
        }
        if let ExprKind::Column(_) = self.kind {
            return None;
        }
        let parts: Option<Vec<Expr>> = self.parts().into_iter().map(|part| part.in_terms_of(others)).collect();
        let mut parts = parts?.into_iter();
        Some(self.map_parts(|_| parts.next().unwrap()))
    }

    /// Splits it at every `AND` that isn't inside of something else.
    pub fn conjuncts(&self) -> Vec<&Expr> {
        if let ExprKind::And(parts) = &self.kind { parts.iter().collect() } else { vec![self] }
    }

    /// The same for `OR`.
    pub fn disjuncts(&self) -> Vec<&Expr> {
        if let ExprKind::Or(parts) = &self.kind { parts.iter().collect() } else { vec![self] }
    }
}

/// The parts of an `AND` or `OR` over both of these.
fn joined(mut parts: Vec<Expr>, others: Vec<Expr>) -> Vec<Expr> {
    parts.extend(others);
    parts
}

/// The columns that make all of these null.
fn common_columns(all: &[Expr]) -> BTreeSet<usize> {
    all.iter().map(Expr::strict_columns).reduce(|a, b| &a & &b).unwrap_or_default()
}

/// The largest [`ExprKind::Place`]: the number of the morsel comes before that of the row in there.
pub const LAST_PLACE: i64 = (1 << (PLACES_IN_MORSEL + 20)) - 1;
/// How many bits the second one of these has.
pub const PLACES_IN_MORSEL: u32 = 32;

/// What a list has for a constant. `None` if it isn't one, and `Some(None)` for null.
pub fn constant_item(value: &Expr) -> Option<Option<Item<'_>>> {
    match &value.kind {
        ExprKind::Null => Some(None),
        ExprKind::Constant(number) => Some(Some(Item::Number(*number))),
        ExprKind::Text(text) => Some(Some(Item::Bytes(text.bytes()))),
        _ => None,
    }
}

/// Compares text with a constant.
fn against_text(op: Comparison, value: Expr, text: &[u8]) -> Expr {
    let is_same = |value| Expr::of_text(TextFunction::Equals(text.into()), value);
    match op {
        Comparison::Eq => is_same(value),
        Comparison::Ne => is_same(value).negated(),
        Comparison::Lt | Comparison::Le | Comparison::Gt | Comparison::Ge => {
            let end = Some(TextEnd::new(text, matches!(op, Comparison::Le | Comparison::Ge)));
            let is_start = matches!(op, Comparison::Gt | Comparison::Ge);
            let range = if is_start { TextRange { from: end, to: None } } else { TextRange { from: None, to: end } };
            Expr::of_text(TextFunction::Within(range), value)
        }
    }
}

/// Whether a date or a timestamp with these bounds can be infinite, before everything else and after it. For all other types, it can't.
pub fn infinities(ty: Type, bounds: Bounds) -> [bool; 2] {
    ty.infinity().map_or([false; 2], |infinity| [bounds.min <= -infinity, bounds.max >= infinity])
}

/// The bounds of one of two values, given those of both. If one is always null, no number needs room for it.
pub fn either_bounds(values: [&Expr; 2], [a, b]: [Bounds; 2]) -> Bounds {
    let nullable = a.nullable || b.nullable;
    match values.map(|value| value.kind == ExprKind::Null) {
        [true, _] => Bounds { nullable, ..b },
        [_, true] => Bounds { nullable, ..a },
        _ => Bounds { min: a.min.min(b.min), max: a.max.max(b.max), nullable },
    }
}

/// The bounds of the larger or smaller one of two values, given those of both.
pub fn extreme_bounds(largest: bool, ty: Type, [a, b]: [Bounds; 2]) -> Bounds {
    let nullable = a.nullable && b.nullable;
    if ty.is_float() {
        // These are about their bits, which have another order. But it's one of the two in any case.
        return Bounds { min: a.min.min(b.min), max: a.max.max(b.max), nullable };
    }
    // If one of them is null, it's the other one.
    let ends = |of: fn(Bounds) -> i64| {
        let both = if largest { of(a).max(of(b)) } else { of(a).min(of(b)) };
        [Some(both), a.nullable.then_some(of(b)), b.nullable.then_some(of(a))].into_iter().flatten()
    };
    let (min, max) = (ends(|bounds| bounds.min).min(), ends(|bounds| bounds.max).max());
    Bounds { min: min.expect("there's always one"), max: max.expect("there's always one"), nullable }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Random(u64);

    impl Random {
        fn below(&mut self, end: usize) -> usize {
            (random::next(&mut self.0) % end as u64) as usize
        }

        /// Columns 0 to 3 are numbers, and 4 to 7 are text.
        fn number(&mut self, depth: usize) -> Expr {
            let ty = Type::Int64;
            if depth == 0 {
                return if self.below(3) == 0 { Expr::constant(self.below(4) as i64 - 1, ty) } else { Expr::column(self.below(4), ty) };
            }
            match self.below(8) {
                0 | 1 => {
                    let op = [Arithmetic::Add, Arithmetic::Subtract, Arithmetic::Multiply][self.below(3)];
                    Expr::arithmetic(op, self.number(depth - 1), self.number(depth - 1), ty)
                }
                2 => Expr::arithmetic(Arithmetic::Floor, Expr::arithmetic(Arithmetic::Multiply, self.number(depth - 1), Expr::constant(6, ty), ty), Expr::constant(60, ty), ty),
                3 => Expr::case(self.condition(depth - 1), self.number(depth - 1), self.number(depth - 1)),
                4 => Expr::extreme(self.below(2) == 0, self.number(depth - 1), self.number(depth - 1)),
                5 => self.number(depth - 1).abs(),
                6 => Expr::of_text(TextFunction::Length, self.text(depth - 1)),
                _ => Expr::null(ty),
            }
        }

        fn condition(&mut self, depth: usize) -> Expr {
            let op = [Comparison::Eq, Comparison::Lt, Comparison::Ge][self.below(3)];
            if depth == 0 {
                return Expr::compare(op, self.number(0), self.number(0));
            }
            match self.below(6) {
                0 => self.condition(depth - 1).and(self.condition(depth - 1)),
                1 => self.condition(depth - 1).or(self.condition(depth - 1)),
                2 => self.condition(depth - 1).negated(),
                3 => if self.below(2) == 0 { self.text(depth - 1) } else { self.number(depth - 1) }.is_null(),
                4 => Expr::compare_texts(op, self.text(depth - 1), self.text(depth - 1)),
                _ => Expr::compare(op, self.number(depth - 1), self.number(depth - 1)),
            }
        }

        fn text(&mut self, depth: usize) -> Expr {
            if depth == 0 {
                return if self.below(3) == 0 { Expr::text(&b"some text"[..self.below(9)]) } else { Expr::column(4 + self.below(4), Type::Text) };
            }
            match self.below(4) {
                0 => Expr::null(Type::Text),
                1 => Expr::case(self.condition(depth - 1), self.text(depth - 1), self.text(depth - 1)),
                2 => Expr::extreme(self.below(2) == 0, self.text(depth - 1), self.text(depth - 1)),
                _ => Expr::concat((0..2 + self.below(3)).map(|_| self.text(depth - 1)).collect()),
            }
        }
    }

    /// If nothing is known about a boolean column, everything that's made of it can still be both.
    #[test]
    fn conditions_about_unknown_booleans() {
        let column = |number| Expr::column(number, Type::Boolean);
        let zero = Expr::constant(0, Type::Boolean);
        let conditions = [
            column(0), column(0).negated(), column(0).and(column(1)), column(0).or(column(1)), column(0).negated().or(column(1).and(column(2))), Expr::compare(Comparison::Eq, column(0).negated(), zero.clone()),
            Expr::case(column(0), column(1).negated(), zero),
        ];
        for nullable in [false, true] {
            let any = |_| Bounds { nullable, ..Bounds::ANY };
            for condition in &conditions {
                assert_eq!(condition.bounds(&any), Bounds { min: 0, max: 1, nullable }, "{condition:?}");
                assert_eq!(condition.simplified(&any), *condition);
                let case = Expr::case(condition.clone(), Expr::constant(5, Type::Int64), Expr::constant(7, Type::Int64));
                assert_eq!(case.simplified(&any), case);
            }
        }
    }

    /// The bounds that come out of simplifying are the same as those of the result.
    #[test]
    fn bounds_of_simplified_expressions() {
        let mut random = Random(1);
        let mut constants = 0;
        for _ in 0..20_000 {
            let known: Vec<Bounds> = (0..8)
                .map(|column| {
                    let min = random.below(5) as i64 - 2;
                    let bounds = if column < 4 { Bounds::new(min, min + random.below(3) as i64) } else { Type::Text.limits() };
                    Bounds { nullable: random.below(2) == 0, ..bounds }
                })
                .collect();
            let known = |number: usize| known[number];
            let expr = match random.below(3) {
                0 => random.number(4),
                1 => random.condition(4),
                _ => random.text(4),
            };
            let (simplified, bounds) = expr.simplified_with_bounds(&known);
            assert_eq!(bounds, simplified.bounds(&known), "{expr:?} became {simplified:?}");
            constants += matches!(simplified.kind, ExprKind::Constant(_)) as usize;
        }
        assert!(constants > 1000 && constants < 10_000, "{constants}");
    }
}
