//! A slow interpreter for pipelines, to test the generated code against.
//!
//! It keeps groups in a map instead of a hash table, so it doesn't depend on how those work.

use crate::{
    Arithmetic, BestText, Bounds, Bytes, Check, Code, ColumnType, Error, Input, Layout, Loop, Merge, Packed, Pipeline, Result, Step, TextFunction, TextPart, Value, converted,
    Type, error_at, float_order, from_float_order, hash, large, lists::{Item, item}, merge_spreads, multiplied, pieces::{Piece, simple_piece}, plan::{NO_RESULT, TOO_LARGE}, print::printed, random_bits,
};
use std::{cmp::Ordering, collections::{BTreeMap, HashMap}, ptr::null};

/// What a pipeline runs over.
#[derive(Clone, Copy)]
pub enum Rows<'a> {
    /// Columns in the order of `Pipeline::columns`, and the number of rows. The second number of a value is only for
    /// text.
    Batch(&'a [&'a [Option<[i64; 2]>]], usize),
    /// The fields of each group, or of each row that was sorted.
    Groups(&'a [Vec<i64>]),
    /// The same for rows that have numbers.
    Numbered(&'a NumberedRows),
}

/// Sorted rows, and what's known about them. See [`WindowState`](crate::WindowState) for how that looks in memory.
#[derive(Clone, Debug, Default)]
pub struct NumberedRows {
    pub rows: Vec<Vec<i64>>,
    /// The rows that the pipeline is about.
    pub range: std::ops::Range<usize>,
    /// For each level, the numbers of all groups, and of the one that would come after them.
    pub groups: Vec<Vec<Vec<i64>>>,
    /// Starts with the one before the first row.
    pub records: Vec<Vec<i64>>,
    /// Without the end.
    pub lists: Vec<Vec<i64>>,
    /// For each search and each frame that records are merged for, the numbers of each row.
    pub searched: Vec<Vec<Vec<i64>>>,
    pub slid: Vec<Vec<Vec<i64>>>,
}

/// What a pipeline changes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Results {
    pub slots: Vec<i64>,
    /// The key fields of each group in the hash table, and its other fields.
    pub table: BTreeMap<Vec<i64>, Vec<i64>>,
    /// The groups that were added to each partition.
    pub partitions: BTreeMap<usize, Vec<Vec<i64>>>,
    /// The cells of each row.
    pub output: Vec<Vec<i64>>,
    /// The partition to merge.
    pub partition: u64,
    /// How far to shift a hash to get the number of its partition, and which bits of the result count
    /// when choosing one.
    pub partition_shift: u64,
    pub partition_mask: u64,
    /// The rows that passed the filter, and their hashes.
    pub buffer: Vec<(usize, Option<i64>)>,
    /// The first words of the largest row that's still good enough.
    pub bound: Vec<u64>,
    /// See [`GroupState::first`](crate::GroupState::first).
    pub first: Option<u64>,
    /// The strings that were put together, or `None` for null.
    pub strings: Vec<Option<Vec<u8>>>,
    /// Whether each row has a result that isn't null, if that was written down.
    pub valid: Vec<bool>,
    /// The place of the first row in the table.
    pub place: u64,
    /// The memory for the pieces of texts in groups.
    pub pieces: Vec<Box<[u64]>>,
}

impl Pipeline {
    pub fn interpret(&self, input: Rows, results: &mut Results) -> Result<()> {
        results.buffer.clear();
        for l in &self.loops {
            let mut row = Row { layout: self.made(), input, row: 0, hash: None, group: None };
            let rows = match (l.input, input) {
                (Input::Batch | Input::Buffer { filtered: false }, Rows::Batch(_, rows)) => rows,
                (Input::Buffer { filtered: true }, _) => results.buffer.len(),
                (Input::Groups | Input::Slots | Input::Rows | Input::RowPointers, Rows::Groups(groups)) => groups.len(),
                (Input::Numbered, Rows::Numbered(rows)) => rows.range.len(),
                // Here, texts can stay where they are.
                (Input::NewTexts, _) => 0,
                _ => unreachable!("pipelines get the input that they are made for"),
            };
            for i in 0..rows {
                // Without a filter, only rows with a hash are in the buffer.
                let buffered = if let Input::Buffer { .. } = l.input { results.buffer.get(i) } else { None };
                (row.row, row.hash) = buffered.copied().unwrap_or((i, None));
                row.run(l, results)?;
            }
        }
        Ok(())
    }
}

