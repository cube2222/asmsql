//! Generates the kernels that decode columns, one for each combination of type, encoding and bit
//! width.
//!
//! All of them work on groups of 8 values, because 8 bit-packed values always end at a whole byte.

use crate::{Arithmetic, Bytes, ColumnType, calendar::DAY, generate::division::rounded_down, intervals, large, text::text_at, uuid};
use backend::{B16, BitRange, Builder, Cond, D2, Function, P, S4, Val, Var, X};
use std::array::from_fn;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decoder {
    /// Unpacks codes and looks them up. `extra` is the dictionary, an array with a value for each code
    /// that occurs.
    Dictionary { ty: ColumnType, width: usize },
    /// Only unpacks codes, to 32 bits each. `extra` isn't used.
    Codes { width: usize },
    /// Unpacks differences and adds them up. `extra` is a [`DeltaState`]. The differences can have up
    /// to 64 bits for both types, because some writers don't let them wrap around.
    Delta { ty: ColumnType, width: usize },
    /// Decimals as bytes: signed integers of `bytes` bytes, with the most significant one first. If they don't fit in
    /// the type, their first bits are lost, and `extra` isn't used. For text, that's what [large ones](crate::large) are
    /// stored as, and `extra` is memory for [`LONGEST`](crate::large::LONGEST) bytes of each value.
    BigEndian { ty: ColumnType, bytes: usize },
    /// Months, days and milliseconds with 32 bits each, as an [interval with parts](crate::intervals). `extra` is memory for [`LONG`](crate::intervals::LONG) bytes of
    /// each value. Those that are too long are empty.
    Intervals,
    /// [UUIDs](uuid) with 16 bytes as texts. `extra` is memory for [`LEN`](uuid::LEN) bytes of each value.
    Uuids,
    /// Texts with the same length, one right after the other. `extra` is their length, as 64 bits. They stay where they are.
    SameLength,
    /// The low halves of 64-bit integers. `extra` isn't used.
    Narrow,
    /// Integers with 32 bits as ones with 64. `extra` isn't used.
    Widen,
    /// Turns numbers that mean something else into the ones that we store. `extra` isn't used.
    Convert(Conversion),
    /// Moves values to the rows that aren't null, and writes 0 for the others. `extra` is a bitmap
    /// of the rows that aren't null.
    Expand { ty: ColumnType },
    /// Picks the values at some positions. `extra` has these, with 32 bits each. The input is all values.
    Gather { ty: ColumnType },
    /// Puts together values whose bytes are in different places: the first ones of all values, then all second ones, and
    /// so on. `extra` has the distance between these, as 64 bits.
    Split { ty: ColumnType },
}

/// What a value in a file means, if that's not the same as in memory. Numbers have 64 bits in both, apart from [`TimeUnit::Julian`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conversion {
    /// Microseconds since 1970, or since midnight.
    Time(TimeUnit),
    /// The low half is a number without a sign.
    Unsigned32,
    /// All of it is one, for a [`Type::UInt64`](crate::Type::UInt64).
    Unsigned64,
    /// 16 bytes that become a text, see [`uuid`].
    Uuid,
    /// This many bytes, for a [`Type::Blob`](crate::Type::Blob).
    Bytes(u32),
}

/// How timestamps and times of a day are stored, if it's not as a number of microseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeUnit {
    Milliseconds,
    /// In 96 bits: first the nanoseconds since midnight, and then the number of the day in the Julian calendar. Only old
    /// files have this. Whatever doesn't fit into microseconds is cut off.
    Julian,
}

/// The number that 1970-01-01 has there.
const JULIAN_START: i64 = 2_440_588;

/// Takes the input, how many groups of 8 values to write (at least one), `extra`, and the output.
/// May read up to [`DECODE_SLACK`] bytes after the input. Always returns 0.
pub type DecodeFn = unsafe extern "C" fn(*const u8, usize, *mut u8, *mut u8) -> u64;

pub const DECODE_SLACK: usize = 16;

/// The most bytes that 8 stored values have, which are old timestamps. Of the last group, maybe only the first one is needed, but all are read.
pub const LARGEST_GROUP: usize = 8 * MAX_DECIMAL_BYTES;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DeltaState {
    /// The next value to write. A difference is added after writing.
    pub next: i64,
    /// What to add to each unpacked difference.
    pub min_delta: i64,
}

