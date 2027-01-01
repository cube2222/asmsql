//! Reads files from others: from three versions of the official library, and from DuckDB's extension. Each has a Parquet file with the values that the official library reads from it, so our two
//! readers have to return the same.

use crate::common::{InMemory, Limited, block_on, file, files, folder, in_rows, printed, some_rows};
use extension::{Bytes, Column, ListPart, ListQuestion, TextPattern, Type, Zone, float_order};
use runtime::{Engine, Options, Value};
use std::{
    collections::BTreeSet,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};
use vortex::{LimitValue, Pattern, VortexFile};

/// The columns that nothing else can read, because Parquet doesn't have their types.
const WITHOUT_PARQUET: [&str; 2] = ["float16", "nothing"];

/// How to get each of the [columns](Type::stored_types) that a value has, in SQL.
fn parts(sql: String, ty: Type) -> Vec<String> {
    // Each function needs a name of its own.
    let each = |sql: &str, of: Type| {
        let name = format!("x{}", sql.len());
        parts(name.clone(), of).into_iter().map(|part| format!("list_transform({sql}, lambda {name}: {part})")).collect::<Vec<_>>()
    };
    match ty {
        Type::Struct(of) => {
            let fields = of.fields.iter().flat_map(|(name, ty)| parts(format!("{sql}.\"{name}\""), *ty));
            [format!("CASE WHEN {sql} IS NULL THEN NULL ELSE true END")].into_iter().chain(fields).collect()
        }
        Type::List(of) if matches!(of, Type::Struct(_) | Type::Map(_) | Type::List(_)) && of.is_composite() => each(&sql, *of),
        Type::Map((key, value)) => [parts(format!("map_keys({sql})"), Type::list(*key)), parts(format!("map_values({sql})"), Type::list(*value))].concat(),
        _ => vec![sql],
    }
}

/// The columns of a file with their types and how to get them in SQL. A decimal that doesn't fit into 64 bits is a large one.
fn columns(file: &VortexFile) -> Vec<(String, String, Type)> {
    let schema = file.schema();
    let mut stored = schema.facts.columns.iter();
    let mut columns = vec![];
    for (number, name) in schema.names.iter().enumerate() {
        let ty = schema.composite.get(&number).copied();
        let sql = if let Some(ty) = ty { parts(format!("\"{name}\""), ty) } else { vec![format!("\"{name}\"")] };
        for (sql, Column { ty, .. }) in sql.into_iter().zip(&mut stored) {
            let ty = if let Type::Decimal { digits: digits @ 19.., scale } = *ty { Type::LargeDecimal { digits, scale } } else { *ty };
            // Parquet files don't say what their bytes are, so there they're texts.
            let sql = if ty == Type::Blob { format!("encode({sql})") } else { sql };
            columns.push((name.clone(), sql, ty));
        }
    }
    assert!(stored.next().is_none());
    columns
}

/// All values of a column as text.
fn read(file: &VortexFile, column: usize, ty: Type) -> Vec<String> {
    let memory = Limited::new(100 << 20);
    let fetched = block_on(file.read(&[column], 0..file.rows())).unwrap();
    let scan = file.scan(&fetched, &memory);
    let mut batches = scan.batches(&[(column, ty)], 0..file.rows());
    let mut values = vec![];
    while let Some(mut batch) = batches.next() {
        let count = batch.rows().len();
        let all = in_rows(batch.read(0, None).unwrap().unwrap(), count);
        values.extend((0..count).map(|row| printed(all.batch, row, ty)));
    }
    drop(batches);
    drop(scan);
    assert_eq!(memory.used.load(Relaxed), 0, "all of it is given back");
    values
}