/// The current row of a loop.
struct Row<'a> {
    /// Of the groups that it makes.
    layout: &'a Layout,
    input: Rows<'a>,
    row: usize,
    hash: Option<i64>,
    /// The key of the group that was found.
    group: Option<Vec<i64>>,
}

impl Row<'_> {
    /// The same key, but texts that another group has are in the same place.
    fn with_known_texts(&self, mut key: Vec<i64>, table: &BTreeMap<Vec<i64>, Vec<i64>>) -> Vec<i64> {
        for &at in self.layout.texts.iter().filter(|at| **at < self.layout.keys) {
            let text = |key: &[i64]| Bytes { first: key[at] as u64, rest: key[at + 1] as u64 };
            let same = table.keys().find(|known| text_bytes(&text(known)) == text_bytes(&text(&key)));
            if let Some(same) = same {
                key[at + 1] = same[at + 1];
            }
        }
        key
    }

    fn numbered(&self) -> &NumberedRows {
        let Rows::Numbered(rows) = self.input else { unreachable!("only sorted rows have numbers") };
        rows
    }

    /// Of the current row.
    fn number(&self) -> usize {
        self.numbered().range.start + self.row
    }

    fn run(&mut self, l: &Loop, results: &mut Results) -> Result<()> {
        let mut values = HashMap::new();
        // Up to the end of an `IfBetter`.
        let mut skips = false;
        for step in &l.steps {
            if skips {
                skips = !matches!(step, Step::EndIf);
                continue;
            }
            let get = |value| -> Option<i64> { values[value] };
            let number = |value| get(value).expect("fields are never null");
            let (out, value) = match step {
                Step::Column { out, column, rest } => {
                    let Rows::Batch(columns, _) = self.input else { unreachable!() };
                    (out, columns[*column][self.row].map(|value| value[*rest as usize]))
                }
                Step::Field { out, field } => (out, Some(match self.input {
                    Rows::Groups(groups) => groups[self.row][*field],
                    Rows::Numbered(numbered) => numbered.rows[numbered.range.start + self.row][*field],
                    Rows::Batch(..) => unreachable!(),
                })),
                Step::RowNumber(out) => (out, Some(self.number() as i64)),
                Step::GroupNumber { out, level } => {
                    let row = self.number() as i64;
                    (out, Some(self.numbered().groups[*level].partition_point(|group| group[0] <= row) as i64 - 1))
                }
                Step::OfGroup { out, level, size, group, number: at } => {
                    let group = &self.numbered().groups[*level][number(group) as usize];
                    assert_eq!(group.len(), *size);
                    (out, Some(group[*at]))
                }
                Step::FieldOf { out, row, field } => (out, Some(self.numbered().rows[number(row) as usize][*field])),
                Step::Recorded { out, row, field, .. } => (out, Some(self.numbered().records[(number(row) + 1) as usize][*field])),
                Step::Found { out, search, end, .. } => (out, Some(self.numbered().searched[*search][self.number()][*end])),
                Step::Merged { out, slid, field, .. } => (out, Some(self.numbered().slid[*slid][self.number()][*field])),
                Step::Listed { out, list, number: at } => (out, Some(self.numbered().lists[*list].get(number(at) as usize).copied().unwrap_or(i64::MAX))),
                Step::Larger { out, left, right } => (out, Some(number(left).max(number(right)))),
                Step::Smaller { out, left, right } => (out, Some(number(left).min(number(right)))),
                Step::BufferedHash(out) => (out, self.hash),
                Step::Place { out, .. } => (out, Some(results.place as i64 + if let Rows::Batch(..) = self.input { self.row as i64 } else { 0 })),
                Step::Constant { out, value, .. } => (out, Some(*value)),
                Step::Text { out, text, rest } => (out, Some(if *rest { text.text().rest } else { text.text().first } as i64)),
                Step::Null { out } => (out, None),
                Step::Select { out, condition, then, otherwise } => (out, get(if get(condition) == Some(1) { then } else { otherwise })),
                Step::Assume { out, value } => (out, get(value)),
                Step::Arithmetic { out, op, left, right, check } => {
                    let exact = get(left).zip(get(right)).map(|(left, right)| op.apply(left, right));
                    let result = exact.map(|exact| checked(exact, check, &values)).transpose()?;
                    // Where dividing by 0 or moving too many bits doesn't matter, the result can be anything.
                    (out, if exact.is_some_and(|exact| exact >= TOO_LARGE) { Some(l.bounds[out.0].min) } else { result })
                }
                Step::Limit { out, value, check } => {
                    (out, get(value).map(|value| checked(value as i128, &Some(*check), &values)).transpose()?)
                }
                Step::FloatArithmetic { out, op, left, right, ty } => {
                    (out, get(left).zip(get(right)).map(|(left, right)| op.apply_to_floats(left, right, *ty)))
                }
                Step::Abs { out, value } => (out, get(value).map(i64::abs)),
                Step::CountBits { out, value } => (out, get(value).map(|number| number.count_ones() as i64)),
                Step::Random { out, value, key } => (out, get(value).map(|number| random_bits(number, *key))),
                Step::OfFloat { out, function, value, ty } => (out, get(value).map(|value| function.apply(value, *ty))),
                Step::Convert { out, value, from, to, when } => {
                    let matters = when.is_none_or(|when| values[&when] == Some(1));
                    let convert = |value| match converted(value, *from, *to) {
                        None if matters => Err(Error::OutOfRange),
                        result => Ok(result.unwrap_or(0)),
                    };
                    (out, get(value).map(convert).transpose()?)
                }
                Step::Parsed { out, value, error, when } => {
                    let matters = when.is_none_or(|when| values[&when] == Some(1));
                    if let Some(error) = get(error).filter(|error| matters && *error != 0) {
                        return Err(unsafe { error_at(error as u64) });
                    }
                    (out, get(value))
                }
                Step::OfDate { out, function, value } => (out, get(value).map(|value| function.apply(value))),
                Step::CompareFloats { out, op, left, right, ty, .. } => {
                    let order = |value| get(value).map(|value| float_order(value, *ty));
                    (out, order(left).zip(order(right)).map(|(left, right)| op.holds(left, right) as i64))
                }
                Step::Compare { out, op, left, right } => {
                    (out, get(left).zip(get(right)).map(|(left, right)| op.holds(left, right) as i64))
                }
                Step::Lookup { out, value, of } => (out, of.result(get(value))),
                Step::ZoneOffset { out, value, of } => (out, get(value).map(|time| of.offset(time))),
                Step::OneOf { out, value, of } => (out, get(value).map(|value| of.contains(value) as i64)),
                Step::And { out, left, right } => {
                    let sides = [get(left), get(right)];
                    (out, if sides.contains(&Some(0)) { Some(0) } else { sides[0].and(sides[1]) })
                }
                Step::Or { out, left, right } => {
                    let sides = [get(left), get(right)];
                    (out, if sides.contains(&Some(1)) { Some(1) } else { sides[0].and(sides[1]) })
                }
                Step::Not { out, value } => (out, get(value).map(|value| 1 - value)),
                Step::Hash { out, of, hashing } => {
                    let words = of.iter().flat_map(|(value, ty)| {
                        let value = get(value).unwrap_or(0);
                        [value as u32, (value >> 32) as u32].into_iter().take(ty.width() / 4)
                    });
                    (out, Some((hash::hash(hashing.seed, words) & hashing.mask) as i64))
                }
                Step::Present { out, value } => (out, Some(get(value).is_some() as i64)),
                Step::OrZero { out, value } => (out, Some(get(value).unwrap_or(0))),
                Step::Low { out, value } => (out, Some(number(value) as u32 as i64)),
                Step::High { out, value } => (out, Some(number(value) >> 32)),
                Step::Tag { out, of } => {
                    let nulls = of.iter().enumerate().map(|(i, value)| (get(value).is_none() as i64) << (i + 1));
                    (out, Some(1 + nulls.sum::<i64>()))
                }
                Step::Untag { out, value, tag, bit } => (out, get(value).filter(|_| number(tag) >> bit & 1 == 0)),
                Step::NullIfNone { out, value, count } => (out, get(value).filter(|_| number(count) != 0)),
                Step::Whole { out, low, high } => {
                    let sum = ((number(high) as i128) << 32) + number(low) as u64 as i128;
                    (out, Some(sum.try_into().map_err(|_| Error::SumOverflow)?))
                }
                Step::Large { out, low, high, is_rest } => {
                    let sum = ((number(high) as i128) << 32) + number(low) as u64 as i128;
                    if !large::is_short(sum) {
                        return Err(Error::SumOverflow);
                    }
                    let Bytes { first, rest } = Bytes::new(&large::to_bytes(sum));
                    (out, Some(if *is_rest { rest } else { first } as i64))
                }
                Step::Spread { out, count, sum, squares } => {
                    let [sum, squares] = [sum, squares].map(|(low, high)| number(low) as i128 + high.as_ref().map_or(0, |high| (number(high) as i128) << 32));
                    let exact = number(count) as i128 * squares - sum.pow(2);
                    let float = (exact >> 64) as u64 as f64 * 2f64.powi(64) + exact as u64 as f64;
                    (out, Some(float.to_bits() as i64))
                }
                Step::Average { out, low, high, count, scale } => {
                    // Rounds in the same places as generated code. With halves, both sides are 2^32 times smaller.
                    let part = |number: i64| number as u64 as f64 / (1u64 << 32) as f64;
                    let (sum, count) = match high {
                        Some(high) => (number(high) as f64 + part(number(low)), part(number(count))),
                        None => (number(low) as f64, number(count) as f64),
                    };
                    let average = sum / (count * 10f64.powi(*scale as i32));
                    (out, Some(average.to_bits() as i64))
                }
                Step::FloatOrder { out, value, ty } => (out, get(value).map(|value| float_order(value, *ty))),
                Step::FromFloatOrder { out, value, ty } => (out, get(value).map(|order| from_float_order(order, *ty))),
                Step::Keep(value) => match get(value) {
                    Some(1) => continue,
                    _ => return Ok(()),
                },
                Step::KeepPartition { hash } => {
                    if number(hash) as u64 >> results.partition_shift != results.partition {
                        return Ok(());
                    }
                    continue;
                }
                Step::CountRows { slot } => {
                    results.slots[*slot] += 1;
                    continue;
                }
                Step::CountValues { values, slot } => {
                    results.slots[*slot] += values.iter().all(|value| get(value).is_some()) as i64;
                    continue;
                }
                Step::Sum { value, slot } => {
                    results.slots[*slot] += get(value).unwrap_or(0);
                    continue;
                }
                Step::SumFloats { value, slot } => {
                    results.slots[*slot] = added(results.slots[*slot], get(value).unwrap_or(0));
                    continue;
                }
                Step::MultiplyFloats { value, slot } => {
                    let one = 1f64.to_bits() as i64;
                    results.slots[*slot] = multiplied(results.slots[*slot], get(value).map_or(0, |value| value.wrapping_sub(one)));
                    continue;
                }
                Step::CombineBits { value, slot, is_xor } => {
                    let (before, value) = (results.slots[*slot], get(value).unwrap_or(0));
                    results.slots[*slot] = if *is_xor { before ^ value } else { before | value };
                    continue;
                }
                Step::Slot { out, slot } => (out, Some(results.slots[*slot])),
                Step::SumLow { value, slot } => {
                    results.slots[*slot] += get(value).unwrap_or(0) as u32 as i64;
                    continue;
                }
                Step::SumHigh { value, slot } => {
                    results.slots[*slot] += get(value).unwrap_or(0) >> 32;
                    continue;
                }
                Step::Extreme { value, slot, start, largest } => {
                    if let Some(value) = get(value) {
                        let distance = if *largest { value.wrapping_sub(*start) } else { start.wrapping_sub(value) };
                        results.slots[*slot] = (results.slots[*slot] as u64).max(distance as u64) as i64;
                    }
                    continue;
                }
                Step::Buffer { hash } => {
                    results.buffer.push((self.row, hash.as_ref().map(number)));
                    continue;
                }
                Step::Pack { out, word, of } => {
                    // Together with the next word, because pieces can continue there.
                    let bits = |(value, piece): &(Value, Packed)| {
                        let code = piece.code.encode(values[value]) as u128;
                        assert!(code >> piece.bits == 0, "{:?} doesn't fit into {piece}", values[value]);
                        code << (piece.shift(*word) + 64)
                    };
                    (out, Some((of.iter().map(bits).fold(0, |row, bits| row | bits) >> 64) as i64))
                }
                Step::Unpack { out, words, packed } => {
                    let row = words.iter().map(|word| number(word) as u64);
                    let bits = row.flat_map(|word| (0..64).rev().map(move |bit| word >> bit & 1));
                    let code = bits.skip(packed.start).take(packed.bits).fold(0, |code, bit| code << 1 | bit);
                    (out, packed.code.decode(code))
                }
                Step::KeepFirst(word) => {
                    if results.first.is_some_and(|first| number(word) as u64 > first) {
                        return Ok(());
                    }
                    continue;
                }
                Step::KeepBest { words, texts } => {
                    let words: Vec<u64> = words.iter().map(|word| number(word) as u64).collect();
                    let text = |best: &BestText| text_of(best.text.map(|part| values[&part])).expect("in place of null, there's an empty string");
                    let texts: Vec<_> = texts.iter().map(|best| (best.after, text(best), best.descending)).collect();
                    if !is_good_enough(&words, &texts, &results.bound) {
                        return Ok(());
                    }
                    continue;
                }
                Step::OnlyGroup => {
                    results.table.entry(vec![]).or_insert_with(|| vec![0; self.layout.fields.len()]);
                    self.group = Some(vec![]);
                    continue;
                }
                Step::GroupAt { numbers } => {
                    let place: Vec<i64> = numbers.iter().map(number).collect();
                    results.table.entry(place.clone()).or_insert_with(|| vec![0; self.layout.fields.len()]);
                    self.group = Some(place);
                    continue;
                }
                Step::FindGroup { keys, .. } => {
                    let key = self.with_known_texts(keys.iter().map(number).collect(), &results.table);
                    results.table.entry(key.clone()).or_insert_with(|| vec![0; self.layout.fields.len() - self.layout.keys]);
                    self.group = Some(key);
                    continue;
                }
                Step::Add { field, value } => {
                    let group = results.table.get_mut(self.group.as_ref().unwrap()).unwrap();
                    group[field - self.layout.keys] += number(value);
                    continue;
                }
                Step::AddFloat { field, value } => {
                    let field = &mut results.table.get_mut(self.group.as_ref().unwrap()).unwrap()[field - self.layout.keys];
                    *field = added(*field, number(value));
                    continue;
                }
                Step::MergeSpread { field, count, starts, sums } => {
                    let group = results.table.get_mut(self.group.as_ref().unwrap()).unwrap();
                    let Merge::Spread(kind) = self.layout.fields[*field].merge else { unreachable!("it's a spread") };
                    let fields = &mut group[field - self.layout.keys..][..kind.fields()];
                    let mut more: Vec<i64> = [count].into_iter().chain(starts).chain(sums).map(number).collect();
                    more.resize(fields.len(), 0);
                    merge_spreads(kind, fields, &more);
                    continue;
                }
                Step::MultiplyFloat { field, value } => {
                    let field = &mut results.table.get_mut(self.group.as_ref().unwrap()).unwrap()[field - self.layout.keys];
                    *field = multiplied(*field, number(value));
                    continue;
                }
                Step::Sketch { .. } => unreachable!("that has tests of its own"),
                Step::MergeBits { field, value, is_xor } => {
                    let field = &mut results.table.get_mut(self.group.as_ref().unwrap()).unwrap()[field - self.layout.keys];
                    *field = if *is_xor { *field ^ number(value) } else { *field | number(value) };
                    continue;
                }
                Step::Raise { field, value } => {
                    let field = &mut results.table.get_mut(self.group.as_ref().unwrap()).unwrap()[field - self.layout.keys];
                    *field = (*field as u64).max(number(value) as u64) as i64;
                    continue;
                }
                Step::RaiseText { field, value, largest } => {
                    let group = results.table.get_mut(self.group.as_ref().unwrap()).unwrap();
                    // The only group of a query without keys has none.
                    let start = group.len() + field - self.layout.fields.len();
                    let [before, text] = [&mut group[start..][..3], &mut value.each_ref().map(number)[..]];
                    let is_better = || {
                        let [before, text] = [&before, &text].map(|fields| Bytes { first: fields[0] as u64, rest: fields[1] as u64 });
                        let order = unsafe { text.bytes().cmp(before.bytes()) };
                        order == if *largest { Ordering::Greater } else { Ordering::Less }
                    };
                    if text[2] != 0 && (before[2] == 0 || is_better()) {
                        before.copy_from_slice(text);
                    }
                    continue;
                }
                Step::IfBetter { field, words, texts, when } => {
                    let group = &results.table[self.group.as_ref().unwrap()];
                    let start = |field: usize| group.len() + field - self.layout.fields.len();
                    let words: Vec<u64> = words.iter().map(|word| number(word) as u64).collect();
                    let strings = texts.iter().flat_map(|(_, best)| &best.text).map(|part| number(part) as u64);
                    let row: Vec<u64> = words.iter().copied().chain(strings).collect();
                    let before: Vec<u64> = group[start(*field)..][..words.len()].iter().map(|word| *word as u64).collect();
                    let texts: Vec<_> = texts.iter().map(|(field, best)| {
                        let numbers = &group[start(*field)..];
                        (best.after, Bytes { first: numbers[0] as u64, rest: numbers[1] as u64 }, best.descending)
                    }).collect();
                    skips = when.as_ref().is_some_and(|when| number(when) == 0) || !is_good_enough(&before, &texts, &row);
                    continue;
                }
                Step::Set { field, value } => {
                    let group = results.table.get_mut(self.group.as_ref().unwrap()).unwrap();
                    let start = group.len() + field - self.layout.fields.len();
                    group[start] = number(value);
                    continue;
                }
                Step::SetText { field, value } => {
                    let group = results.table.get_mut(self.group.as_ref().unwrap()).unwrap();
                    let start = group.len() + field - self.layout.fields.len();
                    group[start..start + 3].copy_from_slice(&value.each_ref().map(number));
                    continue;
                }
                Step::EndIf => continue,
                Step::AppendText { field, text, separator, is_item } => {
                    if let Some(bytes) = added_text(text_of(text.map(|part| values[&part])), *is_item) {
                        let group = results.table.get_mut(self.group.as_ref().unwrap()).unwrap();
                        let start = group.len() + field - self.layout.fields.len();
                        results.pieces.push(simple_piece(group[start + 1] as *const Piece, results.place + self.row as u64, &bytes, separator.bytes()));
                        group[start + 1] = results.pieces.last().unwrap().as_ptr() as i64;
                    }
                    continue;
                }
                Step::OnlyPiece { out, text, separator, is_item } => {
                    let piece = added_text(text_of(text.map(|part| values[&part])), *is_item).map(|bytes| {
                        results.pieces.push(simple_piece(null(), results.place + self.row as u64, &bytes, separator.bytes()));
                        results.pieces.last().unwrap().as_ptr() as i64
                    });
                    (out, Some(piece.unwrap_or(0)))
                }
                // Short texts are pieces as well here.
                Step::OnlyShort { out, .. } => (out, Some(0)),
                Step::Item { out, value, ty, is_second } => {
                    let value = values[value];
                    let bytes = [&value.unwrap_or(0).to_le_bytes()[..ty.width()], &[value.is_some() as u8]].concat();
                    let Bytes { first, rest } = Bytes::new(&bytes);
                    (out, Some(if *is_second { rest } else { first } as i64))
                }
                Step::MergePieces { field, part, .. } => {
                    let group = results.table.get_mut(self.group.as_ref().unwrap()).unwrap();
                    let start = group.len() + field - self.layout.fields.len();
                    let part = part.each_ref().map(number);
                    if part != [0; 3] {
                        results.pieces.push([group[start], group[start + 1], part[0], part[1]].map(|number| number as u64).into());
                        (group[start], group[start + 1]) = (results.pieces.last().unwrap().as_ptr() as i64, 0);
                    }
                    continue;
                }
                Step::CopyText => unreachable!("there's nothing to copy"),
                Step::Push { hash, fields } => {
                    let partition = number(hash) as u64 >> results.partition_shift & results.partition_mask;
                    results.partitions.entry(partition as usize).or_default().push(fields.iter().map(number).collect());
                    continue;
                }
                Step::OfText { out, function, text, rest } => {
                    let result = text_of(text.map(|part| values[&part])).map(|text| match function {
                        TextFunction::Substring(substring) => {
                            let result = Bytes::new(substring.apply(text_bytes(&text)));
                            if *rest { result.rest as i64 } else { result.first as i64 }
                        }
                        _ => function.apply(text_bytes(&text)),
                    });
                    (out, result)
                }
                Step::CompareTexts { out, op, left, right } => {
                    let [left, right] = [left, right].map(|text| text_of(text.map(|part| values[&part])));
                    let order = left.zip(right).map(|(left, right)| text_bytes(&left).cmp(text_bytes(&right)) as i64);
                    (out, order.map(|order| op.holds(order, 0) as i64))
                }
                Step::Concat { parts } => {
                    let part = |part: &TextPart| match part {
                        TextPart::Constant(text) => Some(text.bytes().to_vec()),
                        TextPart::Text(text) => text_of(text.map(|part| values[&part])).map(|text| text_bytes(&text).to_vec()),
                        TextPart::Number { value, ty, optional } => values[value].map(|number| printed(number, *ty).into_bytes()).or(optional.then(Vec::new)),
                        TextPart::InForm { value, form } => values[value].map(|number| form.text(number).into_bytes()),
                    };
                    results.strings.push(parts.iter().map(part).collect::<Option<Vec<_>>>().map(|parts| parts.concat()));
                    continue;
                }
                Step::Valid(value) => {
                    results.valid.push(number(value) != 0);
                    continue;
                }
                Step::Output { cells } => {
                    results.output.push(cells.iter().map(number).collect());
                    continue;
                }
            };
            let Bounds { min, max, nullable } = l.bounds[out.0];
            assert!(value.map_or(nullable, |value| (min..=max).contains(&value)), "`{step}` is {value:?}, but it should be from {min} to {max}");
            values.insert(*out, value);
        }
        Ok(())
    }
}

