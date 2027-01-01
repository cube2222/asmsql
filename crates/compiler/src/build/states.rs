//! What is kept for each group while going through its rows.

use super::{Query, best::{self, BestOf}, order::Packing, steps::Steps};
use crate::{Aggregate, Arithmetic, Bounds, ConstantText, Distances, Error, Exact, Expr, ExprKind, Facts, Field, FieldType, Layout, Merge, Precision, Rank, Result, Spread, Step, Type, Value};
use std::{collections::BTreeSet, iter::repeat_n, ops::Range, rc::Rc, slice};

/// Something that is kept for each group. Most of these are a single number.
#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Rows,
    /// How many rows there are where none of these is null.
    Values(Vec<Expr>),
    Sum(Expr),
    /// The sum of floats with 64 bits. The last digits depend on the order in which they are added.
    FloatSum(Expr),
    /// How far floats with 64 bits are from their average, see [`Merge::Spread`]. Of two of them, either both are null or none.
    Spread { kind: Distances, values: Vec<Expr> },
    /// See [`Sketch`](crate::Sketch).
    Sketch(Expr),
    /// What has these ranks among the values of a frame, or in a random sample of all values. The first number is how many there are, and the others come after it. See
    /// [`Sample`](crate::Sample) and [`OfFrame`](crate::OfFrame).
    Sample { of: Expr, ranks: Vec<Rank> },
    /// How many different values a frame has.
    Different(Expr),
    /// The product of floats with 64 bits, see [`Merge::MultiplyFloats`].
    Product(Expr),
    /// All values, combined bit by bit.
    Bits { value: Expr, is_xor: bool },
    /// The sum of the low halves of the values and the one of the high halves, for a sum that might not fit in 64 bits.
    Halves(Expr),
    /// The largest or smallest value, as its distance from [`Extreme::start`]. For floats, that's about their order.
    Extreme { value: Expr, largest: bool },
    /// The largest or smallest text, see [`Merge::Text`].
    ExtremeText { value: Expr, largest: bool },
    /// The texts of all rows, in the order of the table, with this between them. See [`Merge::Pieces`].
    Texts { value: Expr, separator: ConstantText },
    /// The best row, with everything that aggregates need of it. See [`best`].
    Best(BestOf),
}

/// A state, and where it is.
#[derive(Clone, Debug)]
pub struct Kept {
    pub state: State,
    /// The fields with its numbers.
    pub fields: Range<usize>,
    /// How that row is packed, if it's the best one.
    pub packing: Option<Rc<Packing>>,
}

/// A key that is stored, and its field. Text also has the next one.
pub struct Key {
    /// For floats, it's their order, so that all zeros are the same, and all NaNs.
    pub expr: Expr,
    pub field: usize,
}

/// How to get the sum of an expression from another one: `sum(value) * factor + count * offset`. This way,
/// `sum(x)`, `sum(x + 1)` and `sum(x + 2)` only need a single one.
pub struct Sum {
    pub value: Expr,
    pub factor: i64,
    /// Can need one more bit than others, because a `UBIGINT` is stored as a number that's 2^63 smaller.
    pub offset: i128,
}

/// The number from which the distance to the largest or smallest value is measured.
pub struct Extreme {
    pub start: i64,
    /// Whether it's beyond all values. Then a distance of 0 means that there are none.
    pub is_beyond: bool,
    /// The largest distance.
    distance: u64,
}

impl Extreme {
    pub fn new(Bounds { min, max, .. }: Bounds, largest: bool) -> Extreme {
        // If the values fit in 32 bits, so does this.
        let limits = if Bounds::new(min, max).is_narrow() { Bounds::new(i32::MIN as i64, i32::MAX as i64) } else { Bounds::ANY };
        let is_beyond = if largest { min > limits.min } else { max < limits.max };
        let start = if largest { min - is_beyond as i64 } else { max + is_beyond as i64 };
        Extreme { start, is_beyond, distance: if largest { max.abs_diff(start) } else { min.abs_diff(start) } }
    }
}

