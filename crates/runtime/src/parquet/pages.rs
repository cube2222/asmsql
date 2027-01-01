//! Goes through the pages of a column, and decompresses some of them ahead of time.

use super::{
    content::{PageBuffer, check_size, count_decoder, finished},
    metadata::{Codec, Encoding, Page, PageKind},
};
use crate::{broken::require, limit::ReadMemory, zstd::{self, Task}};
use std::{mem::swap, vec::IntoIter};

/// The most pages to decompress at once, and how many compressed blocks they can have.
const AT_ONCE: usize = ::kernels::generate::zstd::LANES;

pub struct Pages<'a> {
    pages: IntoIter<Page<'a>>,
    ahead: &'a mut Ahead,
    memory: &'a ReadMemory<'a>,
    /// Whether a page wasn't needed before, so maybe others aren't either.
    was_skipped: bool,
}

/// The content of the next pages.
#[derive(Default)]
pub struct Ahead {
    buffers: [PageBuffer; AT_ONCE],
    /// Which of the buffers belong to pages that come next.
    next: usize,
    end: usize,
}

impl<'a> Pages<'a> {
    pub fn new(pages: Vec<Page<'a>>, ahead: &'a mut Ahead, memory: &'a ReadMemory<'a>) -> Self {
        (ahead.next, ahead.end) = (0, 0);
        Pages { pages: pages.into_iter(), ahead, memory, was_skipped: false }
    }

