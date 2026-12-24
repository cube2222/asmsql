//! Generates code that matches a string with a pattern.
//!
//! The first and the last part of a pattern can only be in one place. Each one in between is searched for, and the first
//! place where it occurs is always good enough:
//!
//! ```text
//! 'ab%cd%e_%fg'    ab····cd·····e?·········fg
//!                  →     search search     ←
//! ```
//!
//! The search compares two of the part's bytes at 64 places at once, and then looks at those where both are right. It
//! takes bytes that are rare in most texts, so that this doesn't happen often.

use super::{
    TEXT_SLACK, TextVars, length,
    like::{Pattern, Symbol},
};
use backend::{B16, BitRange, Builder, Cond, D2, Label, Mask, P, Val, Var, X};
use std::{array::from_fn, ops::Range};

/// Something that a string has to have at some place.
enum Piece {
    /// Any character.
    Any,
    /// These bytes, once the bits in `fold` are set. That makes upper and lower case the same.
    Bytes { bytes: Vec<u8>, fold: Vec<u8> },
    /// One of these characters.
    OneOf(Vec<Vec<u8>>),
}

impl Piece {
    fn new(symbol: &Symbol) -> Piece {
        let Symbol::One(cases) = symbol else { return Piece::Any };
        let single = |bytes: &Vec<u8>| Piece::Bytes { bytes: bytes.clone(), fold: vec![0; bytes.len()] };
        match &cases[..] {
            [only] => single(only),
            [a, b] if a.len() == b.len() => {
                let fold: Vec<u8> = a.iter().zip(b).map(|(a, b)| a ^ b).collect();
                // If more bits differ, some combinations of them would be other characters.
                let is_exact = fold.iter().map(|bits| bits.count_ones()).sum::<u32>() == 1;
                let bytes = a.iter().zip(&fold).map(|(a, bits)| a | bits).collect();
                if is_exact { Piece::Bytes { bytes, fold } } else { Piece::OneOf(cases.clone()) }
            }
            _ => Piece::OneOf(cases.clone()),
        }
    }

    /// The least that it can take.
    fn least(&self) -> usize {
        match self {
            Piece::Any => 1,
            Piece::Bytes { bytes, .. } => bytes.len(),
            Piece::OneOf(cases) => cases[0].len(),
        }
    }

    /// Whether it can take more than that.
    fn varies(&self) -> bool {
        match self {
            Piece::Any => true,
            Piece::Bytes { .. } => false,
            Piece::OneOf(cases) => cases.last().unwrap().len() > cases[0].len(),
        }
    }
}

/// Characters that are certain are put together.
fn pieces(symbols: &[Symbol]) -> Vec<Piece> {
    let mut pieces: Vec<Piece> = vec![];
    for piece in symbols.iter().map(Piece::new) {
        match (pieces.last_mut(), piece) {
            (Some(Piece::Bytes { bytes, fold }), Piece::Bytes { bytes: more, fold: more_fold }) => {
                bytes.extend(more);
                fold.extend(more_fold);
            }
            (_, piece) => pieces.push(piece),
        }
    }
    pieces
}

fn least(pieces: &[Piece]) -> usize {
    pieces.iter().map(Piece::least).sum()
}

/// Emits the comparison of a string with a pattern. The result is 1 or 0. This can start new blocks.
pub fn matches(f: &mut Builder, text: TextVars, pattern: &Pattern) -> Val<X> {
    if pattern.matches_all() {
        return f.mov_x_imm(1);
    }
    let parts: Vec<Vec<Piece>> = pattern.parts.iter().map(|part| pieces(part)).collect();
    if let Some(result) = fixed(f, text, &parts) {
        return result;
    }

    let result = f.mov_x_imm(0);
    let result = f.variable(result);
    let done = f.label();
    let (start, len) = (text.start(f), length(f, text.first));
    let (start, to) = (f.variable(start), f.variable(len));
    let least = f.constant::<X>(parts.iter().map(|part| least(part)).sum::<usize>() as u64);
    f.branch_x(to, Cond::Below, least, done);
    let from = f.mov_x_imm(0);
    let from = f.variable(from);
    let mut matcher = Matcher { f, start, from, to, fails: done, has_room: true };
    let [first, others @ ..] = &pattern.parts[..] else { unreachable!("there is always a part") };
    matcher.forward(from, first, done);
    match others {
        [] => matcher.f.branch_x(from, Cond::Ne, to, done),
        [middle @ .., last] => {
            matcher.backward(to, last, done);
            middle.iter().for_each(|part| matcher.search(part));
        }
    }
    let matches = f.mov_x_imm(1);
    f.set(result, matches);
    f.place(done);
    f.get(result)
}