#[test]
fn values_are_the_same_as_in_parquet() {
    let (mut problems, mut blobs) = (vec![], 0);
    for name in files() {
        let file = InMemory::open(file(&name)).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(file.schema().unsupported, [], "{name}");
        let mut engine = Engine::new(Options { time_zone: Zone::utc(), ..Default::default() }).with_format(parquet::ParquetFormat::default());
        let table = engine.open(&[folder().join(format!("{}.parquet", name.split('.').next().unwrap()))]).unwrap();
        engine.add("t", table);
        for (number, (column, sql, ty)) in columns(&file).into_iter().enumerate() {
            let values = read(&file, number, ty);
            assert_eq!(values.len(), file.rows(), "{name}, {sql}");
            if WITHOUT_PARQUET.contains(&&column[..]) {
                continue;
            }
            let expected = engine.query(&format!("SELECT {sql} FROM t")).unwrap_or_else(|error| panic!("{name}, {sql}: {error}"));
            let expected: Vec<String> = expected.rows.iter().map(|mut row| row.next().unwrap().map_or("NULL".into(), |value| value.to_string())).collect();
            assert_eq!(values.len(), expected.len(), "{name}, {sql}");
            if let Some(row) = (0..values.len()).find(|row| values[*row] != expected[*row]) {
                problems.push(format!("{name}, {sql} ({ty}), row {row}: {:.200} instead of {:.200}", values[row], expected[row]));
            }
            blobs += (ty == Type::Blob) as usize;
        }
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
    assert!(blobs >= 5, "there are only {blobs} columns with bytes");
}

#[test]
fn types_that_parquet_does_not_have() {
    let file = InMemory::open(file("others")).unwrap();
    let schema = file.schema();
    assert_eq!(schema.names, ["uuid", "float16", "nothing"]);
    assert_eq!(schema.facts.columns.iter().map(|column| column.ty).collect::<Vec<_>>(), [Type::Text, Type::Float32, Type::Int32]);
    let values = read(&file, 1, Type::Float32);
    // They are eighths up to 125, or null.
    assert!(values.iter().all(|value| value == "NULL" || value.parse::<f32>().is_ok_and(|value| value * 8.0 == (value * 8.0).round() && (0.0..125.0).contains(&value))), "{values:?}");
    assert!(values.iter().filter(|value| *value == "NULL").count() > 3 && values.iter().collect::<BTreeSet<_>>().len() > 50);
    assert!(read(&file, 2, Type::Int32).iter().all(|value| value == "NULL"));
}

/// Everything that we can read is in one of these files.
#[test]
fn all_encodings() {
    let mut found = BTreeSet::new();
    for name in files() {
        let file = InMemory::open(file(&name)).unwrap();
        let columns: Vec<usize> = (0..file.schema().facts.columns.len()).collect();
        let fetched = block_on(file.read(&columns, 0..file.rows())).unwrap();
        found.extend(file.encodings_in(&fetched).unwrap().into_iter().map(str::to_string));
    }
    let expected = [
        "fastlanes.bitpacked", "fastlanes.for", "fastlanes.rle", "vortex.alp", "vortex.alprd", "vortex.bool", "vortex.bytebool", "vortex.chunked", "vortex.constant", "vortex.datetimeparts",
        "vortex.decimal", "vortex.decimal_byte_parts", "vortex.dict", "vortex.ext", "vortex.fixed_size_list", "vortex.fsst", "vortex.list", "vortex.listview", "vortex.map", "vortex.masked", "vortex.null",
        "vortex.onpair", "vortex.primitive", "vortex.runend", "vortex.sequence", "vortex.sparse", "vortex.struct", "vortex.varbin", "vortex.varbinview", "vortex.zigzag",
    ];
    assert_eq!(found, expected.map(String::from).into());
}

/// Some rows are the same as in all of them, also from the middle of a file.
#[test]
fn only_some_rows() {
    let mut state = 1;
    for name in ["encodings", "numbers", "texts", "nested", "many_rows", "small_texts.0_36"] {
        let file = InMemory::open(file(name)).unwrap();
        for (number, (_, sql, ty)) in columns(&file).into_iter().enumerate() {
            let all = read(&file, number, ty);
            let memory = Limited::new(100 << 20);
            let start = random::next(&mut state) as usize % file.rows();
            let rows = start..file.rows().min(start + 3000);
            let fetched = block_on(file.read(&[number], rows.clone())).unwrap();
            let scan = file.scan(&fetched, &memory);
            let mut batches = scan.batches(&[(number, ty)], rows);
            while let Some(mut batch) = batches.next() {
                let first = batch.rows().start;
                // Very few of them can go another way.
                let one_in = [7, 50][random::next(&mut state) as usize % 2];
                let some: Vec<u32> = (0..batch.rows().len() as u32).filter(|_| random::next(&mut state) % one_in == 0).collect();
                let values = some_rows(&mut batch, 0, &some, ty).unwrap();
                for (i, row) in some.iter().enumerate() {
                    assert_eq!(values[i], all[first + *row as usize], "{name}, {sql}, row {}", first + *row as usize);
                }
            }
        }
    }
}

/// Several functions can need the numbers of the same lists, each in other rows.
#[test]
fn vectors_in_any_order() {
    let (mut state, mut checked) = (1, 0);
    let mut below = |n: usize| random::next(&mut state) as usize % n;
    for name in ["nested", "small_nested.0_54"] {
        let file = InMemory::open(file(name)).unwrap();
        for (number, (_, sql, ty)) in columns(&file).into_iter().enumerate() {
            let Type::List(of @ (Type::Float32 | Type::Float64)) = ty else { continue };
            let (all, memory) = (read(&file, number, ty), Limited::new(100 << 20));
            let fetched = block_on(file.read(&[number], 0..file.rows())).unwrap();
            let scan = file.scan(&fetched, &memory).with_parts(vec![(number, ListPart::All, &[ListQuestion::Length, ListQuestion::Numbers])]);
            for _ in 0..10 {
                let mut batches = scan.batches(&[(number, ty)], 0..file.rows());
                while let Some(mut batch) = batches.next() {
                    // The numbers of one of these columns have a dictionary, which has no fast way for 32 bits.
                    if !batch.has_vectors(0).unwrap() {
                        continue;
                    }
                    let rows = batch.rows();
                    for _ in 0..4 {
                        let one_in = 1 + below(4);
                        let some: Vec<u32> = (0..rows.len() as u32).filter(|_| below(one_in) == 0).collect();
                        let some = (below(3) > 0).then_some(some);
                        let [lengths, vectors] = [0, 1].map(|question| batch.answer(0, question, some.as_deref()).unwrap());
                        for (i, row) in some.unwrap_or_else(|| (0..rows.len() as u32).collect()).into_iter().enumerate() {
                            let is_valid = vectors.valid.is_null() || unsafe { *vectors.valid.add(i / 8) } >> (i % 8) & 1 == 1;
                            let found = if is_valid {
                                let (count, vector) = unsafe { (*lengths.values.cast::<i32>().add(i), (*vectors.values.cast::<Bytes>().add(i)).bytes()) };
                                assert_eq!(vector.len(), count as usize * of.stored().width());
                                Value::of_bytes(&[&count.to_le_bytes()[..], vector].concat(), ty).to_string()
                            } else {
                                "NULL".into()
                            };
                            assert_eq!(found, all[rows.start + row as usize], "{name}, {sql}, row {}", rows.start + row as usize);
                            checked += 1;
                        }
                    }
                }
            }
        }
    }
    assert!(checked > 5000, "only {checked} vectors");
}

/// Threads that take turns with the rows of a file open each piece of it together.
#[test]
fn several_threads() {
    for name in files() {
        let file = InMemory::open(file(&name)).unwrap();
        let columns: Vec<(usize, Type)> = columns(&file).into_iter().enumerate().map(|(number, (_, _, ty))| (number, ty)).collect();
        let expected: Vec<Vec<String>> = columns.iter().map(|(number, ty)| read(&file, *number, *ty)).collect();
        let memory = Limited::new(100 << 20);
        let numbers: Vec<usize> = columns.iter().map(|(number, _)| *number).collect();
        let fetched = block_on(file.read(&numbers, 0..file.rows())).unwrap();
        let (scan, next) = (file.scan(&fetched, &memory), AtomicUsize::new(0));
        // Not a multiple of anything.
        const ROWS: usize = 777;
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    loop {
                        let start = ROWS * next.fetch_add(1, Relaxed);
                        if start >= file.rows() {
                            return;
                        }
                        let mut batches = scan.batches(&columns, start..start + ROWS);
                        while let Some(mut batch) = batches.next() {
                            let rows = batch.rows();
                            for (number, (_, ty)) in columns.iter().enumerate() {
                                let all = in_rows(batch.read(number, None).unwrap().unwrap(), rows.len());
                                rows.clone().enumerate().for_each(|(i, row)| assert_eq!(printed(all.batch, i, *ty), expected[number][row], "{name}, column {number}, row {row}"));
                            }
                        }
                    }
                });
            }
        });
        drop(scan);
        assert_eq!(memory.used.load(Relaxed), 0, "all of it is given back");
    }
}

