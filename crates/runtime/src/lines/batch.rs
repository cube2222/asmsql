//! Batches of lines. Their fields are only converted to values once something needs them.

use super::{
    compressed::Decompressing,
    Broken, Finder, Format, Found, LineTable, Lines, Marks, Scan, Unescaped, Value,
    json::{locate, raw},
    reading::Check,
};
use ::kernels::{cached::converter, generate::lines::{Fields, has_zone, parse as parse_value}};
use extension::{BATCH, Bounds, Bytes, ColumnBatch, Counted, Error, ROWS_PER_STEP, ReadBatch, ReadMemory, Result, Type, Unread, Values, Wanted, Zone};
use std::ptr::null;

/// Kernels can work on a few more rows than there are.
const ROOM: usize = BATCH + ROWS_PER_STEP;

/// What a query needs of each line.
pub struct ScanPlan {
    /// The numbers of the table's columns that it needs.
    pub columns: Vec<usize>,
    fields: Vec<Field>,
    pub finders: Finders,
}

/// These find the fields in a file.
pub struct Finders {
    /// Finds all of them.
    all: Box<dyn Finder>,
    /// Finds only those that filters need, and only the others. If few rows are left after filtering, that's faster. `None`
    /// if one of the two has no fields.
    separate: Option<[Box<dyn Finder>; 2]>,
}

impl Finders {
    fn new(fields: &[Field], format: &dyn Format) -> Self {
        let finder = |is_wanted: &dyn Fn(&Field) -> bool| {
            let wanted: Vec<(usize, usize)> = fields.iter().enumerate().filter(|(_, field)| is_wanted(field)).map(|(i, field)| (i, field.column)).collect();
            format.finder(&wanted)
        };
        let is_mixed = fields.iter().any(|field| field.is_first) && !fields.iter().all(|field| field.is_first);
        let separate = is_mixed.then(|| [finder(&|field| field.is_first), finder(&|field| !field.is_first)]);
        Finders { all: finder(&|_| true), separate }
    }
}

struct Field {
    /// Its number in the table.
    column: usize,
    ty: Type,
    /// Whether a filter needs it.
    is_first: bool,
}

impl ScanPlan {
    pub fn new(table: &LineTable, wanted: &Wanted) -> Self {
        let fields: Vec<Field> = wanted.columns.iter().map(|column| Field { column: column.number, ty: column.ty, is_first: column.needs.is_for_filters }).collect();
        let finders = Finders::new(&fields, &*table.format);
        ScanPlan { columns: fields.iter().map(|field| field.column).collect(), fields, finders }
    }

    /// For a file that has its own format.
    pub fn finders_for(&self, format: &dyn Format) -> Finders {
        Finders::new(&self.fields, format)
    }
}

/// About how much a thread keeps for a field, whatever is in the file: its places, and the values of a batch in all forms that they have on the way.
pub const FIXED: usize = 100 << 10;

/// What a thread keeps between batches, and between queries.
#[derive(Default)]
pub struct Buffers {
    found: Found,
    fields: Vec<FieldBuffers>,
    /// Whether to find all fields at once in the next batch.
    together: bool,
    fixed: Counted,
    pub decompressing: Decompressing,
}

#[derive(Default)]
struct FieldBuffers {
    /// Where the field is in the rows that are needed, if that's not all of them, and where long strings end.
    places: Vec<u32>,
    string_ends: Vec<u32>,
    values: Vec<u8>,
    valid: Vec<u8>,
    unusual: Vec<u32>,
    unescaped: Unescaped,
}

/// In which rows the fields that no filter needs were found.
#[derive(Clone, Copy, PartialEq)]
enum Others {
    Nowhere,
    /// In so many that something asked for. Filters don't bring back rows, so if it's asked for as many or fewer, they are among these.
    Some(usize),
    Everywhere,
}

/// If more than this share of the rows is left after filtering, it's faster to find all fields at once, and not to go through
/// these lines again. In percent.
const MANY_LEFT: usize = 80;

/// Batches with fewer rows than this don't say much about the next ones.
const SMALL: usize = 64;

