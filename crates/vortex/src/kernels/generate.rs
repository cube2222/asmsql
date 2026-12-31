//! Turns a chain into a function.

use super::{Chain, Source, Step};
use crate::packed::{BLOCK, first_of_row};
use backend::{B16, BitRange, Builder, Cond, D2, Function, H8, P, Q, S4, Val, Var, X};

/// How many bits a vector has.
const VECTOR: usize = 128;

/// Takes where the numbers are, how many times to go through the loop (at least once), the arguments of all steps, and where the results go.
///
/// For packed numbers, that's once for each block, and for others, once for as many vectors as [`Chain::vectors`] says.
pub fn generate(chain: Chain) -> Function {
    let mut builder = Builder::new();
    let f = &mut builder;
    let (input, times, arguments, out) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
    let steps = prepare(f, &chain, arguments);
    let (word, vectors, result) = (chain.source.word(), chain.vectors(), chain.result());
    // How many bytes the results of these vectors have.
    let written = vectors * VECTOR / word * result / 8;
    match chain.source {
        Source::Packed { width, .. } => {
            let eight = f.constant::<X>((8 / vectors) as u64);
            let left = f.uninitialized::<X>();
            repeat(f, times, |f| {
                f.set(left, eight);
                // A row of a block has 8 vectors, and each time, these are the same ones of all rows. That's far less code than going through a whole block.
                repeat(f, left, |f| {
                    let mut loaded = vec![None; vectors];
                    for row in 0..word {
                        let values = (0..vectors).map(|vector| unpack(f, word, width, row, input, vector * 16, &mut loaded[vector])).collect();
                        let results = steps.iter().fold(Values::Vectors(values, word), |values, step| step.apply(f, values));
                        results.store(f, out, first_of_row(row) * result / 8);
                    }
                    advance(f, input, vectors * 16);
                    advance(f, out, written);
                });
                // The words of the other rows were skipped.
                advance(f, input, BLOCK / 8 * width - 8 * 16);
                advance(f, out, BLOCK * result / 8 - 8 / vectors * written);
            });
        }
        Source::Plain { .. } => repeat(f, times, |f| {
            let values = (0..vectors).map(|vector| f.ldr_q(input, vector * 16)).collect();
            let results = steps.iter().fold(Values::Vectors(values, word), |values, step| step.apply(f, values));
            results.store(f, out, 0);
            advance(f, input, vectors * 16);
            advance(f, out, written);
        }),
    }
    let nothing = f.mov_x_imm(0);
    f.ret(nothing);
    builder.finish()
}

pub fn repeat(f: &mut Builder, times: Var<X>, body: impl FnOnce(&mut Builder)) {
    let start = f.place_here();
    body(f);
    let left = f.sub_x_imm(times, 1);
    f.set(times, left);
    f.branch_x_imm(times, Cond::Ne, 0, start);
}

pub fn advance(f: &mut Builder, pointer: Var<P>, by: usize) {
    if by > 0 {
        let next = f.add_bytes(pointer, by);
        f.set(pointer, next);
    }
}

/// One vector of a row, which starts at a byte of each word. `loaded` is the last word that was loaded there.
fn unpack(f: &mut Builder, word: usize, width: usize, row: usize, input: Var<P>, at: usize, loaded: &mut Option<(usize, Val<Q>)>) -> Val<Q> {
    let mut load = |f: &mut Builder, number: usize| match *loaded {
        Some((last, value)) if last == number => value,
        _ => {
            let value = f.ldr_q(input, number * BLOCK / 8 + at);
            *loaded = Some((number, value));
            value
        }
    };
    let (number, shift) = (row * width / word, row * width % word);
    let mut bits = load(f, number);
    if shift > 0 {
        bits = shift_right(f, word, bits, shift);
    }
    if shift + width > word {
        let next = load(f, number + 1);
        bits = insert_left(f, word, bits, next, word - shift);
    }
    if shift + width == word {
        return bits;
    }
    let mask = same(f, word, (1 << width) - 1);
    f.and_q(bits, mask)
}

