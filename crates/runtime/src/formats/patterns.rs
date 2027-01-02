//! A format can say itself which texts [match a pattern](ReadBatch::matching). Here, one does that in place of Parquet, always or only for some batches, and queries have to return the same.

use super::tests::rows_of;
use crate::{Engine, Filtering, Options};
use extension::{
    BoxFuture, Bytes, ColumnBatch, FileFormat, GivenOption, Hints, ListValues, Memory, Names, NeededFiles, NewTable, NumberDictionary, OpenFile, Opener, Part, PassOn, Pieces, Preparing, ROWS_PER_STEP, ReadBatch, ReadWith, Reader, Reading, Result, Schema,
    Storage, Table, TextPattern, TextValues, Texts, Thread, Unread, Values, WrongOption,
};
use parquet::ParquetFormat;
use std::{
    ops::Range,
    ptr::null,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};

/// When it says which rows match.
#[derive(Clone, Copy, Debug, PartialEq)]
enum When {
    Always,
    Never,
    /// For every second batch.
    Sometimes,
    /// Only if some rows were left out before.
    SomeRows,
}

/// How often it was asked, and answered for all rows of a batch, answered for some of them, or didn't answer. Then, how often it had to read a column with a pattern in all rows.
type Asked = Arc<[AtomicUsize; 4]>;

/// Parquet's format, and everything that it makes.
struct Answering<T> {
    of: T,
    when: When,
    asked: Asked,
}

impl<T> Answering<T> {
    fn with<U>(&self, of: U) -> Answering<U> {
        Answering { of, when: self.when, asked: self.asked.clone() }
    }
}

impl FileFormat for Answering<ParquetFormat> {
    fn names(&self) -> &'static Names {
        &Names { name: "answering", endings: &["answering"], can_be_compressed: false, functions: &["read_answering"], options: &[] }
    }

    fn recognizes(&self, _: &[u8]) -> bool {
        false
    }

    fn check(&self, _: &[GivenOption]) -> std::result::Result<(), WrongOption> {
        Ok(())
    }

    fn opener(&self, table: &NewTable) -> Arc<dyn Opener> {
        Arc::new(self.with(self.of.opener(table)))
    }
}

impl Opener for Answering<Arc<dyn Opener>> {
    fn open(self: Arc<Self>, file: Arc<dyn Storage>) -> BoxFuture<Result<OpenFile>> {
        self.of.clone().open(file)
    }

    fn knows_columns(&self) -> bool {
        self.of.knows_columns()
    }

    fn table(self: Arc<Self>, files: Vec<OpenFile>, _: Option<Arc<dyn Table>>) -> BoxFuture<Result<Arc<dyn Table>>> {
        Box::pin(async move { Ok(Arc::new(self.with(self.of.clone().table(files, None).await?)) as _) })
    }
}

impl Table for Answering<Arc<dyn Table>> {
    fn schema(&self) -> Schema {
        self.of.schema()
    }

    fn pieces(&self) -> Option<&dyn Pieces> {
        self.of.pieces()
    }

    fn prepare<'s>(self: Arc<Self>, hints: &'s Hints, memory: &'s dyn Memory) -> Preparing<'s> {
        self.of.clone().prepare(hints, memory)
    }

    fn held(&self) -> usize {
        self.of.held()
    }

    fn read<'s>(self: Arc<Self>, needed: NeededFiles, with: ReadWith<'s>) -> Reading<'s> {
        let reading = self.of.clone().read(needed, with);
        Reading { reader: Box::new(self.with(reading.reader)), ..reading }
    }
}

impl<'s> Reader for Answering<Box<dyn Reader + 's>> {
    fn run(&self, part: Part, thread: Thread, to: &mut dyn PassOn) -> Result<()> {
        let patterns = thread.columns.iter().map(|column| column.needs.patterns.clone()).collect();
        self.of.run(part, thread, &mut Batches { to, patterns, when: self.when, asked: &self.asked, number: 0 })
    }

    fn feeders(&self) -> usize {
        self.of.feeders()
    }

    fn finish(&self, fetched: usize) {
        self.of.finish(fetched);
    }
}

struct Batches<'t> {
    to: &'t mut dyn PassOn,
    /// For each column.
    patterns: Vec<Vec<TextPattern>>,
    when: When,
    asked: &'t Asked,
    number: usize,
}