/// A tag has 32 bits, and the first one is always 1.
pub const NULLS_IN_TAG: usize = 31;

/// What is kept for each group, and where it is in memory.
pub struct Stored {
    pub layout: Layout,
    /// The field with the hash of the whole key, if there's text in it.
    pub hash: Option<usize>,
    /// The fields that say which keys are null, with [`NULLS_IN_TAG`] of them in each. They are never 0. If they aren't needed, there are none.
    pub tags: Range<usize>,
    pub keys: Vec<Key>,
    /// How to calculate each key of the query from the stored ones, which are the columns here.
    pub derived: Vec<Expr>,
    /// What's in the fields after the keys.
    pub states: Vec<Kept>,
    /// If each group has a number of its own, from 0 up to how many there are, and there's a slot for all of them. Then nothing has to be hashed: that number, stretched over all 32
    /// bits, takes the place of the hash, and there are no collisions.
    pub numbered: Option<Numbered>,
}

/// If it's known how many groups there are at most, the table of a thread can have this many bytes, so that all of them fit. That's more than usual, but then no row has to go
/// through partitions.
pub const LARGEST_KNOWN: usize = 8 << 20;

/// How many bytes a table needs for this many groups, if each of them has `size`.
pub fn size_for(groups: usize, size: usize) -> usize {
    (2 * groups).next_power_of_two() * size
}

/// The number of a group.
#[derive(Clone, Copy)]
pub struct Numbered {
    /// Its position among the stored keys.
    pub key: usize,
    /// What it's multiplied by.
    pub factor: i64,
}

impl Numbered {
    pub fn hash(self, steps: &mut Steps, number: Value) -> Value {
        let factor = steps.constant(self.factor, Type::Int64);
        steps.add_bounded(Bounds::new(0, u32::MAX as i64), |out| Step::Arithmetic { out, op: Arithmetic::Multiply, left: number, right: factor, check: None })
    }
}

impl Stored {
    /// For queries without keys, if the runtime adds up the numbers of each thread. All rows are in one group, whose fields all
    /// have 64 bits, and which can be empty. `counts_rows` is for the runtime to know how many rows pass the filter. Most
    /// queries need that anyway.
    pub fn total(query: &Query, facts: &Facts, counts_rows: bool) -> Stored {
        let mut states = states(query, facts);
        if counts_rows && !states.contains(&State::Rows) {
            states.push(State::Rows);
        }
        let mut types = vec![(FieldType::Int64, Merge::Same)];
        let states = keep(states, facts, &mut types);
        let fields: Vec<Field> = types.iter().enumerate().map(|(i, (_, merge))| Field { offset: i * 8, ty: FieldType::Int64, merge: *merge }).collect();
        let (size, texts) = (fields.len() * 8, texts(&[], &states));
        Stored { layout: Layout { fields, keys: 1, texts, marker: 0, size }, hash: None, tags: 0..1, keys: vec![], derived: vec![], states, numbered: None }
    }

