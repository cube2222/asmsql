//! Columns that aren't in the files of a table, but in their names. All rows of a file have the same values:
//!
//! ```text
//! events/year=2024/city=S%C3%A3o%20Paulo/part.parquet
//!        year = 2024, city = 'São Paulo', and filename is the whole text
//! ```
//!
//! They come after the columns of the files. `filename` isn't a part of `*`, and doesn't exist if there's another column with that name. Nothing happens for any of them if a query
//! doesn't use it.
//!
//! A function of such a text, such as `split_part(filename, '/', 2)`, is only calculated once for each part of a file that a thread reads, and files that don't pass a filter are never
//! read. If that's clear before anything runs, they aren't even [opened](crate::Engine).
//!
//! After them, there's one more column with a number for each row that no other one of the table has, see [`first_number`].

use crate::{
    Error, Result,
    batch::{Columns, Results, TextKernels},
    sink::{BATCH, Sink},
};
use compiler::{Bounds, Bytes, Column, ColumnBatch, Condition, Expr, ExtremeColumn, FirstKey, Guess, KeyCondition, ROWS_PER_STEP, Scan, TEXT_SLACK, Type, UnsupportedColumn, Zone, parse_value, without_query};
use extension::ListValues;
use std::{collections::BTreeSet, ptr::null, slice::from_raw_parts, sync::Arc};

const FILE_NAME: &str = "filename";

/// What writers call a folder with nulls.
const NO_VALUE: &[u8] = b"__HIVE_DEFAULT_PARTITION__";

/// The columns that the folders of a table make. That goes by the names of all files, also if only some of them are read.
#[derive(Clone, Default, PartialEq)]
pub struct Folders {
    all: Arc<[Folder]>,
    /// What the column with the name of the file is called, if it's a part of `*`.
    shown: Option<Arc<str>>,
}

#[derive(PartialEq)]
struct Folder {
    /// As it's written.
    name: String,
    /// Whole numbers, dates or text. `None` if there are only nulls.
    ty: Option<Type>,
}

impl Folder {
    fn ty(&self) -> Type {
        self.ty.unwrap_or(Type::Text)
    }
}

/// The type that a value looks like, or `None` for null.
fn guess(value: &[u8]) -> Option<Type> {
    let is_same = |ty: Type| parse_value(value, ty).is_some_and(|number| number.to_string().as_bytes() == value);
    match Guess::new(value, Zone::utc()) {
        _ if value == NO_VALUE => None,
        Guess::Is(Type::Int64) | Guess::Negative if is_same(Type::Int64) => Some(Type::Int64),
        Guess::Is(Type::Date) => Some(Type::Date),
        _ => Some(Type::Text),
    }
}

/// How many bits are for the place of a row in its file.
const BITS_IN_FILE: u32 = 40;

/// What the numbers of the rows in a file start with. What's added to it says where a row is in there. That can be anything that only this row has, for example where its
/// line starts.
pub fn first_number(file: usize) -> i64 {
    (file as i64) << BITS_IN_FILE
}

/// The column with these numbers. The last file has this many places.
pub fn row_numbers(files: usize, places: usize) -> Column {
    Column::new(Type::Int64, Bounds::new(0, first_number(files.max(1) - 1) + places.clamp(1, 1 << BITS_IN_FILE) as i64 - 1))
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Number(i64),
    Text(Vec<u8>),
}

/// The keys and values in the folders of a file. If a key is there twice, only the first one counts, as in DuckDB.
fn keys_and_values(file: &str) -> Vec<(&str, &str)> {
    let mut all: Vec<(&str, &str)> = vec![];
    let folders = without_query(file).rsplit_once('/').map_or("", |(folders, _)| folders);
    for folder in folders.split('/') {
        if let Some((key, value)) = folder.split_once('=')
            && !key.is_empty()
            && !value.contains('=')
            && !all.iter().any(|(other, _)| other.eq_ignore_ascii_case(key))
        {
            all.push((key, value));
        }
    }
    all
}

/// `%20` is a space, and so on.
fn decoded(text: &str) -> Vec<u8> {
    let (mut bytes, mut rest) = (vec![], text.as_bytes());
    while let Some((first, others)) = rest.split_first() {
        let digits = others.get(..2).and_then(|digits| str::from_utf8(digits).ok()).filter(|digits| digits.bytes().all(|digit| digit.is_ascii_hexdigit()));
        match digits {
            Some(digits) if *first == b'%' => {
                bytes.push(u8::from_str_radix(digits, 16).expect("they are digits"));
                rest = &others[2..];
            }
            _ => {
                bytes.push(*first);
                rest = others;
            }
        }
    }
    bytes
}

