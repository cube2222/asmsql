//! Generates the kernels for sorting rows, which are large numbers of one or more words. See
//! [`Order`](crate::Order).
//!
//! What's sorted in the end are small parts of the rows that fit in the cache. To get these, a tree of
//! splitters says which part a row belongs to. A part is sorted by the first digits that differ, and the few
//! rows that are still in the wrong place are then moved one by one.
//!
//! If some keys are strings, rows with the same first bytes go on with the next ones that aren't the same for all
//! of them, 7 at a time. See [`string_word`].

mod texts;
mod tree;

use backend::{Builder, Cond, D2, Function, Label, P, Q, Val, Var, X};
use std::mem::offset_of;
use texts::{copy_texts, insert_texts, load_texts};
pub use texts::{Place, string_word};
use tree::assign_texts;
pub use tree::{KNOWN_TEXTS, KnownText, SplitNode, SplitTree};

/// Rows have a number of words, and the first ones are compared if there's a choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Sorter {
    /// Finds the part that each row belongs to, and counts the rows of each. There are `1 << levels` parts,
    /// and `compared` words in each splitter, one or two. This searches the splitters step by step.
    Assign { words: usize, compared: usize, levels: usize },
    /// The same if splitters have one word and are spread rather evenly, or on a logarithmic scale. This looks at
    /// the first bits of a row, which leave at most `splitters` of them to compare with.
    AssignDirectly { words: usize, splitters: usize, logarithmic: bool },
    /// Moves rows to the parts that were found.
    Distribute { words: usize },
    /// Finds the smallest and largest first word, and whether the rows are in order already.
    Inspect { words: usize },
    /// Copies rows of a single word that are between `least` and `largest` to the output, and counts those that are smaller. The output needs room
    /// for one more than there are.
    KeepBetween,
    /// The same for rows of up to two words that start with the number of a group, with this many bits. The value comes after that, and is all that's
    /// left. Each group has [bounds](GroupBounds) of its own.
    KeepBetweenInGroups { words: usize, bits: usize },
    /// Makes a pair for each row: its first word, and a pointer to it.
    Refer { words: usize },
    /// Copies the rows that pairs point to, in the order of the pairs.
    Gather { words: usize },
    /// Counts how often each value of two digits occurs.
    Count { words: usize },
    /// Moves rows to where they belong by a digit. Those with the same digit stay in their order.
    Scatter { words: usize },
    /// Moves rows that are smaller than the ones before them. It's only fast if that's rare. Returns 0, or 1 if
    /// there was more to move than allowed. Then the rows are in some other order.
    Insert { words: usize, compared: usize },
    /// Returns how many rows at the start have the same bits from the shift on.
    CountSame { words: usize },
    /// Returns how many rows there are before the first one that has the same bits from the shift on as the next.
    CountDifferent { words: usize },
    /// Finds the part that each row belongs to, and counts the rows of each, if some keys are strings. This goes through a
    /// tree of [`SplitNode`]s. `first` is where the string of the first word starts, if it ends with one and the tree
    /// doesn't start after that. If the same strings come again and again, it's faster to remember where some of them went,
    /// see [`KnownText`].
    AssignTexts { words: usize, first: Option<usize>, repeats: bool },
    /// Takes pairs of a word and a pointer to a row, whose strings have the same first `depth` bytes. Finds out how many
    /// bytes are the same in all of them, replaces the words with the [`string_word`] after that, and returns how many
    /// bytes that was.
    LoadTexts,
    /// Sorts such pairs by their strings, moving them one by one. It's only fast for a few of them.
    InsertTexts { descending: bool },
    /// Copies the strings of rows that have an address, and replaces that. Returns how many rows were done before there was
    /// no room left.
    CopyTexts { words: usize },
}

