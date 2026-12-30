//! Batches of lines. Their fields are only converted to values once something needs them.

use super::{
    compressed::Decompressing,
    Broken, Finder, Format, Found, LineTable, Lines, Marks, Read, Scan, Unescaped, Value,
    json::{locate, raw},
    reading::Check,
};
use crate::{
    Bounds, Error, Result,
    batch::{Columns, Picked, Results, TextKernels, WorkBuffers, stored_columns},
    file_columns::{self, OfFile},
    kernels::{compile, converter},
    limit::{Counted, QueryMemory, ReadMemory},
    sink::BATCH,
};
use backend::Kernel;
use compiler::{
    Bytes, ColumnBatch, ColumnType, Fields, PipelineColumn, ROWS_PER_STEP, TextFunction, TextWork, Type, Zone, has_zone,
    json_values::{InLine, find_kernel, find_unusual},
    parse_value,
};
use std::{ptr::null, sync::OnceLock};

/// Like [`TextFn`](compiler::TextFn), but for JSON in lines.
type FindFn = unsafe extern "C" fn(*const InLine, usize, *mut u8, *mut TextWork) -> usize;

/// Kernels can work on a few more rows than there are.
const ROOM: usize = BATCH + ROWS_PER_STEP;

/// What a query needs of each line.
pub struct ScanPlan<'a> {
    kernels: &'a TextKernels<'a>,
    /// The numbers of the table's columns that it needs.
    pub columns: Vec<usize>,
    fields: Vec<Field>,
    /// Where each column of the query is: its field, and which of the outputs it is. The others are about the name of the file, or nothing asks for them, because they
    /// are calculated from others.
    outputs: Vec<Option<(usize, usize)>>,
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
    /// The columns of the query that need it, by number. There can only be several if it's text.
    outputs: Vec<usize>,
    /// Whether a filter needs it.
    is_first: bool,
    /// If a query only needs values from within some JSON, the kernel for each output that looks for them right in the lines. Then nobody
    /// has to go through the rest of it.
    paths: Option<Vec<OnceLock<Kernel>>>,
}

