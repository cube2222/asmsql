//! Results of queries.

use crate::{Error, JoinedRows, MemoryTable, Note, Result, Type, Zone, kernels::Compiled, limit::QueryMemory, text::{Texts, free}};
use compiler::{Bytes, ColumnType, blobs, ConstantText, Expr, OutputColumn, StructFields, intervals, large, lists::{Item, List, quoted, values_of, write_list, write_quoted}, parts_of_interval, unsigned, uuid, write_interval, write_value};
use std::{any::Any, fmt, ops::Range, sync::{Arc, OnceLock}};

/// What a result is about, for whoever shows it to people.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ResultKind {
    /// The rows of a query.
    Rows,
    /// What's returned by `DESCRIBE` and `SHOW TABLES`. Nobody wants only some of these rows.
    Description,
    /// The lines of `EXPLAIN`. Each row is one of them.
    Lines,
}

#[derive(Debug)]
pub struct QueryResult {
    pub kind: ResultKind,
    pub names: Vec<String>,
    /// In the order of the table, unless the query sorts them. Groups can come in any order.
    pub rows: Rows,
    /// The kernels that had to be generated. If several queries run at once, it can include some of
    /// the others'.
    pub compiled: Compiled,
    /// The same goes for what joins did.
    pub joined: JoinedRows,
    /// What was decided, if that's [wanted](crate::Options::record).
    pub record: Vec<Note>,
}

/// Rows as generated code writes them.
#[derive(Debug, Default)]
pub struct Rows {
    columns: Vec<OutputColumn>,
    /// The types of the values, if it's the result of a statement. Some of them can be structs, which are made of several columns.
    types: Vec<Type>,
    /// The size of a row, in numbers.
    width: usize,
    /// Each of these has some whole rows. Not all of them have to be part of the result.
    parts: Vec<Vec<i64>>,
    /// Where the rows of the result are, in order.
    pieces: Vec<Piece>,
    /// The strings that don't fit into a row.
    _texts: Vec<Vec<u8>>,
    /// The same for those that are part of the code.
    _constants: Vec<ConstantText>,
    /// If threads have made a table of all rows, some of which can be on disk. Then there are none here, and only the types are known.
    table: Option<Box<StoredRows>>,
}

/// A result as a table, and all of its rows once somebody needs them at the same time.
struct StoredRows {
    table: MemoryTable,
    all: OnceLock<Rows>,
}

impl fmt::Debug for StoredRows {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "a table with {} rows", self.table.len())
    }
}

/// Rows that are next to each other in a part.
#[derive(Clone, Debug)]
pub(crate) struct Piece {
    pub part: usize,
    pub numbers: Range<usize>,
}

impl Rows {
    /// All rows of the parts.
    pub(crate) fn new(columns: Vec<OutputColumn>, width: usize, parts: Vec<Vec<i64>>, texts: Vec<Vec<u8>>) -> Self {
        let pieces = parts.iter().enumerate().map(|(part, numbers)| Piece { part, numbers: 0..numbers.len() }).collect();
        Rows { columns, types: vec![], width, parts, pieces, _texts: texts, _constants: vec![], table: None }
    }

    pub(crate) fn of_table(table: MemoryTable) -> Self {
        Rows { table: Some(Box::new(StoredRows { table, all: OnceLock::new() })), ..Rows::default() }
    }

    /// The table, if there is one.
    pub(crate) fn into_table(self) -> std::result::Result<MemoryTable, Self> {
        match self.table {
            Some(stored) => Ok(stored.table),
            None => Err(self),
        }
    }

    /// Calls this with some rows at a time, in their order. If the result doesn't fit into memory, that's the only way to read it without having all of it there.
    pub fn in_parts<E: From<Error>>(&self, mut take: impl FnMut(&Rows) -> std::result::Result<(), E>) -> std::result::Result<(), E> {
        let Some(stored) = &self.table else { return take(self) };
        stored.table.in_parts(|rows| take(&rows.with_types(self.types.clone())))
    }

