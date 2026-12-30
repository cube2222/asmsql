//! Rows as columns. Results have all numbers of a row next to each other, and files all values of a column.
//!
//! Each thread turns its rows into columns right away, while they are still in the cache. A row group then takes its rows from several threads.

use super::super::texts::{Numbered, Texts};
use compiler::{Bytes, OutputColumn};
use std::{mem::take, ops::Range};

/// With fewer different texts than that, nobody knows yet whether many are the same.
const MANY: usize = 500;

/// The values of a column that aren't null, one after the other.
#[derive(Clone, Debug)]
pub enum Values {
    /// With 32 bits. Also floats, and booleans as 0 and 1.
    Small(Vec<i32>),
    Long(Vec<i64>),
    /// Everything that results store like text.
    Bytes(Texts),
    /// Texts of which many are the same: the different ones, and which one each row has.
    Repeated(Numbered, Vec<u32>),
}

#[derive(Clone, Debug)]
pub struct Column {
    pub values: Values,
    /// Whether each row has a value, if some may not.
    pub present: Option<Vec<bool>>,
}

/// Some rows of one thread.
pub struct Piece {
    pub rows: usize,
    pub columns: Vec<Column>,
}

impl Default for Values {
    fn default() -> Self {
        Values::Bytes(Texts::default())
    }
}

impl Values {
    fn like(&self) -> Values {
        match self {
            Values::Small(_) => Values::Small(vec![]),
            Values::Long(_) => Values::Long(vec![]),
            Values::Bytes(_) | Values::Repeated(..) => Values::Bytes(Texts::default()),
        }
    }

    /// The same texts, but each of them as it is.
    pub fn plain(self) -> Values {
        let Values::Repeated(different, numbers) = self else { return self };
        let mut texts = Texts::default();
        numbers.iter().for_each(|number| texts.push(different.texts.get(*number as usize)));
        Values::Bytes(texts)
    }

    /// Some of the values in another order, by their numbers.
    fn in_order(self, numbers: impl Iterator<Item = usize>) -> Values {
        match self {
            Values::Small(values) => Values::Small(numbers.map(|number| values[number]).collect()),
            Values::Long(values) => Values::Long(numbers.map(|number| values[number]).collect()),
            Values::Bytes(texts) => {
                let mut all = Texts::default();
                numbers.for_each(|number| all.push(texts.get(number)));
                Values::Bytes(all)
            }
            Values::Repeated(different, codes) => Values::Repeated(different, numbers.map(|number| codes[number]).collect()),
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Values::Small(values) => values.len(),
            Values::Long(values) => values.len(),
            Values::Bytes(texts) => texts.len(),
            Values::Repeated(_, numbers) => numbers.len(),
        }
    }

    fn extend(&mut self, other: &Values, range: Range<usize>) {
        match (self, other) {
            (Values::Small(all), Values::Small(other)) => all.extend_from_slice(&other[range]),
            (Values::Long(all), Values::Long(other)) => all.extend_from_slice(&other[range]),
            (Values::Bytes(all), Values::Bytes(other)) => {
                let (start, end) = (other.start(range.start), other.start(range.end));
                let before = all.bytes.len();
                all.bytes.extend_from_slice(&other.bytes[start..end]);
                all.ends.extend(other.ends[range].iter().map(|end| end - start + before));
            }
            (Values::Bytes(all), Values::Repeated(different, numbers)) => numbers[range].iter().for_each(|number| all.push(different.texts.get(*number as usize))),
            (Values::Repeated(all, numbers), Values::Repeated(different, others)) => {
                // Another piece has other numbers, and some of its texts may only be in the rows of another row group.
                let mut new = vec![u32::MAX; different.texts.len()];
                numbers.extend(others[range].iter().map(|number| {
                    let new = &mut new[*number as usize];
                    if *new == u32::MAX {
                        *new = all.number(different.texts.get(*number as usize));
                    }
                    *new
                }));
            }
            _ => unreachable!("they are the same column"),
        }
    }

    /// In bytes.
    fn size(&self) -> usize {
        match self {
            Values::Small(values) => 4 * values.capacity(),
            Values::Long(values) => 8 * values.capacity(),
            Values::Bytes(texts) => texts.memory(),
            Values::Repeated(different, numbers) => different.texts.memory() + 4 * numbers.capacity(),
        }
    }
}

impl Column {
    /// How the values are stored in a result is up to their type.
    pub fn new(values: Values, output: &OutputColumn) -> Column {
        Column { values, present: output.present.map(|_| vec![]) }
    }