impl Decoder {
    pub const COUNT: usize = 3 * (Self::OTHERS + 7);
    /// The first number after those that depend on a size.
    const OTHERS: usize = (MAX_CODE_WIDTH + 1) + 65 + (MAX_DECIMAL_BYTES + 1);

    /// A different number below `COUNT` for each decoder.
    pub fn number(self) -> usize {
        let (ty, kind) = match self {
            Decoder::Dictionary { ty, width } => (ty, width),
            Decoder::Delta { ty, width } => (ty, MAX_CODE_WIDTH + 1 + width),
            // There are no differences between strings.
            Decoder::Codes { width } => (ColumnType::Text, MAX_CODE_WIDTH + 1 + width),
            Decoder::BigEndian { ty, bytes } => (ty, MAX_CODE_WIDTH + 66 + bytes),
            Decoder::Narrow => (ColumnType::Int32, Self::OTHERS),
            Decoder::Widen => (ColumnType::Int64, Self::OTHERS),
            Decoder::Expand { ty } => (ty, Self::OTHERS + 1),
            Decoder::Gather { ty } => (ty, Self::OTHERS + 2),
            Decoder::Split { ty } => (ty, Self::OTHERS + 3),
            Decoder::Convert(conversion) => {
                let number = match conversion {
                    Conversion::Time(unit) => unit as usize,
                    Conversion::Unsigned32 => 3,
                    Conversion::Unsigned64 => 4,
                    Conversion::Uuid | Conversion::Bytes(_) => unreachable!("these are texts"),
                };
                return (Self::OTHERS + 4) * 3 + number;
            }
            Decoder::Intervals => return (Self::OTHERS + 4) * 3 + 5,
            Decoder::Uuids => return (Self::OTHERS + 4) * 3 + 6,
            Decoder::SameLength => return (Self::OTHERS + 4) * 3 + 7,
        };
        kind * 3 + ty as usize
    }