    /// Calls this with the values of each row that's in this range. If they're on disk, only the parts with these are read.
    pub fn each_in<E: From<Error>>(&self, wanted: Range<usize>, mut take: impl FnMut(Vec<Option<Value>>) -> std::result::Result<(), E>) -> std::result::Result<(), E> {
        match &self.table {
            Some(stored) => stored.table.in_range(wanted, |rows| rows.with_types(self.types.clone()).iter().try_for_each(|row| take(row.collect()))),
            None => self.iter_from(wanted.start).take(wanted.len()).try_for_each(|row| take(row.collect())),
        }
    }

    /// With all rows in memory.
    fn whole(&self) -> &Rows {
        let Some(StoredRows { table, all }) = self.table.as_deref() else { return self };
        all.get_or_init(|| {
            let (memory, mut whole) = (QueryMemory::new(usize::MAX), Rows::default());
            let result = table.in_parts(|mut rows| {
                // What's on disk is only there for a moment.
                let mut texts = Texts::new(&memory);
                for numbers in &mut rows.parts {
                    rows.columns.iter().filter(|column| column.ty.is_text()).try_for_each(|column| unsafe { texts.keep_all(numbers, rows.width, column.value) })?;
                }
                whole.pieces.extend(rows.pieces.into_iter().map(|piece| Piece { part: piece.part + whole.parts.len(), ..piece }));
                whole.parts.extend(rows.parts);
                whole._texts.extend(texts.into_chunks());
                (whole.columns, whole.width) = (rows.columns, rows.width);
                Ok::<(), Error>(())
            });
            result.unwrap_or_else(|error| panic!("the rest of the result can't be read: {error}"));
            whole.with_types(self.types.clone())
        })
    }

    /// The same as values of these types.
    pub(crate) fn with_types(self, types: Vec<Type>) -> Self {
        Rows { types, ..self }
    }

    /// A single row with a number.
    pub(crate) fn of_number(number: i64) -> Self {
        Rows::new(vec![OutputColumn { ty: Type::Int64, value: 0, present: None }], 1, vec![vec![number]], vec![])
    }

    pub(crate) fn number(&self) -> i64 {
        self.parts[0][0]
    }

    /// Some of these rows, by their position among them.
    pub(crate) fn slice(mut self, rows: Range<usize>) -> Self {
        let (wanted, mut end) = (rows.start.saturating_mul(self.width)..rows.end.saturating_mul(self.width), 0);
        for Piece { numbers, .. } in &mut self.pieces {
            let start = end;
            end += numbers.len();
            let [from, to] = [wanted.start, wanted.end].map(|at| numbers.start + at.clamp(start, end) - start);
            *numbers = from..to;
        }
        self.pieces.retain(|piece| !piece.numbers.is_empty());
        // Nobody needs the memory of the others.
        let mut parts = vec![vec![]; self.parts.len()];
        self.pieces.iter().for_each(|piece| if parts[piece.part].is_empty() { parts[piece.part] = std::mem::take(&mut self.parts[piece.part]) });
        Rows { parts, ..self }
    }

    /// Rows that have the same values in the last columns come after each other. For each of these, this skips some of them, and keeps
    /// at most this many of the others.
    pub(crate) fn first_of_each(mut self, columns: usize, offset: usize, most: Option<usize>) -> Self {
        let Rows { columns: all, width, parts, pieces, .. } = &self;
        let same = &all[all.len() - columns..];
        let is_same = |a: &[i64], b: &[i64]| same.iter().all(|OutputColumn { ty, value, present }| {
            let are_present = present.map_or([true; 2], |present| [a, b].map(|row| row[present] == 1));
            let text = |row: &[i64]| unsafe { (*row[*value..].as_ptr().cast::<Bytes>()).bytes() as *const [u8] };
            are_present == [false; 2] || are_present == [true; 2] && if ty.is_text() { unsafe { *text(a) == *text(b) } } else { a[*value] == b[*value] }
        });
        let (mut kept, mut before, mut count) = (vec![], None, 0);
        let wanted = offset..most.map_or(usize::MAX, |most| offset.saturating_add(most));
        for Piece { part, numbers } in pieces {
            for start in numbers.clone().step_by(*width) {
                let row = &parts[*part][start..start + width];
                count = if before.is_some_and(|before| is_same(before, row)) { count + 1 } else { 0 };
                before = Some(row);
                if wanted.contains(&count) {
                    kept.push(Piece { part: *part, numbers: start..start + width });
                }
            }
        }
        self.pieces = kept;
        self
    }