/// Where some lines come from.
#[derive(Clone, Copy)]
struct Origin<'q, 'a> {
    scan: &'a Scan<'q>,
    file: usize,
    /// Where their piece is in the file, and how many bytes of it come before them.
    start: u64,
    before: usize,
    marks: &'a Marks,
}

/// Some rows of the lines that a thread has at the moment. The query lives for longer.
pub struct Batch<'q, 'a, 'b> {
    scan: &'a Scan<'q>,
    finders: &'a Finders,
    origin: Origin<'q, 'a>,
    lines: Lines<'a>,
    /// Where the current batch starts, and the next line after it.
    begin: usize,
    at: usize,
    rows: usize,
    /// What's wrong with the next line, if the batch ends because of that.
    failed: Option<Error>,
    /// Up to here, every row is a batch of its own.
    careful_until: usize,
    others: Others,
    /// How many rows were left when something needed the other fields.
    left: usize,
    buffers: &'b mut Buffers,
    memory: &'b ReadMemory<'b>,
}

impl<'q, 'a, 'b> Batch<'q, 'a, 'b> {
    pub fn new(scan: &'a Scan<'q>, file: usize, finders: &'a Finders, lines: Lines<'a>, start: u64, buffers: &'b mut Buffers, memory: &'b ReadMemory<'b>) -> Self {
        let fields = scan.plan.fields.len();
        buffers.fixed.grow_to(fields * FIXED, memory);
        buffers.fields.resize_with(fields, Default::default);
        buffers.found.places.resize_with(fields, Default::default);
        buffers.found.places.iter_mut().for_each(|places| places.resize(ROOM, 0));
        buffers.found.string_ends.resize_with(fields, Default::default);
        buffers.found.string_ends.iter_mut().for_each(|ends| ends.resize(ROOM, 0));
        Batch { scan, finders, origin: Origin { scan, file, start, before: lines.before, marks: lines.marks }, lines, begin: 0, at: lines.start, rows: 0, failed: None, careful_until: 0, others: Others::Nowhere, left: 0, buffers, memory }
    }

    /// Goes to the next batch, and returns how many rows it has. `None` if there are no more lines. If a line is broken, that's
    /// only an error once there are no other rows before it.
    pub fn next(&mut self) -> Result<Option<usize>> {
        if let Some(error) = self.failed.take() {
            return Err(error);
        }
        if self.rows >= SMALL {
            self.buffers.together = self.left * 100 > self.rows * MANY_LEFT;
        }
        if self.at == self.lines.bytes.len() {
            return Ok(None);
        }
        self.left = 0;
        let (finder, others) = match &self.finders.separate {
            Some([first, _]) if !self.buffers.together => (first, Others::Nowhere),
            _ => (&self.finders.all, Others::Everywhere),
        };
        self.buffers.found.starts.clear();
        self.begin = self.at;
        let most = if self.at < self.careful_until { 1 } else { BATCH };
        let mut next = finder.next(self.lines, self.at, most, &mut self.buffers.found);
        self.others = others;
        // If a line is broken after the fields that filters need, that doesn't matter if they remove its row. This must not depend on
        // whether all fields were searched at once.
        if next.is_err()
            && others == Others::Everywhere
            && let Some([first, _]) = &self.finders.separate
        {
            self.buffers.found.starts.clear();
            next = first.next(self.lines, self.at, most, &mut self.buffers.found);
            self.others = Others::Nowhere;
        }
        self.rows = self.buffers.found.starts.len();
        match next.map_err(|broken| self.origin.broken(broken)) {
            Ok(next) => self.at = next,
            Err(error) if self.rows == 0 => return Err(error),
            Err(error) => self.failed = Some(error),
        }
        if let Some(checks) = &self.scan.table.checks {
            self.leave_out_misfits(checks)?;
        }
        Ok(Some(self.rows))
    }

