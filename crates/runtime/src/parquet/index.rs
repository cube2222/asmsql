//! Finds out which rows of a row group a query can need, with the index of the file. It has the smallest and the largest value of each page. Pages without any of these rows
//! are left out, also those of other columns, whose pages start at other rows. See [the format](https://github.com/apache/parquet-format/blob/master/PageIndex.md).
//!
//! ```text
//! conditions + bounds of pages → ranges of rows → pages of each column with these rows
//! ```
//!
//! An index is only a hint. If it doesn't fit together with the rest of the file, it isn't used.

use super::{
    InFile, ParquetTable, ends_by,
    metadata::{PageBounds, PageIndex, RowGroup},
    search::Success,
    thrift::{Field, Reader},
};
use crate::{
    bound::{Bound, Start},
    broken::{catch, require},
    schedule::Stop,
    storage::Bytes,
};
use compiler::{Condition, FirstKey, KeyCondition, Scan, TextCondition, TextKeyCondition};
use std::{ops::Range, sync::atomic::{AtomicUsize, Ordering::Relaxed}};

/// The index has to rule out at least one in so many rows of a row group. Otherwise, all of it is read at once.
const LEAST_LEFT_OUT: usize = 8;

/// The conditions of a scan, as far as an index can say something about them.
pub struct PageFilter {
    numbers: Vec<Condition>,
    keys: Vec<KeyCondition>,
    texts: Vec<TextCondition>,
    text_keys: Vec<TextKeyCondition>,
    first: Option<First>,
    /// The columns of all of these.
    columns: Vec<usize>,
    success: Success,
    /// For the record: how many rows of all row groups that have an index were left out.
    rows: AtomicUsize,
    left_out: AtomicUsize,
}

/// If only the first rows in some order are needed.
struct First {
    /// They are all about the same column.
    keys: Vec<FirstKey>,
    needed: usize,
    /// Whether all rows pass the filter, so that the first ones are certainly part of the result.
    is_certain: bool,
}

/// Some rows of a row group.
#[derive(Clone)]
pub struct Stretch {
    pub rows: Range<usize>,
    /// The smallest start that they can have by each key. See [`Stop::is_needed`].
    pub least: Vec<Start>,
}

impl From<Range<usize>> for Stretch {
    fn from(rows: Range<usize>) -> Self {
        Stretch { rows, least: vec![] }
    }
}

/// What the index says about the pages of a column.
struct Pages {
    bounds: PageBounds,
    /// The first row of each page, and how many rows there are.
    starts: Vec<usize>,
}

impl PageFilter {
    /// `None` if there's nothing to find out.
    pub fn new(table: &ParquetTable, scan: &Scan) -> Option<Self> {
        // The others are the same for a whole file, and lists don't have any bounds.
        let is_known = |column: usize| table.columns.get(column).is_some_and(|column| column.files.iter().any(|file| matches!(file, InFile::Values { nesting: None, .. })));
        let numbers: Vec<Condition> = scan.conditions.iter().filter(|condition| is_known(condition.column)).copied().collect();
        let keys: Vec<KeyCondition> = scan.key_conditions.iter().filter(|condition| is_known(condition.column)).cloned().collect();
        let texts: Vec<TextCondition> = scan.text_conditions.iter().filter(|condition| is_known(condition.column)).cloned().collect();
        let text_keys: Vec<TextKeyCondition> = scan.text_key_conditions.iter().filter(|condition| is_known(condition.column)).cloned().collect();
        let first = scan.best_first.as_ref().filter(|best| best.keys.iter().all(|key| key.column == best.keys[0].column && is_known(key.column)));
        let first = first.map(|best| First { keys: best.keys.clone(), needed: best.needed, is_certain: !scan.is_filtered && !best.are_groups });

        let mut columns: Vec<usize> = numbers.iter().map(|condition| condition.column).collect();
        columns.extend(keys.iter().map(|condition| condition.column));
        columns.extend(texts.iter().map(|condition| condition.column));
        columns.extend(text_keys.iter().map(|condition| condition.column));
        columns.extend(first.iter().map(|first| first.keys[0].column));
        columns.sort_unstable();
        columns.dedup();
        // Then the parts that are skipped have to be counted as well.
        let is_possible = !columns.is_empty() && !scan.finds_places;
        is_possible.then(|| PageFilter { numbers, keys, texts, text_keys, first, columns, success: Success::default(), rows: AtomicUsize::new(0), left_out: AtomicUsize::new(0) })
    }