    /// Each row several times. The last column says how often, and no row has less than 1 there.
    pub(crate) fn repeated(mut self) -> Self {
        let times = self.columns.last().expect("there's the number").value;
        let mut repeated = vec![];
        for Piece { part, numbers } in &self.pieces {
            for start in numbers.clone().step_by(self.width) {
                let piece = Piece { part: *part, numbers: start..start + self.width };
                repeated.extend(vec![piece; self.parts[*part][start + times] as usize]);
            }
        }
        self.pieces = repeated;
        self
    }

    /// The same rows in another order.
    pub(crate) fn in_order(self, pieces: Vec<Piece>) -> Self {
        Rows { pieces, ..self }
    }

    /// Keeps strings for as long as the rows, because these can have their addresses.
    pub(crate) fn with_constants(self, constants: Vec<ConstantText>) -> Self {
        Rows { _constants: constants, ..self }
    }

    /// Makes sure that the strings of the rows stay. They are among those of so many groups, whose memory is `texts`, or the rows have them already.
    pub(crate) fn keep_texts(self, groups: usize, texts: Vec<Vec<u8>>, memory: &QueryMemory) -> Result<Self> {
        let is_text = |column: &&OutputColumn| column.ty.is_text();
        // If that's most of them, it's better to take over the memory.
        if self.columns.iter().any(|column| is_text(&column)) && self.len() * 2 >= groups {
            return Ok(Rows { _texts: self._texts.into_iter().chain(texts).collect(), ..self });
        }
        let Rows { columns, types, width, mut parts, pieces, _constants, table, .. } = self;
        let mut copies = Texts::new(memory);
        for Piece { part, numbers } in &pieces {
            let rows = &mut parts[*part][numbers.clone()];
            columns.iter().filter(is_text).try_for_each(|column| unsafe { copies.keep_all(rows, width, column.value) })?;
        }
        free(texts);
        Ok(Rows { columns, types, width, parts, pieces, _texts: copies.into_chunks(), _constants, table })
    }

    /// See [`Rows::with_types`].
    pub(crate) fn types(&self) -> &[Type] {
        &self.types
    }

    /// How much memory they take, with their texts, and how much more until they are a [table](MemoryTable::of_statement).
    pub(crate) fn bytes(&self) -> [usize; 2] {
        if let Some(stored) = &self.table {
            return [stored.table.bytes(), 0];
        }
        let types: Vec<Type> = self.types.iter().flat_map(|ty| ty.stored_types()).collect();
        let bytes = self.parts.iter().map(Vec::capacity).sum::<usize>() * size_of::<i64>() + self.size_of_texts();
        [bytes, self.len() * MemoryTable::width_of(&(0..types.len()).collect::<Vec<_>>(), &types)]
    }

    /// Where the columns are in a row.
    pub(crate) fn columns(&self) -> &[OutputColumn] {
        &self.columns
    }

    pub(crate) fn width(&self) -> usize {
        self.width
    }

    /// Some rows after each other, in order.
    pub(crate) fn pieces(&self) -> impl Iterator<Item = &[i64]> {
        self.pieces.iter().map(|piece| &self.parts[piece.part][piece.numbers.clone()])
    }

    /// How much memory these take.
    pub(crate) fn size_of_texts(&self) -> usize {
        self._texts.iter().map(Vec::capacity).sum()
    }

    /// What the strings of the rows need.
    pub(crate) fn into_texts(self) -> Arc<dyn Any + Send + Sync> {
        Arc::new((self._texts, self._constants))
    }