    /// For groups in hash tables. Uses as little memory as the statistics allow. `never_zero` has counts that are at least 1 in
    /// every group, if they are among the states.
    pub fn grouped(keys: &[Expr], states: Vec<State>, facts: &Facts, never_zero: &[State]) -> Result<Stored> {
        if !has_few_rows(facts) && states.iter().any(|state| matches!(state, State::Halves(_))) {
            return Err(Error::Unsupported("grouping more than 2^32 rows, if a sum might not fit in 64 bits".into()));
        }
        let ordered: Vec<Expr> = keys.iter().map(|key| key.clone().ordered()).collect();
        let (stored, derived) = derive(&ordered);
        let derived = derived.into_iter().zip(keys).map(|(key, of)| if of.ty.is_float() { key.from_float_order(of.ty) } else { key }).collect();
        let nullable = stored.iter().filter(|key| key.bounds_in(facts).nullable).count();
        let mut types = vec![];
        let hash = stored.iter().any(|key| key.ty.is_text()).then(|| {
            types.push((FieldType::Unsigned32, Merge::Same));
            0
        });
        // If all rows count, the first word of the best one isn't 0 either.
        let has_row = |state: &State| !never_zero.is_empty() && matches!(state, State::Best(of) if of.when.is_none());
        let count = states.iter().find(|state| never_zero.contains(state) || has_row(state)).cloned();
        let first = types.len();
        types.extend(vec![(FieldType::Unsigned32, Merge::Same); nullable.div_ceil(NULLS_IN_TAG).max(count.is_none() as usize)]);
        let tags = first..types.len();
        let mut add = |expr: Expr| {
            let field = types.len();
            let ty = if expr.ty.is_text() { &[FieldType::Int64; 2][..] } else { &[FieldType::from(expr.stored_in(facts))] };
            types.extend(ty.iter().map(|ty| (*ty, Merge::Same)));
            Key { expr, field }
        };
        let keys: Vec<Key> = stored.into_iter().map(&mut add).collect();
        let first = types.len();
        let states = keep(states, facts, &mut types);
        let marker = tags.clone().next().or_else(|| Some(states.iter().find(|kept| Some(&kept.state) == count.as_ref())?.fields.start)).expect("there's a tag or a count");
        if types.len() > MAX_FIELDS {
            return Err(Error::Unsupported(format!("groups with more than {MAX_FIELDS} numbers")));
        }
        let (fields, size) = place(types);
        let texts = texts(&keys, &states);
        Ok(Stored { layout: Layout { fields, keys: first, texts, marker, size }, hash, tags, keys, derived, states, numbered: None })
    }

    /// For groups that are found by their place, so that they don't need their keys.
    pub fn at_places(states: Vec<State>, facts: &Facts) -> Stored {
        let mut types = vec![];
        let states = keep(states, facts, &mut types);
        let (fields, size) = place(types);
        Stored { layout: Layout { fields, keys: 0, texts: vec![], marker: 0, size }, hash: None, tags: 0..0, keys: vec![], derived: vec![], states, numbered: None }
    }

    /// For records of single rows, whose fields all have 64 bits. There are no keys, and nothing says whether there's a row.
    pub fn recorded(states: Vec<State>, facts: &Facts) -> Stored {
        let mut types = vec![];
        let states = keep(states, facts, &mut types);
        let fields: Vec<Field> = types.iter().enumerate().map(|(i, (_, merge))| Field { offset: i * 8, ty: FieldType::Int64, merge: *merge }).collect();
        let (size, texts) = (fields.len() * 8, texts(&[], &states));
        Stored { layout: Layout { fields, keys: 0, texts, marker: 0, size }, hash: None, tags: 0..0, keys: vec![], derived: vec![], states, numbered: None }
    }

    /// The fields with a state, if it's kept.
    pub fn fields(&self, state: &State) -> Option<Range<usize>> {
        self.states.iter().find(|kept| kept.state == *state).map(|kept| kept.fields.clone())
    }

    /// The state with this row.
    pub fn best(&self, row: &BestOf) -> Option<&Kept> {
        self.states.iter().find(|kept| matches!(&kept.state, State::Best(of) if of.is_same_row(row)))
    }
}

/// Adds the fields of all states after the ones that are there already.
fn keep(states: Vec<State>, facts: &Facts, types: &mut Vec<(FieldType, Merge)>) -> Vec<Kept> {
    let add = |state: State| {
        let start = types.len();
        let packing = if let State::Best(of) = &state { Some(Rc::new(of.packing(facts))) } else { None };
        types.extend(packing.as_ref().map_or_else(|| state.fields(facts), |packing| best::fields(packing)));
        Kept { state, fields: start..types.len(), packing }
    };
    states.into_iter().map(add).collect()
}