impl Folders {
    /// There are none if they don't have the same keys everywhere.
    pub fn of<'a>(files: impl Iterator<Item = &'a str> + Clone) -> Folders {
        let first = files.clone().next().map_or(vec![], keys_and_values);
        if first.is_empty() {
            return Folders::default();
        }
        let keys: BTreeSet<&str> = first.iter().map(|(key, _)| *key).collect();
        for file in files.clone() {
            let all = keys_and_values(file);
            if all.len() != keys.len() || !all.iter().all(|(key, _)| keys.contains(key)) {
                return Folders::default();
            }
        }
        Folders { all: first.iter().map(|(key, _)| Folder { name: (*key).into(), ty: None }).collect(), shown: None }.with(files)
    }

    /// The same if there are also other files. These can be only the start of a name, up to some folder.
    pub fn with<'a>(&self, files: impl Iterator<Item = &'a str>) -> Folders {
        let mut types: Vec<Option<Type>> = self.all.iter().map(|folder| folder.ty).collect();
        for file in files {
            for (key, value) in keys_and_values(file) {
                if let Some(at) = self.all.iter().position(|folder| folder.name == key)
                    && let Some(guess) = guess(&decoded(value))
                {
                    types[at] = Some(if types[at].is_none_or(|ty| ty == guess) { guess } else { Type::Text });
                }
            }
        }
        Folders { all: self.all.iter().zip(types).map(|(folder, ty)| Folder { name: folder.name.clone(), ty }).collect(), shown: self.shown.clone() }
    }

    /// Whether the values in the name of a file, or of a folder, have these types.
    pub fn can_be_in(&self, file: &str) -> bool {
        let is_fine = |(key, value): (&str, &str)| self.all.iter().find(|folder| folder.name == key).is_none_or(|folder| folder.ty() == Type::Text || guess(&decoded(value)).is_none_or(|guess| guess == folder.ty()));
        keys_and_values(file).into_iter().all(is_fine)
    }

    /// The first of these columns that a file doesn't have, or where its value has another type, and what's different. If it has more of them, nobody asks for these.
    pub fn difference(&self, file: &str) -> Option<(&str, String)> {
        let all = keys_and_values(file);
        let different = |folder: &Folder| match all.iter().find(|(key, _)| *key == folder.name) {
            None => Some(format!("{file} doesn't have it")),
            Some((_, value)) => {
                let is_same = folder.ty() == Type::Text || guess(&decoded(value)).is_none_or(|guess| folder.ty == Some(guess));
                (!is_same).then(|| format!("it's `{value}` in {file}"))
            }
        };
        self.all.iter().find_map(|folder| Some((&folder.name[..], different(folder)?)))
    }

    pub fn type_of(&self, name: &str) -> Type {
        self.all.iter().find(|folder| folder.name == name).expect("it's one of them").ty()
    }

    /// The same with a column for the name of the file, that's a part of `*`.
    pub fn showing(self, name: Option<&str>) -> Folders {
        Folders { shown: name.map(Into::into), ..self }
    }

    /// What the column with the name of the file is called.
    pub fn file_name(&self) -> &str {
        self.shown.as_deref().unwrap_or(FILE_NAME)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.all.iter().map(|folder| &folder.name[..])
    }

    /// The value of each of them for a file. `None` if it's null, or if it has another type, and then nobody needs it.
    fn values(&self, file: &str) -> Vec<Option<Value>> {
        let all = keys_and_values(file);
        let value = |folder: &Folder| {
            let (_, value) = all.iter().find(|(key, _)| *key == folder.name)?;
            let value = decoded(value);
            match folder.ty() {
                _ if value == NO_VALUE => None,
                Type::Text => Some(Value::Text(value)),
                ty => parse_value(&value, ty).map(Value::Number),
            }
        };
        self.all.iter().map(value).collect()
    }
}

/// These columns of a table.
#[derive(Clone)]
pub struct FileColumns {
    /// The number of the first one.
    first: usize,
    folders: Folders,
    has_name: bool,
    /// For each file, the values of its folders, and its name if that's a column.
    files: Arc<[Vec<Option<Value>>]>,
}