    /// The first value of the first row as a constant. `None` if there's no row.
    pub(crate) fn first_value(&self, of: Type) -> Option<Expr> {
        let row = self.pieces().find(|piece| !piece.is_empty())?;
        let mut columns = self.columns.iter();
        Some(Expr::each_stored(of, &mut |_| {
            let OutputColumn { ty, value, present } = *columns.next().expect("the query returns it");
            match ty {
                _ if present.is_some_and(|present| row[present] == 0) => Expr::null(ty),
                _ if ty.is_text() => Expr { ty, ..Expr::text(unsafe { (*row[value..].as_ptr().cast::<Bytes>()).bytes() }) },
                // Constants with 32 bits have a sign.
                _ if ty.stored() == ColumnType::Int32 => Expr::constant(row[value] as i32 as i64, ty),
                _ => Expr::constant(row[value], ty),
            }
        }))
    }

    pub fn len(&self) -> usize {
        let of_table = self.table.as_ref().map_or(0, |stored| stored.table.len());
        self.pieces.iter().map(|piece| piece.numbers.len() / self.width).sum::<usize>() + of_table
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The type of each value of a row.
    pub fn column_types(&self) -> Vec<Type> {
        if self.types.is_empty() { self.columns.iter().map(|column| column.ty).collect() } else { self.types.clone() }
    }

    /// The values of each row, or `None` for null. If some of the rows are on disk, all of them are read first, see [`Rows::in_parts`].
    pub fn iter(&self) -> impl Iterator<Item = impl Iterator<Item = Option<Value<'_>>>> {
        self.iter_from(0)
    }

    fn iter_from(&self, first: usize) -> impl Iterator<Item = impl Iterator<Item = Option<Value<'_>>>> {
        let (all, mut before) = (self.whole(), first);
        // Without any types, each column is a value.
        let widths: Vec<(Type, usize)> = match &all.types[..] {
            [] => all.columns.iter().map(|column| (column.ty, 1)).collect(),
            types => types.iter().map(|ty| (*ty, ty.stored_types().len())).collect(),
        };
        let widths: Arc<[(Type, usize)]> = widths.into();
        let pieces = all.pieces.iter().filter_map(move |piece| {
            let left_out = before.min(piece.numbers.len() / all.width);
            before -= left_out;
            let numbers = piece.numbers.start + left_out * all.width..piece.numbers.end;
            (!numbers.is_empty()).then(|| all.parts[piece.part][numbers].chunks_exact(all.width))
        });
        pieces.flatten().map(move |row| {
            let (widths, mut columns) = (widths.clone(), &all.columns[..]);
            (0..widths.len()).map(move |number| {
                let (ty, width) = widths[number];
                let (own, others) = columns.split_at(width);
                columns = others;
                value_of(row, own, ty)
            })
        })
    }
}

/// A value of a row, which has these columns. `None` for null.
fn value_of<'a>(row: &'a [i64], columns: &[OutputColumn], ty: Type) -> Option<Value<'a>> {
    let part = |column: &OutputColumn| {
        let is_there = column.present.is_none_or(|present| row[present] == 1);
        let text = || Item::Bytes(unsafe { (*row[column.value..].as_ptr().cast::<Bytes>()).bytes() });
        (column.ty, is_there.then(|| if column.ty.is_text() { text() } else { Item::Number(row[column.value]) }))
    };
    // Its own type can also say that it's a decimal that needs more than 64 bits.
    if ty.is_composite() { put_together(ty, &columns.iter().map(part).collect::<Vec<_>>()) } else { single(part(&columns[0])) }
}

/// What a value has in one of its [columns](Type::stored_types), with the type of that.
type Part<'a> = (Type, Option<Item<'a>>);

fn single((ty, item): Part) -> Option<Value> {
    item.map(|item| match item {
        Item::Number(number) => Value::new(number, ty),
        Item::Bytes(bytes) => Value::of_bytes(bytes, ty),
    })
}

