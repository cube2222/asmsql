//! Generates the kernels that find keys in the stored tables of joins, a batch of them at once.
//!
//! Each one consists of small loops over the whole batch. None of these has a branch that depends on whether a key has a match,
//! because the CPU couldn't predict it. So a lookup takes about the same time for any share of matches. It also means that the CPU
//! can wait for the memory of many keys at the same time.
//!
//! In a hash table, a key belongs to a small bucket, or to the next one that isn't full. A kernel compares it with everything in a
//! bucket at once, and only goes on with the few keys whose bucket is full. There are two kinds of hash tables:
//!
//! - If a key is a single number, buckets have the keys themselves. So most lookups only need a single cache line.
//! - Otherwise, they have a part of the hash of each key. In the end, the keys themselves are compared, which are nearly always the
//!   same.
//!
//! If several rows have the same key, another kernel makes a list of all of them.

use crate::{SHORT_TEXT, generate::{active_lanes, branch_if_different}, hash::TextHash};
use backend::{BitRange, Builder, Cond, D2, Function, Label, Mask, P, S4, Val, Var, X};
use std::mem::offset_of;

/// What a key looks like, and how it's hashed.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct KeyShape {
    /// How many numbers it has.
    pub width: usize,
    /// Which of them are the first one of a string. The second one comes right after it.
    pub texts: Vec<usize>,
    /// Which bits of the hashes to use. Anything but all of them is only for tests.
    pub hash_mask: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum KeyFinder {
    /// For tables that have every number from the smallest key to the largest one. There has to be room for 4 more keys after the last
    /// one, which are overwritten.
    Range,
    /// Finds out which numbers exist, and how many smaller ones there are.
    Bitmap,
    /// Calculates the hashes of keys, and gets their buckets into the cache.
    Hash(KeyShape),
    /// Looks up keys in a hash table, given their hashes.
    Slots(KeyShape),
    /// The same, but only for those that passed the filter.
    PassedSlots(KeyShape),
    /// Looks up keys with a single number in a hash table that has these numbers, given their hashes.
    Keys,
    PassedKeys,
    /// For keys whose matches are known already. In place of the stored keys, there's a 32-bit number for each of them, which is one more than the number of its match, or 0 if there's none. The
    /// same goes for up to 3 after the last one.
    Known,
    /// Checks hashes with a Bloom filter, and makes a list of the keys that could be in the table. The words of the filter are in place
    /// of the slots.
    Filter,
}

/// What the kernels work with. Each one only uses some of it.
#[repr(C)]
#[derive(Clone, Debug)]
pub struct KeyState {
    /// The numbers of the keys to look up, one key after the other.
    pub keys: *const i64,
    pub hashes: *mut u64,
    /// For each key that was found, its number in the table. Others can have any number. Like for the next one, there has to be room
    /// for 8 more.
    pub matches: *mut u32,
    /// The numbers of the keys that were found.
    pub found: *mut u32,
    /// The smallest key, and how many numbers there are up to the largest one.
    pub min: i64,
    pub range: u64,
    /// For every 64 numbers from the smallest key on, a bit for each one that exists, and how many there are before these, minus 1.
    /// One more follows where nothing exists.
    pub words: *const [u64; 2],
    /// The slots of a hash table, which are 0 if they are empty. Otherwise, the high half is the one of the hash, and the low half the
    /// number of the key plus 1. The slots of a bucket are filled from the first to the last one.
    ///
    /// For [`KeyFinder::Keys`], they are [`KeyBucket`]s.
    pub slots: *const u64,
    /// The number of slots minus 1, or how many 64-bit numbers all buckets have, minus 1.
    pub mask: u64,
    /// A number that isn't a key of the table.
    pub none: i64,
    /// The keys in the table, by their number.
    pub stored: *const i64,
    /// How many keys passed the filter. Their numbers are where those of found keys go later.
    pub passed: u64,
}

/// The bits of a word that belong to a key in the Bloom filter in front of a hash table, given its hash. The last bits of the hash say
/// which word it is.
pub fn filter_bits(hash: u64) -> u64 {
    FILTER_SHIFTS.iter().fold(0, |bits, shift| bits | 1 << (hash >> shift & 63))
}

const FILTER_SHIFTS: [usize; 4] = [32, 38, 44, 50];

/// How many slots a bucket has.
pub const BUCKET: usize = 4;

/// How many keys fit into a [`KeyBucket`].
pub const KEYS_IN_BUCKET: usize = 5;

