//! Finds out which rows of a row group a query can need, with the index of the file. It has the smallest and the largest value of each page. Pages without any of these rows
//! are left out, also those of other columns, whose pages start at other rows. See [the format](https://github.com/apache/parquet-format/blob/master/PageIndex.md).
//!
//! ```text
//! conditions + bounds of pages → ranges of rows → pages of each column with these rows
//! ```
//!
//! An index is only a hint. If it doesn't fit together with the rest of the file, it isn't used.
//!
//! If the file is in memory already, the reader just skips these pages. Otherwise, only the others are [fetched](OfColumn).

use super::{
    headers::FoundPages,
    InFile, ParquetFile, ParquetTable,
    metadata::{PageBounds, PageIndex, PartOfColumn, RowGroup},
    search::{LEAST_REMOTE, LEAST_SAVED, Success},
    thrift::{Field, Reader},
};
use extension::{BestKey, BestRows, Bound, Condition, FileBytes, Hints, KeyCondition, Progress, Start, Statistics, Storage, TextCondition, TextKeyCondition, Type, catch, require};
use std::{ops::Range, sync::{Arc, atomic::{AtomicUsize, Ordering::Relaxed}}};

/// The index has to rule out at least one in so many rows of a row group. Otherwise, all of it is read at once.
const LEAST_LEFT_OUT: usize = 8;

/// The conditions of a scan, as far as an index can say something about them.
pub struct PageFilter {
    numbers: Vec<Condition>,
    keys: Vec<KeyCondition>,
    texts: Vec<TextCondition>,
    text_keys: Vec<TextKeyCondition>,
    /// If only the best rows are needed, and all keys are about the same column.
    best: Option<BestRows>,
    /// The columns of all of these.
    columns: Vec<usize>,
    success: Success,
    /// For the record: how many rows of all row groups that have an index were left out.
    rows: AtomicUsize,
    left_out: AtomicUsize,
}

/// Some rows of a row group.
#[derive(Clone)]
pub struct Stretch {
    pub rows: Range<usize>,
    /// The smallest start that they can have by each key. See [`Progress::is_needed`].
    pub least: Vec<Start>,
}

impl From<Range<usize>> for Stretch {
    fn from(rows: Range<usize>) -> Self {
        Stretch { rows, least: vec![] }
    }
}

/// What's fetched of a column.
pub enum OfColumn {
    /// The only range of bytes, by its number.
    Whole(usize),
    Pages {
        /// The first of its ranges.
        range: usize,
        /// Whether that one is only about what comes before the first page, such as a dictionary.
        has_start: bool,
        /// Which pages each of the others has.
        runs: Vec<Range<usize>>,
        /// See [`Pages::starts`].
        starts: Vec<usize>,
    },
}

/// Pages that nobody needs are fetched as well if there are only so few bytes between two others.
pub const GAP: u64 = 32 << 10;

impl OfColumn {
    /// Only the pages that have some of these rows, if the index says where they are, and those between them if they are smaller than `gap`. Adds the ranges of bytes to the
    /// others.
    pub fn new(places: Option<&[u8]>, column: Range<u64>, rows_of_group: usize, rows: &[Range<usize>], gap: u64, ranges: &mut Vec<Range<u64>>) -> OfColumn {
        let found = |bytes: &[u8]| {
            let (places, starts) = (places_of(bytes, &column), starts(bytes, rows_of_group));
            // The index doesn't say which pages need what comes before the first one.
            Ok(FoundPages { before: column.start..places[0].start, have_codes: vec![true; places.len()], places, starts })
        };
        match places.and_then(|bytes| catch(|| found(bytes)).ok()) {
            Some(found) => OfColumn::of_pages(found, rows, gap, ranges),
            None => OfColumn::whole(column, ranges),
        }
    }

    pub fn whole(column: Range<u64>, ranges: &mut Vec<Range<u64>>) -> OfColumn {
        ranges.push(column);
        OfColumn::Whole(ranges.len() - 1)
    }