    /// Removes all rows of the batch with a value that the query needs, and that doesn't fit into its column.
    fn leave_out_misfits(&mut self, checks: &[Option<Check>]) -> Result<()> {
        self.find_others(None)?;
        let mut misfits = vec![];
        for number in 0..self.scan.plan.fields.len() {
            let Field { ty, column, .. } = self.scan.plan.fields[number];
            let check = checks[column].as_ref();
            if ty.is_text() && check.is_none() {
                continue;
            }
            let has_nulls = self.convert(number, None, Some(&mut misfits))?;
            let FieldBuffers { values, valid, .. } = &self.buffers.fields[number];
            let is_there = |row: usize| !has_nulls || valid[row / 8] >> (row % 8) & 1 == 1;
            let fits = |row: usize| match check {
                None => true,
                Some(Check::Range(Bounds { min, max, .. })) => (*min..=*max).contains(&i64::from_le_bytes(values[row * 8..][..8].try_into().expect("there are 8"))),
                Some(check) => {
                    let texts: &[Bytes] = unsafe { std::slice::from_raw_parts(values.as_ptr().cast(), self.rows) };
                    check.fits_text(unsafe { texts[row].bytes() })
                }
            };
            misfits.extend((0..self.rows).filter(|row| is_there(*row) && !fits(*row)).map(|row| row as u32));
        }
        if misfits.is_empty() {
            return Ok(());
        }
        let mut stays = vec![true; self.rows];
        misfits.into_iter().for_each(|row| stays[row as usize] = false);
        let Found { starts, ends, places, string_ends } = &mut self.buffers.found;
        for all in [starts, ends].into_iter().chain(places).chain(string_ends).filter(|all| !all.is_empty()) {
            let mut to = 0;
            for row in (0..self.rows).filter(|row| stays[*row]) {
                all[to] = all[row];
                to += 1;
            }
        }
        self.rows = stays.iter().filter(|stays| **stays).count();
        self.buffers.found.starts.truncate(self.rows);
        self.buffers.found.ends.truncate(self.rows);
        Ok(())
    }

    /// Goes back to the start of the current batch, because one of its rows has an error. From there on, each row comes alone,
    /// so that those before it can still be used.
    pub fn repeat_carefully(&mut self) {
        self.careful_until = if self.failed.take().is_some() { self.lines.bytes.len() } else { self.at };
        self.at = self.begin;
    }

    /// Finds a field, if no filter needs it, so that nobody has yet.
    fn find(&mut self, number: usize, only: Option<&[u32]>) -> Result<()> {
        if self.scan.plan.fields[number].is_first {
            return Ok(());
        }
        self.left = self.left.max(only.map_or(self.rows, |rows| rows.len()));
        self.find_others(only)
    }

    /// The values of a field that was converted, or only located.
    fn values(&self, number: usize, has_nulls: bool) -> ColumnBatch {
        let FieldBuffers { values, valid, .. } = &self.buffers.fields[number];
        ColumnBatch { values: values.as_ptr(), valid: if has_nulls { valid.as_ptr() } else { null() } }
    }

    /// Finds the fields that no filter needs, if they weren't found in these rows yet.
    fn find_others(&mut self, rows: Option<&[u32]>) -> Result<()> {
        let Some([_, others]) = &self.finders.separate else { return Ok(()) };
        let every: Vec<u32>;
        let rows = match (self.others, rows) {
            (Others::Everywhere, _) => return Ok(()),
            (Others::Some(found), Some(rows)) if rows.len() <= found => return Ok(()),
            (Others::Nowhere | Others::Some(_), Some(rows)) => {
                self.others = Others::Some(rows.len());
                rows
            }
            (_, None) => {
                self.others = Others::Everywhere;
                every = (0..self.rows as u32).collect();
                &every
            }
        };
        let found = others.find(self.lines, rows, &mut self.buffers.found);
        if found.is_err() {
            self.others = Others::Nowhere;
        }
        found.map_err(|broken| self.origin.broken(broken))
    }

    /// Writes down where a field is, without looking at the rest of it. Returns whether some rows don't have one.
    fn locate(&mut self, number: usize, rows: Option<&[u32]>) -> bool {
        let FieldBuffers { values, valid, .. } = &mut self.buffers.fields[number];
        values.resize(ROOM * size_of::<Unread>(), 0);
        valid.resize(rows.map_or(self.rows, |rows| rows.len()).div_ceil(64) * 8, 0);
        locate(self.lines, &self.buffers.found.starts, &self.buffers.found.places[number], rows, values.as_chunks_mut().0, valid.as_chunks_mut().0)
    }

