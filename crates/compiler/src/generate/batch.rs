//! Loops over a batch.
//!
//! Each step handles 8 rows, in two groups of 4. A mask with one 32-bit lane per row says which
//! rows are active. What a value looks like in registers is only decided here, while generating.

use super::{
    Failures, GroupState, Parameters, ROWS_PER_STEP, address, calendar, column_pointers,
    lanes::{Active, Calculator, Known, Lanes},
    offsets, pack,
};
use crate::{Bounds, Check, ColumnType, Loop, Pipeline, Step, Value, hash, GroupHashing};
use backend::{BitRange, Builder, Cond, D, D2, Label, P, Q, S4, Val, Var, X};
use std::{
    array::from_fn,
    collections::{BTreeMap, BTreeSet, HashMap},
    mem::offset_of,
};

const GROUPS: usize = 2;

/// How many registers running results get together, if they are split into parts.
const PARTS: usize = 16;

/// Four rows of a value that may be null.
#[derive(Clone, Copy)]
pub struct Group {
    pub lanes: Lanes,
    /// Where it isn't null, or `None` if it never is.
    pub valid: Active,
}

struct Column {
    values: Var<P>,
    valid: Option<Var<P>>,
    ty: ColumnType,
}

/// A running result, and the slots that it's merged into at the end. It's split into several parts if there
/// are enough registers.
enum Total {
    /// The number of rows, in 32-bit lanes.
    Count { parts: Vec<Var<S4>>, slots: Vec<usize> },
    Sum { parts: Vec<Var<D2>>, slot: usize },
    FloatSum { parts: Vec<Var<D2>>, slot: usize },
    FloatProduct { parts: Vec<Var<D2>>, slot: usize },
    Bits { parts: Vec<Var<D2>>, slot: usize, is_xor: bool },
    Extreme { best: Best, slot: usize, start: i64, largest: bool },
}

/// The largest or smallest value so far, for each lane.
#[derive(Clone)]
enum Best {
    Narrow(Vec<Var<S4>>),
    Wide(Vec<Var<D2>>),
}

/// The rows that a count is about: those where none of these values is null.
type Counted = BTreeSet<Value>;

/// Where the active rows are appended to.
struct Buffer {
    hashes: Option<Var<P>>,
    /// Unless there is no filter. Then all rows are active.
    rows: Option<BufferedRows>,
    /// How many rows passed the filter, if some of them aren't buffered because others are better.
    passed: Option<Var<S4>>,
}

struct BufferedRows {
    out: Var<P>,
    /// How many bytes have been appended.
    end: Var<X>,
    /// The numbers of the current rows.
    current: [Var<S4>; GROUPS],
}

struct Generator<'a> {
    body: &'a Loop,
    f: &'a mut Builder,
    known: Known,
    /// The ones that this loop reads, by number.
    columns: BTreeMap<usize, Column>,
    totals: Vec<Total>,
    buffer: Option<Buffer>,
    /// The first word of the largest row that's good enough, in all lanes.
    bound: Option<Var<D2>>,
    /// What was in some slots before, in both lanes.
    slots: BTreeMap<usize, Var<D2>>,
    /// See [`Calculator::zeros`].
    zeros: Option<Var<S4>>,
    /// Of texts that can't be converted: one address in each lane, or 0.
    errors: Option<Var<D2>>,
    few_pass: bool,
}

pub fn generate(f: &mut Builder, pipeline: &Pipeline, body: &Loop, nulls: bool, few_pass: bool, parameters: Parameters, failures: Failures) {
    let mut columns = BTreeMap::new();
    for step in &body.steps {
        if let Step::Column { column: number, .. } = *step {
            let column = &pipeline.columns[number];
            let (values, valid) = column_pointers(f, parameters.input, number, column, nulls);
            columns.insert(number, Column { values, valid, ty: column.ty });
        }
    }
    let mut g = Generator { body, f, known: Known::default(), columns, totals: vec![], buffer: None, bound: None, slots: BTreeMap::new(), zeros: None, errors: None, few_pass };
    if body.steps.iter().any(|s| matches!(s, Step::Buffer { .. })) {
        g.start_buffer(parameters.state);
    } else {
        g.start_totals();
    }
    for step in &body.steps {
        if let Step::Slot { slot, .. } = *step {
            let (state, offset) = address(g.f, parameters.state, slot * 8);
            let before = g.f.ldr_x(state, offset);
            let before = g.f.dup_2d(before);
            g.slots.insert(slot, g.f.variable(before));
        }
    }
    if body.steps.iter().any(|s| matches!(s, Step::KeepBest { .. })) {
        let bound = g.f.ldr_p(parameters.state, offset_of!(GroupState, bound));
        let bound = g.f.ldr_x(bound, 0);
        let bound = g.f.dup_2d(bound);
        g.bound = Some(g.f.variable(bound));
    }
    if body.steps.iter().any(|s| matches!(s, Step::Arithmetic { op, check: Some(_), .. } if op.divides())) {
        let zero = g.f.constant([0; 4]);
        g.zeros = Some(g.f.variable(zero));
    }
    if body.steps.iter().any(|s| matches!(s, Step::Parsed { .. })) {
        let none = g.f.constant([0; 2]);
        g.errors = Some(g.f.variable(none));
    }
    let can_fail = body.steps.iter().any(|s| s.can_fail());
    if can_fail {
        g.f.clear_saturated();
    }
    g.run(parameters.rows);
    if can_fail {
        let failed = g.f.saturated();
        g.f.branch_not_zero(failed, failures.range);
    }
    if let Some(zeros) = g.zeros {
        let any = g.f.uaddlv_4s(zeros);
        let any = g.f.fmov_x_d(any);
        g.f.branch_not_zero(any, failures.zero);
    }
    if let (Some(errors), Some((label, error))) = (g.errors, failures.text) {
        let (first, second, none) = (g.f.fmov_x_d(errors.fixed().cast()), g.f.umov_x_high(errors), g.f.constant::<X>(0));
        let any = g.f.select_x(first, Cond::Ne, none, first, second);
        g.f.set(error, any);
        g.f.branch_not_zero(error, label);
    }
    g.add_totals(parameters.state);
    g.finish_buffer(parameters);
}