impl FileColumns {
    /// Given how many columns the files have, what these are called, and the names of the files. Without `folders`, these are the ones of these files.
    pub fn new<'a>(first: usize, columns: impl Iterator<Item = &'a str> + Clone, unsupported: &'a [UnsupportedColumn], folders: Option<Folders>, files: &[String]) -> FileColumns {
        let folders = folders.unwrap_or_else(|| Folders::of(files.iter().map(|file| &file[..])));
        let is_name = |name: &str| name.eq_ignore_ascii_case(folders.file_name());
        // If the query wants it, it takes the place of a column with that name.
        let has_name = folders.shown.is_some() || !columns.chain(unsupported.iter().map(|column| &column.name[..])).any(is_name) && !folders.names().any(is_name);
        FileColumns { first, has_name, files: files.iter().map(|file| of_file(&folders, has_name, file)).collect(), folders }
    }

    /// The same columns of other files.
    pub fn of_files(&self, files: &[String]) -> FileColumns {
        FileColumns { files: files.iter().map(|file| of_file(&self.folders, self.has_name, file)).collect(), ..self.clone() }
    }

    pub fn all_folders(&self) -> Folders {
        self.folders.clone()
    }

    /// The names of those that are a part of `*`.
    pub fn folders(&self) -> Vec<String> {
        self.folders.names().chain(self.folders.shown.as_deref()).map(Into::into).collect()
    }

    /// Whether it comes from a folder.
    pub fn is_folder(&self, column: usize) -> bool {
        self.has(column) && column < self.first + self.folders.all.len()
    }

    /// The names of those that aren't a part of `*`.
    pub fn hidden(&self) -> Vec<String> {
        (self.has_name && self.folders.shown.is_none()).then(|| FILE_NAME.into()).into_iter().collect()
    }

    /// Whether it isn't a column of the files.
    pub fn has(&self, column: usize) -> bool {
        column >= self.first
    }

    /// Whether it's the one that numbers the rows.
    pub fn numbers_rows(&self, column: usize) -> bool {
        column == self.first + self.folders.all.len() + self.has_name as usize
    }

    fn is_same_for_file(&self, column: usize) -> bool {
        self.has(column) && !self.numbers_rows(column)
    }

    pub fn type_of(&self, column: usize) -> Type {
        let other = if self.numbers_rows(column) { Type::Int64 } else { Type::Text };
        self.folders.all.get(column - self.first).map_or(other, |folder| folder.ty())
    }

    /// What's known about each of them, without the numbers of the rows.
    pub fn facts(&self) -> impl Iterator<Item = Column> {
        (0..self.folders.all.len() + self.has_name as usize).map(|number| {
            let ty = self.type_of(self.first + number);
            let nullable = self.files.iter().any(|values| values[number].is_none());
            let numbers = self.files.iter().filter_map(|values| if let Some(Value::Number(number)) = values[number] { Some(number) } else { None });
            match (numbers.clone().min(), numbers.max()) {
                (Some(min), Some(max)) => Column::new(ty, Bounds { min, max, nullable }),
                _ => Column::any(ty, nullable),
            }
        })
    }

    pub fn value(&self, file: usize, column: usize) -> Option<&Value> {
        self.files[file][column - self.first].as_ref()
    }

    /// The same as the smallest and the largest number.
    fn bounds(&self, file: usize, column: usize) -> Option<(i64, i64)> {
        if let Some(Value::Number(number)) = self.value(file, column) { Some((*number, *number)) } else { None }
    }

    /// Whether a condition can be true for the rows of a file.
    pub fn can_match(&self, file: usize, condition: &Condition) -> bool {
        !self.is_same_for_file(condition.column) || self.bounds(file, condition.column).is_some_and(|(min, max)| condition.can_hold(min, max))
    }

    /// The same for the keys of another table.
    fn can_match_key(&self, file: usize, condition: &KeyCondition) -> bool {
        self.bounds(file, condition.column).is_some_and(|(min, max)| condition.can_hold(min, max))
    }

    /// For each file, whether a scan can need some of its rows.
    pub fn needed_files(&self, scan: &Scan) -> Vec<bool> {
        let conditions: Vec<_> = scan.conditions.iter().filter(|condition| self.is_same_for_file(condition.column)).collect();
        let key_conditions: Vec<_> = scan.key_conditions.iter().filter(|condition| self.is_same_for_file(condition.column)).collect();
        let text_conditions: Vec<_> = scan.text_conditions.iter().filter(|condition| self.is_same_for_file(condition.column)).collect();
        let text_key_conditions: Vec<_> = scan.text_key_conditions.iter().filter(|condition| self.is_same_for_file(condition.column)).collect();
        let filters: Vec<_> = scan.about_texts.iter().filter(|(column, _)| self.is_same_for_file(*column)).collect();
        let text = |file: usize, column: usize| if let Some(Value::Text(text)) = self.value(file, column) { Some(&text[..]) } else { None };
        let is_needed = |file: usize| {
            conditions.iter().all(|condition| self.can_match(file, condition))
                && key_conditions.iter().all(|condition| self.can_match_key(file, condition))
                && text_conditions.iter().all(|condition| text(file, condition.column).is_some_and(|text| condition.can_hold(Some(text), Some(text))))
                && text_key_conditions.iter().all(|condition| text(file, condition.column).is_some_and(|text| condition.can_hold(Some(text), Some(text))))
                && filters.iter().all(|(column, filter)| filter.can_hold_for(&|_| as_constant(self.value(file, *column), Type::Text)))
        };
        (0..self.files.len()).map(is_needed).collect()
    }

    /// What a column of the result of a query over smallest and largest values gets from the rows of a file.
    pub fn extremes(&self, file: usize, column: &ExtremeColumn, rows: usize) -> Option<[Option<i64>; 2]> {
        match *column {
            ExtremeColumn::Rows => None,
            ExtremeColumn::Present(number) | ExtremeColumn::Values(number) if self.numbers_rows(number) => None,
            ExtremeColumn::Present(number) => Some([Some(if self.value(file, number).is_some() { rows as i64 } else { 0 }), Some(0)]),
            ExtremeColumn::Values(number) => match self.value(file, number) {
                None => Some([None; 2]),
                Some(Value::Number(number)) => Some([Some(*number); 2]),
                Some(Value::Text(_)) => None,
            },
        }
    }

    /// How the best and the worst rows of a file can start by a key. These aren't the same, because the first word can also have a part of the next key.
    pub fn first_by<'a>(&'a self, file: usize, key: &FirstKey) -> [(u64, Option<&'a [u8]>); 2] {
        if self.numbers_rows(key.column) {
            return [(0, None), (u64::MAX, None)];
        }
        let value = self.value(file, key.column);
        if key.text.is_some() {
            let text = if let Some(Value::Text(text)) = value { Some([Some(&text[..]); 2]) } else { None };
            return key.first_texts(text, value.is_none());
        }
        let (least, most) = key.first_words(self.bounds(file, key.column), value.is_none()).unwrap_or((u64::MAX, u64::MAX));
        [(least, None), (most, None)]
    }
}