/// A cache line with some keys and their numbers. The first ones come first.
#[repr(C, align(64))]
#[derive(Clone, Copy, Debug, Default)]
pub struct KeyBucket {
    /// Combined with [`KeyState::none`], so that they are 0 if there's nothing.
    pub keys: [u64; KEYS_IN_BUCKET],
    /// The number of the last key plus 1, and then those of the others.
    pub last: u32,
    pub unused: u32,
    pub first: [u32; KEYS_IN_BUCKET - 1],
}

/// How many 64-bit numbers that is.
const BUCKET_WORDS: usize = size_of::<KeyBucket>() / 8;

/// Takes the state and the number of keys, which can't be 0. Returns how many of them were found, unless it only calculates hashes.
pub type KeyFindFn = unsafe extern "C" fn(state: *mut KeyState, count: usize) -> u64;

/// The first digits of pi.
const SEED: u64 = 0x243f_6a88_85a3_08d3;
/// Others spread some kinds of keys less evenly, such as multiples of a number.
const MULTIPLIER: u64 = 0x2545_f491_4f6c_dd1d;

/// A simple version of the hash for keys without strings.
pub fn hash_key(key: &[i64]) -> u64 {
    key.iter().fold(SEED, |hash, number| {
        let product = (hash ^ *number as u64) as u128 * MULTIPLIER as u128;
        product as u64 ^ (product >> 64) as u64
    })
}

impl KeyFinder {
    pub fn generate(&self) -> Function {
        match self {
            KeyFinder::Range => range(),
            KeyFinder::Bitmap => bitmap(),
            KeyFinder::Known => known(),
            KeyFinder::Hash(shape) => hash(shape),
            KeyFinder::Slots(shape) => slots(shape, false),
            KeyFinder::PassedSlots(shape) => slots(shape, true),
            KeyFinder::Keys => keys(false),
            KeyFinder::PassedKeys => keys(true),
            KeyFinder::Filter => filter(),
        }
    }
}

/// What [`copy_matches`] works with.
#[repr(C)]
#[derive(Clone, Debug)]
pub struct CopyState {
    /// The numbers of some keys.
    pub keys: *const u32,
    pub count: u64,
    /// Which one of them comes next, and the next one of its rows.
    pub at: u64,
    pub row: u64,
    /// Where the rows of each key in the table start, and the end of the last ones.
    pub starts: *const u32,
    /// For each row of a match, which of the keys it's for, and the row. These need room for 8 more than there may be.
    pub copies: *mut u32,
    pub rows: *mut u32,
    /// How many rows there may be, which can't be 0.
    pub room: u64,
}

/// Takes the state, and returns how many rows there are. They are fewer than there may be if that's all of them.
pub type CopyFn = unsafe extern "C" fn(state: *mut CopyState) -> u64;

