//! Compresses with zstd in random ways, so that everything that the format allows comes up. The unit tests of the
//! decompressor also use this file.
//!
//! `below` returns random numbers that are smaller than its argument.

use zstd_safe::{
    CCtx, CParameter, InBuffer, OutBuffer, ParamSwitch, Strategy,
    zstd_sys::{ZSTD_CCtx_setParameter, ZSTD_EndDirective, ZSTD_Sequence, ZSTD_cParameter, ZSTD_compressSequences, ZSTD_isError},
};

/// The most output that a block can have.
const BLOCK: usize = 128 << 10;

pub fn compress(data: &[u8], below: &mut impl FnMut(usize) -> usize) -> Vec<u8> {
    let (mut page, mut rest) = (vec![], data);
    let frames = if below(5) == 0 { 1 + below(3) } else { 1 };
    for left in (0..frames).rev() {
        if below(20) == 0 {
            // Something that decompressors have to skip.
            let len = below(100);
            page.extend((0x184d_2a50 + below(16) as u32).to_le_bytes());
            page.extend((len as u32).to_le_bytes());
            page.extend((0..len).map(|_| below(256) as u8));
        }
        let (now, after) = rest.split_at(if left == 0 { rest.len() } else { below(rest.len() + 1) });
        page.extend(if below(2) == 0 { with_library(now, below) } else { with_random_matches(now, below) });
        rest = after;
    }
    page
}

/// The library finds the matches, with random options.
fn with_library(data: &[u8], below: &mut impl FnMut(usize) -> usize) -> Vec<u8> {
    let mut context = CCtx::create();
    let mut set = |parameter| _ = context.set_parameter(parameter).unwrap();
    set(CParameter::CompressionLevel([1, 3, 3, 9, 15, -1, -5, -50][below(8)]));
    set(CParameter::ChecksumFlag(below(4) == 0));
    set(CParameter::ContentSizeFlag(below(4) > 0));
    if below(2) == 0 {
        set(CParameter::WindowLog(10 + below(12) as u32));
    }
    if below(2) == 0 {
        use Strategy::*;
        set(CParameter::Strategy([ZSTD_fast, ZSTD_dfast, ZSTD_greedy, ZSTD_lazy2, ZSTD_btopt, ZSTD_btultra2][below(6)]));
        set(CParameter::MinMatch(3 + below(5) as u32));
    }
    if below(3) == 0 {
        set(CParameter::LiteralCompressionMode([ParamSwitch::Enable, ParamSwitch::Disable][below(2)]));
    }
    if below(3) == 0 {
        set(CParameter::MaxBlockSize(1 << (10 + below(8))));
    }
    if below(5) == 0 {
        set(CParameter::TargetCBlockSize(1340 + below(5000) as u32));
    }
    if below(2) == 0 {
        context.set_pledged_src_size(Some(data.len() as u64)).unwrap();
    }

    let mut page = vec![0; zstd_safe::compress_bound(data.len()) + 1000 + data.len()];
    let mut out = OutBuffer::around(&mut page[..]);
    // Blocks also end where the output is flushed.
    let flushes = if below(2) == 0 { 0 } else { below(20) };
    let mut ends: Vec<usize> = (0..flushes).map(|_| below(data.len() + 1)).collect();
    ends.sort();
    let mut start = 0;
    for end in ends {
        let mut part = InBuffer::around(&data[start..end]);
        while context.compress_stream2(&mut out, &mut part, ZSTD_EndDirective::ZSTD_e_flush).unwrap() > 0 {}
        start = end;
    }
    let mut part = InBuffer::around(&data[start..]);
    while context.compress_stream2(&mut out, &mut part, ZSTD_EndDirective::ZSTD_e_end).unwrap() > 0 {}
    let len = out.pos();
    page.truncate(len);
    page
}

