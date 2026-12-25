//! Decompresses zstd, with the library that everyone uses.

use crate::parquet::content::Piece;
use std::{
    cell::RefCell,
    slice::{from_raw_parts, from_raw_parts_mut},
};
use zstd_safe::{DCtx, DParameter, InBuffer, OutBuffer};

/// Bytes past the end of the output that may be overwritten.
pub const SLACK: usize = 0;

/// Decompresses a whole page.
///
/// # Safety
/// The same as for [`Pieces::new`].
pub unsafe fn decompress(page: &[u8], out: *mut u8, len: usize) {
    thread_local! {
        static CONTEXT: RefCell<DCtx<'static>> = RefCell::new(DCtx::create());
    }
    let out = unsafe { from_raw_parts_mut(out, len) };
    let written = CONTEXT.with_borrow_mut(|context| context.decompress(out, page));
    assert_eq!(written, Ok(len), "corrupt zstd data");
}

/// The output of a page, in pieces.
pub struct Pieces<'a> {
    page: &'a [u8],
    out: *mut u8,
    len: usize,
    /// How much output there is already.
    done: usize,
    /// If probably only the start of the page is needed.
    steps: Option<Steps>,
}

struct Steps {
    context: DCtx<'static>,
    /// Where the next part of the page starts, and how much of it the library wants to have. That's always one more block.
    next: usize,
    wanted: usize,
    first: usize,
}

impl<'a> Pieces<'a> {
    /// # Safety
    /// It must be possible to write `len + SLACK` bytes to `out`, where `len` is the length of the output.
    ///
    /// `first_step` is about how much to decompress at first, see [`FIRST_STEP`](crate::parquet::content::FIRST_STEP). It's always
    /// whole blocks, and most of those have 128 KB.
    pub unsafe fn new(page: &'a [u8], out: *mut u8, len: usize, first_step: usize) -> Self {
        let steps = (first_step < len).then(|| {
            let mut context = DCtx::create();
            let wanted = context.init().expect("it's new");
            // Otherwise it would write to a buffer of its own first.
            context.set_parameter(DParameter::StableOutBuffer(true)).expect("it's new");
            Steps { context, next: 0, wanted, first: first_step }
        });
        Pieces { page, out, len, done: 0, steps }
    }
}

impl<'a> Iterator for Pieces<'a> {
    type Item = Piece<'a>;

    fn next(&mut self) -> Option<Piece<'a>> {
        if self.done == self.len {
            return None;
        }
        let from = self.done;
        match &mut self.steps {
            None => {
                unsafe { decompress(self.page, self.out, self.len) };
                self.done = self.len;
            }
            Some(steps) => {
                let until = self.done + self.done.max(steps.first);
                while self.done < until.min(self.len) {
                    let mut out = OutBuffer::around_pos(unsafe { from_raw_parts_mut(self.out, self.len) }, self.done);
                    let rest = &self.page[steps.next..];
                    let mut part = InBuffer::around(&rest[..steps.wanted.min(rest.len())]);
                    steps.wanted = steps.context.decompress_stream(&mut out, &mut part).expect("corrupt zstd data");
                    steps.next += part.pos();
                    self.done = out.pos();
                }
            }
        }
        Some(Piece::Buffered(unsafe { from_raw_parts(self.out.add(from), self.done - from) }))
    }
}

#[cfg(test)]
#[path = "../tests/queries/random_zstd.rs"]
mod random_zstd;

#[cfg(test)]
pub mod tests {
    pub use super::random_zstd::compress;
    use super::*;
    use crate::{
        parquet::content::FIRST_STEP,
        snappy::tests::{Guarded, Random, samples},
    };

    /// Decompresses a page in all ways. Returns the sizes of its pieces.
    fn check(page: &[u8], expected: &[u8], name: &str) -> Vec<usize> {
        let (_guard, page) = Guarded::at_end(page, 64);
        let room = || Guarded::new(expected.len() + SLACK);
        let out = room();
        unsafe {
            decompress(page, out.start(), expected.len());
            assert!(from_raw_parts(out.start(), expected.len()) == expected, "{name}");
        }
        let in_pieces = |first_step: usize| {
            let out = room();
            let pieces = unsafe { Pieces::new(page, out.start(), expected.len(), first_step) };
            let (all, sizes): (Vec<&[u8]>, Vec<usize>) = pieces.map(|(Piece::InPlace(bytes) | Piece::Buffered(bytes))| (bytes, bytes.len())).unzip();
            assert!(all.concat() == expected, "{name}, in pieces with a first step of {first_step}");
            sizes
        };
        in_pieces(100);
        in_pieces(usize::MAX);
        in_pieces(FIRST_STEP)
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
            assert!(sizes[0] <= 128 << 10 && sizes.len() <= 6, "sample {i}: {sizes:?}");
        }
    }
}