    /// Which rows of a row group can be needed, in their order. `None` if nothing says that, or if it's nearly all of them. `read` returns a part of the file, if that's possible.
    pub fn select(&self, table: &ParquetTable, file: usize, group: &RowGroup, stop: &Stop, read: impl Fn(&Range<u64>) -> Option<Bytes>) -> Option<Vec<Stretch>> {
        if !self.success.is_worth_it() {
            return None;
        }
        let (mut rows, mut of_first, mut has_index) = (vec![0..group.rows], None, false);
        for column in &self.columns {
            let Some(pages) = Pages::read(table, file, group, *column, &read) else { continue };
            has_index = true;
            rows = in_both(&rows, &pages.rows_where(|page| self.can_pass(*column, page, &pages.bounds)));
            if self.first.as_ref().is_some_and(|first| first.keys[0].column == *column) {
                of_first = Some(pages);
            }
        }
        if !has_index {
            return None;
        }
        let count = |rows: &[Stretch]| rows.iter().map(|stretch| stretch.rows.len()).sum::<usize>();
        let (selected, probably) = match self.first.as_ref().zip(of_first) {
            Some((first, pages)) => first.stretches(&rows, &pages, table, file, group, stop),
            None => {
                let selected: Vec<Stretch> = rows.into_iter().map(Stretch::from).collect();
                let count = count(&selected);
                (selected, count)
            }
        };
        let is_worth_it = (group.rows - probably) * LEAST_LEFT_OUT >= group.rows;
        self.success.count(is_worth_it);
        self.rows.fetch_add(group.rows, Relaxed);
        self.left_out.fetch_add(if is_worth_it { group.rows - count(&selected) } else { 0 }, Relaxed);
        is_worth_it.then_some(selected)
    }

    /// Whether any row of a page can pass, going by a single column.
    fn can_pass(&self, column: usize, page: usize, bounds: &PageBounds) -> bool {
        let is_about_texts = self.texts.iter().any(|condition| condition.column == column) || self.text_keys.iter().any(|condition| condition.column == column);
        let texts = || bounds.texts(page).is_some_and(|[min, max]| {
            self.texts.iter().filter(|condition| condition.column == column).all(|condition| condition.can_hold(min, max))
                && self.text_keys.iter().filter(|condition| condition.column == column).all(|condition| condition.can_hold(min, max))
        });
        self.numbers.iter().filter(|condition| condition.column == column).all(|condition| bounds.can_match(page, condition))
            && self.keys.iter().filter(|condition| condition.column == column).all(|condition| bounds.can_match_key(page, condition))
            && (!is_about_texts || texts())
    }

    /// For the record of a statement.
    pub fn result(&self) -> Option<String> {
        let (rows, left_out) = (self.rows.load(Relaxed), self.left_out.load(Relaxed));
        (rows > 0).then(|| format!("page indexes ruled out {} of {} rows", compiler::grouped(left_out), compiler::grouped(rows)))
    }
}

impl First {
    /// Splits rows by the pages of the column that decides about their order, and leaves out what can't be among the first ones. Also returns how many rows are probably needed
    /// once some of these pages were read.
    fn stretches(&self, rows: &[Range<usize>], pages: &Pages, table: &ParquetTable, file: usize, group: &RowGroup, stop: &Stop) -> (Vec<Stretch>, usize) {
        let of_table = &table.columns[self.keys[0].column];
        let nullable = of_table.files[file].can_have_nulls(group);
        let mut all: Vec<(Stretch, Vec<Start>)> = vec![];
        for page in 0..pages.count() {
            let [mut least, mut most] = [vec![], vec![]];
            for key in &self.keys {
                let nullable = nullable && pages.bounds.can_have_nulls(page);
                let [first, last] = ends_by(key, || pages.bounds.values(page, of_table.ty), || pages.bounds.texts(page), nullable);
                least.push(first);
                most.push(last);
            }
            all.extend(in_both(rows, &[pages.rows(page)]).into_iter().map(|rows| (Stretch { rows, least: least.clone() }, most.clone())));
        }
        // By each key, the ones with the smallest ends have enough rows.
        let bounds: Vec<Bound> = self.keys.iter().enumerate().map(|(number, key)| {
            let ends = all.iter().map(|(stretch, most)| (most[number].clone(), stretch.rows.len())).collect();
            Bound::of_enough(ends, self.needed, key.text.is_some_and(|text| text.descending))
        }).collect();
        if self.is_certain {
            bounds.iter().enumerate().for_each(|(number, bound)| stop.tighten(number, Some(bound.clone())));
        }
        let is_among_first = |stretch: &Stretch| stretch.least.iter().zip(&bounds).any(|(least, bound)| bound.admits(least));
        let probably = all.iter().filter(|(stretch, _)| is_among_first(stretch) && stop.is_needed(&stretch.least)).map(|(stretch, _)| stretch.rows.len()).sum();
        all.retain(|(stretch, _)| (!self.is_certain || is_among_first(stretch)) && stop.is_needed(&stretch.least));
        (all.into_iter().map(|(stretch, _)| stretch).collect(), probably)
    }
}

