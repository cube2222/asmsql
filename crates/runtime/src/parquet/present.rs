//! Finds out for each row whether a struct is there. A file has no column for that, but the definition levels of every column in the struct say so as well. So this only reads
//! those of one of them.

use super::{
    column::{NestedPage, Opening},
    content::PageBuffer,
    lists::Levels as NestedLevels,
    metadata::Page,
    pages::{Ahead, Pages},
    runs::{Definition, Levels},
};
use crate::{
    broken::require,
    limit::{Buffer, ReadMemory},
    sink::BATCH,
};
use compiler::{ColumnBatch, ROWS_PER_STEP};
use std::ptr::null;

/// Buffers that are used again for the next morsel.
#[derive(Default)]
pub struct PresentBuffers {
    page: PageBuffer,
    ahead: Ahead,
    levels: [Buffer<u8>; 2],
    valid: Vec<u8>,
    unpacked: [Vec<u8>; 2],
    /// For the rows that weren't asked for yet, whether there's a struct.
    next: Vec<bool>,
}

pub struct PresentReader<'a> {
    pages: Pages<'a>,
    definition: Definition,
    /// If the column has lists, how many bits their repetition levels have.
    repetition: Option<usize>,
    open: Option<OpenPage<'a>>,
    /// How many levels are left in the page.
    left: usize,
    page: &'a mut PageBuffer,
    levels: &'a mut [Buffer<u8>; 2],
    valid: &'a mut Vec<u8>,
    unpacked: &'a mut [Vec<u8>; 2],
    next: &'a mut Vec<bool>,
    memory: &'a ReadMemory<'a>,
}

enum OpenPage<'a> {
    /// There's a level for each row.
    Rows(Levels<'a>),
    /// Each row can have several ones, and starts where the repetition level is 0.
    Values([NestedLevels<'a>; 2]),
}

/// A struct that's there is true.
static VALUES: [i32; BATCH + ROWS_PER_STEP] = [1; BATCH + ROWS_PER_STEP];

/// The same for structs in lists. A [`ListReader`](super::lists::ListReader) finds out from the levels where these are, so there's nothing to read but the levels.
pub struct PresentValues<'a> {
    pages: Pages<'a>,
    page: &'a mut PageBuffer,
    memory: &'a ReadMemory<'a>,
}

impl<'a> PresentValues<'a> {
    pub fn new(pages: Vec<Page<'a>>, buffers: &'a mut PresentBuffers, memory: &'a ReadMemory<'a>) -> Self {
        let mut pages = Pages::new(pages, &mut buffers.ahead, memory);
        pages.dictionary();
        PresentValues { pages, page: &mut buffers.page, memory }
    }

    pub fn next_page(&mut self, levels: &mut [Buffer<u8>; 2]) -> Option<NestedPage<'a>> {
        let page = self.pages.next_if_any(self.page)?;
        let (levels, _) = page.open_nested(levels, Opening::InSteps, self.page, self.memory);
        Some(NestedPage { values: page.values, levels })
    }

    /// Up to a whole batch.
    pub fn read(&self) -> *const u8 {
        VALUES.as_ptr().cast()
    }
}

impl<'a> PresentReader<'a> {
    /// If the struct can't be null, this doesn't look at the pages.
    pub fn new(definition: Definition, repetition: Option<usize>, pages: Vec<Page<'a>>, buffers: &'a mut PresentBuffers, memory: &'a ReadMemory<'a>) -> Self {
        let PresentBuffers { page, ahead, levels, valid, unpacked, next } = buffers;
        next.clear();
        let mut pages = Pages::new(pages, ahead, memory);
        pages.dictionary();
        PresentReader { pages, definition, repetition, open: None, left: 0, page, levels, valid, unpacked, next, memory }
    }

    /// Makes sure that there's a page with levels.
    fn open(&mut self) {
        while self.left == 0 {
            let page = self.pages.next_if_any(self.page);
            require(page.is_some(), "a column has fewer rows than its row group");
            let page = page.expect("that was checked just now");
            self.left = page.values;
            self.open = Some(match self.repetition {
                None => {
                    let (levels, _) = page.open(true, &mut self.levels[0], Opening::InSteps, self.page, self.memory);
                    OpenPage::Rows(Levels::new(levels.expect("the struct can be null"), self.definition))
                }
                Some(width) => {
                    let ([repetition, definition], _) = page.open_nested(self.levels, Opening::InSteps, self.page, self.memory);
                    let of_definition = (u8::BITS - self.definition.most.leading_zeros()) as usize;
                    OpenPage::Values([NestedLevels::new(repetition, width), NestedLevels::new(definition, of_definition)])
                }
            });
        }
    }

    /// The next rows, up to a whole batch. The result is valid until the next call.
    pub fn read(&mut self, rows: usize) -> ColumnBatch {
        let present = if self.definition.present == 0 { rows } else { self.take(rows) };
        ColumnBatch { values: VALUES.as_ptr().cast(), valid: if present == rows { null() } else { self.valid.as_ptr() } }
    }

    pub fn skip(&mut self, mut rows: usize) {
        while rows > 0 && self.definition.present > 0 {
            if self.repetition.is_none() && self.left == 0 {
                // Pages where nothing is needed don't even have to be decompressed.
                rows = self.pages.skip(rows);
            }
            let now = rows.min(BATCH);
            self.take(now);
            rows -= now;
        }
    }

    /// Sets a bit for each of the next rows with a struct. Returns how many that are.
    fn take(&mut self, rows: usize) -> usize {
        self.valid.clear();
        // Others look at 8 bytes at once.
        self.valid.resize(rows.div_ceil(8) + 16, 0);
        let (mut done, mut present) = (0, 0);
        while self.repetition.is_none() && done < rows {
            self.open();
            let now = (rows - done).min(self.left);
            let Some(OpenPage::Rows(levels)) = &mut self.open else { unreachable!("there are no lists") };
            present += levels.read(self.valid, done, now);
            done += now;
            self.left -= now;
        }
        if done == rows {
            return present;
        }
        while self.next.len() < rows {
            self.open();
            let now = self.left.min(BATCH);
            let Some(OpenPage::Values(levels)) = &mut self.open else { unreachable!("there are lists") };
            levels.iter_mut().zip(&mut *self.unpacked).for_each(|(levels, to)| levels.read(now, to));
            let [repetition, definition] = &*self.unpacked;
            // Whatever comes after the first value of a row belongs to its lists.
            let starts = repetition.iter().zip(definition).filter(|(repetition, _)| **repetition == 0);
            self.next.extend(starts.map(|(_, definition)| *definition >= self.definition.present));
            self.left -= now;
        }
        for (row, is_there) in self.next.drain(..rows).enumerate() {
            self.valid[row / 8] |= (is_there as u8) << (row % 8);
            present += is_there as usize;
        }
        present
    }
}