/// Without anything to search for, there's no need for branches. Strings that are too short are compared as well, as far as
/// they can be read.
fn fixed(f: &mut Builder, text: TextVars, parts: &[Vec<Piece>]) -> Option<Val<X>> {
    let bytes = |part: &'_ [Piece]| match part {
        [] => Some((vec![], vec![])),
        [Piece::Bytes { bytes, fold }] if bytes.len() <= TEXT_SLACK => Some((bytes.clone(), fold.clone())),
        _ => None,
    };
    let ((start, start_fold), (end, end_fold)) = match parts {
        [only] => (bytes(only)?, (vec![], vec![])),
        [first, last] => (bytes(first)?, bytes(last)?),
        _ => return None,
    };
    let is_whole = parts.len() == 1;
    let zero = f.constant::<X>(0);
    // A string that is too short has zeros there.
    if end.is_empty() && start.len() <= 4 && !start.contains(&0) {
        let mut found = text.first.fixed();
        if start_fold.iter().any(|bits| *bits != 0) {
            let fold = f.constant::<X>(word(&start_fold) << 32);
            found = f.orr_x(found, fold);
        }
        let len = if is_whole { start.len() as u64 } else { 0 };
        let expected = f.constant::<X>(word(&start) << 32 | len);
        let mut different = f.eor_x(found, expected);
        if !is_whole {
            let matters = f.constant::<X>(u64::MAX >> (64 - 8 * start.len()) << 32);
            different = f.and_x(different, matters);
        }
        return Some(f.compare_x(different, Cond::Eq, zero));
    }

    let (from, len) = (text.start(f), length(f, text.first));
    let mut different = zero;
    if !start.is_empty() {
        different = differs(f, from, &start, &start_fold);
    }
    if !end.is_empty() {
        let size = f.constant::<X>(end.len() as u64);
        let at = f.sub_or_zero_x(len, size);
        let at = f.add_p(from, at);
        let bits = differs(f, at, &end, &end_fold);
        different = f.orr_x(different, bits);
    }
    let least = f.constant::<X>((start.len() + end.len()) as u64);
    let is_long_enough = if is_whole { Cond::Eq } else { Cond::AboveEq };
    let one = f.constant::<X>(1);
    let different = f.select_x(len, is_long_enough, least, different, one);
    Some(f.compare_x(different, Cond::Eq, zero))
}

/// Up to 8 bytes as a number, the way they are loaded.
fn word(bytes: &[u8]) -> u64 {
    bytes.iter().rev().fold(0, |word, byte| word << 8 | *byte as u64)
}

/// Compares the bytes at a pointer, and returns 0 if they are the right ones. If there are fewer than 8, it still reads
/// that many.
pub(super) fn differs(f: &mut Builder, at: Val<P>, bytes: &[u8], fold: &[u8]) -> Val<X> {
    let n = bytes.len();
    if n <= 16 {
        let ends = if n <= 8 { vec![0] } else { vec![0, n - 8] };
        let parts = ends.into_iter().map(|from| {
            let part = from..n.min(from + 8);
            let mut found = f.ldur_x(at, from);
            let fold = word(&fold[part.clone()]);
            if fold != 0 {
                let fold = f.constant::<X>(fold);
                found = f.orr_x(found, fold);
            }
            let expected = f.constant::<X>(word(&bytes[part]));
            f.eor_x(found, expected)
        });
        let parts: Vec<Val<X>> = parts.collect();
        let different = parts.into_iter().reduce(|a, b| f.orr_x(a, b)).unwrap();
        return if n < 8 { f.lsl_x(different, 64 - 8 * n) } else { different };
    }
    // The last 16 bytes can overlap with those before.
    let mut different: Option<Val<B16>> = None;
    for from in (0..n - 16).step_by(16).chain([n - 16]) {
        let from_here = f.add_bytes(at, from);
        let mut found: Val<B16> = f.ldr_q(from_here, 0).cast();
        let part = |bytes: &[u8]| -> [u8; 16] { from_fn(|i| bytes[from + i]) };
        if part(fold) != [0; 16] {
            let fold = f.constant::<B16>(part(fold));
            found = f.orr(found, fold);
        }
        let expected = f.constant::<B16>(part(bytes));
        let bits = f.eor(found, expected);
        different = Some(different.map_or(bits, |all| f.orr(all, bits)));
    }
    let different: Val<D2> = different.expect("there are more than 16 bytes").cast();
    let halves = [f.fmov_x_d(different.cast()), f.umov_x_high(different)];
    f.orr_x(halves[0], halves[1])
}