/// What the kernels work with. Each one only uses some of it.
#[repr(C)]
#[derive(Clone, Debug)]
pub struct SortState {
    /// A row is in the part whose number is how many splitters aren't larger.
    ///
    /// For `Assign`, they are a tree with one splitter less than there are parts, level by level, starting at
    /// position 1. For `AssignDirectly`, this has the largest row before each splitter, in order. They start after
    /// as many unused numbers as there are parts, and the largest possible number comes last.
    pub splitters: *const u64,
    /// For each range of rows, the number of its first part, plus how many parts there are. The number of a
    /// range is the distance to `base`, or its [`logarithm`], shifted.
    pub ranges: *const u16,
    /// The part of each row, plus how many parts there are.
    pub parts: *mut u16,
    /// The number of rows of each part, or for each value of the first and then of the second digit. Those of
    /// parts start after as many unused ones.
    pub counts: *mut u32,
    /// Where the next row of a part goes, or the next one with a digit. For parts, this also starts after as
    /// many unused ones.
    pub ends: *mut *mut u64,
    /// Where pairs go.
    pub output: *mut u64,
    /// The lowest bits of the last compared word that don't count.
    pub ignored: u64,
    /// The first words are between these two.
    pub least: u64,
    pub largest: u64,
    /// For each group.
    pub groups: *mut GroupBounds,
    /// The key of the row before the first one, and how often a row was smaller or larger than the one before.
    pub previous: u64,
    pub smaller: u64,
    pub larger: u64,
    /// Which word has the digit, from 0.
    pub digit_word: u64,
    /// Subtracted from a word before looking at its digits, or at its first bits.
    pub base: u64,
    pub shifts: [u64; 2],
    /// The value of the largest digit, or the number of the last range.
    pub mask: u64,
    /// How far rows can be moved in total.
    pub moves: u64,
    /// Where the string is in a row, in bytes, and how many bytes of it are known to be the same as in other rows.
    pub text: u64,
    pub depth: u64,
    /// What the words of strings are combined with: 0, or all bits if the order is descending.
    pub flip: u64,
    /// The root of the tree of splitters.
    pub root: *const SplitNode,
    /// [`KNOWN_TEXTS`] of them, and one more.
    pub known: *mut KnownText,
    /// Where the copies of strings go, and where the room for them ends. After that, there have to be
    /// [`TEXT_SLACK`](crate::TEXT_SLACK) more bytes.
    pub copies: *mut u8,
    pub copies_end: *mut u8,
}

/// Which values of a group are kept, and how many rows it has so far.
#[repr(C, align(64))]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GroupBounds {
    pub least: u64,
    /// The distance from there to the largest one.
    pub range: u64,
    /// How many values are smaller, and how many are between the two.
    pub smaller: u64,
    pub between: u64,
    /// 1 if the latter are copied, and 0 if they are only counted.
    pub keeps: u64,
    /// How many rows the group has.
    pub rows: u64,
}

/// A number that grows about as the logarithm of a distance. It's the same for all distances of more than 63 bits,
/// and starts at 1, because there would be a large gap before it.
pub fn logarithm(distance: u64) -> u64 {
    (distance.min(i64::MAX as u64) as f64).to_bits().saturating_sub(ONE)
}

/// The bits of 1 as a float.
const ONE: u64 = 1f64.to_bits();

/// Takes rows, how many there are, and what it needs.
pub type SortFn = unsafe extern "C" fn(rows: *const u64, count: usize, state: *mut SortState) -> u64;

/// A loop over rows.
struct Loop {
    f: Builder,
    state: Var<P>,
    row: Var<P>,
    left: Var<X>,
    start: Label,
    done: Label,
}

impl Loop {
    /// `before` runs once, before the first row.
    fn new<T>(before: impl FnOnce(&mut Builder, Var<P>) -> T) -> (Loop, T) {
        let mut f = Builder::new();
        let (row, left, state) = (f.parameter(), f.parameter(), f.parameter());
        let values = before(&mut f, state);
        let done = f.label();
        f.branch_zero(left, done);
        let start = f.place_here();
        (Loop { f, state, row, left, start, done }, values)
    }

