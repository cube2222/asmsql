//! What the engine gets from a table of the format, one step after the other: what's known about its pieces, which rows of them come, and what stays in memory.

#[allow(dead_code)]
mod common;
#[path = "../src/flat.rs"]
#[allow(dead_code)]
mod flat;
#[path = "broken/handmade.rs"]
#[allow(dead_code)]
mod handmade;
#[path = "broken/model.rs"]
#[allow(dead_code)]
mod model;

use common::{InMemory, Limited, block_on, file, in_rows, printed};
use extension::{
    BufferPool, ColumnBatch, Comparison, Condition, Error, FileFormat, Helping, Hints, NeededFiles, Needs, NewTable, NumberDictionary, Own, Part, PassOn, Progress, ReadBatch, ReadMemory, ReadWith, Reading, Result, Start, Table, TextCondition, TextRange, Thread,
    Type, Values, Wanted, WantedColumn, Zone,
};
use futures_util::StreamExt;
use std::{
    collections::BTreeSet,
    future::ready,
    ops::Range,
    ptr::null,
    sync::{Arc, atomic::Ordering::Relaxed},
};
use vortex::{Batches, Scan, SharedPieces, VortexFormat};

/// Everything is needed.
struct All;

impl Progress for All {
    fn is_stopped(&self) -> bool {
        false
    }

    fn stopped(&self) -> extension::BoxFuture<()> {
        Box::pin(std::future::pending())
    }

    fn needs(&self, _: usize) -> bool {
        true
    }

    fn is_needed(&self, _: &[Start]) -> bool {
        true
    }

    fn tighten(&self, _: usize, _: extension::Bound) {}

    fn fail_at(&self, _: usize, error: Error) {
        panic!("{error}")
    }

    fn note(&self, _: &dyn Fn() -> String) {}
}

struct Nobody;

impl Helping for Nobody {
    fn count(&self) -> usize {
        0
    }

    fn give(&self, _: Part) {
        unreachable!("nobody helps")
    }
}

/// Remembers which rows came, by the numbers of their morsels, and their values.
struct Remembers {
    types: Vec<Type>,
    morsel: usize,
    rows: Vec<(usize, Range<usize>)>,
    values: Vec<Vec<String>>,
    /// Only the values of every so many rows are read.
    every: usize,
    /// How many batches had codes.
    with_codes: usize,
    /// Whether numbers are read by code, if they have a dictionary. Then their codes wait for the end of the part, with `None` for nulls, because their entries have to stay until then.
    by_code: bool,
    waiting: Vec<(usize, NumberDictionary, Vec<Option<usize>>)>,
    dictionaries: BTreeSet<u64>,
}

impl Default for Remembers {
    fn default() -> Self {
        Remembers { types: vec![], morsel: 0, rows: vec![], values: vec![], every: 1, with_codes: 0, by_code: false, waiting: vec![], dictionaries: BTreeSet::new() }
    }
}

impl PassOn for Remembers {
    fn start_file(&mut self, _: usize) {}

    fn start_morsel(&mut self, number: usize) {
        self.morsel = number;
    }

    fn end_morsel(&mut self) {}

    fn end_dictionaries(&mut self) -> Result<()> {
        for (number, dictionary, codes) in self.waiting.drain(..) {
            let entries = ColumnBatch { values: dictionary.entries, valid: null() };
            self.values[number].extend(codes.iter().map(|code| code.map_or("NULL".into(), |code| printed(entries, code, self.types[number]))));
        }
        Ok(())
    }