/// What the files say about their columns has to be true for these. Otherwise, rows would be missing.
#[test]
fn statistics_are_right() {
    let (mut limits, mut zones_with_limits, mut exact, mut state) = (0, 0, 0, 1);
    for name in files() {
        let file = InMemory::open(file(&name)).unwrap();
        for (number, (_, sql, ty)) in columns(&file).into_iter().enumerate() {
            let memory = Limited::new(100 << 20);
            let fetched = block_on(file.read(&[number], 0..file.rows())).unwrap();
            // The numbers and texts of all rows.
            let (mut numbers, mut texts, mut nulls) = (vec![], vec![], vec![]);
            let scan = file.scan(&fetched, &memory);
            let mut batches = scan.batches(&[(number, ty)], 0..file.rows());
            while let Some(mut batch) = batches.next() {
                let count = batch.rows().len();
                let all = in_rows(batch.read(0, None).unwrap().unwrap(), count);
                let all = all.batch;
                for row in 0..count {
                    let is_null = printed(all, row, ty) == "NULL" && !all.valid.is_null() && unsafe { *all.valid.add(row / 8) } >> (row % 8) & 1 == 0;
                    nulls.push(is_null);
                    unsafe {
                        match ty.stored() {
                            extension::ColumnType::Int32 => numbers.push(all.values.cast::<i32>().add(row).read_unaligned() as i64),
                            extension::ColumnType::Int64 => numbers.push(all.values.cast::<i64>().add(row).read_unaligned()),
                            extension::ColumnType::Text => {
                                let text = all.values.cast::<extension::Bytes>().add(row).read_unaligned();
                                if let Value::LargeDecimal(number, _) = Value::of_bytes(text.bytes(), ty) {
                                    numbers.push(number.clamp(i64::MIN as i128, i64::MAX as i128) as i64);
                                }
                                texts.push(text.bytes().to_vec());
                            }
                        }
                    }
                }
            }
            let ordered = |row: usize| if ty.is_float() { float_order(numbers[row], ty.stored()) } else { numbers[row] };
            let bounds = file.schema().facts.columns[number].bounds;
            for row in (0..file.rows()).filter(|row| !nulls[*row]) {
                assert!(ty.is_text() || (bounds.min..=bounds.max).contains(&ordered(row)), "{name}, {sql}: {bounds:?}, row {row} has {}", ordered(row));
            }
            assert!(bounds.nullable || !nulls.contains(&true), "{name}, {sql}");
            let check = |known: &vortex::Statistics, rows: std::ops::Range<usize>, what: &str| {
                let place = format!("{name}, {sql}, {what}: {known:?}");
                assert!(known.nulls.is_none_or(|count| count == nulls[rows.clone()].iter().filter(|null| **null).count()), "{place}");
                let is_nan = |row: usize| ty.is_float() && ordered(row) > ty.stored().infinity();
                let present: Vec<usize> = rows.filter(|row| !nulls[*row] && !is_nan(*row)).collect();
                for (limit, is_smallest) in [(&known.smallest, true), (&known.largest, false)] {
                    let Some(limit) = limit else { continue };
                    let is_exact = match &limit.value {
                        LimitValue::Number(limit) => {
                            assert!(present.iter().all(|row| if is_smallest { ordered(*row) >= *limit } else { ordered(*row) <= *limit }), "{place}");
                            present.iter().any(|row| ordered(*row) == *limit)
                        }
                        LimitValue::Text(limit) => {
                            assert!(present.iter().all(|row| if is_smallest { texts[*row] >= *limit } else { texts[*row] <= *limit }), "{place}");
                            present.iter().any(|row| texts[*row] == *limit)
                        }
                    };
                    assert!(is_exact || !limit.is_exact, "{place}");
                }
                known.smallest.is_some() as usize
            };
            limits += check(file.statistics(number), 0..file.rows(), "all");
            block_on(file.read_zones(&[number], &memory)).unwrap();
            assert_eq!(file.zones(number).is_some(), file.has_zones(number), "{name}, {sql}: they can be read");
            for (zone, known) in file.zones(number).iter().flat_map(|zones| zones.all.iter().enumerate()) {
                let rows = file.zones(number).unwrap().rows;
                zones_with_limits += check(known, zone * rows..file.rows().min((zone + 1) * rows), &format!("zone {zone}"));
            }
            // The same for any rows, and for some whole zones.
            for _ in 0..10 {
                let mut row = |step: usize| (random::next(&mut state) as usize % (file.rows() / step + 2) * step).min(file.rows());
                let step = if row(1) % 2 == 0 { 1 } else { file.zones(number).map_or(1, |zones| zones.rows) };
                let (a, b) = (row(step), row(step));
                let rows = a.min(b)..a.max(b);
                let (known, place) = (file.known_in(number, rows.clone()), format!("{name}, {sql}, rows {rows:?}"));
                let there: Vec<usize> = rows.clone().filter(|row| !nulls[*row]).collect();
                assert!(known.nulls.is_none_or(|nulls| nulls == rows.len() - there.len()), "{place}: {known:?}");
                if ty.is_text() {
                    let texts: Vec<&[u8]> = there.iter().map(|row| &texts[*row][..]).collect();
                    let ends = [texts.iter().min().copied(), texts.iter().max().copied()];
                    assert!(known.texts[0].is_none_or(|least| ends[0].is_none_or(|first| least <= first)) && known.texts[1].is_none_or(|most| ends[1].is_none_or(|last| most >= last)), "{place}: {known:?}");
                    // Decimals with many digits have their limits as numbers.
                    assert!(!known.are_exact || texts.is_empty() || known.texts == ends || known.texts == [None; 2] && matches!(ty, Type::LargeDecimal { .. }), "{place}: {known:?}");
                    continue;
                }
                let is_nan = |row: &usize| match ty {
                    Type::Float32 => f32::from_bits(numbers[*row] as u32).is_nan(),
                    Type::Float64 => f64::from_bits(numbers[*row] as u64).is_nan(),
                    _ => false,
                };
                assert!(known.can_have_nan || !there.iter().any(is_nan), "{place}: {known:?}");
                let numbers: Vec<i64> = there.iter().filter(|row| !is_nan(row)).map(|row| ordered(*row)).collect();
                let ends = [numbers.iter().min().copied(), numbers.iter().max().copied()];
                assert!(known.min.is_none_or(|least| ends[0].is_none_or(|first| least <= first)) && known.max.is_none_or(|most| ends[1].is_none_or(|last| most >= last)), "{place}: {known:?}");
                let is_large = matches!(ty, Type::LargeDecimal { .. });
                assert!(!known.are_exact || is_large || numbers.is_empty() || [known.min, known.max] == ends, "{place}: {known:?} instead of {ends:?}");
                exact += (known.are_exact && !numbers.is_empty()) as usize;
            }
        }
    }
    // Otherwise, this would test nothing.
    assert!(limits > 200 && zones_with_limits > 200 && exact > 100, "{limits}, {zones_with_limits} and {exact}");
}