/// Generates the kernel that makes a list of all rows with some keys. Most keys usually have only a few rows, and how many can't be
/// predicted. So it always writes 8 rows, and then goes on after as many as there really are.
pub fn copy_matches() -> Function {
    const AT_ONCE: usize = 8;
    let mut f = Builder::new();
    let state = f.parameter::<P>();
    let [keys, starts, copies, rows] = [offset_of!(CopyState, keys), offset_of!(CopyState, starts), offset_of!(CopyState, copies), offset_of!(CopyState, rows)]
        .map(|field| pointer(&mut f, state, field));
    let [count, at, row, room] = [offset_of!(CopyState, count), offset_of!(CopyState, at), offset_of!(CopyState, row), offset_of!(CopyState, room)]
        .map(|field| number(&mut f, state, field));
    let (len, done, next, many, no_room) = (zero(&mut f), f.label(), f.label(), f.label(), f.label());
    let (end, new) = (f.uninitialized::<X>(), f.uninitialized::<X>());
    // Writes some rows for the current key, after those that are there already.
    let write = |f: &mut Builder, row: Var<X>, len: Var<X>| {
        let key = f.dup_4s(at);
        let first = f.dup_4s(row);
        let to = [copies, rows].map(|list| f.add_p_scaled(list, len, 2));
        f.stp_q(key, key, to[0], 0);
        let numbers = [[0, 1, 2, 3], [4, 5, 6, 7]].map(|numbers| {
            let numbers = f.constant::<S4>(numbers);
            f.add_4s(first, numbers)
        });
        f.stp_q(numbers[0], numbers[1], to[1], 0);
    };
    let start = f.place_here();
    let key = f.ldr_w_at(keys, at);
    let key = f.add_x_imm(key, 1);
    let to = f.ldr_w_at(starts, key);
    f.set(end, to);
    let new_len = f.sub_x(end, row);
    let new_len = f.add_x(len, new_len);
    f.set(new, new_len);
    f.branch_x(new, Cond::Above, room, no_room);
    write(&mut f, row, len);
    let written = f.add_x_imm(len, AT_ONCE);
    f.branch_x(written, Cond::Below, new, many);

    f.place(next);
    f.set(len, new.fixed());
    let after = f.add_x_imm(at, 1);
    f.set(at, after);
    f.branch_x(at, Cond::AboveEq, count, done);
    let key = f.ldr_w_at(keys, at);
    let first = f.ldr_w_at(starts, key);
    f.set(row, first);
    f.jump(start);

    // The rest of the rows, if there are more than 8.
    f.place(many);
    let more = f.place_here();
    for var in [row, len] {
        let after = f.add_x_imm(var, AT_ONCE);
        f.set(var, after);
    }
    write(&mut f, row, len);
    let written = f.add_x_imm(len, AT_ONCE);
    f.branch_x(written, Cond::Below, new, more);
    f.jump(next);

    // Only some rows of the last key fit.
    f.place(no_room);
    let last = f.place_here();
    let full = f.label();
    f.branch_x(len, Cond::AboveEq, room, full);
    write(&mut f, row, len);
    for var in [row, len] {
        let after = f.add_x_imm(var, AT_ONCE);
        f.set(var, after);
    }
    f.jump(last);
    f.place(full);
    let too_many = f.sub_x(len, room);
    let first = f.sub_x(row, too_many);
    f.set(row, first);
    let all = f.get(room);
    f.set(len, all);

    f.place(done);
    f.str_x(at, state, offset_of!(CopyState, at));
    f.str_x(row, state, offset_of!(CopyState, row));
    let len = f.get(len);
    f.ret(len);
    f.finish()
}

fn pointer(f: &mut Builder, state: Var<P>, field: usize) -> Var<P> {
    let pointer = f.ldr_p(state, field);
    f.variable(pointer)
}

fn number(f: &mut Builder, state: Var<P>, field: usize) -> Var<X> {
    let number = f.ldr_x(state, field);
    f.variable(number)
}

fn zero(f: &mut Builder) -> Var<X> {
    let zero = f.mov_x_imm(0);
    f.variable(zero)
}

fn advance(f: &mut Builder, pointer: Var<P>, by: usize) {
    let next = f.add_bytes(pointer, by);
    f.set(pointer, next);
}

/// Repeats something for the numbers from 0 to a count, which can't be 0.
fn count_up(f: &mut Builder, count: Var<X>, body: impl FnOnce(&mut Builder, Var<X>)) {
    let i = zero(f);
    let start = f.place_here();
    body(f, i);
    let next = f.add_x_imm(i, 1);
    f.set(i, next);
    f.branch_x(i, Cond::Below, count, start);
}

/// Appends the number of a key to a list, if something is 1 and not 0.
fn append(f: &mut Builder, list: Var<P>, len: Var<X>, number: Var<X>, is_needed: Val<X>) {
    f.str_w_at(number, list, len);
    let next = f.add_x(len, is_needed);
    f.set(len, next);
}

/// Appends the numbers of 4 keys to a list, or of some of them.
struct Appender {
    list: Var<P>,
    bytes: Var<X>,
    numbers: Var<S4>,
}

impl Appender {
    fn new(f: &mut Builder, list: Var<P>) -> Appender {
        let first = f.constant::<S4>([0, 1, 2, 3]);
        Appender { list, bytes: zero(f), numbers: f.variable(first) }
    }

    fn append(&self, f: &mut Builder, active: Val<S4>) {
        let (order, count) = active_lanes(f, active);
        let numbers = f.tbl_16b(self.numbers.fixed().cast(), order.cast());
        f.str_q_byte(numbers, self.list, self.bytes);
        let bytes = f.add_x_lsl(self.bytes, count, 2);
        f.set(self.bytes, bytes);
        let step = f.constant::<S4>([4; 4]);
        let next = f.add_4s(self.numbers, step);
        f.set(self.numbers, next);
    }

    fn len(&self, f: &mut Builder) -> Val<X> {
        f.lsr_x(self.bytes, 2)
    }
}