pub fn constants() -> std::ops::Range<usize> {
    let range = MOVE_TO_FRONT.as_ptr_range();
    range.start as usize..range.end as usize
}

/// For each combination of 4 active lanes, how to move them to the front.
static MOVE_TO_FRONT: [[u8; 16]; 16] = {
    let mut table = [[0; 16]; 16];
    let mut active = 0;
    while active < 16 {
        let (mut from, mut to) = (0, 0);
        while from < 16 {
            if active >> (from / 4) & 1 == 1 {
                table[active][to] = from as u8;
                to += 1;
            }
            from += 1;
        }
        active += 1;
    }
    table
};

/// The bytes that move the active lanes to the front, for [`Builder::tbl_16b`], and how many of these lanes there are.
pub fn active_lanes(f: &mut Builder, active: Val<S4>) -> (Val<Q>, Val<X>) {
    // Adds up which ones are active in the low 4 bits, and how many above.
    let numbers = f.constant::<S4>([16 + 1, 16 + 2, 16 + 4, 16 + 8]);
    let numbers = f.and(active, numbers);
    let sum = f.uaddlv_4s(numbers);
    let sum = f.fmov_x_d(sum);
    let lanes = f.and_x_imm(sum, backend::Mask(BitRange { start: 0, len: 4 }));
    let count = f.lsr_x(sum, 4);
    let table = f.constant::<P>(MOVE_TO_FRONT.as_ptr() as u64);
    (f.ldr_q_at(table, lanes), count)
}

fn is_filter(step: &Step) -> bool {
    matches!(step, Step::Keep(_) | Step::KeepBest { .. })
}