/// Where the first field of each text is.
fn texts(keys: &[Key], states: &[Kept]) -> Vec<usize> {
    let keys = keys.iter().filter(|key| key.expr.ty.is_text()).map(|key| key.field);
    let states = states.iter().flat_map(|kept| match (&kept.state, &kept.packing) {
        (State::ExtremeText { .. }, _) => kept.fields.clone().step_by(3),
        (_, Some(packing)) => (kept.fields.start + packing.numbers()..kept.fields.end).step_by(3),
        _ => (0..0).step_by(3),
    });
    keys.chain(states).collect()
}

/// Whether 32 bits are enough to count them.
fn has_few_rows(facts: &Facts) -> bool {
    facts.most_rows <= u32::MAX as usize
}

/// All numbers of a group have to fit into a stack frame, and loads and stores have to reach them.
const MAX_FIELDS: usize = 1000;

/// The large fields go first, so that there are no gaps. Also returns the size of all of them.
fn place(types: Vec<(FieldType, Merge)>) -> (Vec<Field>, usize) {
    let mut fields: Vec<Field> = types.into_iter().map(|(ty, merge)| Field { offset: 0, ty, merge }).collect();
    let mut end = 0;
    for width in [8, 4] {
        for field in fields.iter_mut().filter(|f| f.ty.width() == width) {
            field.offset = end;
            end += width;
        }
    }
    let largest = fields.iter().map(|f| f.ty.width()).max().unwrap();
    (fields, end.next_multiple_of(largest))
}

/// Leaves out keys that are there twice, or that can be calculated from the others, such as `a + 1` if there's also `a`.
/// Returns the ones that are left, and how to get all of them from these.
fn derive(keys: &[Expr]) -> (Vec<Expr>, Vec<Expr>) {
    // Not functions of text, or text that's put together, because these are calculated like columns.
    let from = |key: &Expr, others: &[Expr]| {
        key.in_terms_of(others).filter(|expr| expr.find(|part| matches!(part.kind, ExprKind::OfText { .. }) || part.is_made()).is_empty())
    };
    let mut left: Vec<Expr> = vec![];
    for key in keys {
        if !left.contains(key) {
            left.push(key.clone());
        }
    }
    for key in left.clone() {
        let others: Vec<Expr> = left.iter().filter(|other| **other != key).cloned().collect();
        if !others.is_empty() && from(&key, &others).is_some() {
            left = others;
        }
    }
    let derived = keys.iter().map(|key| from(key, &left).expect("a key is either there or can be calculated")).collect();
    (left, derived)
}

impl State {
    /// How its numbers are stored, and what happens to them when two parts of a group are merged.
    pub fn fields(&self, facts: &Facts) -> Vec<(FieldType, Merge)> {
        let unsigned = |is_small| if is_small { FieldType::Unsigned32 } else { FieldType::Int64 };
        match self {
            State::Rows | State::Values(_) => vec![(unsigned(has_few_rows(facts)), Merge::Add)],
            State::Sum(_) => vec![(FieldType::Int64, Merge::Add)],
            State::FloatSum(_) => vec![(FieldType::Int64, Merge::AddFloats)],
            State::Halves(_) => vec![(FieldType::Int64, Merge::Add); 2],
            State::Spread { kind, .. } => [Merge::Spread(*kind)].into_iter().chain(repeat_n(Merge::OfSpread, kind.fields() - 1)).map(|merge| (FieldType::Int64, merge)).collect(),
            State::Product(_) => vec![(FieldType::Int64, Merge::MultiplyFloats)],
            State::Sketch(_) => vec![(FieldType::Int64, Merge::Sketch)],
            // The runtime writes them once all rows were read.
            State::Sample { ranks, .. } => vec![(FieldType::Int64, Merge::Same); 1 + ranks.len()],
            State::Different(_) => vec![(FieldType::Int64, Merge::Same)],
            State::Bits { is_xor, .. } => vec![(FieldType::Int64, if *is_xor { Merge::Xor } else { Merge::Or })],
            State::Extreme { value, largest } => {
                let is_small = Extreme::new(value.bounds_in(facts), *largest).distance <= u32::MAX as u64;
                vec![(unsigned(is_small), Merge::Max)]
            }
            State::ExtremeText { largest, .. } => [Merge::Text { largest: *largest }, Merge::Rest, Merge::Rest].map(|merge| (FieldType::Int64, merge)).to_vec(),
            State::Texts { .. } => [Merge::Pieces, Merge::Rest, Merge::Rest].map(|merge| (FieldType::Int64, merge)).to_vec(),
            State::Best(of) => best::fields(&of.packing(facts)),
        }
    }