/// What a step needs apart from the values.
enum Ready {
    Add(Var<Q>),
    ZigZag,
    Widen { to: usize, signed: bool },
    /// To this many bits, without a sign. That's a single step for any size.
    Spread { to: usize },
    /// Makes numbers without a sign wider, and then adds one.
    WidenAndAdd { to: usize, number: Var<Q> },
    Scale([Var<Q>; 2]),
    LookUp { to: usize, values: Var<P> },
    /// A vector for each byte of the values.
    LookUpIn16(Vec<Var<B16>>),
    /// Where these are, because there are four vectors for each byte.
    LookUpIn64(Vec<Var<P>>),
}

/// Loads all arguments, before the loop starts.
fn prepare(f: &mut Builder, chain: &Chain, arguments: Var<P>) -> Vec<Ready> {
    let (mut word, mut next, mut ready) = (chain.source.word(), 0, vec![]);
    let mut steps = chain.steps.iter().copied().peekable();
    while let Some(step) = steps.next() {
        let at = 8 * next;
        next += step.arguments();
        let number = |f: &mut Builder, word: usize, at: usize| {
            let number = f.ldr_x(arguments, at);
            let all: Val<Q> = match word {
                8 => f.dup_16b(number).cast(),
                16 => f.dup_8h(number).cast(),
                32 => f.dup_4s(number).cast(),
                _ => f.dup_2d(number).cast(),
            };
            f.variable(all)
        };
        ready.push(match step {
            Step::Add => Ready::Add(number(f, word, at)),
            Step::ZigZag => Ready::ZigZag,
            Step::Widen { to, signed: false } if steps.next_if_eq(&Step::Add).is_some() => {
                next += 1;
                Ready::WidenAndAdd { to, number: number(f, to, at) }
            }
            Step::Widen { to, signed: false } if to > 2 * word => Ready::Spread { to },
            Step::Widen { to, signed } => Ready::Widen { to, signed },
            Step::Scale => Ready::Scale([number(f, word, at), number(f, word, at + 8)]),
            Step::LookUp { to } => {
                let values = f.ldr_p(arguments, at);
                Ready::LookUp { to, values: f.variable(values) }
            }
            Step::LookUpBytes { entries, bytes } => {
                let table = f.ldr_p(arguments, at);
                if entries == 16 {
                    Ready::LookUpIn16((0..bytes).map(|byte| { let bytes: Val<Q> = f.ldr_q(table, byte * 16); f.variable(bytes.cast()) }).collect())
                } else {
                    Ready::LookUpIn64((0..bytes).map(|byte| { let place = f.add_p_imm(table, byte * 64); f.variable(place) }).collect())
                }
            }
        });
        word = step.result(word);
    }
    ready
}

/// Numbers on their way.
enum Values {
    /// In as many vectors as it takes, with this many bits each.
    Vectors(Vec<Val<Q>>, usize),
    Single(Vec<Val<X>>, usize),
}

impl Values {
    fn store(self, f: &mut Builder, out: Var<P>, at: usize) {
        match self {
            Values::Vectors(vectors, _) => {
                let mut at = at;
                for pair in vectors.chunks(2) {
                    match pair {
                        [first, second] if at <= 1008 => f.stp_q(*first, *second, out, at),
                        _ => pair.iter().enumerate().for_each(|(i, vector)| f.str_q(*vector, out, at + 16 * i)),
                    }
                    at += 32;
                }
            }
            Values::Single(values, 32) => values.into_iter().enumerate().for_each(|(i, value)| f.str_w(value, out, at + 4 * i)),
            Values::Single(values, _) => values.into_iter().enumerate().for_each(|(i, value)| f.str_x(value, out, at + 8 * i)),
        }
    }
}