fn range() -> Function {
    let mut f = Builder::new();
    let (state, left) = (f.parameter::<P>(), f.parameter::<X>());
    let (key, out) = (pointer(&mut f, state, offset_of!(KeyState, keys)), pointer(&mut f, state, offset_of!(KeyState, matches)));
    let found = pointer(&mut f, state, offset_of!(KeyState, found));
    let (min, range) = (f.ldr_x(state, offset_of!(KeyState, min)), f.ldr_x(state, offset_of!(KeyState, range)));
    // Those after the end aren't in the table, because it never has all 64-bit numbers.
    let none = f.add_x(min, range);
    let none = f.dup_2d(none);
    let end = f.add_p_scaled(key, left, 3);
    f.stp_q(none, none, end, 0);
    let largest = f.sub_x_imm(range, 1);
    let (min, largest) = (f.dup_2d(min), f.dup_2d(largest));
    let (min, largest) = (f.variable(min), f.variable(largest));
    let found = Appender::new(&mut f, found);

    let start = f.place_here();
    let (a, b) = f.ldp_q(key, 0);
    let [a, b] = [a, b].map(|keys| f.sub_2d(keys.cast(), min));
    let numbers = f.uzp1_4s(a.cast(), b.cast());
    f.str_q(numbers, out, 0);
    let [a, b] = [a, b].map(|numbers| f.cmhs_2d(largest, numbers));
    let exist = f.uzp1_4s(a.cast(), b.cast());
    found.append(&mut f, exist);
    advance(&mut f, key, 4 * 8);
    advance(&mut f, out, 4 * 4);
    let fewer = f.sub_x_imm(left, 4);
    f.set(left, fewer);
    f.branch_x_imm(left, Cond::Gt, 0, start);

    let count = found.len(&mut f);
    f.ret(count);
    f.finish()
}

fn known() -> Function {
    let mut f = Builder::new();
    let (state, left) = (f.parameter::<P>(), f.parameter::<X>());
    let [known, matches, found] = [offset_of!(KeyState, stored), offset_of!(KeyState, matches), offset_of!(KeyState, found)].map(|field| pointer(&mut f, state, field));
    let found = Appender::new(&mut f, found);

    let start = f.place_here();
    let numbers = f.ldr_q(known, 0).cast();
    let one = f.constant::<S4>([1; 4]);
    let less = f.sub_4s(numbers, one);
    f.str_q(less, matches, 0);
    let exist = f.cmtst_4s(numbers, numbers);
    found.append(&mut f, exist);
    advance(&mut f, known, 4 * 4);
    advance(&mut f, matches, 4 * 4);
    let fewer = f.sub_x_imm(left, 4);
    f.set(left, fewer);
    f.branch_x_imm(left, Cond::Gt, 0, start);

    let count = found.len(&mut f);
    f.ret(count);
    f.finish()
}

fn bitmap() -> Function {
    let mut f = Builder::new();
    let (state, count) = (f.parameter::<P>(), f.parameter::<X>());
    let [keys, words, matches, found] = [offset_of!(KeyState, keys), offset_of!(KeyState, words), offset_of!(KeyState, matches), offset_of!(KeyState, found)]
        .map(|field| pointer(&mut f, state, field));
    let [min, range] = [offset_of!(KeyState, min), offset_of!(KeyState, range)].map(|field| number(&mut f, state, field));
    // The one where nothing exists.
    let last = f.add_x_imm(range, 63);
    let last = f.lsr_x(last, 6);
    let (last, len) = (f.variable(last), zero(&mut f));
    count_up(&mut f, count, |f, i| {
        let key = f.ldr_x_at(keys, i);
        let bit = f.sub_x(key, min);
        let word = f.lsr_x(bit, 6);
        let word = f.select_x(bit, Cond::Below, range, word, last.fixed());
        let word = f.add_p_scaled(words, word, 4);
        let (bits, before) = f.ldp_x(word, 0);
        // Moves the bit to the top, so that only smaller numbers are left below it. This only looks at the last 6 bits.
        let all = f.constant::<X>(63);
        let by = f.sub_x(all, bit);
        let bits = f.lsl_x_by(bits, by);
        let exists = f.lsr_x(bits, 63);
        let bits = f.fmov_d_x(bits);
        let ones = f.cnt_8b(bits);
        let ones = f.uaddlv_16b(ones.cast());
        let ones = f.fmov_x_d(ones);
        let place = f.add_x(before, ones);
        f.str_w_at(place, matches, i);
        append(f, found, len, i, exists);
    });
    let len = f.get(len);
    f.ret(len);
    f.finish()
}