    unsafe fn batch(&mut self, columns: &mut dyn ReadBatch, rows: Range<usize>) -> Result<()> {
        let some: Vec<u32> = (0..rows.len() as u32).step_by(self.every).collect();
        for (number, ty) in self.types.clone().iter().enumerate() {
            if self.by_code
                && let Some(dictionary) = columns.dictionary(number)?
            {
                let only = (self.every > 1).then_some(&some[..]);
                let codes = columns.read_as(number, only, None)?;
                let codes: Vec<String> = (0..some.len()).map(|i| printed(codes, i, Type::Int32)).collect();
                let codes: Vec<Option<usize>> = codes.iter().map(|code| (code != "NULL").then(|| code.parse().unwrap())).collect();
                let numbers: Vec<u32> = (0..dictionary.codes as u32).map(|code| 3 * code + 1).collect();
                let others = ColumnBatch { valid: null(), ..columns.read_as(number, only, Some(&numbers))? };
                codes.iter().enumerate().for_each(|(i, code)| assert_eq!(printed(others, i, Type::Int32), code.map_or(0, |code| 3 * code + 1).to_string()));
                self.dictionaries.insert(dictionary.number);
                self.waiting.push((number, dictionary, codes));
                continue;
            }
            let few = if self.every > 1 { columns.read(number, Some(&some))? } else { None };
            let are_all = few.is_none();
            let values = if let Some(values) = few { values } else { columns.read(number, None)?.unwrap() };
            self.with_codes += matches!(values, Values::Texts(_)) as usize;
            let values = in_rows(values, if are_all { rows.len() } else { some.len() });
            self.values[number].extend(some.iter().enumerate().map(|(i, row)| printed(values.batch, if are_all { *row as usize } else { i }, *ty)));
        }
        match self.rows.last_mut() {
            Some((morsel, last)) if *morsel == self.morsel && last.end == rows.start => last.end = rows.end,
            _ => self.rows.push((self.morsel, rows)),
        }
        Ok(())
    }

    fn ends_at_errors(&self) -> bool {
        false
    }

    fn fail(&mut self, error: Error) -> Result<()> {
        Err(error)
    }
}

fn open(name: &str, rows_of_piece: usize) -> Arc<dyn Table> {
    open_bytes(file(name), rows_of_piece)
}

fn open_bytes(bytes: Vec<u8>, rows_of_piece: usize) -> Arc<dyn Table> {
    let format = VortexFormat { rows_of_piece };
    let opener = format.opener(&NewTable { path: "x.vortex".into(), options: &[], by_name: false, zone: Zone::utc(), types: runtime::SQL_TYPES });
    let opened = block_on(opener.clone().open(Arc::new(InMemory(Arc::new(bytes))))).unwrap();
    block_on(opener.table(vec![opened], None)).unwrap()
}

/// Reads some pieces of a table, and returns which rows came, and their values.
fn read(table: &Arc<dyn Table>, columns: &[usize], hints: Hints, pieces: Vec<usize>, memory: &Limited) -> (Vec<(usize, Range<usize>)>, Vec<Vec<String>>) {
    let Remembers { rows, values, .. } = read_as(Remembers::default(), table, columns, hints, pieces, memory);
    (rows, values)
}

/// The same with other settings.
fn read_as(settings: Remembers, table: &Arc<dyn Table>, columns: &[usize], hints: Hints, pieces: Vec<usize>, memory: &Limited) -> Remembers {
    let types: Vec<Type> = columns.iter().map(|column| table.schema().facts.columns[*column].ty).collect();
    let wanted = Wanted { columns: columns.iter().zip(&types).map(|(number, ty)| WantedColumn { number: *number, ty: *ty, needs: Needs::ALL }).collect(), hints };
    let progress: Arc<dyn Progress> = Arc::new(All);
    let with = ReadWith { wanted: &wanted, chosen: None, finds_places: false, is_sample: false, is_alone: true, threads: 1, most: 1 << 30, first: 0, memory, buffers: &Arc::new(BufferPool::default()), progress: &progress };
    let needed = NeededFiles { files: vec![true], pieces, best: None, is_remote: false };
    let Reading { parts, reader, .. } = table.clone().read(needed, with);
    let pool = Arc::new(BufferPool::default());
    let mut to = Remembers { types, values: vec![vec![]; columns.len()], ..settings };
    let (mut own, of_thread, mut used) = (Own::default(), ReadMemory::new(memory), vec![]);
    block_on(parts.for_each(|part| {
        let (mut part, fetch) = part.unwrap();
        part.data = Some(block_on(fetch.run(pool.clone(), None)).unwrap());
        reader.run(part, Thread { columns: &wanted.columns, own: &mut own, memory: &of_thread, helping: &Nobody }, &mut to).unwrap();
        // Nothing may refer to the bytes of a part once it's done. The next one would read the same ones to the same place, and hide that.
        loop {
            let mut buffer = pool.take(0);
            if buffer.capacity() == 0 {
                break;
            }
            buffer.resize(buffer.capacity(), 0);
            buffer.fill(0xee);
            used.push(buffer);
        }
        ready(())
    }));
    to
}