/// Reads the first row of each page, and adds how many rows there are. Panics if that can't be true.
fn starts(bytes: &[u8], rows: usize) -> Vec<usize> {
    let first_row = |r: &mut Reader| {
        let (mut first_row, mut field) = (0, Field::default());
        while r.next(&mut field) {
            match field.id {
                3 => first_row = r.large_size() as usize,
                _ => r.skip(field.kind),
            }
        }
        first_row
    };
    let (mut starts, mut r, mut field) = (vec![], Reader::new(bytes), Field::default());
    while r.next(&mut field) {
        match field.id {
            1 => starts = r.list(first_row),
            _ => r.skip(field.kind),
        }
    }
    starts.push(rows);
    require(starts[0] == 0 && starts.is_sorted(), "pages aren't in order");
    starts
}

/// The rows that are in both lists. Each of them is in order.
fn in_both(a: &[Range<usize>], b: &[Range<usize>]) -> Vec<Range<usize>> {
    let (mut a, mut b, mut both) = (a.iter().peekable(), b.iter().peekable(), vec![]);
    while let (Some(x), Some(y)) = (a.peek(), b.peek()) {
        let rows = x.start.max(y.start)..x.end.min(y.end);
        if x.end < y.end { a.next() } else { b.next() };
        if !rows.is_empty() {
            both.push(rows);
        }
    }
    both
}

impl Pages {
    fn read(table: &ParquetTable, file: usize, group: &RowGroup, column: usize, read: impl Fn(&Range<u64>) -> Option<Bytes>) -> Option<Pages> {
        let of_table = &table.columns[column];
        let InFile::Values { leaf, conversion, nesting: None, .. } = &of_table.files[file] else { return None };
        let PageIndex { bounds: Some(bounds), places } = group.index(*leaf)? else { return None };
        let (bounds, places) = (read(bounds)?, read(places)?);
        catch(|| {
            let starts = starts(&places, group.rows);
            let rows: Vec<usize> = starts.windows(2).map(|pair| pair[1] - pair[0]).collect();
            Ok(Pages { bounds: group.page_bounds(*leaf, (of_table.ty, *conversion), &bounds, &rows), starts })
        })
        .ok()
    }

    fn count(&self) -> usize {
        self.starts.len() - 1
    }

    fn rows(&self, page: usize) -> Range<usize> {
        self.starts[page]..self.starts[page + 1]
    }

    /// The rows of some pages.
    fn rows_where(&self, is_needed: impl Fn(usize) -> bool) -> Vec<Range<usize>> {
        let mut all: Vec<Range<usize>> = vec![];
        for rows in (0..self.count()).filter(|page| is_needed(*page)).map(|page| self.rows(page)) {
            match all.last_mut() {
                Some(last) if last.end == rows.start => last.end = rows.end,
                _ => all.push(rows),
            }
        }
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_in_both() {
        assert_eq!(in_both(&[0..10], &[2..5, 7..20]), [2..5, 7..10]);
        assert!(in_both(&[0..3, 5..8], &[3..5]).is_empty() && in_both(&[], &[1..6]).is_empty());
        assert_eq!(in_both(&[0..3, 5..8, 9..10], &[1..6, 6..10]), [1..3, 5..6, 6..8, 9..10]);
    }

    #[test]
    fn starts_of_pages() {
        // Each page has a place, a size and its first row, which have twice their value, and a zero at the end.
        let index = |first_rows: &[u8]| [&[0x19, (first_rows.len() as u8) << 4 | 12][..], &first_rows.iter().flat_map(|row| [0x16, 8, 0x15, 2, 0x16, 2 * row, 0]).collect::<Vec<_>>(), &[0]].concat();
        let read = |first_rows: &[u8]| catch(|| Ok(starts(&index(first_rows), 40))).ok();
        assert_eq!(read(&[0, 10, 15]), Some(vec![0, 10, 15, 40]));
        // Some pages are empty.
        assert_eq!(read(&[0, 0, 10, 10, 40]), Some(vec![0, 0, 10, 10, 40, 40]));
        for broken in [&[1, 10][..], &[0, 20, 10], &[0, 41]] {
            assert_eq!(read(broken), None, "{broken:?}");
        }
        assert!(catch(|| Ok(starts(&index(&[0, 10])[..8], 40))).is_err());
    }
}