    /// The same if it's known where all pages are. What's before the first one is only needed if one of the others has codes.
    pub fn of_pages(FoundPages { places, starts, before, have_codes }: FoundPages, rows: &[Range<usize>], gap: u64, ranges: &mut Vec<Range<u64>>) -> OfColumn {
        let range = ranges.len();
        let mut needed = rows.iter().peekable();
        let mut runs: Vec<Range<usize>> = vec![];
        for page in 0..places.len() {
            while needed.next_if(|rows| rows.end <= starts[page]).is_some() {}
            if needed.peek().is_none_or(|rows| rows.start >= starts[page + 1]) {
                continue;
            }
            match runs.last_mut() {
                Some(last) if places[page].start - places[last.end - 1].end <= gap => last.end = page + 1,
                _ => runs.push(page..page + 1),
            }
        }
        let has_start = !before.is_empty() && runs.iter().cloned().flatten().any(|page| have_codes[page]);
        ranges.extend(has_start.then_some(before));
        ranges.extend(runs.iter().map(|pages| places[pages.start].start..places[pages.end - 1].end));
        OfColumn::Pages { range, has_start, runs, starts }
    }

    /// What was read of it, in the order of its rows.
    pub fn pieces<'a>(&'a self, ranges: &'a [FileBytes]) -> Vec<PartOfColumn<'a>> {
        let (range, has_start, runs, starts) = match self {
            OfColumn::Whole(range) => return vec![PartOfColumn::Pages { data: &ranges[*range], starts: None }],
            OfColumn::Pages { range, has_start, runs, starts } => (*range, *has_start, runs, starts),
        };
        // Pages can be empty, so there can also be some without any rows between two runs.
        let missing = |pages: Range<usize>| Some(starts[pages.end] - starts[pages.start]).filter(|rows| *rows > 0).map(|rows| PartOfColumn::Missing { rows });
        let mut pieces = vec![];
        pieces.extend(has_start.then(|| PartOfColumn::Pages { data: &ranges[range], starts: Some(&starts[..1]) }));
        let mut next = 0;
        for (pages, data) in runs.iter().zip(&ranges[range + has_start as usize..]) {
            pieces.extend(missing(next..pages.start));
            pieces.push(PartOfColumn::Pages { data, starts: Some(&starts[pages.start..=pages.end]) });
            next = pages.end;
        }
        pieces.extend(missing(next..starts.len() - 1));
        pieces
    }
}

/// Where the pages of a column are, with their headers. Panics if that can't be true.
fn places_of(bytes: &[u8], column: &Range<u64>) -> Vec<Range<u64>> {
    let place = |r: &mut Reader| {
        let (mut start, mut len, mut field) = (0, 0, Field::default());
        while r.next(&mut field) {
            match field.id {
                1 => start = r.large_size(),
                2 => len = r.size() as u64,
                _ => r.skip(field.kind),
            }
        }
        start..start + len
    };
    let (mut places, mut r, mut field) = (vec![], Reader::new(bytes), Field::default());
    while r.next(&mut field) {
        match field.id {
            1 => places = r.list(place),
            _ => r.skip(field.kind),
        }
    }
    // Between them, there can be pages of another kind.
    let are_inside = places.first().is_some_and(|first| first.start >= column.start) && places.last().is_some_and(|last| last.end <= column.end);
    require(are_inside && places.iter().all(|place| place.start < place.end) && places.is_sorted_by(|before, after| before.end <= after.start), "pages aren't where the index says");
    places
}

/// Some parts of an index that weren't in memory.
#[derive(Default)]
pub struct Loaded(Vec<(Range<u64>, Arc<Vec<u8>>)>);