    /// Continues with the next row. What comes after the loop can still use its variables.
    fn next(&mut self, words: usize) {
        let next = self.f.add_bytes(self.row, words * 8);
        self.f.set(self.row, next);
        let left = self.f.sub_x_imm(self.left, 1);
        self.f.set(self.left, left);
        self.f.branch_not_zero(self.left, self.start);
        self.f.place(self.done);
    }

    fn finish(mut self) -> Function {
        let done = self.f.constant(0);
        self.f.ret(done);
        self.f.finish()
    }
}

fn number(f: &mut Builder, state: Var<P>, field: usize) -> Var<X> {
    let number = f.ldr_x(state, field);
    f.variable(number)
}

fn pointer(f: &mut Builder, state: Var<P>, field: usize) -> Var<P> {
    let pointer = f.ldr_p(state, field);
    f.variable(pointer)
}

impl Sorter {
    pub fn generate(self) -> Function {
        match self {
            Sorter::Assign { words, compared, levels } => assign(words, compared, levels),
            Sorter::AssignDirectly { words, splitters, logarithmic } => assign_directly(words, splitters, logarithmic),
            Sorter::CountSame { words } => count_same(words),
            Sorter::CountDifferent { words } => count_different(words),
            Sorter::AssignTexts { words, first, repeats } => assign_texts(words, first.map(|at| (at, repeats))),
            Sorter::LoadTexts => load_texts(),
            Sorter::InsertTexts { descending } => insert_texts(descending),
            Sorter::CopyTexts { words } => copy_texts(words),
            Sorter::Distribute { words } => distribute(words),
            Sorter::Inspect { words } => inspect(words),
            Sorter::KeepBetween => keep_between(),
            Sorter::KeepBetweenInGroups { words, bits } => keep_between_in_groups(words, bits),
            Sorter::Refer { words } => refer(words),
            Sorter::Gather { words } => gather(words),
            Sorter::Count { words } => count(words),
            Sorter::Scatter { words } => scatter(words),
            Sorter::Insert { words, compared } => insert(words, compared),
        }
    }
}

fn assign(words: usize, compared: usize, levels: usize) -> Function {
    let (mut l, (splitters, parts, counts)) = Loop::new(|f, state| {
        let splitters = pointer(f, state, offset_of!(SortState, splitters));
        (splitters, pointer(f, state, offset_of!(SortState, parts)), pointer(f, state, offset_of!(SortState, counts)))
    });
    let f = &mut l.f;
    let mut part: Val<X> = f.constant(1);
    if compared == 1 {
        let word = f.ldr_x(l.row, 0);
        for _ in 0..levels {
            let splitter = f.ldr_x_at(splitters, part);
            part = f.descend_x(part, word, splitter);
        }
    } else {
        let (high, low) = f.ldp_x(l.row, 0);
        for _ in 0..levels {
            let splitter = f.add_p_scaled(splitters, part, 4);
            let (splitter_high, splitter_low) = f.ldp_x(splitter, 0);
            part = f.descend_xx(part, high, low, splitter_high, splitter_low);
        }
    }
    f.strh(part, parts, 0);
    let next = f.add_p_imm(parts, 2);
    f.set(parts, next);
    add_one(f, counts, part);
    l.next(words);
    l.finish()
}

fn assign_directly(words: usize, splitters: usize, logarithmic: bool) -> Function {
    let (mut l, (all, parts, counts, ranges, base, shift, last)) = Loop::new(|f, state| {
        (
            pointer(f, state, offset_of!(SortState, splitters)),
            pointer(f, state, offset_of!(SortState, parts)),
            pointer(f, state, offset_of!(SortState, counts)),
            pointer(f, state, offset_of!(SortState, ranges)),
            number(f, state, offset_of!(SortState, base)),
            number(f, state, offset_of!(SortState, shifts)),
            number(f, state, offset_of!(SortState, mask)),
        )
    });
    let f = &mut l.f;
    let word = f.ldr_x(l.row, 0);
    let mut distance = f.sub_or_zero_x(word, base);
    if logarithmic {
        let largest = f.constant::<X>(i64::MAX as u64);
        let small = f.select_x(distance, Cond::Below, largest, distance, largest);
        let bits = f.float_bits(small);
        let one = f.constant::<X>(ONE);
        distance = f.sub_or_zero_x(bits, one);
    }
    let range = f.lsr_x_by(distance, shift);
    let range = f.select_x(range, Cond::Below, last, range, last);
    let mut part = f.ldrh_at(ranges, range);
    for _ in 0..splitters {
        let before = f.ldr_x_at(all, part);
        part = f.add_if_above_x(part, word, before);
    }
    f.strh(part, parts, 0);
    let next = f.add_p_imm(parts, 2);
    f.set(parts, next);
    add_one(f, counts, part);
    l.next(words);
    l.finish()
}

