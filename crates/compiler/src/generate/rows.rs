//! Loops that handle one row at a time, in general purpose registers.
//!
//! All numbers are extended to 64 bits, with their sign unless they don't have one.

use super::{
    ColumnBatch, Failures, GroupState, NewText, Parameters, PartitionRoom, address, advance, calendar::{self, SingleDate}, column_pointers, concat::{FormPart, TextWriter}, condition, division, floats,
    offsets, pack,
    texts::{self, NewTexts},
};
use crate::{
    Arithmetic, BestText, Bounds, Bytes, Check, ColumnType, ConstantText, DateFunction, Exact, Field, FieldType, Input, Layout, Loop, NumberForm, Pipeline, Step, TextPart, TextVars, Type, Value, compare_texts,
    WindowState, compare_with, conversion_can_fail, has_only_digits, hash, pieces::{Content, Pieces}, Distances, Merge, chance::emit_random_bits, sketch::emit_add, GroupHashing};
use backend::{BitRange, Builder, Cond, D, D2, Label, Mask, P, S4, Val, Var, X};
use std::{collections::{BTreeMap, BTreeSet, HashMap}, mem::offset_of};

#[derive(Clone, Copy)]
pub struct Scalar {
    pub number: Val<X>,
    /// 1, or 0 if it's null. `None` if it never is.
    pub present: Option<Val<X>>,
}

#[derive(Clone, Copy)]
struct Column {
    ty: ColumnType,
    pointers: Pointers,
}

/// Where the values of a column are, and which of them aren't null, if some can be.
#[derive(Clone, Copy)]
enum Pointers {
    Kept(Var<P>, Option<Var<P>>),
    /// If there are very many columns, both are loaded for each row, given the number of the column and whether it has nulls. They would be in memory anyway, and the stack has no room
    /// for thousands of them.
    Loaded(usize, bool),
}

/// Up to how many columns are [kept](Pointers::Kept).
const MOST_KEPT: usize = 100;

impl Pointers {
    /// `columns` is the input of the function.
    fn get(self, f: &mut Builder, columns: Var<P>) -> (Val<P>, Option<Val<P>>) {
        let mut load = |column: usize, field: usize| {
            let (at, offset) = address(f, columns, column * size_of::<ColumnBatch>() + field);
            f.ldr_p(at, offset)
        };
        match self {
            Pointers::Kept(values, valid) => (values.fixed(), valid.map(|valid| valid.fixed())),
            Pointers::Loaded(column, has_nulls) => (load(column, offset_of!(ColumnBatch, values)), has_nulls.then(|| load(column, offset_of!(ColumnBatch, valid)))),
        }
    }
}

/// Which row the loop is at.
enum Position {
    /// The number of a row in the batch, and where its hash is in the buffer, if it has one.
    Batch { row: Var<X>, index: Var<X>, hashes: Option<Var<P>> },
    Group(Var<P>),
    /// Where the pair with the pointer to the row is, and the row itself.
    Pointer { next: Var<P>, row: Var<P> },
    /// Where the offset of the group is, and the group itself.
    Slot { next: Var<P>, row: Var<P> },
    /// The row, and its number.
    Numbered { row: Var<P>, number: Var<X> },
}

/// What loops over rows with numbers need of the others. See [`WindowState`].
struct Numbered {
    /// The first row of all, and how large each one is.
    rows: Var<P>,
    size: Var<X>,
    flags: Var<P>,
    /// For each level that's needed, the number of the current group, and where the numbers of all groups are.
    levels: BTreeMap<usize, Var<X>>,
    groups: BTreeMap<usize, Var<P>>,
    records: Var<P>,
    lists: BTreeMap<usize, Var<P>>,
    searched: BTreeMap<usize, Var<P>>,
    slid: BTreeMap<usize, Var<P>>,
}

impl Numbered {
    fn new(f: &mut Builder, steps: &[Step], layout: &Layout, Parameters { input, state, .. }: Parameters) -> (Numbered, Var<X>) {
        let windows = f.ldr_p(state, offset_of!(GroupState, windows));
        let windows = f.variable(windows);
        let load = |f: &mut Builder, offset: usize| {
            let pointer = f.ldr_p(windows, offset);
            f.variable(pointer)
        };
        let number = f.ldr_x(windows, offset_of!(WindowState, first));
        let number = f.variable(number);
        let size = f.constant::<X>(layout.size as u64);
        let before = f.mul_x(number, size);
        let rows = f.sub_p(input, before);
        let flags = f.ldr_p(windows, offset_of!(WindowState, flags));
        let flags = f.add_p(flags, number);
        let (rows, size, flags) = (f.variable(rows), f.variable(size), f.variable(flags));
        let (mut levels, mut groups, [mut lists, mut searched, mut slid]) = (BTreeMap::new(), BTreeMap::new(), [const { BTreeMap::new() }; 3]);
        let one_of = |f: &mut Builder, offset: usize, number: usize| {
            let all = f.ldr_p(windows, offset);
            let one = f.ldr_p(all, number * 8);
            f.variable(one)
        };
        for step in steps {
            match *step {
                Step::GroupNumber { level, .. } => _ = levels.entry(level).or_insert_with(|| {
                    // The last one that starts before the first row. If there's none, it's one less than the first group.
                    let count = f.ldr_x(windows, offset_of!(WindowState, counts) + level * 8);
                    let last = f.sub_x_imm(count, 1);
                    f.variable(last)
                }),
                Step::OfGroup { level, .. } => _ = groups.entry(level).or_insert_with(|| load(f, offset_of!(WindowState, groups) + level * 8)),
                Step::Listed { list, .. } => _ = lists.entry(list).or_insert_with(|| one_of(f, offset_of!(WindowState, lists), list)),
                Step::Found { search, .. } => _ = searched.entry(search).or_insert_with(|| one_of(f, offset_of!(WindowState, searched), search)),
                Step::Merged { slid: frame, .. } => _ = slid.entry(frame).or_insert_with(|| one_of(f, offset_of!(WindowState, slid), frame)),
                _ => {}
            }
        }
        let records = load(f, offset_of!(WindowState, records));
        (Numbered { rows, size, flags, levels, groups, records, lists, searched, slid }, number)
    }

    /// Goes on to the groups of the next row.
    fn start_row(&self, f: &mut Builder) {
        if self.levels.is_empty() {
            return;
        }
        let flag = f.ldrb(self.flags, 0);
        for (level, group) in &self.levels {
            let is_new = f.ubfx_x(flag, BitRange { start: *level as u32, len: 1 });
            let next = f.add_x(*group, is_new);
            f.set(*group, next);
        }
        advance(f, self.flags, 1);
    }
}

/// The address of something that has this many numbers, each with 64 bits, and comes this many of these after the first one.
fn at_number(f: &mut Builder, first: Var<P>, size: usize, number: Val<X>) -> Val<P> {
    if size.is_power_of_two() && size <= 2 {
        return f.add_p_scaled(first, number, 3 + size.ilog2() as usize);
    }
    let size = f.constant::<X>(size as u64 * 8);
    f.madd_p(first, number, size)
}

struct Table {
    slots: Var<P>,
    end: Var<P>,
    shift: Var<X>,
    mask: Var<X>,
    used: Var<X>,
    /// The slot of the group that was found.
    group: Var<P>,
    strides: Vec<Var<X>>,
}

struct Partitions {
    rooms: Var<P>,
    shift: Var<X>,
    mask: Var<X>,
    /// The one of the current row, and where to go if it's full.
    partition: Var<X>,
    full: Label,
    /// How many rows were done before.
    start: Var<X>,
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
    bounds: &'a [Bounds],
    /// Of the groups that it reads, and of those that it makes.
    layout: &'a Layout,
    made: &'a Layout,
    state: Var<P>,
    /// The ones that this loop reads, by number.
    columns: BTreeMap<usize, Column>,
    /// Where the pointers to all of them are.
    input: Var<P>,
    position: Position,
    numbered: Option<Numbered>,
    table: Option<Table>,
    search: Option<Search>,
    partitions: Option<Partitions>,
    /// The number of the partition that's merged, and how far to shift a hash to compare it.
    partition: Option<(Var<X>, Var<X>)>,
    /// Texts that have to be copied, if the input is only there for a while.
    new_texts: Option<NewTexts>,
    /// The end of the list with texts that groups copy to a room of their own.
    better_texts: Option<Var<P>>,
    /// Whether these are from groups whose strings are gone soon.
    copies: bool,
    output: Option<Var<P>>,
    /// Where the numbers of rows go, and how many there are so far.
    buffer: Option<(Var<P>, Var<X>)>,
    /// Of the first row in the table.
    place: Option<Var<X>>,
    /// The numbers of the rows that are left.
    left: Option<Var<P>>,
    /// For the texts of groups.
    pieces: Option<Pieces>,
    /// Where new strings go.
    strings: Option<Var<P>>,
    /// Where the bits go that say which rows aren't null, and those of the last 64 rows.
    valid: Option<(Var<P>, Var<X>)>,
    bound: Vec<Var<X>>,
    /// The cells of the result that a value goes to. Once it's certain that the row stays, they are stored
    /// right after calculating it, so that it doesn't have to be kept in a register.
    cells: HashMap<Value, Vec<usize>>,
    values: HashMap<Value, Scalar>,
    /// Floats that are also in the first lane of a vector, in the current block.
    vectors: HashMap<Value, Val<D2>>,
    /// The parts of dates, also only within a block.
    dates: HashMap<Value, SingleDate>,
    /// Continues with the next row.
    next: Label,
    /// Continues after [`Step::EndIf`], and what's known there: the values from before that.
    after_if: Option<(Label, HashMap<Value, Scalar>)>,
    failures: Failures,
}