    pub fn generate(self) -> Function {
        let mut f = Builder::new();
        let (input, groups) = (f.parameter::<P>(), f.parameter::<X>());
        let (extra, out) = (f.parameter::<P>(), f.parameter::<P>());
        match self {
            Decoder::Dictionary { ty, width } => {
                assert!(width <= MAX_CODE_WIDTH);
                repeat(&mut f, groups, |f| {
                    dictionary(f, ty, width, input, extra, out);
                    advance(f, input, width);
                    advance(f, out, 8 * ty.width());
                });
            }
            Decoder::Delta { ty, width } => {
                assert!(width <= 64);
                let (next, min_delta) = (f.ldr_x(extra, 0), f.ldr_x(extra, 8));
                // The next value is in all lanes.
                let next = match ty {
                    ColumnType::Int32 => {
                        let (next, min) = (f.dup_4s(next), f.dup_4s(min_delta));
                        let (next, min) = (f.variable(next), f.variable(min));
                        repeat(&mut f, groups, |f| {
                            delta32(f, width, input, min, next, out);
                            advance(f, input, width);
                            advance(f, out, 32);
                        });
                        f.get(next).cast()
                    }
                    ColumnType::Int64 => {
                        let (next, min) = (f.dup_2d(next), f.dup_2d(min_delta));
                        let (next, min) = (f.variable(next), f.variable(min));
                        repeat(&mut f, groups, |f| {
                            delta64(f, width, input, min, next, out);
                            advance(f, input, width);
                            advance(f, out, 64);
                        });
                        f.get(next)
                    }
                    ColumnType::Text => unreachable!("strings have no differences"),
                };
                let next = f.fmov_x_d(next.cast());
                f.str_x(next, extra, 0);
            }
            Decoder::BigEndian { ty: ColumnType::Text, bytes } => return large::decoder(bytes),
            Decoder::BigEndian { ty, bytes } => {
                assert!((1..=MAX_DECIMAL_BYTES).contains(&bytes));
                repeat(&mut f, groups, |f| {
                    big_endian(f, ty, bytes, input, out);
                    advance(f, input, 8 * bytes);
                    advance(f, out, 8 * ty.width());
                });
            }
            Decoder::Intervals => {
                let left = f.lsl_x(groups, 3);
                let left = f.variable(left);
                repeat(&mut f, left, |f| {
                    let result = intervals::from_file(f, input, extra);
                    f.stp_x(result[0], result[1], out, 0);
                    advance(f, input, intervals::IN_FILE);
                    advance(f, out, size_of::<Bytes>());
                });
            }
            Decoder::Uuids => {
                let left = f.lsl_x(groups, 3);
                let left = f.variable(left);
                repeat(&mut f, left, |f| {
                    let bytes = f.ldur_q(input, 0);
                    let result = uuid::write(f, bytes.cast(), extra);
                    f.stp_x(result[0], result[1], out, 0);
                    advance(f, input, uuid::IN_FILE);
                    advance(f, out, size_of::<Bytes>());
                });
            }
            Decoder::SameLength => {
                let (left, len) = (f.lsl_x(groups, 3), f.ldr_x(extra, 0));
                let (left, len) = (f.variable(left), f.variable(len));
                repeat(&mut f, left, |f| {
                    let result = text_at(f, len.fixed(), input.fixed());
                    f.stp_x(result[0], result[1], out, 0);
                    let next = f.add_p(input, len);
                    f.set(input, next);
                    advance(f, out, size_of::<Bytes>());
                });
            }
            Decoder::Narrow => {
                repeat(&mut f, groups, |f| {
                    let [a, b, c, d] = [0, 16, 32, 48].map(|at| f.ldur_q(input, at));
                    let values = [f.uzp1_4s(a.cast(), b.cast()), f.uzp1_4s(c.cast(), d.cast())];
                    f.stp_q(values[0], values[1], out, 0);
                    advance(f, input, 64);
                    advance(f, out, 32);
                });
            }
            Decoder::Widen => {
                repeat(&mut f, groups, |f| {
                    let (a, b) = f.ldp_q(input, 0);
                    let [a, b] = [a.cast(), b.cast()].map(|values| [f.sxtl_2d(values), f.sxtl2_2d(values)]);
                    f.stp_q(a[0], a[1], out, 0);
                    f.stp_q(b[0], b[1], out, 32);
                    advance(f, input, 32);
                    advance(f, out, 64);
                });
            }
            Decoder::Convert(conversion) => {
                repeat(&mut f, groups, |f| {
                    match conversion {
                        Conversion::Time(unit) => timestamps(f, unit, input, out),
                        Conversion::Unsigned32 | Conversion::Unsigned64 => unsigned(f, conversion, input, out),
                        Conversion::Uuid | Conversion::Bytes(_) => unreachable!("these are texts"),
                    }
                    advance(f, input, if conversion == Conversion::Time(TimeUnit::Julian) { 8 * 12 } else { 64 });
                    advance(f, out, 64);
                });
            }
            Decoder::Expand { ty } => {
                repeat(&mut f, groups, |f| {
                    expand(f, ty, input, extra, out);
                    advance(f, extra, 1);
                    advance(f, out, 8 * ty.width());
                });
            }
            Decoder::Codes { width } => {
                assert!(width <= MAX_CODE_WIDTH);
                repeat(&mut f, groups, |f| {
                    let codes = unpack32(f, input, width);
                    f.stp_q(codes[0], codes[1], out, 0);
                    advance(f, input, width);
                    advance(f, out, 32);
                });
            }
            Decoder::Gather { ty } => {
                repeat(&mut f, groups, |f| {
                    let positions: [Val<X>; 8] = from_fn(|i| f.ldr_w(extra, i * 4));
                    look_up(f, ty, input, positions, out);
                    advance(f, extra, 32);
                    advance(f, out, 8 * ty.width());
                });
            }
            Decoder::Split { ty } => {
                let distance = f.ldr_x(extra, 0);
                let mut places = vec![input];
                for _ in 1..ty.width() {
                    let next = f.add_p(*places.last().unwrap(), distance);
                    places.push(f.variable(next));
                }
                let zero = f.mov_x_imm(0);
                let at = f.variable(zero);
                repeat(&mut f, groups, |f| {
                    join(f, &places, at, out);
                    let next = f.add_x_imm(at, 8);
                    f.set(at, next);
                    advance(f, out, 8 * ty.width());
                });
            }
        }
        let ok = f.mov_x_imm(0);
        f.ret(ok);
        f.finish()
    }
}

