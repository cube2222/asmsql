//! Decompresses zstd with generated kernels. See `docs/research/20261228-reading-files.md`.

mod decoder;
mod format;
mod tables;

use crate::{
    broken::require,
    parquet::content::{PADDING, Piece},
};
use compiler::zstd::{self, LANES};
use decoder::Decoder;
pub use decoder::Task;
pub use format::{Blocks, FrameHeader};
use format::{Block, BlockKind};
use std::{cell::RefCell, ops::Range, slice::from_raw_parts};

/// Bytes past the end of the output that may be overwritten.
pub const SLACK: usize = zstd::COPY_SLACK;

/// The shortest block that's used in place, if it wasn't compressed.
const IN_PLACE: usize = 4 << 10;

const BROKEN: &str = "the data in zstd is broken";

/// Compressed data, and how many bytes of the same column come before and after it. Kernels may read them if the data is broken.
#[derive(Clone, Copy)]
pub struct Around<'a> {
    pub data: &'a [u8],
    pub before: usize,
    pub after: usize,
}

/// How many blocks of a page are compressed.
pub fn compressed_blocks(data: &[u8]) -> usize {
    Blocks::new(data).filter(|block| block.kind == BlockKind::Compressed).count()
}

/// Decompresses a whole page.
///
/// # Safety
/// The same as for [`Pieces::new`].
pub unsafe fn decompress(data: Around, out: *mut u8, len: usize) {
    unsafe { finish(&mut [Task::new(data, out, len)]) };
}

/// Decompresses what's left of these pages. Several small ones at once take a lot less time than one after the other.
pub unsafe fn finish(tasks: &mut [Task]) {
    thread_local! {
        static DECODER: RefCell<Decoder> = RefCell::new(Decoder::new());
    }
    let mut left = tasks.iter().flat_map(|task| task.blocks.clone()).filter(|block| block.kind == BlockKind::Compressed).count();
    DECODER.with_borrow_mut(|decoder| {
        loop {
            // About as many blocks each time, because a single one takes much longer than its part of several.
            let now = left.div_ceil(left.div_ceil(LANES).max(1)).max(1);
            if !unsafe { decoder.run(tasks, now) } {
                break;
            }
            left = left.saturating_sub(now);
        }
    });
    require(tasks.iter().all(Task::is_done), BROKEN);
}

/// Decompresses the blocks of a frame in steps, where the output doesn't stay in the same place.
#[derive(Default)]
pub struct Resumed {
    decoder: Option<Box<Decoder>>,
    /// The last three distances.
    recent: [u32; 3],
}

impl Resumed {
    pub fn start_frame(&mut self) {
        self.decoder.get_or_insert_with(|| Box::new(Decoder::new())).start_frame();
        self.recent = decoder::START;
    }

    /// Decompresses these blocks, which have to be complete, and returns how much output they have.
    ///
    /// # Safety
    /// There have to be 64 bytes before and after the blocks, and room for `room + SLACK` bytes at `output`. The `before` bytes in front of that are earlier output of the same frame.
    pub unsafe fn run(&mut self, bytes: &[u8], blocks: Range<usize>, output: *mut u8, before: usize, room: usize) -> usize {
        let around = Around { data: &bytes[blocks.clone()], before: blocks.start, after: bytes.len() - 64 - blocks.end };
        let mut task = Task::resumed(around, output, before, room, self.recent);
        let decoder = self.decoder.as_mut().expect("the frame was started");
        while unsafe { decoder.run(std::slice::from_mut(&mut task), LANES) } {}
        self.recent = task.recent();
        task.output().addr() - output.addr()
    }
}

/// The output of a page, in pieces. Blocks that weren't compressed don't have to be copied, as long as only such blocks came before.
pub struct Pieces<'a> {
    /// It's behind `next` if some blocks were used in place. They are copied if there's a compressed one after them, because that can refer
    /// to them.
    task: Task<'a>,
    next: Blocks<'a>,
    out: *mut u8,
    /// How much output came before the next piece, and how much there is.
    done: usize,
    len: usize,
    /// If probably only the start of the page is needed, how much to decompress at first. The tables of a page have to stay until the
    /// next step, so it has its own decoder.
    steps: Option<(Box<Decoder>, usize)>,
}