impl Loaded {
    /// Reads what isn't in memory yet. That has to be much smaller than what it can save. On S3, a request takes as long as reading about 3 MB, but there are many at the same
    /// time.
    pub async fn read(file: &dyn Storage, mut ranges: Vec<Range<u64>>, needed: usize) -> Loaded {
        ranges.retain(|range| file.cached(range.clone(), 0).is_none());
        let size: u64 = ranges.iter().map(|range| range.end - range.start).sum();
        if ranges.is_empty() || size as usize * LEAST_SAVED > needed || file.is_remote() && needed < LEAST_REMOTE {
            return Loaded::default();
        }
        let wanted = ranges.iter().map(|range| (range.clone(), vec![0; (range.end - range.start) as usize])).collect();
        // Without an index, everything is read, and that says what's wrong.
        Loaded(file.read(wanted).await.map_or(vec![], |all| ranges.into_iter().zip(all.into_iter().map(Arc::new)).collect()))
    }

    pub fn get(&self, file: &dyn Storage, wanted: &Range<u64>) -> Option<FileBytes> {
        let loaded = self.0.iter().find(|(range, _)| range == wanted);
        loaded.map(|(_, bytes)| FileBytes::Shared(bytes.clone(), 0..bytes.len())).or_else(|| file.cached(wanted.clone(), 0))
    }
}

/// What the index says about the pages of a column.
struct Pages {
    bounds: PageBounds,
    /// The first row of each page, and how many rows there are.
    starts: Vec<usize>,
    /// The type of the column, and whether it can have nulls. Pages don't say it if the whole row group has none.
    ty: Type,
    nullable: bool,
}

/// What's known about some rows after each other, of the column that decides about their order.
pub trait Bounds {
    /// How many pages or blocks there are.
    fn count(&self) -> usize;

    fn rows(&self, number: usize) -> Range<usize>;

    fn known(&self, number: usize) -> Statistics<'_>;

    fn ty(&self) -> Type;
}

impl Bounds for Pages {
    fn count(&self) -> usize {
        self.starts.len() - 1
    }

    fn rows(&self, page: usize) -> Range<usize> {
        self.starts[page]..self.starts[page + 1]
    }

    fn known(&self, page: usize) -> Statistics<'_> {
        let (_, known) = self.bounds.of(page, self.ty);
        if self.nullable { known } else { Statistics { nulls: Some(0), ..known } }
    }

    fn ty(&self) -> Type {
        self.ty
    }
}

impl PageFilter {
    /// `None` if there's nothing to find out.
    pub fn new(table: &ParquetTable, hints: &Hints) -> Option<Self> {
        // The others are the same for a whole file, and lists don't have any bounds.
        let is_known = |column: usize| table.columns.get(column).is_some_and(|column| {
            let has_index = |(number, file): (usize, &ParquetFile)| {
                let InFile::Values { leaf, nesting: None, .. } = &column.files[number] else { return false };
                // A file has it for all row groups, or for none.
                file.metadata.row_groups.first().and_then(|group| group.index(*leaf)).is_some_and(PageIndex::has_several_pages)
            };
            table.files.iter().enumerate().any(has_index)
        });
        let numbers: Vec<Condition> = hints.conditions.iter().filter(|condition| is_known(condition.column)).copied().collect();
        let keys: Vec<KeyCondition> = hints.key_conditions.iter().filter(|condition| is_known(condition.column)).cloned().collect();
        let texts: Vec<TextCondition> = hints.text_conditions.iter().filter(|condition| is_known(condition.column)).cloned().collect();
        let text_keys: Vec<TextKeyCondition> = hints.text_key_conditions.iter().filter(|condition| is_known(condition.column)).cloned().collect();
        let best = hints.best.clone().filter(|best| best.keys.iter().all(|key| key.column == best.keys[0].column && is_known(key.column)));

        let mut columns: Vec<usize> = numbers.iter().map(|condition| condition.column).collect();
        columns.extend(keys.iter().map(|condition| condition.column));
        columns.extend(texts.iter().map(|condition| condition.column));
        columns.extend(text_keys.iter().map(|condition| condition.column));
        columns.extend(best.iter().map(|best| best.keys[0].column));
        columns.sort_unstable();
        columns.dedup();
        (!columns.is_empty()).then(|| PageFilter { numbers, keys, texts, text_keys, best, columns, success: Success::default(), rows: AtomicUsize::new(0), left_out: AtomicUsize::new(0) })
    }

