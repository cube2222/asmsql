//! Compresses with Snappy, see [`snappy_compressor`](crate::generate::snappy::snappy_compressor).

use super::varint;
use crate::{cached::snappy_compressor, generate::snappy::{CompressorState, SNAPPY_BLOCK, SNAPPY_COMPRESSOR_SLACK, SNAPPY_PLACES}};

/// The most that some bytes can take.
fn longest(len: usize) -> usize {
    32 + len + len / 6
}

/// Adds the compressed bytes to `out`. The input only needs to be changed to have some room after its end.
pub fn compress(input: &mut Vec<u8>, out: &mut Vec<u8>) {
    input.reserve(SNAPPY_COMPRESSOR_SLACK);
    out.reserve(longest(input.len()) + SNAPPY_COMPRESSOR_SLACK);
    varint(out, input.len() as u64);
    let compress = snappy_compressor();
    let mut places = [0u16; SNAPPY_PLACES];
    for block in input.chunks(SNAPPY_BLOCK) {
        places.fill(0);
        let start = out.len();
        let ends = block.as_ptr_range();
        let mut state = CompressorState { input: ends.start, input_end: ends.end, done: ends.start, output: out.spare_capacity_mut().as_mut_ptr().cast(), places: places.as_mut_ptr() };
        unsafe {
            compress(&mut state);
            out.set_len(start + state.output.offset_from(out.as_ptr().add(start)) as usize);
        }
        literal(&block[state.done as usize - ends.start as usize..], out);
    }
}

/// Adds bytes as they are.
fn literal(bytes: &[u8], out: &mut Vec<u8>) {
    let Some(less) = bytes.len().checked_sub(1) else { return };
    match less {
        ..60 => out.push((less as u8) << 2),
        ..256 => out.extend([60 << 2, less as u8]),
        // A block has at most 64 KB.
        _ => out.extend([61 << 2, less as u8, (less >> 8) as u8]),
    }
    out.extend_from_slice(bytes);
}