impl<'a> Pieces<'a> {
    /// # Safety
    /// It must be possible to read 64 bytes after what comes after `data`, and as many before it as the header of a Parquet page has, and to
    /// write `len + SLACK` bytes to `out`, or `len + PADDING` if that is more, where `len` is the length of the output.
    ///
    /// `first_step` is about how much to decompress at first, see [`FIRST_STEP`](crate::parquet::content::FIRST_STEP). It's always whole
    /// blocks, and most of those have 128 KB.
    pub unsafe fn new(data: Around<'a>, out: *mut u8, len: usize, first_step: usize) -> Self {
        let task = Task::new(data, out, len);
        let steps = (first_step < len).then(|| (Box::new(Decoder::new()), first_step));
        Pieces { next: task.blocks.clone(), task, out, done: 0, len, steps }
    }
}

impl<'a> Iterator for Pieces<'a> {
    type Item = Piece<'a>;

    fn next(&mut self) -> Option<Piece<'a>> {
        if self.done == self.len {
            return None;
        }
        let mut after = self.next.clone();
        if let Some(Block { kind: BlockKind::Stored, data, .. }) = after.next()
            && data.len() >= IN_PLACE
        {
            self.next = after;
            self.done += data.len();
            require(self.done <= self.len, BROKEN);
            return Some(Piece::InPlace(data));
        }
        unsafe {
            let from = self.out.add(self.done);
            match &mut self.steps {
                None => finish(std::slice::from_mut(&mut self.task)),
                Some((decoder, first)) => {
                    let until = self.out.wrapping_add(self.len.min(self.done + self.done.max(*first)));
                    while self.task.output() < until && decoder.run(std::slice::from_mut(&mut self.task), 1) {}
                }
            }
            self.next = self.task.blocks.clone();
            let piece = from_raw_parts(from, self.task.output().offset_from_unsigned(from));
            require(!piece.is_empty(), BROKEN);
            self.done += piece.len();
            if self.done == self.len {
                // It's the last piece. Kernels have written something after it, which nobody may find there.
                self.out.add(self.len).write_bytes(0, PADDING);
            }
            Some(Piece::Buffered(piece))
        }
    }
}

#[cfg(test)]
#[path = "../tests/queries/random_zstd.rs"]
mod random_zstd;

#[cfg(test)]
pub mod tests {
    pub use super::random_zstd::compress;
    use super::{random_zstd, *};
    use crate::{
        parquet::content::FIRST_STEP,
        snappy::tests::{Guarded, Random, samples},
    };