impl<'a> ScanPlan<'a> {
    pub fn new(table: &LineTable, scan: &compiler::Scan, kernels: &'a TextKernels<'a>) -> Self {
        let filtered = scan.read_by_filters();
        let field = |(column, outputs): (usize, Vec<usize>)| {
            let ty = table.facts.columns[column].ty;
            // The others are functions of these.
            let mut first = outputs.iter().map(|output| &kernels.columns[*output]).filter(|column| column.of.is_none());
            let has_paths = ty == Type::Json && first.all(|column| column.function.as_ref().is_some_and(|function| function.in_json().is_some()));
            let paths = has_paths.then(|| outputs.iter().map(|_| OnceLock::new()).collect());
            Field { column, ty, is_first: outputs.iter().any(|output| filtered.contains(output)), paths, outputs }
        };
        let fields: Vec<Field> = stored_columns(kernels.columns).into_iter().filter(|(column, _)| !table.file_columns.has(*column)).map(field).collect();
        let place = |column: usize| fields.iter().enumerate().find_map(|(i, field)| Some((i, field.outputs.iter().position(|output| *output == column)?)));
        let outputs = (0..kernels.columns.len()).map(place).collect();
        let finders = Finders::new(&fields, &*table.format);
        ScanPlan { kernels, columns: fields.iter().map(|field| field.column).collect(), fields, outputs, finders }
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
    converted: Option<Converted>,
    outputs: Vec<OutputBuffers>,
}

/// What's in the buffers of a field.
#[derive(Clone, Copy)]
struct Converted {
    rows: usize,
    /// Whether these are all rows of the batch.
    has_all: bool,
    has_nulls: bool,
}

#[derive(Default)]
struct OutputBuffers {
    picked: Picked,
    results: Results,
}

/// In which rows the fields that no filter needs were found.
#[derive(Clone, Copy, PartialEq)]
enum Others {
    Nowhere,
    /// In those that something asked for. Others can only be asked for if that's all of them, because filters don't bring back
    /// rows.
    Some,
    Everywhere,
}

/// If more than this share of the rows is left after filtering, it's faster to find all fields at once, and not to go through
/// these lines again. In percent.
const MANY_LEFT: usize = 80;

/// Batches with fewer rows than this don't say much about the next ones.
const SMALL: usize = 64;

/// What the outputs of a field are calculated from.
#[derive(Clone, Copy)]
enum Source<'q, 'a> {
    Texts(*const Bytes),
    /// The text of the field hasn't been looked at yet.
    InLines { from: *const InLine, paths: &'a [OnceLock<Kernel>], lines: Lines<'a>, origin: Origin<'q, 'a> },
}

/// Calculates an output of a field: a function of its strings, or of what another function makes of them. `columns` has the
/// column of the query for each output.
fn calculate(kernels: &TextKernels, columns: &[usize], outputs: &mut [OutputBuffers], number: usize, source: Source, count: usize) -> Result<*const u8> {
    // Several functions can need the same one first.
    if let Some(results) = outputs[number].results.get(count) {
        return Ok(results);
    }
    let PipelineColumn { function, of, ty, .. } = &kernels.columns[columns[number]];
    let texts = match (of, source) {
        (Some(of), _) => {
            let of = columns.iter().position(|column| column == of).expect("it's about the same field");
            calculate(kernels, columns, outputs, of, source, count)?.cast()
        }
        (None, Source::Texts(texts)) => texts,
        (None, Source::InLines { from, paths, lines, origin }) => {
            let function = function.as_ref().expect("only functions are needed");
            let (results, work) = outputs[number].results.add(count, *ty);
            let texts = unsafe { std::slice::from_raw_parts(from, count) };
            let found = unsafe { find_in_lines(function, &paths[number], texts, results, work, lines, kernels.memory) };
            return found.map(|()| results.cast_const()).map_err(|broken| origin.broken(broken));
        }
    };
    let Some(function) = kernels.get(columns[number]) else { return Ok(texts.cast()) };
    let (results, work) = outputs[number].results.add(count, *ty);
    unsafe { function.run(texts, count, results, work)? };
    Ok(results)
}

/// Runs a function of JSON that is still in its lines.
///
/// # Safety
/// There has to be room for the results.
unsafe fn find_in_lines(function: &TextFunction, kernel: &OnceLock<Kernel>, texts: &[InLine], results: *mut u8, buffers: &mut WorkBuffers, lines: Lines, memory: &QueryMemory) -> Read<()> {
    let functions = function.in_json().expect("it looks for values in JSON");
    let find = unsafe { kernel.get_or_init(|| compile(|| find_kernel(functions, true))).function::<FindFn>() };
    let mut work = buffers.reserve(function.work_size(texts.iter().map(|text| unsafe { text.end.offset_from_unsigned(text.start) })), memory);
    let mut left = texts;
    loop {
        let to = unsafe { results.add((texts.len() - left.len()) * function.stored().width()) };
        let count = unsafe { find(left.as_ptr(), left.len(), to, &mut work) };
        left = &left[left.len() - count..];
        let Some((unusual, others)) = left.split_first() else { return Ok(()) };
        // This looks at the whole value, if there is one, and also finds out what's wrong with it.
        let is_there = unusual.start != unusual.end;
        let text = if is_there { raw(lines.bytes, unsafe { unusual.start.offset_from_unsigned(lines.bytes.as_ptr()) })? } else { b"" };
        let to = unsafe { results.add((texts.len() - left.len()) * function.stored().width()) };
        find_unusual(functions, &[Bytes::new(text)], to, &mut work);
        left = others;
    }
}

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
    of_file: OfFile<'a>,
    /// For the column that numbers the rows, see [`file_columns::first_number`].
    numbers: Vec<i64>,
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
        Batch { scan, finders, origin: Origin { scan, file, start, before: lines.before, marks: lines.marks }, lines, begin: 0, at: lines.start, rows: 0, failed: None, careful_until: 0, others: Others::Nowhere, left: 0, of_file: OfFile::new(scan.plan.kernels, &scan.table.file_columns, file), numbers: vec![], buffers, memory }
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
        for field in &mut self.buffers.fields {
            field.converted = None;
            field.outputs.iter_mut().for_each(|output| output.results.start_batch());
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
            self.convert(number, None, Some(&mut misfits))?;
            let FieldBuffers { values, valid, converted, .. } = &mut self.buffers.fields[number];
            let has_nulls = converted.take().is_some_and(|converted| converted.has_nulls);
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

    fn read(&mut self, column: usize, rows: Option<&[u32]>, are_last: bool) -> Result<ColumnBatch> {
        let Some((number, output)) = self.scan.plan.outputs[column] else {
            if !self.scan.table.file_columns.numbers_rows(self.scan.plan.kernels.columns[column].number) {
                return self.of_file.column(column);
            }
            // The place of its first byte in the file, which no other row has.
            let Origin { file, start, before, marks, .. } = self.origin;
            let (first, starts) = (file_columns::first_number(file) + start as i64, &self.buffers.found.starts);
            let number = |row: usize| first + marks.place(before + starts[row] as usize) as i64;
            self.numbers.clear();
            self.numbers.reserve(ROOM);
            match rows {
                None => self.numbers.extend((0..starts.len()).map(number)),
                Some(rows) => self.numbers.extend(rows.iter().map(|row| number(*row as usize))),
            }
            return Ok(ColumnBatch { values: self.numbers.as_ptr().cast(), valid: null() });
        };
        let field = &self.scan.plan.fields[number];
        if self.buffers.fields[number].converted.is_none() {
            let only = rows.filter(|_| are_last || field.outputs.len() == 1);
            if !field.is_first {
                self.left = self.left.max(rows.map_or(self.rows, |rows| rows.len()));
                self.find_others(only)?;
            }
            if field.paths.is_some() { self.locate(number, only) } else { self.convert(number, only, None)? }
        }

        let FieldBuffers { values, valid, outputs, converted, .. } = &mut self.buffers.fields[number];
        let Converted { has_all, has_nulls, rows: count } = converted.expect("it was converted before");
        let values = ColumnBatch { values: values.as_ptr(), valid: if has_nulls { valid.as_ptr() } else { null() } };
        if !field.ty.is_text() {
            return Ok(values);
        }
        outputs.resize_with(field.outputs.len(), Default::default);
        let (texts, count) = match rows {
            Some(rows) if has_all => (outputs[output].picked.pick(values, ColumnType::Text, rows), rows.len()),
            _ => (values, count),
        };
        let source = match &field.paths {
            Some(paths) => Source::InLines { from: texts.values.cast(), paths, lines: self.lines, origin: self.origin },
            None => Source::Texts(texts.values.cast()),
        };
        let results = calculate(self.scan.plan.kernels, &field.outputs, outputs, output, source, count)?;
        Ok(ColumnBatch { values: results, ..texts })
    }

    /// Finds the fields that no filter needs, if they weren't found in these rows yet.
    fn find_others(&mut self, rows: Option<&[u32]>) -> Result<()> {
        let Some([_, others]) = &self.finders.separate else { return Ok(()) };
        let every: Vec<u32>;
        let rows = match (self.others, rows) {
            (Others::Everywhere, _) | (Others::Some, Some(_)) => return Ok(()),
            (Others::Nowhere, Some(rows)) => {
                self.others = Others::Some;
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

    /// The same as [`Self::convert`] for a field with [`Field::paths`]. All that's needed is where it starts.
    fn locate(&mut self, number: usize, rows: Option<&[u32]>) {
        let FieldBuffers { values, valid, converted, .. } = &mut self.buffers.fields[number];
        let count = rows.map_or(self.rows, |rows| rows.len());
        values.resize(ROOM * size_of::<InLine>(), 0);
        valid.resize(count.div_ceil(64) * 8, 0);
        let has_nulls = locate(self.lines, &self.buffers.found.starts, &self.buffers.found.places[number], rows, values.as_chunks_mut().0, valid.as_chunks_mut().0);
        *converted = Some(Converted { rows: count, has_all: rows.is_none(), has_nulls });
    }

    /// Converts a field in all rows of the batch, or only in some of them. With `misfits`, a value that doesn't fit isn't an error, but its row is added there.
    fn convert(&mut self, number: usize, rows: Option<&[u32]>, mut misfits: Option<&mut Vec<u32>>) -> Result<()> {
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
        self.buffers.fields[number].converted = Some(Converted { rows: count, has_all: rows.is_none(), has_nulls });
        Ok(())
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

impl Columns for Batch<'_, '_, '_> {
    fn all(&mut self, column: usize) -> Result<ColumnBatch> {
        self.read(column, None, false)
    }

    fn some(&mut self, column: usize, rows: &[u32], are_last: bool) -> Result<Option<ColumnBatch>> {
        self.read(column, Some(rows), are_last).map(Some)
    }

    fn can_read_all(&mut self) -> bool {
        self.find_others(None).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Engine, LineFormat, Options, Table,
        limit::unlimited,
        lines::{OwnOr, State},
        storage::InMemory,
    };
    use compiler::{LINES_SLACK, Pipelines};
    use std::sync::Arc;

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
            let Table::Lines(table) = Engine::new(Options::default()).open_lines(format, vec![storage]).unwrap() else { unreachable!("it has lines") };
            let query = compiler::parse("SELECT n, s FROM t", |_| Ok::<_, Error>(table.schema())).unwrap();
            let pipelines = Pipelines::new(&query.plan, compiler::Hashing::default()).unwrap();
            let memory = QueryMemory::new(usize::MAX);
            let kernels = TextKernels::new(&pipelines.scan.columns, &memory);
            let (pool, failure) = Default::default();
            let scan = Scan::new(OwnOr::Of(&table), table.pieces(None, 1).0, 0, &pipelines.scan, &kernels, &pool, &failure);
            let start = if format == LineFormat::Json { 0 } else { 4 };
            let (bytes, mut marks) = (&bytes[..file.len()], Marks::default());
            table.format.mark(bytes, &scan.plan.columns, &mut marks);
            table.format.lines(bytes, State::default(), &mut marks);
            let mut buffers = Buffers::default();
            let mut batch = Batch::new(&scan, 0, &scan.plan.finders, Lines { bytes, start, before: 0, marks: &marks }, 0, &mut buffers, unlimited());
            let mut row = 0;
            while let Some(rows) = batch.next().unwrap() {
                let [numbers, texts] = [0, 1].map(|column| batch.all(column).unwrap());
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