const LOW_HALF: Mask = Mask(BitRange { start: 0, len: 32 });

/// `copies` says whether strings of groups in the input are gone afterwards.
pub fn generate(f: &mut Builder, pipeline: &Pipeline, body: &Loop, (nulls, copies): (bool, bool), parameters: Parameters, failures: Failures) {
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

    let read: BTreeSet<usize> = steps.iter().filter_map(|step| if let Step::Column { column, .. } = step { Some(*column) } else { None }).collect();
    let are_many = read.len() > MOST_KEPT;
    let columns = read.into_iter().map(|number| {
        let column = &pipeline.columns[number];
        let pointers = if are_many { Pointers::Loaded(number, nulls && column.nullable) } else {
            let (values, valid) = column_pointers(f, input, number, column, nulls);
            Pointers::Kept(values, valid)
        };
        (number, Column { ty: column.ty, pointers })
    });
    let columns = columns.collect();
    let numbers = steps.iter().find_map(|step| if let Step::GroupAt { numbers } = step { Some(numbers.len()) } else { None }).unwrap_or(0);
    let table = uses(|s| matches!(s, Step::FindGroup { .. } | Step::OnlyGroup | Step::GroupAt { .. })).then(|| Table {
        slots: pointer(f, offset_of!(GroupState, slots)),
        end: pointer(f, offset_of!(GroupState, slots_end)),
        shift: number(f, offset_of!(GroupState, shift)),
        mask: number(f, offset_of!(GroupState, mask)),
        used: number(f, offset_of!(GroupState, used)),
        group: f.uninitialized(),
        strides: (1..numbers).map(|key| number(f, offset_of!(GroupState, strides) + (key - 1) * 8)).collect(),
    });
    let partitions = uses(|s| matches!(s, Step::Push { .. })).then(|| Partitions {
        rooms: pointer(f, offset_of!(GroupState, partitions)),
        shift: number(f, offset_of!(GroupState, partition_shift)),
        mask: number(f, offset_of!(GroupState, partition_mask)),
        partition: f.uninitialized(),
        full: f.label(),
        start: number(f, offset_of!(GroupState, start)),
    });
    let start = partitions.as_ref().map(|partitions| partitions.start);
    let partition = uses(|s| matches!(s, Step::KeepPartition { .. }))
        .then(|| (number(f, offset_of!(GroupState, partition)), number(f, offset_of!(GroupState, partition_shift))));
    let output = uses(|s| matches!(s, Step::Output { .. } | Step::Concat { .. })).then(|| pointer(f, offset_of!(GroupState, output)));
    let is_batch = matches!(body.input, Input::Buffer { .. });
    let adds_texts = (is_batch || copies) && !pipeline.made().texts.is_empty() && uses(|s| matches!(s, Step::FindGroup { .. } | Step::Push { .. }));
    let new_texts = adds_texts.then(|| NewTexts {
        end: pointer(f, offset_of!(GroupState, new_texts)),
        rooms: pointer(f, offset_of!(GroupState, text_rooms)),
        shift: number(f, offset_of!(GroupState, text_shift)),
    });
    let better_texts = ((is_batch || copies) && uses(|s| matches!(s, Step::RaiseText { .. } | Step::SetText { .. }))).then(|| pointer(f, offset_of!(GroupState, better_texts)));

    let buffer = uses(|s| matches!(s, Step::Buffer { .. })).then(|| {
        let none = f.mov_x_imm(0);
        (pointer(f, offset_of!(GroupState, rows)), f.variable(none))
    });

    let pieces = uses(|s| matches!(s, Step::AppendText { .. } | Step::OnlyPiece { .. } | Step::MergePieces { .. })).then(|| Pieces {
        next: pointer(f, offset_of!(GroupState, pieces)),
        end: pointer(f, offset_of!(GroupState, pieces_end)),
        far: pointer(f, offset_of!(GroupState, far_pieces)),
        shift: number(f, offset_of!(GroupState, piece_shift)),
    });
    let place = uses(|s| matches!(s, Step::Place { .. } | Step::AppendText { .. } | Step::OnlyPiece { .. } | Step::OnlyShort { .. })).then(|| number(f, offset_of!(GroupState, place)));
    let rows_left = uses(|s| matches!(s, Step::Place { is_left: true, .. })).then(|| pointer(f, offset_of!(GroupState, left)));
    let strings = uses(|s| matches!(s, Step::Concat { .. })).then(|| pointer(f, offset_of!(GroupState, strings)));
    let valid = uses(|s| matches!(s, Step::Concat { .. } | Step::Valid(_))).then(|| {
        let none = f.mov_x_imm(0);
        (pointer(f, offset_of!(GroupState, valid)), f.variable(none))
    });

    let bound_words = steps.iter().find_map(|s| if let Step::KeepBest { words, texts } = s { Some(words.len() + 2 * texts.len()) } else { None });
    let bound = bound_words.map_or(vec![], |words| {
        let from = f.ldr_p(state, offset_of!(GroupState, bound));
        pack::bound(f, from, words)
    });

    let (done, next) = (f.label(), f.label());
    let left = match body.input {
        Input::Buffer { filtered: true } => f.ldr_x(state, offset_of!(GroupState, buffered)),
        Input::Slots => match start {
            None => find_groups(f, &pipeline.layout, parameters),
            Some(start) => {
                // They were found before.
                let buffered = f.ldr_x(state, offset_of!(GroupState, buffered));
                let (count, are_known) = (f.variable(buffered), f.label());
                f.branch_not_zero(start, are_known);
                let found = find_groups(f, &pipeline.layout, parameters);
                f.set(count, found);
                f.place(are_known);
                f.get(count)
            }
        },
        _ => f.get(rows),
    };
    let left = start.map_or(left, |start| f.sub_x(left, start));
    let left = f.variable(left);
    if body.input != Input::Queue {
        f.branch_zero(left, done);
    }

    let (mut numbers, mut numbered) = (None, None);
    let position = match body.input {
        Input::Batch | Input::NewTexts => unreachable!("these have their own kinds of loops"),
        Input::Buffer { filtered } => {
            let hashes = uses(|s| matches!(s, Step::BufferedHash(_))).then(|| pointer(f, offset_of!(GroupState, hashes)));
            let first = if let Some(start) = start { f.get(start) } else { f.mov_x_imm(0) };
            let index = f.variable(first);
            numbers = filtered.then(|| pointer(f, offset_of!(GroupState, rows)));
            let row = if filtered { f.uninitialized() } else { index };
            Position::Batch { row, index, hashes }
        }
        Input::Groups | Input::Rows | Input::Queue => {
            let first = if let Some(start) = start {
                let size = f.constant::<X>(pipeline.layout.size as u64);
                f.madd_p(input, start, size)
            } else {
                f.get(input)
            };
            Position::Group(f.variable(first))
        }
        Input::RowPointers => {
            let first = f.get(input);
            Position::Pointer { next: f.variable(first), row: f.uninitialized() }
        }
        Input::Slots => {
            let all = pointer(f, offset_of!(GroupState, rows));
            let next = start.map_or(all, |start| {
                let next = f.add_p_scaled(all, start, 2);
                f.variable(next)
            });
            Position::Slot { next, row: f.uninitialized() }
        }
        Input::Numbered => {
            let (others, number) = Numbered::new(f, steps, &pipeline.layout, parameters);
            numbered = Some(others);
            let first = f.get(input);
            Position::Numbered { row: f.variable(first), number }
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
            let pointer = f.ldr_p(next, 8);
            f.set(row, pointer);
        }
        Position::Slot { next, row } => {
            let offset = f.ldr_w(next, 0);
            let pointer = f.add_p(input, offset);
            f.set(row, pointer);
        }
        Position::Numbered { .. } => numbered.as_ref().expect("it was made for these").start_row(f),
    }

    let values = HashMap::new();
    let (layout, made) = (&pipeline.layout, pipeline.made());
    let search = None;
    let bounds = &body.bounds;
    let mut cells: HashMap<Value, Vec<usize>> = HashMap::new();
    for step in steps {
        if let Step::Output { cells: values } = step {
            values.iter().enumerate().for_each(|(cell, value)| cells.entry(*value).or_default().push(cell));
        }
    }
    let mut g = Generator {
        f, steps, bounds, layout, made, state, columns, input, position, numbered, table, search, partitions, partition, new_texts, better_texts, copies, output, buffer, place, left: rows_left, pieces, strings, valid, bound, cells, values,
        vectors: HashMap::new(), dates: HashMap::new(), next, after_if: None, failures,
    };
    let last_filter = steps.iter().rposition(|s| matches!(s, Step::Keep(_) | Step::KeepBest { .. } | Step::KeepFirst(_) | Step::KeepPartition { .. }));
    for (i, step) in steps.iter().enumerate() {
        g.step(i);
        match last_filter {
            Some(last) if i < last => {}
            Some(last) if i == last => steps[..i].iter().for_each(|step| g.store_cells(step)),
            _ => g.store_cells(step),
        }
    }

    let Generator { f, position, output, partitions, .. } = &mut g;
    if body.input == Input::Queue {
        // A row was added. If this one fails later on, those before it have to be known.
        let output = output.expect("it makes rows");
        f.str_p(output, state, offset_of!(GroupState, output));
        let fewer = f.sub_x_imm(left, 1);
        f.set(left, fewer);
        f.place(next);
        let Position::Group(row) = *position else { unreachable!("it reads rows") };
        advance(f, row, layout.size);
        f.branch_zero(left, done);
        let unread = f.distance(output, row);
        f.branch_not_zero(unread, start);
        f.place(done);
        // Where to go on.
        f.str_p(row, state, offset_of!(GroupState, slots));
        return;
    }
    f.place(next);
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    match position {
        Position::Batch { index, .. } => {
            let after = f.add_x_imm(*index, 1);
            f.set(*index, after);
        }
        Position::Group(group) => advance(f, *group, layout.size),
        Position::Pointer { next, .. } => advance(f, *next, 16),
        Position::Slot { next, .. } => advance(f, *next, 4),
        Position::Numbered { row, number } => {
            advance(f, *row, layout.size);
            let after = f.add_x_imm(*number, 1);
            f.set(*number, after);
        }
    }
    f.branch_not_zero(left, start);
    f.jump(done);
    if let Some(Partitions { partition, full, .. }) = partitions {
        f.place(*full);
        f.str_x(*partition, state, offset_of!(GroupState, full));
        let done_before = match (position, body.input) {
            (Position::Batch { index, .. }, _) => f.get(*index),
            (_, Input::Slots) => {
                let count = f.ldr_x(state, offset_of!(GroupState, buffered));
                f.sub_x(count, left)
            }
            _ => f.sub_x(rows, left),
        };
        f.str_x(done_before, state, offset_of!(GroupState, start));
        f.jump(done);
    }
    g.rest_of_search();
    g.f.place(done);
    g.finish();
}