/// As long as a query only needs a pattern for few rows, it's better to decode their entries. Once that were many, all entries are searched instead.
#[test]
fn patterns_in_few_rows() {
    let file = InMemory::open(file("many_texts")).unwrap();
    let ty = file.schema().facts.columns[0].ty;
    let all = read(&file, 0, ty);
    let (memory, patterns) = (Limited::new(1 << 20), [Pattern::new(TextPattern { parts: vec![b""[..].into(), b"brown"[..].into(), b""[..].into()] })]);
    let fetched = block_on(file.read(&[0], 0..file.rows())).unwrap();
    let scan = file.scan(&fetched, &memory).with_patterns(vec![(0, &patterns)]);
    let mut batches = scan.batches(&[(0, ty)], 0..file.rows());
    let mut batch = batches.next().unwrap();
    let mut without_answer = 0;
    // Up to 5 times 5 rows, for about 800 entries.
    let matches = (0..5).find_map(|round| {
        let rows: Vec<u32> = (0..5).map(|i| 400 * i + round).collect();
        let Some(matches) = batch.matching(0, 0, Some(&rows)).unwrap() else {
            without_answer += 1;
            assert_eq!(some_rows(&mut batch, 0, &rows, ty).unwrap(), rows.iter().map(|row| all[*row as usize].clone()).collect::<Vec<_>>());
            return None;
        };
        Some((rows, matches))
    });
    let (rows, matches) = matches.expect("there's an answer once it's worth it");
    assert!((1..4).contains(&without_answer), "{without_answer} times without an answer");
    for (i, row) in rows.iter().enumerate() {
        let (text, found) = (&all[*row as usize], printed(matches, i, Type::Int32));
        assert_eq!(found, if text == "NULL" { text.clone() } else { (text.contains("brown") as i32).to_string() }, "row {row}: {text}");
    }
}