struct Matcher<'a> {
    f: &'a mut Builder,
    start: Var<P>,
    /// What isn't matched yet is between these two. Like all positions, they are a number of bytes after the start.
    from: Var<X>,
    to: Var<X>,
    /// Where to go if the string doesn't match.
    fails: Label,
    /// Whether it's certain that there are enough bytes in between if every character that's left takes the least.
    has_room: bool,
}

impl Matcher<'_> {
    fn add(&mut self, position: Var<X>, by: usize) {
        let next = if by < 4096 { self.f.add_x_imm(position, by) } else {
            let by = self.f.constant::<X>(by as u64);
            self.f.add_x(position, by)
        };
        self.f.set(position, next);
    }

    fn subtract(&mut self, position: Var<X>, by: usize) {
        let by = self.f.constant::<X>(by as u64);
        let next = self.f.sub_x(position, by);
        self.f.set(position, next);
    }

    /// Goes on if there are at least this many bytes between two positions.
    fn need(&mut self, from: Var<X>, to: Var<X>, bytes: usize, fails: Label) {
        let (left, bytes) = (self.f.sub_x(to, from), self.f.constant::<X>(bytes as u64));
        self.f.branch_x(left, Cond::Lt, bytes, fails);
    }

    fn compare(&mut self, at: Var<X>, bytes: &[u8], fold: &[u8], fails: Label) {
        let at = self.f.add_p(self.start, at);
        let different = differs(self.f, at, bytes, fold);
        self.f.branch_not_zero(different, fails);
    }

    /// Jumps if the byte isn't the first one of a character.
    fn branch_continuation(&mut self, at: Var<X>, to: Label) {
        let byte = self.f.ldrb_at(self.start, at);
        let kind = self.f.and_x_imm(byte, Mask(BitRange { start: 6, len: 2 }));
        self.f.branch_x_imm(kind, Cond::Eq, 0x80, to);
    }

    /// Matches what's right after a position, and moves it behind that.
    fn forward(&mut self, at: Var<X>, symbols: &[Symbol], fails: Label) {
        for piece in pieces(symbols) {
            if !self.has_room {
                self.need(at, self.to, piece.least(), fails);
            }
            match &piece {
                Piece::Any => {
                    let (next, done) = (self.f.label(), self.f.label());
                    self.f.place(next);
                    self.add(at, 1);
                    self.f.branch_x(at, Cond::AboveEq, self.to, done);
                    self.branch_continuation(at, next);
                    self.f.place(done);
                }
                Piece::Bytes { bytes, fold } => {
                    self.compare(at, bytes, fold, fails);
                    self.add(at, bytes.len());
                }
                Piece::OneOf(cases) => {
                    let done = self.f.label();
                    // If a character starts before the end, all of it does. So longer ones don't need another check.
                    for case in cases {
                        let other = self.f.label();
                        self.compare(at, case, &vec![0; case.len()], other);
                        self.add(at, case.len());
                        self.f.jump(done);
                        self.f.place(other);
                    }
                    self.f.jump(fails);
                    self.f.place(done);
                }
            }
            self.has_room &= !piece.varies();
        }
    }

    /// Matches what's right before a position, and moves it to the start of that.
    fn backward(&mut self, at: Var<X>, symbols: &[Symbol], fails: Label) {
        for piece in pieces(symbols).iter().rev() {
            if !self.has_room {
                self.need(self.from, at, piece.least(), fails);
            }
            match piece {
                Piece::Any => {
                    let (next, done) = (self.f.label(), self.f.label());
                    self.f.place(next);
                    self.subtract(at, 1);
                    self.f.branch_x(at, Cond::BelowEq, self.from, done);
                    self.branch_continuation(at, next);
                    self.f.place(done);
                }
                Piece::Bytes { bytes, fold } => {
                    self.subtract(at, bytes.len());
                    self.compare(at, bytes, fold, fails);
                }
                Piece::OneOf(cases) => {
                    let (end, done) = (self.f.get(at), self.f.label());
                    let end = self.f.variable(end);
                    for case in cases {
                        let other = self.f.label();
                        if case.len() > piece.least() {
                            self.need(self.from, end, case.len(), other);
                        }
                        let size = self.f.constant::<X>(case.len() as u64);
                        let start = self.f.sub_x(end, size);
                        self.f.set(at, start);
                        self.compare(at, case, &vec![0; case.len()], other);
                        self.f.jump(done);
                        self.f.place(other);
                    }
                    self.f.jump(fails);
                    self.f.place(done);
                }
            }
            self.has_room &= !piece.varies();
        }
    }

    /// Finds the first place where a part of the pattern occurs, and continues after it.
    fn search(&mut self, part: &[Symbol]) {
        // Any characters can as well come before the `%`.
        let any = part.iter().take_while(|symbol| **symbol == Symbol::Any).count();
        let (any, part) = part.split_at(any);
        self.forward(self.from, any, self.fails);
        if part.is_empty() {
            return;
        }
        let Search { origin, wanted, is_exact } = Search::new(part);
        let [before, after] = [&part[..origin], &part[origin..]];
        let [least_before, least_after] = [before, after].map(|part| least(&pieces(part)));

        let (block, other, next, found) = (self.f.label(), self.f.label(), self.f.label(), self.f.label());
        let at = self.f.get(self.from);
        let at = self.f.variable(at);
        if least_before > 0 {
            self.add(at, least_before);
        }
        let limit = self.f.constant::<X>(least_after as u64);
        let limit = self.f.sub_x(self.to, limit);
        let limit = self.f.variable(limit);
        if !self.has_room {
            self.f.branch_x(at, Cond::Gt, limit, self.fails);
        }

        self.f.place(block);
        let hits = self.compare_block(at, &wanted);
        let any = hits.into_iter().reduce(|a, b| self.f.orr(a, b)).unwrap();
        // The sum of both halves is only 0 if they are.
        let any = self.f.addp_d(any.cast());
        let any = self.f.fmov_x_d(any);
        self.f.branch_zero(any, next);
        let places = self.places(hits);
        let places = self.f.variable(places);

        let candidate = self.f.place_here();
        let first = self.f.trailing_zeros_x(places);
        let end = self.f.add_x(at, first);
        let end = self.f.variable(end);
        self.f.branch_x(end, Cond::Gt, limit, self.fails);
        if is_exact {
            self.add(end, least_after);
        } else {
            let begin = self.f.get(end);
            let begin = self.f.variable(begin);
            // Both are within the limits.
            self.has_room = true;
            self.forward(end, after, other);
            self.has_room = true;
            self.backward(begin, before, other);
        }
        let end = self.f.get(end);
        self.f.set(self.from, end);
        self.f.jump(found);

        self.f.place(other);
        let fewer = self.f.sub_x_imm(places, 1);
        let fewer = self.f.and_x(places, fewer);
        self.f.set(places, fewer);
        self.f.branch_not_zero(places, candidate);
        self.f.place(next);
        self.add(at, BLOCK);
        self.f.branch_x(at, Cond::Le, limit, block);
        self.f.jump(self.fails);
        self.f.place(found);
        self.has_room = false;
    }

    /// Finds out at which of the next 64 places there could be a match.
    fn compare_block(&mut self, at: Var<X>, wanted: &[Vec<Probe>]) -> [Val<B16>; BLOCK / 16] {
        let f = &mut *self.f;
        let at = f.add_p(self.start, at);
        let mut loaded: Vec<(usize, [Val<B16>; BLOCK / 16])> = vec![];
        for offset in wanted.iter().flatten().map(|probe| probe.offset) {
            if loaded.iter().all(|(other, _)| *other != offset) {
                let at = f.add_bytes(at, offset);
                let [(a, b), (c, d)] = [0, 32].map(|from| f.ldp_q(at, from));
                loaded.push((offset, [a, b, c, d].map(|bytes| bytes.cast())));
            }
        }
        let is = |f: &mut Builder, probe: &Probe, i: usize| {
            let mut found = loaded.iter().find(|(offset, _)| *offset == probe.offset).unwrap().1[i];
            if probe.fold != 0 {
                let fold = f.constant::<B16>([probe.fold; 16]);
                found = f.orr(found, fold);
            }
            let expected = f.constant::<B16>([probe.byte; 16]);
            f.cmeq_16b(found, expected)
        };
        from_fn(|i| {
            let all = wanted.iter().map(|probes| {
                let both: Vec<Val<B16>> = probes.iter().map(|probe| is(f, probe, i)).collect();
                both.into_iter().reduce(|a, b| f.and(a, b)).unwrap()
            });
            let all: Vec<Val<B16>> = all.collect();
            all.into_iter().reduce(|a, b| f.orr(a, b)).unwrap()
        })
    }

    /// The same as a number with a bit for each place.
    fn places(&mut self, hits: [Val<B16>; BLOCK / 16]) -> Val<X> {
        let f = &mut *self.f;
        let bits = f.constant::<B16>(from_fn(|i| 1 << (i % 8)));
        let [a, b, c, d] = hits.map(|hits| f.and(hits, bits));
        let (low, high) = (f.addp_16b(a, b), f.addp_16b(c, d));
        let all = f.addp_16b(low, high);
        let all = f.addp_16b(all, all);
        f.fmov_x_d(all.cast())
    }
}