impl PassOn for Batches<'_> {
    fn start_file(&mut self, file: usize) {
        self.to.start_file(file);
    }

    fn start_morsel(&mut self, number: usize) {
        self.to.start_morsel(number);
    }

    fn skip_rows(&mut self, rows: usize) {
        self.to.skip_rows(rows);
    }

    fn end_morsel(&mut self) {
        self.to.end_morsel();
    }

    fn end_dictionaries(&mut self) -> Result<()> {
        self.to.end_dictionaries()
    }

    unsafe fn batch(&mut self, columns: &mut dyn ReadBatch, rows: Range<usize>) -> Result<()> {
        self.number += 1;
        let mut batch = OneBatch { of: columns, read: vec![None; self.patterns.len()], count: rows.len(), patterns: &self.patterns, when: self.when, asked: self.asked, number: self.number, kept: vec![] };
        // Everything is what Parquet's reader returns, or stays in the batch.
        unsafe { self.to.batch(&mut batch, rows) }
    }

    fn ends_at_errors(&self) -> bool {
        self.to.ends_at_errors()
    }

    fn fail(&mut self, error: extension::Error) -> Result<()> {
        self.to.fail(error)
    }
}

struct OneBatch<'b> {
    of: &'b mut dyn ReadBatch,
    /// What was read of each column for an answer. Nobody can read that a second time, so it's also what others get.
    read: Vec<Option<Values>>,
    count: usize,
    patterns: &'b [Vec<TextPattern>],
    when: When,
    asked: &'b Asked,
    number: usize,
    /// The answers, and which rows aren't null.
    kept: Vec<(Vec<i32>, Vec<u64>)>,
}

impl ReadBatch for OneBatch<'_> {
    fn matching(&mut self, column: usize, pattern: usize, rows: Option<&[u32]>) -> Result<Option<ColumnBatch>> {
        let answers = match self.when {
            When::Always => true,
            When::Never => false,
            When::Sometimes => self.number.is_multiple_of(2),
            When::SomeRows => rows.is_some(),
        };
        self.asked[if answers { rows.is_some() as usize } else { 2 }].fetch_add(1, Relaxed);
        if !answers {
            return Ok(None);
        }
        let values = match self.read[column] {
            Some(values) => values,
            None => *self.read[column].insert(self.of.read(column, None)?.expect("all rows can be read")),
        };
        // Parquet's reader says that all of this can be read.
        let is_valid = |valid: *const u8, row: usize| valid.is_null() || unsafe { *valid.add(row / 8) } >> (row % 8) & 1 == 1;
        let (valid, mut number) = (match values { Values::Rows(ColumnBatch { valid, .. }) | Values::Texts(Texts { valid, .. }) => valid }, 0);
        let texts: Vec<Option<Vec<u8>>> = (0..self.count).map(|row| is_valid(valid, row).then(|| unsafe {
            number += 1;
            let text = match values {
                Values::Rows(ColumnBatch { values, .. }) => values.cast::<Bytes>().add(row).read_unaligned(),
                Values::Texts(Texts { values: TextValues::Texts(texts), .. }) => *texts.add(number - 1),
                Values::Texts(Texts { values: TextValues::Codes(codes, dictionary), .. }) => *dictionary.entries.add(*codes.add(number - 1) as usize),
            };
            text.bytes().to_vec()
        })).collect();

        let wanted: Vec<usize> = rows.map_or((0..self.count).collect(), |rows| rows.iter().map(|row| *row as usize).collect());
        // Whoever forgets to look at the nulls gets something wrong.
        let mut matches: Vec<i32> = wanted.iter().map(|row| texts[*row].as_ref().is_none_or(|text| self.patterns[column][pattern].matches(text)) as i32).collect();
        matches.resize(wanted.len().next_multiple_of(ROWS_PER_STEP), 1);
        let bits = wanted.chunks(64).map(|rows| rows.iter().rev().fold(0, |bits, row| bits << 1 | texts[*row].is_some() as u64)).collect();
        self.kept.push((matches, bits));
        let (matches, bits) = self.kept.last().expect("it was just added");
        Ok(Some(ColumnBatch { values: matches.as_ptr().cast(), valid: if valid.is_null() { null() } else { bits.as_ptr().cast() } }))
    }

    fn read(&mut self, column: usize, rows: Option<&[u32]>) -> Result<Option<Values>> {
        match self.read[column] {
            // Then somebody asks for all of them.
            Some(_) if rows.is_some() => Ok(None),
            Some(values) => Ok(Some(values)),
            None => {
                self.asked[3].fetch_add((rows.is_none() && !self.patterns[column].is_empty()) as usize, Relaxed);
                self.of.read(column, rows)
            }
        }
    }

    fn dictionary(&mut self, column: usize) -> Result<Option<NumberDictionary>> {
        self.of.dictionary(column)
    }

    fn read_as(&mut self, column: usize, rows: Option<&[u32]>, numbers: Option<&[u32]>) -> Result<ColumnBatch> {
        self.of.read_as(column, rows, numbers)
    }

    fn unread(&mut self, column: usize, rows: Option<&[u32]>) -> Result<Option<ColumnBatch>> {
        self.of.unread(column, rows)
    }

    fn text_of(&self, unread: Unread) -> Result<&[u8]> {
        self.of.text_of(unread)
    }

    fn can_read_all(&mut self) -> bool {
        self.of.can_read_all()
    }

    fn places(&mut self, rows: Option<&[u32]>, places: &mut Vec<i64>) {
        self.of.places(rows, places);
    }

    fn answers(&self, column: usize) -> bool {
        self.of.answers(column)
    }

    fn answer(&mut self, column: usize, output: usize, rows: Option<&[u32]>, are_last: bool) -> Result<ColumnBatch> {
        self.of.answer(column, output, rows, are_last)
    }

    fn has_list_values(&self, column: usize) -> bool {
        self.of.has_list_values(column)
    }

    fn list_values(&mut self, column: usize, rows: Option<&mut [u32]>) -> Result<ListValues> {
        self.of.list_values(column, rows)
    }

    fn has_items(&self, column: usize) -> bool {
        self.of.has_items(column)
    }

    fn items(&mut self, column: usize, places: &[Vec<i64>], rows: Option<&[u32]>) -> Result<Vec<ColumnBatch>> {
        self.of.items(column, places, rows)
    }
}