/// The value that has these parts.
fn put_together<'a>(ty: Type, parts: &[Part<'a>]) -> Option<Value<'a>> {
    match ty.without_small() {
        Type::Struct(of) => parts[0].1.map(|_| Value::Struct(Struct { of, parts: parts[1..].to_vec() })),
        Type::List(of) if of.is_composite() => parts[0].1.map(|_| Value::Structs(Structs { of: *of, lists: parts.iter().map(as_list).collect() })),
        Type::Map(of) => parts[0].1.map(|_| Value::Map(Map { of, lists: parts.iter().map(as_list).collect() })),
        _ => single(parts[0]),
    }
}

/// Only broken files can have lists of different lengths next to each other. Whatever isn't there is null then.
fn as_list<'a>((ty, item): &Part<'a>) -> (Type, List<'a>) {
    let of = values_of(*ty).expect("it's in a list");
    (of, List::new(of, if let Some(Item::Bytes(bytes)) = item { bytes } else { &[] }))
}

/// A struct in a result.
#[derive(Clone, Debug, PartialEq)]
pub struct Struct<'a> {
    of: &'static StructFields,
    /// Those of its fields.
    parts: Vec<Part<'a>>,
}

impl<'a> Struct<'a> {
    /// The names and values of its fields. In a row without names, they are empty.
    pub fn fields(&self) -> impl Iterator<Item = (&'static str, Option<Value<'a>>)> {
        let mut parts = &self.parts[..];
        self.of.fields.iter().map(move |(name, ty)| {
            let (own, others) = parts.split_at(ty.stored_types().len());
            parts = others;
            (&name[..], put_together(*ty, own))
        })
    }
}

/// What a value looks like in a struct or a map.
fn write_part(f: &mut fmt::Formatter, value: Option<Value>, ty: Type) -> fmt::Result {
    match value {
        None => f.write_str("NULL"),
        // These have brackets of their own, or start with something that nothing else does.
        Some(value) if matches!(ty, Type::Struct(_) | Type::List(_) | Type::Map(_) | Type::Blob) => fmt::Display::fmt(&value, f),
        Some(value) => write_quoted(f, &value.to_string()),
    }
}

/// A map in a result.
#[derive(Clone, Debug, PartialEq)]
pub struct Map<'a> {
    /// The types of the keys and the values.
    of: &'static (Type, Type),
    /// One for each part of a key, and then of a value, with its type.
    lists: Vec<(Type, List<'a>)>,
}

impl<'a> Map<'a> {
    pub fn iter(&self) -> impl Iterator<Item = (Option<Value<'a>>, Option<Value<'a>>)> {
        let (keys, values) = self.lists.split_at(self.of.0.stored_types().len());
        let at = |lists: &[(Type, List<'a>)], number: usize| -> Vec<Part<'a>> { lists.iter().map(|(ty, list)| (*ty, list.get(number))).collect() };
        (0..self.lists[0].1.len()).map(move |number| (put_together(self.of.0, &at(keys, number)), put_together(self.of.1, &at(values, number))))
    }
}

impl fmt::Display for Map<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("{")?;
        for (number, (key, value)) in self.iter().enumerate() {
            f.write_str(if number > 0 { ", " } else { "" })?;
            write_part(f, key, self.of.0)?;
            f.write_str("=")?;
            write_part(f, value, self.of.1)?;
        }
        f.write_str("}")
    }
}

/// A list with structs in it.
#[derive(Clone, Debug, PartialEq)]
pub struct Structs<'a> {
    of: Type,
    /// One for each part of a value, with its type.
    lists: Vec<(Type, List<'a>)>,
}

impl<'a> Structs<'a> {
    pub fn iter(&self) -> impl Iterator<Item = Option<Value<'a>>> {
        (0..self.lists[0].1.len()).map(|number| put_together(self.of, &self.lists.iter().map(|(ty, list)| (*ty, list.get(number))).collect::<Vec<_>>()))
    }
}

impl fmt::Display for Structs<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("[")?;
        for (number, value) in self.iter().enumerate() {
            f.write_str(if number > 0 { ", " } else { "" })?;
            match value {
                None => f.write_str("NULL")?,
                Some(value) => value.fmt(f)?,
            }
        }
        f.write_str("]")
    }
}