    /// Converts a field in all rows of the batch, or only in some of them. With `misfits`, a value that doesn't fit isn't an error, but its row is added there.
    /// Returns whether there are nulls.
    fn convert(&mut self, number: usize, rows: Option<&[u32]>, mut misfits: Option<&mut Vec<u32>>) -> Result<bool> {
        let Field { ty, column, .. } = self.scan.plan.fields[number];
        let (format, origin) = (&*self.scan.table.format, self.origin);
        let FieldBuffers { places: some_places, string_ends: some_ends, values, valid, unusual, unescaped, .. } = &mut self.buffers.fields[number];
        let (all_places, all_ends) = (&self.buffers.found.places[number], &self.buffers.found.string_ends[number]);
        let (places, string_ends, count) = match rows {
            None => (all_places, all_ends, self.rows),
            Some(rows) => {
                for (some, all) in [(&mut *some_places, all_places), (&mut *some_ends, all_ends)] {
                    some.clear();
                    some.extend(rows.iter().map(|row| all[*row as usize]));
                }
                (&*some_places, &*some_ends, rows.len())
            }
        };
        let width = ty.stored().width();
        values.resize(ROOM * width, 0);
        unusual.resize(ROOM, 0);
        let (kind, ends) = format.converter(column);
        let marks = self.lines.marks;
        let fields = Fields {
            start: self.lines.bytes.as_ptr(),
            places: places.as_ptr(),
            ends,
            separators: marks.separators(),
            quotes: marks.quotes(),
            string_ends: string_ends.as_ptr(),
            unusual: unusual.as_mut_ptr(),
        };
        let mut left = match kind {
            Some(kind) if count > 0 => unsafe { converter(kind)(&fields, count, values.as_mut_ptr()) as usize },
            _ => {
                unusual.iter_mut().zip(0..count as u32).for_each(|(unusual, row)| *unusual = row);
                count
            }
        };

        let mut has_nulls = false;
        let all_valid = |valid: &mut Vec<u8>| {
            valid.clear();
            valid.resize(count.div_ceil(64) * 8, 0xff);
        };
        if let Some(nulls) = format.nulls(width).filter(|_| left > 0) {
            all_valid(valid);
            let others = unsafe { nulls(&fields, left, values.as_mut_ptr(), valid.as_mut_ptr()) as usize };
            has_nulls = others < left;
            left = others;
        }
        unescaped.start(self.lines.bytes.len());
        if ty.is_text() && left > 0 {
            let texts = unsafe { std::slice::from_raw_parts_mut(values.as_mut_ptr().cast(), count) };
            left = format.convert_texts(column, self.lines, places, &mut unusual[..left], texts, unescaped);
        }
        for &row in &unusual[..left] {
            let (row, place) = (row as usize, places[row as usize] as usize);
            let to = &mut values[row * width..][..width];
            let value = match format.value(column, self.lines, place, unescaped) {
                Ok(Value::Text(value)) => value,
                Ok(Value::Misfit(_)) if let Some(misfits) = &mut misfits => {
                    misfits.push(row as u32);
                    continue;
                }
                Ok(Value::Misfit(value)) => return Err(origin.misfit(column, place, value)),
                Ok(Value::Null) => {
                    if !std::mem::replace(&mut has_nulls, true) {
                        all_valid(valid);
                    }
                    valid[row / 8] &= !(1 << (row % 8));
                    // Others may look at it, so it must not have an address that nothing is at.
                    to.fill(0);
                    continue;
                }
                Err(broken) => return Err(origin.broken(broken)),
            };
            if ty.is_text() {
                let text = Bytes::new(value);
                to[..8].copy_from_slice(&text.first.to_le_bytes());
                to[8..].copy_from_slice(&text.rest.to_le_bytes());
            } else if let Some(number) = parse_value(value, ty).filter(|_| !self.scan.table.is_exact || ty != Type::Int64 || !value.iter().any(|byte| matches!(byte, b'.' | b'e' | b'E'))) {
                to.copy_from_slice(&number.to_le_bytes()[..width]);
            } else if let Some(misfits) = &mut misfits {
                misfits.push(row as u32);
                // It must not look like one that doesn't fit, or like anything else.
                to.fill(0);
            } else {
                return Err(origin.misfit(column, place, value));
            }
        }
        unescaped.count(self.memory);
        Ok(has_nulls)
    }
}