    /// What it's calculated from.
    pub fn exprs(&self) -> Vec<&Expr> {
        match self {
            State::Rows => vec![],
            State::Values(exprs) | State::Spread { values: exprs, .. } => exprs.iter().collect(),
            State::Sum(value) | State::FloatSum(value) | State::Halves(value) | State::Product(value) | State::Sketch(value) | State::Different(value) => vec![value],
            State::Bits { value, .. } | State::Extreme { value, .. } | State::ExtremeText { value, .. } | State::Texts { value, .. } | State::Sample { of: value, .. } => vec![value],
            State::Best(of) => of.exprs(),
        }
    }

    /// The same about something else.
    pub fn map(&self, change: &dyn Fn(&Expr) -> Expr) -> State {
        match self {
            State::Rows => State::Rows,
            State::Values(values) => State::Values(values.iter().map(change).collect()),
            State::Sum(value) => State::Sum(change(value)),
            State::FloatSum(value) => State::FloatSum(change(value)),
            State::Spread { kind, values } => State::Spread { kind: *kind, values: values.iter().map(change).collect() },
            State::Product(value) => State::Product(change(value)),
            State::Sketch(value) => State::Sketch(change(value)),
            State::Different(value) => State::Different(change(value)),
            State::Sample { of, ranks } => State::Sample { of: change(of), ranks: ranks.clone() },
            State::Bits { value, is_xor } => State::Bits { value: change(value), is_xor: *is_xor },
            State::Halves(value) => State::Halves(change(value)),
            State::Extreme { value, largest } => State::Extreme { value: change(value), largest: *largest },
            State::ExtremeText { value, largest } => State::ExtremeText { value: change(value), largest: *largest },
            State::Texts { value, separator } => State::Texts { value: change(value), separator: separator.clone() },
            State::Best(of) => State::Best(of.map(change)),
        }
    }

    /// Adds those of another one, if both are about the same values.
    pub fn add_ranks(&mut self, other: &State) -> bool {
        let (State::Sample { of, ranks }, State::Sample { of: same, ranks: more }) = (self, other) else { return false };
        if of != same {
            return false;
        }
        let new: Vec<Rank> = more.iter().filter(|rank| !ranks.contains(rank)).copied().collect();
        ranks.extend(new);
        true
    }

    /// Whether it's about which values there are, and not merged from what each row has.
    pub fn is_about_values(&self) -> bool {
        matches!(self, State::Sample { .. } | State::Different(_))
    }

    /// The columns that it's about.
    pub fn columns(&self) -> BTreeSet<usize> {
        self.exprs().into_iter().flat_map(Expr::column_numbers).collect()
    }

    /// What's needed to know how far these are from their average.
    pub fn distances(kind: Distances, of: &[Expr]) -> State {
        let as_float = |expr: &Expr| if expr.ty == Type::Float64 { expr.clone() } else { expr.clone().convert(Type::Float64) };
        State::Spread { kind, values: of.iter().map(as_float).collect() }
    }

    /// The number of rows where the expression isn't null.
    pub fn count(expr: &Expr, facts: &Facts) -> State {
        if !expr.bounds_in(facts).nullable {
            return State::Rows;
        }
        // It can also be null for another reason than its columns.
        if expr.can_lose_infinity(&|number| facts.of(number)) {
            return State::Values(vec![expr.for_presence()]);
        }
        if !expr.is_strict() {
            return State::Values(vec![without_constants(expr).for_presence()]);
        }
        // Several expressions over the same columns can share it, and it can't fail.
        let mut nullable: Vec<Expr> = expr.columns().into_iter().filter(|column| column.bounds_in(facts).nullable).cloned().collect();
        nullable.sort_by_key(Expr::column_numbers);
        State::Values(nullable.iter().map(Expr::for_presence).collect())
    }
}