/// Writes down the offsets of all slots that aren't empty, and returns how many there are.
fn find_groups(f: &mut Builder, layout: &Layout, Parameters { input, rows, state }: Parameters) -> Val<X> {
    let found = f.ldr_p(state, offset_of!(GroupState, rows));
    let found = f.variable(found);
    let zero = f.constant::<X>(0);
    let [count, offset, left] = [zero, zero, f.get(rows)].map(|start| f.variable(start));
    let done = f.label();
    f.branch_zero(left, done);
    let next = f.place_here();
    let group = f.add_p(input, offset);
    let group = f.variable(group);
    let marker = load(f, group, layout.fields[layout.marker]);
    f.str_w_at(offset.fixed(), found, count);
    let is_taken = f.compare_x(marker, Cond::Ne, zero);
    let more = f.add_x(count, is_taken);
    f.set(count, more);
    let size = f.constant::<X>(layout.size as u64);
    let after = f.add_x(offset, size);
    f.set(offset, after);
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    f.place(done);
    f.str_x(count, state, offset_of!(GroupState, buffered));
    count.fixed()
}

fn load(f: &mut Builder, group: Var<P>, field: Field) -> Val<X> {
    match field.ty {
        FieldType::Int32 => f.ldrsw(group, field.offset),
        FieldType::Int64 => {
            let (group, offset) = address(f, group, field.offset);
            f.ldr_x(group, offset)
        }
        FieldType::Unsigned32 => f.ldr_w(group, field.offset),
    }
}

fn store(f: &mut Builder, group: impl backend::Argument<P>, field: Field, number: Val<X>) {
    match field.ty {
        FieldType::Int64 => f.str_x(number, group, field.offset),
        FieldType::Int32 | FieldType::Unsigned32 => f.str_w(number, group, field.offset),
    }
}

/// Whether both are present.
fn both(f: &mut Builder, a: Option<Val<X>>, b: Option<Val<X>>) -> Option<Val<X>> {
    match (a, b) {
        (Some(a), Some(b)) => Some(f.and_x(a, b)),
        (a, b) => a.or(b),
    }
}