/// How many places a search compares at once.
const BLOCK: usize = 64;

/// A byte of the string that has to be this one, once the bits in `fold` are set.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Probe {
    offset: usize,
    byte: u8,
    fold: u8,
}

/// How to search for a part of a pattern.
struct Search {
    /// The symbol whose place is searched for. Those before it are only compared once it's found.
    origin: usize,
    /// At least one of these has to be right, which means all bytes in it. The first one is for the usual characters. The
    /// others are for those with more bytes, which move everything after them.
    wanted: Vec<Vec<Probe>>,
    /// Whether nothing else has to be compared.
    is_exact: bool,
}

impl Search {
    /// Finds the two bytes that should be the fastest to search for. The part doesn't start with `_`.
    fn new(part: &[Symbol]) -> Search {
        let mut best: Option<(f64, [(usize, usize); 2])> = None;
        // The characters between two `_`. More of them than this don't help.
        const MOST: usize = 40;
        for run in runs(part) {
            let run = run.start..run.end.min(run.start + MOST);
            let bytes = run.flat_map(|symbol| {
                let bytes = 0..usual(&part[symbol])[0].len();
                bytes.map(move |byte| (symbol, byte, share(&Probe::new(&part[symbol], byte, 0))))
            });
            let bytes: Vec<(usize, usize, f64)> = bytes.collect();
            for (i, &(first, a, first_share)) in bytes.iter().enumerate() {
                let (mut last, mut count) = (first, unusual(&part[first]).count());
                for &(second, b, second_share) in &bytes[i..] {
                    if second > last {
                        (last, count) = (second, count + unusual(&part[second]).count());
                    }
                    let is_same = (first, a) == (second, b);
                    let cost = cost(if is_same { first_share } else { first_share * second_share }, 2 - is_same as usize, count);
                    if best.is_none_or(|(least, _)| cost < least) {
                        best = Some((cost, [(first, a), (second, b)]));
                    }
                }
            }
        }
        Search::with(part, best.expect("the part has a character").1)
    }