fn hash(shape: &KeyShape) -> Function {
    let mut f = Builder::new();
    let (state, left) = (f.parameter::<P>(), f.parameter::<X>());
    let [keys, hashes, slots] = [offset_of!(KeyState, keys), offset_of!(KeyState, hashes), offset_of!(KeyState, slots)].map(|field| pointer(&mut f, state, field));
    let mask = number(&mut f, state, offset_of!(KeyState, mask));
    let hasher = (!shape.texts.is_empty()).then(|| TextHash::new(&mut f));
    let (mut long_texts, done) = (vec![], f.label());
    let hash = f.uninitialized::<X>();
    let start = f.place_here();
    let mut mixed = f.constant::<X>(SEED);
    let mut at = 0;
    while at < shape.width {
        let part = match &hasher {
            Some(hasher) if shape.texts.contains(&at) => {
                f.set(hash, mixed);
                let text = f.add_bytes(keys, at * 8);
                let text = f.variable(text);
                let (part, long) = hasher.hash_at(&mut f, text);
                long_texts.push(long);
                mixed = hash.fixed();
                at += 1;
                part
            }
            _ => f.ldr_x(keys, at * 8),
        };
        at += 1;
        let multiplier = f.constant::<X>(MULTIPLIER);
        let part = f.eor_x(mixed, part);
        let (low, high) = (f.mul_x(part, multiplier), f.umulh_x(part, multiplier));
        mixed = f.eor_x(low, high);
    }
    if shape.hash_mask != u64::MAX {
        let mask = f.constant::<X>(shape.hash_mask);
        mixed = f.and_x(mixed, mask);
    }
    f.str_x(mixed, hashes, 0);
    let slot = f.and_x(mixed, mask);
    let slot = f.add_p_scaled(slots, slot, 3);
    f.prefetch(slot, 0);
    advance(&mut f, keys, shape.width * 8);
    advance(&mut f, hashes, 8);
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, start);
    f.jump(done);
    if let Some(hasher) = hasher {
        long_texts.into_iter().for_each(|text| hasher.place(&mut f, text));
    }
    f.place(done);
    let ok = f.mov_x_imm(0);
    f.ret(ok);
    f.finish()
}

fn filter() -> Function {
    let mut f = Builder::new();
    let (state, count) = (f.parameter::<P>(), f.parameter::<X>());
    let [hashes, words, found] = [offset_of!(KeyState, hashes), offset_of!(KeyState, slots), offset_of!(KeyState, found)].map(|field| pointer(&mut f, state, field));
    let mask = number(&mut f, state, offset_of!(KeyState, mask));
    let len = zero(&mut f);
    count_up(&mut f, count, |f, i| {
        let hash = f.ldr_x_at(hashes, i);
        let word = f.and_x(hash, mask);
        let word = f.ldr_x_at(words, word);
        // This only looks at the last 6 bits of what it shifts by.
        let bits = FILTER_SHIFTS.map(|shift| {
            let by = f.lsr_x(hash, shift);
            f.lsr_x_by(word, by)
        });
        let halves = [f.and_x(bits[0], bits[1]), f.and_x(bits[2], bits[3])];
        let all = f.and_x(halves[0], halves[1]);
        let passes = f.and_x_imm(all, Mask(BitRange { start: 0, len: 1 }));
        append(f, found, len, i, passes);
    });
    let len = f.get(len);
    f.ret(len);
    f.finish()
}

/// What all hash tables have in common: a key looks at one bucket after the other, until it was found or there's an empty slot.
struct Rounds {
    state: Var<P>,
    count: Var<X>,
    hashes: Var<P>,
    buckets: Var<P>,
    /// How many 64-bit numbers a bucket has, and the bits that the first one of a bucket can have in its place.
    size: usize,
    mask: Var<X>,
    matches: Var<P>,
    found: Var<P>,
}

impl Rounds {
    fn new(f: &mut Builder, state: Var<P>, count: Var<X>, size: usize) -> Rounds {
        let [hashes, buckets, matches, found] = [offset_of!(KeyState, hashes), offset_of!(KeyState, slots), offset_of!(KeyState, matches), offset_of!(KeyState, found)]
            .map(|field| pointer(f, state, field));
        let mask = f.ldr_x(state, offset_of!(KeyState, mask));
        let mask = f.sub_x_imm(mask, size - 1);
        Rounds { state, count, hashes, buckets, size, mask: f.variable(mask), matches, found }
    }