fn add_one(f: &mut Builder, counts: Var<P>, at: Val<X>) {
    let before = f.ldr_w_at(counts, at);
    let after = f.add_x_imm(before, 1);
    f.str_w_at(after, counts, at);
}

fn distribute(words: usize) -> Function {
    let (mut l, (parts, ends)) =
        Loop::new(|f, state| (pointer(f, state, offset_of!(SortState, parts)), pointer(f, state, offset_of!(SortState, ends))));
    let f = &mut l.f;
    let part = f.ldurh(parts, 0);
    let next = f.add_p_imm(parts, 2);
    f.set(parts, next);
    let end = f.ldr_p_at(ends, part);
    copy(f, l.row, end, words);
    let end = f.add_bytes(end, words * 8);
    f.str_p_at(end, ends, part);
    l.next(words);
    l.finish()
}

/// Rows have at most 4,095 words, which loads and stores can reach.
fn copy(f: &mut Builder, from: Var<P>, to: Val<P>, words: usize) {
    let mut at = 0;
    while words - at >= 4 && at * 8 <= 1000 {
        let (a, b) = f.ldp_q(from, at * 8);
        f.stp_q(a, b, to, at * 8);
        at += 4;
    }
    while words - at >= 2 {
        let two: Val<Q> = f.ldr_q(from, at * 8);
        f.str_q(two.cast::<D2>(), to, at * 8);
        at += 2;
    }
    if at < words {
        let one = f.ldr_x(from, at * 8);
        f.str_x(one, to, at * 8);
    }
}

fn inspect(words: usize) -> Function {
    let (mut l, (least, largest, previous, smaller, larger, ignored)) = Loop::new(|f, state| {
        (
            number(f, state, offset_of!(SortState, least)),
            number(f, state, offset_of!(SortState, largest)),
            number(f, state, offset_of!(SortState, previous)),
            number(f, state, offset_of!(SortState, smaller)),
            number(f, state, offset_of!(SortState, larger)),
            number(f, state, offset_of!(SortState, ignored)),
        )
    });
    let f = &mut l.f;
    let word = f.ldr_x(l.row, 0);
    let new = f.select_x(word, Cond::Below, least, word, least);
    f.set(least, new);
    let new = f.select_x(word, Cond::Above, largest, word, largest);
    f.set(largest, new);
    let key = f.lsr_x_by(word, ignored);
    for (count, cond) in [(smaller, Cond::Below), (larger, Cond::Above)] {
        let one = f.compare_x(key, cond, previous);
        let more = f.add_x(count, one);
        f.set(count, more);
    }
    f.set(previous, key);
    l.next(words);
    let (f, state) = (&mut l.f, l.state);
    f.str_x(least, state, offset_of!(SortState, least));
    f.str_x(largest, state, offset_of!(SortState, largest));
    f.str_x(previous, state, offset_of!(SortState, previous));
    f.str_x(smaller, state, offset_of!(SortState, smaller));
    f.str_x(larger, state, offset_of!(SortState, larger));
    l.finish()
}