#[test]
fn only_zones_with_a_match() {
    let memory = Limited::new(100 << 20);
    let is_one = |column: usize| Hints { conditions: vec![Condition { column, op: Comparison::Eq, constant: 1 }], ..Hints::default() };
    for rows_of_piece in [65_536, 8192, 960] {
        let table = open("many_rows", rows_of_piece);
        let column = |name: &str| table.schema().names.iter().position(|other| other == name).unwrap();
        let (id, zone, text) = (column("id"), column("zone"), column("text"));
        let pieces = table.pieces().unwrap();
        assert_eq!(pieces.pieces().iter().map(|piece| piece.rows).sum::<usize>(), 17_000);
        let known = |piece: usize| pieces.statistics(piece, zone);
        // Only what's true for the whole file, until somebody wants to know more.
        assert_eq!((known(0).min, known(0).max, known(0).are_exact), (Some(0), Some(2), rows_of_piece > 17_000));
        assert_eq!(table.held(), 0);
        block_on(table.clone().prepare(&is_one(zone), &memory)).unwrap();
        assert!(table.held() > 0 && memory.used.load(Relaxed) == table.held());
        // It's there already, so this doesn't take more.
        block_on(table.clone().prepare(&is_one(zone), &memory)).unwrap();
        assert_eq!(memory.used.load(Relaxed), table.held());
        if rows_of_piece == 8192 {
            assert_eq!([0, 1, 2].map(known).map(|known| (known.min, known.max, known.are_exact)), [0, 1, 2].map(|zone| (Some(zone), Some(zone), true)));
        }

        let all: Vec<usize> = (0..pieces.pieces().len()).collect();
        let (everything, values) = read(&table, &[id, text], Hints::default(), all.clone(), &memory);
        assert_eq!(everything.iter().map(|(_, rows)| rows.len()).sum::<usize>(), 17_000);
        let (rows, found) = read(&table, &[id, text], is_one(zone), all, &memory);
        let of_file: Vec<Range<usize>> = rows.iter().map(|(piece, rows)| piece * rows_of_piece + rows.start..piece * rows_of_piece + rows.end).collect();
        assert_eq!((of_file[0].start, of_file.last().unwrap().end, of_file.iter().map(|rows| rows.len()).sum::<usize>()), (8192, 16_384, 8192), "only the second zone comes");
        for (found, values) in found.iter().zip(&values) {
            assert_eq!(found[..], values[8192..16_384]);
        }
        assert_eq!(memory.used.swap(0, Relaxed), table.held(), "everything else is given back");
    }
}

/// Dictionaries stay when the bytes of a part are gone, also with texts that were right in the file.
#[test]
fn parts_share_dictionaries() {
    for name in ["many_rows", "texts", "small_texts.0_36", "small_texts.0_54", "duckdb"] {
        let memory = Limited::new(100 << 20);
        let table = open(name, 64);
        let columns: Vec<usize> = (0..table.schema().facts.columns.len()).collect();
        let all: Vec<usize> = (0..table.pieces().unwrap().pieces().len()).collect();
        assert!(all.len() > 1, "{name}");
        let (_, values) = read(&table, &columns, Hints::default(), all, &memory);
        let (_, whole) = read(&open(name, 65_536), &columns, Hints::default(), vec![0], &memory);
        for (column, (found, expected)) in values.iter().zip(&whole).enumerate() {
            assert_eq!(found, expected, "{name}, column {column}");
        }
        assert_eq!(memory.used.load(Relaxed), 0);
    }
}