/// See [`GroupState::bound`](crate::GroupState::bound).
fn is_good_enough(words: &[u64], texts: &[(usize, Bytes, bool)], bound: &[u64]) -> bool {
    let (bound, strings) = bound.split_at(words.len());
    if texts.is_empty() {
        return words <= bound;
    }
    let mut from = 0;
    for ((after, text, descending), [first, rest]) in texts.iter().zip(strings.as_chunks().0) {
        let other = Bytes { first: *first, rest: *rest };
        let order = words[from..*after].cmp(&bound[from..*after]);
        if order.is_ne() || other.first == Bytes::UNKNOWN.first {
            return order.is_le();
        }
        let order = text_bytes(text).cmp(text_bytes(&other));
        if order.is_ne() {
            return order.is_lt() != *descending;
        }
        from = *after;
    }
    words[from..] < bound[from..]
}

fn text_of(numbers: [Option<i64>; 2]) -> Option<Bytes> {
    let [first, rest] = numbers;
    Some(Bytes { first: first? as u64, rest: rest? as u64 })
}

/// What a row adds to the texts of a group, which is never nothing if it's an item.
fn added_text(text: Option<Bytes>, is_item: bool) -> Option<Vec<u8>> {
    let bytes = text.as_ref().map(text_bytes);
    if is_item { Some(item(Type::Text, bytes.map(Item::Bytes))) } else { bytes.map(<[u8]>::to_vec) }
}