    /// The bucket that comes some places after the first one for a key.
    fn bucket(&self, f: &mut Builder, key: impl backend::Argument<backend::Index>, after: Option<Var<X>>) -> Val<P> {
        let hash = f.ldr_x_at(self.hashes, key);
        let first = after.map_or(hash, |after| f.add_x(hash, after));
        let first = f.and_x(first, self.mask);
        f.add_p_scaled(self.buckets, first, 3)
    }

    /// Finds the number of each key plus 1, or 0 if it's not in the table. `look` looks for a key in a bucket, and also returns the
    /// last slot of that, which is 0 if it's empty. `filtered` is only for those that passed the filter.
    fn run(&self, f: &mut Builder, filtered: bool, look: impl Fn(&mut Builder, Var<X>, Val<P>) -> [Val<X>; 2]) {
        let Rounds { count, matches, found, .. } = *self;
        // The list of keys that have to go on uses the memory for those that are found.
        let (len, after, done) = (zero(f), zero(f), f.label());
        let look = |f: &mut Builder, key: Var<X>, after: Option<Var<X>>| {
            let bucket = self.bucket(f, key, after);
            let [number, last] = look(f, key, bucket);
            f.str_w_at(number, matches, key);
            let none = f.constant::<X>(0);
            let last = f.select_x(number, Cond::Eq, none, last, none);
            let goes_on = f.compare_x_imm(last, Cond::Ne, 0);
            append(f, found, len, key, goes_on);
        };
        if filtered {
            let passed = f.ldr_x(self.state, offset_of!(KeyState, passed));
            f.set(len, passed);
            // Nothing is found so far.
            let (row, left) = (f.get(matches), f.get(count));
            let (row, left, none) = (f.variable(row), f.variable(left), f.constant::<S4>([0; 4]));
            let start = f.place_here();
            f.stp_q(none, none, row, 0);
            advance(f, row, 8 * 4);
            let fewer = f.sub_x_imm(left, 8);
            f.set(left, fewer);
            f.branch_x_imm(left, Cond::Gt, 0, start);
            f.branch_zero(len, done);
            count_up(f, len, |f, i| {
                let key = f.ldr_w_at(found, i);
                let bucket = self.bucket(f, key, None);
                f.prefetch(bucket, 0);
            });
        } else {
            // All keys look at their first bucket.
            count_up(f, count, |f, key| look(f, key, None));
            let next = f.constant::<X>(self.size as u64);
            f.set(after, next);
        }
        let round = f.place_here();
        f.branch_zero(len, done);
        let before = f.get(len);
        let (before, none) = (f.variable(before), f.mov_x_imm(0));
        f.set(len, none);
        count_up(f, before, |f, i| {
            let key = f.ldr_w_at(found, i);
            let key = f.variable(key);
            look(f, key, Some(after));
        });
        let next = f.add_x_imm(after, self.size);
        f.set(after, next);
        f.jump(round);
        f.place(done);
    }

    /// Makes the list of keys that were found, and returns how many there are. `is_certain` also changes their numbers to what they
    /// are in the end.
    fn compact(&self, f: &mut Builder, is_certain: bool) -> Val<X> {
        let Rounds { count, matches, found, .. } = *self;
        let end = f.add_p_scaled(matches, count, 2);
        let none = f.constant::<S4>([0; 4]);
        f.str_q(none, end, 0);
        let (row, left) = (f.get(matches), f.get(count));
        let (row, left) = (f.variable(row), f.variable(left));
        let list = Appender::new(f, found);
        let start = f.place_here();
        let numbers = f.ldr_q(row, 0).cast::<S4>();
        let exist = f.cmtst_4s(numbers, numbers);
        if is_certain {
            let one = f.constant::<S4>([1; 4]);
            let numbers = f.sub_4s(numbers, one);
            f.str_q(numbers, row, 0);
        }
        list.append(f, exist);
        advance(f, row, 4 * 4);
        let fewer = f.sub_x_imm(left, 4);
        f.set(left, fewer);
        f.branch_x_imm(left, Cond::Gt, 0, start);
        list.len(f)
    }
}