fn keep_between() -> Function {
    let (mut l, (least, largest, smaller, output)) = Loop::new(|f, state| {
        let numbers = [offset_of!(SortState, least), offset_of!(SortState, largest), offset_of!(SortState, smaller)].map(|field| number(f, state, field));
        (numbers[0], numbers[1], numbers[2], pointer(f, state, offset_of!(SortState, output)))
    });
    let f = &mut l.f;
    let word = f.ldr_x(l.row, 0);
    // Written in any case, but only kept if the next one goes somewhere else.
    f.str_x(word, output, 0);
    let (distance, range) = (f.sub_x(word, least), f.sub_x(largest, least));
    let is_between = f.compare_x(distance, Cond::BelowEq, range);
    let next = f.add_p_scaled(output, is_between, 3);
    f.set(output, next);
    let is_smaller = f.compare_x(word, Cond::Below, least);
    let more = f.add_x(smaller, is_smaller);
    f.set(smaller, more);
    l.next(1);
    l.f.str_p(output, l.state, offset_of!(SortState, output));
    l.f.str_x(smaller, l.state, offset_of!(SortState, smaller));
    l.finish()
}

fn keep_between_in_groups(words: usize, bits: usize) -> Function {
    let (mut l, (groups, output)) = Loop::new(|f, state| (pointer(f, state, offset_of!(SortState, groups)), pointer(f, state, offset_of!(SortState, output))));
    let f = &mut l.f;
    let first = f.ldr_x(l.row, 0);
    // Written in any case, as above.
    f.str_x(first, output, 0);
    let (group, mut value) = (f.lsr_x(first, 64 - bits), f.lsl_x(first, bits));
    if words == 2 {
        let second = f.ldr_x(l.row, 8);
        f.str_x(second, output, 8);
        let rest = f.lsr_x(second, 64 - bits);
        value = f.orr_x(value, rest);
    }
    let offset = f.lsl_x(group, size_of::<GroupBounds>().ilog2() as usize);
    let bounds = f.add_p(groups, offset);
    let (least, range) = f.ldp_x(bounds, offset_of!(GroupBounds, least));
    let (smaller, between) = f.ldp_x(bounds, offset_of!(GroupBounds, smaller));
    let (keeps, rows) = f.ldp_x(bounds, offset_of!(GroupBounds, keeps));
    let distance = f.sub_x(value, least);
    let is_between = f.compare_x(distance, Cond::BelowEq, range);
    let is_smaller = f.compare_x(value, Cond::Below, least);
    let (smaller, between) = (f.add_x(smaller, is_smaller), f.add_x(between, is_between));
    f.stp_x(smaller, between, bounds, offset_of!(GroupBounds, smaller));
    let rows = f.add_x_imm(rows, 1);
    f.str_x(rows, bounds, offset_of!(GroupBounds, rows));
    let keeps_order = f.and_x(is_between, keeps);
    let next = f.add_p_scaled(output, keeps_order, if words == 2 { 4 } else { 3 });
    f.set(output, next);
    l.next(words);
    l.f.str_p(output, l.state, offset_of!(SortState, output));
    l.finish()
}

fn refer(words: usize) -> Function {
    let (mut l, output) = Loop::new(|f, state| pointer(f, state, offset_of!(SortState, output)));
    let f = &mut l.f;
    let word = f.ldr_x(l.row, 0);
    f.str_x(word, output, 0);
    f.str_p(l.row, output, 8);
    let next = f.add_p_imm(output, 16);
    f.set(output, next);
    l.next(words);
    l.f.str_p(output, l.state, offset_of!(SortState, output));
    l.finish()
}

fn gather(words: usize) -> Function {
    let (mut l, output) = Loop::new(|f, state| pointer(f, state, offset_of!(SortState, output)));
    let f = &mut l.f;
    let from = f.ldr_p(l.row, 8);
    let from = f.variable(from);
    copy(f, from, output.fixed(), words);
    let next = f.add_bytes(output, words * 8);
    f.set(output, next);
    l.next(2);
    l.finish()
}

/// How far to shift for a digit, and what else it takes to get it.
struct Digit {
    base: Var<X>,
    shift: Var<X>,
    mask: Var<X>,
}