/// Matches that are found at random, not necessarily good ones, in blocks of any size.
fn with_random_matches(data: &[u8], below: &mut impl FnMut(usize) -> usize) -> Vec<u8> {
    let mut sequences = vec![];
    // Where some earlier bytes with the same hash are.
    let mut seen = vec![0; 1 << 14];
    let slot = |at: usize| data[at..].first_chunk().map(|b| (u32::from_le_bytes(*b).wrapping_mul(0x1e35_a7bd) >> 18) as usize);
    let (literals, longest) = (below(4), [1, 10, 100, 10_000, 100_000][below(5)]);
    let longest_match = [5, 30, 300, BLOCK][below(4)];
    let most = [BLOCK, BLOCK, 1000, 20_000][below(4)];
    let mut recent = vec![1, 4, 8];
    let mut start = 0;
    while start < data.len() {
        let end = data.len().min(start + 1 + below(most));
        let (mut at, mut literal) = (start, 0);
        while at < end {
            let matches = |offset: usize| (0..longest_match.min(end - at)).take_while(|i| data[at + i] == data[at + i - offset]).count();
            let mut offsets = recent.clone();
            offsets.push(1 + below(at.max(1)));
            offsets.extend(slot(at).map(|slot| at - seen[slot]));
            let best = offsets.into_iter().filter(|offset| (1..=at).contains(offset)).map(|offset| (matches(offset), offset)).max();
            let step = match best {
                Some((most, offset)) if most >= 3 && below(4) >= literals => {
                    let len = if below(3) > 0 { most } else { 3 + below(most - 2) };
                    sequences.push(sequence(offset, literal, len));
                    literal = 0;
                    recent.insert(0, offset);
                    recent.truncate(5);
                    len
                }
                _ => {
                    let len = (1 + below(longest)).min(end - at);
                    literal += len;
                    len
                }
            };
            for i in (at..at + step).step_by(1 + below(3)) {
                if let Some(slot) = slot(i) {
                    seen[slot] = i;
                }
            }
            at += step;
        }
        // The end of a block, with what's left.
        sequences.push(sequence(0, literal, 0));
        start = end;
    }
    if data.is_empty() {
        sequences.push(sequence(0, 0, 0));
    }

    with_matches(data, &sequences, below)
}

/// Exactly these matches. The end of each block has a sequence with only literals.
pub fn with_matches(data: &[u8], sequences: &[ZSTD_Sequence], below: &mut impl FnMut(usize) -> usize) -> Vec<u8> {
    with_any_matches(data, sequences, true, below)
}

/// If they aren't checked, distances can also be wrong.
pub fn with_any_matches(data: &[u8], sequences: &[ZSTD_Sequence], are_checked: bool, below: &mut impl FnMut(usize) -> usize) -> Vec<u8> {
    let context = unsafe { zstd_safe::zstd_sys::ZSTD_createCCtx() };
    let set = |parameter, value| assert_eq!(unsafe { ZSTD_isError(ZSTD_CCtx_setParameter(context, parameter, value)) }, 0);
    set(ZSTD_cParameter::ZSTD_c_compressionLevel, [1, 3, 12, 19][below(4)]);
    set(ZSTD_cParameter::ZSTD_c_windowLog, 27);
    set(ZSTD_cParameter::ZSTD_c_minMatch, 3);
    set(ZSTD_cParameter::ZSTD_c_checksumFlag, (below(4) == 0) as i32);
    set(ZSTD_cParameter::ZSTD_c_contentSizeFlag, (below(4) > 0) as i32);
    // Blocks end where the sequences say so.
    set(ZSTD_cParameter::ZSTD_c_experimentalParam11, 1);
    set(ZSTD_cParameter::ZSTD_c_experimentalParam12, are_checked as i32);
    // Whether offsets that were just used are written in a shorter way.
    set(ZSTD_cParameter::ZSTD_c_experimentalParam19, 1 + below(2) as i32);
    let mut page = vec![0; zstd_safe::compress_bound(data.len()) + 1000 + 4 * sequences.len()];
    let len = unsafe {
        let len = ZSTD_compressSequences(context, page.as_mut_ptr().cast(), page.len(), sequences.as_ptr(), sequences.len(), data.as_ptr().cast(), data.len());
        assert_eq!(ZSTD_isError(len), 0, "{}", zstd_safe::get_error_name(len));
        zstd_safe::zstd_sys::ZSTD_freeCCtx(context);
        len
    };
    page.truncate(len);
    page
}

pub fn sequence(offset: usize, literal: usize, len: usize) -> ZSTD_Sequence {
    ZSTD_Sequence { offset: offset as u32, litLength: literal as u32, matchLength: len as u32, rep: 0 }
}