/// The most that the format allows.
pub const MAX_CODE_WIDTH: usize = 32;

/// That's enough for all decimals. Wider ones only have more copies of the sign.
pub const MAX_DECIMAL_BYTES: usize = 16;

fn repeat(f: &mut Builder, times: Var<X>, body: impl FnOnce(&mut Builder)) {
    let start = f.place_here();
    body(f);
    let left = f.sub_x_imm(times, 1);
    f.set(times, left);
    f.branch_x_imm(times, Cond::Ne, 0, start);
}

fn advance(f: &mut Builder, pointer: Var<P>, by: usize) {
    let next = f.add_p_imm(pointer, by);
    f.set(pointer, next);
}

// ---- Bit-packed values ----

/// Whether all 8 values fit in lanes that start at a whole byte.
fn fits(width: usize, lane_bits: usize) -> bool {
    (0..8).all(|i| i * width % 8 + width <= lane_bits)
}

/// The low 32 bits of the 8 values.
fn unpack32(f: &mut Builder, input: Var<P>, width: usize) -> [Val<S4>; 2] {
    if width > 32 {
        let [a, b, c, d] = unpack64(f, input, width);
        return [f.uzp1_4s(a.cast(), b.cast()), f.uzp1_4s(c.cast(), d.cast())];
    }
    from_fn(|half| {
        if width == 0 {
            return f.constant([0; 4]);
        }
        // Four values always fit in 16 bytes, because they start at bit 0 or 4 of a byte.
        let first = half * 4;
        let load_at = first * width / 8;
        let bytes: Val<B16> = f.ldur_q(input, load_at).cast();
        if width == 32 {
            return bytes.cast();
        }
        let bit = |lane: usize| (first + lane) * width - load_at * 8;
        let lanes = if fits(width, 32) {
            let table = f.constant(shuffle(4, bit));
            let lanes: Val<S4> = f.tbl_16b(bytes, table).cast();
            let shifts = f.constant::<S4>(from_fn(|i| ((bit(i) % 8) as u32).wrapping_neg()));
            f.ushl_4s(lanes, shifts)
        } else {
            let [a, b] = from_fn(|pair| {
                let bit = |lane: usize| bit(pair * 2 + lane);
                let table = f.constant(shuffle(8, bit));
                let lanes: Val<D2> = f.tbl_16b(bytes, table).cast();
                let shifts = f.constant::<D2>(from_fn(|i| ((bit(i) % 8) as u64).wrapping_neg()));
                f.ushl_2d(lanes, shifts)
            });
            f.uzp1_4s(a.cast(), b.cast())
        };
        let mask = f.constant([(1 << width) - 1; 4]);
        f.and(lanes, mask)
    })
}

/// A table that moves the bytes where each value starts into its lane. `bit` is where that is.
fn shuffle(lane_bytes: usize, bit: impl Fn(usize) -> usize) -> [u8; 16] {
    from_fn(|i| {
        let byte = bit(i / lane_bytes) / 8 + i % lane_bytes;
        // Numbers above 15 give 0. Those bytes are never part of a value.
        if byte < 16 { byte as u8 } else { 0xff }
    })
}

/// The 8 values as 64-bit lanes.
fn unpack64(f: &mut Builder, input: Var<P>, width: usize) -> [Val<D2>; 4] {
    if width <= 32 {
        let [a, b] = unpack32(f, input, width);
        return [f.uxtl_2d(a), f.uxtl2_2d(a), f.uxtl_2d(b), f.uxtl2_2d(b)];
    }
    from_fn(|pair| {
        let first = pair * 2;
        let load_at = first * width / 8;
        if width == 64 {
            return f.ldur_q(input, load_at).cast();
        }
        if !fits(width, 64) {
            // Some values reach into a ninth byte.
            let [a, b] = [first, first + 1].map(|i| unpack_scalar(f, input, width, i));
            let low = f.fmov_d_x(a);
            return f.ins_high(low.cast(), b);
        }
        let bit = |lane: usize| (first + lane) * width - load_at * 8;
        let bytes = f.ldur_q(input, load_at);
        let table = f.constant(shuffle(8, bit));
        let lanes: Val<D2> = f.tbl_16b(bytes.cast(), table).cast();
        let shifts = f.constant::<D2>(from_fn(|i| ((bit(i) % 8) as u64).wrapping_neg()));
        let lanes = f.ushl_2d(lanes, shifts);
        let mask = f.constant([(1 << width) - 1; 2]);
        f.and(lanes, mask)
    })
}

