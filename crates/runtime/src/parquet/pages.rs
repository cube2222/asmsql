//! Goes through the pages of a column, and decompresses some of them ahead of time.

use super::{
    content::PADDING,
    metadata::{Codec, Page, PageKind},
};
use crate::zstd::{self, Task};
use std::{mem::swap, slice::from_raw_parts, vec::IntoIter};

/// The most pages to decompress at once, and how many compressed blocks they can have.
const AT_ONCE: usize = compiler::zstd::LANES;

pub struct Pages<'a> {
    pages: IntoIter<Page<'a>>,
    ahead: &'a mut Ahead,
    /// Whether a page wasn't needed before, so maybe others aren't either.
    was_skipped: bool,
}

/// The content of the next pages.
#[derive(Default)]
pub struct Ahead {
    buffers: [Vec<u8>; AT_ONCE],
    /// Which of the buffers belong to pages that come next.
    next: usize,
    end: usize,
}

impl<'a> Pages<'a> {
    pub fn new(pages: Vec<Page<'a>>, ahead: &'a mut Ahead) -> Self {
        (ahead.next, ahead.end) = (0, 0);
        Pages { pages: pages.into_iter(), ahead, was_skipped: false }
    }

    /// The dictionary, if there is one. It can only be the first page.
    pub fn dictionary(&mut self) -> Option<Page<'a>> {
        let is_dictionary = self.pages.as_slice().first().is_some_and(|page| matches!(page.kind, PageKind::Dictionary));
        if is_dictionary { self.pages.next() } else { None }
    }

    /// The next page. If it's already decompressed, its content is in `buffer` from now on.
    pub fn next(&mut self, buffer: &mut Vec<u8>) -> Page<'a> {
        if self.ahead.next == self.ahead.end {
            self.look_ahead();
        }
        if self.ahead.next < self.ahead.end {
            swap(buffer, &mut self.ahead.buffers[self.ahead.next]);
            self.ahead.next += 1;
        }
        self.pages.next().expect("the pages have as many rows as the row group")
    }

    /// Skips the next pages, as long as they don't have more than this many rows. Returns how many rows are left to skip.
    pub fn skip(&mut self, mut rows: usize) -> usize {
        while let Some(page) = self.pages.as_slice().first()
            && page.values <= rows
        {
            rows -= page.values;
            self.pages.next();
            self.was_skipped = true;
            self.ahead.next = self.ahead.end.min(self.ahead.next + 1);
        }
        rows
    }

    /// Small pages with zstd take a lot less time if there are several at once.
    fn look_ahead(&mut self) {
        if self.was_skipped {
            return;
        }
        let pages = self.pages.as_mut_slice();
        let mut left = AT_ONCE;
        let fits = |page: &&mut Page| {
            if page.codec != Some(Codec::Zstd) || page.is_sampled {
                return false;
            }
            // Without any compressed blocks, the page is used in place.
            let blocks = zstd::compressed_blocks(page.data);
            let fits = (1..=left).contains(&blocks);
            left -= if fits { blocks } else { 0 };
            fits
        };
        let count = pages.iter_mut().take_while(fits).count();
        if count < 2 {
            return;
        }
        let mut tasks = Vec::with_capacity(count);
        for (page, buffer) in pages[..count].iter_mut().zip(&mut self.ahead.buffers) {
            let len = page.uncompressed_len + PADDING.max(zstd::SLACK);
            if buffer.len() < len {
                buffer.resize(len, 0);
            }
            tasks.push(Task::new(page.data, buffer.as_mut_ptr(), page.uncompressed_len));
            page.codec = None;
            page.data = unsafe { from_raw_parts(buffer.as_ptr(), page.uncompressed_len) };
        }
        unsafe { zstd::finish(&mut tasks) };
        (self.ahead.next, self.ahead.end) = (0, count);
    }
}