/// Random queries about the columns `t`, where nearly all texts are different, and `u`, where only a few are. Both have nulls.
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        random::next(&mut self.0) as usize % n
    }

    fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.below(of.len())]
    }

    fn like(&mut self) -> String {
        let column = self.pick(&["t", "t", "u"]);
        let pattern = |random: &mut Random| random.pick(&["%7%", "%shop%", "https%", "%9", "%a%1%", "%", "%nobody%", "%1%2", "%é%", "h%s%/%5", "%red%", "%shop/red-1%"]).to_string();
        let (first, second) = (pattern(self), pattern(self));
        match self.below(6) {
            0 | 1 => format!("{column} LIKE '{first}'"),
            2 | 3 => format!("{column} NOT LIKE '{first}'"),
            4 => format!("{column} LIKE ANY ('{first}', '{second}')"),
            _ => format!("({column} LIKE '{first}' OR {column} LIKE '{second}')"),
        }
    }

    fn condition(&mut self, depth: usize) -> String {
        if depth == 0 || self.below(4) == 0 {
            let other = self.pick(&["id % 5 = 1", "length(t) % 3 = 1", "u IS NULL", "t IS NOT NULL", "k > 300", "upper(u) > 'GREEN'"]);
            return if self.below(4) == 0 { other.to_string() } else { self.like() };
        }
        let [first, second, third] = [(); 3].map(|()| self.condition(depth - 1));
        match self.below(5) {
            0 | 1 => format!("({first} AND {second})"),
            2 => format!("({first} OR {second})"),
            3 => format!("NOT ({first} AND {second})"),
            _ => format!("CASE WHEN {first} THEN {second} ELSE {third} END"),
        }
    }

    fn query(&mut self) -> String {
        let from = match self.below(6) {
            // Which rows are needed is known before any of them is filtered.
            0 | 1 => "(SELECT * FROM {t} QUALIFY row_number() OVER (PARTITION BY k ORDER BY id DESC) = 1) AS w",
            2 => "{t} JOIN (SELECT DISTINCT k AS other FROM {t} WHERE id % 90 = 3) AS o ON k = other",
            _ => "{t}",
        };
        let (condition, like) = (self.condition(2), self.like());
        let columns = match self.below(7) {
            0 => "id, t, u".to_string(),
            1 => "id, upper(t), length(u)".to_string(),
            2 => format!("id, {like}"),
            3 => format!("id, CASE WHEN {like} THEN t ELSE u END"),
            4 => format!("count(*), sum(id), max(t), count(*) FILTER (WHERE {like})"),
            5 => return format!("SELECT {like}, count(*), min(u) FROM {from} WHERE {condition} GROUP BY ALL ORDER BY ALL"),
            _ => "id".to_string(),
        };
        format!("SELECT {columns} FROM {from} WHERE {condition} ORDER BY ALL{}", self.pick(&["", "", " LIMIT 20"]))
    }
}

fn with_format(options: Options, when: When) -> (Asked, Engine) {
    let asked = Asked::default();
    let engine = Engine::new(options).with_format(ParquetFormat::default());
    (asked.clone(), engine.with_format(Answering { of: ParquetFormat::default(), when, asked }))
}