    /// A page with this many readable bytes before it. Nothing after its padding is readable.
    pub fn around(data: &[u8], before: usize) -> Around<'_> {
        Around { data, before, after: 0 }
    }

    /// Decompresses a page in all ways. Returns the sizes of its pieces.
    fn check(data: &[u8], expected: &[u8], name: &str) -> Vec<usize> {
        // Nothing after the padding can be read, and nothing after the slack can be written.
        let (_guard, page) = Guarded::at_end(data, 64);
        let (_out_guard, out) = Guarded::at_end(expected, SLACK);
        let out = out.as_ptr().cast_mut();
        unsafe {
            out.write_bytes(0xee, expected.len());
            decompress(around(page, 0), out, expected.len());
            assert!(from_raw_parts(out, expected.len()) == expected, "{name}");
        }
        // The same for what comes before them. The smallest header of a page has more than this.
        const BEFORE: usize = 16;
        let start = Guarded::new(BEFORE + data.len() + 64);
        let out = Guarded::new(expected.len() + PADDING.max(SLACK));
        unsafe {
            let page = start.start().add(BEFORE);
            page.copy_from_nonoverlapping(data.as_ptr(), data.len());
            decompress(around(from_raw_parts(page, data.len()), BEFORE), out.start(), expected.len());
            assert!(from_raw_parts(out.start(), expected.len()) == expected, "{name}, at the start");
        }
        let in_pieces = |first_step: usize| {
            let out = Guarded::new(expected.len() + PADDING.max(SLACK));
            let pieces = unsafe { Pieces::new(around(page, 0), out.start(), expected.len(), first_step) };
            let (all, sizes): (Vec<&[u8]>, Vec<usize>) = pieces.map(|(Piece::InPlace(bytes) | Piece::Buffered(bytes))| (bytes, bytes.len())).unzip();
            assert!(all.concat() == expected, "{name}, in pieces with a first step of {first_step}");
            sizes
        };
        in_pieces(100);
        in_pieces(usize::MAX);
        in_pieces(FIRST_STEP)
    }

    /// Several pages at once, of any size.
    #[test]
    fn several_pages() {
        let mut random = Random(3);
        for i in 0..200 {
            let pages: Vec<(Vec<u8>, Vec<u8>)> = (0..1 + random.below(6))
                .map(|_| {
                    let most = [10, 5000, 300_000][random.below(3)];
                    let len = random.below(most);
                    let sample = samples(len).swap_remove(random.below(7));
                    (compress(&sample, &mut |n| random.below(n)), sample)
                })
                .collect();
            let guarded: Vec<_> = pages.iter().map(|(page, sample)| (Guarded::at_end(page, 64), Guarded::at_end(sample, SLACK))).collect();
            let task = |((_, page), (_, out)): &((_, &'static [u8]), (_, &'static [u8]))| {
                unsafe { out.as_ptr().cast_mut().write_bytes(0xee, out.len()) };
                Task::new(around(page, 0), out.as_ptr().cast_mut(), out.len())
            };
            unsafe { finish(&mut guarded.iter().map(task).collect::<Vec<_>>()) };
            assert!(pages.iter().zip(&guarded).all(|((_, sample), (_, (_, out)))| sample == out), "pages {i}");
        }
    }

    /// One kernel needs 8 bytes of output before it starts. Two sequences can have fewer.
    #[test]
    fn short_sequences_at_the_start() {
        let mut data = vec![b'a'; 7];
        let mut sequences = vec![random_zstd::sequence(1, 1, 3), random_zstd::sequence(1, 0, 3)];
        // The next one can't refer to 8 bytes before yet.
        data.extend(b"bcaaaaa");
        sequences.push(random_zstd::sequence(7, 2, 5));
        for i in 0..1000 {
            data.push(i as u8);
            data.extend_from_within(data.len() - 8..data.len() - 1);
            sequences.push(random_zstd::sequence(8, 1, 7));
        }
        sequences.push(random_zstd::sequence(0, 0, 0));
        for seed in 0..20 {
            let mut random = Random(seed);
            let page = random_zstd::with_matches(&data, &sequences, &mut |n| random.below(n));
            check(&page, &data, &format!("seed {seed}"));
        }
    }

    /// The number of sequences is stored in another way if there are more than 32,511 of them.
    #[test]
    fn many_sequences() {
        let mut random = Random(5);
        for count in [127, 128, 32_511, 32_512, 40_000] {
            let mut data: Vec<u8> = (0..500).map(|_| random.below(256) as u8).collect();
            let mut sequences = vec![];
            for i in 0..count {
                let distance = 3 + random.below(200);
                data.extend_from_within(data.len() - distance..data.len() - distance + 3);
                sequences.push(random_zstd::sequence(distance, if i == 0 { 500 } else { 0 }, 3));
            }
            sequences.push(random_zstd::sequence(0, 0, 0));
            let page = random_zstd::with_matches(&data, &sequences, &mut |n| random.below(n));
            assert!(page.len() < data.len(), "it should be compressed");
            check(&page, &data, &format!("{count} sequences"));
        }
    }

    /// The highest levels have the longest matches and the most different tables.
    #[test]
    fn all_levels() {
        for (i, sample) in samples(300_000).into_iter().enumerate() {
            for level in (-7..=22).chain([-100]) {
                let mut page = vec![0; zstd_safe::compress_bound(sample.len())];
                let len = zstd_safe::compress(&mut page[..], &sample, level).unwrap();
                check(&page[..len], &sample, &format!("sample {i} at level {level}"));
            }
        }
    }

    #[test]
    fn random_pages() {
        let mut random = Random(1);
        for len in [0, 1, 7, 100, 1000, 5000, 70_000, 200_000, 600_000] {
            for (i, sample) in samples(len).into_iter().enumerate() {
                for _ in 0..20 {
                    let page = compress(&sample, &mut |n| random.below(n));
                    check(&page, &sample, &format!("sample {i} with {len} bytes"));
                }
            }
        }
    }

    /// If someone only needs the start of a page, the rest isn't decompressed. After that, the steps are larger, so there are few.
    #[test]
    fn only_as_much_as_needed() {
        const LEN: usize = 2_000_000;
        for (i, sample) in samples(LEN).into_iter().enumerate() {
            let mut page = vec![0; zstd_safe::compress_bound(LEN)];
            let len = zstd_safe::compress(&mut page[..], &sample, 3).unwrap();
            let sizes = check(&page[..len], &sample, &format!("sample {i}"));
            // Those that aren't compressed are all separate, but don't take any time.
            assert!(sizes[0] <= 128 << 10 && (sizes.len() <= 6 || i == 1), "sample {i}: {sizes:?}");
        }
    }
}