impl Generator<'_> {
    fn calculator(&mut self) -> Calculator<'_> {
        Calculator { f: self.f, known: &mut self.known, zeros: self.zeros }
    }

    fn bounds(&self, value: Value) -> Bounds {
        self.body.bounds[value.0]
    }

    fn start_buffer(&mut self, state: Var<P>) {
        let f = &mut *self.f;
        let pointer = |f: &mut Builder, field| {
            let pointer = f.ldr_p(state, field);
            f.variable(pointer)
        };
        let has_hashes = self.body.steps.iter().any(|s| matches!(s, Step::Buffer { hash: Some(_) }));
        let hashes = has_hashes.then(|| pointer(f, offset_of!(GroupState, hashes)));
        let filtered = self.body.steps.iter().any(is_filter);
        let rows = filtered.then(|| {
            let out = pointer(f, offset_of!(GroupState, rows));
            let end = f.mov_x_imm(0);
            let end = f.variable(end);
            let current = from_fn(|group| {
                let first = f.constant(from_fn(|i| (group * 4 + i) as u32));
                f.variable(first)
            });
            BufferedRows { out, end, current }
        });
        let is_keep = |step: &Step| matches!(step, Step::Keep(_));
        let keeps_best = self.body.steps.iter().any(|s| matches!(s, Step::KeepBest { .. }));
        let passed = (keeps_best && self.body.steps.iter().any(is_keep)).then(|| {
            let zero = f.constant([0; 4]);
            f.variable(zero)
        });
        self.buffer = Some(Buffer { hashes, rows, passed });
    }

    fn finish_buffer(&mut self, parameters: Parameters) {
        let Some(Buffer { rows, passed, .. }) = &self.buffer else { return };
        let f = &mut *self.f;
        let buffered = rows.as_ref().map_or(parameters.rows.fixed(), |rows| f.lsr_x(rows.end, 2));
        let passed = passed.map_or(buffered, |passed| {
            let sum = f.uaddlv_4s(passed);
            f.fmov_x_d(sum)
        });
        f.str_x(buffered, parameters.state, offset_of!(GroupState, buffered));
        f.str_x(passed, parameters.state, offset_of!(GroupState, passed));
    }

    fn start_totals(&mut self) {
        let mut counts: Vec<(Counted, Vec<usize>)> = vec![];
        for step in &self.body.steps {
            // Values that can't be null here are counted together with the rows.
            let (counted, slot) = match step {
                Step::CountRows { slot } => (Counted::new(), *slot),
                Step::CountValues { values, slot } => (self.counted(values), *slot),
                _ => continue,
            };
            match counts.iter_mut().find(|(c, _)| *c == counted) {
                Some((_, slots)) => slots.push(slot),
                None => counts.push((counted, vec![slot])),
            }
        }
        // For each result, how many vectors are added to it per step. With as many parts, none of them has to
        // wait for another one.
        let useful = |step: &Step| match step {
            Step::Sum { .. } | Step::SumLow { .. } | Step::SumHigh { .. } | Step::CombineBits { .. } => GROUPS,
            Step::Extreme { value, .. } => if self.bounds(*value).is_narrow() { GROUPS } else { 2 * GROUPS },
            // Each addition waits for the one before it for several cycles.
            Step::SumFloats { .. } | Step::MultiplyFloats { .. } => 2 * GROUPS,
            _ => 0,
        };
        let useful: Vec<usize> = self.body.steps.iter().map(useful).chain(counts.iter().map(|_| GROUPS)).collect();
        let fits = |most: usize| useful.iter().map(|parts| parts.min(&most)).sum::<usize>() <= PARTS;
        let most = [2 * GROUPS, GROUPS].into_iter().find(|most| fits(*most)).unwrap_or(1);
        let zero = self.f.constant::<D2>([0; 2]);
        for step in &self.body.steps {
            match *step {
                Step::Sum { slot, .. } | Step::SumLow { slot, .. } | Step::SumHigh { slot, .. } => {
                    let parts = (0..most.min(GROUPS)).map(|_| self.f.variable(zero)).collect();
                    self.totals.push(Total::Sum { parts, slot });
                }
                Step::SumFloats { slot, .. } => {
                    let parts = (0..most).map(|_| self.f.variable(zero)).collect();
                    self.totals.push(Total::FloatSum { parts, slot });
                }
                Step::MultiplyFloats { slot, .. } => {
                    let one = self.f.constant::<D2>([1f64.to_bits(); 2]);
                    let parts = (0..most).map(|_| self.f.variable(one)).collect();
                    self.totals.push(Total::FloatProduct { parts, slot });
                }
                Step::CombineBits { slot, is_xor, .. } => {
                    let parts = (0..most.min(GROUPS)).map(|_| self.f.variable(zero)).collect();
                    self.totals.push(Total::Bits { parts, slot, is_xor });
                }
                Step::Extreme { value, slot, start, largest } => {
                    let best = if self.bounds(value).is_narrow() {
                        let start = self.f.constant([start as u32; 4]);
                        Best::Narrow((0..most.min(GROUPS)).map(|_| self.f.variable(start)).collect())
                    } else {
                        let start = self.f.constant([start as u64; 2]);
                        Best::Wide((0..most).map(|_| self.f.variable(start)).collect())
                    };
                    self.totals.push(Total::Extreme { best, slot, start, largest });
                }
                _ => {}
            }
        }
        for (_, slots) in counts {
            let parts = (0..most.min(GROUPS)).map(|_| self.f.variable(zero.cast())).collect();
            self.totals.push(Total::Count { parts, slots });
        }
    }

    /// The values among these that can be null in this version of the code.
    fn counted(&self, values: &[Value]) -> Counted {
        let can_be_null = |value: &Value| {
            let column = self.body.steps.iter().find_map(|s| match s {
                Step::Column { out, column, .. } if out == value => Some(&self.columns[column]),
                _ => None,
            });
            self.bounds(*value).nullable && column.is_none_or(|column| column.valid.is_some())
        };
        values.iter().copied().filter(can_be_null).collect()
    }

    /// Generates the loop over all rows.
    fn run(&mut self, rows: Var<X>) {
        let left = self.f.get(rows);
        let left = self.f.variable(left);
        let (rest, done) = (self.f.label(), self.f.label());
        self.f.branch_x_imm(left, Cond::Lt, ROWS_PER_STEP, rest);

        let start = self.f.place_here();
        self.step([None; GROUPS]);
        for &Column { values, valid, ty } in self.columns.values() {
            let next = self.f.add_p_imm(values, ROWS_PER_STEP * ty.width());
            self.f.set(values, next);
            if let Some(valid) = valid {
                let next = self.f.add_p_imm(valid, 1);
                self.f.set(valid, next);
            }
        }
        if let Some(Buffer { rows: Some(rows), .. }) = &self.buffer {
            for current in rows.current {
                let step = self.f.constant([ROWS_PER_STEP as u32; 4]);
                let next = self.f.add_4s(current, step);
                self.f.set(current, next);
            }
        }
        let next = self.f.sub_x_imm(left, ROWS_PER_STEP);
        self.f.set(left, next);
        self.f.branch_x_imm(left, Cond::Ge, ROWS_PER_STEP, start);

        // The last step ignores the rows after the end.
        self.f.place(rest);
        self.f.branch_zero(left, done);
        let left = self.f.get(left);
        let left = self.f.dup_4s(left);
        let active = from_fn(|group| {
            let rows = self.f.constant::<S4>(from_fn(|i| (group * 4 + i) as u32));
            Some(self.f.cmgt_4s(left, rows))
        });
        self.step(active);
        self.f.place(done);
    }

    /// Generates the steps of the loop once.
    fn step(&mut self, mut active: [Active; GROUPS]) {
        self.known = Known::default();
        let end = self.f.label();
        let mut values: HashMap<Value, [Group; GROUPS]> = HashMap::new();
        for (number, step) in self.body.steps.iter().enumerate() {
            let (out, groups) = match step {
                Step::Column { out, column, rest } => {
                    let nullable = self.bounds(*out).nullable;
                    (out, self.column(*column, *rest).map(|group| Group { valid: group.valid.filter(|_| nullable), ..group }))
                }
                Step::Constant { out, value, .. } => (out, [Group { lanes: Lanes::Constant(*value), valid: None }; GROUPS]),
                Step::Text { out, text, rest } => {
                    let text = text.text();
                    (out, [Group { lanes: Lanes::Constant(if *rest { text.rest } else { text.first } as i64), valid: None }; GROUPS])
                }
                Step::Null { out } => {
                    let none = self.f.constant([0; 4]);
                    (out, [Group { lanes: Lanes::Constant(0), valid: Some(none) }; GROUPS])
                }
                Step::Select { out, condition, then, otherwise } => {
                    let is_narrow = self.bounds(*out).is_narrow();
                    let groups = from_fn(|g| {
                        let mask = self.calculator().mask(values[condition][g].lanes);
                        let sides = [values[then][g], values[otherwise][g]];
                        let lanes = self.calculator().select(mask, sides.map(|side| side.lanes), is_narrow);
                        let valid = (sides.iter().any(|side| side.valid.is_some())).then(|| {
                            let all = self.f.constant::<S4>([u32::MAX; 4]);
                            let [then, otherwise] = sides.map(|side| side.valid.unwrap_or(all));
                            self.f.select(mask, then, otherwise)
                        });
                        Group { lanes, valid }
                    });
                    (out, groups)
                }
                Step::Assume { out, value } => {
                    let nullable = self.bounds(*out).nullable;
                    (out, values[value].map(|group| Group { valid: group.valid.filter(|_| nullable), ..group }))
                }
                Step::Arithmetic { out, op, left, right, check } => {
                    let bounds = [self.bounds(*left), self.bounds(*right)];
                    let groups = from_fn(|g| {
                        let (left, right) = (values[left][g], values[right][g]);
                        let valid = self.calculator().both(left.valid, right.valid);
                        let matters = self.matters(check.as_ref(), active[g], valid, &values, g);
                        Group { lanes: self.calculator().arithmetic(*op, [left.lanes, right.lanes], bounds, *check, matters), valid }
                    });
                    (out, groups)
                }
                Step::Limit { out, value, check } => {
                    let exact = self.bounds(*value).into();
                    let groups = from_fn(|g| {
                        let Group { lanes, valid } = values[value][g];
                        let matters = self.matters(Some(check), active[g], valid, &values, g);
                        Group { lanes: self.calculator().limit(lanes, exact, *check, matters), valid }
                    });
                    (out, groups)
                }
                Step::FloatArithmetic { out, op, left, right, ty } => {
                    let groups = from_fn(|g| {
                        let (left, right) = (values[left][g], values[right][g]);
                        let lanes = self.calculator().float_arithmetic(*op, [left.lanes, right.lanes], *ty);
                        Group { lanes, valid: self.calculator().both(left.valid, right.valid) }
                    });
                    (out, groups)
                }
                Step::CountBits { out, value } => (out, values[value].map(|group| Group { lanes: self.calculator().count_bits(group.lanes), ..group })),
                Step::Random { out, value, key } => (out, values[value].map(|group| Group { lanes: self.calculator().random_bits(group.lanes, *key), ..group })),
                Step::Abs { out, value } => {
                    // The smallest number with 32 bits needs more of them without its sign.
                    let is_narrow = self.bounds(*value).is_narrow() && self.bounds(*out).is_narrow();
                    (out, values[value].map(|group| Group { lanes: self.calculator().abs(group.lanes, is_narrow), ..group }))
                }
                Step::OfFloat { out, function, value, ty } => {
                    (out, values[value].map(|group| Group { lanes: self.calculator().of_float(*function, group.lanes, *ty), ..group }))
                }
                Step::Convert { out, value, from, to, when } => {
                    let is_narrow = self.bounds(*value).is_narrow();
                    let groups = from_fn(|g| {
                        let Group { lanes, valid } = values[value][g];
                        let mut calculator = self.calculator();
                        let matters = calculator.both(active[g], valid);
                        let when = when.map(|when| calculator.mask(values[&when][g].lanes));
                        let matters = calculator.both(matters, when);
                        Group { lanes: calculator.convert(lanes, is_narrow, *from, *to, matters), valid }
                    });
                    (out, groups)
                }
                Step::Parsed { out, value, error, when } => {
                    let is_narrow = self.bounds(*out).is_narrow();
                    let errors = self.errors.expect("something is converted");
                    let groups = from_fn(|g| {
                        let Group { lanes, valid } = values[value][g];
                        let mut calculator = self.calculator();
                        let error = values[error][g];
                        let matters = calculator.both(active[g], error.valid);
                        let when = when.map(|when| calculator.mask(values[&when][g].lanes));
                        let matters = calculator.both(matters, when);
                        let here = calculator.wide(error.lanes);
                        for here in calculator.wide_or_zero(here, matters) {
                            let is_error = calculator.f.cmtst_2d(here, here);
                            let any = calculator.f.select(is_error, here, errors.fixed());
                            calculator.f.set(errors, any);
                        }
                        Group { lanes: if is_narrow { Lanes::Narrow(calculator.narrow(lanes)) } else { lanes }, valid }
                    });
                    (out, groups)
                }
                Step::OfDate { out, function, value } => {
                    let bounds = self.bounds(*value);
                    let groups = values[value].map(|group| {
                        let lanes = calendar::of_dates(&mut self.calculator(), *function, group.lanes, bounds);
                        Group { lanes: Lanes::Narrow(lanes), ..group }
                    });
                    (out, groups)
                }
                Step::CompareFloats { out, op, left, right, ty, right_can_be_nan } => {
                    let groups = from_fn(|g| {
                        let (left, right) = (values[left][g], values[right][g]);
                        let mask = self.calculator().compare_floats(*op, [left.lanes, right.lanes], *ty, *right_can_be_nan);
                        Group { lanes: Lanes::Mask(mask), valid: self.calculator().both(left.valid, right.valid) }
                    });
                    (out, groups)
                }
                Step::Compare { out, op, left, right } => {
                    let narrow = self.bounds(*left).is_narrow() && self.bounds(*right).is_narrow();
                    let groups = from_fn(|g| {
                        let (left, right) = (values[left][g], values[right][g]);
                        Group {
                            lanes: Lanes::Mask(self.calculator().compare(*op, [left.lanes, right.lanes], narrow)),
                            valid: self.calculator().both(left.valid, right.valid),
                        }
                    });
                    (out, groups)
                }
                Step::OneOf { out, value, of } => {
                    let bounds = self.bounds(*value);
                    let groups = values[value].map(|group| Group { lanes: Lanes::Mask(of.lanes(&mut self.calculator(), group.lanes, bounds)), ..group });
                    (out, groups)
                }
                Step::Lookup { out, value, of } => {
                    let bounds = self.bounds(*value);
                    let groups = values[value].map(|group| {
                        let lanes = of.lanes(&mut self.calculator(), group.lanes, group.valid, bounds);
                        Group { lanes: Lanes::Wide(lanes), valid: group.valid.filter(|_| !of.has_others()) }
                    });
                    (out, groups)
                }
                Step::ZoneOffset { out, value, of } => {
                    let groups = values[value].map(|group| Group { lanes: Lanes::Wide(offsets::lanes(&mut self.calculator(), of, group.lanes)), ..group });
                    (out, groups)
                }
                Step::And { out, left, right } => (out, from_fn(|g| self.and_or(values[left][g], values[right][g], false))),
                Step::Or { out, left, right } => (out, from_fn(|g| self.and_or(values[left][g], values[right][g], true))),
                Step::Not { out, value } => (out, values[value].map(|group| Group { lanes: self.not(group.lanes), ..group })),
                Step::Present { out, value } => {
                    (out, values[value].map(|group| Group { lanes: group.valid.map_or(Lanes::Constant(1), Lanes::Mask), valid: None }))
                }
                Step::OrZero { out, value } => {
                    let groups = values[value].map(|group| {
                        let mask = self.calculator().mask(group.lanes);
                        Group { lanes: Lanes::Mask(self.calculator().or_zero(mask, group.valid)), valid: None }
                    });
                    (out, groups)
                }
                Step::Hash { out, of, hashing } => {
                    let groups = from_fn(|g| {
                        let of: Vec<_> = of.iter().map(|(value, ty)| (values[value][g], *ty)).collect();
                        let hash = self.hash(&of, *hashing);
                        // If it's a number that somebody calculates with, it has no sign.
                        let is_number = self.bounds(*out) == Bounds::new(0, u32::MAX as i64);
                        Group { lanes: if is_number { Lanes::Wide([self.f.uxtl_2d(hash), self.f.uxtl2_2d(hash)]) } else { Lanes::Narrow(hash) }, valid: None }
                    });
                    (out, groups)
                }
                Step::Keep(value) => {
                    for (g, group) in values[value].into_iter().enumerate() {
                        let mut calculator = self.calculator();
                        let passes = calculator.mask(group.lanes);
                        active[g] = calculator.both(active[g], Some(passes));
                    }
                    self.leave_early(number, active, end);
                    continue;
                }
                Step::CountRows { slot } => {
                    self.count(active, *slot);
                    continue;
                }
                Step::CountValues { values: counted, slot } => {
                    let counted = from_fn(|g| {
                        counted.iter().fold(active[g], |active, value| self.calculator().both(active, values[value][g].valid))
                    });
                    self.count(counted, *slot);
                    continue;
                }
                Step::Sum { value, slot } | Step::SumLow { value, slot } | Step::SumHigh { value, slot } => {
                    for (g, group) in values[value].into_iter().enumerate() {
                        let active = self.calculator().both(active[g], group.valid);
                        match step {
                            Step::Sum { .. } => self.sum(g, group.lanes, self.bounds(*value).is_narrow(), active, *slot),
                            _ => self.sum_halves(g, group.lanes, active, *slot, matches!(step, Step::SumHigh { .. })),
                        }
                    }
                    continue;
                }
                Step::SumFloats { value, slot } => {
                    for (g, group) in values[value].into_iter().enumerate() {
                        let active = self.calculator().both(active[g], group.valid);
                        self.sum_floats(g, group.lanes, active, *slot);
                    }
                    continue;
                }
                Step::MultiplyFloats { value, slot } | Step::CombineBits { value, slot, .. } => {
                    for (g, group) in values[value].into_iter().enumerate() {
                        let active = self.calculator().both(active[g], group.valid);
                        self.combine(g, group.lanes, active, *slot);
                    }
                    continue;
                }
                Step::Slot { out, slot } => {
                    let lanes = Lanes::Wide([self.slots[slot].fixed(); 2]);
                    (out, [Group { lanes, valid: None }; GROUPS])
                }
                Step::Extreme { value, slot, .. } => {
                    for (g, group) in values[value].into_iter().enumerate() {
                        let active = self.calculator().both(active[g], group.valid);
                        self.extreme(g, group.lanes, active, *slot);
                    }
                    continue;
                }
                Step::Buffer { hash } => {
                    let hashes = hash.map(|hash| values[&hash].map(|group| self.calculator().narrow(group.lanes)));
                    self.append(hashes, active);
                    continue;
                }
                Step::FloatOrder { out, value, ty } => {
                    (out, values[value].map(|group| Group { lanes: pack::float_order_lanes(&mut self.calculator(), group.lanes, *ty), ..group }))
                }
                Step::FromFloatOrder { out, value, ty } => {
                    (out, values[value].map(|group| Group { lanes: pack::from_float_order_lanes(&mut self.calculator(), group.lanes, *ty), ..group }))
                }
                Step::Pack { out, word, of } => {
                    let groups = from_fn(|g| {
                        let of: Vec<_> = of.iter().map(|(value, piece)| (values[value][g], *piece)).collect();
                        Group { lanes: pack::pack_lanes(&mut self.calculator(), *word, &of), valid: None }
                    });
                    (out, groups)
                }
                Step::KeepBest { words, .. } => {
                    if let Some(passed) = self.buffer.as_ref().and_then(|buffer| buffer.passed) {
                        for active in active.into_iter().flatten() {
                            // Active lanes are -1.
                            let next = self.f.sub_4s(passed, active);
                            self.f.set(passed, next);
                        }
                    }
                    let bound = self.bound.unwrap();
                    active = from_fn(|g| {
                        let within = pack::lanes_within(self.f, values[&words[0]][g].lanes, bound);
                        self.calculator().both(active[g], Some(within))
                    });
                    self.leave_early(number, active, end);
                    continue;
                }
                _ => unreachable!("`{step}` is only for single rows"),
            };
            values.insert(*out, groups);
        }
        self.f.place(end);
    }

    /// Jumps away if no row is active after this step, which is a filter. Only after the first filter, because
    /// it can save the most work, and after the last one, because then it's certain that few rows are left. In
    /// between, the CPU would often guess wrong.
    fn leave_early(&mut self, step: usize, active: [Active; GROUPS], to: Label) {
        let steps = &self.body.steps;
        if !self.few_pass || ![steps.iter().position(is_filter), steps.iter().rposition(is_filter)].contains(&Some(step)) {
            return;
        }
        let [first, second] = active.map(|active| active.expect("there was a filter"));
        let any: Val<S4> = self.f.orr(first, second);
        // The sum of both halves is only 0 if they are.
        let any = self.f.addp_d(any.cast());
        let any = self.f.fmov_x_d(any);
        self.f.branch_zero(any, to);
    }

    /// The rows in which a check may fail.
    fn matters(&mut self, check: Option<&Check>, active: Active, valid: Active, values: &HashMap<Value, [Group; GROUPS]>, group: usize) -> Active {
        let check = check?;
        let mut calculator = self.calculator();
        let matters = calculator.both(active, valid);
        let when = check.when.map(|when| calculator.mask(values[&when][group].lanes));
        calculator.both(matters, when)
    }

    fn column(&mut self, column: usize, rest: bool) -> [Group; GROUPS] {
        let Column { values, valid, ty } = self.columns[&column];
        let f = &mut *self.f;
        let valid = valid.map(|valid| f.ld1r_16b(valid));
        let lanes = match ty {
            ColumnType::Int32 => {
                let (a, b) = f.ldp_q(values, 0);
                [Lanes::Narrow(a.cast()), Lanes::Narrow(b.cast())]
            }
            ColumnType::Int64 => from_fn(|g| {
                let (a, b) = f.ldp_q(values, g * 32);
                Lanes::Wide([a.cast(), b.cast()])
            }),
            ColumnType::Text => from_fn(|g| Lanes::Wide(from_fn(|i| {
                let (a, b) = f.ldp_q(values, g * 64 + i * 32);
                if rest { f.uzp2_2d(a.cast(), b.cast()) } else { f.uzp1_2d(a.cast(), b.cast()) }
            }))),
        };
        from_fn(|g| Group {
            lanes: lanes[g],
            valid: valid.map(|bits| {
                let rows = f.constant::<S4>(from_fn(|i| 1 << (g * 4 + i)));
                f.cmtst_4s(bits.cast(), rows)
            }),
        })
    }

    /// `decides` is what makes the result certain if either side has it: true for `OR`, and false for `AND`.
    fn and_or(&mut self, left: Group, right: Group, decides: bool) -> Group {
        let sides = [left, right].map(|side| self.calculator().mask(side.lanes));
        let f = &mut *self.f;
        let lanes = Lanes::Mask(if decides { f.orr(sides[0], sides[1]) } else { f.and(sides[0], sides[1]) });
        if left.valid.is_none() && right.valid.is_none() {
            return Group { lanes, valid: None };
        }
        let all = f.constant::<S4>([u32::MAX; 4]);
        let valid = [left, right].map(|side| side.valid.unwrap_or(all));
        let both: Val<S4> = f.and(valid[0], valid[1]);
        let certain = [0, 1].map(|i| if decides { f.and(valid[i], sides[i]) } else { f.bic_q(valid[i], sides[i]).cast() });
        let valid = certain.into_iter().fold(both, |all, side| f.orr(all, side));
        Group { lanes, valid: Some(valid) }
    }

    fn not(&mut self, lanes: Lanes) -> Lanes {
        let mask = self.calculator().mask(lanes);
        Lanes::Mask(self.f.not_q(mask).cast())
    }

    /// The same as [`hash::hash`].
    fn hash(&mut self, of: &[(Group, ColumnType)], GroupHashing { seed, mask }: GroupHashing) -> Val<S4> {
        let mut words = vec![];
        for (group, ty) in of {
            let mut calculator = self.calculator();
            let mut add = |calculator: &mut Calculator, lanes| words.push(calculator.or_zero(lanes, group.valid));
            if *ty == ColumnType::Int32 {
                let lanes = calculator.narrow(group.lanes);
                add(&mut calculator, lanes);
            } else {
                let [a, b] = calculator.wide(group.lanes);
                let halves = [calculator.f.uzp1_4s(a.cast(), b.cast()), calculator.f.uzp2_4s(a.cast(), b.cast())];
                halves.into_iter().for_each(|lanes| add(&mut calculator, lanes));
            }
        }
        let f = &mut *self.f;
        let multiplier = f.constant::<S4>([hash::MULTIPLIER; 4]);
        let mut mixed: Option<Val<S4>> = (seed != 0).then(|| f.constant::<S4>([seed; 4]));
        for word in words {
            let input = mixed.map_or(word, |mixed| f.eor(mixed, word));
            let product = f.mul_4s(input, multiplier);
            let high = f.ushr_4s(product, hash::SHIFT);
            mixed = Some(f.eor(product, high));
        }
        let last = f.constant::<S4>([hash::LAST_MULTIPLIER; 4]);
        let hash = f.mul_4s(mixed.expect("there is at least one key"), last);
        if mask == u32::MAX {
            return hash;
        }
        let mask = f.constant::<S4>([mask; 4]);
        f.and(hash, mask)
    }

    fn append(&mut self, hashes: Option<[Val<S4>; GROUPS]>, active: [Active; GROUPS]) {
        let f = &mut *self.f;
        let buffer = self.buffer.as_ref().unwrap();
        let hashes = hashes.zip(buffer.hashes);
        let Some(rows) = &buffer.rows else {
            let (hashes, to) = hashes.expect("without a filter, there's nothing else to buffer");
            f.stp_q(hashes[0], hashes[1], to, 0);
            let next = f.add_p_imm(to, ROWS_PER_STEP * 4);
            return f.set(to, next);
        };
        for (g, active) in active.into_iter().enumerate() {
            let (order, count) = active_lanes(f, active.expect("there is a filter"));
            if let Some((hashes, to)) = hashes {
                let hashes = f.tbl_16b(hashes[g].cast(), order.cast());
                f.str_q_byte(hashes, to, rows.end);
            }
            let numbers = rows.current[g].fixed();
            let numbers = f.tbl_16b(numbers.cast(), order.cast());
            f.str_q_byte(numbers, rows.out, rows.end);
            let end = f.add_x_lsl(rows.end, count, 2);
            f.set(rows.end, end);
        }
    }

    fn count(&mut self, active: [Active; GROUPS], slot: usize) {
        // The slot of a count that's combined with another one isn't the first, and is skipped.
        let parts = self.totals.iter().find_map(|t| match t {
            Total::Count { parts, slots } if slots[0] == slot => Some(parts.clone()),
            _ => None,
        });
        let Some(parts) = parts else { return };
        for (g, active) in active.into_iter().enumerate() {
            let active = active.unwrap_or_else(|| self.f.constant([u32::MAX; 4]));
            let part = parts[g % parts.len()];
            // Active lanes are -1.
            let next = self.f.sub_4s(part, active);
            self.f.set(part, next);
        }
    }

    /// The part of a sum that a group of rows is added to.
    fn part_of_sum(&self, group: usize, slot: usize) -> Var<D2> {
        let parts = self.totals.iter().find_map(|t| match t {
            Total::Sum { parts, slot: s } if *s == slot => Some(parts),
            _ => None,
        });
        let parts = parts.unwrap();
        parts[group % parts.len()]
    }

    fn sum(&mut self, group: usize, lanes: Lanes, narrow: bool, active: Active, slot: usize) {
        let sum = self.part_of_sum(group, slot);
        let mut calculator = self.calculator();
        let next = if narrow {
            let lanes = calculator.narrow(lanes);
            let lanes = calculator.or_zero(lanes, active);
            self.f.sadalp_2d(sum, lanes)
        } else {
            let lanes = calculator.wide(lanes);
            let [a, b] = calculator.wide_or_zero(lanes, active);
            let both = self.f.add_2d(a, b);
            self.f.add_2d(sum, both)
        };
        self.f.set(sum, next);
    }

    fn sum_floats(&mut self, group: usize, lanes: Lanes, active: Active, slot: usize) {
        let parts = self.totals.iter().find_map(|t| match t {
            Total::FloatSum { parts, slot: s } if *s == slot => Some(parts.clone()),
            _ => None,
        });
        let parts = parts.unwrap();
        let mut calculator = self.calculator();
        let lanes = calculator.wide(lanes);
        for (i, lanes) in calculator.wide_or_zero(lanes, active).into_iter().enumerate() {
            let part = parts[(group * 2 + i) % parts.len()];
            let next = self.f.fadd_2d(part, lanes);
            self.f.set(part, next);
        }
    }

    /// The same for products of floats, and for bits.
    fn combine(&mut self, group: usize, lanes: Lanes, active: Active, slot: usize) {
        let total = self.totals.iter().find_map(|t| match t {
            Total::FloatProduct { parts, slot: s } if *s == slot => Some((parts.clone(), None)),
            Total::Bits { parts, slot: s, is_xor } if *s == slot => Some((parts.clone(), Some(*is_xor))),
            _ => None,
        });
        let (parts, of_bits) = total.expect("there is one for each step");
        let mut calculator = self.calculator();
        let lanes = calculator.wide(lanes);
        let lanes = match (of_bits, active) {
            (Some(_), _) => calculator.wide_or_zero(lanes, active),
            (None, None) => lanes,
            (None, Some(active)) => {
                let masks = calculator.wide_mask(active);
                let one = calculator.f.constant::<D2>([1f64.to_bits(); 2]);
                from_fn(|i| calculator.f.select(masks[i], lanes[i], one))
            }
        };
        for (i, lanes) in lanes.into_iter().enumerate() {
            let part = parts[(group * 2 + i) % parts.len()];
            let next = combined(self.f, part.fixed(), lanes, of_bits);
            self.f.set(part, next);
        }
    }

    fn sum_halves(&mut self, group: usize, lanes: Lanes, active: Active, slot: usize, high: bool) {
        let sum = self.part_of_sum(group, slot);
        let mut calculator = self.calculator();
        let [a, b] = calculator.wide(lanes).map(|lanes| lanes.cast());
        let halves = if high { calculator.f.uzp2_4s(a, b) } else { calculator.f.uzp1_4s(a, b) };
        let halves = calculator.or_zero(halves, active);
        let next = if high { self.f.sadalp_2d(sum, halves) } else { self.f.uadalp_2d(sum, halves) };
        self.f.set(sum, next);
    }

    fn extreme(&mut self, group: usize, lanes: Lanes, active: Active, slot: usize) {
        let extreme = self.totals.iter().find_map(|t| match t {
            Total::Extreme { best, slot: s, largest, .. } if *s == slot => Some((best.clone(), *largest)),
            _ => None,
        });
        match extreme.unwrap() {
            (Best::Narrow(parts), largest) => {
                let part = parts[group % parts.len()];
                let mut lanes = self.calculator().narrow(lanes);
                if let Some(active) = active {
                    lanes = self.f.select(active, lanes, part);
                }
                let next = if largest { self.f.smax_4s(part, lanes) } else { self.f.smin_4s(part, lanes) };
                self.f.set(part, next);
            }
            (Best::Wide(parts), largest) => {
                let mut calculator = self.calculator();
                let lanes = calculator.wide(lanes);
                let active = active.map(|active| calculator.wide_mask(active));
                for (i, lanes) in lanes.into_iter().enumerate() {
                    let part = parts[(group * 2 + i) % parts.len()];
                    let mut better = if largest { self.f.cmgt_2d(lanes, part) } else { self.f.cmgt_2d(part, lanes) };
                    if let Some(active) = active {
                        better = self.f.and(better, active[i]);
                    }
                    let next = self.f.replace(part, better, lanes);
                    self.f.set(part, next);
                }
            }
        }
    }

    fn add_totals(&mut self, state: Var<P>) {
        for total in std::mem::take(&mut self.totals) {
            let f = &mut *self.f;
            let (sum, slots) = match total {
                Total::Count { parts, slots } => {
                    let first = f.get(parts[0]);
                    let all = parts[1..].iter().fold(first, |all, part| f.add_4s(all, *part));
                    (f.uaddlv_4s(all), slots)
                }
                Total::Sum { parts, slot } => {
                    let first = f.get(parts[0]);
                    let all = parts[1..].iter().fold(first, |all, part| f.add_2d(all, *part));
                    (f.addp_d(all), vec![slot])
                }
                Total::FloatSum { parts, slot } => {
                    let first = f.get(parts[0]);
                    let all = parts[1..].iter().fold(first, |all, part| f.fadd_2d(all, *part));
                    let sum = f.faddp_d(all);
                    let (state, offset) = address(f, state, slot * 8);
                    let before = f.ldr_d(state, offset);
                    let after = f.fadd_d(before, sum);
                    f.str_d(after, state, offset);
                    continue;
                }
                Total::FloatProduct { parts, slot } => {
                    let all = combined_parts(f, &parts, None);
                    let (state, offset) = address(f, state, slot * 8);
                    // See `Merge::MultiplyFloats`.
                    let (before, one) = (f.ldr_x(state, offset), f.constant::<X>(1f64.to_bits()));
                    let before = f.add_x(before, one);
                    let before = f.fmov_d_x(before).cast::<D2>();
                    let after = f.fmul_2d(before, all).cast::<D>();
                    let after = f.fmov_x_d(after);
                    let after = f.sub_x(after, one);
                    f.str_x(after, state, offset);
                    continue;
                }
                Total::Bits { parts, slot, is_xor } => {
                    let all = combined_parts(f, &parts, Some(is_xor)).cast::<D>();
                    let all = f.fmov_x_d(all);
                    let (state, offset) = address(f, state, slot * 8);
                    let before = f.ldr_x(state, offset);
                    let after = if is_xor { f.eor_x(before, all) } else { f.orr_x(before, all) };
                    f.str_x(after, state, offset);
                    continue;
                }
                Total::Extreme { best, slot, start, largest } => {
                    let best = best.finish(f, largest);
                    let start = f.constant::<X>(start as u64);
                    let distance = if largest { f.sub_x(best, start) } else { f.sub_x(start, best) };
                    let (state, offset) = address(f, state, slot * 8);
                    let before = f.ldr_x(state, offset);
                    let after = f.select_x(distance, Cond::Above, before, distance, before);
                    f.str_x(after, state, offset);
                    continue;
                }
            };
            let sum = f.fmov_x_d(sum);
            for slot in slots {
                let (state, offset) = address(f, state, slot * 8);
                let before = f.ldr_x(state, offset);
                let after = f.add_x(before, sum);
                f.str_x(after, state, offset);
            }
        }
    }
}