impl Digit {
    fn new(f: &mut Builder, state: Var<P>, number_of_digit: usize) -> Digit {
        Digit {
            base: number(f, state, offset_of!(SortState, base)),
            shift: number(f, state, offset_of!(SortState, shifts) + number_of_digit * 8),
            mask: number(f, state, offset_of!(SortState, mask)),
        }
    }

    /// All bits from the shift on.
    fn bits(&self, f: &mut Builder, word: Val<X>) -> Val<X> {
        let distance = f.sub_x(word, self.base);
        f.lsr_x_by(distance, self.shift)
    }

    fn of(&self, f: &mut Builder, word: Val<X>) -> Val<X> {
        let digit = self.bits(f, word);
        f.and_x(digit, self.mask)
    }
}

fn count(words: usize) -> Function {
    let (mut l, (digits, first, second)) = Loop::new(|f, state| {
        let digits = [Digit::new(f, state, 0), Digit::new(f, state, 1)];
        let first = pointer(f, state, offset_of!(SortState, counts));
        let values = f.add_x_imm(digits[0].mask, 1);
        let second = f.add_p_scaled(first, values, 2);
        (digits, first, f.variable(second))
    });
    let f = &mut l.f;
    let word = f.ldr_x(l.row, 0);
    for (digit, counts) in digits.iter().zip([first, second]) {
        let digit = digit.of(f, word);
        add_one(f, counts, digit);
    }
    l.next(words);
    l.finish()
}

fn scatter(words: usize) -> Function {
    let (mut l, (digit, digit_word, ends)) = Loop::new(|f, state| {
        let digit = Digit::new(f, state, 0);
        (digit, number(f, state, offset_of!(SortState, digit_word)), pointer(f, state, offset_of!(SortState, ends)))
    });
    let f = &mut l.f;
    let word = f.ldr_x_at(l.row, digit_word);
    let digit = digit.of(f, word);
    let end = f.ldr_p_at(ends, digit);
    copy(f, l.row, end, words);
    let end = f.add_bytes(end, words * 8);
    f.str_p_at(end, ends, digit);
    l.next(words);
    l.finish()
}

fn count_same(words: usize) -> Function {
    let (mut l, (digit, first, rows)) = Loop::new(|f, state| {
        let digit = Digit::new(f, state, 0);
        let first = f.ldr_p(state, offset_of!(SortState, output));
        let first = f.ldr_x(first, 0);
        let first = digit.bits(f, first);
        let zero = f.mov_x_imm(0);
        (digit, f.variable(first), f.variable(zero))
    });
    let f = &mut l.f;
    let word = f.ldr_x(l.row, 0);
    let bits = digit.bits(f, word);
    f.branch_x(bits, Cond::Ne, first, l.done);
    let more = f.add_x_imm(rows, 1);
    f.set(rows, more);
    l.next(words);
    let rows = l.f.get(rows);
    l.f.ret(rows);
    l.f.finish()
}

fn count_different(words: usize) -> Function {
    let (mut l, (digit, previous, rows)) = Loop::new(|f, state| {
        let digit = Digit::new(f, state, 0);
        let none = f.mov_x_imm(0);
        // The first row has nothing before it, so this has to be different.
        let first = f.ldr_p(state, offset_of!(SortState, output));
        let first = f.ldr_x(first, 0);
        let first = digit.bits(f, first);
        let other = f.sub_x_imm(first, 1);
        (digit, f.variable(other), f.variable(none))
    });
    let f = &mut l.f;
    let word = f.ldr_x(l.row, 0);
    let bits = digit.bits(f, word);
    let found = f.label();
    f.branch_x(bits, Cond::Eq, previous, found);
    f.set(previous, bits);
    let more = f.add_x_imm(rows, 1);
    f.set(rows, more);
    l.next(words);
    let f = &mut l.f;
    let all = f.get(rows);
    f.ret(all);
    f.place(found);
    let before = f.sub_x_imm(rows, 1);
    f.ret(before);
    l.f.finish()
}

/// The words of a row, of which the first ones are compared.
struct Row {
    words: Vec<Val<X>>,
    compared: usize,
}