/// If only a few rows are needed, their entries are decoded one by one. Once that were many, all others are decoded as well.
#[test]
fn few_rows_of_a_shared_dictionary() {
    let memory = Limited::new(1 << 20);
    let (_, all) = read(&open("many_texts", 65_536), &[0], Hints::default(), vec![0], &memory);
    for (every, are_single) in [(200, true), (20, false)] {
        let Remembers { values: few, with_codes, .. } = read_as(Remembers { every, ..Remembers::default() }, &open("many_texts", 500), &[0], Hints::default(), (0..8).collect(), &memory);
        // 8 pieces have 500 rows each.
        let expected: Vec<String> = all[0].chunks(500).flat_map(|piece| piece.iter().step_by(every).cloned()).collect();
        assert_eq!(few[0], expected);
        assert_eq!((with_codes == 0, with_codes < 8), (are_single, true), "{with_codes} batches with codes");
        assert_eq!(memory.used.load(Relaxed), 0);
    }
}

/// The engine can get the entries of a dictionary once, and then a number of its own for each row. They stay there until the end of a part, and the next part has the same ones.
#[test]
fn numbers_in_place_of_entries() {
    let memory = Limited::new(1 << 20);
    for every in [1, 7] {
        let table = open("many_texts", 500);
        let read = |by_code: bool| read_as(Remembers { every, by_code, ..Remembers::default() }, &table, &[1, 2], Hints::default(), (0..8).collect(), &memory);
        let (by_value, by_code) = (read(false), read(true));
        assert_eq!((by_code.dictionaries.len(), by_value.dictionaries.len()), (2, 0), "all parts share the dictionary of each column");
        assert_eq!(by_code.values, by_value.values, "one of {every} rows");
        assert!(by_value.values.iter().all(|values| values.iter().any(|value| value == "NULL") && values.len() > 500));
        assert_eq!(memory.used.load(Relaxed), 0);
    }
}

/// If each piece has a dictionary of its own, all of them stay until the end of the part. Batches with rows of several pieces don't have one.
#[test]
fn pieces_with_dictionaries_of_their_own() {
    let memory = Limited::new(1 << 20);
    for (rows, dictionaries) in [(700, 0), (5000, 5)] {
        let table = open_bytes(handmade::pieces_of_numbers(5, rows), 65_536);
        let found = read_as(Remembers { by_code: true, ..Remembers::default() }, &table, &[0], Hints::default(), vec![0], &memory);
        let (mut expected, mut values): (Vec<String>, _) = ((0..5 * rows).map(|row| (100 * (row / rows) + row % rows % 3).to_string()).collect(), found.values[0].clone());
        // Those with codes only come at the end of the part.
        expected.sort_unstable();
        values.sort_unstable();
        assert!(values == expected && found.dictionaries.len() == dictionaries, "{rows} rows, {} dictionaries", found.dictionaries.len());
    }
}

/// Only the last few pieces of a column are kept for other parts. But whoever has the dictionary of an older one doesn't lose it.
#[test]
fn others_forget_a_dictionary() {
    let file = InMemory::open(handmade::pieces_of_numbers(12, 5000)).unwrap();
    let (memory, shared, columns) = (Limited::new(1 << 20), SharedPieces::default(), [(0, Type::Int64)]);
    let fetched = block_on(file.read(&[0], 0..file.rows())).unwrap();
    // Each part has halves of two pieces.
    let parts: Vec<Range<usize>> = (0..11).map(|part| 5000 * part + 2500..5000 * part + 7500).collect();
    let scans: Vec<Scan> = parts.iter().map(|rows| file.scan(&fetched, &memory).sharing(&shared, rows.clone())).collect();
    let mut first = scans[0].batches(&columns, parts[0].clone());
    let dictionary = first.next().unwrap().dictionary(0).unwrap().expect("these rows are in a single piece");
    let read_all = |batches: &mut Batches| {
        while let Some(mut batch) = batches.next() {
            batch.read(0, None).unwrap();
        }
    };
    read_all(&mut first);
    scans.iter().zip(&parts).skip(1).for_each(|(scan, rows)| read_all(&mut scan.batches(&columns, rows.clone())));
    let entries = unsafe { std::slice::from_raw_parts(dictionary.entries.cast::<i64>(), dictionary.count) };
    assert_eq!(entries, [0, 1, 2]);
}