fn keys(filtered: bool) -> Function {
    let mut f = Builder::new();
    let (state, count) = (f.parameter::<P>(), f.parameter::<X>());
    let rounds = Rounds::new(&mut f, state, count, BUCKET_WORDS);
    let (keys, none) = (pointer(&mut f, state, offset_of!(KeyState, keys)), number(&mut f, state, offset_of!(KeyState, none)));
    rounds.run(&mut f, filtered, |f, key, bucket| {
        let key = f.ldr_x_at(keys, key);
        let key = f.eor_x(key, none);
        let key = f.dup_2d(key);
        let ((a, b), (c, d)) = (f.ldp_q(bucket, 0), f.ldp_q(bucket, 32));
        let [first, second, last] = [a, b, c].map(|keys| f.cmeq_2d(keys.cast::<D2>(), key));
        // A key is there at most once, so all other numbers are 0 after this.
        let first = f.uzp1_4s(first.cast(), second.cast());
        let first = f.and::<S4>(first, d.cast::<S4>());
        let last = f.dup_lane_2d(last, 0);
        let last = f.and::<D2>(last, c.cast::<D2>());
        let nothing = f.constant::<D2>([0; 2]);
        let last = f.uzp2_2d(last, nothing);
        let number = f.orr::<S4>(first, last.cast::<S4>());
        let number = f.umaxv_4s(number);
        [f.fmov_x_d(number), f.ldr_x(bucket, offset_of!(KeyBucket, keys) + (KEYS_IN_BUCKET - 1) * 8)]
    });
    let len = rounds.compact(&mut f, true);
    f.ret(len);
    f.finish()
}

/// The pointers and numbers for looking up keys in a hash table with parts of the hashes.
struct Slots<'a> {
    shape: &'a KeyShape,
    hashes: Var<P>,
    keys: Var<P>,
    /// As if there was a key before the first one, because slots have the number of the key plus 1.
    stored: Var<P>,
}

impl Slots<'_> {
    /// Finds the number of a key plus 1, going by its hash.
    fn look(&self, f: &mut Builder, key: Var<X>, bucket: Val<P>) -> [Val<X>; 2] {
        let (a, b) = f.ldp_q(bucket, 0);
        let (numbers, hashes) = (f.uzp1_4s(a.cast(), b.cast()), f.uzp2_4s(a.cast(), b.cast()));
        // It's faster to load the hash again than to move it.
        let hash = f.ldr_d_at(self.hashes, key);
        let hash = f.dup_lane_4s(hash.cast(), 1);
        let same = f.cmeq_4s(hashes, hash);
        let numbers = f.and(numbers, same);
        // Now and then, two of them have the same part of the hash. One of these is as good as the other for now.
        let number = f.umaxv_4s(numbers);
        [f.fmov_x_d(number), f.ldr_w(bucket, (BUCKET - 1) * 8)]
    }

    /// Gets the strings of keys in the table into the cache. Comparing strings takes so many instructions that the CPU wouldn't start
    /// with many of them at once. Only the start and the end of the first string, because what's in between follows.
    fn prefetch_texts(&self, f: &mut Builder, matches: Var<P>, found: Var<P>, len: Var<X>) {
        let size = f.constant::<X>(self.shape.width as u64 * 8);
        let row = |f: &mut Builder, i: Var<X>| {
            let key = f.ldr_w_at(found, i);
            let number = f.ldr_w_at(matches, key);
            f.madd_p(self.stored, number, size)
        };
        count_up(f, len, |f, i| {
            let row = row(f, i);
            f.prefetch(row, 0);
        });
        count_up(f, len, |f, i| {
            let row = row(f, i);
            let text = f.add_bytes(row, self.shape.texts[0] * 8);
            let (len, start) = (f.ldr_w(text, 0), f.ldr_p(text, 8));
            // Short ones don't have an address, and it's slow to prefetch one that doesn't exist.
            let most = f.constant::<X>(SHORT_TEXT as u64);
            let start = f.select_p(len, Cond::Above, most, start, text);
            f.prefetch(start, 0);
            let end = f.add_p(start, len);
            let end = f.sub_p_imm(end, 1);
            f.prefetch(end, 0);
        });
    }

    /// Jumps if a key isn't the same as one in the table. This may start new blocks.
    fn compare(&self, f: &mut Builder, key: Var<X>, stored: Var<X>, to: Label) {
        let KeyShape { width, ref texts, .. } = *self.shape;
        if width == 1 {
            let (a, b) = (f.ldr_x_at(self.keys, key), f.ldr_x_at(self.stored, stored));
            return f.branch_x(a, Cond::Ne, b, to);
        }
        let size = f.constant::<X>(width as u64 * 8);
        let sides = [(self.keys, key), (self.stored, stored)].map(|(keys, number)| {
            let row = f.madd_p(keys, number, size);
            f.variable(row)
        });
        let load = |f: &mut Builder, at: usize| sides.map(|row| f.ldr_x(row, at * 8));
        let mut different = None;
        for at in (0..width).filter(|at| *at == 0 || !texts.contains(&(at - 1))) {
            let [a, b] = load(f, at);
            let bits = f.eor_x(a, b);
            different = Some(different.map_or(bits, |different| f.orr_x(different, bits)));
        }
        f.branch_not_zero(different.expect("a key has at least one number"), to);
        for &at in texts {
            let [first, _] = load(f, at);
            let rests = load(f, at + 1).map(|rest| f.variable(rest));
            let first = f.variable(first);
            branch_if_different(f, first, rests, true, to);
        }
    }
}