/// If a text is needed for a pattern and for the result, but another filter has already left out most rows, nobody reads it in all of them. That's not possible if a filter needs it again.
#[test]
fn only_rows_that_are_left() {
    let path = std::env::temp_dir().join(format!("rows-left-{}.parquet", std::process::id()));
    let (asked, engine) = with_format(Options { threads: 1, filtering: Filtering::First, ..Options::default() }, When::Never);
    engine.query(&format!("COPY (SELECT i AS id, 'https://shop/' || (i * 31) % 9001 AS t FROM range(8000) AS r(i)) TO '{}'", path.display())).unwrap();
    let whole = |sql: &str| {
        let [own, expected] = ["read_answering", "read_parquet"].map(|function| rows_of(&engine, &sql.replace("{t}", &format!("{function}('{}')", path.display()))));
        assert!(own == expected && !own.is_empty(), "{sql}: {own:?} instead of {expected:?}");
        asked[3].swap(0, Relaxed)
    };
    assert_eq!(whole("SELECT id, t FROM {t} WHERE id % 50 = 7 AND t LIKE '%7%'"), 0);
    assert_eq!(whole("SELECT min(t), count(*) FROM {t} WHERE id % 50 = 7 AND t LIKE '%7%'"), 0);
    assert_eq!(whole("SELECT id, upper(t), t FROM {t} WHERE id % 50 = 7 AND t NOT LIKE '%7%' AND t NOT LIKE '%9%'"), 0);
    // The first filter needs all of them.
    assert!(whole("SELECT id, t FROM {t} WHERE t LIKE '%7%'") > 0);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_format_that_answers_patterns() {
    let path = std::env::temp_dir().join(format!("patterns-{}.parquet", std::process::id()));
    let rows = "SELECT i AS id, (i * 7919) % 700 AS k, CASE WHEN i % 9 > 0 THEN 'https://shop/' || ['red', 'green', 'né'][1 + i % 3] || '-' || (i * 31) % 90001 END AS t, \
        CASE WHEN i % 7 > 0 THEN ['red', 'green', 'blue', 'a shop'][1 + i % 4] || ' ' || i % 13 END AS u FROM range(20000) AS r(i)";
    Engine::new(Options::default()).query(&format!("COPY ({rows}) TO '{}' (ROW_GROUP_SIZE 7000)", path.display())).unwrap();
    let engines: Vec<(When, Filtering, Asked, Engine)> = [
        (When::Always, Filtering::Adaptive),
        (When::Always, Filtering::AnyOrder),
        (When::Always, Filtering::Together),
        (When::Never, Filtering::Adaptive),
        (When::Sometimes, Filtering::AnyOrder),
        (When::SomeRows, Filtering::First),
    ]
    .map(|(when, filtering)| {
        let (asked, engine) = with_format(Options { threads: 2, filtering, ..Options::default() }, when);
        (when, filtering, asked, engine)
    })
    .into();
    let mut found = 0;
    for seed in random::seeds("PATTERN_SEED", "PATTERNS", 150) {
        let query = Random(seed).query();
        let sql = |function: &str| query.replace("{t}", &format!("{function}('{}')", path.display()));
        let expected = rows_of(&engines[0].3, &sql("read_parquet"));
        found += !expected.is_empty() as usize;
        for (when, filtering, _, engine) in &engines {
            let own = rows_of(engine, &sql("read_answering"));
            let differs = own.iter().zip(&expected).position(|(own, expected)| own != expected).unwrap_or(own.len().min(expected.len()));
            assert!(own == expected, "{}PATTERN_SEED={seed}, {when:?}, {filtering:?}: {query}: {} rows instead of {}, and row {differs} is {:?} instead of {:?}", random::repeat(), own.len(), expected.len(), own.get(differs), expected.get(differs));
        }
    }
    let asked = |when: When| engines.iter().filter(|(of, ..)| *of == when).fold([0; 3], |sum, (_, _, asked, _)| [0, 1, 2].map(|i| sum[i] + asked[i].load(Relaxed)));
    println!("{found} queries with a result, {:?}", [When::Always, When::Never, When::Sometimes, When::SomeRows].map(|when| (when, asked(when))));
    let is_there = |when: When| asked(when).map(|count| count > 0);
    assert_eq!(is_there(When::Always), [true, true, false]);
    assert_eq!(is_there(When::Never), [false, false, true]);
    assert_eq!(is_there(When::Sometimes), [true, true, true]);
    assert_eq!(is_there(When::SomeRows), [false, true, true]);
    std::fs::remove_file(path).unwrap();
}
