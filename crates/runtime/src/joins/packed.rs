//! Rows of joins while they are on disk, or wait for that: all values of a row are next to each other, in 64-bit words.
//!
//! ```text
//! │ numbers of the key │ texts and 64-bit values │ 32-bit values │ a bit for each column, if some can be null │
//! ```

use crate::{Result, batch::Columns, sink::BATCH};
use compiler::{ColumnBatch, ColumnType, ROWS_PER_STEP};
use std::ptr::null;

/// Where the values of a row are.
#[derive(Clone, Debug)]
pub struct RowLayout {
    /// How many numbers of a key come first.
    pub width: usize,
    /// For each column, the byte where it starts, its type, and whether it can be null.
    columns: Vec<(usize, ColumnType, bool)>,
    /// The word with the bits of the first 64 columns, if any can be null.
    present: Option<usize>,
    /// How many words a row has, and at which of them texts start.
    pub words: usize,
    pub texts: Vec<usize>,
}

impl RowLayout {
    /// `key` is how many numbers the key has, and which of them start a text. For each column, there's its type and whether it can be null. If something has 16 bytes, it's a text.
    pub fn new((width, texts): (usize, &[usize]), types: &[(ColumnType, bool)]) -> Self {
        let mut next = width * 8;
        let mut texts = texts.to_vec();
        let mut columns = vec![(0, ColumnType::Int32, false); types.len()];
        for is_wide in [true, false] {
            for (column, (ty, can_be_null)) in columns.iter_mut().zip(types).filter(|(_, (ty, _))| (ty.width() >= 8) == is_wide) {
                *column = (next, *ty, *can_be_null);
                if *ty == ColumnType::Text {
                    texts.push(next / 8);
                }
                next += ty.width();
            }
        }
        let next = next.div_ceil(8);
        let can_be_null = types.iter().any(|(_, can_be_null)| *can_be_null);
        let words = next + if can_be_null { types.len().div_ceil(64) } else { 0 };
        // Rows without any values still have to be counted.
        RowLayout { width, columns, present: can_be_null.then_some(next), words: words.max(1), texts }
    }

    /// The same with one more number after everything else, which is never null.
    pub fn with_number(&self) -> Self {
        let mut layout = self.clone();
        layout.columns.push((self.size(), ColumnType::Int32, false));
        layout.words += 1;
        layout
    }

    /// How many bytes a row has.
    pub fn size(&self) -> usize {
        self.words * 8
    }

    /// Prepares rows at these places, before any of their columns are there.
    ///
    /// # Safety
    /// There has to be room for a row at each place. That goes for the others as well.
    pub unsafe fn start(&self, places: &[*mut u64]) {
        let Some(first) = self.present else { return };
        for place in places {
            (first..self.words).for_each(|word| unsafe { place.add(word).write(u64::MAX) });
        }
    }

    /// Writes the numbers of their keys.
    ///
    /// # Safety
    /// See `start`.
    pub unsafe fn put_keys(&self, keys: &[i64], places: &[*mut u64]) {
        for (key, place) in keys.chunks_exact(self.width).zip(places) {
            unsafe { place.copy_from_nonoverlapping(key.as_ptr().cast(), self.width) };
        }
    }

    /// Writes the values of a column, one for each place. With `rows`, only those at some positions. `is_present` is about the number of a place.
    ///
    /// # Safety
    /// See `start`.
    pub unsafe fn put(&self, column: usize, values: *const u8, rows: Option<&[u32]>, is_present: Option<&dyn Fn(usize) -> bool>, places: &[*mut u64]) {
        let (at, ty, can_be_null) = self.columns[column];
        unsafe {
            match ty {
                ColumnType::Int32 => scatter::<4>(values, rows, at, places),
                ColumnType::Int64 => scatter::<8>(values, rows, at, places),
                ColumnType::Text => scatter::<16>(values, rows, at, places),
            }
        }
        if let (Some(first), Some(is_present)) = (self.present.filter(|_| can_be_null), is_present) {
            let (word, bit) = (first + column / 64, 1 << (column % 64));
            for (_, place) in places.iter().enumerate().filter(|(row, _)| !is_present(*row)) {
                unsafe { *place.add(word) &= !bit };
            }
        }
    }

    /// Reads the values of a column from some rows, one after the other. Then `values` has these, and `present` a byte for each row, or nothing if no value is null.
    pub fn get(&self, column: usize, rows: &[u64], values: &mut Vec<u8>, present: &mut Vec<u8>) {
        let (at, ty, can_be_null) = self.columns[column];
        let count = rows.len() / self.words;
        let before = values.len();
        values.reserve(count * ty.width());
        let to = unsafe { values.as_mut_ptr().add(before) };
        unsafe {
            match ty {
                ColumnType::Int32 => gather::<4>(rows, self.words, at, to),
                ColumnType::Int64 => gather::<8>(rows, self.words, at, to),
                ColumnType::Text => gather::<16>(rows, self.words, at, to),
            }
            values.set_len(before + count * ty.width());
        }
        let Some(first) = self.present.filter(|_| can_be_null) else { return };
        let (word, shift) = (first + column / 64, column % 64);
        let is_present = |row: &[u64]| (row[word] >> shift & 1) as u8;
        if present.is_empty() && rows.chunks_exact(self.words).all(|row| is_present(row) == 1) {
            return;
        }
        // Those before had none.
        present.resize(before / ty.width(), 1);
        present.extend(rows.chunks_exact(self.words).map(is_present));
    }

    /// Something in this column has the size of a text, but isn't one.
    pub fn is_no_text(&mut self, column: usize) {
        let at = self.columns[column].0 / 8;
        self.texts.retain(|other| *other != at);
    }