/// The values of a single file for all of these columns.
fn of_file(folders: &Folders, has_name: bool, file: &str) -> Vec<Option<Value>> {
    folders.values(file).into_iter().chain(has_name.then(|| Some(Value::Text(file.into())))).collect()
}

fn as_constant(value: Option<&Value>, ty: Type) -> Expr {
    match value {
        None => Expr::null(ty),
        Some(Value::Number(number)) => Expr::constant(*number, ty),
        Some(Value::Text(text)) => Expr::text(text),
    }
}

/// Whether a query can need a file with this name, given what has to be true for it. The columns of the files come before `first`. If the name ends with a slash, it stands for all files in that
/// folder.
pub fn is_needed(folders: &Folders, first: usize, file: &str, filters: &[Expr]) -> bool {
    let values = of_file(folders, true, file);
    let known = keys_and_values(file);
    let value = |column: usize| {
        let folder = folders.all.get(column - first);
        let ty = folder.map_or(Type::Text, |folder| folder.ty());
        let is_known = !file.ends_with('/') || folder.is_some_and(|folder| known.iter().any(|(key, _)| *key == folder.name));
        if is_known { as_constant(values[column - first].as_ref(), ty) } else { Expr::column(column, ty) }
    };
    filters.iter().all(|filter| filter.can_hold_for(&value))
}

/// No row has a value.
static NONE_VALID: [u8; (BATCH + ROWS_PER_STEP).div_ceil(8) + 8] = [0; (BATCH + ROWS_PER_STEP).div_ceil(8) + 8];