impl Ready {
    fn apply(&self, f: &mut Builder, values: Values) -> Values {
        let Values::Vectors(vectors, word) = values else { unreachable!("looking up comes last") };
        let mut each = |change: &mut dyn FnMut(&mut Builder, Val<Q>) -> Val<Q>| Values::Vectors(vectors.iter().map(|vector| change(f, *vector)).collect(), word);
        match self {
            Ready::Add(number) => each(&mut |f, vector| add(f, word, vector, *number)),
            Ready::ZigZag => each(&mut |f, vector| {
                let one = same(f, word, 1);
                // All bits are set if the number is odd.
                let odd = match word {
                    8 => f.cmtst_16b(vector.cast(), one.cast()).cast(),
                    16 => f.cmtst_8h(vector.cast(), one.cast()).cast(),
                    32 => f.cmtst_4s(vector.cast(), one.cast()).cast(),
                    _ => f.cmtst_2d(vector.cast(), one.cast()).cast::<Q>(),
                };
                let half = shift_right(f, word, vector, 1);
                f.eor_q(half, odd)
            }),
            Ready::Scale([first, second]) => each(&mut |f, vector| {
                if word == 32 {
                    let float = f.scvtf_4s(vector.cast());
                    let float = f.fmul_4s(float, first.fixed().cast());
                    f.fmul_4s(float, second.fixed().cast()).cast()
                } else {
                    let float = f.scvtf_2d(vector.cast());
                    let float = f.fmul_2d(float, first.fixed().cast());
                    f.fmul_2d(float, second.fixed().cast()).cast()
                }
            }),
            Ready::Widen { to, signed } => {
                let (mut vectors, mut now) = (vectors, word);
                while now < *to {
                    vectors = vectors.into_iter().flat_map(|vector| twice(f, now, vector, *signed)).collect();
                    now *= 2;
                }
                Values::Vectors(vectors, *to)
            }
            Ready::Spread { to } => {
                let (from, to) = (word / 8, *to / 8);
                let vectors = vectors.into_iter().flat_map(|vector| {
                    // Bytes that aren't there become 0.
                    let places = |part: usize| std::array::from_fn(|i| if i % to < from { ((part * 16 / to + i / to) * from + i % to) as u8 } else { u8::MAX });
                    (0..to / from).map(|part| { let places = f.constant::<B16>(places(part)); f.tbl_16b(vector.cast(), places).cast() }).collect::<Vec<_>>()
                });
                Values::Vectors(vectors.collect(), 8 * to)
            }
            Ready::WidenAndAdd { to, number } => {
                let (mut vectors, mut now) = (vectors, word);
                while 2 * now < *to {
                    vectors = vectors.into_iter().flat_map(|vector| twice(f, now, vector, false)).collect();
                    now *= 2;
                }
                let number = number.fixed();
                let vectors = vectors.into_iter().flat_map(|vector| -> [Val<Q>; 2] {
                    match now {
                        8 => [f.uaddw_8h(number.cast(), vector.cast()).cast(), f.uaddw2_8h(number.cast(), vector.cast()).cast()],
                        16 => [f.uaddw_4s(number.cast(), vector.cast()).cast(), f.uaddw2_4s(number.cast(), vector.cast()).cast()],
                        _ => [f.uaddw_2d(number.cast(), vector.cast()).cast(), f.uaddw2_2d(number.cast(), vector.cast()).cast()],
                    }
                });
                Values::Vectors(vectors.collect(), *to)
            }
            Ready::LookUp { to, values } => {
                let codes = vectors.into_iter().flat_map(|vector| {
                    let halves = [f.fmov_x_d(vector.cast()), f.umov_x_high(vector.cast())];
                    halves.into_iter().flat_map(|half| (0..64 / word).map(|i| if word == 64 { half } else { f.ubfx_x(half, BitRange { start: (i * word) as u32, len: word as u32 }) }).collect::<Vec<_>>()).collect::<Vec<_>>()
                });
                let codes: Vec<Val<X>> = codes.collect();
                Values::Single(codes.into_iter().map(|code| if *to == 32 { f.ldr_w_at(*values, code) } else { f.ldr_x_at(*values, code) }).collect(), *to)
            }
            Ready::LookUpIn16(tables) => {
                let planes = narrow(f, vectors, word).into_iter().map(|codes| tables.iter().map(|table| f.tbl_16b(*table, codes)).collect()).collect();
                join(f, planes)
            }
            Ready::LookUpIn64(tables) => {
                let planes = narrow(f, vectors, word).into_iter().map(|codes| tables.iter().map(|table| f.tbl_64b(*table, codes)).collect()).collect();
                join(f, planes)
            }
        }
    }
}

/// The first bytes of all numbers.
fn narrow(f: &mut Builder, mut vectors: Vec<Val<Q>>, mut word: usize) -> Vec<Val<B16>> {
    while word > 8 {
        vectors = vectors.chunks(2).map(|pair| match word {
            16 => f.uzp1_16b(pair[0].cast(), pair[1].cast()).cast(),
            32 => f.uzp1_8h(pair[0].cast(), pair[1].cast()).cast(),
            _ => f.uzp1_4s(pair[0].cast(), pair[1].cast()).cast::<Q>(),
        }).collect();
        word /= 2;
    }
    vectors.into_iter().map(|vector| vector.cast()).collect()
}

