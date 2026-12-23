//! Loops that handle one row at a time, in general purpose registers.
//!
//! All numbers are extended to 64 bits, with their sign unless they don't have one.

use super::{GroupState, Parameters, column_pointers, pack};
use crate::{ColumnType, Comparison, Field, FieldType, Input, Layout, Loop, Pipeline, Step, Value, hash};
use backend::{BitRange, Builder, Cond, Label, Mask, P, Val, Var, X};
use std::{collections::{BTreeMap, HashMap}, mem::offset_of};

#[derive(Clone, Copy)]
pub struct Scalar {
    pub number: Val<X>,
    /// 1, or 0 if it's null. `None` if it never is.
    pub present: Option<Val<X>>,
}

struct Column {
    ty: ColumnType,
    values: Var<P>,
    valid: Option<Var<P>>,
}

/// Which row the loop is at.
enum Position {
    /// The number of a row in the batch, and where its hash is in the buffer, if it has one.
    Batch { row: Var<X>, index: Var<X>, hashes: Option<Var<P>> },
    Group(Var<P>),
    /// Where the pointer to the row is, and the row itself.
    Pointer { next: Var<P>, row: Var<P> },
}

struct Table {
    slots: Var<P>,
    end: Var<P>,
    shift: Var<X>,
    mask: Var<X>,
    used: Var<X>,
    /// The slot of the group that was found.
    group: Var<P>,
}

struct Partitions {
    ends: Var<P>,
    shift: Var<X>,
    mask: Var<X>,
}

/// The rest of the code for finding a group. It's for the rare cases, so it comes after the loop.
struct Search {
    /// The slot has another group. Continues with the next one, at `compare`.
    collision: Label,
    compare: Label,
    /// The slot is empty. Stores the key there, and continues at `found`.
    empty: Option<Empty>,
}

struct Empty {
    keys: Vec<Var<X>>,
    empty: Label,
    found: Label,
}

struct Generator<'a> {
    f: &'a mut Builder,
    steps: &'a [Step],
    layout: &'a Layout,
    state: Var<P>,
    /// The ones that this loop reads, by number.
    columns: BTreeMap<usize, Column>,
    position: Position,
    table: Option<Table>,
    search: Option<Search>,
    partitions: Option<Partitions>,
    /// The number of the partition that's merged, and how far to shift a hash to compare it.
    partition: Option<(Var<X>, Var<X>)>,
    output: Option<Var<P>>,
    bound: Vec<Var<X>>,
    values: HashMap<Value, Scalar>,
    /// Continues with the next row.
    next: Label,
    overflow: Label,
}

const LOW_HALF: Mask = Mask(BitRange { start: 0, len: 32 });