/// Reads files with a sink that also has these columns, starting with this file. So whoever reads them only passes on what's in there, and says [where its rows are](Columns::places), and
/// when it goes on with [another one](Sink::start_file).
pub fn with_file<T>(kernels: &TextKernels, columns: &FileColumns, file: usize, sink: &mut dyn Sink, read: impl FnOnce(&mut dyn Sink) -> T) -> T {
    let is_needed = kernels.columns.iter().any(|column| columns.has(column.number));
    if is_needed { read(&mut WithFile { of_file: OfFile::new(kernels, columns, file), sink }) } else { read(sink) }
}

struct WithFile<'a, 's> {
    of_file: OfFile<'a>,
    sink: &'s mut dyn Sink,
}

/// The columns in the rows of a single file.
pub struct OfFile<'a> {
    kernels: &'a TextKernels<'a>,
    columns: &'a FileColumns,
    file: usize,
    /// For each column of the query, its values for a whole batch, once something needs them.
    values: Vec<Vec<u8>>,
    results: Vec<Results>,
    /// Texts, with some room after them.
    texts: Vec<Vec<u8>>,
    /// The [numbers](first_number) of the rows that were asked for last.
    numbers: Vec<i64>,
}

impl<'a> OfFile<'a> {
    pub fn new(kernels: &'a TextKernels<'a>, columns: &'a FileColumns, file: usize) -> Self {
        OfFile { kernels, columns, file, values: vec![], results: vec![], texts: vec![], numbers: vec![] }
    }

    /// Whether it isn't in the file, given its number in the query.
    pub fn has(&self, column: usize) -> bool {
        self.columns.has(self.kernels.columns[column].number)
    }

    /// One of them, given what adds the [places](Columns::places) of the rows.
    pub fn read(&mut self, column: usize, places: impl FnOnce(&mut Vec<i64>)) -> Result<ColumnBatch> {
        if !self.columns.numbers_rows(self.kernels.columns[column].number) {
            return self.value(column);
        }
        let first = first_number(self.file);
        self.numbers.clear();
        self.numbers.reserve(BATCH + ROWS_PER_STEP);
        places(&mut self.numbers);
        // Looking for an overflow would take several times as long, and there's none with places below 2^40.
        self.numbers.iter_mut().for_each(|place| *place = place.wrapping_add(first));
        Ok(ColumnBatch { values: self.numbers.as_ptr().cast(), valid: null() })
    }

    /// The value that all rows have, or a function of it.
    fn value(&mut self, column: usize) -> Result<ColumnBatch> {
        let columns = self.kernels.columns;
        self.values.resize_with(columns.len(), Vec::new);
        self.results.resize_with(columns.len(), Results::default);
        let (value, width) = (self.columns.value(self.file, columns[column].number), columns[column].ty.width());
        if self.values[column].is_empty() {
            const ROWS: usize = BATCH + ROWS_PER_STEP;
            self.values[column] = match value {
                None => vec![0; ROWS * width],
                Some(Value::Number(number)) => number.to_le_bytes()[..width].repeat(ROWS),
                Some(Value::Text(text)) => {
                    self.texts.push([&text[..], &[0; TEXT_SLACK]].concat());
                    let text = Bytes::new(&self.texts[self.texts.len() - 1][..text.len()]);
                    let texts = [text; 1 + TEXT_SLACK / size_of::<Bytes>()];
                    let value = self.kernels.calculate(&mut self.results, column, texts.as_ptr(), 1)?;
                    unsafe { from_raw_parts(value, width) }.repeat(ROWS)
                }
            };
        }
        Ok(ColumnBatch { values: self.values[column].as_ptr(), valid: if value.is_some() { null() } else { NONE_VALID.as_ptr() } })
    }
}

impl Sink for WithFile<'_, '_> {
    fn start_file(&mut self, file: usize) {
        if file != self.of_file.file {
            self.of_file.file = file;
            self.of_file.values.clear();
            self.of_file.results.clear();
            self.of_file.texts.clear();
        }
    }

    fn start_morsel(&mut self, number: usize) {
        self.sink.start_morsel(number);
    }

    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        unsafe { self.sink.batch(&mut FileBatch { of_file: &mut self.of_file, columns }, rows) }
    }

    fn ends_at_errors(&self) -> bool {
        self.sink.ends_at_errors()
    }

    fn fail(&mut self, error: Error) -> Result<()> {
        self.sink.fail(error)
    }

    fn end_morsel(&mut self) {
        self.sink.end_morsel();
    }
}