impl Generator<'_> {
    fn step(&mut self, number: usize) {
        let step = &self.steps[number];
        let get = |value| self.values[value];
        let some = |number| Scalar { number, present: None };
        let f = &mut *self.f;
        let (out, value) = match step {
            Step::Column { out, column, rest } => {
                let value = self.column(*column, *rest);
                self.load_vector(*out, *column);
                (out, self.known(out, value))
            }
            Step::Constant { out, value, .. } => (out, some(f.constant(*value as u64))),
            Step::Text { out, text, rest } => {
                let text = text.text();
                (out, some(f.constant(if *rest { text.rest } else { text.first })))
            }
            Step::Null { out } => {
                let zero = f.constant(0);
                (out, Scalar { number: zero, present: Some(zero) })
            }
            Step::Select { out, condition, then, otherwise } => {
                let (condition, sides) = (get(condition).number, [get(then), get(otherwise)]);
                let zero = f.constant::<X>(0);
                let number = f.select_x(condition, Cond::Ne, zero, sides[0].number, sides[1].number);
                let present = sides.iter().any(|side| side.present.is_some()).then(|| {
                    let one = f.constant::<X>(1);
                    let [then, otherwise] = sides.map(|side| side.present.unwrap_or(one));
                    f.select_x(condition, Cond::Ne, zero, then, otherwise)
                });
                (out, Scalar { number, present })
            }
            Step::Assume { out, value } => {
                let known = self.known(out, get(value));
                if let Some(vector) = self.vectors.get(value).copied() {
                    self.vectors.insert(*out, vector);
                }
                (out, known)
            }
            Step::Arithmetic { out, op, left, right, check } => {
                let (left, right) = (get(left), get(right));
                let present = both(f, left.present, right.present);
                (out, Scalar { number: self.arithmetic(*op, step, [left.number, right.number], *check, present), present })
            }
            Step::Limit { out, value, check } => {
                let Scalar { number, present } = get(value);
                let exact = self.bounds[value.0].into();
                self.limit(number, exact, *check, present);
                (out, Scalar { number, present })
            }
            Step::FloatArithmetic { out, op, left, right, ty } => {
                let present = both(f, get(left).present, get(right).present);
                let [left, right] = [left, right].map(|side| self.vector(*side).cast());
                let result = floats::arithmetic(self.f, *op, *ty, left, right, None);
                (out, Scalar { number: self.from_vector(*out, result.cast(), *ty == ColumnType::Int32), present })
            }
            Step::CountBits { out, value } => {
                let bits = f.fmov_d_x(get(value).number);
                let counts = f.cnt_16b(bits.cast());
                let count = f.uaddlv_16b(counts);
                (out, Scalar { number: f.fmov_x_d(count), ..get(value) })
            }
            Step::Random { out, value, key } => {
                let numbers = f.fmov_d_x(get(value).number);
                let bits = emit_random_bits(f, numbers.cast(), *key);
                (out, Scalar { number: f.fmov_x_d(bits.cast()), ..get(value) })
            }
            Step::Abs { out, value } => (out, Scalar { number: f.abs_x(get(value).number), ..get(value) }),
            Step::OfFloat { out, function, value, ty } => {
                let (present, vector, is_narrow) = (get(value).present, self.vector(*value), *ty == ColumnType::Int32);
                let result = if is_narrow { floats::of_narrow(self.f, *function, vector.cast()).cast() } else { floats::of_wide(self.f, *function, vector) };
                (out, Scalar { number: self.from_vector(*out, result, is_narrow), present })
            }
            Step::Convert { out, value, from, to, when } => {
                let present = get(value).present;
                (out, Scalar { number: self.convert(*out, *value, *from, *to, *when, present), present })
            }
            Step::Parsed { out, value, error, when } => {
                let text = get(value);
                let when = when.as_ref().map(|when| get(when).number);
                let error = get(error);
                let present = both(f, error.present, when);
                let here = self.or_zero(Scalar { number: error.number, present });
                let (label, error) = self.failures.text.expect("something is converted");
                self.f.set(error, here);
                self.f.branch_not_zero(error, label);
                (out, text)
            }
            Step::OfDate { out, function, value } => {
                let (Scalar { number, present }, bounds) = (get(value), self.bounds[value.0]);
                if *function != DateFunction::FromMonths {
                    let date = *self.dates.entry(*value).or_insert_with(|| SingleDate::new(f, number));
                    if let Some(number) = date.apply(f, *function) {
                        self.values.insert(*out, Scalar { number, present });
                        return;
                    }
                }
                (out, Scalar { number: calendar::of_date(f, *function, number, bounds), present })
            }
            Step::CompareFloats { out, op, left, right, ty, right_can_be_nan } => {
                let present = both(f, get(left).present, get(right).present);
                let [left, right] = [left, right].map(|side| self.vector(*side).cast());
                let mask = floats::compare(self.f, *op, *ty, left, right, *right_can_be_nan);
                let mask = self.f.fmov_x_d(mask.cast());
                (out, Scalar { number: self.f.and_x_imm(mask, Mask(BitRange { start: 0, len: 1 })), present })
            }
            Step::Compare { out, op, left, right } => {
                let (left, right) = (get(left), get(right));
                let number = f.compare_x(left.number, condition(*op), right.number);
                (out, Scalar { number, present: both(f, left.present, right.present) })
            }
            Step::OneOf { out, value, of } => (out, of.scalar(f, get(value), self.bounds[value.0])),
            Step::Lookup { out, value, of } => (out, of.scalar(f, get(value))),
            Step::ZoneOffset { out, value, of } => (out, offsets::scalar(f, of, get(value))),
            Step::And { out, left, right } => (out, self.and_or(get(left), get(right), false)),
            Step::Or { out, left, right } => (out, self.and_or(get(left), get(right), true)),
            Step::Not { out, value } => {
                let one = f.constant::<X>(1);
                (out, Scalar { number: f.sub_x(one, get(value).number), ..get(value) })
            }
            Step::Hash { out, of, hashing } => {
                let of: Vec<_> = of.iter().map(|(value, ty)| (self.or_zero(self.values[value]), *ty)).collect();
                (out, some(self.hash(&of, *hashing)))
            }
            Step::BufferedHash(out) => {
                let Position::Batch { index, hashes: Some(hashes), .. } = self.position else { unreachable!("only rows have a buffered hash") };
                (out, some(f.ldr_w_at(hashes, index)))
            }
            Step::Place { out, is_left: false } => {
                let place = self.place_of_row();
                (out, some(place.fixed()))
            }
            Step::Place { out, is_left: true } => {
                let (Position::Batch { row, .. }, Some(left)) = (&self.position, self.left) else { unreachable!("only rows of a table can be left") };
                let row = f.ldr_w_at(left, *row);
                (out, some(f.add_x(self.place.expect("it's needed"), row)))
            }
            Step::Field { out, field } => {
                let (Position::Group(group) | Position::Pointer { row: group, .. } | Position::Slot { row: group, .. } | Position::Numbered { row: group, .. }) = self.position else { unreachable!("rows of a batch have no fields") };
                let field = self.layout.fields[*field];
                if field.ty == FieldType::Int64 {
                    // The same as for columns.
                    let (group, offset) = address(f, group, field.offset);
                    self.vectors.insert(*out, f.ldr_d(group, offset).cast());
                }
                (out, some(load(f, group, field)))
            }
            Step::RowNumber(out) => {
                let Position::Numbered { number, .. } = self.position else { unreachable!("other rows have no numbers") };
                (out, some(f.get(number)))
            }
            Step::GroupNumber { out, level } => {
                let group = self.numbered.as_ref().unwrap().levels[level];
                (out, some(f.get(group)))
            }
            Step::OfGroup { out, level, size, group, number } => {
                let groups = self.numbered.as_ref().unwrap().groups[level];
                let group = at_number(f, groups, *size, get(group).number);
                (out, some(f.ldr_x(group, number * 8)))
            }
            Step::FieldOf { out, row, field } => {
                let &Numbered { rows, size, .. } = self.numbered.as_ref().unwrap();
                let row = f.madd_p(rows, get(row).number, size);
                let row = f.variable(row);
                let (row, offset) = address(f, row, self.layout.fields[*field].offset);
                (out, some(f.ldr_x(row, offset)))
            }
            Step::Recorded { out, row, size, field } => {
                let record = at_number(f, self.numbered.as_ref().unwrap().records, *size, get(row).number);
                self.vectors.insert(*out, f.ldr_d(record, field * 8).cast());
                (out, some(f.ldr_x(record, field * 8)))
            }
            Step::Found { out, search: which, size, end: field } | Step::Merged { out, slid: which, size, field } => {
                let Position::Numbered { number, .. } = self.position else { unreachable!("other rows have no numbers") };
                let Numbered { searched, slid, .. } = self.numbered.as_ref().unwrap();
                let all = if let Step::Found { .. } = step { searched } else { slid };
                let number = f.get(number);
                let record = at_number(f, all[which], *size, number);
                self.vectors.insert(*out, f.ldr_d(record, field * 8).cast());
                (out, some(f.ldr_x(record, field * 8)))
            }
            Step::Listed { out, list, number } => {
                let list = self.numbered.as_ref().unwrap().lists[list];
                (out, some(f.ldr_x_at(list, get(number).number)))
            }
            Step::Larger { out, left, right } | Step::Smaller { out, left, right } => {
                let (left, right) = (get(left).number, get(right).number);
                let cond = if let Step::Larger { .. } = step { Cond::Gt } else { Cond::Lt };
                (out, some(f.select_x(left, cond, right, left, right)))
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
                let any = f.compare_x(get(count).number, Cond::Ne, zero);
                let Scalar { number, present } = get(value);
                (out, Scalar { number, present: both(f, present, Some(any)) })
            }
            Step::Whole { out, low, high } => {
                let (low, high) = (get(low).number, get(high).number);
                let carry = f.lsr_x(low, 32);
                let high = f.add_x(high, carry);
                let low = f.and_x_imm(low, LOW_HALF);
                let sum = f.add_x_lsl(low, high, 32);
                let kept = f.asr_x(sum, 32);
                f.branch_x(kept, Cond::Ne, high, self.failures.sum);
                (out, some(sum))
            }
            Step::Large { out, low, high, is_rest } => {
                let (low, high) = (get(low).number, get(high).number);
                let carry = f.lsr_x(low, 32);
                let high = f.add_x(high, carry);
                // 96 bits with the sign flipped. The highest byte says whether 12 bytes are enough, and that's the same for both numbers.
                let sign = f.constant::<X>(1 << 63);
                let high = f.eor_x(high, sign);
                let number = if *is_rest {
                    let low = f.and_x_imm(low, LOW_HALF);
                    let rest = f.add_x_lsl(low, high, 32);
                    f.rev_x(rest)
                } else {
                    let first = f.lsr_x(high, 56);
                    let first = f.sub_x_imm(first, 1);
                    f.branch_x_imm(first, Cond::AboveEq, 254, self.failures.sum);
                    let start = f.lsr_x(high, 32);
                    let start = f.rev_x(start);
                    f.add_x_imm(start, 12)
                };
                (out, some(number))
            }
            Step::Spread { out, count, sum, squares } => {
                // With 128 bits, in two halves. The sum of the numbers has at most 64 bits, without its sign.
                let [sum, squares] = [sum, squares].map(|(low, high)| {
                    let low = get(low).number;
                    let Some(high) = high.as_ref().map(|high| get(high).number) else { return (low, f.asr_x(low, 63)) };
                    let sum = f.add_x_lsl(low, high, 32);
                    let carry = f.compare_x(sum, Cond::Below, low);
                    let high = f.asr_x(high, 32);
                    (sum, f.add_x(high, carry))
                });
                let count = get(count).number;
                let size = f.eor_x(sum.0, sum.1);
                let size = f.sub_x(size, sum.1);
                let square = (f.mul_x(size, size), f.umulh_x(size, size));
                let product = (f.mul_x(count, squares.0), f.umulh_x(count, squares.0));
                let high = f.madd_x(count, squares.1, product.1);
                let low = f.sub_x(product.0, square.0);
                let borrow = f.compare_x(product.0, Cond::Below, square.0);
                let high = f.sub_x(high, square.1);
                let high = f.sub_x(high, borrow);
                let (low, high) = (f.ucvtf_d(low), f.ucvtf_d(high));
                let unit = f.constant::<X>(2f64.powi(64).to_bits());
                let unit = f.fmov_d_x(unit);
                let high = f.fmul_d(high, unit);
                let result = f.fadd_d(high, low);
                (out, some(f.fmov_x_d(result)))
            }
            Step::Average { out, low, high, count, scale } => {
                let (low, count) = (get(low).number, get(count).number);
                // With halves, both sides of the division are 2^32 times smaller.
                let (sum, mut count) = match high {
                    Some(high) => {
                        let (high, low) = (f.scvtf_d(get(high).number), f.ucvtf_d_fixed(low));
                        (f.fadd_d(high, low), f.ucvtf_d_fixed(count))
                    }
                    None => (f.scvtf_d(low), f.scvtf_d(count)),
                };
                if *scale > 0 {
                    let one = f.constant::<X>(10f64.powi(*scale as i32).to_bits());
                    let one = f.fmov_d_x(one);
                    count = f.fmul_d(count, one);
                }
                let average = f.fdiv_d(sum, count);
                (out, some(f.fmov_x_d(average)))
            }
            Step::Keep(value) => {
                let Scalar { number, present } = get(value);
                f.branch_zero(number, self.next);
                if let Some(present) = present {
                    f.branch_zero(present, self.next);
                }
                return;
            }
            Step::FloatOrder { out, value, ty } => (out, pack::float_order(f, get(value), *ty)),
            Step::FromFloatOrder { out, value, ty } => (out, pack::from_float_order(f, get(value), *ty)),
            Step::Pack { out, word, of } => {
                let of: Vec<_> = of.iter().map(|(value, piece)| (get(value), *piece)).collect();
                (out, some(pack::pack(f, *word, &of)))
            }
            Step::Unpack { out, words, packed } => {
                let words: Vec<_> = words.iter().map(|word| get(word).number).collect();
                (out, pack::unpack(f, &words, *packed))
            }
            Step::KeepBest { words, texts } if texts.is_empty() => {
                let words: Vec<_> = words.iter().map(|word| get(word).number).collect();
                let within = pack::is_within(f, &words, &self.bound);
                return f.branch_zero(within, self.next);
            }
            Step::KeepBest { words, texts } => {
                let words: Vec<_> = words.iter().map(|word| f.variable(get(word).number)).collect();
                let texts: Vec<_> = texts.iter().map(|best| (best.after, self.text(best.text), best.descending)).collect();
                self.keep_values(&self.steps[number + 1..]);
                return pack::keep_best(self.f, &words, &texts, &self.bound, self.next);
            }
            Step::KeepFirst(word) => {
                let first = f.ldr_x(self.state, offset_of!(GroupState, first));
                return f.branch_x(get(word).number, Cond::Above, first, self.next);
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
                let (group, field) = (self.table.as_ref().unwrap().group, self.made.fields[*field]);
                let before = load(f, group, field);
                let after = f.add_x(before, get(value).number);
                return store(f, group, field, after);
            }
            Step::AddFloat { field, value } => {
                let (group, field) = (self.table.as_ref().unwrap().group, self.made.fields[*field]);
                let value: Val<D> = self.vector(*value).cast();
                let (group, offset) = address(self.f, group, field.offset);
                let before = self.f.ldr_d(group, offset);
                let after = self.f.fadd_d(before, value);
                return self.f.str_d(after, group, offset);
            }
            Step::MergeSpread { field, count, starts, sums } => {
                let group = self.table.as_ref().unwrap().group;
                let (group, offset) = address(f, group, self.made.fields[*field].offset);
                let more = get(count).number;
                let starts: Vec<Val<X>> = starts.iter().map(|start| get(start).number).collect();
                let sums: Vec<Val<X>> = sums.iter().map(|sum| get(sum).number).collect();
                // See `merge_spreads`.
                let Merge::Spread(kind) = self.made.fields[*field].merge else { unreachable!("it's a spread") };
                let values = kind.values();
                let at = |field: usize| offset + field * 8;
                let (before, zero) = (f.ldr_x(group, at(0)), f.constant::<X>(0));
                let float = |f: &mut Builder, bits: Val<X>| f.fmov_d_x(bits).cast::<D2>();
                let mut distances = vec![];
                for (value, other) in starts.into_iter().enumerate() {
                    let start = f.ldr_x(group, at(1 + value));
                    let start = f.select_x(before, Cond::Eq, zero, other, start);
                    // Without any more values, the distance is 0.
                    let is_certain = self.bounds[count.0].min > 0;
                    let other = if is_certain { other } else { f.select_x(more, Cond::Eq, zero, start, other) };
                    f.str_x(start, group, at(1 + value));
                    let (start, other) = (float(f, start), float(f, other));
                    distances.push(f.fsub_2d(other, start));
                }
                let count = f.add_x(before, more);
                f.str_x(count, group, at(0));
                let sums: Vec<Val<D2>> = sums.into_iter().map(|bits| float(f, bits)).collect();
                // What's added to the sums of the distances and their products, besides those of the others.
                let mut changes = distances.clone();
                if sums.is_empty() {
                    for (a, b) in kind.products() {
                        changes.push(f.fmul_2d(changes[*a], changes[*b]));
                    }
                } else {
                    let more = f.scvtf_d(more).cast();
                    changes = distances.iter().map(|distance| f.fmul_2d(more, *distance)).collect();
                    changes.extend(changes_of_products(f, kind, &sums, &changes, &distances));
                }
                for (number, change) in changes.into_iter().enumerate() {
                    let field = at(1 + values + number);
                    let mut sum = f.ldr_d(group, field).cast::<D2>();
                    if let Some(more) = sums.get(number) {
                        sum = f.fadd_2d(sum, *more);
                    }
                    let sum = f.fadd_2d(sum, change);
                    f.str_d(sum.cast::<D>(), group, field);
                }
                return;
            }
            Step::MultiplyFloat { field, value } => {
                let (group, field) = (self.table.as_ref().unwrap().group, self.made.fields[*field]);
                let (before, value, one) = (load(f, group, field), get(value).number, f.constant::<X>(1f64.to_bits()));
                let [before, value] = [before, value].map(|bits| {
                    let bits = f.add_x(bits, one);
                    f.fmov_d_x(bits).cast::<D2>()
                });
                let product = f.fmul_2d(before, value).cast::<D>();
                let product = f.fmov_x_d(product);
                let after = f.sub_x(product, one);
                return store(f, group, field, after);
            }
            Step::Sketch { field, hash } => {
                let hash = f.variable(get(hash).number);
                self.keep_values(&self.steps[number + 1..]);
                let (group, offset) = address(self.f, self.table.as_ref().unwrap().group, self.made.fields[*field].offset);
                let sketch = self.f.ldr_p(group, offset);
                return emit_add(self.f, sketch, hash.fixed());
            }
            Step::MergeBits { field, value, is_xor } => {
                let (group, field) = (self.table.as_ref().unwrap().group, self.made.fields[*field]);
                let (before, value) = (load(f, group, field), get(value).number);
                let after = if *is_xor { f.eor_x(before, value) } else { f.orr_x(before, value) };
                return store(f, group, field, after);
            }
            Step::Raise { field, value } => {
                let (group, field) = (self.table.as_ref().unwrap().group, self.made.fields[*field]);
                let (before, value) = (load(f, group, field), get(value).number);
                let after = f.select_x(value, Cond::Above, before, value, before);
                return store(f, group, field, after);
            }
            Step::RaiseText { field, value, largest } => {
                let value = value.each_ref().map(|value| get(value).number);
                return self.raise_text(*field, value, *largest, &self.steps[number + 1..]);
            }
            Step::IfBetter { field, words, texts, when } => return self.if_better(*field, words, texts, *when, &self.steps[number + 1..]),
            Step::Set { field, value } => return store(f, self.table.as_ref().unwrap().group, self.made.fields[*field], get(value).number),
            Step::SetText { field, value } => {
                let value = value.each_ref().map(|value| get(value).number);
                return self.set_text(*field, value);
            }
            Step::EndIf => {
                let (after, values) = self.after_if.take().expect("it has started");
                // New blocks have moved them to other variables, but only for rows that didn't skip that.
                self.values = values;
                self.vectors.clear();
                self.dates.clear();
                return self.f.place(after);
            }
            Step::AppendText { field, text, separator, is_item } => return self.append_text(*field, *text, separator, *is_item, &self.steps[number + 1..]),
            Step::OnlyPiece { out, text, separator, is_item } => {
                let ((content, present), place) = (self.content(*text, *is_item), self.place_of_row());
                let present = present.map(|present| self.f.variable(present));
                self.keep_values(&self.steps[number + 1..]);
                let piece = self.pieces.expect("there are some").single(self.f, content, present, place, separator);
                (out, some(piece))
            }
            Step::Item { out, value, ty, is_second } => {
                let Scalar { number, present } = get(value);
                let zero = f.constant::<X>(0);
                let present = present.unwrap_or_else(|| f.constant::<X>(1));
                let number = f.select_x(present, Cond::Ne, zero, number, zero);
                // The length comes first, then the number with 4 or 8 bytes, and 1 if it isn't null.
                (out, some(match (ty, is_second) {
                    (_, false) => {
                        let len = f.constant::<X>(ty.width() as u64 + 1);
                        f.add_x_lsl(len, number, 32)
                    }
                    (ColumnType::Int32, true) => present,
                    (_, true) => {
                        let high = f.lsr_x(number, 32);
                        f.add_x_lsl(high, present, 32)
                    }
                }))
            }
            Step::OnlyShort { out, text, is_last, is_item } => {
                let ((content, present), place) = (self.content(*text, *is_item), is_last.then(|| self.place_of_row()));
                (out, some(Pieces::only(self.f, content, present, place)))
            }
            Step::MergePieces { field, part, separator } => {
                let part = part.each_ref().map(|value| f.variable(get(value).number));
                self.keep_values(&self.steps[number + 1..]);
                let (f, table) = (&mut *self.f, self.table.as_ref().unwrap());
                let of_group = f.add_bytes(table.group, self.made.fields[*field].offset);
                let of_group = f.variable(of_group);
                return self.pieces.expect("there are some").merge(f, of_group, part, separator);
            }
            Step::OnlyGroup => {
                let table = self.table.as_ref().unwrap();
                let group = f.get(table.slots);
                return f.set(table.group, group);
            }
            Step::GroupAt { numbers } => {
                let (table, size) = (self.table.as_ref().unwrap(), self.layout.size);
                let first = get(&numbers[0]).number;
                let mut group = if size.is_power_of_two() && size <= 16 { f.add_p_scaled(table.slots, first, size.ilog2() as usize) } else {
                    let size = f.constant::<X>(size as u64);
                    f.madd_p(table.slots, first, size)
                };
                for (number, stride) in numbers[1..].iter().zip(&table.strides) {
                    group = f.madd_p(group, get(number).number, *stride);
                }
                return f.set(table.group, group);
            }
            Step::Push { hash, fields } => {
                let &Partitions { rooms, shift, mask, partition, full, .. } = self.partitions.as_ref().unwrap();
                let number = f.lsr_x_by(get(hash).number, shift);
                let number = f.and_x(number, mask);
                f.set(partition, number);
                let room = f.add_p_scaled(rooms, partition, 4);
                let (end, last) = f.ldp_p(room, offset_of!(PartitionRoom, next));
                let left = f.distance(last, end);
                f.branch_zero(left, full);
                for (value, field) in fields.iter().zip(&self.made.fields) {
                    store(f, end, *field, get(value).number);
                }
                // If it's a group, a string that a better one can replace may have room, but that belongs to the other group. 1 stands for none.
                for &at in self.made.texts.iter().filter(|at| self.copies && self.made.fields[**at].merge.has_room()) {
                    let (room, one) = (get(&fields[at + 2]).number, f.constant::<X>(1));
                    let room = f.select_x(room, Cond::Above, one, one, room);
                    store(f, end, self.made.fields[at + 2], room);
                }
                for (list, &at) in self.new_texts.iter().flat_map(|list| self.made.texts.iter().map(move |at| (*list, at))) {
                    let text = f.add_bytes(end, self.made.fields[at].offset);
                    let has_address = texts::has_address(f, get(&fields[at]).number);
                    list.write_down(f, text, get(hash).number, has_address);
                }
                let end = f.add_bytes(end, self.made.size);
                return f.str_p(end, room, offset_of!(PartitionRoom, next));
            }
            Step::OfText { out, function, text, rest } => {
                let present = get(&text[0]).present;
                let [first, second] = self.text(*text);
                let f = &mut *self.f;
                f.stp_x(first, second, self.state, offset_of!(GroupState, text));
                let place = f.add_p_imm(self.state, offset_of!(GroupState, text));
                let place = f.variable(place);
                let present = present.map(|present| f.variable(present));
                self.keep_values(&self.steps[number + 1..]);
                let text = TextVars { first, rest: second, place };
                let result = if function.ty().is_text() { function.emit_text(self.f, text)[*rest as usize] } else { function.emit(self.f, text) };
                (out, Scalar { number: result, present: present.map(|present| present.fixed()) })
            }
            Step::CompareTexts { out, op, left, right } => {
                let present = both(f, get(&left[0]).present, get(&right[0]).present);
                let present = present.map(|present| f.variable(present));
                let [left, right] = [left, right].map(|text| self.text(*text));
                self.keep_values(&self.steps[number + 1..]);
                let result = compare_with(self.f, *op, left, right);
                (out, Scalar { number: result, present: present.map(|present| present.fixed()) })
            }
            Step::Concat { parts } => return self.concat(parts),
            Step::Valid(value) => return self.write_valid(get(value).number),
            Step::Output { cells } => {
                return advance(f, self.output.unwrap(), cells.len() * 8);
            }
            Step::Buffer { .. } => {
                let (Position::Batch { row, .. }, (rows, count)) = (&self.position, self.buffer.unwrap()) else { unreachable!("groups have no numbers") };
                f.str_w_at(row.fixed(), rows, count);
                let more = f.add_x_imm(count, 1);
                return f.set(count, more);
            }
            Step::CountRows { .. }
            | Step::CountValues { .. }
            | Step::Sum { .. }
            | Step::SumFloats { .. }
            | Step::MultiplyFloats { .. }
            | Step::CombineBits { .. }
            | Step::Slot { .. }
            | Step::SumLow { .. }
            | Step::SumHigh { .. }
            | Step::Extreme { .. }
            | Step::CopyText => unreachable!("`{step}` is for other loops"),
        };
        self.values.insert(*out, value);
    }

    /// The last step of a loop that makes texts.
    fn concat(&mut self, parts: &[TextPart]) {
        let present = parts.iter().filter_map(TextPart::required).filter_map(|value| self.values[&value].present).reduce(|a, b| self.f.and_x(a, b));
        let options: Vec<Option<Var<X>>> = parts.iter().map(|part| match part {
            TextPart::Number { value, optional: true, .. } => self.values[value].present.map(|present| self.f.variable(present)),
            _ => None,
        }).collect();
        let present = present.map(|present| self.f.variable(present));
        // Whatever is there in place of null can have an address without a string.
        let mut number = |value: &Value| {
            let number = self.or_zero(self.values[value]);
            self.f.variable(number)
        };
        let numbers: Vec<Vec<Var<X>>> = parts.iter().map(|part| match part {
            TextPart::Constant(_) => vec![],
            TextPart::Text(text) => text.iter().map(&mut number).collect(),
            TextPart::Number { value, .. } | TextPart::InForm { value, .. } => vec![number(value)],
        }).collect();
        let mut writer = TextWriter::new(self.f, self.strings.unwrap());
        let is_fixed = |part: &TextPart| match part {
            TextPart::Constant(_) => true,
            TextPart::InForm { value, form: NumberForm::Padded(digits) } => has_only_digits(self.bounds[value.0], *digits),
            _ => false,
        };
        let all: Vec<_> = parts.iter().zip(numbers).zip(options).collect();
        for group in all.chunk_by(|((left, _), _), ((right, _), _)| is_fixed(left) && is_fixed(right)) {
            let is_form = group.iter().any(|((part, _), _)| is_fixed(part) && matches!(part, TextPart::InForm { .. }));
            if is_form {
                let form: Vec<FormPart> = group.iter().map(|((part, numbers), _)| match part {
                    TextPart::Constant(text) => FormPart::Text(text.bytes()),
                    TextPart::InForm { form: NumberForm::Padded(digits), .. } => FormPart::Number(numbers[0], *digits as usize),
                    _ => unreachable!("it isn't fixed"),
                }).collect();
                writer.form_of(&form);
                continue;
            }
            for ((part, numbers), present) in group {
                match part {
                    TextPart::Constant(text) => writer.constant(text),
                    TextPart::Text(_) => writer.text([numbers[0], numbers[1]]),
                    TextPart::Number { value, ty, .. } => writer.value(numbers[0], *ty, self.bounds[value.0], *present),
                    TextPart::InForm { value, form } => match form {
                        NumberForm::Padded(digits) => writer.padded(numbers[0], *digits, self.bounds[value.0]),
                        NumberForm::Bits(each) => writer.in_bits(numbers[0], *each),
                        NumberForm::Character => writer.character(numbers[0]),
                    },
                }
            }
        }
        let [first, rest] = writer.finish(present);
        let (f, output) = (&mut *self.f, self.output.unwrap());
        f.stp_x(first, rest, output, 0);
        advance(f, output, size_of::<Bytes>());
        if let Some(present) = present {
            self.write_valid(present.fixed());
        }
    }

    /// Writes down whether the result of the current row isn't null.
    fn write_valid(&mut self, present: Val<X>) {
        let ((valid, bits), &Position::Batch { row, .. }) = (self.valid.unwrap(), &self.position) else { unreachable!("groups have no numbers") };
        let f = &mut *self.f;
        let bit = f.lsl_x_by(present, row);
        let more = f.orr_x(bits, bit);
        let word = f.lsr_x(row, 6);
        f.str_x_at(more, valid, word);
        let (at, last, zero) = (f.and_x_imm(row, Mask(BitRange { start: 0, len: 6 })), f.constant::<X>(63), f.constant::<X>(0));
        let next = f.select_x(at, Cond::Eq, last, zero, more);
        f.set(bits, next);
    }

    /// Stores the value that a step made, if it's part of the result.
    fn store_cells(&mut self, step: &Step) {
        let Some(out) = step.out() else { return };
        for cell in self.cells.get(&out).into_iter().flatten() {
            let (to, offset) = address(self.f, self.output.unwrap(), cell * 8);
            self.f.str_x(self.values[&out].number, to, offset);
        }
    }

    /// A value for which the bounds may say that it's never null.
    fn known(&self, out: &Value, value: Scalar) -> Scalar {
        Scalar { present: value.present.filter(|_| self.bounds[out.0].nullable), ..value }
    }

    /// Loads a column of the current row into a vector as well, in case it has floats. Then they don't have to be moved
    /// there from a general purpose register. Only what's used of both stays in the code.
    fn load_vector(&mut self, out: Value, column: usize) {
        let Position::Batch { row, .. } = self.position else { unreachable!("groups have no columns") };
        let Column { ty, pointers } = self.columns[&column];
        if ty == ColumnType::Text {
            return;
        }
        let (values, _) = pointers.get(self.f, self.input);
        let vector = if ty == ColumnType::Int32 { self.f.ldr_s_at(values, row).cast() } else { self.f.ldr_d_at(values, row).cast() };
        self.vectors.insert(out, vector);
    }

    /// A float in the first lane of a vector. The other ones can have anything.
    fn vector(&mut self, value: Value) -> Val<D2> {
        let number = self.values[&value].number;
        *self.vectors.entry(value).or_insert_with(|| self.f.fmov_d_x(number).cast())
    }

    /// The opposite, for the value that is calculated.
    fn from_vector(&mut self, value: Value, vector: Val<D2>, is_narrow: bool) -> Val<X> {
        self.vectors.insert(value, vector);
        if is_narrow { self.f.smov_x_s(vector.cast::<S4>()) } else { self.f.fmov_x_d(vector.cast::<D>()) }
    }

    fn convert(&mut self, out: Value, value: Value, from: Type, to: Type, when: Option<Value>, present: Option<Val<X>>) -> Val<X> {
        let mut vector = if from.is_float() { self.vector(value) } else { self.f.fmov_d_x(self.values[&value].number).cast() };
        if !from.is_float() {
            vector = floats::from_numbers(self.f, vector, from.scale());
        } else if from == Type::Float32 {
            vector = self.f.fcvtl_2d(vector.cast::<S4>());
        }
        // Not 0 where it fails.
        let mut wrong = None;
        if to == Type::Float32 {
            wrong = conversion_can_fail(from, to).then(|| floats::is_too_large(self.f, vector));
            vector = self.f.fcvtn_2s(vector).cast();
        } else if !to.is_float() {
            let (numbers, fits) = floats::to_numbers(self.f, vector, to);
            wrong = Some(self.f.not_q(fits).cast());
            vector = numbers;
        }
        if let Some(wrong) = wrong {
            let number = self.f.fmov_x_d(wrong.cast::<D>());
            let when = when.map(|when| self.values[&when].number);
            let present = both(self.f, present, when);
            let wrong = self.or_zero(Scalar { number, present });
            self.f.branch_not_zero(wrong, self.failures.range);
        }
        if to.is_float() { self.from_vector(out, vector, to == Type::Float32) } else { self.f.fmov_x_d(vector.cast::<D>()) }
    }

    /// Whether the result matters is up to `present`, and to the condition of the check.
    fn arithmetic(&mut self, op: Arithmetic, step: &Step, [left, right]: [Val<X>; 2], check: Option<Check>, present: Option<Val<X>>) -> Val<X> {
        let [left_bounds, right_bounds] = [step.uses()[0], step.uses()[1]].map(|value| self.bounds[value.0]);
        if op.divides() {
            return self.division(op, [left, right], [left_bounds, right_bounds], check, present);
        }
        if op.is_about_bits() {
            return self.of_bits(op, [left, right], [left_bounds, right_bounds], check, present);
        }
        let exact = op.range(left_bounds, right_bounds);
        let check = match check {
            Some(check) if !exact.fits(Bounds::ANY) => check,
            _ => {
                let result = match op {
                    Arithmetic::Add => self.f.add_x(left, right),
                    Arithmetic::Subtract => self.f.sub_x(left, right),
                    Arithmetic::Multiply => self.f.mul_x(left, right),
                    _ => unreachable!("divisions have their own function"),
                };
                if let Some(check) = check {
                    self.limit(result, exact, check, present);
                }
                return result;
            }
        };
        // An operand of 0 can't fail.
        let right = self.if_matters(right, check, present);
        let (f, fail) = (&mut *self.f, self.failures.range);
        let result = match op {
            Arithmetic::Add => f.add_x_checked(left, right, fail),
            Arithmetic::Subtract => f.sub_x_checked(left, right, fail),
            Arithmetic::Multiply => {
                let (high, low) = (f.smulh_x(left, right), f.mul_x(left, right));
                f.branch_product_overflow(high, low, fail);
                low
            }
            _ => unreachable!("divisions have their own function"),
        };
        self.limit(result, exact, check, present);
        result
    }

    fn of_bits(&mut self, op: Arithmetic, [left, right]: [Val<X>; 2], bounds: [Bounds; 2], check: Option<Check>, present: Option<Val<X>>) -> Val<X> {
        let is_possible = Exact::from(bounds[1]).fits(Bounds::new(0, 63));
        match op {
            Arithmetic::And => self.f.and_x(left, right),
            Arithmetic::Or => self.f.orr_x(left, right),
            Arithmetic::Xor => self.f.eor_x(left, right),
            Arithmetic::ShiftRight => {
                let most = self.f.constant::<X>(63);
                let by = if is_possible { right } else { self.f.select_x(right, Cond::Above, most, most, right) };
                self.f.asr_x_by(left, by)
            }
            _ => {
                let result = self.f.lsl_x_by(left, right);
                let Some(check) = check else { return result };
                // Nothing got lost if moving it back returns the same.
                let back = self.f.asr_x_by(result, right);
                let mut wrong = self.f.eor_x(back, left);
                if !is_possible {
                    let high = self.f.lsr_x(right, 6);
                    wrong = self.f.orr_x(wrong, high);
                }
                // For 0, it doesn't matter how far.
                let zero = self.f.constant::<X>(0);
                let wrong = self.f.select_x(left, Cond::Eq, zero, zero, wrong);
                let wrong = self.if_matters(wrong, check, present);
                self.f.branch_x(wrong, Cond::Ne, zero, self.failures.range);
                self.limit(result, op.range(bounds[0], bounds[1]), check, present);
                result
            }
        }
    }

    fn division(&mut self, op: Arithmetic, [left, right]: [Val<X>; 2], bounds: [Bounds; 2], check: Option<Check>, present: Option<Val<X>>) -> Val<X> {
        let result = match op {
            Arithmetic::Floor | Arithmetic::Modulo => division::rounded_down(self.f, op, left, bounds[1].min),
            _ => division::divided(self.f, op, left, right, bounds[1]),
        };
        let Some(check) = check else { return result };
        let when = check.when.map(|when| self.values[&when].number);
        let matters = both(self.f, present, when);
        let fail_if_zero = |f: &mut Builder, number: Val<X>, fail: Label| {
            // 1 where the check doesn't apply.
            let (zero, one) = (f.constant::<X>(0), f.constant::<X>(1));
            let number = matters.map_or(number, |matters| f.select_x(matters, Cond::Ne, zero, number, one));
            f.branch_zero(number, fail);
        };
        if bounds[1].contains(0) {
            fail_if_zero(self.f, right, self.failures.zero);
        }
        let exact = op.results(bounds[0], bounds[1]);
        if !exact.fits(Bounds::ANY) {
            // Only the smallest number divided by -1 doesn't fit in 64 bits.
            let (min, one) = (self.f.constant::<X>(i64::MIN as u64), self.f.constant::<X>(1));
            let (left, right) = (self.f.eor_x(left, min), self.f.add_x(right, one));
            let either = self.f.orr_x(left, right);
            fail_if_zero(self.f, either, self.failures.range);
        }
        self.limit(result, exact, check, present);
        result
    }

    /// Fails if the number isn't within the limits. `exact` is what it could be.
    fn limit(&mut self, number: Val<X>, exact: Exact, check: Check, present: Option<Val<X>>) {
        let possible = exact.within(Bounds::ANY);
        let when = check.when.map(|when| self.values[&when].number);
        let mut number = number;
        if let Some(matters) = both(self.f, present, when) {
            let (zero, fine) = (self.f.constant::<X>(0), self.f.constant::<X>(0.clamp(check.min, check.max) as u64));
            number = self.f.select_x(matters, Cond::Ne, zero, number, fine);
        }
        for (is_possible, outside, limit) in [(possible.min < check.min, Cond::Lt, check.min), (possible.max > check.max, Cond::Gt, check.max)] {
            if is_possible {
                let limit = self.f.constant::<X>(limit as u64);
                self.f.branch_x(number, outside, limit, self.failures.range);
            }
        }
    }

    /// The number, or 0 if the check doesn't apply.
    fn if_matters(&mut self, number: Val<X>, check: Check, present: Option<Val<X>>) -> Val<X> {
        let when = check.when.map(|when| self.values[&when].number);
        let present = both(self.f, present, when);
        self.or_zero(Scalar { number, present })
    }

    /// `decides` is what makes the result certain if either side has it: true for `OR`, and false for `AND`.
    fn and_or(&mut self, left: Scalar, right: Scalar, decides: bool) -> Scalar {
        let f = &mut *self.f;
        let number = if decides { f.orr_x(left.number, right.number) } else { f.and_x(left.number, right.number) };
        if left.present.is_none() && right.present.is_none() {
            return Scalar { number, present: None };
        }
        let one = f.constant::<X>(1);
        let present = [left, right].map(|side| side.present.unwrap_or(one));
        let mut certain = f.and_x(present[0], present[1]);
        for (side, present) in [left, right].into_iter().zip(present) {
            let has_it = if decides { side.number } else { f.sub_x(one, side.number) };
            let decided = f.and_x(present, has_it);
            certain = f.orr_x(certain, decided);
        }
        // If one side is null, its number can be anything.
        Scalar { number: f.and_x_imm(number, Mask(BitRange { start: 0, len: 1 })), present: Some(certain) }
    }

    fn column(&mut self, column: usize, rest: bool) -> Scalar {
        let Position::Batch { row, .. } = self.position else { unreachable!("groups have no columns") };
        let (Column { ty, pointers }, f) = (self.columns[&column], &mut *self.f);
        let (values, valid) = pointers.get(f, self.input);
        let number = match ty {
            ColumnType::Int32 => f.ldrsw_at(values, row),
            ColumnType::Int64 => f.ldr_x_at(values, row),
            ColumnType::Text => {
                let at = f.add_p_scaled(values, row, 4);
                f.ldr_x(at, if rest { 8 } else { 0 })
            }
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

    /// The number, or 0 if it's null.
    fn or_zero(&mut self, value: Scalar) -> Val<X> {
        let Some(present) = value.present else { return value.number };
        let zero = self.f.constant::<X>(0);
        self.f.select_x(present, Cond::Ne, zero, value.number, zero)
    }

    /// The same as [`hash::hash`].
    fn hash(&mut self, of: &[(Val<X>, ColumnType)], GroupHashing { seed, mask }: GroupHashing) -> Val<X> {
        let f = &mut *self.f;
        let multiplier = f.constant::<X>(hash::MULTIPLIER as u64);
        let mut mixed: Option<Val<X>> = (seed != 0).then(|| f.constant::<X>(seed as u64));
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
        let size = self.made.size;
        let address = if size.is_power_of_two() && size <= 16 {
            f.add_p_scaled(slots, slot, size.ilog2() as usize)
        } else {
            let size = f.constant::<X>(size as u64);
            f.madd_p(slots, slot, size)
        };
        f.set(group, address);
        let mut keys: Vec<Var<X>> = keys.into_iter().map(|key| f.variable(key)).collect();
        self.keep_values(later);

        let f = &mut *self.f;
        let layout = self.made;
        // The second numbers of texts are compared after everything else.
        let rests: Vec<usize> = layout.texts.iter().map(|at| at + 1).filter(|at| *at < layout.keys).collect();
        let is_rest = |at: &usize| rests.contains(at);
        let compare = f.place_here();
        let collision = f.label();
        let fields = &self.made.fields;
        let marker = load(f, group, fields[self.made.marker]);
        if !often_new {
            let (empty, found) = (f.label(), f.label());
            f.branch_zero(marker, empty);
            for at in (0..keys.len()).filter(|at| !is_rest(at)) {
                let other = load(f, group, fields[at]);
                f.branch_x(other, Cond::Ne, keys[at], collision);
            }
            for &at in &rests {
                let other = load(f, group, fields[at]);
                let other = f.variable(other);
                texts::branch_if_different(f, keys[at - 1], [other, keys[at]], false, collision);
            }
            f.place(found);
            self.search = Some(Search { collision, compare, empty: Some(Empty { keys, empty, found }) });
            return;
        }

        // An empty slot and one with the same key are handled the same way, by always storing the key.
        let mut different = None;
        for at in (0..keys.len()).filter(|at| !is_rest(at)) {
            let other = load(f, group, fields[at]);
            let bits = f.eor_x(other, keys[at]);
            different = Some(different.map_or(bits, |different| f.orr_x(different, bits)));
        }
        let zero = f.constant::<X>(0);
        // Without a key, there's only one group.
        let different = different.map_or(zero, |different| f.select_x(marker, Cond::Eq, zero, zero, different));
        let marker = if rests.is_empty() { marker } else { f.variable(marker).fixed() };
        f.branch_not_zero(different, collision);
        for &at in &rests {
            // The group's own copy has to stay there. If the group is new, the text is compared with itself.
            let other = load(f, group, fields[at]);
            let kept = f.select_x(marker, Cond::Eq, zero, keys[at].fixed(), other);
            let kept = f.variable(kept);
            texts::branch_if_different(f, keys[at - 1], [kept, keys[at]], false, collision);
            keys[at] = kept;
        }
        let is_new = f.compare_x(marker, Cond::Eq, zero);
        self.store_key(&keys, is_new);
        self.search = Some(Search { collision, compare, empty: None });
    }

    /// The two numbers of a string.
    fn text(&mut self, text: [Value; 2]) -> [Var<X>; 2] {
        text.map(|value| self.f.variable(self.values[&value].number))
    }

    /// Makes sure that the values that later steps need are still there after new blocks have started. Only variables are.
    fn keep_values(&mut self, later: &[Step]) {
        self.vectors.clear();
        self.dates.clear();
        self.values.retain(|value, _| later.iter().any(|step| step.uses().contains(value)));
        for scalar in self.values.values_mut() {
            scalar.number = self.f.variable(scalar.number).fixed();
            scalar.present = scalar.present.map(|present| self.f.variable(present).fixed());
        }
    }

    /// Replaces the text of the current group if this one is better, or if there's none yet.
    fn raise_text(&mut self, field: usize, value: [Val<X>; 3], largest: bool, later: &[Step]) {
        let [first, rest, room] = value.map(|value| self.f.variable(value));
        self.keep_values(later);
        let (f, group) = (&mut *self.f, self.table.as_ref().unwrap().group);
        let fields: [Field; 3] = self.made.fields[field..][..3].try_into().unwrap();
        let (better, done) = (f.label(), f.label());
        f.branch_zero(room, done);
        let before = fields.map(|field| {
            let number = load(f, group, field);
            f.variable(number)
        });
        f.branch_zero(before[2], better);
        let order = compare_texts(f, [first, rest], [before[0], before[1]]);
        let expected = f.constant::<X>(if largest { 1 } else { -1i64 as u64 });
        f.branch_x(order, Cond::Ne, expected, done);
        f.place(better);
        self.set_text(field, [first.fixed(), rest.fixed(), room.fixed()]);
        self.f.place(done);
    }

    /// Sets the three fields of a text that has a room of its own in the current group.
    fn set_text(&mut self, field: usize, [first, rest, room]: [Val<X>; 3]) {
        let (f, group) = (&mut *self.f, self.table.as_ref().unwrap().group);
        let fields: [Field; 3] = self.made.fields[field..][..3].try_into().unwrap();
        let room = match self.better_texts {
            // It's copied to the group's own room later.
            Some(list) => {
                let before = load(f, group, fields[2]);
                let (zero, one) = (f.constant::<X>(0), f.constant::<X>(1));
                let has_address = texts::has_address(f, first);
                let text = f.add_bytes(group, fields[0].offset);
                f.str_p(text, list, 0);
                let after = f.add_p_scaled(list, has_address, 3);
                f.set(list, after);
                f.select_x(before, Cond::Eq, zero, one, before)
            }
            None => room,
        };
        for (number, field) in [first, rest, room].into_iter().zip(fields) {
            store(f, group, field, number);
        }
    }

    /// See [`Step::IfBetter`].
    fn if_better(&mut self, field: usize, words: &[Value], texts: &[(usize, BestText)], when: Option<Value>, later: &[Step]) {
        let mut own: Vec<Var<X>> = words.iter().map(|word| self.f.variable(self.values[word].number)).collect();
        own.extend(texts.iter().flat_map(|(_, best)| self.text(best.text)));
        let when = when.map(|when| self.f.variable(self.values[&when].number));
        self.keep_values(later);
        let (f, group, fields) = (&mut *self.f, self.table.as_ref().unwrap().group, &self.made.fields);
        let done = f.label();
        self.after_if = Some((done, self.values.clone()));
        if let Some(when) = when {
            f.branch_zero(when, done);
        }
        let mut before = |field: usize| {
            let number = load(f, group, fields[field]);
            f.variable(number)
        };
        let before_words: Vec<Var<X>> = (0..words.len()).map(|word| before(field + word)).collect();
        let before_texts: Vec<_> = texts.iter().map(|(field, best)| (best.after, [before(*field), before(field + 1)], best.descending)).collect();
        // The same as finding out whether the row before is worse than a bound.
        pack::keep_best(f, &before_words, &before_texts, &own, done);
    }

    /// The place of the current row in the table. Groups don't have any, so for these it's always the same.
    fn place_of_row(&mut self) -> Var<X> {
        let first = self.place.expect("it's needed");
        let place = if let Position::Batch { row, .. } = self.position { self.f.add_x(first, row) } else { self.f.get(first) };
        self.f.variable(place)
    }

    /// What a row adds to its group, and whether it does, if that's not certain.
    fn content(&mut self, text: [Value; 2], is_item: bool) -> (Content, Option<Val<X>>) {
        let present = self.values[&text[0]].present;
        let text = self.text(text);
        if is_item { (Content::item(self.f, text, present), None) } else { (Content::text(self.f, text), present) }
    }

    fn append_text(&mut self, field: usize, text: [Value; 2], separator: &ConstantText, is_item: bool, later: &[Step]) {
        let ((content, present), place) = (self.content(text, is_item), self.place_of_row());
        let present = present.map(|present| self.f.variable(present));
        self.keep_values(later);
        let (f, group) = (&mut *self.f, self.table.as_ref().unwrap().group);
        let done = f.label();
        if let Some(present) = present {
            f.branch_zero(present, done);
        }
        let part = f.add_bytes(group, self.made.fields[field].offset);
        let part = f.variable(part);
        self.pieces.expect("there are some").append(f, part, content, place, separator);
        f.jump(done);
        f.place(done);
    }

    /// Stores the key of the current group, and counts it if it's new.
    fn store_key(&mut self, keys: &[Var<X>], is_new: Val<X>) {
        let f = &mut *self.f;
        let &Table { used, group, .. } = self.table.as_ref().unwrap();
        for (key, field) in keys.iter().zip(&self.made.fields) {
            store(f, group, *field, key.fixed());
        }
        let more = f.add_x(used, is_new);
        f.set(used, more);
        let Some(list) = self.new_texts else { return };
        for &at in self.made.texts.iter().filter(|at| **at < self.made.keys) {
            let text = f.add_bytes(group, self.made.fields[at].offset);
            let has_address = texts::has_address(f, keys[at].fixed());
            let is_needed = f.and_x(is_new, has_address);
            // With text in the key, its hash comes first.
            list.write_down(f, text, keys[0].fixed(), is_needed);
        }
    }

    fn rest_of_search(&mut self) {
        let Some(Search { collision, compare, empty }) = self.search.take() else { return };
        let f = &mut *self.f;
        let &Table { slots, end, group, .. } = self.table.as_ref().unwrap();
        f.place(collision);
        let next = f.add_bytes(group, self.made.size);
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
        if let Some(NewTexts { end, .. }) = self.new_texts {
            let (list, count) = (offset_of!(GroupState, new_texts), offset_of!(GroupState, new_text_count));
            texts::store_count(self.f, self.state, end, list, count, size_of::<NewText>());
        }
        if let Some(end) = self.better_texts {
            let (list, count) = (offset_of!(GroupState, better_texts), offset_of!(GroupState, better_text_count));
            texts::store_count(self.f, self.state, end, list, count, size_of::<*mut Bytes>());
        }
        if let Some(output) = self.output {
            self.f.str_p(output, self.state, offset_of!(GroupState, output));
        }
        if let Some(Pieces { next, far, .. }) = self.pieces {
            self.f.str_p(next, self.state, offset_of!(GroupState, pieces));
            self.f.str_p(far, self.state, offset_of!(GroupState, far_pieces));
        }
        if let Some((_, count)) = self.buffer {
            self.f.str_x(count, self.state, offset_of!(GroupState, buffered));
            self.f.str_x(count, self.state, offset_of!(GroupState, passed));
        }
    }
}

/// What has to be added to the sums of products of distances if these are from other numbers than before, see [`merge_spreads`](crate::merge_spreads). `sums` are those of
/// the distances and their products, and `moved` is how much the first ones change.
pub fn changes_of_products(f: &mut Builder, kind: Distances, sums: &[Val<D2>], moved: &[Val<D2>], distances: &[Val<D2>]) -> Vec<Val<D2>> {
    // `(factors[0] + moved) * distance`, plus the next factor, times `distance`, and so on.
    let nested = |f: &mut Builder, value: usize, factors: &[Val<D2>]| {
        factors.iter().fold(moved[value], |sum, factor| {
            let sum = f.fadd_2d(*factor, sum);
            f.fmul_2d(sum, distances[value])
        })
    };
    let twice: Vec<Val<D2>> = sums.iter().map(|sum| f.fadd_2d(*sum, *sum)).collect();
    match kind {
        Distances::Squares => vec![nested(f, 0, &[twice[0]])],
        Distances::Powers => {
            let three = [0, 1].map(|number| f.fadd_2d(twice[number], sums[number]));
            let four = [0, 2].map(|number| f.fadd_2d(twice[number], twice[number]));
            let six = f.fadd_2d(three[1], three[1]);
            vec![nested(f, 0, &[twice[0]]), nested(f, 0, &three), nested(f, 0, &[four[0], six, four[1]])]
        }
        Distances::Pairs => {
            let one = f.fmul_2d(sums[0], distances[1]);
            let factor = f.fadd_2d(sums[1], moved[1]);
            let other = f.fmul_2d(factor, distances[0]);
            vec![nested(f, 0, &[twice[0]]), f.fadd_2d(one, other), nested(f, 1, &[twice[1]])]
        }
    }
}