/// The numbers that a query needs for its aggregates.
pub fn states(query: &Query, facts: &Facts) -> Vec<State> {
    let mut states: Vec<State> = vec![];
    for aggregate in &query.aggregates {
        for state in aggregate_states(query, facts, aggregate) {
            let is_same_row = |other: &State| matches!((other, &state), (State::Best(other), State::Best(of)) if other.is_same_row(of));
            if let Some(position) = states.iter().position(is_same_row) {
                let (State::Best(other), State::Best(of)) = (&mut states[position], state) else { unreachable!("both are about the same row") };
                other.add(of);
            } else if !states.iter_mut().any(|other| *other == state || other.add_ranks(&state)) {
                states.push(state);
            }
        }
    }
    states
}

fn aggregate_states(query: &Query, facts: &Facts, aggregate: &Aggregate) -> Vec<State> {
    match aggregate {
        Aggregate::CountRows => vec![State::Rows],
        Aggregate::Count(expr) => vec![State::count(expr, facts)],
        Aggregate::Sum(expr) | Aggregate::Average(expr) if expr.ty.is_float() => {
            let needs_count = matches!(aggregate, Aggregate::Average(_)) || query.can_be_empty(expr, facts);
            let count = needs_count.then(|| State::count(expr, facts));
            count.into_iter().chain([State::FloatSum(expr.clone())]).collect()
        }
        Aggregate::Sum(expr) | Aggregate::LargeSum(expr) | Aggregate::Average(expr) => {
            let sum = Sum::of(expr, facts);
            let is_average = matches!(aggregate, Aggregate::Average(_));
            let needs_count = is_average || sum.offset != 0 || query.can_be_empty(expr, facts);
            let mut states = vec![];
            states.extend(needs_count.then(|| State::count(expr, facts)));
            states.extend(sum.state(facts));
            states
        }
        Aggregate::Min(value) | Aggregate::Max(value) if value.ty.is_text() => {
            vec![State::ExtremeText { value: value.clone(), largest: matches!(aggregate, Aggregate::Max(_)) }]
        }
        Aggregate::Min(value) | Aggregate::Max(value) => {
            let (value, largest) = (&value.clone().ordered(), matches!(aggregate, Aggregate::Max(_)));
            let needs_count = query.can_be_empty(value, facts) && !Extreme::new(value.bounds_in(facts), largest).is_beyond;
            let mut states = vec![];
            states.extend(needs_count.then(|| State::count(value, facts)));
            states.push(State::Extreme { value: value.clone(), largest });
            states
        }
        Aggregate::Spread { of, kind: Spread::Skewness | Spread::Kurtosis { .. } } => vec![State::distances(Distances::Powers, slice::from_ref(of))],
        Aggregate::Spread { of, kind: Spread::Variance { .. } } => match Centered::of(of, facts) {
            Some(Centered { value, square }) => {
                let sums = [value, square].into_iter().filter_map(|value| Sum::of(&value, facts).state(facts));
                [State::count(of, facts)].into_iter().chain(sums).collect()
            }
            None => vec![State::distances(Distances::Squares, slice::from_ref(of))],
        },
        Aggregate::Pairs { of, .. } => vec![State::distances(Distances::Pairs, &of[..])],
        Aggregate::ApproximateCount { of, precision: Precision::InFrame } => vec![State::Different(of.clone().ordered())],
        Aggregate::ApproximateCount { of, .. } => vec![State::Sketch(of.clone().ordered())],
        Aggregate::Product(of) => vec![State::count(of, facts), State::Product(of.clone())],
        Aggregate::Bits { of, is_xor } => {
            let count = query.can_be_empty(of, facts).then(|| State::count(of, facts));
            count.into_iter().chain([State::Bits { value: of.clone(), is_xor: *is_xor }]).collect()
        }
        Aggregate::Concat(of) => vec![State::Texts { value: of.text.clone(), separator: of.separator.clone() }],
        Aggregate::Best(best) => vec![State::Best(BestOf::new(best, facts))],
        Aggregate::Ranked { of, rank, precision: Precision::Sketched | Precision::InFrame } => vec![State::Sample { of: of.clone().ordered(), ranks: vec![*rank] }],
        Aggregate::Ranked { .. } | Aggregate::OfCounts { .. } | Aggregate::Distinct(_) => unreachable!("these have become aggregates of values that are different already"),
    }
}