/// A batch of a file, together with these columns.
struct FileBatch<'b, 'a> {
    of_file: &'b mut OfFile<'a>,
    columns: &'b mut dyn Columns,
}

impl Columns for FileBatch<'_, '_> {
    fn all(&mut self, column: usize) -> Result<ColumnBatch> {
        if self.of_file.has(column) { self.of_file.read(column, |places| self.columns.places(None, places)) } else { self.columns.all(column) }
    }

    fn can_read_all(&mut self) -> bool {
        self.columns.can_read_all()
    }

    fn some(&mut self, column: usize, rows: &[u32], are_last: bool) -> Result<Option<ColumnBatch>> {
        if self.of_file.has(column) { self.of_file.read(column, |places| self.columns.places(Some(rows), places)).map(Some) } else { self.columns.some(column, rows, are_last) }
    }

    fn has_list_values(&self, column: usize) -> bool {
        !self.of_file.has(column) && self.columns.has_list_values(column)
    }

    fn list_values(&mut self, column: usize, rows: Option<&mut [u32]>) -> Result<ListValues> {
        self.columns.list_values(column, rows)
    }

    fn beside(&mut self, lists: usize, places: usize) -> Result<Option<ColumnBatch>> {
        // The places can come from the name of a folder, and nobody below this knows them.
        if self.of_file.has(lists) || self.of_file.has(places) { Ok(None) } else { self.columns.beside(lists, places) }
    }

    fn has_items(&self, column: usize) -> bool {
        !self.of_file.has(column) && self.columns.has_items(column)
    }

    fn items(&mut self, column: usize, places: &[Vec<i64>], rows: Option<&[u32]>) -> Result<Vec<ColumnBatch>> {
        self.columns.items(column, places, rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn types(files: &[&str]) -> Vec<(String, Type)> {
        Folders::of(files.iter().copied()).all.iter().map(|folder| (folder.name.clone(), folder.ty())).collect()
    }

    /// The same as in DuckDB, apart from the order.
    #[test]
    fn folders() {
        let number = |name: &str| (name.to_string(), Type::Int64);
        let text = |name: &str| (name.to_string(), Type::Text);
        assert_eq!(types(&["a/year=2023/month=1/x.parquet", "a/year=2024/month=12/y.parquet"]), [number("year"), number("month")]);
        assert_eq!(types(&["a/b=1/a=2/x", "a/a=3/b=4/x"]), [number("b"), number("a")]);
        assert_eq!(types(&["month=1/x", "month=02/x"]), [text("month")]);
        assert_eq!(types(&["k=1/x", "k=a/x"]), [text("k")]);
        assert_eq!(types(&["k=1/x", "j=1/x"]), []);
        assert_eq!(types(&["k=1/x", "x"]), []);
        assert_eq!(types(&["k=1/K=2/x"]), [number("k")]);
        assert_eq!(types(&["k=1.5/x"]), [text("k")]);
        assert_eq!(types(&["k=/x", "k=1/x"]), [text("k")]);
        assert_eq!(types(&["k=__HIVE_DEFAULT_PARTITION__/x", "k=-1/x"]), [number("k")]);
        assert_eq!(types(&["k=__HIVE_DEFAULT_PARTITION__/x"]), [text("k")]);
        assert_eq!(types(&["k=9223372036854775808/x"]), [text("k")]);
        assert_eq!(types(&["day=2024-02-29/x"]), [("day".into(), Type::Date)]);
        assert_eq!(types(&["day=2024-02-30/x"]), [text("day")]);
        assert_eq!(types(&["day=2024-02-29/x", "day=5/x"]), [text("day")]);
        assert_eq!(types(&["s=a=b/x", "=5/x", "k=1", "s3://b/y"]), []);
        assert_eq!(types(&["s3://bucket/a%20b=1/x"]), [number("a%20b")]);
        let folders = Folders::of(["s=S%C3%A3o%20Paulo%2f/n=5/x", "n=6/s=%/x"].into_iter());
        assert_eq!(folders.values("a/n=7/s=%C3%BC%2F%GG%/x"), [Some(Value::Text("ü/%GG%".into())), Some(Value::Number(7))]);
        assert_eq!(folders.values("a/n=7/s=__HIVE_DEFAULT_PARTITION__/x"), [None, Some(Value::Number(7))]);
        assert_eq!(folders.values("a/n=7/s=/x"), [Some(Value::Text(vec![])), Some(Value::Number(7))]);
    }
}