/// The same if the entries aren't compressed, and only a part of a piece. They would be right in the bytes of the first part that needs them.
#[test]
fn parts_share_plain_texts() {
    let memory = Limited::new(1 << 20);
    let (_, values) = read(&open_bytes(handmade::plain_texts(200), 64), &[0], Hints::default(), vec![0, 1, 2, 3], &memory);
    let expected: Vec<&str> = handmade::PLAIN.into_iter().cycle().take(200).collect();
    assert_eq!(values[0], expected);
}

/// If a batch has rows of several pieces, it only comes if one of them can match.
#[test]
fn batches_of_several_pieces() {
    let (table, memory) = (open_bytes(handmade::pieces_of_texts(5, 700), 65_536), Limited::new(1 << 20));
    let rows = |text: &str| {
        let condition = TextCondition { column: 0, range: TextRange::only(text.as_bytes()), negated: false };
        read(&table, &[0], Hints { text_conditions: vec![condition], ..Hints::default() }, vec![0], &memory).0
    };
    assert_eq!(rows("nobody has this"), []);
    assert_eq!(rows(handmade::PLAIN[1]), [(0, 0..3500)]);
}

/// Zones only save work. If there's no memory for them, or if they can't be read, all rows come.
#[test]
fn without_zones() {
    let table = open("many_rows", 8192);
    let zone = table.schema().names.iter().position(|name| name == "zone").unwrap();
    let hints = Hints { conditions: vec![Condition { column: zone, op: Comparison::Eq, constant: 1 }], ..Hints::default() };
    block_on(table.clone().prepare(&hints, &Limited::new(100))).unwrap();
    assert_eq!(table.held(), 0);
    let (rows, _) = read(&table, &[], hints, vec![0, 1, 2], &Limited::new(100 << 20));
    assert_eq!(rows, [(0, 0..8192), (1, 0..8192), (2, 0..616)]);
}

/// The columns of a query have other numbers than those of a file, if it has them in another order.
#[test]
fn conditions_have_the_numbers_of_the_table() {
    let format = VortexFormat { rows_of_piece: 64 };
    let opener = format.opener(&NewTable { path: "x.vortex".into(), options: &[], by_name: true, zone: Zone::utc(), types: runtime::SQL_TYPES });
    let opened = ["numbers", "texts"].map(|name| block_on(opener.clone().open(Arc::new(InMemory(Arc::new(file(name)))))).unwrap());
    let table = block_on(opener.table(opened.to_vec(), None)).unwrap();
    let schema = table.schema();
    // One that only the second file has. In the first one, all of its values are null.
    let own: Vec<String> = block_on(vortex::VortexFile::open(Arc::new(InMemory(Arc::new(file("texts")))), Zone::utc())).unwrap().schema().names.clone();
    let column = schema.names.iter().position(|name| own.contains(name) && schema.facts.columns.len() == schema.names.len() && name == "urls").expect("both have simple columns");
    let hints = Hints { text_conditions: vec![TextCondition { column, range: TextRange::starting_with(b"https://"), negated: false }], ..Hints::default() };
    let memory = Limited::new(1 << 20);
    block_on(table.clone().prepare(&hints, &memory)).unwrap();
    let pieces = table.pieces().unwrap();
    let nulls: Vec<(usize, Option<usize>)> = pieces.pieces().iter().enumerate().map(|(piece, of)| (of.file, pieces.statistics(piece, column).nulls.filter(|nulls| *nulls == of.rows))).collect();
    assert!(nulls.iter().all(|(file, nulls)| (*file == 0) == nulls.is_some()), "{nulls:?}");
}