    pub fn ty(&self, column: usize) -> ColumnType {
        self.columns[column].1
    }
}

unsafe fn scatter<const WIDTH: usize>(values: *const u8, rows: Option<&[u32]>, at: usize, places: &[*mut u64]) {
    let put = |row: usize, place: &*mut u64| unsafe { place.cast::<u8>().add(at).copy_from_nonoverlapping(values.add(row * WIDTH), WIDTH) };
    match rows {
        None => places.iter().enumerate().for_each(|(row, place)| put(row, place)),
        Some(rows) => rows.iter().zip(places).for_each(|(row, place)| put(*row as usize, place)),
    }
}

unsafe fn gather<const WIDTH: usize>(rows: &[u64], words: usize, at: usize, to: *mut u8) {
    let from = rows.as_ptr().cast::<u8>();
    for row in 0..rows.len() / words {
        unsafe { to.add(row * WIDTH).copy_from_nonoverlapping(from.add(row * words * 8 + at), WIDTH) };
    }
}

/// Rows that go through a stage again, now that they are in memory. Only some of the scan's columns are there.
pub struct ReadAgain<'r> {
    layout: &'r RowLayout,
    /// For each column of the scan, which one of the layout it is.
    columns: &'r [Option<usize>],
    rows: &'r [u64],
    buffers: &'r mut Vec<Buffers>,
}

#[derive(Default)]
pub struct Buffers {
    values: Vec<u8>,
    present: Vec<u8>,
    valid: Vec<u8>,
}

impl<'r> ReadAgain<'r> {
    /// Not more than a batch of rows.
    pub fn new(layout: &'r RowLayout, columns: &'r [Option<usize>], rows: &'r [u64], buffers: &'r mut Vec<Buffers>) -> Self {
        debug_assert!(rows.len() <= BATCH * layout.words);
        buffers.resize_with(columns.len(), Buffers::default);
        ReadAgain { layout, columns, rows, buffers }
    }
}

impl Columns for ReadAgain<'_> {
    fn all(&mut self, column: usize) -> Result<ColumnBatch> {
        let own = self.columns[column].expect("everything that's needed again was kept");
        let Buffers { values, present, valid } = &mut self.buffers[column];
        values.clear();
        present.clear();
        self.layout.get(own, self.rows, values, present);
        // Kernels read whole steps, and after texts even more.
        values.resize((BATCH + ROWS_PER_STEP) * self.layout.ty(own).width(), 0);
        if present.is_empty() {
            return Ok(ColumnBatch { values: values.as_ptr(), valid: null() });
        }
        valid.clear();
        for present in present.chunks(64) {
            let word = present.iter().enumerate().fold(0u64, |word, (i, present)| word | (*present as u64) << i);
            valid.extend(word.to_le_bytes());
        }
        Ok(ColumnBatch { values: values.as_ptr(), valid: valid.as_ptr() })
    }

    fn some(&mut self, _: usize, _: &[u32], _: bool) -> Result<Option<ColumnBatch>> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rows of all kinds of columns are the same after packing them in any order, also those that are null.
    #[test]
    fn rows_come_back() {
        let mut state = 3;
        let mut below = |n: usize| (random::next(&mut state) % n as u64) as usize;
        for _ in 0..200 {
            let types: Vec<(ColumnType, bool)> = (0..below(70)).map(|_| ([ColumnType::Int32, ColumnType::Int64, ColumnType::Text][below(3)], below(3) == 0)).collect();
            let (width, count) = (below(3), 1 + below(100));
            let layout = RowLayout::new((width, &[]), &types);
            assert_eq!(layout.texts.len(), types.iter().filter(|(ty, _)| *ty == ColumnType::Text).count());
            let keys: Vec<i64> = (0..count * width).map(|_| below(1 << 40) as i64).collect();
            let mut columns: Vec<(Vec<u8>, Vec<bool>)> = vec![];
            for (ty, can_be_null) in &types {
                columns.push(((0..count * ty.width()).map(|_| below(256) as u8).collect(), (0..count).map(|_| !can_be_null || below(4) > 0).collect()));
            }
            let mut rows = vec![7u64; count * layout.words];
            let mut order: Vec<usize> = (0..count).collect();
            (1..count).for_each(|i| order.swap(i, below(i + 1)));
            let places: Vec<*mut u64> = order.iter().map(|row| unsafe { rows.as_mut_ptr().add(row * layout.words) }).collect();
            unsafe {
                layout.start(&places);
                if width > 0 {
                    layout.put_keys(&keys, &places);
                }
                for (column, (values, present)) in columns.iter().enumerate() {
                    let is_present = |row: usize| present[row];
                    layout.put(column, values.as_ptr(), None, if present.contains(&false) { Some(&is_present) } else { None }, &places);
                }
            }
            for (row, key) in keys.chunks_exact(width.max(1)).enumerate().filter(|_| width > 0) {
                assert_eq!(rows[order[row] * layout.words..][..width].iter().map(|number| *number as i64).collect::<Vec<_>>(), key);
            }
            for (column, (expected, expected_present)) in columns.iter().enumerate() {
                let (mut values, mut present) = (vec![], vec![]);
                // In two parts, so that the first nulls can be in the second one.
                let half = count / 2 * layout.words;
                layout.get(column, &rows[..half], &mut values, &mut present);
                layout.get(column, &rows[half..], &mut values, &mut present);
                let size = types[column].0.width();
                for row in 0..count {
                    assert_eq!(values[order[row] * size..][..size], expected[row * size..][..size]);
                    assert_eq!(present.get(order[row]).is_none_or(|present| *present == 1), expected_present[row]);
                }
                assert!(present.is_empty() || present.len() == count);
            }
        }
    }
}
