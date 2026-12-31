//! Conditions of a query only leave out rows that can't match. For each column of all files, random ones are compared with looking at every row.

#[allow(dead_code)]
mod common;

use common::{InMemory, Limited, block_on, file, files, in_rows};
use extension::{Bytes, Column, ColumnType, Comparison, Condition, KeyCondition, TextCondition, TextEnd, TextKeyCondition, TextRange, Type, float_order};
use std::{ops::Range, sync::Arc};
use vortex::{Conditions, VortexFile};

/// The values of a column as conditions see them.
enum Values {
    /// Floats have the numbers of their order, and there are no `NaN`s, because conditions don't look for them.
    Numbers(Vec<Option<i64>>),
    Texts(Vec<Option<Vec<u8>>>),
}

fn read(file: &VortexFile, column: usize, ty: Type) -> Values {
    let memory = Limited::new(100 << 20);
    let fetched = block_on(file.read(&[column], 0..file.rows())).unwrap();
    let scan = file.scan(&fetched, &memory);
    let mut batches = scan.batches(&[(column, ty)], 0..file.rows());
    let (mut numbers, mut texts) = (vec![], vec![]);
    while let Some(mut batch) = batches.next() {
        let count = batch.rows().len();
        let all = in_rows(batch.read(0, None).unwrap().unwrap(), count);
        let all = all.batch;
        for row in 0..count {
            // The batch says that all of this can be read.
            unsafe {
                let is_valid = all.valid.is_null() || *all.valid.add(row / 8) >> (row % 8) & 1 == 1;
                let number = match ty.stored() {
                    ColumnType::Text => {
                        texts.push(is_valid.then(|| all.values.cast::<Bytes>().add(row).read_unaligned().bytes().to_vec()));
                        continue;
                    }
                    ColumnType::Int32 => all.values.cast::<i32>().add(row).read_unaligned() as i64,
                    ColumnType::Int64 => all.values.cast::<i64>().add(row).read_unaligned(),
                };
                let is_nan = match ty {
                    Type::Float32 => f32::from_bits(number as u32).is_nan(),
                    Type::Float64 => f64::from_bits(number as u64).is_nan(),
                    _ => false,
                };
                numbers.push((is_valid && !is_nan).then(|| if ty.is_float() { float_order(number, ty.stored()) } else { number }));
            }
        }
    }
    if ty.stored() == ColumnType::Text { Values::Texts(texts) } else { Values::Numbers(numbers) }
}

/// Some conditions about a column, and which rows match.
#[derive(Default)]
struct Random {
    numbers: Vec<Condition>,
    texts: Vec<TextCondition>,
    keys: Vec<KeyCondition>,
    text_keys: Vec<TextKeyCondition>,
    matches: Vec<bool>,
}

impl Random {
    fn add(&mut self, state: &mut u64, column: usize, values: &Values) {
        let mut below = |n: usize| random::next(state) as usize % n;
        let mut limit = |of: &dyn Fn(usize) -> bool| self.matches.iter_mut().enumerate().for_each(|(row, matches)| *matches &= of(row));
        match values {
            Values::Numbers(values) => {
                // Close to one that's there, or another one of them.
                let mut some = || values[below(values.len())].unwrap_or(0).saturating_add([0, 0, 1, -1, 1000][below(5)]);
                if some() % 3 == 0 {
                    let mut numbers: Vec<i64> = (0..3).map(|_| some()).collect();
                    numbers.sort_unstable();
                    limit(&|row| values[row].is_some_and(|value| numbers.contains(&value)));
                    self.keys.push(KeyCondition { column, numbers: numbers.into() });
                } else {
                    let constant = some();
                    let op = [Comparison::Eq, Comparison::Ne, Comparison::Lt, Comparison::Le, Comparison::Gt, Comparison::Ge][below(6)];
                    limit(&|row| values[row].is_some_and(|value| op.holds(value, constant)));
                    self.numbers.push(Condition { column, op, constant });
                }
            }
            Values::Texts(values) => {
                let mut some = || {
                    let mut text = values[below(values.len())].clone().unwrap_or_default();
                    match below(4) {
                        0 => text.truncate(3),
                        1 => text.push(b'~'),
                        _ => {}
                    }
                    text
                };
                let (first, second) = (some(), some());
                let (from, to) = (first.clone().min(second.clone()), first.max(second));
                match below(4) {
                    0 => {
                        limit(&|row| values[row].as_ref().is_some_and(|value| *value == from || *value == to));
                        let mut texts: Vec<Arc<[u8]>> = vec![from.into(), to.into()];
                        texts.dedup();
                        self.text_keys.push(TextKeyCondition { column, texts: texts.into() });
                    }
                    kind => {
                        let negated = below(4) == 0;
                        let range = match kind {
                            1 => TextRange::only(&from),
                            2 => TextRange::starting_with(&from[..from.len().min(2)]),
                            _ => TextRange { from: Some(TextEnd::new(&from, below(2) == 0)), to: Some(TextEnd::new(&to, below(2) == 0)) },
                        };
                        limit(&|row| values[row].as_ref().is_some_and(|value| range.contains(value) != negated));
                        self.texts.push(TextCondition { column, range, negated });
                    }
                }
            }
        }
    }

    fn conditions(&self) -> Conditions<'_> {
        Conditions { numbers: &self.numbers, texts: &self.texts, keys: &self.keys, text_keys: &self.text_keys }
    }
}