/// Whoever made the numbers of the string has to keep its bytes.
fn text_bytes(text: &Bytes) -> &[u8] {
    unsafe { text.bytes() }
}

/// The sum of two floats with 64 bits.
fn added(left: i64, right: i64) -> i64 {
    Arithmetic::Add.apply_to_floats(left, right, ColumnType::Int64)
}

/// The result of a calculation, if it passes its check.
fn checked(exact: i128, check: &Option<Check>, values: &HashMap<Value, Option<i64>>) -> Result<i64> {
    let Some(Check { min, max, when }) = check else { return Ok(exact as i64) };
    let limits = Bounds::new(*min, *max);
    let matters = when.is_none_or(|when| values[&when] == Some(1));
    match exact {
        NO_RESULT if matters => Err(Error::DivisionByZero),
        _ if matters && !limits.contains(exact) => Err(Error::OutOfRange),
        _ => Ok(exact.clamp(*min as i128, *max as i128) as i64),
    }
}

impl Code {
    fn decode(self, code: u64) -> Option<i64> {
        match self {
            Code::Null { last } => Some(((code == 1) != last) as i64),
            Code::Distance { null, .. } if null == Some(code) => None,
            Code::Distance { from, descending: false, .. } => Some(from.wrapping_add(code as i64)),
            Code::Distance { from, descending: true, .. } => Some(from.wrapping_sub(code as i64)),
        }
    }
}