/// Multiplies floats, or combines numbers bit by bit if it says whether that's with an exclusive or.
fn combined(f: &mut Builder, a: Val<D2>, b: Val<D2>, of_bits: Option<bool>) -> Val<D2> {
    match of_bits {
        None => f.fmul_2d(a, b),
        Some(true) => f.eor(a, b),
        Some(false) => f.orr(a, b),
    }
}

/// The same for both lanes of all parts. The result is in the first lane.
fn combined_parts(f: &mut Builder, parts: &[Var<D2>], of_bits: Option<bool>) -> Val<D2> {
    let first = f.get(parts[0]);
    let all = parts[1..].iter().fold(first, |all, part| combined(f, all, part.fixed(), of_bits));
    let moved = f.ext_16b(all.cast(), all.cast(), 8);
    combined(f, all, moved.cast(), of_bits)
}

impl Best {
    /// The best of all lanes.
    fn finish(self, f: &mut Builder, largest: bool) -> Val<X> {
        let parts = match self {
            Best::Narrow(parts) => {
                let better = |f: &mut Builder, a: Val<S4>, b: Val<S4>| if largest { f.smax_4s(a, b) } else { f.smin_4s(a, b) };
                let first = f.get(parts[0]);
                let all = parts[1..].iter().fold(first, |all, part| better(f, all, part.fixed()));
                let moved = f.ext_16b(all.cast(), all.cast(), 8);
                let all = better(f, all, moved.cast());
                vec![f.sxtl_2d(all)]
            }
            Best::Wide(parts) => parts.into_iter().map(|part| part.fixed()).collect(),
        };
        let lanes: Vec<Val<X>> = parts.into_iter().flat_map(|part| [f.fmov_x_d(part.cast()), f.umov_x_high(part)]).collect();
        let better = if largest { Cond::Gt } else { Cond::Lt };
        lanes.into_iter().reduce(|a, b| f.select_x(a, better, b, a, b)).unwrap()
    }
}