    /// Adds the values of some rows, each of which has so many numbers.
    ///
    /// # Safety
    /// If it's text, there have to be strings at the addresses.
    pub unsafe fn add(&mut self, rows: &[i64], width: usize, &OutputColumn { value, present, .. }: &OutputColumn) {
        let present = present.zip(self.present.as_mut());
        match &mut self.values {
            Values::Small(values) => add_numbers(values, rows, width, value, present, |number| number as i32),
            Values::Long(values) => add_numbers(values, rows, width, value, present, |number| number),
            Values::Bytes(texts) => add_texts(rows, width, value, present, |text| texts.push(unsafe { text.bytes() })),
            Values::Repeated(different, numbers) => {
                // The texts of a batch often are from a dictionary, so the same one also has the same address.
                let mut last = [(Bytes::default(), u32::MAX); 64];
                add_texts(rows, width, value, present, |text| {
                    let slot = ((text.first ^ text.rest.rotate_left(32)).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58) as usize;
                    if last[slot].0 != *text || last[slot].1 == u32::MAX {
                        last[slot] = (*text, different.number(unsafe { text.bytes() }));
                    }
                    numbers.push(last[slot].1);
                });
                if different.texts.len() > MANY && different.texts.len() > numbers.len() / 4 {
                    self.values = take(&mut self.values).plain();
                }
            }
        }
    }

    /// Which values some rows have.
    fn places(&self, rows: Range<usize>) -> Range<usize> {
        let Some(present) = &self.present else { return rows };
        let count = |rows: Range<usize>| present[rows].iter().map(|present| *present as usize).sum::<usize>();
        let start = count(0..rows.start);
        start..start + count(rows)
    }

    /// See [`Piece::in_order`].
    fn in_order(self, order: &[u32]) -> Column {
        let Some(present) = self.present else { return Column { values: self.values.in_order(order.iter().map(|row| *row as usize)), present: None } };
        // Which value each row has, if it has one.
        let mut next = 0;
        let numbers: Vec<usize> = present.iter().map(|present| {
            next += *present as usize;
            next - *present as usize
        }).collect();
        let rows = order.iter().map(|row| *row as usize);
        Column { values: self.values.in_order(rows.clone().filter(|row| present[*row]).map(|row| numbers[row])), present: Some(rows.map(|row| present[row]).collect()) }
    }

    /// One column of a row group.
    pub fn gather(pieces: &[(&Piece, Range<usize>)], number: usize) -> Column {
        let first = &pieces[0].0.columns[number];
        let are_repeated = pieces.iter().all(|(piece, _)| matches!(piece.columns[number].values, Values::Repeated(..)));
        let values = if are_repeated { Values::Repeated(Numbered::default(), vec![]) } else { first.values.like() };
        let mut all = Column { values, present: first.present.as_ref().map(|_| vec![]) };
        for (piece, rows) in pieces {
            let column = &piece.columns[number];
            all.values.extend(&column.values, column.places(rows.clone()));
            if let (Some(all), Some(present)) = (&mut all.present, &column.present) {
                all.extend_from_slice(&present[rows.clone()]);
            }
        }
        all
    }
}

fn add_numbers<T: Copy + Default>(values: &mut Vec<T>, rows: &[i64], width: usize, at: usize, present: Option<(usize, &mut Vec<bool>)>, number: impl Fn(i64) -> T) {
    let Some((is_there, present)) = present else {
        values.extend(rows.chunks_exact(width).map(|row| number(row[at])));
        return;
    };
    // Without a branch, because nulls can be anywhere.
    let mut end = values.len();
    values.resize(end + rows.len() / width, T::default());
    for row in rows.chunks_exact(width) {
        values[end] = number(row[at]);
        end += (row[is_there] == 1) as usize;
        present.push(row[is_there] == 1);
    }
    values.truncate(end);
}

fn add_texts(rows: &[i64], width: usize, at: usize, present: Option<(usize, &mut Vec<bool>)>, mut add: impl FnMut(&Bytes)) {
    let mut add = |row: &[i64]| add(unsafe { &*row[at..at + 2].as_ptr().cast::<Bytes>() });
    match present {
        None => rows.chunks_exact(width).for_each(add),
        Some((is_there, present)) => rows.chunks_exact(width).for_each(|row| {
            present.push(row[is_there] == 1);
            if row[is_there] == 1 {
                add(row);
            }
        }),
    }
}

impl Piece {
    /// The same rows in another order. For each place, `order` says which row comes there.
    pub fn in_order(self, order: &[u32]) -> Piece {
        Piece { rows: self.rows, columns: self.columns.into_iter().map(|column| column.in_order(order)).collect() }
    }

    pub fn size(&self) -> usize {
        self.columns.iter().map(|column| column.values.size() + column.present.as_ref().map_or(0, Vec::capacity)).sum()
    }
}