impl Origin<'_, '_> {
    /// The error for a value that's different from those in the sample.
    fn misfit(&self, column: usize, place: usize, value: &[u8]) -> Error {
        let LineTable { facts, names, .. } = &*self.scan.table;
        let ty = facts.columns[column].ty;
        // Otherwise, it would be the time that's written there, which can be hours away from the right one.
        let loses_zone = matches!(ty, Type::Timestamp | Type::TimestampNs) && parse_value(value, ty.in_zone(Zone::utc())).is_some() && has_zone(value);
        let kind = match ty {
            _ if loses_zone => "timestamps without a time zone",
            Type::Int64 => "whole numbers",
            Type::UInt64 => "whole numbers that aren't negative",
            Type::Float64 => "numbers",
            Type::Boolean => "true or false",
            Type::Date => "dates",
            Type::Time | Type::TimeNs => "times of a day",
            Type::Timestamp | Type::TimestampTz(_) => "timestamps",
            Type::TimestampNs | Type::TimestampTzNs(_) => "timestamps with nanoseconds, which reach from 1677 to 2262,",
            _ => "strings",
        };
        let value: String = String::from_utf8_lossy(value).chars().take(50).collect();
        let what = format!("column `{}` only has {kind} in the first rows, but this is `{value}`{}", names[column], if loses_zone { ". With a larger sample, the whole column could get a time zone" } else { "" });
        self.error(place, what)
    }

    fn broken(&self, Broken { at, what }: Broken) -> Error {
        self.error(at, what)
    }

    fn error(&self, at: usize, what: impl std::fmt::Display) -> Error {
        self.scan.error(self.file, self.start + self.marks.place(self.before + at), what)
    }
}