    /// Which parts of the file say something about the rows of a row group.
    pub fn asks(&self, table: &ParquetTable, file: usize, group: &RowGroup) -> Vec<Range<u64>> {
        let index = |column: &usize| {
            let InFile::Values { leaf, nesting: None, .. } = &table.columns[*column].files[file] else { return None };
            let PageIndex { bounds: Some(bounds), places } = group.index(*leaf)? else { return None };
            Some([bounds.clone(), places.clone()])
        };
        if self.success.is_worth_it() { self.columns.iter().filter_map(index).flatten().collect() } else { vec![] }
    }

    /// Which rows of a row group can be needed, in their order. `None` if nothing says that, or if it's nearly all of them. `read` returns a part of the file, if that's possible.
    pub fn select(&self, table: &ParquetTable, file: usize, group: &RowGroup, progress: &dyn Progress, read: impl Fn(&Range<u64>) -> Option<FileBytes>) -> Option<Vec<Stretch>> {
        if !self.success.is_worth_it() {
            return None;
        }
        let (mut rows, mut of_best, mut has_index) = (vec![0..group.rows], None, false);
        for column in &self.columns {
            let Some(pages) = Pages::read(table, file, group, *column, &read) else { continue };
            has_index = true;
            rows = in_both(&rows, &pages.rows_where(|page| self.can_pass(*column, pages.bounds.of(page, table.columns[*column].ty))));
            if self.best.as_ref().is_some_and(|best| best.keys[0].column == *column) {
                of_best = Some(pages);
            }
        }
        if !has_index {
            return None;
        }
        let count = |rows: &[Stretch]| rows.iter().map(|stretch| stretch.rows.len()).sum::<usize>();
        let (selected, probably) = match self.best.as_ref().zip(of_best) {
            Some((best, pages)) => stretches(best, &rows, &pages, progress),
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

    /// Whether it says something about the order of the rows.
    pub fn has_order(&self) -> bool {
        self.best.is_some()
    }

    /// What decides about the order, if that's a single key.
    pub fn only_key(&self) -> Option<&BestKey> {
        self.best.as_ref().and_then(|best| if let [key] = &best.keys[..] { Some(key) } else { None })
    }

    /// Whether any row of a page can pass, going by a single column.
    fn can_pass(&self, column: usize, (rows, known): (usize, Statistics)) -> bool {
        self.numbers.iter().filter(|condition| condition.column == column).all(|condition| known.can_hold(rows, condition))
            && self.keys.iter().filter(|condition| condition.column == column).all(|condition| known.can_hold_key(rows, condition))
            && self.texts.iter().filter(|condition| condition.column == column).all(|condition| known.can_hold_text(rows, condition))
            && self.text_keys.iter().filter(|condition| condition.column == column).all(|condition| known.can_hold_text_key(rows, condition))
    }

    /// For the record of a statement.
    pub fn result(&self) -> Option<String> {
        let (rows, left_out) = (self.rows.load(Relaxed), self.left_out.load(Relaxed));
        (rows > 0).then(|| format!("page indexes ruled out {} of {} rows", extension::grouped(left_out), extension::grouped(rows)))
    }
}

/// Splits rows by the pages of the column that decides about their order, and leaves out what can't be among the first ones. Also returns how many rows are probably needed
/// once some of these pages were read.
pub fn stretches(best: &BestRows, rows: &[Range<usize>], pages: &impl Bounds, progress: &dyn Progress) -> (Vec<Stretch>, usize) {
    let mut all: Vec<(Stretch, Vec<Start>)> = vec![];
    for page in 0..pages.count() {
        let [mut least, mut most] = [vec![], vec![]];
        let (rows_of_page, known) = (pages.rows(page).len(), pages.known(page));
        for key in &best.keys {
            let [first, last] = key.order.ends(&known, rows_of_page, pages.ty());
            least.push(first);
            most.push(last);
        }
        all.extend(in_both(rows, &[pages.rows(page)]).into_iter().map(|rows| (Stretch { rows, least: least.clone() }, most.clone())));
    }
    // By each key, the ones with the smallest ends have enough rows.
    let bounds: Vec<Bound> = best.keys.iter().enumerate().map(|(number, key)| {
        let ends = all.iter().map(|(stretch, most)| (most[number].clone(), stretch.rows.len())).collect();
        Bound::of_enough(ends, best.needed, key.descending)
    }).collect();
    if best.is_certain {
        bounds.iter().enumerate().for_each(|(number, bound)| progress.tighten(number, bound.clone()));
    }
    let is_among_first = |stretch: &Stretch| stretch.least.iter().zip(&bounds).any(|(least, bound)| bound.admits(least));
    let probably = all.iter().filter(|(stretch, _)| is_among_first(stretch) && progress.is_needed(&stretch.least)).map(|(stretch, _)| stretch.rows.len()).sum();
    all.retain(|(stretch, _)| (!best.is_certain || is_among_first(stretch)) && progress.is_needed(&stretch.least));
    (all.into_iter().map(|(stretch, _)| stretch).collect(), probably)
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
    fn read(table: &ParquetTable, file: usize, group: &RowGroup, column: usize, read: impl Fn(&Range<u64>) -> Option<FileBytes>) -> Option<Pages> {
        let of_table = &table.columns[column];
        let InFile::Values { leaf, conversion, nesting: None, .. } = &of_table.files[file] else { return None };
        let PageIndex { bounds: Some(bounds), places } = group.index(*leaf)? else { return None };
        let (bounds, places) = (read(bounds)?, read(places)?);
        catch(|| {
            let starts = starts(&places, group.rows);
            let rows: Vec<usize> = starts.windows(2).map(|pair| pair[1] - pair[0]).collect();
            let nullable = of_table.files[file].statistics(group, &table.files[file].metadata, of_table.ty).can_have_nulls();
            Ok(Pages { bounds: group.page_bounds(*leaf, (of_table.ty, *conversion), &bounds, &rows), starts, ty: of_table.ty, nullable })
        })
        .ok()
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
    fn only_some_pages() {
        // Pages of 100 KB and 10 rows, after a dictionary with 50 bytes. The fourth one is small.
        let ends = [100_050, 200_050, 300_050, 310_050, 400_050];
        let number = |id: u8, value: u64| [vec![id << 4 | 6], varint(2 * value)].concat();
        let pages = [50].into_iter().chain(ends).zip(ends).enumerate();
        let pages: Vec<Vec<u8>> = pages.map(|(row, (start, end))| [number(1, start), [vec![0x15], varint(2 * (end - start))].concat(), number(1, 10 * row as u64), vec![0]].concat()).collect();
        let index = [vec![0x19, 5 << 4 | 12], pages.concat(), vec![0]].concat();
        let read = |rows: &[Range<usize>]| {
            let mut ranges = vec![];
            let OfColumn::Pages { range: 0, has_start: true, runs, starts } = OfColumn::new(Some(&index), 0..400_050, 45, rows, GAP, &mut ranges) else { panic!("it has pages") };
            assert!(starts == [0, 10, 20, 30, 40, 45] && ranges.remove(0) == (0..50));
            (runs, ranges)
        };
        assert_eq!(read(&[0..45]), (vec![0..5], vec![50..400_050]));
        assert_eq!(read(&[9..10, 40..41]), (vec![0..1, 4..5], vec![50..100_050, 310_050..400_050]));
        assert_eq!(read(&[9..11]), (vec![0..2], vec![50..200_050]));
        // The one in between has only 10 KB.
        assert_eq!(read(&[25..26, 44..45]), (vec![2..5], vec![200_050..400_050]));
        // It isn't a part of this one.
        let mut ranges = vec![];
        assert!(matches!(OfColumn::new(Some(&index), 0..400_049, 45, &[0..1], GAP, &mut ranges), OfColumn::Whole(0)) && ranges == [0..400_049]);
    }

    fn varint(value: u64) -> Vec<u8> {
        if value < 128 { vec![value as u8] } else { [vec![value as u8 | 128], varint(value >> 7)].concat() }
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