pub fn generate(f: &mut Builder, pipeline: &Pipeline, body: &Loop, nulls: bool, parameters: Parameters, overflow: Label) {
    let Parameters { input, rows, state } = parameters;
    let steps = &body.steps;
    let uses = |wanted: fn(&Step) -> bool| steps.iter().any(wanted);
    let pointer = |f: &mut Builder, field| {
        let pointer = f.ldr_p(state, field);
        f.variable(pointer)
    };
    let number = |f: &mut Builder, field| {
        let number = f.ldr_x(state, field);
        f.variable(number)
    };

    let mut columns = BTreeMap::new();
    for step in steps {
        if let Step::Column { column: number, .. } = *step {
            let column = &pipeline.columns[number];
            let (values, valid) = column_pointers(f, input, number, column, nulls);
            columns.insert(number, Column { ty: column.ty, values, valid });
        }
    }
    let table = uses(|s| matches!(s, Step::FindGroup { .. })).then(|| Table {
        slots: pointer(f, offset_of!(GroupState, slots)),
        end: pointer(f, offset_of!(GroupState, slots_end)),
        shift: number(f, offset_of!(GroupState, shift)),
        mask: number(f, offset_of!(GroupState, mask)),
        used: number(f, offset_of!(GroupState, used)),
        group: f.uninitialized(),
    });
    let partitions = uses(|s| matches!(s, Step::Push { .. })).then(|| Partitions {
        ends: pointer(f, offset_of!(GroupState, partitions)),
        shift: number(f, offset_of!(GroupState, partition_shift)),
        mask: number(f, offset_of!(GroupState, partition_mask)),
    });
    let partition = uses(|s| matches!(s, Step::KeepPartition { .. }))
        .then(|| (number(f, offset_of!(GroupState, partition)), number(f, offset_of!(GroupState, partition_shift))));
    let output = uses(|s| matches!(s, Step::Output { .. })).then(|| pointer(f, offset_of!(GroupState, output)));

    let bound_words = steps.iter().find_map(|s| if let Step::KeepBest { words } = s { Some(words.len()) } else { None });
    let bound = bound_words.map_or(vec![], |words| {
        let from = f.ldr_p(state, offset_of!(GroupState, bound));
        pack::bound(f, from, words)
    });

    let (done, next) = (f.label(), f.label());
    let left = match body.input {
        Input::Buffer { filtered: true } => f.ldr_x(state, offset_of!(GroupState, buffered)),
        _ => f.get(rows),
    };
    let left = f.variable(left);
    f.branch_zero(left, done);

    let mut numbers = None;
    let position = match body.input {
        Input::Batch => unreachable!("batches have their own kind of loop"),
        Input::Buffer { filtered } => {
            let hashes = uses(|s| matches!(s, Step::BufferedHash(_))).then(|| pointer(f, offset_of!(GroupState, hashes)));
            let zero = f.mov_x_imm(0);
            let index = f.variable(zero);
            numbers = filtered.then(|| pointer(f, offset_of!(GroupState, rows)));
            let row = if filtered { f.uninitialized() } else { index };
            Position::Batch { row, index, hashes }
        }
        Input::Groups | Input::Rows => {
            let first = f.get(input);
            Position::Group(f.variable(first))
        }
        Input::RowPointers => {
            let first = f.get(input);
            Position::Pointer { next: f.variable(first), row: f.uninitialized() }
        }
    };
    let start = f.place_here();
    match position {
        Position::Batch { row, index, .. } => {
            if let Some(numbers) = numbers {
                let number = f.ldr_w_at(numbers, index);
                f.set(row, number);
            }
        }
        Position::Group(group) => {
            if body.input == Input::Groups {
                let marker = load(f, group, pipeline.layout.fields[pipeline.layout.marker]);
                f.branch_zero(marker, next);
            }
        }
        Position::Pointer { next, row } => {
            let pointer = f.ldr_p(next, 0);
            f.set(row, pointer);
        }
    }

    let values = HashMap::new();
    let layout = &pipeline.layout;
    let search = None;
    let mut g =
        Generator { f, steps, layout, state, columns, position, table, search, partitions, partition, output, bound, values, next, overflow };
    for i in 0..steps.len() {
        g.step(i);
    }

    let Generator { f, position, .. } = &mut g;
    f.place(next);
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    match position {
        Position::Batch { index, .. } => {
            let after = f.add_x_imm(*index, 1);
            f.set(*index, after);
        }
        Position::Group(group) => {
            let after = f.add_p_imm(*group, layout.size);
            f.set(*group, after);
        }
        Position::Pointer { next, .. } => {
            let after = f.add_p_imm(*next, size_of::<*const u8>());
            f.set(*next, after);
        }
    }
    f.branch_not_zero(left, start);
    f.jump(done);
    g.rest_of_search();
    g.f.place(done);
    g.finish();
}

fn load(f: &mut Builder, group: Var<P>, field: Field) -> Val<X> {
    match field.ty {
        FieldType::Int32 => f.ldrsw(group, field.offset),
        FieldType::Int64 => f.ldr_x(group, field.offset),
        FieldType::Unsigned32 => f.ldr_w(group, field.offset),
    }
}

fn store(f: &mut Builder, group: impl backend::Argument<P>, field: Field, number: Val<X>) {
    match field.ty {
        FieldType::Int64 => f.str_x(number, group, field.offset),
        FieldType::Int32 | FieldType::Unsigned32 => f.str_w(number, group, field.offset),
    }
}