/// Puts numbers together. For 16 of them at a time, these are their first bytes, then their second ones, and so on.
fn join(f: &mut Builder, planes: Vec<Vec<Val<B16>>>) -> Values {
    let word = 8 * planes[0].len();
    Values::Vectors(planes.into_iter().flat_map(|planes| join_16(f, planes)).collect(), word)
}

fn join_16(f: &mut Builder, planes: Vec<Val<B16>>) -> Vec<Val<Q>> {
    let (mut parts, mut word): (Vec<Vec<Val<Q>>>, usize) = (planes.into_iter().map(|plane| vec![plane.cast()]).collect(), 8);
    while parts.len() > 1 {
        parts = parts.chunks(2).map(|pair| pair[0].iter().zip(&pair[1]).flat_map(|(low, high)| -> [Val<Q>; 2] {
            match word {
                8 => [f.zip1_16b(low.cast(), high.cast()).cast(), f.zip2_16b(low.cast(), high.cast()).cast()],
                16 => [f.zip1_8h(low.cast(), high.cast()).cast(), f.zip2_8h(low.cast(), high.cast()).cast()],
                _ => [f.zip1_4s(low.cast(), high.cast()).cast(), f.zip2_4s(low.cast(), high.cast()).cast()],
            }
        }).collect()).collect();
        word *= 2;
    }
    parts.swap_remove(0)
}

/// The numbers of a vector with twice as many bits.
fn twice(f: &mut Builder, word: usize, n: Val<Q>, signed: bool) -> [Val<Q>; 2] {
    match (word, signed) {
        (8, false) => [f.uxtl_8h(n.cast()).cast(), f.uxtl2_8h(n.cast()).cast()],
        (8, true) => [f.sxtl_8h(n.cast()).cast(), f.sxtl2_8h(n.cast()).cast()],
        (16, false) => [f.uxtl_4s(n.cast()).cast(), f.uxtl2_4s(n.cast()).cast()],
        (16, true) => [f.sxtl_4s(n.cast()).cast(), f.sxtl2_4s(n.cast()).cast()],
        (_, false) => [f.uxtl_2d(n.cast()).cast(), f.uxtl2_2d(n.cast()).cast()],
        (_, true) => [f.sxtl_2d(n.cast()).cast(), f.sxtl2_2d(n.cast()).cast()],
    }
}

fn add(f: &mut Builder, word: usize, n: Val<Q>, m: Var<Q>) -> Val<Q> {
    let m = m.fixed();
    match word {
        8 => f.add_16b(n.cast(), m.cast()).cast(),
        16 => f.add_8h(n.cast(), m.cast()).cast(),
        32 => f.add_4s(n.cast(), m.cast()).cast(),
        _ => f.add_2d(n.cast(), m.cast()).cast(),
    }
}

fn shift_right(f: &mut Builder, word: usize, n: Val<Q>, by: usize) -> Val<Q> {
    match word {
        8 => f.ushr_16b(n.cast(), by).cast(),
        16 => f.ushr_8h(n.cast(), by).cast(),
        32 => f.ushr_4s(n.cast(), by).cast(),
        _ => f.ushr_2d(n.cast(), by).cast(),
    }
}

/// The bits of `n` from this one on, and those of `a` below it.
fn insert_left(f: &mut Builder, word: usize, a: Val<Q>, n: Val<Q>, by: usize) -> Val<Q> {
    match word {
        8 => f.sli_16b(a.cast(), n.cast(), by).cast(),
        16 => f.sli_8h(a.cast(), n.cast(), by).cast(),
        32 => f.sli_4s(a.cast(), n.cast(), by).cast(),
        _ => f.sli_2d(a.cast(), n.cast(), by).cast(),
    }
}

/// The same number in all lanes.
fn same(f: &mut Builder, word: usize, number: u64) -> Val<Q> {
    match word {
        8 => f.constant::<B16>([number as u8; 16]).cast(),
        16 => f.constant::<H8>([number as u16; 8]).cast(),
        32 => f.constant::<S4>([number as u32; 4]).cast(),
        _ => f.constant::<D2>([number; 2]).cast(),
    }
}