/// In place of the number of a key that turned out to have no match.
const REMOVED: u64 = u32::MAX as u64;

fn slots(shape: &KeyShape, filtered: bool) -> Function {
    let mut f = Builder::new();
    let (state, count) = (f.parameter::<P>(), f.parameter::<X>());
    let rounds = Rounds::new(&mut f, state, count, BUCKET);
    let Rounds { hashes, buckets: slots, matches, found, .. } = rounds;
    let [keys, stored] = [offset_of!(KeyState, keys), offset_of!(KeyState, stored)].map(|field| pointer(&mut f, state, field));
    let mask = number(&mut f, state, offset_of!(KeyState, mask));
    let size = f.constant::<X>(shape.width as u64 * 8);
    let stored = f.sub_p(stored, size);
    let table = Slots { shape, hashes, keys, stored: f.variable(stored) };
    rounds.run(&mut f, filtered, |f, key, bucket| table.look(f, key, bucket));

    // Then only those with the same part of the hash are left.
    let len = rounds.compact(&mut f, false);
    let (len, done) = (f.variable(len), f.label());
    f.branch_zero(len, done);
    if !shape.texts.is_empty() {
        table.prefetch_texts(&mut f, matches, found, len);
    }

    // Compares their keys.
    let (search, right, continued) = (f.label(), f.label(), f.label());
    let (i, lost) = (zero(&mut f), zero(&mut f));
    let (key, other) = (f.uninitialized::<X>(), f.uninitialized::<X>());
    let start = f.place_here();
    let next = f.ldr_w_at(found, i);
    f.set(key, next);
    let number = f.ldr_w_at(matches, key);
    f.set(other, number);
    table.compare(&mut f, key, other, search);
    f.place(right);
    let number = f.sub_x_imm(other, 1);
    f.str_w_at(number, matches, key);
    f.place(continued);
    let next = f.add_x_imm(i, 1);
    f.set(i, next);
    f.branch_x(i, Cond::Below, len, start);
    f.branch_zero(lost, done);

    // Removes those that turned out to have no match.
    let before = f.get(len);
    let (before, none) = (f.variable(before), f.mov_x_imm(0));
    f.set(len, none);
    count_up(&mut f, before, |f, i| {
        let key = f.ldr_w_at(found, i);
        let key = f.variable(key);
        let removed = f.constant::<X>(REMOVED);
        let stays = f.compare_x(key, Cond::Ne, removed);
        append(f, found, len, key, stays);
    });
    f.jump(done);

    // Another key had the same part of the hash. That's very rare, so this looks at one slot after the other.
    f.place(search);
    let hash = f.ldr_x_at(table.hashes, key);
    let hash = f.variable(hash);
    let first = f.and_x(hash, rounds.mask);
    let at = f.variable(first);
    let (step, gone) = (f.label(), f.label());
    let look = f.place_here();
    let slot = f.ldr_x_at(slots, at);
    f.branch_zero(slot, gone);
    let low = f.ubfx_x(slot, BitRange { start: 0, len: 32 });
    f.set(other, low);
    let bits = f.eor_x(slot, hash);
    let bits = f.lsr_x(bits, 32);
    f.branch_not_zero(bits, step);
    table.compare(&mut f, key, other, step);
    f.jump(right);
    f.place(step);
    let next = f.add_x_imm(at, 1);
    let next = f.and_x(next, mask);
    f.set(at, next);
    f.jump(look);
    f.place(gone);
    let removed = f.constant::<X>(REMOVED);
    f.str_w_at(removed, found, i);
    let more = f.add_x_imm(lost, 1);
    f.set(lost, more);
    f.jump(continued);

    f.place(done);
    let len = f.get(len);
    f.ret(len);
    f.finish()
}