impl Generator<'_> {
    fn step(&mut self, number: usize) {
        let step = &self.steps[number];
        let get = |value| self.values[value];
        let some = |number| Scalar { number, present: None };
        let f = &mut *self.f;
        let (out, value) = match step {
            Step::Column { out, column } => (out, self.column(*column)),
            Step::Constant { out, value, .. } => (out, some(f.constant(*value as u64))),
            Step::Compare { out, op, left, right } => {
                let (left, right) = (get(left), get(right));
                let cond = match op {
                    Comparison::Eq => Cond::Eq,
                    Comparison::Ne => Cond::Ne,
                    Comparison::Lt => Cond::Lt,
                    Comparison::Le => Cond::Le,
                    Comparison::Gt => Cond::Gt,
                    Comparison::Ge => Cond::Ge,
                };
                let number = f.compare_x(left.number, cond, right.number);
                let present = match (left.present, right.present) {
                    (Some(left), Some(right)) => Some(f.and_x(left, right)),
                    (left, right) => left.or(right),
                };
                (out, Scalar { number, present })
            }
            Step::Hash { out, of, mask } => {
                let of: Vec<_> = of.iter().map(|(value, ty)| (self.or_zero(self.values[value]), *ty)).collect();
                (out, some(self.hash(&of, *mask)))
            }
            Step::BufferedHash(out) => {
                let Position::Batch { index, hashes: Some(hashes), .. } = self.position else { unreachable!("only rows have a buffered hash") };
                (out, some(f.ldr_w_at(hashes, index)))
            }
            Step::Field { out, field } => {
                let (Position::Group(group) | Position::Pointer { row: group, .. }) = self.position else { unreachable!("rows of a batch have no fields") };
                (out, some(load(f, group, self.layout.fields[*field])))
            }
            Step::Present { out, value } => {
                let present = get(value).present.unwrap_or_else(|| f.constant(1));
                (out, some(present))
            }
            Step::OrZero { out, value } => (out, some(self.or_zero(get(value)))),
            Step::Low { out, value } => (out, some(f.and_x_imm(get(value).number, LOW_HALF))),
            Step::High { out, value } => (out, some(f.asr_x(get(value).number, 32))),
            Step::Tag { out, of } => {
                let present: Vec<_> = of.iter().enumerate().filter_map(|(i, v)| Some((i + 1, get(v).present?))).collect();
                // As if all of them were null, and then without the bits of those that aren't.
                let mut tag: Val<X> = f.constant(1 + present.iter().map(|(bit, _)| 1 << bit).sum::<u64>());
                for (bit, present) in present {
                    let present = f.lsl_x(present, bit);
                    tag = f.sub_x(tag, present);
                }
                (out, some(tag))
            }
            Step::Untag { out, value, tag, bit } => {
                let null = f.ubfx_x(get(tag).number, BitRange { start: *bit as u32, len: 1 });
                let one = f.constant::<X>(1);
                (out, Scalar { present: Some(f.sub_x(one, null)), ..get(value) })
            }
            Step::NullIfNone { out, value, count } => {
                let zero = f.constant::<X>(0);
                let present = f.compare_x(get(count).number, Cond::Ne, zero);
                (out, Scalar { present: Some(present), ..get(value) })
            }
            Step::Whole { out, low, high } => {
                let (low, high) = (get(low).number, get(high).number);
                let carry = f.lsr_x(low, 32);
                let high = f.add_x(high, carry);
                let low = f.and_x_imm(low, LOW_HALF);
                let sum = f.add_x_lsl(low, high, 32);
                let kept = f.asr_x(sum, 32);
                f.branch_x(kept, Cond::Ne, high, self.overflow);
                (out, some(sum))
            }
            Step::Keep(value) => {
                let Scalar { number, present } = get(value);
                f.branch_zero(number, self.next);
                if let Some(present) = present {
                    f.branch_zero(present, self.next);
                }
                return;
            }
            Step::FloatOrder { out, value } => (out, pack::float_order(f, get(value))),
            Step::Pack { out, word, of } => {
                let of: Vec<_> = of.iter().map(|(value, piece)| (get(value), *piece)).collect();
                (out, some(pack::pack(f, *word, &of)))
            }
            Step::Unpack { out, words, packed } => {
                let words: Vec<_> = words.iter().map(|word| get(word).number).collect();
                (out, pack::unpack(f, &words, *packed))
            }
            Step::KeepBest { words } => {
                let words: Vec<_> = words.iter().map(|word| get(word).number).collect();
                let within = pack::is_within(f, &words, &self.bound);
                return f.branch_zero(within, self.next);
            }
            Step::KeepPartition { hash } => {
                let (partition, shift) = self.partition.unwrap();
                let actual = f.lsr_x_by(get(hash).number, shift);
                return f.branch_x(actual, Cond::Ne, partition, self.next);
            }
            Step::FindGroup { hash, keys, often_new } => {
                let keys: Vec<_> = keys.iter().map(|key| get(key).number).collect();
                return self.find_group(get(hash).number, keys, *often_new, &self.steps[number + 1..]);
            }
            Step::Add { field, value } => {
                let (group, field) = (self.table.as_ref().unwrap().group, self.layout.fields[*field]);
                let before = load(f, group, field);
                let after = f.add_x(before, get(value).number);
                return store(f, group, field, after);
            }
            Step::Push { hash, fields } => {
                let &Partitions { ends, shift, mask } = self.partitions.as_ref().unwrap();
                let partition = f.lsr_x_by(get(hash).number, shift);
                let partition = f.and_x(partition, mask);
                let end = f.ldr_p_at(ends, partition);
                for (value, field) in fields.iter().zip(&self.layout.fields) {
                    store(f, end, *field, get(value).number);
                }
                let end = f.add_p_imm(end, self.layout.size);
                return f.str_p_at(end, ends, partition);
            }
            Step::Output { cells } => {
                let output = self.output.unwrap();
                for (i, value) in cells.iter().enumerate() {
                    f.str_x(get(value).number, output, i * 8);
                }
                let after = f.add_p_imm(output, cells.len() * 8);
                return f.set(output, after);
            }
            Step::CountRows { .. } | Step::CountValues { .. } | Step::Sum { .. } | Step::Buffer { .. } => {
                unreachable!("`{step}` is only for batches")
            }
        };
        self.values.insert(*out, value);
    }

    fn column(&mut self, column: usize) -> Scalar {
        let Position::Batch { row, .. } = self.position else { unreachable!("groups have no columns") };
        let Column { ty, values, valid } = self.columns[&column];
        let f = &mut *self.f;
        let number = match ty {
            ColumnType::Int32 => f.ldrsw_at(values, row),
            ColumnType::Int64 => f.ldr_x_at(values, row),
        };
        let present = valid.map(|valid| {
            let word = f.lsr_x(row, 6);
            let bits = f.ldr_x_at(valid, word);
            // This only looks at the last 6 bits of the row's number.
            let bits = f.lsr_x_by(bits, row);
            f.and_x_imm(bits, Mask(BitRange { start: 0, len: 1 }))
        });
        Scalar { number, present }
    }

    fn or_zero(&mut self, value: Scalar) -> Val<X> {
        let Some(present) = value.present else { return value.number };
        let zero = self.f.constant::<X>(0);
        self.f.select_x(present, Cond::Ne, zero, value.number, zero)
    }

    /// The same as [`hash::hash`].
    fn hash(&mut self, of: &[(Val<X>, ColumnType)], mask: u32) -> Val<X> {
        let f = &mut *self.f;
        let multiplier = f.constant::<X>(hash::MULTIPLIER as u64);
        let mut mixed: Option<Val<X>> = None;
        for &(number, ty) in of {
            let mut words = vec![number];
            if ty == ColumnType::Int64 {
                words.push(f.lsr_x(number, 32));
            }
            for word in words {
                // The product only depends on the low 32 bits.
                let input = mixed.map_or(word, |mixed| f.eor_x(mixed, word));
                let product = f.mul_w(input, multiplier);
                mixed = Some(f.eor_w_lsr(product, product, hash::SHIFT));
            }
        }
        let last = f.constant::<X>(hash::LAST_MULTIPLIER as u64);
        let hash = f.mul_w(mixed.expect("there is at least one key"), last);
        if mask == u32::MAX {
            return hash;
        }
        let mask = f.constant::<X>(mask as u64);
        f.and_x(hash, mask)
    }

    fn find_group(&mut self, hash: Val<X>, keys: Vec<Val<X>>, often_new: bool, later: &[Step]) {
        let f = &mut *self.f;
        let &Table { slots, shift, mask, group, .. } = self.table.as_ref().unwrap();
        let slot = f.lsr_x_by(hash, shift);
        let slot = f.and_x(slot, mask);
        let size = self.layout.size;
        let address = if size.is_power_of_two() && size <= 16 {
            f.add_p_scaled(slots, slot, size.ilog2() as usize)
        } else {
            let size = f.constant::<X>(size as u64);
            f.madd_p(slots, slot, size)
        };
        f.set(group, address);
        let keys: Vec<Var<X>> = keys.into_iter().map(|key| f.variable(key)).collect();
        // The code continues in another block, where only variables still exist.
        self.values.retain(|value, _| later.iter().any(|step| step.uses().contains(value)));
        for scalar in self.values.values_mut() {
            scalar.number = f.variable(scalar.number).fixed();
            scalar.present = scalar.present.map(|present| f.variable(present).fixed());
        }

        let compare = f.place_here();
        let collision = f.label();
        let fields = &self.layout.fields;
        let marker = load(f, group, fields[self.layout.marker]);
        if !often_new {
            let (empty, found) = (f.label(), f.label());
            f.branch_zero(marker, empty);
            for (key, field) in keys.iter().zip(fields) {
                let other = load(f, group, *field);
                f.branch_x(other, Cond::Ne, *key, collision);
            }
            f.place(found);
            self.search = Some(Search { collision, compare, empty: Some(Empty { keys, empty, found }) });
            return;
        }

        // An empty slot and one with the same key are handled the same way, by always storing the key.
        let mut different = None;
        for (key, field) in keys.iter().zip(fields) {
            let other = load(f, group, *field);
            let bits = f.eor_x(other, *key);
            different = Some(different.map_or(bits, |different| f.orr_x(different, bits)));
        }
        let zero = f.constant::<X>(0);
        let different = f.select_x(marker, Cond::Eq, zero, zero, different.expect("there is at least one key"));
        f.branch_not_zero(different, collision);
        let is_new = f.compare_x(marker, Cond::Eq, zero);
        self.store_key(&keys, is_new);
        self.search = Some(Search { collision, compare, empty: None });
    }

    /// Stores the key of the current group, and counts it if it's new.
    fn store_key(&mut self, keys: &[Var<X>], is_new: Val<X>) {
        let f = &mut *self.f;
        let &Table { used, group, .. } = self.table.as_ref().unwrap();
        for (key, field) in keys.iter().zip(&self.layout.fields) {
            store(f, group, *field, key.fixed());
        }
        let more = f.add_x(used, is_new);
        f.set(used, more);
    }

    fn rest_of_search(&mut self) {
        let Some(Search { collision, compare, empty }) = self.search.take() else { return };
        let f = &mut *self.f;
        let &Table { slots, end, group, .. } = self.table.as_ref().unwrap();
        f.place(collision);
        let next = f.add_p_imm(group, self.layout.size);
        let next = f.select_same_p(next, end, slots, next);
        f.set(group, next);
        f.jump(compare);

        if let Some(Empty { keys, empty, found }) = empty {
            f.place(empty);
            let one = f.constant(1);
            self.store_key(&keys, one);
            self.f.jump(found);
        }
    }

    fn finish(&mut self) {
        if let Some(table) = &self.table {
            self.f.str_x(table.used, self.state, offset_of!(GroupState, used));
        }
        if let Some(output) = self.output {
            self.f.str_p(output, self.state, offset_of!(GroupState, output));
        }
    }
}