    /// The dictionary, if there is one. It can only be the first page.
    pub fn dictionary(&mut self) -> Option<Page<'a>> {
        let is_dictionary = self.pages.as_slice().first().is_some_and(|page| matches!(page.kind, PageKind::Dictionary));
        if is_dictionary { self.pages.next() } else { None }
    }

    /// The next page. If it's already decompressed, its content is in `buffer` from now on.
    pub fn next(&mut self, buffer: &mut PageBuffer) -> Page<'a> {
        self.next_if_any(buffer).expect("the pages have as many rows as the row group")
    }

    pub fn next_if_any(&mut self, buffer: &mut PageBuffer) -> Option<Page<'a>> {
        if self.ahead.next == self.ahead.end {
            self.look_ahead();
        }
        if self.ahead.next < self.ahead.end {
            swap(buffer, &mut self.ahead.buffers[self.ahead.next]);
            self.ahead.next += 1;
        }
        let page = self.pages.next();
        require(!page.as_ref().is_some_and(|page| matches!(page.kind, PageKind::Missing)), "a page is needed that wasn't read");
        page
    }

    /// Whether the pages with the next `rows` rows all have codes for a dictionary.
    pub fn have_codes(&self, rows: usize) -> bool {
        let mut left = rows;
        for page in self.pages.as_slice() {
            if left == 0 {
                break;
            }
            if !matches!(page.kind, PageKind::V1(Encoding::Dictionary) | PageKind::V2(Encoding::Dictionary, _)) {
                return false;
            }
            left = left.saturating_sub(page.values);
        }
        true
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
        let (mut tasks, mut outputs) = (Vec::with_capacity(count), Vec::with_capacity(count));
        for (page, buffer) in pages[..count].iter_mut().zip(&mut self.ahead.buffers) {
            check_size(Codec::Zstd, page.data.len(), page.uncompressed_len);
            let out = buffer.reserve(page.uncompressed_len, self.memory);
            count_decoder(Codec::Zstd, page.uncompressed_len, self.memory);
            tasks.push(Task::new(page.around(), out, page.uncompressed_len));
            outputs.push(out);
        }
        unsafe { zstd::finish(&mut tasks) };
        for (page, out) in pages[..count].iter_mut().zip(outputs) {
            // Nothing after it belongs to the column anymore.
            (page.codec, page.data, page.after) = (None, finished(out, page.uncompressed_len), 0);
        }
        (self.ahead.next, self.ahead.end) = (0, count);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{limit::unlimited, parquet::content::PADDING};

    /// Pages with 100 rows each, the content of every one, and the bytes that they are in.
    fn pages(count: usize, len: usize) -> Vec<(Vec<u8>, Vec<u8>)> {
        let page = |i: usize| {
            let content: Vec<u8> = (0..len).map(|byte| (byte * byte / 7 + i) as u8 % 50).collect();
            let mut data = vec![0; zstd_safe::compress_bound(len)];
            let compressed = zstd_safe::compress(&mut data[..], &content, 3).unwrap();
            data.truncate(compressed);
            (content, data)
        };
        (0..count).map(page).collect()
    }

    /// The pages without what's before and after them in a file.
    fn padded(pages: &[(Vec<u8>, Vec<u8>)]) -> Vec<Vec<u8>> {
        pages.iter().map(|(_, data)| [&[0; 32][..], data, &[0; PADDING]].concat()).collect()
    }

    fn page(data: &[u8], uncompressed_len: usize, is_sampled: bool) -> Page<'_> {
        let data = &data[32..data.len() - PADDING];
        Page { kind: PageKind::V1(Encoding::Plain), repetition: &[], values: 100, data, before: 32, after: 0, codec: Some(Codec::Zstd), uncompressed_len, is_sampled }
    }

    /// How many pages are decompressed when the first one is needed.
    fn decompressed(count: usize, len: usize, is_sampled: bool) -> usize {
        let all = pages(count, len);
        let padded = padded(&all);
        let (mut ahead, mut buffer) = (Ahead::default(), PageBuffer::default());
        let mut pages = Pages::new(padded.iter().map(|data| page(data, len, is_sampled)).collect(), &mut ahead, unlimited());
        let first = pages.next(&mut buffer);
        let is_done = |page: &Page| page.codec.is_none();
        assert_eq!(is_done(&first), pages.pages.as_slice().first().is_some_and(is_done));
        is_done(&first) as usize + pages.pages.as_slice().iter().filter(|page| is_done(page)).count()
    }

    #[test]
    fn only_some_pages_are_decompressed_ahead() {
        assert_eq!(decompressed(10, 5000, false), 4);
        assert_eq!(decompressed(3, 5000, false), 3);
        assert_eq!(decompressed(1, 5000, false), 0);
        // They have two blocks, three, and five.
        assert_eq!(decompressed(10, 200_000, false), 2);
        assert_eq!(decompressed(10, 300_000, false), 0);
        assert_eq!(decompressed(10, 600_000, false), 0);
        // Samples only need the start of the first one.
        assert_eq!(decompressed(10, 5000, true), 0);
    }

    #[test]
    fn content_of_pages() {
        let all = pages(11, 5000);
        let padded = padded(&all);
        // Which pages to skip.
        for skipped in [vec![], vec![0], vec![2], vec![3, 4], vec![9], (0..11).collect()] {
            let (mut ahead, mut buffer) = (Ahead::default(), PageBuffer::default());
            // Buffers are used again for the next morsel.
            for _ in 0..2 {
                let mut pages = Pages::new(padded.iter().map(|data| page(data, 5000, false)).collect(), &mut ahead, unlimited());
                for (i, (content, data)) in all.iter().enumerate() {
                    if skipped.contains(&i) {
                        assert_eq!(pages.skip(150), if i == 10 { 150 - 100 } else { 50 });
                        continue;
                    }
                    assert_eq!(pages.skip(99), 99);
                    let page = pages.next(&mut buffer);
                    if page.codec.is_none() {
                        assert!(page.data == content && page.data.as_ptr() == buffer.reserve(0, unlimited()), "page {i} without {skipped:?}");
                    } else {
                        assert!(page.data == data, "page {i} without {skipped:?}");
                    }
                    // Pages may not be needed anymore after some of them weren't.
                    assert!(page.codec.is_none() || skipped.iter().any(|skipped| *skipped < i));
                }
            }
        }
    }
}