fn unpack_scalar(f: &mut Builder, input: Var<P>, width: usize, i: usize) -> Val<X> {
    let (byte, bit) = (i * width / 8, i * width % 8);
    let low = f.ldur_x(input, byte);
    if bit + width <= 64 {
        return f.ubfx_x(low, BitRange { start: bit as u32, len: width as u32 });
    }
    let high = f.ldrb(input, byte + 8);
    let (low, high) = (f.lsr_x(low, bit), f.lsl_x(high, 64 - bit));
    let value = f.orr_x(low, high);
    f.ubfx_x(value, BitRange { start: 0, len: width as u32 })
}

// ---- The decoders ----

/// There are no vector lookups in memory, so the codes are unpacked to general purpose registers.
fn dictionary(f: &mut Builder, ty: ColumnType, width: usize, input: Var<P>, dictionary: Var<P>, out: Var<P>) {
    let mut loaded = None;
    let codes = from_fn(|i| {
        if width == 0 {
            return f.mov_x_imm(0);
        }
        // One load covers as many codes as possible.
        let start = i * width;
        let (word, at) = loaded.filter(|(_, at)| start + width <= at * 8 + 64).unwrap_or_else(|| {
            let at = start / 8;
            (f.ldur_x(input, at), at)
        });
        loaded = Some((word, at));
        f.ubfx_x(word, BitRange { start: (start - at * 8) as u32, len: width as u32 })
    });
    look_up(f, ty, dictionary, codes, out);
}

/// Copies the values at 8 positions.
fn look_up(f: &mut Builder, ty: ColumnType, values: Var<P>, positions: [Val<X>; 8], out: Var<P>) {
    if ty == ColumnType::Text {
        let values = positions.map(|at| f.ldr_q_at(values, at));
        for (i, pair) in values.as_chunks::<2>().0.iter().enumerate() {
            f.stp_q(pair[0], pair[1], out, i * 32);
        }
        return;
    }
    let values = positions.map(|at| if ty == ColumnType::Int32 { f.ldr_w_at(values, at) } else { f.ldr_x_at(values, at) });
    for (i, pair) in values.as_chunks::<2>().0.iter().enumerate() {
        if ty == ColumnType::Int32 { f.stp_w(pair[0], pair[1], out, i * 8) } else { f.stp_x(pair[0], pair[1], out, i * 16) }
    }
}

fn delta32(f: &mut Builder, width: usize, input: Var<P>, min: Var<S4>, next: Var<S4>, out: Var<P>) {
    let zero = f.constant::<B16>([0; 16]);
    let values = unpack32(f, input, width).map(|packed| {
        let d = f.add_4s(packed, min);
        // Each lane becomes the sum of itself and the ones before it.
        let one = f.ext_16b(zero, d.cast(), 12);
        let d = f.add_4s(d, one.cast());
        let two = f.ext_16b(zero, d.cast(), 8);
        let d = f.add_4s(d, two.cast());
        // Values are written before their difference is added, so these are off by one lane.
        let before = f.ext_16b(zero, d.cast(), 12);
        let values = f.add_4s(next, before.cast());
        let all = f.dup_lane_4s(d, 3);
        let after = f.add_4s(next, all);
        f.set(next, after);
        values
    });
    f.stp_q(values[0], values[1], out, 0);
}