/// Something that's null for the same rows, so that `x` and `x - 5` share a count.
fn without_constants(expr: &Expr) -> &Expr {
    match &expr.kind {
        ExprKind::Cast(value) => without_constants(value),
        ExprKind::Arithmetic { op: Arithmetic::Add | Arithmetic::Subtract | Arithmetic::Multiply, left, right } => match (&left.kind, &right.kind) {
            (_, ExprKind::Constant(_)) => without_constants(left),
            (ExprKind::Constant(_), _) => without_constants(right),
            _ => expr,
        },
        _ => expr,
    }
}

/// Whole numbers whose squares can be added up exactly. If they are large, a constant is subtracted first, so that they are around 0.
pub struct Centered {
    pub value: Expr,
    pub square: Expr,
}

impl Centered {
    /// `None` for floats, and if the squares could be too large. For decimals, this is about the numbers without the point.
    pub fn of(expr: &Expr, facts: &Facts) -> Option<Centered> {
        // Then the sums of less than 2^32 squares fit in 94 bits, and still do after multiplying them with the count.
        const LARGEST: i64 = 1 << 31;
        if expr.ty.is_float() || !has_few_rows(facts) {
            return None;
        }
        let Bounds { min, max, .. } = expr.bounds_in(facts);
        let is_small = |by: i64| min as i128 - by as i128 >= -LARGEST as i128 && max as i128 - by as i128 <= LARGEST as i128;
        let middle = ((min as i128 + max as i128) >> 1) as i64;
        let by = [0, middle].into_iter().find(|by| is_small(*by))?;
        let mut value = expr.clone().cast(Type::Int64);
        if by != 0 {
            value = Expr::arithmetic(Arithmetic::Subtract, value, Expr::constant(by, Type::Int64), Type::Int64);
        }
        Some(Centered { square: Expr::arithmetic(Arithmetic::Multiply, value.clone(), value.clone(), Type::Int64), value })
    }
}

/// The largest offset of a [`Sum`]. Both halves of its product with the number of rows still fit in 64 bits.
const LARGEST_OFFSET: u128 = 1 << 63;

impl Sum {
    pub fn of(expr: &Expr, facts: &Facts) -> Sum {
        // Such as `sum(d - DATE '2024-01-01')`. An infinite date isn't just a large number.
        if expr.can_lose_infinity(&|number| facts.of(number)) {
            return Sum { value: expr.clone(), factor: 1, offset: 0 };
        }
        if !expr.can_fail(&|number| facts.of(number)) && let Some(sum) = Sum::linear(expr).filter(|sum| sum.fits(facts)) {
            return sum;
        }
        // Adding constants at the end is exact, so this can't fail anymore. With more rows, the product of the
        // count and the offset may not fit.
        let (value, offset) = if facts.most_rows < 1 << 31 { without_offset(expr) } else { (expr, 0) };
        if offset.unsigned_abs() <= LARGEST_OFFSET { Sum { value: value.clone(), factor: 1, offset } } else { Sum { value: expr.clone(), factor: 1, offset: 0 } }
    }