    /// Compares these bytes, given by their symbol and the position in its character.
    fn with(part: &[Symbol], [first, second]: [(usize, usize); 2]) -> Search {
        let before = part[..first.0].iter().rev();
        let origin = first.0 - before.take_while(|symbol| **symbol != Symbol::Any && unusual(symbol).next().is_none()).count();
        let offset = |symbol: usize| part[origin..symbol].iter().map(|symbol| usual(symbol)[0].len()).sum::<usize>();
        let mut probes = [first, second].map(|(symbol, byte)| Probe::new(&part[symbol], byte, offset(symbol))).to_vec();
        probes.dedup();
        let pieces = pieces(part);
        let is_exact = matches!(pieces[..], [Piece::Bytes { .. }]) && least(&pieces) == probes.len();
        let mut wanted = vec![probes];
        for (number, symbol) in part.iter().enumerate().take(second.0 + 1).skip(origin) {
            wanted.extend(unusual(symbol).map(|case| [0, 1].map(|i| Probe { offset: offset(number) + i, byte: case[i], fold: 0 }).to_vec()));
        }
        Search { origin, wanted, is_exact }
    }
}

impl Probe {
    /// For a byte of a character in all of its usual cases. This can also find a few others.
    fn new(symbol: &Symbol, byte: usize, offset: usize) -> Probe {
        let usual = usual(symbol);
        let fold = usual.iter().fold(0, |all, case| all | case[byte] ^ usual[0][byte]);
        Probe { offset: offset + byte, byte: usual[0][byte] | fold, fold }
    }
}

