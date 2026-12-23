//! A slow interpreter for pipelines, to test the generated code against.
//!
//! It keeps groups in a map instead of a hash table, so it doesn't depend on how those work.

use crate::{Code, Error, Input, Layout, Packed, Pipeline, Result, Step, Value, hash};
use std::collections::{BTreeMap, HashMap};

/// What a pipeline runs over.
#[derive(Clone, Copy)]
pub enum Rows<'a> {
    /// Columns in the order of `Pipeline::columns`, and the number of rows.
    Batch(&'a [&'a [Option<i64>]], usize),
    /// The fields of each group, or of each row that was sorted.
    Groups(&'a [Vec<i64>]),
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
}

impl Pipeline {
    pub fn interpret(&self, input: Rows, results: &mut Results) -> Result<()> {
        for l in &self.loops {
            let mut row = Row { layout: &self.layout, input, row: 0, hash: None, group: None };
            let rows = match (l.input, input) {
                (Input::Batch | Input::Buffer { filtered: false }, Rows::Batch(_, rows)) => rows,
                (Input::Buffer { filtered: true }, _) => results.buffer.len(),
                (Input::Groups | Input::Rows | Input::RowPointers, Rows::Groups(groups)) => groups.len(),
                _ => unreachable!("pipelines get the input that they are made for"),
            };
            for i in 0..rows {
                // Without a filter, only rows with a hash are in the buffer.
                let buffered = if let Input::Buffer { .. } = l.input { results.buffer.get(i) } else { None };
                (row.row, row.hash) = buffered.copied().unwrap_or((i, None));
                row.run(&l.steps, results)?;
            }
        }
        results.buffer.clear();
        Ok(())
    }
}

/// The current row of a loop.
struct Row<'a> {
    layout: &'a Layout,
    input: Rows<'a>,
    row: usize,
    hash: Option<i64>,
    /// The key of the group that was found.
    group: Option<Vec<i64>>,
}

impl Row<'_> {
    fn run(&mut self, steps: &[Step], results: &mut Results) -> Result<()> {
        let mut values = HashMap::new();
        for step in steps {
            let get = |value| -> Option<i64> { values[value] };
            let number = |value| get(value).expect("fields are never null");
            let (out, value) = match step {
                Step::Column { out, column } => {
                    let Rows::Batch(columns, _) = self.input else { unreachable!() };
                    (out, columns[*column][self.row])
                }
                Step::Field { out, field } => {
                    let Rows::Groups(groups) = self.input else { unreachable!() };
                    (out, Some(groups[self.row][*field]))
                }
                Step::BufferedHash(out) => (out, self.hash),
                Step::Constant { out, value, .. } => (out, Some(*value)),
                Step::Compare { out, op, left, right } => {
                    (out, get(left).zip(get(right)).map(|(left, right)| op.holds(left, right) as i64))
                }
                Step::Hash { out, of, mask } => {
                    let words = of.iter().flat_map(|(value, ty)| {
                        let value = get(value).unwrap_or(0);
                        [value as u32, (value >> 32) as u32].into_iter().take(ty.width() / 4)
                    });
                    (out, Some((hash::hash(words) & mask) as i64))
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
                Step::CountValues { value, slot } => {
                    results.slots[*slot] += get(value).is_some() as i64;
                    continue;
                }
                Step::Sum { value, low, high } => {
                    let value = get(value).unwrap_or(0);
                    results.slots[*low] += if high.is_some() { value as u32 as i64 } else { value };
                    if let Some(high) = high {
                        results.slots[*high] += value >> 32;
                    }
                    continue;
                }
                Step::Buffer { hash } => {
                    results.buffer.push((self.row, hash.as_ref().map(number)));
                    continue;
                }
                Step::FloatOrder { out, value } => (out, get(value).map(|bits| {
                    let float = f64::from_bits(bits as u64);
                    // Adding 0 turns -0 into 0.
                    let bits = if float.is_nan() { f64::INFINITY.to_bits() as i64 + 1 } else { (float + 0.0).abs().to_bits() as i64 };
                    if float < 0.0 { -bits } else { bits }
                })),
                Step::Pack { out, word, of } => {
                    // Together with the next word, because pieces can continue there.
                    let bits = |(value, piece): &(Value, Packed)| (piece.code.encode(values[value]) as u128) << (piece.shift(*word) + 64);
                    (out, Some((of.iter().map(bits).fold(0, |row, bits| row | bits) >> 64) as i64))
                }
                Step::Unpack { out, words, packed } => {
                    let row = words.iter().map(|word| number(word) as u64);
                    let bits = row.flat_map(|word| (0..64).rev().map(move |bit| word >> bit & 1));
                    let code = bits.skip(packed.start).take(packed.bits).fold(0, |code, bit| code << 1 | bit);
                    (out, packed.code.decode(code))
                }
                Step::KeepBest { words } => {
                    if words.iter().map(|word| number(word) as u64).gt(results.bound.iter().take(words.len()).copied()) {
                        return Ok(());
                    }
                    continue;
                }
                Step::FindGroup { keys, .. } => {
                    let key: Vec<i64> = keys.iter().map(number).collect();
                    results.table.entry(key.clone()).or_insert_with(|| vec![0; self.layout.fields.len() - self.layout.keys]);
                    self.group = Some(key);
                    continue;
                }
                Step::Add { field, value } => {
                    let group = results.table.get_mut(self.group.as_ref().unwrap()).unwrap();
                    group[field - self.layout.keys] += number(value);
                    continue;
                }
                Step::Push { hash, fields } => {
                    let partition = number(hash) as u64 >> results.partition_shift & results.partition_mask;
                    results.partitions.entry(partition as usize).or_default().push(fields.iter().map(number).collect());
                    continue;
                }
                Step::Output { cells } => {
                    results.output.push(cells.iter().map(number).collect());
                    continue;
                }
            };
            values.insert(*out, value);
        }
        Ok(())
    }
}

impl Code {
    fn encode(self, value: Option<i64>) -> u64 {
        match (self, value) {
            (Code::Null { last }, value) => (value.is_some() != last) as u64,
            (Code::Distance { null, .. }, None) => null.expect("only some values can be null"),
            (Code::Distance { from, descending: false, .. }, Some(value)) => value.wrapping_sub(from) as u64,
            (Code::Distance { from, descending: true, .. }, Some(value)) => from.wrapping_sub(value) as u64,
        }
    }

    fn decode(self, code: u64) -> Option<i64> {
        match self {
            Code::Null { last } => Some(((code == 1) != last) as i64),
            Code::Distance { null, .. } if null == Some(code) => None,
            Code::Distance { from, descending: false, .. } => Some(from.wrapping_add(code as i64)),
            Code::Distance { from, descending: true, .. } => Some(from.wrapping_sub(code as i64)),
        }
    }
}
