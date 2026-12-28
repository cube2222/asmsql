//! Decompresses Snappy with generated kernels, and handles what they leave over. See
//! `docs/research/20261228-reading-files.md` for how this compares to other implementations.

use crate::{broken::require, kernels, parquet::{content::{PADDING, Piece}, thrift::Reader}};
use compiler::{FIRST_CHUNK, Snappy, SnappyState};
use std::{mem::MaybeUninit, ops::Range, slice::from_raw_parts};

/// Bytes past the end of the output that may be overwritten.
pub const SLACK: usize = compiler::SNAPPY_SLACK;

/// The shortest literal that's used in place. Most are either much shorter or nearly 64 KB long.
const IN_PLACE: usize = 4 << 10;

/// How far back copies can reach, except for those with an offset of 4 bytes. No compressor that we know
/// of uses those.
pub const HISTORY: usize = 64 << 10;

const BROKEN: &str = "the data in Snappy is broken";

/// Decompresses a whole page.
///
/// # Safety
/// The same as for [`Pieces::new`].
pub unsafe fn decompress(data: &[u8], out: *mut u8, len: usize) {
    let mut state = start(data, out, len);
    unsafe { run(&mut state, out, usize::MAX, |_| false) };
    require(state.output == state.output_end, BROKEN);
}

/// The output of a page, in pieces. Long literals don't have to be copied, and data that can't be
/// compressed consists of nothing else.
pub struct Pieces<'a> {
    page: &'a [u8],
    /// Where the next piece starts in the page.
    next: usize,
    /// How much output came before it.
    done: usize,
    /// How far the buffer is filled. The last literals can be missing, and so can earlier ones that no copy
    /// can reach anymore.
    state: SnappyState,
    out: *mut u8,
    first_step: usize,
}

impl<'a> Pieces<'a> {
    /// # Safety
    /// It must be possible to read 64 bytes after `page`, to write `len + SLACK` bytes to `out`, and to read [`HISTORY`] bytes before that, where
    /// broken data can refer to.
    ///
    /// `first_step` is about how much to decompress at first, see [`FIRST_STEP`](crate::parquet::content::FIRST_STEP).
    pub unsafe fn new(page: &'a [u8], out: *mut u8, len: usize, first_step: usize) -> Self {
        let state = start(page, out, len);
        Pieces { page, next: offset(page, &state), done: 0, state, out, first_step }
    }
}

impl<'a> Iterator for Pieces<'a> {
    type Item = Piece<'a>;

    fn next(&mut self) -> Option<Piece<'a>> {
        if self.next == self.page.len() {
            require(self.out.wrapping_add(self.done) == self.state.output_end, BROKEN);
            return None;
        }
        let rest = &self.page[self.next..];
        if let Some(literal) = long_literal(rest) {
            self.next += literal.end;
            self.done += literal.len();
            return Some(Piece::InPlace(&rest[literal]));
        }
        unsafe {
            let from = self.out.add(self.done);
            if has_long_offset(rest) {
                // It may need output that isn't in the buffer.
                decompress(self.page, self.out, self.state.output_end.offset_from_unsigned(self.out));
                (self.state.input, self.state.output) = (self.state.input_end, self.state.output_end);
            } else {
                self.catch_up();
                run(&mut self.state, self.out, self.done.max(self.first_step), |rest| long_literal(rest).is_some() || has_long_offset(rest));
            }
            require(from <= self.state.output && self.state.output <= self.state.output_end, BROKEN);
            if self.state.output == self.state.output_end {
                // It's the last piece. Kernels have written something after it, which nobody may find there.
                self.state.output.write_bytes(0, PADDING);
            }
            let piece = from_raw_parts(from, self.state.output.offset_from_unsigned(from));
            self.next = offset(self.page, &self.state);
            self.done += piece.len();
            Some(Piece::Buffered(piece))
        }
    }
}