fn delta64(f: &mut Builder, width: usize, input: Var<P>, min: Var<D2>, next: Var<D2>, out: Var<P>) {
    let zero = f.constant::<B16>([0; 16]);
    let values = unpack64(f, input, width).map(|packed| {
        let d = f.add_2d(packed, min);
        let before = f.ext_16b(zero, d.cast(), 8);
        let values = f.add_2d(next, before.cast());
        let d = f.add_2d(d, before.cast());
        let all = f.dup_lane_2d(d, 1);
        let after = f.add_2d(next, all);
        f.set(next, after);
        values
    });
    f.stp_q(values[0], values[1], out, 0);
    f.stp_q(values[2], values[3], out, 32);
}

fn unsigned(f: &mut Builder, conversion: Conversion, input: Var<P>, out: Var<P>) {
    for offset in [0, 32] {
        let (a, b) = f.ldp_q(input, offset);
        let [a, b]: [Val<D2>; 2] = [a, b].map(|values| {
            if conversion == Conversion::Unsigned32 {
                let low = f.constant::<D2>([u32::MAX as u64; 2]);
                f.and(values.cast(), low)
            } else {
                let first = f.constant::<D2>([1 << 63; 2]);
                f.eor(values.cast(), first)
            }
        });
        f.stp_q(a, b, out, offset);
    }
}

fn timestamps(f: &mut Builder, unit: TimeUnit, input: Var<P>, out: Var<P>) {
    if unit == TimeUnit::Milliseconds {
        for offset in [0, 32] {
            let (a, b) = f.ldp_q(input, offset);
            // 1000 is 1024 - 16 - 8.
            let [a, b] = [a, b].map(|values| {
                let values = values.cast();
                let [large, small, smaller] = [10, 4, 3].map(|by| {
                    let by = f.constant::<D2>([by; 2]);
                    f.ushl_2d(values, by)
                });
                let result = f.sub_2d(large, small);
                f.sub_2d(result, smaller)
            });
            f.stp_q(a, b, out, offset);
        }
        return;
    }
    for i in 0..8 {
        let (time, day) = (f.ldur_x(input, i * 12), f.ldur_w(input, i * 12 + 8));
        let time = rounded_down(f, Arithmetic::Floor, time, 1000);
        let (start, size) = (f.constant::<X>(JULIAN_START as u64), f.constant::<X>(DAY as u64));
        let day = f.sub_x(day, start);
        let result = f.madd_x(day, size, time);
        f.str_x(result, out, i * 8);
    }
}

fn big_endian(f: &mut Builder, ty: ColumnType, bytes: usize, input: Var<P>, out: Var<P>) {
    // As many as fit in 16 bytes, with their bytes in reverse at the top of a lane. The shift then moves
    // them down and fills up the rest with the sign.
    let lanes = |f: &mut Builder, lane_bytes: usize, first: usize| {
        let packed = f.ldur_q(input, first * bytes);
        let table = f.constant::<B16>(from_fn(|i| {
            let (lane, from_top) = (i / lane_bytes, lane_bytes - 1 - i % lane_bytes);
            if from_top < bytes { (lane * bytes + from_top) as u8 } else { 0xff }
        }));
        f.tbl_16b(packed.cast(), table)
    };
    let wide = |f: &mut Builder, first: usize| -> Val<D2> {
        if bytes > 8 {
            // The others are only copies of the sign.
            let [a, b] = [first, first + 1].map(|value| f.ldur_q(input, (value + 1) * bytes - 8).cast());
            let both: Val<D2> = f.uzp1_2d(a, b);
            let table = f.constant::<B16>(from_fn(|i| (i ^ 7) as u8));
            return f.tbl_16b(both.cast(), table).cast();
        }
        let lanes = lanes(f, 8, first).cast();
        if bytes == 8 { lanes } else { f.sshr_2d(lanes, 64 - 8 * bytes) }
    };
    match ty {
        ColumnType::Int32 => {
            let [a, b] = [0, 4].map(|first| {
                if bytes > 4 {
                    let [a, b] = [first, first + 2].map(|first| wide(f, first));
                    return f.uzp1_4s(a.cast(), b.cast());
                }
                let lanes = lanes(f, 4, first).cast();
                if bytes == 4 { lanes } else { f.sshr_4s(lanes, 32 - 8 * bytes) }
            });
            f.stp_q(a, b, out, 0);
        }
        ColumnType::Int64 => {
            let [a, b, c, d] = [0, 2, 4, 6].map(|first| wide(f, first));
            f.stp_q(a, b, out, 0);
            f.stp_q(c, d, out, 32);
        }
        ColumnType::Text => unreachable!("these have a kernel of their own"),
    }
}