/// The cases of a character that take the fewest bytes.
fn usual(symbol: &Symbol) -> &[Vec<u8>] {
    let Symbol::One(cases) = symbol else { unreachable!("it isn't searched for") };
    &cases[..cases.partition_point(|case| case.len() == cases[0].len())]
}

fn unusual(symbol: &Symbol) -> impl Iterator<Item = &Vec<u8>> {
    let Symbol::One(cases) = symbol else { unreachable!("it isn't searched for") };
    cases[usual(symbol).len()..].iter()
}

/// Roughly how many cycles it takes to compare a block, given which share of the places looks right.
fn cost(share: f64, probes: usize, unusual: usize) -> f64 {
    const WRONG_GUESS: f64 = 20.0;
    (share * BLOCK as f64).min(1.0) * WRONG_GUESS + 3.0 * probes as f64 + 5.0 * unusual as f64
}

/// The characters between each `_`.
fn runs(part: &[Symbol]) -> Vec<Range<usize>> {
    let mut start = 0;
    let runs = part.split(|symbol| *symbol == Symbol::Any).map(|run| {
        let run_start = start;
        start += run.len() + 1;
        run_start..run_start + run.len()
    });
    runs.filter(|run| !run.is_empty()).collect()
}

/// Roughly which share of the bytes in a text this one finds. An estimate for a mix of prose, names, URLs and code, which
/// only has to tell common bytes from rare ones.
fn share(probe: &Probe) -> f64 {
    let matching = (0..=255).filter(|byte| byte | probe.fold == probe.byte);
    matching.map(share_of_byte).sum::<u32>() as f64 / 1000.0
}

/// The same for a byte, times 1000.
pub(super) fn share_of_byte(byte: u8) -> u32 {
    match byte {
        b' ' => 80,
        b'e' => 80,
        b'a' | b't' | b'o' | b'i' => 60,
        b'n' | b's' | b'r' => 50,
        b'l' | b'c' | b'h' | b'd' | b'm' | b'p' | b'u' => 30,
        b'w' | b'g' | b'f' | b'y' | b'b' | b'/' | b'.' | b'0' | b'1' | b'2' => 15,
        b'v' | b'k' | b'3'..=b'9' | b'-' | b'_' | b',' | b':' | b'=' | b'%' | b'&' => 9,
        b'x' | b'j' | b'z' | b'q' => 3,
        b'A'..=b'Z' | b'"' | b'\'' | b'?' | b'(' | b')' | b'+' | b'#' => 3,
        // Nearly every second byte of a text in Cyrillic, and similar in other languages.
        0xc3 | 0xce | 0xcf | 0xd0 | 0xd1 | 0xd7..=0xd9 | 0xe0..=0xef => 100,
        0x80..=0xbf => 20,
        0xc0.. => 10,
        _ => 1,
    }
}