impl Pieces<'_> {
    /// Copies the literals that were used in place to the buffer, as far as copies can refer to them.
    unsafe fn catch_up(&mut self) {
        require(self.out.wrapping_add(self.done) <= self.state.output_end, BROKEN);
        let needed = self.done.saturating_sub(HISTORY);
        let mut at = offset(self.page, &self.state);
        while at < self.next {
            let bytes = literal(&self.page[at..]);
            let literal = &self.page[at..][bytes.clone()];
            unsafe {
                let skip = needed.saturating_sub(self.state.output.offset_from_unsigned(self.out)).min(literal.len());
                self.state.output.add(skip).copy_from_nonoverlapping(literal[skip..].as_ptr(), literal.len() - skip);
                self.state.output = self.state.output.add(literal.len());
            }
            at += bytes.end;
        }
        self.state.input = self.page[at..].as_ptr();
        self.state.chunk = FIRST_CHUNK;
    }
}

fn start(page: &[u8], output: *mut u8, len: usize) -> SnappyState {
    let mut reader = Reader::new(page);
    require(reader.varint() == len as u64, "the header of a page and its data in Snappy have different sizes");
    let input = page[reader.pos..].as_ptr_range();
    SnappyState { input: input.start, input_end: input.end, output, output_end: output.wrapping_add(len), chunk: FIRST_CHUNK }
}

/// How much of the page is done.
fn offset(page: &[u8], state: &SnappyState) -> usize {
    state.input as usize - page.as_ptr() as usize
}

/// Decompresses until the end, until there's a bit more than `most` bytes of new output, or until an element where `stop`
/// returns true for the rest of the page. It's only asked about those that kernels don't handle.
unsafe fn run(state: &mut SnappyState, out: *mut u8, most: usize, stop: impl Fn(&[u8]) -> bool) {
    let end = state.output_end;
    let until = if most < end as usize - state.output as usize { state.output.wrapping_add(most) } else { end };
    let rest = |state: &SnappyState| {
        // The last element can be longer than what's left.
        require(state.input <= state.input_end, BROKEN);
        unsafe { from_raw_parts(state.input, state.input_end.offset_from_unsigned(state.input)) }
    };
    let kernel = kernels::snappy(choose(rest(state)));
    let mut tables = MaybeUninit::uninit();
    unsafe {
        loop {
            // Kernels need some output to start with.
            if state.output >= out.add(16) {
                // They stop once they are past the end.
                state.output_end = until;
                kernel(state, tables.as_mut_ptr());
                state.output_end = end;
            }
            if rest(state).is_empty() || stop(rest(state)) || state.output > until {
                return;
            }
            element(state, out);
        }
    }
}

/// Whether the first element is a copy that can reach back more than 64 KB.
fn has_long_offset(data: &[u8]) -> bool {
    data[0] & 3 == 3
}

/// Where the first element's bytes are, if it's a literal that's worth using in place.
fn long_literal(data: &[u8]) -> Option<Range<usize>> {
    // Others don't have their length after the tag.
    if data[0] & 3 != 0 || data[0] >> 2 < 60 {
        return None;
    }
    let literal = literal(data);
    (literal.len() >= IN_PLACE).then_some(literal)
}

/// Where the bytes of a literal are.
fn literal(data: &[u8]) -> Range<usize> {
    let code = (data[0] >> 2) as usize;
    let extra = code.saturating_sub(59);
    let len = if extra == 0 { code } else { number(data, extra) } + 1;
    1 + extra..1 + extra + len
}

/// The number in the bytes after a tag.
fn number(data: &[u8], bytes: usize) -> usize {
    (0..bytes).rev().fold(0, |v, i| v << 8 | data[1 + i] as usize)
}