/// Writes 8 values, given where each of their bytes starts.
fn join(f: &mut Builder, places: &[Var<P>], at: Var<X>, out: Var<P>) {
    let mut parts: Vec<Vec<Val<B16>>> = places.iter().map(|place| vec![f.ldr_q_byte(*place, at).cast()]).collect();
    while parts.len() > 1 {
        // Each part has some of the bytes of all values. Taking turns between two of them puts those of a value next to
        // each other, and in the end they are in the right order. Only half of what was loaded is needed.
        let is_first = parts.len() == places.len();
        let (low, high) = parts.split_at(parts.len() / 2);
        let mut both = |a: Val<B16>, b: Val<B16>| if is_first { vec![f.zip1_16b(a, b)] } else { vec![f.zip1_16b(a, b), f.zip2_16b(a, b)] };
        parts = low.iter().zip(high).map(|(a, b)| a.iter().zip(b).flat_map(|(a, b)| both(*a, *b)).collect()).collect();
    }
    for (i, pair) in parts[0].as_chunks::<2>().0.iter().enumerate() {
        f.stp_q(pair[0], pair[1], out, i * 32);
    }
}

/// For each mask of lanes, the table that moves the next values to those lanes.
const fn expansions<const MASKS: usize>(lane_bytes: usize) -> [[u8; 16]; MASKS] {
    let mut tables = [[0xff; 16]; MASKS];
    let mut mask = 0;
    while mask < MASKS {
        let (mut lane, mut from) = (0, 0);
        while lane < 16 / lane_bytes {
            if mask >> lane & 1 == 1 {
                let mut i = 0;
                while i < lane_bytes {
                    tables[mask][lane * lane_bytes + i] = (from * lane_bytes + i) as u8;
                    i += 1;
                }
                from += 1;
            }
            lane += 1;
        }
        mask += 1;
    }
    tables
}

static EXPAND_32: [[u8; 16]; 16] = expansions(4);
static EXPAND_64: [[u8; 16]; 4] = expansions(8);
static EXPAND_128: [[u8; 16]; 2] = expansions(16);
static COUNT_ONES: [u8; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = (i as u8).count_ones() as u8;
        i += 1;
    }
    table
};

fn expand(f: &mut Builder, ty: ColumnType, input: Var<P>, valid: Var<P>, out: Var<P>) {
    let (table, lanes) = match ty {
        ColumnType::Int32 => (EXPAND_32.as_ptr() as u64, 4),
        ColumnType::Int64 => (EXPAND_64.as_ptr() as u64, 2),
        ColumnType::Text => (EXPAND_128.as_ptr() as u64, 1),
    };
    let table = f.constant::<P>(table);
    let count_ones = f.constant::<P>(COUNT_ONES.as_ptr() as u64);
    let size = ty.width().ilog2() as usize;

    let rows = f.ldrb(valid, 0);
    let vectors: Vec<_> = (0..8 / lanes)
        .map(|v| {
            let first = v * lanes;
            let bytes = if v == 0 {
                f.ldr_q(input, 0)
            } else {
                let before = f.ubfx_x(rows, BitRange { start: 0, len: first as u32 });
                let count = f.ldrb_at(count_ones, before);
                let from = f.add_p_scaled(input, count, size);
                f.ldr_q(from, 0)
            };
            let mask = f.ubfx_x(rows, BitRange { start: first as u32, len: lanes as u32 });
            let table = f.ldr_q_at(table, mask);
            f.tbl_16b(bytes.cast(), table.cast())
        })
        .collect();
    for (i, pair) in vectors.as_chunks::<2>().0.iter().enumerate() {
        f.stp_q(pair[0], pair[1], out, i * 32);
    }
    let count = f.ldrb_at(count_ones, rows);
    let next = f.add_p_scaled(input, count, size);
    f.set(input, next);
}