impl ReadBatch for Batch<'_, '_, '_> {
    fn read(&mut self, column: usize, rows: Option<&[u32]>) -> Result<Option<Values>> {
        self.find(column, rows)?;
        let has_nulls = self.convert(column, rows, None)?;
        Ok(Some(Values::Rows(self.values(column, has_nulls))))
    }

    fn unread(&mut self, column: usize, rows: Option<&[u32]>) -> Result<Option<ColumnBatch>> {
        if self.scan.plan.fields[column].ty != Type::Json {
            return Ok(None);
        }
        self.find(column, rows)?;
        let has_nulls = self.locate(column, rows);
        Ok(Some(self.values(column, has_nulls)))
    }

    fn text_of(&self, Unread { start, .. }: Unread) -> Result<&[u8]> {
        let place = unsafe { start.offset_from_unsigned(self.lines.bytes.as_ptr()) };
        Ok(raw(self.lines.bytes, place).map_err(|broken| self.origin.broken(broken))?)
    }

    fn can_read_all(&mut self) -> bool {
        self.find_others(None).is_ok()
    }

    /// Where the first byte of each one is.
    fn places(&mut self, rows: Option<&[u32]>, places: &mut Vec<i64>) {
        let (Origin { start, before, marks, .. }, starts) = (self.origin, &self.buffers.found.starts);
        let place = |row: usize| (start + marks.place(before + starts[row] as usize)) as i64;
        match rows {
            None => places.extend((0..starts.len()).map(place)),
            Some(rows) => places.extend(rows.iter().map(|row| place(*row as usize))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lines::{LineFormat, LineOpener, LineOptions, State};
    use extension::{Bound, BoxFuture, BufferPool, Hints, InMemory, MomentPattern, MomentTexts, Needs, NewTable, Opener, Progress, ReadAs, ReadWith, SqlTypes, Start, Unlimited, Wanted, WantedColumn};
    use ::kernels::generate::lines::LINES_SLACK;
    use std::sync::Arc;

    /// For a table without any options about types.
    struct NoTypes;

    impl SqlTypes for NoTypes {
        fn named(&self, _: &str, _: Zone) -> Result<Type> {
            unreachable!("no type was given")
        }

        fn moments(&self, _: &MomentPattern, _: bool) -> Result<Arc<dyn MomentTexts>> {
            unreachable!("no format was given")
        }

        fn check(&self, _: Type, _: &ReadAs) -> Result<()> {
            Ok(())
        }
    }

    /// A query that needs all rows.
    struct NeedsAll;

    impl Progress for NeedsAll {
        fn is_stopped(&self) -> bool {
            false
        }

        fn stopped(&self) -> BoxFuture<()> {
            Box::pin(std::future::pending())
        }

        fn needs(&self, _: usize) -> bool {
            true
        }

        fn is_needed(&self, _: &[Start]) -> bool {
            true
        }

        fn tighten(&self, _: usize, _: Bound) {}

        fn fail_at(&self, _: usize, error: Error) {
            panic!("{error}")
        }

        fn note(&self, _: &dyn Fn() -> String) {}
    }

    /// Others may look at what's in place of a null. That's never a string from an earlier batch, which may not exist anymore,
    /// and never a number that something could fail for.
    #[test]
    fn nulls_are_empty() {
        let long = "a string with an address";
        let csv = format!("n,s\n7,{long}\n{}", ",\n".repeat(BATCH + 5));
        let json = format!("{{\"n\": 7, \"s\": \"{long}\"}}\n{{\"n\": null, \"s\": null}}\n{}", "{}\n".repeat(BATCH + 5));
        for (format, file) in [(LineFormat::Csv { delimiter: None }, csv), (LineFormat::Json, json)] {
            let bytes = [file.as_bytes(), &[0; LINES_SLACK]].concat();
            let storage = Arc::new(InMemory::new("file".into(), file.clone().into_bytes(), 0));
            let new = NewTable { path: String::new(), options: &[], by_name: false, zone: Zone::utc(), types: &NoTypes };
            let opener = Arc::new(LineOpener::new(format, &LineOptions::default(), &new));
            let opened = tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async { opener.clone().table(vec![opener.open(storage).await?], None).await }).unwrap();
            let table = Arc::new(LineTable::of(&*opened).clone());
            let columns = [Type::Int64, Type::Text].into_iter().enumerate().map(|(number, ty)| WantedColumn { number, ty, needs: Needs::ALL }).collect();
            let (wanted, progress): (_, Arc<dyn Progress>) = (Wanted { columns, hints: Hints::default() }, Arc::new(NeedsAll));
            let with = ReadWith {
                wanted: &wanted,
                chosen: None,
                finds_places: false,
                is_sample: false,
                is_alone: true,
                threads: 1,
                most: usize::MAX,
                first: 0,
                memory: &Unlimited,
                buffers: &Arc::new(BufferPool::default()),
                progress: &progress,
            };
            let scan = Scan::new(table.clone(), &[true], table.pieces(None, 1).0, with);
            let start = if format == LineFormat::Json { 0 } else { 4 };
            let (bytes, mut marks) = (&bytes[..file.len()], Marks::default());
            table.format.mark(bytes, &scan.plan.columns, &mut marks);
            table.format.lines(bytes, State::default(), &mut marks);
            let (mut buffers, memory) = (Buffers::default(), ReadMemory::new(&Unlimited));
            let mut batch = Batch::new(&scan, 0, &scan.plan.finders, Lines { bytes, start, before: 0, marks: &marks }, 0, &mut buffers, &memory);
            let mut row = 0;
            while let Some(rows) = batch.next().unwrap() {
                let [numbers, texts] = [0, 1].map(|column| {
                    let Some(Values::Rows(values)) = batch.read(column, None).unwrap() else { panic!("there's a value in each row") };
                    values
                });
                for i in 0..rows {
                    let is_valid = |column: ColumnBatch| column.valid.is_null() || unsafe { *column.valid.add(i / 8) } >> (i % 8) & 1 == 1;
                    let (number, text) = unsafe { (*numbers.values.cast::<i64>().add(i), *texts.values.cast::<Bytes>().add(i)) };
                    assert_eq!((is_valid(numbers), is_valid(texts)), (row == 0, row == 0));
                    let expected = if row == 0 { (7, long) } else { (0, "") };
                    assert_eq!((number, unsafe { text.bytes() }), (expected.0, expected.1.as_bytes()));
                    row += 1;
                }
            }
            assert!(row > BATCH + 5);
        }
    }
}