    /// Takes out everything that is done with constants. `None` if they are too large.
    fn linear(expr: &Expr) -> Option<Sum> {
        let combined = |inner: &Expr, op: Arithmetic, constant: i64| {
            let Sum { value, factor, offset } = Sum::linear(inner)?;
            let factor = if op == Arithmetic::Multiply { factor.checked_mul(constant)? } else { factor };
            Some(Sum { value, factor, offset: Some(op.apply_to_large(offset, constant as i128)).filter(|offset| offset.unsigned_abs() <= LARGEST_OFFSET)? })
        };
        match &expr.kind {
            ExprKind::Cast(inner) => Sum::linear(inner),
            ExprKind::Arithmetic { op: op @ (Arithmetic::Add | Arithmetic::Subtract | Arithmetic::Multiply), left, right } => match (op, &left.kind, &right.kind) {
                (_, _, ExprKind::Constant(constant)) => combined(left, *op, *constant),
                (Arithmetic::Add | Arithmetic::Multiply, ExprKind::Constant(constant), _) => combined(right, *op, *constant),
                (Arithmetic::Subtract, ExprKind::Constant(constant), _) => {
                    let Sum { value, factor, offset } = Sum::linear(right)?;
                    Some(Sum { value, factor: factor.checked_neg()?, offset: Some(*constant as i128 - offset).filter(|offset| offset.unsigned_abs() <= LARGEST_OFFSET)? })
                }
                _ => Some(Sum { value: expr.clone(), factor: 1, offset: 0 }),
            },
            ExprKind::Constant(constant) => Some(Sum { value: expr.clone(), factor: 0, offset: *constant as i128 }),
            _ => Some(Sum { value: expr.clone(), factor: 1, offset: 0 }),
        }
    }

    /// All values that the result can have, also for only some of the rows. Unlike the expression itself, it can be
    /// beyond what the type's limits allow for each row, because the offset is only added at the end.
    pub fn bounds(&self, facts: &Facts) -> Exact {
        let Bounds { min, max, .. } = self.value.bounds_in(facts);
        let ends = [min, max].map(|value| (value as i128 * self.factor as i128 + self.offset) * facts.most_rows as i128);
        Exact { min: ends[0].min(ends[1]).min(0), max: ends[0].max(ends[1]).max(0) }
    }

    /// Whether 64 bits are enough for all sums and products, which the statistics have to prove.
    pub fn fits(&self, facts: &Facts) -> bool {
        let rows = Bounds::new(0, facts.most_rows as i64);
        let times = |a: Bounds, b: Bounds| Some(Arithmetic::Multiply.range(a, b)).filter(|exact| exact.fits(Bounds::ANY)).map(|exact| exact.within(Bounds::ANY));
        let sum = times(self.value.bounds_in(facts), rows).and_then(|sum| times(sum, Bounds::constant(self.factor)));
        let offsets = i64::try_from(self.offset).ok().and_then(|offset| times(rows, Bounds::constant(offset)));
        sum.zip(offsets).is_some_and(|(sum, offsets)| Arithmetic::Add.range(sum, offsets).fits(Bounds::ANY))
    }

    /// The state with the sum of `value`, if it's needed.
    pub fn state(&self, facts: &Facts) -> Option<State> {
        let fits = self.value.sum_in(facts).fits(Bounds::ANY);
        (self.factor != 0).then(|| if fits { State::Sum(self.value.clone()) } else { State::Halves(self.value.clone()) })
    }
}

/// Splits off the constants that are added or subtracted last.
fn without_offset(expr: &Expr) -> (&Expr, i128) {
    let ExprKind::Arithmetic { op, left, right } = &expr.kind else { return (expr, 0) };
    let (inner, constant) = match (op, &left.kind, &right.kind) {
        (Arithmetic::Add, _, ExprKind::Constant(constant)) => (left, *constant as i128),
        (Arithmetic::Add, ExprKind::Constant(constant), _) => (right, *constant as i128),
        (Arithmetic::Subtract, _, ExprKind::Constant(constant)) => (left, -(*constant as i128)),
        _ => return (expr, 0),
    };
    let (value, offset) = without_offset(inner);
    (value, offset + constant)
}
