//! Decompresses Snappy with generated kernels, and handles what they leave over. See
//! `research/20261223-snappy-experiments.md` for how this compares to other implementations.

use crate::{kernels, parquet::thrift::Reader};
use compiler::{FIRST_CHUNK, SNAPPY_TAIL, Snappy, SnappyState};
use std::{mem::MaybeUninit, slice::from_raw_parts};

/// Bytes past the end of the output that may be overwritten.
pub const SLACK: usize = compiler::SNAPPY_SLACK;

/// Decompresses a page.
///
/// # Safety
/// It must be possible to read 64 bytes after `data`, and to write `len + SLACK` bytes to `out`, where
/// `len` is the length that the page claims to have. The offsets in it must be valid.
pub unsafe fn decompress(data: &[u8], out: *mut u8) {
    let mut reader = Reader::new(data);
    let len = reader.varint() as usize;
    let elements = &data[reader.pos..];
    let input = elements.as_ptr_range();
    let output_end = out.wrapping_add(len);
    let mut state = SnappyState { input: input.start, input_end: input.end, output: out, output_end, chunk: FIRST_CHUNK };
    if elements.len() > SNAPPY_TAIL {
        // Kernels need some output to start with.
        while (state.output as usize) < out as usize + 16 {
            unsafe { element(&mut state, out) };
        }
        let kernel = kernels::snappy(choose(elements));
        let mut tables = MaybeUninit::uninit();
        while unsafe { kernel(&mut state, tables.as_mut_ptr()) } == 1 {
            unsafe { element(&mut state, out) };
        }
    }
    while state.input < state.input_end {
        unsafe { element(&mut state, out) };
    }
    assert_eq!(state.output, output_end, "corrupt Snappy data");
}

/// Decompresses any element, with all checks.
unsafe fn element(state: &mut SnappyState, start: *mut u8) {
    unsafe {
        assert!(state.input < state.input_end && state.output <= state.output_end, "corrupt Snappy data");
        let data = from_raw_parts(state.input, state.input_end.offset_from_unsigned(state.input));
        let room = state.output_end.offset_from_unsigned(state.output);
        let tag = data[0] as usize;
        let number = |bytes: usize| (0..bytes).rev().fold(0, |v, i| v << 8 | data[1 + i] as usize);
        let (len, size);
        if tag & 3 == 0 {
            let extra = (tag >> 2).saturating_sub(59);
            len = if extra == 0 { tag >> 2 } else { number(extra) } + 1;
            let literal = &data[1 + extra..][..len];
            assert!(len <= room, "corrupt Snappy data");
            // More of them may follow.
            state.chunk = FIRST_CHUNK;
            state.output.copy_from_nonoverlapping(literal.as_ptr(), len);
            size = 1 + extra + len;
        } else {
            let offset;
            (len, offset, size) = match tag & 3 {
                1 => ((tag >> 2 & 7) + 4, (tag >> 5) << 8 | number(1), 2),
                2 => ((tag >> 2) + 1, number(2), 3),
                _ => ((tag >> 2) + 1, number(4), 5),
            };
            let done = state.output.offset_from_unsigned(start);
            assert!(offset > 0 && offset <= done && len <= room, "corrupt Snappy data");
            // Repeats the last `offset` bytes, and may write up to 15 bytes too many. Each round doubles
            // how much can be copied at once, until it's a whole vector.
            let (mut to, mut distance) = (state.output, offset);
            while to < state.output.add(len) {
                let bytes = to.sub(distance).cast::<[u8; 16]>().read_unaligned();
                to.cast::<[u8; 16]>().write_unaligned(bytes);
                to = to.add(distance.min(16));
                if distance < 16 {
                    distance *= 2;
                }
            }
        }
        state.input = state.input.add(size);
        state.output = state.output.add(len);
    }
}

/// Picks a kernel by looking at some elements in the middle of a page.
///
/// It isn't known where they start, but reading them from anywhere usually gets to a real one soon. A
/// wrong choice only takes longer.
fn choose(data: &[u8]) -> Snappy {
    const SKIP: usize = 24;
    const LOOK_AT: usize = 128;
    // For small pages, looking would take longer than what it can save.
    if data.len() < 4096 {
        return Snappy::Medium;
    }
    let mut at = data.len() / 2;
    let (mut near, mut over_16, mut over_32) = (0, 0, 0);
    for i in 0..SKIP + LOOK_AT {
        let Some(&[tag, a, b]) = data.get(at..).and_then(|d| d.first_chunk()) else { break };
        let (long, offset) = ((tag >> 2) as usize + 1, u16::from_le_bytes([a, b]));
        let (len, size, is_near) = match tag & 3 {
            0 => (long, 1 + long, false),
            1 => ((long - 1) % 8 + 4, 2, tag >> 5 == 0 && a < 16),
            2 => (long, 3, offset < 16),
            _ => (long, 5, false),
        };
        if i >= SKIP {
            near += is_near as u32;
            over_16 += (len > 16) as u32;
            over_32 += (len > 32) as u32;
        }
        at += size;
    }
    // What the elements cost in a kernel, and how many more take its slower path.
    let cost = |kernel: &Snappy| match kernel {
        Snappy::Short => (42, near + over_16),
        Snappy::Medium => (44, near + over_32),
        Snappy::Long => (53, near),
        Snappy::Near => (50, 2 * over_16),
    };
    let total = |(all, slow)| all * LOOK_AT as u32 + 120 * slow;
    Snappy::ALL.into_iter().min_by_key(|kernel| total(cost(kernel))).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes that compress in different ways.
    fn samples(len: usize) -> Vec<Vec<u8>> {
        let mut state = 1u64;
        let mut random = move || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            state >> 33
        };
        let mut numbers = |next: &mut dyn FnMut(u64, u64) -> u64| -> Vec<u8> {
            (0..len as u64 / 8 + 1).flat_map(|i| next(i, random()).to_le_bytes()).take(len).collect()
        };
        let mut same_for = 0;
        let mut last = 0;
        vec![
            numbers(&mut |_, _| 0),
            // Doesn't compress at all.
            numbers(&mut |_, r| r << 33 ^ r << 11 ^ r),
            numbers(&mut |_, r| r % 10_000_000),
            numbers(&mut |i, r| i * 3 + r % 3),
            // Repeated for up to 40 rows.
            numbers(&mut |_, r| {
                if same_for == 0 {
                    (same_for, last) = (r % 40, r);
                }
                same_for = same_for.saturating_sub(1);
                last
            }),
            // Compresses well, apart from some long stretches.
            numbers(&mut |i, r| if i / 100 % 7 == 0 { r << 33 ^ r << 11 ^ r } else { i / 5 }),
            (0..).flat_map(|i: u64| format!("https://example.com/{}/page?id={}", i * i % 91, i * 7919 % 1009).into_bytes()).take(len).collect(),
        ]
    }

    #[test]
    fn matches_another_implementation() {
        for len in [0, 1, 15, 16, 17, 100, 255, 300, 1000, 5000, 70_000, 1_000_000] {
            for (i, sample) in samples(len).into_iter().enumerate() {
                let mut data = snap::raw::Encoder::new().compress_vec(&sample).unwrap();
                data.extend([0xdd; 64]);
                let mut out = vec![0; len + SLACK];
                unsafe { decompress(&data[..data.len() - 64], out.as_mut_ptr()) };
                assert!(out[..len] == sample, "sample {i} with {len} bytes");
            }
        }
    }
}