impl fmt::Display for Struct<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let have_names = self.of.have_names();
        f.write_str(if have_names { "{" } else { "(" })?;
        for (number, ((name, value), (_, ty))) in self.fields().zip(&self.of.fields).enumerate() {
            f.write_str(if number > 0 { ", " } else { "" })?;
            if have_names {
                write!(f, "{}: ", quoted(name))?;
            }
            write_part(f, value, *ty)?;
        }
        f.write_str(match self.of.fields.len() {
            _ if have_names => "}",
            1 => ",)",
            _ => ")",
        })
    }
}

/// A value of a result. Prints as in DuckDB, but decimals always have a digit before the point.
#[derive(Clone, Debug, PartialEq)]
pub enum Value<'a> {
    Boolean(bool),
    Integer(i64),
    Unsigned(u64),
    /// Days since 1970-01-01.
    Date(i64),
    /// Microseconds since then.
    Timestamp(i64),
    TimestampNs(i64),
    /// The same in UTC. It's printed as the local time in this zone.
    TimestampTz(i64, Zone),
    TimestampTzNs(i64, Zone),
    /// Microseconds since midnight.
    Time(i64),
    TimeNs(i64),
    /// Its months, days and microseconds.
    Interval([i64; 3]),
    /// The number without its point, and how many digits come after it.
    Decimal(i64, u8),
    /// The same if it can need more than 64 bits.
    LargeDecimal(i128, u8),
    Float32(f32),
    Float64(f64),
    /// Doesn't have to be valid UTF-8.
    Text(&'a [u8]),
    Blob(&'a [u8]),
    Uuid(&'a [u8]),
    List(List<'a>),
    Struct(Struct<'a>),
    Structs(Structs<'a>),
    Map(Map<'a>),
}

impl<'a> Value<'a> {
    /// From the bytes of one that's stored like text.
    pub fn of_bytes(bytes: &'a [u8], ty: Type) -> Value<'a> {
        match ty {
            Type::List(of) => Value::List(List::new(*of, bytes)),
            Type::Interval(_) => Value::Interval(intervals::unpacked(bytes)),
            Type::LargeDecimal { scale, .. } => Value::LargeDecimal(large::from_bytes(bytes), scale),
            Type::Blob => Value::Blob(bytes),
            Type::Uuid => Value::Uuid(bytes),
            _ => Value::Text(bytes),
        }
    }

    /// From the number that is stored for it, see [`Type`]. Not for text.
    pub fn new(number: i64, ty: Type) -> Value<'static> {
        match ty {
            Type::Boolean => Value::Boolean(number == 1),
            Type::Int32 | Type::Int64 | Type::Small(_) => Value::Integer(number),
            Type::UInt64 => Value::Unsigned(unsigned(number)),
            Type::Date => Value::Date(number),
            Type::Timestamp => Value::Timestamp(number),
            Type::TimestampNs => Value::TimestampNs(number),
            Type::TimestampTz(zone) => Value::TimestampTz(number, zone),
            Type::TimestampTzNs(zone) => Value::TimestampTzNs(number, zone),
            Type::Interval(kind) if kind.has_parts() => panic!("it has two numbers, like text"),
            Type::Interval(kind) => Value::Interval(parts_of_interval(number, kind)),
            Type::Time => Value::Time(number),
            Type::TimeNs => Value::TimeNs(number),
            Type::Decimal { scale, .. } => Value::Decimal(number, scale),
            Type::Float32 => Value::Float32(f32::from_bits(number as u32)),
            Type::Float64 => Value::Float64(f64::from_bits(number as u64)),
            Type::Text | Type::Blob | Type::Uuid | Type::Json | Type::List(_) | Type::Array(_) | Type::LargeDecimal { .. } => panic!("text has two numbers"),
            Type::Struct(_) | Type::Map(_) => panic!("a struct has several columns, and so does a map"),
        }
    }
}

impl fmt::Display for Value<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let (number, ty) = match *self {
            Value::Struct(ref of) => return of.fmt(f),
            Value::Structs(ref list) => return list.fmt(f),
            Value::Map(ref map) => return map.fmt(f),
            Value::Boolean(value) => (value as i64, Type::Boolean),
            Value::Integer(value) => (value, Type::Int64),
            Value::Unsigned(value) => return write!(f, "{value}"),
            Value::Date(days) => (days, Type::Date),
            Value::Timestamp(micros) => (micros, Type::Timestamp),
            Value::TimestampNs(nanos) => (nanos, Type::TimestampNs),
            Value::TimestampTz(micros, zone) => (micros, Type::TimestampTz(zone)),
            Value::TimestampTzNs(nanos, zone) => (nanos, Type::TimestampTzNs(zone)),
            Value::Interval(parts) => return write_interval(f, parts),
            Value::Time(micros) => (micros, Type::Time),
            Value::TimeNs(nanos) => (nanos, Type::TimeNs),
            Value::Decimal(value, scale) => (value, Type::Decimal { digits: 38, scale }),
            Value::Float32(value) => (value.to_bits() as i64, Type::Float32),
            Value::Float64(value) => (value.to_bits() as i64, Type::Float64),
            Value::Text(text) => return f.write_str(&String::from_utf8_lossy(text)),
            Value::Blob(bytes) => return f.write_str(&String::from_utf8_lossy(&blobs::written(bytes))),
            Value::Uuid(bytes) => return f.write_str(&uuid::written(bytes)),
            Value::List(list) => return write_list(f, list),
            Value::LargeDecimal(number, scale) => return large::write(f, number, scale),
        };
        write_value(f, number, ty)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Engine, MemoryColumn, MemoryTable, Options};

    /// Queries need the strings of all groups for a while, but they can be far more than those of the result.
    #[test]
    fn other_strings_do_not_stay() {
        let text = |i: usize| Some(format!("a string with more than 12 bytes: {i}"));
        let mut engine = Engine::new(Options::default());
        let columns = [("k", 10), ("s", 50_000)].map(|(name, different)| (name.into(), MemoryColumn::text(&(0..50_000).map(|i| text(i % different)).collect::<Vec<_>>())));
        engine.add("t", MemoryTable::new(columns.into()));
        for sql in ["SELECT k, count(DISTINCT s) FROM t GROUP BY k", "SELECT s FROM t GROUP BY s ORDER BY s LIMIT 10", "SELECT DISTINCT k FROM t"] {
            let rows = engine.query(sql).unwrap().rows;
            assert_eq!(rows.len(), 10);
            let bytes: usize = rows._texts.iter().map(|chunk| chunk.capacity()).sum();
            assert!(bytes < 200_000, "{sql}: {bytes} bytes for 10 strings");
        }
    }

    #[test]
    fn values_are_printed_like_in_duckdb() {
        let dates = [(0, "1970-01-01"), (-1, "1969-12-31"), (11_016, "2000-02-29"), (15_901, "2013-07-15"), (-719_162, "0001-01-01"), (2_932_896, "9999-12-31")];
        for (days, text) in dates {
            assert_eq!(Value::Date(days).to_string(), text);
        }
        assert_eq!(Value::Date(-719_163).to_string(), "0001-12-31 (BC)");
        for (micros, text) in [
            (0, "1970-01-01 00:00:00"),
            (-1, "1969-12-31 23:59:59.999999"),
            (1_500_000, "1970-01-01 00:00:01.5"),
            (1_373_885_254_000_120, "2013-07-15 10:47:34.00012"),
            (-9_223_372_036_854_775_806, "290309-12-21 (BC) 19:59:05.224194"),
        ] {
            assert_eq!(Value::Timestamp(micros).to_string(), text);
        }
        for (nanos, text) in [
            (0, "1970-01-01 00:00:00"),
            (-1, "1969-12-31 23:59:59.999999999"),
            (1_500_000_000, "1970-01-01 00:00:01.5"),
            (1_709_287_212_123_456_010, "2024-03-01 10:00:12.12345601"),
            (i64::MIN + 2, "1677-09-21 00:12:43.145224194"),
            // As DuckDB stores it, and then the smallest number, which is still before that.
            (-i64::MAX, "-infinity"),
            (i64::MIN, "-infinity"),
            (i64::MAX, "infinity"),
        ] {
            assert_eq!(Value::TimestampNs(nanos).to_string(), text);
        }
        let zone = |name: &str| Zone::named(name).unwrap();
        for (micros, name, text) in [
            (0, "UTC", "1970-01-01 00:00:00+00"),
            (1_719_828_000_500_000, "Europe/Warsaw", "2024-07-01 12:00:00.5+02"),
            (1_704_106_800_000_000, "Europe/Warsaw", "2024-01-01 12:00:00+01"),
            (1_704_106_800_000_000, "Asia/Kathmandu", "2024-01-01 16:45:00+05:45"),
            (1_704_106_800_000_000, "America/New_York", "2024-01-01 06:00:00-05"),
            (-5_000_000_000_000_000, "America/New_York", "1811-07-23 10:10:38-04:56:02"),
        ] {
            assert_eq!(Value::TimestampTz(micros, zone(name)).to_string(), text);
        }
        assert_eq!(Value::TimestampTzNs(1_709_287_212_123_456_010, zone("Europe/Warsaw")).to_string(), "2024-03-01 11:00:12.12345601+01");
        const HOUR: i64 = 3_600_000_000;
        for (micros, text) in [
            (0, "00:00:00"),
            (-1, "-00:00:00.000001"),
            (27 * HOUR, "1 day 03:00:00"),
            (-27 * HOUR - 500_000, "-1 day -03:00:00.5"),
            (-48 * HOUR, "-2 days"),
            (240 * HOUR + 61_020_000, "10 days 00:01:01.02"),
            (i64::MAX, "106751991 days 04:00:54.775807"),
        ] {
            assert_eq!(Value::new(micros, Type::Interval(compiler::IntervalKind::Days)).to_string(), text);
        }
        for (micros, text) in [(0, "00:00:00"), (27 * HOUR, "27:00:00"), (-127 * HOUR - 500_000, "-127:00:00.5"), (i64::MAX, "2562047788:00:54.775807")] {
            assert_eq!(Value::new(micros, Type::Interval(compiler::IntervalKind::Time)).to_string(), text);
        }
        for (parts, text) in [([14, -1, HOUR], "1 year 2 months -1 day 01:00:00"), ([-1, 0, 0], "-1 month"), ([24, 2, 0], "2 years 2 days"), ([0, 0, 0], "00:00:00"), ([-13, 0, -26 * HOUR], "-1 year -1 month -26:00:00")] {
            assert_eq!(Value::Interval(parts).to_string(), text);
        }
        for (micros, text) in [(0, "00:00:00"), (37_230_500_000, "10:20:30.5"), (24 * HOUR, "24:00:00"), (24 * HOUR - 1, "23:59:59.999999")] {
            assert_eq!(Value::Time(micros).to_string(), text);
        }
        for (value, scale, text) in [(1234, 2, "12.34"), (-5, 2, "-0.05"), (0, 3, "0.000"), (i64::MIN, 18, "-9.223372036854775808"), (7, 0, "7")] {
            assert_eq!(Value::Decimal(value, scale).to_string(), text);
        }
        assert_eq!(Value::Boolean(true).to_string(), "true");
        let floats = [
            (2.0, "2.0"),
            (1e15, "1000000000000000.0"),
            (1.5e17, "1.5e+17"),
            (1e100, "1e+100"),
            (0.0001, "0.0001"),
            (-1.25e-7, "-1.25e-07"),
            (-0.0, "-0.0"),
            (f64::NEG_INFINITY, "-inf"),
            (f64::NAN, "nan"),
            (-f64::NAN, "-nan"),
        ];
        for (value, text) in floats {
            assert_eq!(Value::Float64(value).to_string(), text);
        }
        for (value, text) in [(0.1, "0.1"), (16777216.0, "16777216.0"), (1e20, "1e+20"), (-0.0, "-0.0"), (f32::NAN, "nan")] {
            assert_eq!(Value::Float32(value).to_string(), text);
        }
        assert_eq!(Value::Text("ä".as_bytes()).to_string(), "ä");
    }
}
