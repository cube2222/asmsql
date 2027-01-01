//! The literals of a block in zstd: the bytes that aren't copies of others. Mostly, they get Huffman codes.
//!
//! See the [format](https://www.rfc-editor.org/rfc/rfc8878#section-3.1.1.3.1).

use super::{bits::BitWriter, fse::{Distribution, Encoder}, lengths::code_lengths};

/// The longest code.
const MOST_BITS: u32 = 11;

/// With fewer bytes than that, a table takes more than it saves.
const FEW: usize = 64;

/// Above that, there are four streams, which can be read at the same time.
const ONE_STREAM: usize = 1023;

/// The kinds of a section.
const RAW: usize = 0;
const REPEATED: usize = 1;
const COMPRESSED: usize = 2;

/// Adds the section for some literals.
pub fn write(literals: &[u8], out: &mut Vec<u8>) {
    let mut counts = [0u32; 256];
    literals.iter().for_each(|byte| counts[*byte as usize] += 1);
    match literals {
        [first, _, ..] if counts[*first as usize] as usize == literals.len() => {
            header(REPEATED, literals.len(), out);
            out.push(*first);
        }
        _ => {
            if literals.len() < FEW || !compress(literals, &counts, out) {
                header(RAW, literals.len(), out);
                out.extend_from_slice(literals);
            }
        }
    }
}

/// For the kinds that only have one size.
fn header(kind: usize, len: usize, out: &mut Vec<u8>) {
    match len {
        ..32 => out.push((kind | len << 3) as u8),
        ..4096 => out.extend_from_slice(&(kind | 1 << 2 | len << 4).to_le_bytes()[..2]),
        _ => out.extend_from_slice(&(kind | 3 << 2 | len << 4).to_le_bytes()[..3]),
    }
}

/// Returns whether that's smaller. Otherwise, nothing was added.
fn compress(literals: &[u8], counts: &[u32; 256], out: &mut Vec<u8>) -> bool {
    let last = counts.iter().rposition(|count| *count > 0).expect("there are some");
    let lengths = code_lengths(&counts[..=last], MOST_BITS);
    let bits: u64 = counts.iter().zip(&lengths).map(|(count, length)| *count as u64 * *length as u64).sum();
    let Some(table) = describe(&lengths) else { return false };
    if bits as usize / 8 + table.len() + 16 >= literals.len() / 32 * 31 {
        return false;
    }
    let codes = codes(&lengths);
    let mut body = table;
    if literals.len() <= ONE_STREAM {
        body.extend(stream(literals, &codes));
    } else {
        let streams: Vec<Vec<u8>> = literals.chunks(literals.len().div_ceil(4)).map(|part| stream(part, &codes)).collect();
        streams[..3].iter().for_each(|stream| body.extend_from_slice(&(stream.len() as u16).to_le_bytes()));
        streams.iter().for_each(|stream| body.extend_from_slice(stream));
    }
    // The sizes before and after, with 10, 14 or 18 bits each.
    let (len, size) = (literals.len(), body.len());
    let (format, bits): (usize, usize) = match len.max(size) {
        ..=ONE_STREAM => (0, 10),
        ..16384 => (2, 14),
        _ => (3, 18),
    };
    let head = (COMPRESSED | format << 2 | len << 4 | size << (4 + bits)) as u64;
    out.extend_from_slice(&head.to_le_bytes()[..(4 + 2 * bits).div_ceil(8)]);
    out.extend(body);
    true
}

/// How a decoder gets to know the lengths of the codes. Instead of these, it has weights: how many of all codes of the largest length one of them stands for, as a power of two. The
/// last one isn't there, because it's what's missing. `None` if there's no way to write them, because all of too many are the same.
fn describe(lengths: &[u8]) -> Option<Vec<u8>> {
    let longest = *lengths.iter().max().expect("there are some");
    let weights: Vec<u8> = lengths[..lengths.len() - 1].iter().map(|length| if *length == 0 { 0 } else { longest + 1 - length }).collect();
    let compressed = compress_weights(&weights);
    // Two in a byte are only possible for 128 of them.
    match compressed {
        Some(compressed) if weights.len() > 128 || compressed.len() < weights.len().div_ceil(2) => Some([&[compressed.len() as u8], &compressed[..]].concat()),
        _ if weights.len() > 128 => None,
        _ => {
            let pairs = weights.chunks(2).map(|pair| pair[0] << 4 | pair.get(1).copied().unwrap_or(0));
            Some([127 + weights.len() as u8].into_iter().chain(pairs).collect())
        }
    }
}

/// `None` if that isn't possible, or takes too much.
fn compress_weights(weights: &[u8]) -> Option<Vec<u8>> {
    let mut counts = [0u32; 13];
    weights.iter().for_each(|weight| counts[*weight as usize] += 1);
    if weights.len() < 3 || counts.iter().filter(|count| **count > 0).count() < 2 {
        return None;
    }
    let distribution = Distribution::of(&counts, 6);
    let encoder = Encoder::new(&distribution);
    // Two states take turns, and the last two weights are where they start.
    let mut bits = BitWriter::default();
    let mut states = [None; 2];
    for (number, weight) in weights.iter().enumerate().rev() {
        match &mut states[number % 2] {
            Some(state) => encoder.add(state, *weight, &mut bits),
            none => *none = Some(encoder.start(*weight)),
        }
        bits.flush();
    }
    let [first, second] = states.map(|state| state.expect("there are at least two"));
    encoder.finish(second, &mut bits);
    encoder.finish(first, &mut bits);
    let all = [distribution.description(), bits.finish_backwards()].concat();
    (all.len() < 128).then_some(all)
}

/// The code of each symbol, and its length. Within a length, they are in the order of the symbols, and the longest ones come first.
fn codes(lengths: &[u8]) -> Vec<(u16, u8)> {
    let mut counts = [0u16; MOST_BITS as usize + 2];
    lengths.iter().filter(|length| **length > 0).for_each(|length| counts[*length as usize] += 1);
    let mut next = [0u16; MOST_BITS as usize + 2];
    for length in (1..=MOST_BITS as usize).rev() {
        next[length] = (next[length + 1] + counts[length + 1]) >> 1;
    }
    let mut code = |length: &u8| {
        let next = &mut next[*length as usize];
        *next += (*length > 0) as u16;
        (*next - (*length > 0) as u16, *length)
    };
    lengths.iter().map(&mut code).collect()
}

/// Decoders start at the end, so the last byte comes first.
fn stream(literals: &[u8], codes: &[(u16, u8)]) -> Vec<u8> {
    let mut out = BitWriter::default();
    out.bytes.reserve(literals.len() + 16);
    let add = |byte: u8, out: &mut BitWriter| {
        let (code, length) = codes[byte as usize];
        out.add(code as u64, length as u32);
    };
    let (rest, fives) = literals.as_rchunks::<5>();
    for five in fives.iter().rev() {
        five.iter().rev().for_each(|byte| add(*byte, &mut out));
        out.flush();
    }
    rest.iter().rev().for_each(|byte| add(*byte, &mut out));
    out.finish_backwards()
}