/// What only a query over one of these columns would notice.
#[test]
fn many_zones() {
    let file = InMemory::open(file("many_rows")).unwrap();
    let zone = file.schema().names.iter().position(|name| name == "zone").unwrap();
    assert_eq!(file.rows(), 17_000);
    assert!(file.has_zones(zone) && file.zones(zone).is_none(), "nobody has read them yet");
    let memory = Limited::new(1 << 20);
    block_on(file.read_zones(&[zone], &memory)).unwrap();
    assert!(file.held() > 0 && memory.used.load(Relaxed) == file.held());
    let zones = file.zones(zone).unwrap();
    assert_eq!(zones.rows, 8192);
    let limits: Vec<_> = zones.all.iter().map(|zone| (zone.smallest.clone().unwrap().value, zone.largest.clone().unwrap().value)).collect();
    assert_eq!(limits, [0, 1, 2].map(|zone| (LimitValue::Number(zone), LimitValue::Number(zone))));
    // A few rows need less than the whole file.
    let bytes = |rows: std::ops::Range<usize>| file.needed(&[0, 1, 2, 3], &[rows]).unwrap().ranges.iter().map(|place| place.end - place.start).sum::<u64>();
    assert!(bytes(0..1) <= bytes(0..17_000) && bytes(0..17_000) < file.size());
}