impl Row {
    fn load(f: &mut Builder, from: Var<P>, words: usize, compared: usize) -> Row {
        let words = if words == 1 {
            vec![f.ldr_x(from, 0)]
        } else {
            let (a, b) = f.ldp_x(from, 0);
            vec![a, b]
        };
        Row { words, compared }
    }

    fn store(&self, f: &mut Builder, to: impl backend::Argument<P>) {
        match self.words[..] {
            [word] => f.str_x(word, to, 0),
            [a, b] => f.stp_x(a, b, to, 0),
            _ => unreachable!("larger rows aren't moved"),
        }
    }

    /// The words that are compared, without the bits that don't count.
    fn key(&self, f: &mut Builder, ignored: Var<X>) -> Vec<Val<X>> {
        let last = f.lsr_x_by(self.words[self.compared - 1], ignored);
        [&self.words[..self.compared - 1], &[last]].concat()
    }
}

/// 1 if the first key is smaller, else 0.
fn is_smaller(f: &mut Builder, a: &[Val<X>], b: &[Val<X>]) -> Val<X> {
    match (a, b) {
        (&[a], &[b]) => f.compare_x(a, Cond::Below, b),
        (&[a, b], &[c, d]) => f.is_below_xx(a, b, c, d),
        _ => unreachable!("one or two words are compared"),
    }
}

fn insert(words: usize, compared: usize) -> Function {
    let ((mut l, (ignored, moves, previous)), size) = (
        Loop::new(|f, state| {
            let previous: Vec<Var<X>> = (0..compared).map(|_| { let zero = f.mov_x_imm(0); f.variable(zero) }).collect();
            (number(f, state, offset_of!(SortState, ignored)), number(f, state, offset_of!(SortState, moves)), previous)
        }),
        words * 8,
    );
    let (misplaced, next) = (l.f.label(), l.f.label());
    let fixed = |variables: &[Var<X>]| variables.iter().map(|v| v.fixed()).collect::<Vec<_>>();
    let f = &mut l.f;
    let row = Row::load(f, l.row, words, compared);
    let key = row.key(f, ignored);
    let smaller = is_smaller(f, &key, &fixed(&previous));
    f.branch_not_zero(smaller, misplaced);
    previous.iter().zip(&key).for_each(|(previous, key)| f.set(*previous, *key));
    f.place(next);
    l.next(words);

    let (f, state) = (&mut l.f, l.state);
    let done = f.constant::<X>(0);
    f.ret(done);

    // The rows before this one move up until its place is free. The first row is never smaller than the zeros
    // that it's compared with, but there's nothing before the start to stop at.
    f.place(misplaced);
    let row = Row::load(f, l.row, words, compared);
    let key = row.key(f, ignored);
    let key: Vec<Var<X>> = key.into_iter().map(|key| f.variable(key)).collect();
    let moved = Row { words: row.words.iter().map(|word| f.variable(*word).fixed()).collect(), compared };
    let place = f.get(l.row);
    let place = f.variable(place);
    let first = f.ldr_p(state, offset_of!(SortState, output));
    let first = f.variable(first);
    let (move_up, found, too_many) = (f.label(), f.label(), f.label());
    f.place(move_up);
    let before = f.sub_p_imm(place, size);
    let before = f.variable(before);
    let row = Row::load(f, before, words, compared);
    row.store(f, place);
    let copied = f.get(before);
    f.set(place, copied);
    let fewer = f.sub_x_imm(moves, 1);
    f.set(moves, fewer);
    f.branch_zero(moves, too_many);
    let distance = f.distance(place, first);
    f.branch_zero(distance, found);
    let before = f.sub_p_imm(place, size);
    let before = f.variable(before);
    let row = Row::load(f, before, words, compared);
    let other = row.key(f, ignored);
    let smaller = is_smaller(f, &fixed(&key), &other);
    f.branch_not_zero(smaller, move_up);
    f.place(found);
    moved.store(f, place);
    f.jump(next);

    f.place(too_many);
    moved.store(f, place);
    let failed = f.constant::<X>(1);
    f.ret(failed);
    l.f.finish()
}