#[test]
fn no_row_is_missing() {
    let (mut state, mut left_out_by_zones, mut left_out_by_pieces) = (7, 0, 0);
    for name in files() {
        let file = InMemory::open(file(&name)).unwrap();
        if file.rows() == 0 {
            continue;
        }
        let types: Vec<Type> = file.schema().facts.columns.iter().map(|Column { ty, .. }| if let Type::Decimal { digits: digits @ 19.., scale } = *ty { Type::LargeDecimal { digits, scale } } else { *ty }).collect();
        let values: Vec<Values> = types.iter().enumerate().map(|(column, ty)| read(&file, column, *ty)).collect();
        for _ in 0..types.len() * 40 {
            // About one column, or about two of them.
            let mut random = Random { matches: vec![true; file.rows()], ..Random::default() };
            let mut columns = vec![];
            for _ in 0..1 + random::next(&mut state) as usize % 2 {
                let column = random::next(&mut state) as usize % types.len();
                // There are no conditions about whole lists.
                if !matches!(types[column], Type::List(_)) {
                    random.add(&mut state, column, &values[column]);
                    columns.push(column);
                }
            }
            columns.sort_unstable();
            columns.dedup();
            let memory = Limited::new(100 << 20);
            block_on(file.read_zones(&columns, &memory)).unwrap();
            let needed = file.needed_rows(0..file.rows(), &random.conditions());
            // It's the same for some of the rows.
            let half = file.rows() / 2;
            let [first, second] = [0..half, half..file.rows()].map(|rows| file.needed_rows(rows, &random.conditions()));
            assert_eq!(first.iter().chain(&second).map(|rows| rows.len()).sum::<usize>(), needed.iter().map(|rows| rows.len()).sum::<usize>(), "{name}: {first:?} and {second:?} instead of {needed:?}");
            assert!(needed.windows(2).all(|pair| pair[0].end < pair[1].start) && needed.iter().all(|rows| !rows.is_empty() && rows.end <= file.rows()), "{name}: {needed:?}");
            left_out_by_zones += file.rows() - needed.iter().map(|rows| rows.len()).sum::<usize>();

            let fetched = block_on(file.read(&columns, 0..file.rows())).unwrap();
            let scan = file.scan(&fetched, &memory).only(random.conditions());
            let wanted: Vec<(usize, Type)> = columns.iter().map(|column| (*column, types[*column])).collect();
            let mut found = vec![false; file.rows()];
            let mut all: Vec<Range<usize>> = vec![];
            for rows in &needed {
                let mut batches = scan.batches(&wanted, rows.clone());
                while let Some(batch) = batches.next() {
                    all.push(batch.rows());
                    found[batch.rows()].fill(true);
                }
            }
            assert!(all.windows(2).all(|pair| pair[0].end <= pair[1].start), "{name}: each row comes once, and in order");
            left_out_by_pieces += needed.iter().map(|rows| rows.len()).sum::<usize>() - all.iter().map(|rows| rows.len()).sum::<usize>();
            let missing = (0..file.rows()).find(|row| random.matches[*row] && !found[*row]);
            assert_eq!(missing, None, "{name}, {:?}", random.conditions());
            drop(scan);
        }
    }
    println!("{left_out_by_zones} rows were left out by zones, and {left_out_by_pieces} by what pieces have");
    assert!(left_out_by_zones > 100_000 && left_out_by_pieces > 10_000);
}

/// Texts say how long they are before they're decoded. So one that isn't there leaves out all rows, also if a batch has some of several pieces.
#[test]
fn a_text_that_is_not_there() {
    let mut left_out = vec![];
    for name in files() {
        let file = InMemory::open(file(&name)).unwrap();
        for (column, Column { ty, .. }) in file.schema().facts.columns.iter().enumerate() {
            if ty.stored() != ColumnType::Text || matches!(ty, Type::List(_)) || file.rows() == 0 {
                continue;
            }
            let Values::Texts(values) = read(&file, column, *ty) else { unreachable!("it has texts") };
            // Another one that's as long as one of them.
            let Some(mut text) = values[values.len() / 3].clone().filter(|text| !text.is_empty()) else { continue };
            *text.last_mut().unwrap() = b'~';
            let texts = [TextCondition { column, range: TextRange::only(&text), negated: false }];
            let conditions = Conditions { texts: &texts, ..Conditions::default() };
            let memory = Limited::new(100 << 20);
            let fetched = block_on(file.read(&[column], 0..file.rows())).unwrap();
            let scan = file.scan(&fetched, &memory).only(conditions);
            // From another row on, no batch ends where a piece does.
            for start in [0, 5] {
                let mut batches = scan.batches(&[(column, *ty)], start..file.rows());
                let mut rows = 0;
                while let Some(batch) = batches.next() {
                    rows += batch.rows().len();
                }
                left_out.push((name.clone(), rows == 0));
            }
        }
    }
    let of = |name: &str| left_out.iter().filter(|(of, is_empty)| of == name && *is_empty).count();
    // Texts that are neither compressed nor in a dictionary don't have to be decoded, so nobody looks at them here.
    assert_eq!(["many_rows", "texts", "small_texts.0_36", "small_texts.0_54"].map(of), [2, 12, 10, 14]);
}