/// Decompresses any element, with all checks.
unsafe fn element(state: &mut SnappyState, start: *mut u8) {
    unsafe {
        require(state.input < state.input_end && state.output <= state.output_end, BROKEN);
        let data = from_raw_parts(state.input, state.input_end.offset_from_unsigned(state.input));
        let room = state.output_end.offset_from_unsigned(state.output);
        let tag = data[0] as usize;
        let (len, size);
        if tag & 3 == 0 {
            let literal = literal(data);
            (len, size) = (literal.len(), literal.end);
            require(len <= room, BROKEN);
            // More of them may follow.
            state.chunk = FIRST_CHUNK;
            state.output.copy_from_nonoverlapping(data[literal].as_ptr(), len);
        } else {
            let offset;
            (len, offset, size) = match tag & 3 {
                1 => ((tag >> 2 & 7) + 4, (tag >> 5) << 8 | number(data, 1), 2),
                2 => ((tag >> 2) + 1, number(data, 2), 3),
                _ => ((tag >> 2) + 1, number(data, 4), 5),
            };
            let done = state.output.offset_from_unsigned(start);
            require(offset > 0 && offset <= done && len <= room, BROKEN);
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
#[path = "../tests/queries/random_snappy.rs"]
mod random_snappy;

#[cfg(test)]
pub mod tests {
    use super::{
        random_snappy::{compress, copy, literal_len, page, random_offset},
        *,
    };
    use crate::parquet::content::FIRST_STEP;
    use std::ptr::null_mut;

    pub struct Random(pub u64);

    impl Random {
        pub fn below(&mut self, n: usize) -> usize {
            (random::next(&mut self.0) % n as u64) as usize
        }
    }

    /// Memory between two pages that can't be accessed.
    pub struct Guarded {
        start: *mut u8,
        mapped: usize,
        page: usize,
    }

    impl Guarded {
        pub fn new(len: usize) -> Self {
            let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
            let mapped = len.next_multiple_of(page) + 2 * page;
            unsafe {
                let start = libc::mmap(null_mut(), mapped, libc::PROT_NONE, libc::MAP_PRIVATE | libc::MAP_ANON, -1, 0);
                assert_ne!(start, libc::MAP_FAILED);
                assert_eq!(libc::mprotect(start.byte_add(page), mapped - 2 * page, libc::PROT_READ | libc::PROT_WRITE), 0);
                Guarded { start: start.cast(), mapped, page }
            }
        }

        /// The first byte after the first guard.
        pub fn start(&self) -> *mut u8 {
            self.start.wrapping_add(self.page)
        }

        /// A copy of the bytes that ends `padding` bytes before the second guard.
        pub fn at_end(bytes: &[u8], padding: usize) -> (Self, &'static [u8]) {
            let guarded = Guarded::new(bytes.len() + padding);
            unsafe {
                let start = guarded.start.add(guarded.mapped - guarded.page - padding - bytes.len());
                start.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
                (guarded, from_raw_parts(start, bytes.len()))
            }
        }
    }

    impl Drop for Guarded {
        fn drop(&mut self) {
            unsafe { libc::munmap(self.start.cast(), self.mapped) };
        }
    }

    /// Bytes that compress in different ways.
    pub fn samples(len: usize) -> Vec<Vec<u8>> {
        let mut state = Random(1);
        let mut numbers = |next: &mut dyn FnMut(u64, u64) -> u64| -> Vec<u8> {
            (0..len as u64 / 8 + 1).flat_map(|i| next(i, state.below(1 << 31) as u64).to_le_bytes()).take(len).collect()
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
            numbers(&mut |i, r| if i / 1000 % 7 == 0 { r << 33 ^ r << 11 ^ r } else { i / 5 }),
            (0..).flat_map(|i: u64| format!("https://example.com/{}/page?id={}", i * i % 91, i * 7919 % 1009).into_bytes()).take(len).collect(),
        ]
    }

    /// A page with elements that compressors rarely write, and its output.
    pub fn random_page(random: &mut Random) -> (Vec<u8>, Vec<u8>) {
        let below = &mut |n| random.below(n);
        let (mut elements, mut output) = (vec![], vec![]);
        let literals = 1 + below(3);
        for _ in 0..below(60) {
            if output.is_empty() || below(3) < literals {
                let len = literal_len(below);
                let bytes: Vec<u8> = (0..len).map(|_| below(256) as u8).collect();
                random_snappy::literal(&bytes, &mut elements, below);
                output.extend(bytes);
            } else {
                let (offset, len) = (random_offset(output.len(), below), 1 + below(64));
                copy(offset, len, &mut elements, below);
                (0..len).for_each(|_| output.push(output[output.len() - offset]));
            }
        }
        (page(output.len(), &elements), output)
    }

    /// Decompresses a page in both ways. Returns how many bytes were used in place.
    fn check(page: &[u8], expected: &[u8], name: &str) -> usize {
        let (_guard, page) = Guarded::at_end(page, 64);
        let out = Guarded::new(expected.len() + SLACK);
        unsafe {
            decompress(page, out.start(), expected.len());
            assert!(from_raw_parts(out.start(), expected.len()) == expected, "{name}");
        }
        let in_pieces = |first_step: usize| {
            let out = Guarded::new(expected.len() + SLACK);
            let (mut all, mut in_place) = (Vec::<u8>::new(), 0);
            for piece in unsafe { Pieces::new(page, out.start(), expected.len(), first_step) } {
                match piece {
                    Piece::InPlace(bytes) => {
                        in_place += bytes.len();
                        all.extend(bytes);
                    }
                    Piece::Buffered(bytes) => all.extend(bytes),
                }
            }
            assert!(all == expected, "{name}, in pieces with a first step of {first_step}");
            in_place
        };
        assert_eq!(in_pieces(100), in_pieces(FIRST_STEP));
        in_pieces(usize::MAX)
    }

    #[test]
    fn matches_another_implementation() {
        for len in [0, 1, 15, 16, 17, 100, 255, 300, 1000, 5000, 70_000, 1_000_000] {
            for (i, sample) in samples(len).into_iter().enumerate() {
                let page = snap::raw::Encoder::new().compress_vec(&sample).unwrap();
                let in_place = check(&page, &sample, &format!("sample {i} with {len} bytes"));
                // Even in random bytes, something short can come twice.
                if i == 1 && len >= 5000 {
                    assert!(in_place > len / 10 * 9, "{in_place} of {len}");
                }
            }
        }
    }

    /// If someone only needs the start of a page, the rest isn't decompressed. After that, the steps are larger, so there are few.
    #[test]
    fn only_as_much_as_needed() {
        const LEN: usize = 1_000_000;
        for i in [0, 2, 3, 4, 6] {
            let page = snap::raw::Encoder::new().compress_vec(&samples(LEN)[i]).unwrap();
            let ((_guard, page), out) = (Guarded::at_end(&page, 64), Guarded::new(LEN + SLACK));
            let sizes: Vec<usize> = unsafe { Pieces::new(page, out.start(), LEN, FIRST_STEP) }.map(|piece| match piece {
                Piece::InPlace(bytes) | Piece::Buffered(bytes) => bytes.len(),
            }).collect();
            assert!(sizes[0] <= FIRST_STEP + SLACK && sizes.len() <= 7, "sample {i}: {sizes:?}");
        }
    }

    #[test]
    fn random_elements() {
        let mut random = Random(2);
        for len in [0, 1, 7, 100, 5000, 70_000, 200_000] {
            for (i, sample) in samples(len).into_iter().enumerate() {
                for _ in 0..5 {
                    let page = compress(&sample, &mut |n| random.below(n));
                    assert!(snap::raw::Decoder::new().decompress_vec(&page).unwrap() == sample);
                    check(&page, &sample, &format!("sample {i} with {len} bytes"));
                }
            }
        }
    }

    #[test]
    fn random_pages() {
        let mut random = Random(1);
        for i in 0..1000 {
            let (page, output) = random_page(&mut random);
            assert!(snap::raw::Decoder::new().decompress_vec(&page).unwrap() == output);
            check(&page, &output, &format!("page {i}"));
        }
    }
}
